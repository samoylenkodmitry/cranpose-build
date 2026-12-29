#![cfg(feature = "dev")]
use anyhow::{Context, Result, ensure};
use cranpose_build::{Cancellation, DevRequest, dev};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

fn request() -> DevRequest {
    let root = std::env::current_dir().expect("test working directory");
    DevRequest {
        manifest_path: root.join("Cargo.toml"),
        package: Some("cranpose-build".to_owned()),
        bin: Some("cranpose-build".to_owned()),
        example: None,
        features: Vec::new(),
        cache_dir: None,
        preview: false,
        no_hot_reload: true,
        no_watch: true,
        no_auto_rebuild: true,
        json: false,
    }
}

#[test]
fn dev_rejects_a_cache_inside_the_application_workspace() {
    let mut request = request();
    let cache = std::env::current_dir()
        .expect("test working directory")
        .join("target")
        .join(format!(".dev-cache-rejected-{}", std::process::id()));
    assert!(!cache.exists(), "test cache must start absent");
    request.cache_dir = Some(cache.clone());
    let error = dev::run(&request, &Cancellation::default()).expect_err("cache must be outside");
    assert!(
        error
            .to_string()
            .contains("outside the application workspace"),
        "unexpected error: {error:#}"
    );
    assert!(!cache.exists(), "rejected cache must not be created");
}

#[test]
fn dev_rejects_a_cache_inside_workspace_for_a_member_manifest() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("workspace");
    let member = root.join("member");
    let cranpose = root.join("cranpose");
    fs::create_dir_all(member.join("src"))?;
    fs::create_dir_all(cranpose.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['member','cranpose']\nresolver='3'\n",
    )?;
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname='member'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ncranpose={path='../cranpose'}\n",
    )?;
    fs::write(member.join("src/main.rs"), "fn main() {}\n")?;
    fs::write(
        cranpose.join("Cargo.toml"),
        "[package]\nname='cranpose'\nversion='0.1.0'\nedition='2024'\n[features]\npreview=[]\nhot-reload=[]\n",
    )?;
    fs::write(cranpose.join("src/lib.rs"), "")?;
    let cache = root.join("private-cache");
    let request = DevRequest {
        manifest_path: member.join("Cargo.toml"),
        package: Some("member".into()),
        bin: Some("member".into()),
        example: None,
        features: Vec::new(),
        cache_dir: Some(cache.clone()),
        preview: false,
        no_hot_reload: true,
        no_watch: true,
        no_auto_rebuild: true,
        json: false,
    };

    let error =
        dev::run(&request, &Cancellation::default()).expect_err("cache must be outside workspace");

    assert!(
        error
            .to_string()
            .contains("outside the application workspace"),
        "unexpected error: {error:#}"
    );
    assert!(!cache.exists(), "rejected member cache must not be created");
    Ok(())
}

