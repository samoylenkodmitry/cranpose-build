//! The web platform's page: served from a directory, and opened in headless
//! Chrome to record the pipelines its first screen draws with. A release build
//! embeds that record (`CRANPOSE_FIRST_SCREEN_PIPELINES`), and on WebGL the
//! page then builds those pipelines as it starts, so the browser compiles them
//! while the page composes its first screen. Beside its wasm the page then
//! fetches the exact GLSL of those WebGL stages (`first_screen_glsl.txt`),
//! which [`GlslWriter`] writes. On WebGPU it fetches what its first screen
//! creates on the device ([`WebGpuRecorder`]).
use crate::{Cancellation, first_screen_code::RunCode, process, tools};
use anyhow::{Context, Result, bail, ensure};
use cargo_metadata::{Metadata, Package};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, ErrorKind, Write},
    net::{TcpListener, TcpStream},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

/// A directory served over HTTP on a free port of this computer until dropped.
pub struct Site {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Site {
    pub fn serve(root: &Path) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let root = root.to_owned();
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let root = root.clone();
                        thread::spawn(move || {
                            let _ = respond(stream, &root);
                        });
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            port,
            stop,
            thread: Some(thread),
        })
    }

    /// The address of `page`, a path relative to the served directory.
    pub fn url(&self, page: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.port,
            page.trim_start_matches('/')
        )
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn respond(stream: TcpStream, root: &Path) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
    }
    let target = request.split_whitespace().nth(1).unwrap_or("/");
    let path = target.split(['?', '#']).next().unwrap_or("/");
    let file = served_file(root, path);
    let mut stream = stream;
    match file.and_then(|file| fs::read(&file).ok().map(|body| (file, body))) {
        Some((file, body)) => {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                content_type(&file),
                body.len()
            )?;
            stream.write_all(&body)?;
        }
        None => stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?,
    }
    stream.flush()?;
    Ok(())
}

