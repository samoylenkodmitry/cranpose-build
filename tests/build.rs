use anyhow::Result;
use cranpose_build::{Cancellation, Config, Host, Platform, Request, engine};
use std::{fs, process::Command};

fn fixture() -> Result<tempfile::TempDir> {
    let root = tempfile::Builder::new()
        .prefix("cranpose build spaces ")
        .tempdir()?;
    fs::create_dir(root.path().join("src"))?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.2.3'\nedition='2024'\n",
    )?;
    fs::write(
        root.path().join("src/main.rs"),
        "fn main(){println!(\"fixture launched\");}\n",
    )?;
    let status = Command::new(cranpose_build::tools::tool("cargo")?)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root.path())
        .status()?;
    assert!(status.success());
    Ok(root)
}

#[test]
fn build_package_and_launch_from_paths_with_spaces() -> Result<()> {
    let root = fixture()?;
    fs::create_dir(root.path().join("assets"))?;
    fs::write(root.path().join("assets/message.txt"), "hello")?;
    fs::write(
        root.path().join("CranposeBuild.toml"),
        "[app]\nname='Fixture & Test'\nidentifier='dev.cranpose.fixture'\nassets=['assets']\n",
    )?;
    let request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    let cancel = Cancellation::default();
    let plan = engine::plan(&request, &cancel)?;
    assert_eq!(plan.backend, "cargo");
    assert!(plan.arguments.contains(&"--locked".into()));
    let artifact = engine::build(&request, &cancel, |_| {})?;
    assert!(artifact.path.exists());
    assert_eq!(artifact.sha256, engine::hash(&artifact.archive)?);
    let mut zip = zip::ZipArchive::new(fs::File::open(&artifact.archive)?)?;
    assert!(zip.file_names().any(|n| n.ends_with("assets/message.txt")));
    let metadata: engine::Artifact = serde_json::from_slice(&fs::read(
        artifact
            .archive
            .parent()
            .expect("artifact directory")
            .join("artifact.json"),
    )?)?;
    assert_eq!(metadata.sha256, artifact.sha256);
    assert!(!metadata.path.is_absolute());
    let resolved = engine::Artifact::load(
        &artifact
            .archive
            .parent()
            .expect("artifact directory")
            .join("artifact.json"),
    )?;
    assert_eq!(resolved.path.canonicalize()?, artifact.path.canonicalize()?);
    if cfg!(target_os = "macos") {
        let plist = plist::Value::from_file(artifact.path.join("Contents/Info.plist"))?;
        assert_eq!(
            plist.as_dictionary().expect("dictionary")["CFBundleName"].as_string(),
            Some("Fixture & Test")
        );
    }
    assert!(zip.by_index(0)?.size() > 0);
    drop(zip);
    let moved = root.path().join("moved package");
    fs::rename(
        artifact.archive.parent().expect("package directory"),
        &moved,
    )?;
    let relocated = engine::Artifact::load(&moved.join("artifact.json"))?;
    assert_eq!(relocated.sha256, engine::hash(&relocated.archive)?);
    let mut output = String::new();
    let mut stages = Vec::new();
    engine::run(&relocated, None, &cancel, |e| {
        if let engine::Event::Stage { ref message } = e {
            stages.push(message.clone());
        }
        if let engine::Event::Log { text } = e {
            assert_eq!(
                stages.last().map(String::as_str),
                Some("Application running")
            );
            output.push_str(&text);
        }
    })?;
    assert!(output.contains("fixture launched"));
    assert_eq!(
        stages,
        [
            "Launching application",
            "Application running",
            "Application exited"
        ]
    );
    let mut invalid = serde_json::to_value(&metadata)?;
    invalid["executable"] = serde_json::json!("../outside");
    fs::write(moved.join("invalid.json"), serde_json::to_vec(&invalid)?)?;
    assert!(engine::Artifact::load(&moved.join("invalid.json")).is_err());
    Ok(())
}