#[test]
fn dev_rejects_a_binary_and_example_together() {
    let mut request = request();
    request.example = Some("cards".to_owned());
    let error = dev::run(&request, &Cancellation::default()).expect_err("conflicting targets");
    assert!(
        error.to_string().contains("either --bin or --example"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn dev_rejects_an_unknown_example_before_copying_the_workspace() {
    let mut request = request();
    request.bin = None;
    request.example = Some("missing".to_owned());
    request.cache_dir = Some(std::env::temp_dir().join("cranpose-missing-example"));
    let error = dev::run(&request, &Cancellation::default()).expect_err("unknown example");
    assert!(
        error.to_string().contains("Unknown example missing"),
        "unexpected error: {error:#}"
    );
}

struct App {
    root: PathBuf,
    compiler: PathBuf,
    arguments: PathBuf,
    pid: PathBuf,
    captured_source: PathBuf,
    captured_values: PathBuf,
    cache: PathBuf,
    _temp: tempfile::TempDir,
}

fn app() -> Result<App> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("app");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("cranpose/src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ncranpose={path='cranpose'}\n",
    )?;
    fs::write(
        root.join("cranpose/Cargo.toml"),
        "[package]\nname='cranpose'\nversion='0.1.0'\nedition='2024'\n[features]\npreview=[]\nhot-reload=[]\n",
    )?;
    fs::write(root.join("cranpose/src/lib.rs"), "")?;
    fs::write(
        root.join("src/main.rs"),
        "fn main() {}\nstruct Palette { accent: f32 }\n",
    )?;
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dev_compiler.rs");
    let compiler = temp
        .path()
        .join(if cfg!(windows) { "dx.exe" } else { "dx" });
    let output = Command::new("rustc")
        .arg("--edition=2024")
        .arg(&source)
        .arg("-o")
        .arg(&compiler)
        .output()
        .context("compile the fake compiler")?;
    ensure!(
        output.status.success(),
        "fake compiler: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(App {
        root,
        compiler,
        arguments: temp.path().join("arguments.txt"),
        pid: temp.path().join("compiler.pid"),
        captured_source: temp.path().join("captured-source.rs"),
        captured_values: temp.path().join("captured-values.json"),
        cache: temp.path().join("cache"),
        _temp: temp,
    })
}

struct Running {
    process: cranpose_plugin_process::Process,
    stdout: Arc<Mutex<Vec<String>>>,
    stderr: Arc<Mutex<Vec<String>>>,
}

impl Running {
    fn start(mut process: cranpose_plugin_process::Process) -> Self {
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(output) = process.stdout.take() {
            read(output, Arc::clone(&stdout));
        }
        if let Some(output) = process.stderr.take() {
            read(output, Arc::clone(&stderr));
        }
        Self {
            process,
            stdout,
            stderr,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.process.terminate(Duration::from_millis(500));
    }
}

fn read(output: impl std::io::Read + Send + 'static, lines: Arc<Mutex<Vec<String>>>) {
    thread::spawn(move || {
        for line in BufReader::new(output)
            .lines()
            .map_while(std::result::Result::ok)
        {
            lines.lock().expect("output lock").push(line);
        }
    });
}

fn spawn(app: &App, json: bool, flags: &[&str]) -> Result<Running> {
    spawn_with_env(app, json, flags, &[])
}

fn spawn_with_env(
    app: &App,
    json: bool,
    flags: &[&str],
    environment: &[(&str, &str)],
) -> Result<Running> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cranpose-build"));
    if json {
        command.arg("--json");
    }
    command
        .arg("dev")
        .arg("--manifest-path")
        .arg(app.root.join("Cargo.toml"))
        .args(["--package", "app", "--bin", "app"])
        .args(flags)
        .arg("--cache-dir")
        .arg(&app.cache)
        .env("CRANPOSE_DX", &app.compiler)
        .env("FAKE_DX_ARGS", &app.arguments)
        .env("FAKE_DX_PID", &app.pid)
        .env("FAKE_DX_CAPTURE", &app.captured_source)
        .env("FAKE_DX_VALUES_CAPTURE", &app.captured_values)
        .env("CARGO_NET_OFFLINE", "true")
        .envs(environment.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = cranpose_plugin_process::Process::spawn_worker(command)
        .context("start cranpose-build dev")?;
    Ok(Running::start(process))
}

#[cfg(windows)]
fn spawn_without_dx(app: &App, json: bool, flags: &[&str]) -> Result<Running> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cranpose-build"));
    if json {
        command.arg("--json");
    }
    command
        .arg("dev")
        .arg("--manifest-path")
        .arg(app.root.join("Cargo.toml"))
        .args(["--package", "app", "--bin", "app"])
        .args(flags)
        .arg("--cache-dir")
        .arg(&app.cache)
        .env_remove("CRANPOSE_DX")
        .env("FAKE_DX_ARGS", &app.arguments)
        .env("FAKE_DX_PID", &app.pid)
        .env("FAKE_DX_CAPTURE", &app.captured_source)
        .env("FAKE_DX_VALUES_CAPTURE", &app.captured_values)
        .env("CARGO_NET_OFFLINE", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = cranpose_plugin_process::Process::spawn_worker(command)
        .context("start cranpose-build dev without CRANPOSE_DX")?;
    Ok(Running::start(process))
}

fn wait_until(
    lines: &Arc<Mutex<Vec<String>>>,
    within: Duration,
    description: &str,
    found: impl Fn(&[String]) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if found(&lines.lock().expect("output lock")) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!(
        "Missing {description}; output: {:?}",
        lines.lock().expect("output lock")
    );
}

fn wait_for_file(path: &Path, within: Duration, description: &str) -> Result<String> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && !text.is_empty()
        {
            return Ok(text);
        }
        thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("Missing {description}: {}", path.display());
}

fn wait_for_file_contents(
    path: &Path,
    within: Duration,
    expected: &str,
    description: &str,
) -> Result<String> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && text.contains(expected)
        {
            return Ok(text);
        }
        thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("Missing {description} in {}", path.display());
}