/// The file under `root` that the request path `path` names; `None` for one
/// that leaves `root`. A directory serves its `index.html`.
pub fn served_file(root: &Path, path: &str) -> Option<PathBuf> {
    let relative = PathBuf::from(percent_decode(path.trim_start_matches('/'))?);
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let file = root.join(relative);
    if file.is_dir() {
        Some(file.join("index.html"))
    } else {
        Some(file)
    }
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn content_type(file: &Path) -> &'static str {
    match file.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("css") => "text/css",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Chrome or Chromium: `CHROME` when set, else a usual installation.
pub fn find_chrome() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHROME").map(PathBuf::from) {
        return path.is_file().then_some(path);
    }
    let mut candidates = Vec::new();
    if cfg!(target_os = "macos") {
        for root in [Some(PathBuf::from("/")), tools::home()]
            .into_iter()
            .flatten()
        {
            candidates
                .push(root.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
            candidates.push(root.join("Applications/Chromium.app/Contents/MacOS/Chromium"));
        }
    }
    if cfg!(windows) {
        for variable in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(variable).map(PathBuf::from) {
                candidates.push(root.join("Google/Chrome/Application/chrome.exe"));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file()).or_else(|| {
        [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ]
        .into_iter()
        .find_map(tools::find)
    })
}

/// A viewport a first screen is recorded at.
struct Viewport {
    width: u32,
    height: u32,
    scale: f64,
    mobile: bool,
    user_agent: Option<&'static str>,
}

/// A phone's viewport, with its user agent, and a desktop's window on a dense
/// screen and on a plain one. An app may smooth its edges with other pipelines on
/// a plain screen. The density of 1.5 is nearest to those from 1 to 1.7.
/// Each run has a size of its own: an app and the script of its page pick the
/// framework's pipelines by size alone.
const VIEWPORTS: [Viewport; 3] = [
    Viewport {
        width: 412,
        height: 915,
        scale: 2.625,
        mobile: true,
        user_agent: Some(
            "Mozilla/5.0 (Linux; Android 14; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Mobile Safari/537.36",
        ),
    },
    Viewport {
        width: 1280,
        height: 800,
        scale: 2.0,
        mobile: false,
        user_agent: None,
    },
    Viewport {
        width: 1366,
        height: 768,
        scale: 1.5,
        mobile: false,
        user_agent: None,
    },
];

/// How long a page may take to record its first screen. A build machine without
/// a GPU draws the page on its CPU: the showcase's heavy shaders then compile
/// for 13 s on an idle machine, and for longer than a minute on a busy one.
const RECORD_TIMEOUT: Duration = Duration::from_secs(240);

/// What a page's first screen drew with, as its recording runs left it.
#[derive(Debug)]
pub struct FirstScreen {
    /// The pipelines of each run, one set after another, as the page's build
    /// embeds them (`CRANPOSE_FIRST_SCREEN_PIPELINES`).
    pub pipelines: Vec<u8>,
    /// The WebGL stages the runs built their pipelines with, a line each.
    pub stages: BTreeSet<String>,
}

impl FirstScreen {
    /// The stages as `cranpose-first-screen-glsl` reads them: a line each, in
    /// order.
    pub fn stage_list(&self) -> String {
        self.stages
            .iter()
            .map(|stage| format!("{stage}\n"))
            .collect()
    }
}

/// Opens `page` of the site in `root` in headless Chrome at a phone's and
/// two desktops' viewports, on WebGL and on the backend the page picks itself,
/// and returns the first screens it recorded. A run that records the
/// pipelines an earlier one did, as one on a Chrome without WebGPU does,
/// adds no pipelines.
pub fn record_first_screen(
    root: &Path,
    page: &str,
    cancel: &Cancellation,
    mut log: impl FnMut(&str),
) -> Result<FirstScreen> {
    let chrome =
        find_chrome().context("Chrome or Chromium is missing; set CHROME to its executable")?;
    let site = Site::serve(root)?;
    let own = site.url(page);
    let gl = format!("{own}?backend=gl");
    let mut sets: Vec<Vec<u8>> = Vec::new();
    let mut stages = BTreeSet::new();
    for viewport in &VIEWPORTS {
        for (url, backend) in [(gl.as_str(), "WebGL"), (own.as_str(), "its own backend")] {
            cancel.check()?;
            let mut browser = Browser::launch(&chrome, viewport)?;
            browser.open(url, viewport, "", cancel)?;
            let (set, listed) = browser.first_screen()?;
            let recorded = sets.contains(&set);
            log(&format!(
                "First screen at {}x{}, density {}, on {backend}: {} bytes of pipeline records{}, {} WebGL stages",
                viewport.width,
                viewport.height,
                viewport.scale,
                set.len(),
                if recorded { ", recorded already" } else { "" },
                listed.len()
            ));
            if !recorded {
                sets.push(set);
            }
            stages.extend(listed);
        }
    }
    Ok(FirstScreen {
        pipelines: sets.concat(),
        stages,
    })
}

/// The script that records what a page's first screen creates on its WebGPU
/// device. The app's own Cranpose version holds it, beside the snippet that
/// reads what it records. The page then creates those objects before its wasm
/// runs.
#[derive(Debug)]
pub struct WebGpuRecorder {
    script: String,
}

impl WebGpuRecorder {
    const FILE: &str = "src/web/record_first_screen_webgpu.js";
    const NAME: &str = "globalThis.__cranposeFirstScreenRecorder";

    /// The recorder of the Cranpose version that the app's web build resolves
    /// ([`GlslWriter::find`]). `None` when that version has no recorder.
    pub fn find(
        manifest: &Path,
        cargo_args: &[String],
        cancel: &Cancellation,
    ) -> Result<Option<Self>> {
        let script = web_packages(manifest, cargo_args, cancel)?
            .into_iter()
            .filter(|package| package.name.as_str() == "cranpose")
            .filter_map(|package| Some(package.manifest_path.parent()?.join(Self::FILE)))
            .find(|script| script.is_file());
        script
            .map(|script| {
                Ok(Self {
                    script: fs::read_to_string(&script)
                        .with_context(|| format!("Read {script}"))?,
                })
            })
            .transpose()
    }

    /// Adds what the open page created on WebGPU to `records` and returns them
    /// joined. `None` when the page drew on WebGL.
    fn read(
        &self,
        browser: &mut Browser,
        records: &mut Vec<String>,
    ) -> Result<Option<WebGpuScreens>> {
        let record = browser.json(&format!("{}.recorded()", Self::NAME))?;
        if record == "null" {
            return Ok(None);
        }
        records.push(record);
        let joined = browser.json(&format!("{}.joined([{}])", Self::NAME, records.join(",")))?;
        Ok(Some(serde_json::from_str(&joined)?))
    }
}

/// What the first screens of a finished page did, as its recording runs left
/// it.
#[derive(Debug, Default)]
pub struct FirstScreenWork {
    /// What they created on WebGPU. `None` when no page drew there.
    pub webgpu: Option<WebGpuScreens>,
    /// The code of the page's module that they ran.
    pub code: RunCode,
}

/// How long a recording run goes on after its first screen: the frames that
/// follow share the first second of a page.
const AFTER_FIRST_SCREEN: Duration = Duration::from_millis(1500);

/// Opens `page` of the site in `root` as [`record_first_screen`] does, and
/// returns what its first screens did. The page is a build that holds its first
/// screen's pipelines, with a [`MarkedModule`] in the place of its module.
///
/// [`MarkedModule`]: crate::first_screen_code::MarkedModule
pub fn record_first_screen_work(
    root: &Path,
    page: &str,
    recorder: Option<&WebGpuRecorder>,
    cancel: &Cancellation,
) -> Result<FirstScreenWork> {
    let chrome = find_chrome().context("Chrome or Chromium is missing")?;
    let site = Site::serve(root)?;
    let own = site.url(page);
    let script = format!(
        "{}\n{}",
        RunCode::keeper(),
        recorder.map_or("", |recorder| &recorder.script)
    );
    // A page finds an object by the JSON text of its description, so the
    // records stay the text that the page wrote, with its order of keys.
    let mut records = Vec::new();
    let mut work = FirstScreenWork::default();
    for viewport in &VIEWPORTS {
        for url in [&format!("{own}?backend=gl"), &own] {
            cancel.check()?;
            let mut browser = Browser::launch(&chrome, viewport)?;
            browser.open(url, viewport, &script, cancel)?;
            thread::sleep(AFTER_FIRST_SCREEN);
            if let Some(recorder) = recorder
                && let Some(screens) = recorder.read(&mut browser, &mut records)?
            {
                work.webgpu = Some(screens);
            }
            let marks = browser.evaluate(&RunCode::reader())?;
            work.code
                .add(marks.as_str().context("The page's marks are not text")?)?;
        }
    }
    Ok(work)
}

/// What a page's first screens create on WebGPU, as its [`WebGpuRecorder`]
/// joins them: the file that the page fetches beside its wasm, and the line of
/// its script that says so.
#[derive(Debug, Deserialize)]
pub struct WebGpuScreens {
    file: String,
    text: String,
    marker: String,
    replacement: String,
}

impl WebGpuScreens {
    /// Writes the file into `pkg` and has the page's script fetch it. Returns
    /// the file's name.
    pub fn embed(&self, pkg: &Path) -> Result<&str> {
        let scripts = replace_in_snippets(pkg, &self.marker, &self.replacement)?;
        ensure!(scripts > 0, "No script of the page reads {}", self.file);
        fs::write(pkg.join(&self.file), &self.text)?;
        Ok(&self.file)
    }
}

/// Makes the page in `pkg` fetch its `first_screen_glsl.txt` as it loads: the
/// scripts under `snippets/` that Cranpose's web build writes hold the switch.
/// Without it the page's module fetches the file once it runs, which is too
/// late to link the first screen's programs while the module loads. A script
/// without the switch stays as it is.
pub fn fetch_first_screen_glsl_ahead(pkg: &Path) -> Result<()> {
    replace_in_snippets(
        pkg,
        "let __cranposeFirstScreenGlsl = false;",
        "let __cranposeFirstScreenGlsl = true;",
    )?;
    Ok(())
}

/// Puts `new` in the place of `old` in the scripts under `snippets/` of `pkg`
/// and returns how many scripts held it.
fn replace_in_snippets(pkg: &Path, old: &str, new: &str) -> Result<usize> {
    let snippets = pkg.join("snippets");
    if !snippets.is_dir() {
        return Ok(0);
    }
    let mut count = 0;
    for package in fs::read_dir(snippets)? {
        let package = package?.path();
        if !package.is_dir() {
            continue;
        }
        for script in fs::read_dir(package)? {
            let script = script?.path();
            if script
                .extension()
                .is_some_and(|extension| extension == "js")
            {
                let text = fs::read_to_string(&script)?;
                if text.contains(old) {
                    fs::write(&script, text.replace(old, new))?;
                    count += 1;
                }
            }
        }
    }
    Ok(count)
}

/// The packages that `cargo metadata` resolves for the app at `manifest` with
/// `cargo_args`, the Cargo arguments of its web build.
fn web_packages(
    manifest: &Path,
    cargo_args: &[String],
    cancel: &Cancellation,
) -> Result<Vec<Package>> {
    let mut command = Command::new(tools::tool("cargo")?);
    command
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(manifest)
        .args(cargo_args);
    tools::apply_environment(&mut command)?;
    let metadata: Metadata = serde_json::from_str(&process::capture(command, cancel)?)?;
    Ok(metadata.packages)
}

/// The program that writes the exact GLSL of a page's first screen's WebGL
/// stages: `cranpose-first-screen-glsl` of the Cranpose package that has it
/// among the packages the app's web build resolves. Its shaders are the
/// page's own, so the page takes the file it writes.
#[derive(Debug)]
pub struct GlslWriter {
    manifest: PathBuf,
    offline: bool,
}

impl GlslWriter {
    const PROGRAM: &str = "cranpose-first-screen-glsl";

    /// The writer of the Cranpose version that `cargo metadata` resolves for
    /// the app at `manifest` with `cargo_args`, the Cargo arguments of its web
    /// build. `None` when that version has no writer.
    pub fn find(
        manifest: &Path,
        cargo_args: &[String],
        cancel: &Cancellation,
    ) -> Result<Option<Self>> {
        Ok(web_packages(manifest, cargo_args, cancel)?
            .iter()
            .find(|package| {
                package
                    .targets
                    .iter()
                    .any(|target| target.is_bin() && target.name == Self::PROGRAM)
            })
            .map(|package| Self {
                manifest: package.manifest_path.clone().into_std_path_buf(),
                offline: cargo_args.iter().any(|arg| arg == "--offline"),
            }))
    }

    /// Empties `target_dir` when the program of another manifest built into it.
    /// Cargo never looks for changes in the files of its home. It would keep
    /// the shaders of the last Cranpose revision, whose file the page refuses.
    fn take_target_dir(&self, target_dir: &Path) -> Result<()> {
        let owner = target_dir.join("manifest-path.txt");
        let manifest = self.manifest.to_string_lossy();
        if fs::read_to_string(&owner).is_ok_and(|last| last == manifest) {
            return Ok(());
        }
        if target_dir.exists() {
            fs::remove_dir_all(target_dir)
                .with_context(|| format!("Could not empty {}", target_dir.display()))?;
        }
        fs::create_dir_all(target_dir)?;
        fs::write(&owner, manifest.as_bytes())
            .with_context(|| format!("Could not write {}", owner.display()))
    }

    /// Writes `out` from `stages`, a file of the stages a line each. The
    /// program builds into `target_dir` with the lock file of its own
    /// workspace, the one its Cranpose version was released with. The directory
    /// belongs to the program: a program from another place empties it first.
    pub fn write(
        &self,
        stages: &Path,
        out: &Path,
        target_dir: &Path,
        cancel: &Cancellation,
        log: impl FnMut(&str),
    ) -> Result<()> {
        self.take_target_dir(target_dir)?;
        let mut command = Command::new(tools::tool("cargo")?);
        command
            .args(["run", "--locked", "--manifest-path"])
            .arg(&self.manifest)
            .args(["--bin", Self::PROGRAM, "--target-dir"])
            .arg(target_dir);
        if self.offline {
            command.arg("--offline");
        }
        command.arg("--").arg(stages).arg(out);
        tools::apply_environment(&mut command)?;
        process::execute(command, Duration::from_secs(1800), cancel, log)
    }
}

struct Browser {
    child: Child,
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    /// The last error that the page wrote to its console or threw.
    page_error: Option<String>,
    _profile: tempfile::TempDir,
}

impl Browser {
    fn launch(chrome: &Path, viewport: &Viewport) -> Result<Self> {
        let profile = tempfile::Builder::new()
            .prefix("cranpose-chrome-")
            .tempdir()?;
        let mut child = Command::new(chrome)
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                // Without these Chrome on a Linux machine waits for a desktop
                // keyring and never loads a page.
                "--password-store=basic",
                "--use-mock-keychain",
                // Without it Chrome 159 and later has no WebGL on a machine
                // without a GPU, as most build machines are.
                "--enable-unsafe-swiftshader",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg(format!(
                "--window-size={},{}",
                viewport.width, viewport.height
            ))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Start {}", chrome.display()))?;
        let socket = match page_socket(&mut child, profile.path()) {
            Ok(socket) => socket,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.context("Chrome did not answer on its debugging port"));
            }
        };
        let mut browser = Self {
            child,
            socket,
            next_id: 0,
            page_error: None,
            _profile: profile,
        };
        browser.call("Page.enable", json!({}))?;
        browser.call("Runtime.enable", json!({}))?;
        Ok(browser)
    }

    /// Sends one DevTools command and returns its result.
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.socket.send(Message::text(
            json!({ "id": id, "method": method, "params": params }).to_string(),
        ))?;
        loop {
            let Message::Text(text) = self.socket.read()? else {
                continue;
            };
            let message: Value = serde_json::from_str(text.as_str())?;
            if message["id"].as_u64() != Some(id) {
                if let Some(error) = page_error(&message) {
                    self.page_error = Some(error);
                }
                continue;
            }
            if let Some(error) = message.get("error") {
                bail!("{method}: {error}");
            }
            return Ok(message["result"].clone());
        }
    }

    /// The value of `expression`, or the one its promise gives.
    fn evaluate(&mut self, expression: &str) -> Result<Value> {
        let result = self.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
        )?;
        ensure!(
            result.get("exceptionDetails").is_none(),
            "The page threw: {}",
            result["exceptionDetails"]
        );
        Ok(result["result"]["value"].clone())
    }

    /// The JSON text of what the promise `expression` gives.
    fn json(&mut self, expression: &str) -> Result<String> {
        let text = self.evaluate(&format!("{expression}.then(JSON.stringify)"))?;
        Ok(text.as_str().context("The page gave no JSON")?.to_owned())
    }

    /// Opens `url` in a recording run, with `script` in the page before its
    /// own scripts, and waits until the page left its first screen.
    fn open(
        &mut self,
        url: &str,
        viewport: &Viewport,
        script: &str,
        cancel: &Cancellation,
    ) -> Result<()> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": viewport.width,
                "height": viewport.height,
                "deviceScaleFactor": viewport.scale,
                "mobile": viewport.mobile,
            }),
        )?;
        if let Some(user_agent) = viewport.user_agent {
            self.call(
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": user_agent }),
            )?;
        }
        self.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": format!("globalThis.__cranposeRecordFirstScreen = true;\n{script}") }),
        )?;
        self.call("Page.navigate", json!({ "url": url }))?;
        let started = Instant::now();
        while self.evaluate("globalThis.__cranposeFirstScreenPipelines !== undefined")?
            != Value::Bool(true)
        {
            cancel.check()?;
            if started.elapsed() >= RECORD_TIMEOUT {
                let waited = RECORD_TIMEOUT.as_secs();
                match &self.page_error {
                    Some(error) => bail!(
                        "The page left no first screen within {waited} s. Its last error: {error}"
                    ),
                    None => bail!(
                        "The page left no first screen within {waited} s; is it a Cranpose page?"
                    ),
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// The pipelines of the open page's first screen and the WebGL stages it
    /// built them with.
    fn first_screen(&mut self) -> Result<(Vec<u8>, Vec<String>)> {
        let bytes = self.evaluate("Array.from(globalThis.__cranposeFirstScreenPipelines)")?;
        let pipelines = bytes
            .as_array()
            .context("The page's first screen is not a byte array")?
            .iter()
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|byte| u8::try_from(byte).ok())
                    .context("The page's first screen holds a value that is not a byte")
            })
            .collect::<Result<_>>()?;
        // A page records its stages where it drew on WebGL.
        let listed = self.evaluate("globalThis.__cranposeFirstScreenStages ?? ''")?;
        let stages = listed
            .as_str()
            .context("The page's first screen stages are not text")?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        Ok((pipelines, stages))
    }
}

