use crate::{
    policy::{ReloadDecision, classify},
    toolchain,
    workspace::{DevWorkspace, Metadata, plain_path, resolve_external_directory},
};
use anyhow::{Context, Result, bail};
use cranpose_plugin_authoring::Catalog;
use cranpose_plugin_process::Cancellation;
use cranpose_plugin_watch::{BatchPolicy, ChangeQueue};
use notify::Watcher;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Quiet period after the last edit that needs a new process before a rebuild is requested.
pub const REBUILD_DELAY: Duration = Duration::from_millis(400);

/// Wait before the sources of a patch the compiler dropped, because the preview
/// had not connected to it yet, are written again.
const RESEND_DELAY: Duration = Duration::from_millis(100);

const NOT_CONNECTED: &str = "the preview is not connected to the compiler";

/// A preview launch requested by the native Studio UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunOptions {
    pub root: PathBuf,
    pub package: String,
    pub target: String,
    pub kind: String,
    pub cache: PathBuf,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub hot_reload: bool,
    #[serde(default = "watch_by_default")]
    pub watch: bool,
    #[serde(default = "preview_by_default")]
    pub preview: bool,
    #[serde(default = "json_by_default")]
    pub json: bool,
    #[serde(default)]
    pub auto_rebuild: bool,
}
fn watch_by_default() -> bool {
    true
}
fn preview_by_default() -> bool {
    true
}
fn json_by_default() -> bool {
    true
}

/// How a preview session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The caller cancelled the session.
    Stopped,
    /// `auto_rebuild` ended the session; start a new one against the workspace.
    RebuildRequired,
}

/// An event for the caller: Studio JSON or terminal text.
#[derive(Clone, Debug)]
pub enum Event {
    /// A progress event with a Studio kind and a readable message.
    Status { kind: String, message: String },
    /// A Studio protocol object with fields beyond a kind and message.
    Studio(serde_json::Value),
    /// A line of compiler output with private paths mapped to the original.
    Output(String),
}

/// Delivers runner events. Without a callback, Studio JSON goes to stdout and
/// terminal text goes to stderr.
#[derive(Clone)]
pub struct Reporter {
    json: bool,
    callback: Option<Arc<dyn Fn(Event) + Send + Sync>>,
}
impl Reporter {
    /// Writes the Studio JSON event stream to stdout.
    pub fn json() -> Self {
        Self {
            json: true,
            callback: None,
        }
    }
    /// Writes progress and rendered compiler diagnostics to stderr.
    pub fn terminal() -> Self {
        Self {
            json: false,
            callback: None,
        }
    }
    /// Sends every event to `callback`; `json` also emits synthetic `patched` status events.
    pub fn callback(json: bool, callback: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self {
            json,
            callback: Some(Arc::new(callback)),
        }
    }
    fn status(&self, kind: &str, message: impl Into<String>) {
        self.publish(Event::Status {
            kind: kind.to_owned(),
            message: message.into(),
        });
    }
    pub(crate) fn studio(&self, value: serde_json::Value) {
        self.publish(Event::Studio(value));
    }
    fn output(&self, line: String) {
        self.publish(Event::Output(line));
    }
    fn publish(&self, event: Event) {
        if let Some(callback) = &self.callback {
            callback(event);
            return;
        }
        if self.json {
            match event {
                Event::Status { kind, message } => println!(
                    "{}",
                    serde_json::json!({"cranposeDev": kind, "message": message})
                ),
                Event::Studio(value) => println!("{value}"),
                Event::Output(line) => println!("{line}"),
            }
        } else {
            match event {
                Event::Status { message, .. } => eprintln!("{message}"),
                Event::Studio(value) => {
                    let kind = value["cranposeDev"].as_str().unwrap_or_default();
                    eprintln!("{kind}");
                }
                Event::Output(line) => {
                    if let Some(text) = terminal_output(&line) {
                        eprintln!("{text}");
                    }
                }
            }
        }
    }
}