#[test]
fn desktop_running_stage_precedes_exit_and_stop_but_never_failed_spawn() -> Result<()> {
    let root = fixture()?;
    fs::write(
        root.path().join("src/main.rs"),
        r#"
fn main() {
    if std::path::Path::new("fail").exists() { std::process::exit(23); }
    while std::path::Path::new("hold").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
"#,
    )?;
    let artifact = engine::build(
        &Request::new(root.path().join("Cargo.toml"), Host::default().native()),
        &Cancellation::default(),
        |_| {},
    )?;
    let executable = artifact.executable.as_ref().expect("executable");
    let directory = executable.parent().expect("directory");
    for stop in [false, true] {
        let marker = directory.join(if stop { "hold" } else { "fail" });
        fs::write(&marker, "")?;
        let cancel = Cancellation::default();
        let mut stages = Vec::new();
        let result = engine::run(&artifact, None, &cancel, |event| {
            if let engine::Event::Stage { message } = event {
                if stop && message == "Application running" {
                    cancel.cancel();
                }
                stages.push(message);
            }
        });
        assert!(result.is_err());
        assert_eq!(stages, ["Launching application", "Application running"]);
        fs::remove_file(marker)?;
    }
    for pre_cancel in [true, false] {
        let cancel = Cancellation::default();
        if pre_cancel {
            cancel.cancel();
        } else {
            fs::remove_file(executable)?;
        }
        let mut stages = Vec::new();
        assert!(
            engine::run(&artifact, None, &cancel, |event| {
                if let engine::Event::Stage { message } = event {
                    stages.push(message);
                }
            })
            .is_err()
        );
        assert_eq!(stages, ["Launching application"]);
    }
    Ok(())
}

#[test]
fn planning_is_read_only_and_selects_cross_backends() -> Result<()> {
    let root = fixture()?;
    let source = fs::read(root.path().join("Cargo.toml"))?;
    let mut request = Request::new(root.path().join("Cargo.toml"), Platform::Windows);
    request.release = true;
    request.offline = true;
    let plan = engine::plan(&request, &Cancellation::default())?;
    assert_eq!(
        plan.backend,
        if cfg!(windows) { "cargo" } else { "cargo-xwin" }
    );
    assert!(plan.arguments.contains(&"--release".into()));
    assert!(plan.arguments.contains(&"--offline".into()));
    if plan.backend == "cargo-xwin" {
        // The x64 renderer's shader compiler links ATL's atls.lib.
        assert_eq!(
            plan.environment.get("XWIN_INCLUDE_ATL").map(String::as_str),
            Some("true")
        );
        if std::env::var_os("XWIN_CACHE_DIR").is_none() {
            assert!(
                plan.environment
                    .get("XWIN_CACHE_DIR")
                    .is_some_and(|dir| dir.ends_with("xwin-atl")),
                "a cache cargo-xwin filled without ATL never gains it: {:?}",
                plan.environment
            );
        }
    }
    assert!(
        plan.expected_binary
            .expect("executable")
            .ends_with("x86_64-pc-windows-msvc/release/fixture.exe")
    );
    assert_eq!(source, fs::read(root.path().join("Cargo.toml"))?);
    assert!(!root.path().join("dist").exists());
    Ok(())
}

#[test]
fn rejects_unknown_config_and_missing_targets() -> Result<()> {
    let root = fixture()?;
    fs::write(root.path().join("CranposeBuild.toml"), "mispelled=true")?;
    assert!(Config::read(root.path()).is_err());
    fs::write(
        root.path().join("CranposeBuild.toml"),
        "[targets.typo]\nbin='fixture'",
    )?;
    assert!(Config::read(root.path()).is_err());
    fs::write(
        root.path().join("CranposeBuild.toml"),
        format!(
            "[targets.{}]\nbin='nonexistent'",
            Host::default().native().name()
        ),
    )?;
    let request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    assert!(engine::plan(&request, &Cancellation::default()).is_err());
    Ok(())
}

#[test]
fn failed_compilation_produces_no_successful_artifact() -> Result<()> {
    let root = fixture()?;
    fs::write(
        root.path().join("src/main.rs"),
        "compile_error!(\"expected fixture error\");",
    )?;
    let request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    let result = engine::build(&request, &Cancellation::default(), |_| {});
    assert!(result.is_err());
    assert!(!root.path().join("dist").exists());
    Ok(())
}

#[test]
fn platform_matrix_has_no_implicit_remote_routes() {
    for os in ["macos", "linux", "windows"] {
        let host = Host {
            os: os.into(),
            arch: "x86_64".into(),
        };
        for target in Platform::ALL {
            assert!(
                [
                    "cargo",
                    "cargo-xwin",
                    "cargo-zigbuild",
                    "gradle",
                    "wasm-pack"
                ]
                .contains(&target.backend(&host))
            );
        }
        assert_eq!(host.native().os(), os);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn ios_device_build_without_identity_is_an_ipa_for_device_signing() -> Result<()> {
    let root = fixture()?;
    fs::write(
        root.path().join("CranposeBuild.toml"),
        "[app]\nidentifier='dev.cranpose.fixture'\n",
    )?;
    let request = Request::new(root.path().join("Cargo.toml"), Platform::Ios);
    let artifact = engine::build(&request, &Cancellation::default(), |_| {})?;
    assert!(artifact.needs_device_signing);
    assert!(artifact.path.ends_with("Payload/Application.app"));
    assert_eq!(
        artifact.archive.extension().and_then(|e| e.to_str()),
        Some("ipa")
    );
    let zip = zip::ZipArchive::new(fs::File::open(&artifact.archive)?)?;
    let names: Vec<_> = zip.file_names().collect();
    assert!(names.contains(&"Payload/Application.app/Info.plist"));
    assert!(names.contains(&"Payload/Application.app/fixture"));
    assert!(
        names
            .iter()
            .all(|name| name.starts_with("Payload/Application.app/"))
    );
    let plist = plist::Value::from_file(artifact.path.join("Info.plist"))?;
    let plist = plist.as_dictionary().expect("plist dictionary");
    assert_eq!(
        plist.get("CFBundleIdentifier").and_then(|v| v.as_string()),
        Some("dev.cranpose.fixture")
    );
    assert_eq!(
        plist.get("CFBundleExecutable").and_then(|v| v.as_string()),
        Some("fixture")
    );
    assert_eq!(
        plist
            .get("CADisableMinimumFrameDurationOnPhone")
            .and_then(|v| v.as_boolean()),
        Some(true),
        "a ProMotion iPhone draws the app at up to 120 Hz"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn an_ios_app_keeps_the_frame_rate_its_plist_chooses() -> Result<()> {
    let root = fixture()?;
    fs::write(
        root.path().join("CranposeBuild.toml"),
        "[app]\nidentifier='dev.cranpose.fixture'\n\n[ios]\nplist='Info.plist'\n",
    )?;
    let mut own = plist::Dictionary::new();
    own.insert("CADisableMinimumFrameDurationOnPhone".into(), false.into());
    plist::Value::Dictionary(own).to_file_xml(root.path().join("Info.plist"))?;
    let request = Request::new(root.path().join("Cargo.toml"), Platform::Ios);
    let artifact = engine::build(&request, &Cancellation::default(), |_| {})?;
    let plist = plist::Value::from_file(artifact.path.join("Info.plist"))?;
    assert_eq!(
        plist
            .as_dictionary()
            .and_then(|plist| plist.get("CADisableMinimumFrameDurationOnPhone"))
            .and_then(|v| v.as_boolean()),
        Some(false)
    );
    Ok(())
}

/// A Linux x64 release build leaves the unwind tables out of its program.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_release {
    use super::fixture;
    use anyhow::{Context, Result};
    use cranpose_build::{Artifact, Cancellation, Platform, Request, engine};
    use object::{Object, ObjectSection};
    use std::{
        fs,
        path::Path,
        process::{Command, Output},
    };

    const ABORTS_AND_STRIPS: &str = "\n[profile.release]\npanic='abort'\nstrip=true\n";

    fn append(root: &Path, text: &str) -> Result<()> {
        let manifest = root.join("Cargo.toml");
        let before = fs::read_to_string(&manifest)?;
        Ok(fs::write(manifest, before + text)?)
    }

    fn build(root: &Path) -> Result<Artifact> {
        let mut request = Request::new(root.join("Cargo.toml"), Platform::Linux);
        request.release = true;
        request.offline = true;
        engine::build(&request, &Cancellation::default(), |_| {})
    }

    fn executable(artifact: &Artifact) -> Result<&Path> {
        artifact.executable.as_deref().context("An executable")
    }

    fn keeps_tables(artifact: &Artifact) -> Result<bool> {
        let bytes = fs::read(executable(artifact)?)?;
        let file = object::File::parse(&*bytes)?;
        Ok(file
            .sections()
            .any(|section| section.name() == Ok(".eh_frame") && section.size() > 0))
    }

    fn launch(artifact: &Artifact) -> Result<Output> {
        Command::new(executable(artifact)?)
            .output()
            .context("Launch the fixture")
    }

    #[test]
    fn a_stripped_program_that_aborts_has_no_unwind_tables() -> Result<()> {
        let root = fixture()?;
        append(root.path(), ABORTS_AND_STRIPS)?;
        fs::write(
            root.path().join("src/main.rs"),
            "fn main(){println!(\"fixture launched\"); let list: Vec<u8> = Vec::new(); \
             println!(\"{}\", list[std::env::args().count()]);}\n",
        )?;
        let artifact = build(root.path())?;
        assert!(!keeps_tables(&artifact)?);
        let output = launch(&artifact)?;
        assert!(String::from_utf8_lossy(&output.stdout).contains("fixture launched"));
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("src/main.rs:1:"), "{message}");
        assert!(message.contains("index out of bounds"), "{message}");
        Ok(())
    }

    #[test]
    fn a_program_that_catches_panics_keeps_its_tables() -> Result<()> {
        let root = fixture()?;
        append(root.path(), "\n[profile.release]\nstrip=true\n")?;
        fs::write(
            root.path().join("src/main.rs"),
            "fn main(){let caught = std::panic::catch_unwind(|| panic!(\"thrown\")); \
             println!(\"caught {}\", caught.is_err());}\n",
        )?;
        let artifact = build(root.path())?;
        assert!(keeps_tables(&artifact)?);
        assert_eq!(launch(&artifact)?.stdout, b"caught true\n");
        Ok(())
    }

    #[test]
    fn a_program_with_its_symbols_keeps_its_tables() -> Result<()> {
        let root = fixture()?;
        append(root.path(), "\n[profile.release]\npanic='abort'\n")?;
        assert!(keeps_tables(&build(root.path())?)?);
        Ok(())
    }

    #[test]
    fn a_program_whose_cpp_code_catches_exceptions_keeps_its_tables() -> Result<()> {
        let root = fixture()?;
        append(root.path(), ABORTS_AND_STRIPS)?;
        fs::write(
            root.path().join("catches.cpp"),
            "#include <stdexcept>\n\
             static int inner(int x){ if (x > 0) throw std::runtime_error(\"thrown\"); return x; }\n\
             extern \"C\" int catches(int x){ try { return inner(x); } \
             catch (const std::exception&) { return 42; } }\n",
        )?;
        fs::write(
            root.path().join("build.rs"),
            "use std::process::Command;\n\
             fn main(){\n\
             let out = std::env::var(\"OUT_DIR\").unwrap();\n\
             let object = format!(\"{out}/catches.o\");\n\
             assert!(Command::new(\"c++\").args([\"-O2\", \"-fPIC\", \"-c\", \"catches.cpp\", \"-o\", &object]).status().unwrap().success());\n\
             assert!(Command::new(\"ar\").args([\"rcs\", &format!(\"{out}/libcatches.a\"), &object]).status().unwrap().success());\n\
             println!(\"cargo:rustc-link-search={out}\");\n\
             println!(\"cargo:rustc-link-lib=static=catches\");\n\
             println!(\"cargo:rustc-link-lib=stdc++\");\n\
             }\n",
        )?;
        fs::write(
            root.path().join("src/main.rs"),
            "unsafe extern \"C\" { safe fn catches(x: i32) -> i32; }\n\
             fn main(){println!(\"{}\", catches(std::env::args().count() as i32));}\n",
        )?;
        for _ in 0..2 {
            let artifact = build(root.path())?;
            assert!(keeps_tables(&artifact)?);
            assert_eq!(launch(&artifact)?.stdout, b"42\n");
        }
        Ok(())
    }

    #[test]
    fn a_linker_of_the_projects_own_links_as_before() -> Result<()> {
        let root = fixture()?;
        append(root.path(), ABORTS_AND_STRIPS)?;
        fs::create_dir(root.path().join(".cargo"))?;
        fs::write(
            root.path().join(".cargo/config.toml"),
            "[build]\nrustflags=['-Clink-arg=-fuse-ld=bfd']\n",
        )?;
        let artifact = build(root.path())?;
        assert!(keeps_tables(&artifact)?);
        assert_eq!(launch(&artifact)?.stdout, b"fixture launched\n");
        Ok(())
    }
}