/// The text of the error that `event`, a DevTools event, tells of: one that the
/// page wrote to its console or threw.
fn page_error(event: &Value) -> Option<String> {
    let params = &event["params"];
    let text = match event["method"].as_str()? {
        "Runtime.consoleAPICalled" if params["type"] == "error" => {
            let argument = &params["args"][0];
            argument["value"]
                .as_str()
                .or_else(|| argument["description"].as_str())?
        }
        "Runtime.exceptionThrown" => {
            let details = &params["exceptionDetails"];
            details["exception"]["description"]
                .as_str()
                .or_else(|| details["text"].as_str())?
        }
        _ => return None,
    };
    Some(text.chars().take(400).collect())
}

/// The DevTools socket of the page Chrome `child` opened, once its profile
/// names the debugging port.
fn page_socket(child: &mut Child, profile: &Path) -> Result<WebSocket<MaybeTlsStream<TcpStream>>> {
    let started = Instant::now();
    let page = loop {
        if let Some(status) = child.try_wait()? {
            bail!("Chrome exited with {status}");
        }
        let port = fs::read_to_string(profile.join("DevToolsActivePort"))
            .ok()
            .and_then(|text| {
                text.lines()
                    .next()
                    .and_then(|line| line.parse::<u16>().ok())
            });
        if let Some(port) = port
            && let Ok(mut response) =
                ureq::get(&format!("http://127.0.0.1:{port}/json/list")).call()
            && let Ok(targets) = response.body_mut().read_json::<Vec<Value>>()
            && let Some(url) = targets
                .iter()
                .find(|target| target["type"] == "page")
                .and_then(|target| target["webSocketDebuggerUrl"].as_str())
        {
            break url.to_owned();
        }
        ensure!(
            started.elapsed() < Duration::from_secs(20),
            "no page within 20 s"
        );
        thread::sleep(Duration::from_millis(100));
    };
    let (socket, _) = tungstenite::connect(page.as_str())?;
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    }
    Ok(socket)
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.socket.close(None);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