/// Renders a compiler line for the terminal: rendered diagnostics and dx
/// progress as text, Cargo's own progress lines as-is, and verbose build noise
/// (the full rustc invocation, per-crate cache lines, raw artifact JSON) dropped.
fn terminal_output(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        if let Some(message) = value["rendered"]
            .as_str()
            .or_else(|| value["message"]["rendered"].as_str())
            .or_else(|| value["message"].as_str())
            .or_else(|| value["message"]["message"].as_str())
        {
            return Some(plain(message.trim_end_matches(['\r', '\n'])));
        }
        if value["reason"].is_string() || value["$message_type"].is_string() {
            // Cargo's own JSON (artifacts, build-finished) has no message to show.
            return None;
        }
        // Not Cargo's JSON: a build script may print objects of its own.
        return Some(plain(line));
    }
    if trimmed.starts_with("Running `")
        || trimmed.starts_with("Fresh ")
        || trimmed.starts_with("Dirty ")
    {
        return None;
    }
    Some(plain(line))
}

fn preview_target(
    options: &RunOptions,
    session: &Path,
    lease: Option<&cranpose_plugin_cache::WorkspaceLease>,
) -> PathBuf {
    if options.hot_reload {
        lease.map_or_else(
            || session.join("target"),
            |lease| plain_path(lease.artifacts_path()),
        )
    } else {
        options.cache.join("target")
    }
}

/// Runs a Studio preview and installs this process's Ctrl+C handler.
pub fn run(options: RunOptions) -> Result<()> {
    let cancel = Cancellation::default();
    let signal = cancel.clone();
    ctrlc::set_handler(move || signal.cancel())?;
    let reporter = if options.json {
        Reporter::json()
    } else {
        Reporter::terminal()
    };
    run_with_cancel(options, &cancel, &reporter)?;
    Ok(())
}

