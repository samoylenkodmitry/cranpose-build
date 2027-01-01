use anyhow::{Context, Result};
use cranpose_build::{
    Cancellation, Host, Request, engine, shader_inventory, shader_manifest, tools,
};
use std::{fs, path::Path, process::Command};

fn encode_record(source: &str) -> Result<Vec<u8>> {
    let hash = shader_inventory::hash_source(source.as_bytes());
    let len = u32::try_from(source.len()).context("shader exceeds u32")?;
    let mut out = Vec::with_capacity(20 + source.len());
    out.extend_from_slice(shader_inventory::MAGIC);
    out.extend_from_slice(&hash.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(source.as_bytes());
    Ok(out)
}

/// The statics that `include_wgsl!` leaves for a scan to read.
fn record_items(records: &[(&str, Vec<u8>)]) -> String {
    let section_attr = "\
#[allow(unexpected_cfgs)]\n\
const _: () = {\n\
    #[cfg(cranpose_shader_inventory)]\n\
    #[cfg_attr(any(target_os = \"macos\", target_os = \"ios\"), unsafe(link_section = \"__DATA,cranpose_wgsl\"))]\n\
    #[cfg_attr(any(windows, target_os = \"uefi\"), unsafe(link_section = \".cpwgsl\"))]\n\
    #[cfg_attr(not(any(target_os = \"macos\", target_os = \"ios\", windows, target_os = \"uefi\")), unsafe(link_section = \".cranpose_wgsl\"))]\n\
    #[used]\n";
    records
        .iter()
        .map(|(ident, bytes)| {
            format!(
                "{section_attr}    static {ident}: [u8; {}] = {:?};\n}};\n",
                bytes.len(),
                bytes
            )
        })
        .collect()
}

fn write_fixture(
    root: &Path,
    with_cranpose_dep: bool,
    log_file: &Path,
    manifest_copy: &Path,
    records: &[(&str, Vec<u8>)],
) -> Result<()> {
    fs::create_dir_all(root.join("src"))?;
    let dep_line = if with_cranpose_dep {
        let dep_dir = root.join("cranpose-macros");
        fs::create_dir_all(dep_dir.join("src"))?;
        fs::write(
            dep_dir.join("Cargo.toml"),
            "[package]\nname = 'cranpose-macros'\nversion = '0.0.1'\nedition = '2024'\n",
        )?;
        fs::write(dep_dir.join("src/lib.rs"), "")?;
        "[dependencies]\ncranpose-macros = { path = 'cranpose-macros' }\n"
    } else {
        ""
    };
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = 'manifest-fixture'\nversion = '0.1.0'\nedition = '2024'\n{dep_line}"
        ),
    )?;
    fs::write(
        root.join("build.rs"),
        format!(
            "use std::{{fs, io::Write}};\n\
             fn main() {{\n\
                 println!(\"cargo::rerun-if-env-changed=CRANPOSE_SHADER_MANIFEST\");\n\
                 let manifest = std::env::var(\"CRANPOSE_SHADER_MANIFEST\").unwrap_or_default();\n\
                 let mut log = fs::OpenOptions::new().create(true).append(true).open({:?}).expect(\"open log\");\n\
                 writeln!(log, \"pass:{{}}\", !manifest.is_empty()).expect(\"write log\");\n\
                 if !manifest.is_empty() {{\n\
                     let bytes = fs::read(&manifest).expect(\"read manifest\");\n\
                     fs::write({:?}, bytes).expect(\"copy manifest\");\n\
                 }}\n\
             }}\n",
            log_file, manifest_copy
        ),
    )?;
    let mut main_rs = record_items(records);
    main_rs.push_str("fn main() {}\n");
    fs::write(root.join("src/main.rs"), main_rs)?;
    let status = Command::new(tools::tool("cargo")?)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .status()?;
    assert!(status.success(), "cargo generate-lockfile failed");
    Ok(())
}

#[test]
fn encoded_inventory_rustflags_preserves_existing_values() {
    assert_eq!(
        shader_manifest::encoded_inventory_rustflags(Some("-C\x1fopt-level=2"), Some("-Dwarnings")),
        "-C\x1fopt-level=2\x1f--cfg\x1fcranpose_shader_inventory\x1f--cap-lints\x1fwarn"
    );
    assert_eq!(
        shader_manifest::encoded_inventory_rustflags(None, Some("-C target-feature=+crt-static")),
        "-C\x1ftarget-feature=+crt-static\x1f--cfg\x1fcranpose_shader_inventory\x1f--cap-lints\x1fwarn"
    );
    assert_eq!(
        shader_manifest::encoded_inventory_rustflags(None, None),
        "--cfg\x1fcranpose_shader_inventory\x1f--cap-lints\x1fwarn"
    );
}

