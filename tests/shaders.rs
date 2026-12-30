use anyhow::{Context, Result};
use cranpose_build::{Cancellation, Host, Platform, Request, engine, github, tools};
use std::{fs, path::Path, process::Command};

fn fixture_with_env_dump(out_file: &Path) -> Result<tempfile::TempDir> {
    let root = tempfile::Builder::new()
        .prefix("cranpose shader spaces ")
        .tempdir()?;
    fs::create_dir(root.path().join("src"))?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='shader-fixture'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(
        root.path().join("build.rs"),
        format!(
            "use std::fs;\n\
             fn main() {{\n\
                 let strict = std::env::var(\"CRANPOSE_STRICT_SHADERS\").unwrap_or_default();\n\
                 let path = std::env::var(\"CRANPOSE_FIRST_SCREEN_PIPELINES\").unwrap_or_default();\n\
                 let bytes = if path.is_empty() {{ Vec::new() }} else {{ fs::read(&path).expect(\"read records\") }};\n\
                 let mut out = format!(\"strict={{strict}}\\n\").into_bytes();\n\
                 out.extend_from_slice(&bytes);\n\
                 fs::write({:?}, out).expect(\"write dump\");\n\
             }}\n",
            out_file
        ),
    )?;
    fs::write(root.path().join("src/main.rs"), "fn main() {}\n")?;
    let status = Command::new(tools::tool("cargo")?)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root.path())
        .status()?;
    assert!(status.success());
    Ok(root)
}

#[test]
fn missing_pipeline_records_fails_plan_and_build() -> Result<()> {
    let dump_dir = tempfile::tempdir()?;
    let root = fixture_with_env_dump(&dump_dir.path().join("dump.bin"))?;
    let mut request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    request
        .pipeline_records
        .push("missing records dir/first.bin".into());
    let cancel = Cancellation::default();
    let plan_err = engine::plan(&request, &cancel)
        .err()
        .context("plan must fail on missing pipeline records file")?;
    assert!(plan_err.to_string().contains("first.bin"), "{plan_err:#}");
    let build_err = engine::build(&request, &cancel, |_| {})
        .err()
        .context("build must fail on missing pipeline records file")?;
    assert!(build_err.to_string().contains("first.bin"), "{build_err:#}");
    Ok(())
}

#[test]
fn strict_shaders_and_merged_pipeline_records_handle_spaces() -> Result<()> {
    let dump_dir = tempfile::Builder::new()
        .prefix("cranpose dump spaces ")
        .tempdir()?;
    let dump_file = dump_dir.path().join("captured env.bin");
    let root = fixture_with_env_dump(&dump_file)?;
    let records_dir = root.path().join("recorded screens");
    fs::create_dir(&records_dir)?;
    let first = records_dir.join("screen one.bin");
    let second = dump_dir.path().join("screen two.bin");
    fs::write(&first, b"REC1\x01\x02")?;
    fs::write(&second, b"REC2\x03\x04")?;

    let mut request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    request.strict_shaders = true;
    request
        .pipeline_records
        .push("recorded screens/screen one.bin".into());
    request.pipeline_records.push(second);

    let cancel = Cancellation::default();
    let plan = engine::plan(&request, &cancel)?;
    assert_eq!(
        plan.environment
            .get("CRANPOSE_STRICT_SHADERS")
            .map(String::as_str),
        Some("1")
    );
    assert!(
        plan.environment
            .contains_key("CRANPOSE_FIRST_SCREEN_PIPELINES")
    );

    let _artifact = engine::build(&request, &cancel, |_| {})?;
    let captured = fs::read(&dump_file)?;
    assert_eq!(captured, b"strict=1\nREC1\x01\x02REC2\x03\x04");
    Ok(())
}

#[test]
fn a_strict_web_build_leaves_the_apps_own_shaders_to_the_record_of_its_page() -> Result<()> {
    let dump_dir = tempfile::tempdir()?;
    let root = fixture_with_env_dump(&dump_dir.path().join("dump.bin"))?;
    fs::write(root.path().join("src/lib.rs"), "pub fn start() {}\n")?;
    let mut request = Request::new(root.path().join("Cargo.toml"), Platform::Web);
    request.release = true;
    request.strict_shaders = true;
    let plan = engine::plan(&request, &Cancellation::default())?;
    assert!(!plan.environment.contains_key("CRANPOSE_STRICT_SHADERS"));
    Ok(())
}

#[test]
fn workflows_expose_strict_shaders_and_pipeline_records_inputs() -> Result<()> {
    let reusable = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/apple.yml"),
    )?;
    assert!(reusable.contains("strict-shaders:"));
    assert!(reusable.contains("--strict-shaders"));
    assert!(reusable.contains("pipeline-records:"));
    assert!(reusable.contains("--pipeline-records"));
    assert!(github::workflow_text().contains("strict-shaders:"));
    assert!(github::workflow_text().contains("pipeline-records:"));
    Ok(())
}

#[test]
fn github_build_rejects_missing_pipeline_records_before_push() -> Result<()> {
    let root = fixture_with_env_dump(Path::new("unused.bin"))?;
    let git = |args: &[&str]| -> Result<()> {
        let status = Command::new(tools::tool("git")?)
            .args(args)
            .current_dir(root.path())
            .status()?;
        assert!(status.success(), "git {args:?} failed");
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ])?;
    let wf = root.path().join(".github/workflows");
    fs::create_dir_all(&wf)?;
    fs::write(wf.join("cranpose-build.yml"), github::workflow_text())?;
    let mut request = Request::new(
        root.path().join("Cargo.toml"),
        cranpose_build::Platform::Ios,
    );
    request.pipeline_records.push("absent/records.bin".into());
    let err = github::build(&request, &Cancellation::default(), |_| {})
        .err()
        .context("github::build must fail when pipeline records are missing")?;
    let msg = format!("{err:#}");
    assert!(msg.contains("records.bin"), "unexpected error: {msg}");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn macos_doctor_reports_metal_and_metallib() {
    let report = tools::doctor(cranpose_build::Platform::Mac, &Cancellation::default());
    for name in ["metal", "metallib"] {
        assert!(
            report.checks.iter().any(|check| check.name == name),
            "missing doctor check for {name}"
        );
    }
}