/// Runs an isolated debug preview until the caller cancels or a rebuild is due.
pub fn run_with_cancel(
    mut options: RunOptions,
    cancel: &Cancellation,
    reporter: &Reporter,
) -> Result<SessionOutcome> {
    if !matches!(options.kind.as_str(), "bin" | "example") {
        bail!("preview target must be a binary or example");
    }
    let started = Instant::now();
    let mut phase = started;
    let profile = std::env::var_os("CRANPOSE_PROFILE_STARTUP").is_some();
    let mut measured = |name: &str| {
        let now = Instant::now();
        if profile {
            reporter.studio(
                serde_json::json!({"cranposeDev":"startupPhase", "phase":name,
                "durationMs":(now-phase).as_secs_f64()*1000.0,
                "elapsedMs":(now-started).as_secs_f64()*1000.0}),
            );
        }
        phase = now;
    };
    reporter.status(
        "preparing",
        "Copying the project to a private build directory",
    );
    let metadata = Metadata::read(&options.root)?;
    measured("metadata");
    let package = metadata
        .packages
        .iter()
        .find(|package| package.name == options.package)
        .context("Cargo package no longer exists")?;
    let target = package
        .targets
        .iter()
        .find(|target| target.name == options.target && target.kind.contains(&options.kind))
        .context("Cargo target no longer exists")?;
    let dependency = package
        .dependencies
        .iter()
        .find(|dependency| dependency.name == "cranpose")
        .context("target has no direct Cranpose dependency")?;
    let alias = dependency.rename.as_deref().unwrap_or("cranpose");
    let mut features: BTreeSet<String> = options
        .features
        .iter()
        .chain(&target.required_features)
        .cloned()
        .collect();
    if options.preview {
        features.insert(format!("{alias}/preview"));
    }
    let original = plain_path(metadata.workspace_root.canonicalize()?);
    let cache = resolve_external_directory(&options.cache, &original)?;
    fs::create_dir_all(&cache).context("create development cache")?;
    options.cache = plain_path(
        cache
            .canonicalize()
            .context("canonicalize development cache")?,
    );
    if options.cache.starts_with(&original) {
        bail!("development cache resolves inside the application workspace");
    }
    #[cfg(windows)]
    if options.hot_reload && std::env::var_os("CRANPOSE_DX").is_none() {
        reporter.status(
            "hotReloadFallback",
            "Stock Dioxus CLI 0.7.10 omits Cargo @argfile arguments on Windows (cranpose-build#46); set CRANPOSE_DX to a patched 0.7.10 executable for hot patching; using Cargo watch-and-restart",
        );
        options.hot_reload = false;
    }
    let sequence = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let lease = if options.hot_reload {
        let mut identity = b"cranpose-dev-workspace-v1\0".to_vec();
        identity.extend_from_slice(original.as_os_str().as_encoded_bytes());
        match cranpose_plugin_cache::WorkspaceLease::acquire(
            &options.cache.join("workspaces"),
            &identity,
        ) {
            Ok(lease) => Some(lease),
            Err(error) => {
                eprintln!("Reusable development workspace unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    if profile {
        reporter.studio(serde_json::json!({"cranposeDev":"workspaceLease", "reused":lease.as_ref().is_some_and(|lease| lease.reused())}));
    }
    let directory = match &lease {
        Some(lease) => plain_path(lease.path().to_owned()),
        None if options.hot_reload => options
            .cache
            .join(format!("session-{}-{sequence}", std::process::id())),
        // Watch-and-restart reuses one directory instead of one per restart.
        None => options
            .cache
            .join(format!("session-{}", std::process::id())),
    };
    if !options.hot_reload {
        match fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut workspace = DevWorkspace::prepare_with_mode(
        &metadata,
        &directory,
        &options.cache.join("support/dev-macros"),
        options.hot_reload,
    )?;
    // Decided in the private copy, where resolving dependencies cannot touch
    // the application's own lockfile.
    if options.hot_reload && metadata.cranpose_hot_reload(dependency, Some(&workspace.directory)) {
        features.insert(format!("{alias}/hot-reload"));
    }
    let launcher = if options.hot_reload {
        crate::launcher::prepare(&mut workspace, package, target, reporter)?
    } else {
        None
    };
    let kind = if launcher.is_some() {
        "bin"
    } else {
        &options.kind
    };
    let launch_package = launcher.unwrap_or_else(|| options.package.clone());
    measured("workspace");
    let dependency_cache = if options.hot_reload {
        match crate::dependency_cache::DependencyCache::restore(
            &workspace.directory,
            &options.cache.join("dependency-locks"),
        ) {
            Ok(cache) => {
                if profile {
                    reporter.studio(
                        serde_json::json!({"cranposeDev":"dependencyCache", "hit":cache.hit}),
                    );
                }
                Some(cache)
            }
            Err(error) => {
                eprintln!("Development dependency cache unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    measured("dependencyCache");
    reporter.studio(serde_json::json!(
        {"cranposeDev": "workspace", "private": workspace.directory, "original": workspace.original}
    ));
    let mut command = if options.hot_reload {
        reporter.status("toolchain", "Starting the compiler");
        let dx = plain_path(toolchain::ensure(&options.cache.join("tools"), cancel)?);
        // Keep the workspace wrapper path stable when a lease is reused.
        let dx = match &lease {
            Some(lease) => plain_path(lease.stage_executable(&dx)?),
            None => dx,
        };
        if profile {
            reporter.studio(serde_json::json!({"cranposeDev":"compilerAlias", "path":dx}));
        }
        let mut command = Command::new(&dx);
        command.args([
            "serve",
            "--hot-patch",
            "--platform",
            "desktop",
            "--renderer",
            "native",
            "--interactive",
            "false",
            "--open",
            "false",
            "--json-output",
            "--raw-json-diagnostics",
        ]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        command.args(["--addr", "127.0.0.1", "--port", &port.to_string()]);
        command.arg("--session-cache-dir").arg(
            options
                .cache
                .join(format!("compiler-{}-{sequence}", std::process::id())),
        );
        command
    } else {
        let mut command = Command::new("cargo");
        command.arg("run");
        command
    };
    measured("toolchain");
    command.args([
        "--package",
        &launch_package,
        &format!("--{kind}"),
        &options.target,
    ]);
    let features = features.into_iter().collect::<Vec<_>>().join(",");
    if !features.is_empty() {
        command.args(["--features", &features]);
    }
    command
        .current_dir(&workspace.directory)
        // Dioxus also cleans application fingerprints outside Cargo's build
        // lock. A separate target per leased session prevents one preview from
        // deleting another preview's build output during simultaneous startup.
        .env(
            "CARGO_TARGET_DIR",
            preview_target(&options, &directory, lease.as_ref()),
        )
        .env(
            "CRANPOSE_PREVIEW_RECOMPOSITIONS",
            if options.preview { "1" } else { "0" },
        );
    let mut live_values = options
        .hot_reload
        .then(cranpose_plugin_authoring::transport::Bridge::new)
        .transpose()?;
    if let Some(bridge) = &live_values {
        command.envs(bridge.environment()?);
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = cranpose_plugin_process::Process::spawn_worker(command)
        .context("start development compiler")?;
    measured("compilerSpawn");
    reporter.studio(serde_json::json!({"cranposeDev":"compiler", "pid":child.id()}));
    let (reports, compiler) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        pump(
            stdout,
            workspace.source_maps(),
            reports.clone(),
            reporter.clone(),
        );
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, workspace.source_maps(), reports, reporter.clone());
    }
    let changes = ChangeQueue::new(BatchPolicy {
        quiet: Duration::from_millis(60),
        max_delay: Duration::from_millis(240),
        capacity: 4096,
    });
    let pending = changes.clone();
    let root = workspace.original.clone();
    let target_directory = metadata.target_directory.clone();
    let mut watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) if event.need_rescan() => pending.invalidate(),
            Ok(event) if !matches!(event.kind, notify::EventKind::Access(_)) => {
                for path in event.paths {
                    if let Some(relative) = relevant_path(&root, &target_directory, path) {
                        pending.push(relative);
                    }
                }
            }
            Ok(_) => {}
            Err(_) => pending.invalidate(),
        })?;
    if options.watch {
        watcher.watch(&workspace.original, notify::RecursiveMode::Recursive)?;
        // Edits saved while the private copy was prepared precede the watcher.
        for (relative, source) in &workspace.sources {
            if fs::read_to_string(workspace.original.join(relative))
                .ok()
                .as_ref()
                != Some(source)
            {
                changes.push(relative.clone());
            }
        }
    }
    let mut dirty = BTreeSet::new();
    // Value updates change `workspace.sources` only; interfaces compare with compiled code.
    let mut compiled = compiled_sources(&workspace.sources);
    let mut rebuild = Rebuild::default();
    // Once the running process cannot follow its sources, only a rebuild helps.
    let mut stale: Option<String> = None;
    let mut patches = Patches::default();
    // First source write of the patch in flight, for the end-to-end latency event.
    let mut patch_started: Option<Instant> = None;
    let mut resend: Option<Instant> = None;
    let mut outcome = SessionOutcome::Stopped;
    // A failed compiler run still ends cleanly: keep the workspace reusable.
    let mut failure: Option<String> = None;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                failure = Some(format!("development compiler exited with {status}"));
            }
            break;
        }
        let mut patch_finished = false;
        while let Ok(report) = compiler.try_recv() {
            let building = patches.building;
            let reset_timer = matches!(
                report,
                Compiler::BuildFailed { .. } | Compiler::PatchFailed(_)
            );
            let patched = match &report {
                Compiler::Patched(message) => Some(message.clone()),
                _ => None,
            };
            let outcome = patches.report(report);
            patch_finished |= building && !patches.building;
            if reset_timer {
                patch_started = None;
            }
            if let Some(message) = patched {
                let elapsed = patch_started.take().map(|start| start.elapsed());
                if reporter.json {
                    reporter.status("patched", patched_message(&message, elapsed));
                }
            }
            let Some(outcome) = outcome else {
                continue;
            };
            let (Outcome::Unbuilt(reason) | Outcome::Behind(reason)) = &outcome else {
                resend = Some(Instant::now() + RESEND_DELAY);
                continue;
            };
            if stale.is_none() {
                reporter.status("restartRequired", reason.as_str());
                rebuild.request(reason, Instant::now() + REBUILD_DELAY);
            }
            if let (Outcome::Behind(reason), None) = (outcome, &stale) {
                stale = Some(reason);
            }
        }
        if let Some(reason) = rebuild.due(Instant::now()) {
            reporter.status("rebuildRequired", reason);
            if options.auto_rebuild {
                outcome = SessionOutcome::RebuildRequired;
                break;
            }
        }
        if stale.is_none() && resend.take_if(|at| Instant::now() >= *at).is_some() {
            for relative in patches.unsent() {
                if let Some(source) = workspace.sources.get(relative) {
                    workspace.write_source(relative, &patches.resent_source(relative, source))?;
                }
            }
            patches.resent();
        }
        let wait = if patch_finished && !dirty.is_empty() {
            Duration::ZERO
        } else {
            Duration::from_millis(100)
        };
        let batch = changes.take(wait);
        if batch.is_none() && !patch_finished {
            continue;
        }
        let invalidated = batch.as_ref().is_some_and(|batch| batch.invalidated);
        if let Some(batch) = batch {
            dirty.extend(batch.items);
        }
        if dirty.is_empty() && !invalidated {
            continue;
        }
        if stale.is_none() && invalidated {
            stale = Some("File watcher lost changes".into());
        }
        if stale.is_none() && dirty.len() > 4096 {
            stale = Some("Too many pending changes".into());
        }
        if let Some(reason) = &stale {
            dirty.clear();
            reporter.status("restartRequired", reason.as_str());
            rebuild.request(reason, Instant::now() + REBUILD_DELAY);
            continue;
        }
        if patches.building {
            continue;
        }
        let decisions: Vec<_> = dirty
            .iter()
            .map(|relative| {
                let change = change(&workspace, &compiled, relative, options.hot_reload);
                (relative.clone(), change)
            })
            .collect();
        let mut invalid = false;
        for (_, change) in &decisions {
            if let Change::Invalid(error) = change {
                reporter.status("error", error.as_str());
                invalid = true;
            }
        }
        if invalid {
            // Keep the syntax error visible; a rebuild waits for a parseable source.
            rebuild.cancel();
            reporter.status("restartRequired", "Fix the syntax error to continue");
            continue;
        }
        if let Some(reason) = decisions.iter().find_map(|(_, change)| match change {
            Change::Restart(reason) => Some(reason),
            _ => None,
        }) {
            reporter.status("restartRequired", reason.as_str());
            rebuild.request(reason, Instant::now() + REBUILD_DELAY);
            continue;
        }
        rebuild.cancel();
        // The next patch builds the current sources, including those of a dropped one.
        resend = None;
        dirty.clear();
        for (relative, change) in decisions {
            let (source, catalog) = match change {
                Change::Values { source, catalog } => (source, Some(catalog)),
                Change::Compile(source) => (source, None),
                _ => continue,
            };
            if let Some(catalog) = catalog
                && let Some(bridge) = &mut live_values
            {
                let request = cranpose_plugin_authoring::runtime::Update {
                    file: relative.to_string_lossy().replace('\\', "/"),
                    schema: catalog.schema,
                    revision: SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64,
                    values: catalog
                        .literals
                        .into_iter()
                        .map(|v| cranpose_plugin_authoring::runtime::Value {
                            id: v.id,
                            kind: v.kind,
                            value: v.value,
                        })
                        .collect(),
                };
                if let Ok(reply) = bridge.exchange(
                    &serde_json::to_string(&request)?,
                    Duration::from_millis(500),
                ) && serde_json::from_str::<serde_json::Value>(&reply)
                    .is_ok_and(|v| v["accepted"] == true)
                {
                    workspace.sources.insert(relative, source);
                    reporter.status("valuesApplied", "Values updated");
                    continue;
                }
            }
            reporter.status("patching", "Compiling the change");
            patch_started.get_or_insert(Instant::now());
            workspace.write_source(&relative, &source)?;
            workspace.sources.insert(relative.clone(), source.clone());
            patches.started(&relative);
            compiled.insert(relative, source.into());
        }
    }
    child
        .terminate(Duration::from_millis(500))
        .context("stop development compiler")?;
    if let Some(cache) = dependency_cache
        && let Err(error) = cache.save()
    {
        eprintln!("Development dependency cache not saved: {error}");
    }
    if let Some(lease) = lease {
        match child.wait_for_tree_exit(Duration::from_millis(200)) {
            Ok(true) => {
                if let Err(error) = lease.complete() {
                    eprintln!("Development workspace not reusable: {error}");
                }
            }
            Ok(false) => {
                eprintln!("Development workspace abandoned: processes have not finished exiting")
            }
            Err(error) => eprintln!("Development workspace exit could not be confirmed: {error}"),
        }
    } else if !options.hot_reload
        && matches!(
            child.wait_for_tree_exit(Duration::from_millis(200)),
            Ok(true)
        )
    {
        let _ = fs::remove_dir_all(&directory);
    }
    match failure {
        Some(failure) => Err(anyhow::anyhow!(failure)),
        None => Ok(outcome),
    }
}

/// Reject build/IDE noise before it can allocate queue entries or reset debounce.
/// Keep lexical paths for removals and atomic renames; canonicalize only relevant files.
fn relevant_path(
    root: &std::path::Path,
    target: &std::path::Path,
    path: PathBuf,
) -> Option<PathBuf> {
    let root = plain_path(root.to_path_buf());
    let target = plain_path(target.to_path_buf());
    let path = plain_path(path);
    let relative = path.strip_prefix(&root).ok()?;
    if path.starts_with(&target) || crate::workspace::ignored_path(relative) {
        return None;
    }
    if !relative.extension().is_some_and(|extension| {
        matches!(
            extension.to_str(),
            Some(
                "rs" | "toml"
                    | "wgsl"
                    | "lock"
                    | "json"
                    | "ron"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "svg"
                    | "ttf"
                    | "otf"
            )
        )
    }) {
        return None;
    }
    let path = plain_path(path.canonicalize().unwrap_or(path));
    let relative = path.strip_prefix(&root).ok()?;
    if path.starts_with(&target) || crate::workspace::ignored_path(relative) {
        return None;
    }
    Some(relative.to_owned())
}

fn pump(
    reader: impl std::io::Read + Send + 'static,
    maps: Vec<(PathBuf, PathBuf)>,
    reports: mpsc::Sender<Compiler>,
    reporter: Reporter,
) {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            reporter.output(map_output(&line, &maps));
            if let Some(report) = compiler_report(&line) {
                let _ = reports.send(report);
            }
        }
    });
}