fn compiler_pids(lines: &[String]) -> Vec<u64> {
    lines
        .iter()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            (value["cranposeDev"] == "compiler")
                .then(|| value["pid"].as_u64())
                .flatten()
        })
        .collect()
}

#[test]
fn dev_launches_without_preview_and_reports_studio_events() -> Result<()> {
    let app = app()?;
    let running = spawn(&app, true, &["--no-watch", "--no-auto-rebuild"])?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "Studio events",
        |lines| {
            ["preparing", "workspace", "compiler"]
                .iter()
                .all(|kind| lines.iter().any(|line| line.contains(kind)))
        },
    )?;
    let arguments = wait_for_file(
        &app.arguments,
        Duration::from_secs(60),
        "compiler arguments",
    )?;
    assert!(
        arguments.contains("cranpose/hot-reload"),
        "missing hot-reload feature: {arguments}"
    );
    assert!(
        !arguments.contains("cranpose/preview"),
        "terminal runs must not enable preview: {arguments}"
    );
    let lines = running.stdout.lock().expect("stdout");
    for line in lines.iter().filter(|line| !line.trim().is_empty()) {
        serde_json::from_str::<Value>(line).with_context(|| format!("event: {line}"))?;
    }
    #[cfg(windows)]
    ensure!(
        !lines.iter().any(|line| line.contains("hotReloadFallback")),
        "an explicit CRANPOSE_DX must opt into the custom compiler"
    );
    Ok(())
}