#[test]
fn release_build_extracts_shader_manifest_and_omits_section_from_final_binary() -> Result<()> {
    let first = "\nfn alpha() -> f32 { return 0.5; }\n";
    let second = "\nfn beta() -> f32 { return 1.0; }\n";
    let rec_a = encode_record(first)?;
    let rec_b = encode_record(second)?;

    let root = tempfile::Builder::new()
        .prefix("cranpose manifest spaces ")
        .tempdir()?;
    let log_file = root.path().join("passes.log");
    let manifest_copy = root.path().join("seen manifest.json");
    let records_file = root.path().join("captured.bin");
    fs::write(&records_file, b"PIPE-RECORD-1")?;
    write_fixture(
        root.path(),
        true,
        &log_file,
        &manifest_copy,
        &[
            ("REC_A", rec_a.clone()),
            ("REC_B", rec_b),
            ("REC_DUP", rec_a),
        ],
    )?;

    let mut request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    request.release = true;
    request.offline = true;
    request.pipeline_records.push(records_file);

    let artifact = engine::build(&request, &Cancellation::default(), |_| {})?;
    let log = fs::read_to_string(&log_file)?;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines, vec!["pass:false", "pass:true"]);

    let manifest = shader_manifest::read_manifest(&manifest_copy)?;
    assert_eq!(manifest.version, shader_manifest::VERSION);
    let mut expected = vec![
        shader_inventory::ShaderModule {
            source_hash: shader_inventory::hash_source(first.as_bytes()),
            source: first.to_owned(),
        },
        shader_inventory::ShaderModule {
            source_hash: shader_inventory::hash_source(second.as_bytes()),
            source: second.to_owned(),
        },
    ];
    expected.sort_by_key(|item| item.source_hash);
    assert_eq!(manifest.modules, expected);
    assert!(manifest.pipeline_records.is_some());

    let executable = artifact
        .executable
        .as_deref()
        .context("native build must expose packaged executable path")?;
    let final_sections = shader_inventory::extract_from_artifact(executable)?;
    assert!(
        final_sections.is_empty(),
        "final shipped binary must omit cranpose_wgsl inventory bytes"
    );
    Ok(())
}

#[test]
fn plain_crate_release_build_skips_inventory_pass() -> Result<()> {
    let root = tempfile::tempdir()?;
    let log_file = root.path().join("passes.log");
    let manifest_copy = root.path().join("seen.json");
    write_fixture(root.path(), false, &log_file, &manifest_copy, &[])?;

    let mut request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    request.release = true;
    request.offline = true;
    let _artifact = engine::build(&request, &Cancellation::default(), |_| {})?;
    assert_eq!(fs::read_to_string(&log_file)?, "pass:false\n");
    assert!(!manifest_copy.exists());
    Ok(())
}

#[test]
fn a_release_build_finds_the_shaders_in_the_modules_of_a_library() -> Result<()> {
    let root = tempfile::tempdir()?;
    let manifest_copy = root.path().join("seen.json");
    write_fixture(
        root.path(),
        true,
        &root.path().join("passes.log"),
        &manifest_copy,
        &[],
    )?;
    let sources: Vec<String> = (0..8).map(|n| format!("fn shade_{n}() {{}}\n")).collect();
    let mut library = String::new();
    for (n, source) in sources.iter().enumerate() {
        library.push_str(&format!(
            "pub mod part_{n} {{\n{}pub fn answer() -> usize {{ {n} }}\n}}\n",
            record_items(&[("RECORD", encode_record(source)?)])
        ));
    }
    fs::write(root.path().join("cranpose-macros/src/lib.rs"), library)?;
    fs::write(
        root.path().join("src/main.rs"),
        "fn main() { println!(\"{}\", cranpose_macros::part_3::answer()); }\n",
    )?;
    let mut request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    request.release = true;
    request.offline = true;
    engine::build(&request, &Cancellation::default(), |_| {})?;
    let manifest = shader_manifest::read_manifest(&manifest_copy)?;
    let mut found: Vec<_> = manifest.modules.into_iter().map(|m| m.source).collect();
    found.sort();
    assert_eq!(found, sources);
    Ok(())
}