/// Hot-patch outcomes reported by `dx serve --json-output`.
#[derive(Debug, PartialEq)]
pub(crate) enum Compiler {
    CompileError,
    /// Workspace dependency crates report their diagnostics inside this message.
    BuildFailed {
        compile_error: bool,
    },
    Patched(String),
    PatchFailed(String),
    /// The compiler dropped a patch before building it: the preview had not
    /// connected to it yet.
    Unconnected,
}

pub(crate) fn compiler_report(line: &str) -> Option<Compiler> {
    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if (value["$message_type"] == "diagnostic" && value["level"] == "error")
        || (value["reason"] == "compiler-message" && value["message"]["level"] == "error")
    {
        return Some(Compiler::CompileError);
    }
    let message = plain(value["message"].as_str()?);
    let failure = |detail: &str| {
        let detail = detail.lines().next().unwrap_or_default();
        Compiler::PatchFailed(format!(
            "Hot patch failed: {}",
            detail.chars().take(160).collect::<String>()
        ))
    };
    match value["level"].as_str()? {
        "INFO" if message.starts_with("Hot-patching:") => Some(Compiler::Patched(message)),
        "INFO" if message.starts_with("Starting full rebuild") => Some(failure(
            message.trim_start_matches("Starting full rebuild: "),
        )),
        "ERROR" if message.contains("Build failed") => Some(Compiler::BuildFailed {
            compile_error: message.contains(r#""level":"error""#),
        }),
        "ERROR" if message.starts_with("Failed to hot-patch app") => Some(failure(
            message.trim_start_matches("Failed to hot-patch app: "),
        )),
        "WARN" if message.starts_with("No clients to hotreload") => Some(failure(NOT_CONNECTED)),
        "WARN" if message.starts_with("Ignoring hotpatch since there is no ASLR reference") => {
            Some(Compiler::Unconnected)
        }
        // After a failed first build, the compiler has no base to patch and waits forever.
        "WARN" if message.starts_with("Ignoring patch rebuild") => {
            Some(Compiler::PatchFailed("Previous build failed".into()))
        }
        _ => None,
    }
}

/// The `patched` event's message: dx's own timing plus the end-to-end latency
/// from the first source write.
fn patched_message(message: &str, elapsed: Option<Duration>) -> String {
    match elapsed {
        Some(elapsed) => format!("{message} ({:.1}s end to end)", elapsed.as_secs_f64()),
        None => message.to_owned(),
    }
}

fn plain(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            characters.by_ref().find(|c| c.is_ascii_alphabetic());
        } else {
            output.push(character);
        }
    }
    output
}