#[test]
fn dev_without_json_keeps_raw_compiler_json_out_of_stdout() -> Result<()> {
    let app = app()?;
    let running = spawn(&app, false, &["--no-watch", "--no-auto-rebuild"])?;
    wait_until(
        &running.stderr,
        Duration::from_secs(60),
        "rendered diagnostic",
        |lines| {
            lines
                .iter()
                .any(|line| line.contains("cannot find function"))
        },
    )?;
    wait_until(
        &running.stderr,
        Duration::from_secs(10),
        "Studio progress",
        |lines| lines.iter().any(|line| line == "compiler"),
    )?;
    let stdout = running.stdout.lock().expect("stdout");
    assert!(
        stdout.iter().all(|line| !line.contains('{')),
        "terminal runs must not print raw JSON to stdout: {stdout:?}"
    );
    let stderr = running.stderr.lock().expect("stderr");
    assert!(
        stderr.iter().all(|line| !line.contains(r#"{"level""#)
            && !line.contains(r#"{"$message_type""#)
            && !line.contains(r#"{"cranposeDev""#)),
        "terminal runs must render diagnostics as text: {stderr:?}"
    );
    Ok(())
}

#[test]
fn dev_reports_a_failing_compiler_without_panicking() -> Result<()> {
    let app = app()?;
    let mut running = spawn_with_env(
        &app,
        false,
        &["--no-watch", "--no-auto-rebuild"],
        &[("FAKE_DX_FAIL", "1")],
    )?;
    wait_until(
        &running.stderr,
        Duration::from_secs(60),
        "rendered diagnostic",
        |lines| {
            lines
                .iter()
                .any(|line| line.contains("cannot find function"))
        },
    )?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = running.process.try_wait()? {
            break status;
        }
        ensure!(
            Instant::now() < deadline,
            "runner ignored the compiler failure"
        );
        thread::sleep(Duration::from_millis(20));
    };
    ensure!(
        !status.success(),
        "a failing compiler must fail the runner: {status}"
    );
    // The runner can end before its last lines are read.
    wait_until(
        &running.stderr,
        Duration::from_secs(60),
        "compiler failure message",
        |lines| {
            lines
                .iter()
                .any(|line| line.contains("development compiler exited"))
        },
    )?;
    let stderr = running.stderr.lock().expect("stderr");
    ensure!(
        stderr.iter().all(|line| !line.contains("panicked")),
        "the runner must report the failure instead of panicking: {stderr:?}"
    );
    Ok(())
}

#[test]
fn dev_routes_literal_edits_through_the_value_update_pipeline() -> Result<()> {
    let app = app()?;
    fs::write(
        app.root.join("src/main.rs"),
        "#[composable]\nfn App() { Text(\"before\"); }\nfn main() {}\n",
    )?;
    let running = spawn(&app, true, &[])?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "compiler process",
        |lines| compiler_pids(lines).len() == 1,
    )?;
    wait_for_file(
        &app.captured_source,
        Duration::from_secs(30),
        "initial private source",
    )?;
    thread::sleep(Duration::from_millis(100));
    fs::write(
        app.root.join("src/main.rs"),
        "#[composable]\nfn App() { Text(\"after\"); }\nfn main() {}\n",
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "live literal update",
        |lines| lines.iter().any(|line| line.contains("valuesApplied")),
    )?;
    let update = wait_for_file(
        &app.captured_values,
        Duration::from_secs(30),
        "live value payload",
    )?;
    ensure!(
        update.contains("after"),
        "live update did not contain the new literal: {update}"
    );
    Ok(())
}

#[test]
fn dev_routes_function_body_edits_to_dx_without_restarting() -> Result<()> {
    let app = app()?;
    fs::write(
        app.root.join("src/main.rs"),
        "fn calculate() -> i32 { 1 }\nfn main() { let _ = calculate(); }\n",
    )?;
    let running = spawn(&app, true, &[])?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "compiler process",
        |lines| compiler_pids(lines).len() == 1,
    )?;
    let first = compiler_pids(&running.stdout.lock().expect("stdout"))[0];
    wait_for_file(
        &app.captured_source,
        Duration::from_secs(30),
        "initial private source",
    )?;
    thread::sleep(Duration::from_millis(100));
    fs::write(
        app.root.join("src/main.rs"),
        "fn calculate() -> i32 { 1 + 2 }\nfn main() { let _ = calculate(); }\n",
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "function body hot patch",
        |lines| lines.iter().any(|line| line.contains("patching")),
    )?;
    let source = wait_for_file_contents(
        &app.captured_source,
        Duration::from_secs(30),
        "1 + 2",
        "patched private source",
    )?;
    ensure!(
        source.contains("1 + 2"),
        "function body edit was not copied"
    );
    thread::sleep(Duration::from_millis(600));
    let lines = running.stdout.lock().expect("stdout");
    ensure!(
        compiler_pids(&lines).iter().all(|pid| *pid == first),
        "a function-body edit must not restart the compiler"
    );
    ensure!(
        !lines.iter().any(|line| line.contains("rebuildRequired")),
        "a function-body edit unexpectedly required a rebuild"
    );
    Ok(())
}

#[test]
fn dev_recovers_after_a_syntax_error_without_restarting() -> Result<()> {
    let app = app()?;
    fs::write(
        app.root.join("src/main.rs"),
        "fn calculate() -> i32 { 1 }\nfn main() {}\nstruct Palette { accent: f32 }\n",
    )?;
    let running = spawn(&app, true, &["--no-auto-rebuild"])?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "compiler process",
        |lines| compiler_pids(lines).len() == 1,
    )?;
    let first = compiler_pids(&running.stdout.lock().expect("stdout"))[0];
    wait_for_file(
        &app.captured_source,
        Duration::from_secs(30),
        "initial private source",
    )?;
    thread::sleep(Duration::from_millis(100));
    fs::write(
        app.root.join("src/main.rs"),
        "fn calculate() -> i32 { \nfn main() {}\nstruct Palette { accent: f32 }\n",
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "syntax error event",
        |lines| lines.iter().any(|line| line.contains("syntax error")),
    )?;
    fs::write(
        app.root.join("src/main.rs"),
        "fn calculate() -> i32 { 1 + 2 }\nfn main() {}\nstruct Palette { accent: f32 }\n",
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "recovered edit",
        |lines| lines.iter().any(|line| line.contains("patching")),
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "recovered private source",
        |_| fs::read_to_string(&app.captured_source).is_ok_and(|source| source.contains("1 + 2")),
    )?;
    let lines = running.stdout.lock().expect("stdout");
    ensure!(
        compiler_pids(&lines).iter().all(|pid| *pid == first),
        "syntax error recovery must not restart the compiler"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn dev_cancellation_stops_the_compiler_tree() -> Result<()> {
    let app = app()?;
    let mut running = spawn(&app, false, &["--no-watch", "--no-auto-rebuild"])?;
    wait_until(
        &running.stderr,
        Duration::from_secs(60),
        "compiler process",
        |lines| lines.iter().any(|line| line == "compiler"),
    )?;
    let compiler: u32 = wait_for_file(&app.pid, Duration::from_secs(60), "compiler pid")?
        .trim()
        .parse()
        .context("compiler pid")?;
    ensure!(
        cranpose_plugin_process::is_running(compiler),
        "compiler did not start"
    );
    let status = Command::new("kill")
        .arg("-INT")
        .arg(running.process.id().to_string())
        .status()
        .context("send Ctrl+C")?;
    ensure!(status.success(), "signal delivery failed");
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = running.process.try_wait()? {
            break status;
        }
        ensure!(Instant::now() < deadline, "runner ignored cancellation");
        thread::sleep(Duration::from_millis(20));
    };
    ensure!(
        status.success(),
        "runner failed after cancellation: {status}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while cranpose_plugin_process::is_running(compiler) {
        ensure!(
            Instant::now() < deadline,
            "compiler process survived cancellation"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn dev_restarts_once_after_a_structural_edit() -> Result<()> {
    let app = app()?;
    let running = spawn(&app, true, &[])?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "first compiler",
        |lines| compiler_pids(lines).len() == 1,
    )?;
    let first = compiler_pids(&running.stdout.lock().expect("stdout"))[0];
    fs::write(
        app.root.join("src/main.rs"),
        "fn main() {}\nstruct Palette { accent: f64 }\n",
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "rebuild request",
        |lines| lines.iter().any(|line| line.contains("rebuildRequired")),
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "restarted compiler",
        |lines| compiler_pids(lines).iter().any(|pid| *pid != first),
    )?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn dev_uses_cargo_restart_fallback_without_custom_dx() -> Result<()> {
    let app = app()?;
    fs::write(
        app.root.join("src/main.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(60)); }\n",
    )?;
    let running = spawn_without_dx(&app, true, &[])?;
    wait_until(
        &running.stdout,
        Duration::from_secs(30),
        "Windows fallback status",
        |lines| lines.iter().any(|line| line.contains("hotReloadFallback")),
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "first fallback process",
        |lines| compiler_pids(lines).len() == 1,
    )?;
    fs::write(
        app.root.join("src/main.rs"),
        "fn main() { let _value = 1; std::thread::sleep(std::time::Duration::from_secs(60)); }\n",
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "fallback rebuild request",
        |lines| lines.iter().any(|line| line.contains("rebuildRequired")),
    )?;
    wait_until(
        &running.stdout,
        Duration::from_secs(60),
        "fallback restart",
        |lines| compiler_pids(lines).len() >= 2,
    )?;
    ensure!(
        !app.pid.exists(),
        "the fallback must not start the unpatched dx executable"
    );
    Ok(())
}