/// Only failures of the patch mechanism, not compile errors in edited code, need a
/// rebuild: a failed patch leaves the running process behind its sources.
#[derive(Default)]
pub(crate) struct Patches {
    building: bool,
    compile_error: bool,
    /// Sources written since the last patch, written again when the patch is dropped.
    written: BTreeSet<PathBuf>,
    /// Patches dropped in a row because the preview had not connected.
    unconnected: u32,
}
impl Patches {
    /// Dropped patches in a row before the preview counts as not connected:
    /// five seconds of [`RESEND_DELAY`].
    pub(crate) const UNCONNECTED_LIMIT: u32 = 50;

    pub(crate) fn started(&mut self, relative: &Path) {
        self.building = true;
        self.written.insert(relative.to_owned());
    }
    /// The sources of a dropped patch.
    pub(crate) fn unsent(&self) -> impl Iterator<Item = &Path> {
        self.written.iter().map(PathBuf::as_path)
    }
    /// `source` as written again for a dropped patch. The compiler took the
    /// dropped text as its own before it dropped the patch, so the same text
    /// would look unchanged to it and build nothing. A Rust file gains an item
    /// that differs on each attempt.
    pub(crate) fn resent_source<'a>(&self, relative: &Path, source: &'a str) -> Cow<'a, str> {
        if relative
            .extension()
            .is_some_and(|extension| extension == "rs")
        {
            Cow::Owned(format!("{source}\nconst _: u32 = {};\n", self.unconnected))
        } else {
            Cow::Borrowed(source)
        }
    }
    pub(crate) fn resent(&mut self) {
        self.building = true;
    }
    pub(crate) fn report(&mut self, report: Compiler) -> Option<Outcome> {
        match report {
            Compiler::CompileError => {
                self.compile_error = true;
                None
            }
            Compiler::Patched(_) => {
                *self = Self::default();
                None
            }
            Compiler::BuildFailed { compile_error } => {
                let failed = self.building && !self.compile_error && !compile_error;
                *self = Self::default();
                failed.then(|| Outcome::Unbuilt("Hot patch could not be built".into()))
            }
            Compiler::PatchFailed(reason) => Some(Outcome::Behind(reason)),
            Compiler::Unconnected => {
                self.building = false;
                self.unconnected += 1;
                if self.unconnected > Self::UNCONNECTED_LIMIT {
                    *self = Self::default();
                    return Some(Outcome::Behind(format!(
                        "Hot patch failed: {NOT_CONNECTED}"
                    )));
                }
                Some(Outcome::Unsent)
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    /// No patch was built; a later successful patch still catches up.
    Unbuilt(String),
    /// A built patch was not loaded; the process no longer follows its sources.
    Behind(String),
    /// The compiler dropped the patch unbuilt; its sources are to be written again.
    Unsent,
}

/// A rebuild request waits until edits needing a new process have been quiet.
#[derive(Default)]
pub(crate) struct Rebuild(Option<(String, Instant)>);
impl Rebuild {
    pub(crate) fn request(&mut self, reason: &str, at: Instant) {
        self.0 = Some((reason.to_owned(), at));
    }
    pub(crate) fn cancel(&mut self) {
        self.0 = None;
    }
    pub(crate) fn due(&mut self, now: Instant) -> Option<String> {
        if self.0.as_ref().is_some_and(|(_, at)| now >= *at) {
            self.0.take().map(|(reason, _)| reason)
        } else {
            None
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Change {
    Unchanged,
    Values { source: String, catalog: Catalog },
    Compile(String),
    Restart(String),
    Invalid(String),
}

pub(crate) struct CompiledSource {
    source: String,
    schema: OnceCell<Option<String>>,
}

impl From<String> for CompiledSource {
    fn from(source: String) -> Self {
        Self {
            source,
            schema: OnceCell::new(),
        }
    }
}

impl CompiledSource {
    fn schema(&self) -> Option<&str> {
        self.schema
            .get_or_init(|| {
                Catalog::parse(&self.source)
                    .ok()
                    .map(|catalog| catalog.schema)
            })
            .as_deref()
    }
}

fn compiled_sources(sources: &BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, CompiledSource> {
    sources
        .iter()
        .map(|(path, source)| (path.clone(), source.clone().into()))
        .collect()
}

/// Decides how one saved file reaches the running process. `compiled` holds the
/// sources last written to the private workspace; `workspace.sources` also
/// follows value updates, which never change the compiled program.
pub(crate) fn change(
    workspace: &DevWorkspace,
    compiled: &BTreeMap<PathBuf, CompiledSource>,
    relative: &Path,
    hot_reload: bool,
) -> Change {
    let name = relative.to_string_lossy().replace('\\', "/");
    let path = workspace.original.join(relative);
    if relative
        .extension()
        .is_none_or(|extension| extension != "rs")
    {
        return match (fs::read(&path), workspace.files.get(relative)) {
            (Ok(bytes), Some(digest)) if Sha256::digest(&bytes).as_slice() == digest.as_slice() => {
                Change::Unchanged
            }
            (Err(_), None) if !workspace.directory.join(relative).exists() => Change::Unchanged,
            (Err(_), _) => Change::Restart(format!("`{name}` removed")),
            _ => Change::Restart(format!("`{name}` changed")),
        };
    }
    let applied = workspace.sources.get(relative);
    let Ok(next) = fs::read_to_string(&path) else {
        return match applied {
            Some(_) => Change::Restart(format!("`{name}` removed")),
            None => Change::Unchanged,
        };
    };
    if applied == Some(&next) {
        return Change::Unchanged;
    }
    if relative.file_name().is_some_and(|file| file == "build.rs") {
        return Change::Restart(format!("`{name}` changed"));
    }
    let Some(previous) = compiled.get(relative) else {
        // A new module is compiled only after a changed `mod` item rebuilds the preview.
        return if hot_reload {
            Change::Compile(next)
        } else {
            Change::Restart(format!("`{name}` added"))
        };
    };
    // Literal edits keep the compiled schema, even when they move later columns.
    if hot_reload
        && let Ok(catalog) = Catalog::parse(&next)
        && previous.schema() == Some(catalog.schema.as_str())
        && !catalog.literals.is_empty()
    {
        return Change::Values {
            source: next,
            catalog,
        };
    }
    match classify(&previous.source, &next) {
        ReloadDecision::Unchanged => Change::Unchanged,
        ReloadDecision::Patch if hot_reload => Change::Compile(next),
        ReloadDecision::Patch => Change::Restart(format!("`{name}` changed")),
        ReloadDecision::Restart(reason) => Change::Restart(reason),
        ReloadDecision::Invalid(error) => Change::Invalid(format!("{name}: {error}")),
    }
}

fn map_output(line: &str, maps: &[(PathBuf, PathBuf)]) -> String {
    fn replace(text: &str, maps: &[(PathBuf, PathBuf)]) -> String {
        maps.iter()
            .fold(text.to_owned(), |text, (private, original)| {
                text.replace(
                    private.to_string_lossy().as_ref(),
                    original.to_string_lossy().as_ref(),
                )
            })
    }
    fn visit(value: &mut serde_json::Value, maps: &[(PathBuf, PathBuf)]) {
        match value {
            serde_json::Value::String(text) => *text = replace(text, maps),
            serde_json::Value::Array(values) => {
                values.iter_mut().for_each(|value| visit(value, maps))
            }
            serde_json::Value::Object(values) => {
                values.values_mut().for_each(|value| visit(value, maps))
            }
            _ => {}
        }
    }
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) {
        visit(&mut value, maps);
        value.to_string()
    } else {
        replace(line, maps)
    }
}

#[cfg(test)]
#[path = "../tests/unit/runner.rs"]
mod tests;
