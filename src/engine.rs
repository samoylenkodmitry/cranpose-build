use crate::{
    Cancellation, Host, Platform, Request,
    early_request::{FIRST_SCREEN_GLSL, FIRST_SCREEN_WEBGPU},
    first_screen_code::MarkedModule,
    linux_link, process,
    project::Project,
    tools,
    web::record_first_screen_work,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Stage { message: String },
    Log { text: String },
    Artifact { artifact: Artifact },
    Complete { elapsed_ms: u128 },
    Error { message: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub platform: Platform,
    pub path: PathBuf,
    pub executable: Option<PathBuf>,
    pub identifier: String,
    pub sha256: String,
    pub archive: PathBuf,
    /// An iOS device app without a development identity. A device installs it only after
    /// a signing tool such as xtool, AltStore or SideStore signs it for that device.
    #[serde(default)]
    pub needs_device_signing: bool,
}
impl Artifact {
    /// Read a portable artifact manifest beside its application directory.
    pub fn load(path: &Path) -> Result<Self> {
        let mut artifact: Self = serde_json::from_slice(&fs::read(path)?)?;
        let root = path
            .canonicalize()?
            .parent()
            .context("Artifact directory")?
            .to_owned();
        let resolve = |path: &Path| -> Result<PathBuf> {
            ensure!(
                !path.as_os_str().is_empty()
                    && path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "Artifact paths must stay inside their directory"
            );
            Ok(root.join(path))
        };
        artifact.path = resolve(&artifact.path)?;
        artifact.archive = resolve(&artifact.archive)?;
        artifact.executable = artifact.executable.as_deref().map(resolve).transpose()?;
        Ok(artifact)
    }
    fn portable(&self, root: &Path) -> Result<Self> {
        let mut artifact = self.clone();
        artifact.path = self.path.strip_prefix(root)?.to_owned();
        artifact.archive = self.archive.strip_prefix(root)?.to_owned();
        artifact.executable = self
            .executable
            .as_deref()
            .map(|p| p.strip_prefix(root).map(Path::to_owned))
            .transpose()?;
        Ok(artifact)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub platform: Platform,
    pub backend: String,
    pub directory: PathBuf,
    pub program: String,
    pub arguments: Vec<String>,
    /// What the application's last link gets besides, one linker argument each.
    #[serde(default)]
    pub link_arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub expected_binary: Option<PathBuf>,
    pub output_directory: PathBuf,
    pub requirements: Vec<String>,
}

pub fn plan(request: &Request, cancel: &Cancellation) -> Result<Plan> {
    let project = Project::load(request, cancel)?;
    make_plan(&project, request)
}
fn output_root(project: &Project, request: &Request) -> PathBuf {
    request
        .output_dir
        .as_ref()
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                project.root.join(p)
            }
        })
        .unwrap_or_else(|| project.root.join("dist/cranpose"))
}
/// The directory that receives this request's packages, one subdirectory per build.
fn output_directory(project: &Project, request: &Request) -> PathBuf {
    output_root(project, request)
        .join(request.platform.name())
        .join(request.profile())
}
/// Create the output directory. A `.gitignore` in the output root keeps packages out of
/// Git, including the snapshots that GitHub builds push.
pub fn prepare_output(project: &Project, request: &Request) -> Result<PathBuf> {
    let directory = output_directory(project, request);
    fs::create_dir_all(&directory)?;
    let ignore = output_root(project, request).join(".gitignore");
    if !ignore.exists() {
        fs::write(ignore, "*\n")?;
    }
    Ok(directory)
}
fn merged_records_path(project: &Project, request: &Request) -> PathBuf {
    project.target_dir.join("cranpose-shaders").join(format!(
        "{}-{}-first-screen-pipelines.bin",
        request.platform.name(),
        request.profile()
    ))
}

pub(crate) fn resolve_pipeline_records(
    project: &Project,
    request: &Request,
) -> Result<Vec<PathBuf>> {
    request
        .pipeline_records
        .iter()
        .map(|entry| {
            let resolved = if entry.is_absolute() {
                entry.clone()
            } else {
                project.root.join(entry)
            };
            ensure!(
                resolved.is_file(),
                "Pipeline records file {} is missing",
                resolved.display()
            );
            Ok(resolved)
        })
        .collect()
}

pub(crate) fn read_merged_pipeline_records(paths: &[PathBuf]) -> Result<Vec<u8>> {
    let mut merged = Vec::new();
    for path in paths {
        let bytes =
            fs::read(path).with_context(|| format!("Read pipeline records {}", path.display()))?;
        merged.extend_from_slice(&bytes);
    }
    Ok(merged)
}

fn apply_shader_env(
    project: &Project,
    request: &Request,
    environment: &mut BTreeMap<String, String>,
) -> Result<()> {
    // The renderer's build knows the shaders of the framework and of a native
    // app's manifest. A web app's own shaders are in the record of its first
    // screen, so `embed_first_screen` does the strict check of a page.
    if request.strict_shaders && request.platform != Platform::Web {
        environment.insert("CRANPOSE_STRICT_SHADERS".into(), "1".into());
    }
    let records = resolve_pipeline_records(project, request)?;
    if !records.is_empty() {
        let dest = merged_records_path(project, request);
        environment.insert(
            "CRANPOSE_FIRST_SCREEN_PIPELINES".into(),
            dest.display().to_string(),
        );
    }
    Ok(())
}

fn write_supplied_pipeline_records(project: &Project, request: &Request) -> Result<Vec<u8>> {
    let records = resolve_pipeline_records(project, request)?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let merged = read_merged_pipeline_records(&records)?;
    let dest = merged_records_path(project, request);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&dest, &merged)?;
    Ok(merged)
}

fn make_plan(project: &Project, request: &Request) -> Result<Plan> {
    let host = Host::default();
    ensure!(
        request.platform.os() != "ios" || host.os == "macos",
        "iOS builds need a Mac with Xcode. Add --on github to build on a GitHub macOS runner."
    );
    let target = project.config.target(request.platform);
    let backend = request.platform.backend(&host);
    let output_directory = output_directory(project, request);
    if request.platform == Platform::Android {
        let directory = project.root.join(&project.config.android.directory);
        let wrapper = directory.join("gradle/wrapper/gradle-wrapper.jar");
        ensure!(
            wrapper.is_file(),
            "Android needs the Cranpose Gradle project and gradle-wrapper.jar in {}. Use the Showcase starter or configure android.directory.",
            directory.display()
        );
        let task = format!(
            ":{}:assemble{}",
            project.config.android.module,
            if request.release { "Release" } else { "Debug" }
        );
        let mut arguments = vec![
            "-classpath".into(),
            wrapper.display().to_string(),
            "org.gradle.wrapper.GradleWrapperMain".into(),
            "--no-daemon".into(),
            "--console=plain".into(),
            task,
        ];
        if request.offline {
            arguments.push("--offline".into());
        }
        for (key, value) in &project.config.android.properties {
            ensure!(
                !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)),
                "Invalid Gradle property name"
            );
            arguments.push(format!("-P{key}={value}"));
        }
        let mut environment = target.env;
        apply_shader_env(project, request, &mut environment)?;
        return Ok(Plan {
            platform: request.platform,
            backend: backend.into(),
            program: "java".into(),
            arguments,
            link_arguments: Vec::new(),
            directory,
            environment,
            expected_binary: None,
            output_directory,
            requirements: vec![
                "JDK 17+, Android SDK/NDK and accepted SDK licenses".into(),
                "Existing Cranpose Android Gradle wrapper and Cargo lockfile".into(),
            ],
        });
    }
    if request.platform == Platform::Web {
        let mut plan = web_plan(project, request, target, output_directory);
        apply_shader_env(project, request, &mut plan.environment)?;
        return Ok(plan);
    }
    let binary = project.binary(request)?;
    let mut arguments = match backend {
        "cargo-xwin" => vec!["xwin".into(), "build".into()],
        "cargo-zigbuild" => vec!["zigbuild".into()],
        _ => vec!["build".into()],
    };
    arguments.extend([
        "--locked".into(),
        "--manifest-path".into(),
        project.package.manifest_path.to_string(),
        "--package".into(),
        project.package.name.to_string(),
        "--bin".into(),
        binary.clone(),
        "--target".into(),
        request.platform.triple().into(),
        "--target-dir".into(),
        project.target_dir.display().to_string(),
    ]);
    if request.release {
        arguments.push("--release".into());
    }
    if request.offline {
        arguments.push("--offline".into());
    }
    let mut features = target.features;
    let ios = request.platform.os() == "ios";
    if features.is_empty() && ios && project.package.features.contains_key("ios") {
        features.push("ios".into());
    }
    if target.no_default_features.unwrap_or(ios) {
        arguments.push("--no-default-features".into());
    }
    if !features.is_empty() {
        arguments.extend(["--features".into(), features.join(",")]);
    }
    let link_arguments = linux_link::arguments(project, request, backend, &binary, &target.env)?;
    let filename = if request.platform.os() == "windows" {
        format!("{binary}.exe")
    } else {
        binary
    };
    let expected_binary = project
        .target_dir
        .join(request.platform.triple())
        .join(request.profile())
        .join(filename);
    let mut requirements = vec![format!("Rust target {}", request.platform.triple())];
    let mut environment = target.env;
    if backend == "cargo-xwin" {
        requirements.push("LLVM and cargo-xwin; Microsoft SDK/CRT licenses apply".into());
        // Cranpose's x64 renderer links Microsoft's static DirectX shader
        // compiler, which needs ATL's `atls.lib`. cargo-xwin fetches ATL
        // only with XWIN_INCLUDE_ATL, and never into a cache it already
        // filled for the architecture, so the build keeps a cache of its own.
        environment
            .entry("XWIN_INCLUDE_ATL".into())
            .or_insert_with(|| "true".into());
        if std::env::var_os("XWIN_CACHE_DIR").is_none() {
            environment
                .entry("XWIN_CACHE_DIR".into())
                .or_insert_with(|| {
                    crate::tools::managed_root()
                        .join("xwin-atl")
                        .display()
                        .to_string()
                });
        }
    }
    if backend == "cargo-zigbuild" {
        requirements.push("Zig, cargo-zigbuild and any native target libraries/sysroot required by the application".into());
    }
    apply_shader_env(project, request, &mut environment)?;
    Ok(Plan {
        platform: request.platform,
        backend: backend.into(),
        program: backend.into(),
        arguments,
        link_arguments,
        directory: project.root.clone(),
        environment,
        expected_binary: Some(expected_binary),
        output_directory,
        requirements,
    })
}

/// The web page's module through wasm-pack, into the target directory's
/// `cranpose-web/<profile>/pkg`. An application with a `web` feature builds
/// with it and `renderer-wgpu`, without its default features, unless
/// `targets.web` says otherwise.
fn web_plan(
    project: &Project,
    request: &Request,
    target: crate::config::Target,
    output_directory: PathBuf,
) -> Plan {
    let pkg = web_pkg(project, request);
    let mut arguments = vec![
        "build".into(),
        project.root.display().to_string(),
        "--target".into(),
        "web".into(),
        if request.release {
            "--release"
        } else {
            "--dev"
        }
        .into(),
        "--out-dir".into(),
        pkg.display().to_string(),
        "--".into(),
        "--locked".into(),
    ];
    let has_web = project.package.features.contains_key("web");
    let mut features = target.features;
    if features.is_empty() && has_web {
        features.push("web".into());
        if project.package.features.contains_key("renderer-wgpu") {
            features.push("renderer-wgpu".into());
        }
    }
    if target.no_default_features.unwrap_or(has_web) {
        arguments.push("--no-default-features".into());
    }
    if !features.is_empty() {
        arguments.extend(["--features".into(), features.join(",")]);
    }
    if request.offline {
        arguments.push("--offline".into());
    }
    let mut environment = target.env;
    environment.insert(
        "CARGO_TARGET_DIR".into(),
        project.target_dir.display().to_string(),
    );
    Plan {
        platform: request.platform,
        backend: "wasm-pack".into(),
        program: "wasm-pack".into(),
        arguments,
        link_arguments: Vec::new(),
        directory: project.root.clone(),
        environment,
        expected_binary: Some(pkg),
        output_directory,
        requirements: vec![
            "Rust target wasm32-unknown-unknown".into(),
            "wasm-pack".into(),
            "Chrome or Chromium to record the first screen of a release build".into(),
        ],
    }
}

fn web_pkg(project: &Project, request: &Request) -> PathBuf {
    project
        .target_dir
        .join("cranpose-web")
        .join(request.profile())
        .join("pkg")
}

/// Lays the page out in `site`: the page file, `pkg/` and the assets.
fn write_site(project: &Project, pkg: &Path, site: &Path) -> Result<()> {
    fs::create_dir_all(site)?;
    let index = project.root.join(&project.config.web.index);
    ensure!(
        index.is_file(),
        "The web page {} is missing; set web.index in CranposeBuild.toml",
        index.display()
    );
    copy_resource(&index, site)?;
    copy_resource(pkg, site)?;
    for asset in &project.config.app.assets {
        copy_resource(&project.root.join(asset), site)?;
    }
    Ok(())
}

/// The page with the module in `pkg`, for headless Chrome to open, and the
/// name of its HTML file.
fn recording_site(project: &Project, pkg: &Path) -> Result<(tempfile::TempDir, String)> {
    let site = tempfile::Builder::new()
        .prefix("cranpose-web-site-")
        .tempdir()?;
    write_site(project, pkg, site.path())?;
    let page = project
        .config
        .web
        .index
        .file_name()
        .context("Web page name")?
        .to_string_lossy()
        .into_owned();
    Ok((site, page))
}

/// Records the first screen of the page the first build made and builds the
/// module again with it embedded. A recording that fails leaves the first
/// build: the page then builds its first screen's pipelines in its first
/// frame.
fn embed_first_screen(
    project: &Project,
    request: &Request,
    plan: &Plan,
    supplied_records: &[u8],
    cancel: &Cancellation,
    emit: &mut impl FnMut(Event),
) -> Result<()> {
    let pkg = plan.expected_binary.as_ref().context("Expected pkg")?;
    emit(Event::Stage {
        message: "Recording the first screen in headless Chrome".into(),
    });
    let (site, page) = recording_site(project, pkg)?;
    let first_screen = match crate::web::record_first_screen(site.path(), &page, cancel, |text| {
        emit(Event::Log { text: text.into() })
    }) {
        Ok(first_screen) => first_screen,
        Err(error) => {
            cancel.check()?;
            if request.strict_shaders {
                return Err(error.context("Strict shader recording failed for web release"));
            }
            emit(Event::Log {
                text: format!(
                    "The first screen was not recorded ({error:#}); the page builds its pipelines in its first frame."
                ),
            });
            return Ok(());
        }
    };
    let records = pkg.parent().context("pkg directory")?;
    let file = records.join("first_screen_pipelines.bin");
    let mut combined = Vec::with_capacity(supplied_records.len() + first_screen.pipelines.len());
    combined.extend_from_slice(supplied_records);
    combined.extend_from_slice(&first_screen.pipelines);
    fs::write(&file, &combined)?;
    emit(Event::Stage {
        message: "Building web with the first screen's pipelines".into(),
    });
    let mut command = Command::new(tools::tool(&plan.program)?);
    command
        .args(&plan.arguments)
        .current_dir(&plan.directory)
        .envs(&plan.environment)
        .env("CRANPOSE_FIRST_SCREEN_PIPELINES", &file);
    tools::apply_environment(&mut command)?;
    process::execute(command, Duration::from_secs(7200), cancel, |text| {
        emit(Event::Log { text: text.into() })
    })?;
    if !first_screen.stages.is_empty() {
        let stages = records.join("first_screen_stages.txt");
        fs::write(&stages, first_screen.stage_list())?;
        emit(Event::Stage {
            message: "Writing the GLSL of the first screen's WebGL stages".into(),
        });
        if let Err(error) = write_first_screen_glsl(project, plan, &stages, cancel, emit) {
            cancel.check()?;
            if request.strict_shaders {
                return Err(error.context("Strict shader GLSL emission failed for web release"));
            }
            emit(Event::Log {
                text: format!(
                    "The first screen's GLSL was not written ({error:#}); on WebGL the page builds those stages from its templates."
                ),
            });
        }
    }
    emit(Event::Stage {
        message: "Recording what the first screen runs and creates".into(),
    });
    if let Err(error) = write_first_screen_work(project, plan, cancel, emit) {
        cancel.check()?;
        if request.strict_shaders {
            return Err(error.context("Strict shader record failed for web release"));
        }
        emit(Event::Log {
            text: format!(
                "What the first screen runs was not recorded ({error:#}); the page starts WebGPU with its module and compiles the module as it is."
            ),
        });
    }
    Ok(())
}

/// The Cargo arguments of the web build of `plan`.
fn web_cargo_args(plan: &Plan) -> Vec<String> {
    plan.arguments
        .iter()
        .skip_while(|argument| *argument != "--")
        .skip(1)
        .cloned()
        .collect()
}

/// Writes what the page's first screen creates on WebGPU into `pkg/`, with the
/// recorder of the app's Cranpose version, and makes the page fetch it as it
/// loads. Gives each branch of the module that the first screen does not run a
/// function of its own.
fn write_first_screen_work(
    project: &Project,
    plan: &Plan,
    cancel: &Cancellation,
    emit: &mut impl FnMut(Event),
) -> Result<()> {
    let pkg = plan.expected_binary.as_ref().context("Expected pkg")?;
    let recorder = crate::web::WebGpuRecorder::find(
        project.package.manifest_path.as_std_path(),
        &web_cargo_args(plan),
        cancel,
    )?;
    let (site, page) = recording_site(project, pkg)?;
    let name = pkg.file_name().context("pkg directory name")?;
    let module = MarkedModule::place(pkg, &site.path().join(name))?;
    let work = record_first_screen_work(site.path(), &page, recorder.as_ref(), cancel)?;
    let webgpu = match (work.webgpu, recorder) {
        (Some(screens), _) => format!("Wrote pkg/{}", screens.embed(pkg)?),
        (None, Some(_)) => "No page drew on WebGPU; the page starts WebGPU with its module.".into(),
        (None, None) => {
            "The app's Cranpose has no recorder for WebGPU; the page starts WebGPU with its module."
                .into()
        }
    };
    emit(Event::Log { text: webgpu });
    let text = module.move_unrun_branches(&work.code)?;
    emit(Event::Log { text });
    Ok(())
}

/// Writes `pkg/first_screen_glsl.txt` from the stage list `stages` with the
/// writer of the app's Cranpose version, which builds into the target
/// directory's `cranpose-web/glsl-writer`, and makes the page fetch it as it
/// loads.
fn write_first_screen_glsl(
    project: &Project,
    plan: &Plan,
    stages: &Path,
    cancel: &Cancellation,
    emit: &mut impl FnMut(Event),
) -> Result<()> {
    let pkg = plan.expected_binary.as_ref().context("Expected pkg")?;
    let writer = crate::web::GlslWriter::find(
        project.package.manifest_path.as_std_path(),
        &web_cargo_args(plan),
        cancel,
    )?
    .context("The app's Cranpose has no cranpose-first-screen-glsl")?;
    writer.write(
        stages,
        &pkg.join(FIRST_SCREEN_GLSL),
        &project.target_dir.join("cranpose-web").join("glsl-writer"),
        cancel,
        |text| emit(Event::Log { text: text.into() }),
    )?;
    crate::web::fetch_first_screen_glsl_ahead(pkg)
}

fn collect_shader_manifest(
    project: &Project,
    request: &Request,
    plan: &Plan,
    has_supplied_records: bool,
    cancel: &Cancellation,
    mut emit: impl FnMut(Event),
) -> Result<Option<PathBuf>> {
    if !crate::shader_manifest::should_collect(project, request, plan) {
        return Ok(None);
    }
    let expected = plan
        .expected_binary
        .as_ref()
        .context("Expected native binary for shader inventory pass")?;
    let relative = expected
        .strip_prefix(&project.target_dir)
        .with_context(|| {
            format!(
                "Expected binary {} is outside target dir {}",
                expected.display(),
                project.target_dir.display()
            )
        })?;
    let inventory_target = crate::shader_manifest::inventory_target_dir(project);
    let inventory_args =
        crate::shader_manifest::rewrite_target_dir_args(&plan.arguments, &inventory_target);
    let existing_encoded = plan
        .environment
        .get("CARGO_ENCODED_RUSTFLAGS")
        .cloned()
        .or_else(|| std::env::var("CARGO_ENCODED_RUSTFLAGS").ok());
    let existing_plain = plan
        .environment
        .get("RUSTFLAGS")
        .cloned()
        .or_else(|| std::env::var("RUSTFLAGS").ok());
    let encoded_flags = crate::shader_manifest::encoded_inventory_rustflags(
        existing_encoded.as_deref(),
        existing_plain.as_deref(),
    );
    let mut command = Command::new(tools::tool(&plan.program)?);
    command
        .args(&inventory_args)
        .current_dir(&plan.directory)
        .envs(&plan.environment)
        .env_remove("RUSTFLAGS")
        .env_remove("CRANPOSE_SHADER_MANIFEST")
        .env("CARGO_ENCODED_RUSTFLAGS", encoded_flags)
        // Nothing runs this program: the scan reads the shaders out of it.
        .env("CARGO_PROFILE_RELEASE_LTO", "off")
        .env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "0")
        .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "256");
    tools::apply_environment(&mut command)?;
    if request.offline {
        command.env("CARGO_NET_OFFLINE", "true");
    }
    emit(Event::Stage {
        message: format!("Scanning WGSL inventory for {}", request.platform.name()),
    });
    process::execute(command, Duration::from_secs(7200), cancel, |text| {
        emit(Event::Log { text: text.into() })
    })?;
    cancel.check()?;
    let inventory_binary = inventory_target.join(relative);
    let modules = crate::shader_inventory::extract_from_artifact(&inventory_binary)?;
    let records = has_supplied_records.then(|| merged_records_path(project, request));
    let dest = crate::shader_manifest::manifest_path(project, request);
    crate::shader_manifest::write_manifest(&dest, modules, records)?;
    Ok(Some(dest))
}

pub fn build(
    request: &Request,
    cancel: &Cancellation,
    mut emit: impl FnMut(Event),
) -> Result<Artifact> {
    let start = Instant::now();
    emit(Event::Stage {
        message: "Inspecting project".into(),
    });
    let project = Project::load(request, cancel)?;
    let mut plan = make_plan(&project, request)?;
    let supplied_records = write_supplied_pipeline_records(&project, request)?;
    if request.platform == Platform::Web {
        // The files of an earlier build's first screen do not belong to this
        // build.
        let pkg = plan.expected_binary.as_ref().context("Expected pkg")?;
        for file in [FIRST_SCREEN_GLSL, FIRST_SCREEN_WEBGPU] {
            if let Err(error) = fs::remove_file(pkg.join(file))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
        }
    }
    let manifest_file = collect_shader_manifest(
        &project,
        request,
        &plan,
        !supplied_records.is_empty(),
        cancel,
        &mut emit,
    )?;
    emit(Event::Stage {
        message: format!("Building {} with {}", request.platform.name(), plan.backend),
    });
    if !plan.link_arguments.is_empty() {
        linux_link::write_script(&project)?;
    }
    let compiled = compile(request, &plan, manifest_file.as_deref(), cancel, &mut emit)?;
    if let Compiled::NeedsUnwindTables = compiled {
        linux_link::keep_unwind_tables(&project, &project.binary(request)?)?;
        plan = make_plan(&project, request)?;
        emit(Event::Stage {
            message: "Linking again: native code catches exceptions".into(),
        });
        compile(request, &plan, manifest_file.as_deref(), cancel, &mut emit)?;
    }
    cancel.check()?;
    if request.platform == Platform::Web && request.release {
        embed_first_screen(
            &project,
            request,
            &plan,
            &supplied_records,
            cancel,
            &mut emit,
        )?;
        cancel.check()?;
        let pkg = plan.expected_binary.as_ref().context("Expected pkg")?;
        crate::page_scripts::into_module(pkg)?;
        emit(Event::Stage {
            message: "Putting functions that are alike together".into(),
        });
        let text = crate::function_order::put_alike_together(pkg)?;
        emit(Event::Log { text });
    }
    emit(Event::Stage {
        message: "Packaging application".into(),
    });
    let output = prepare_output(&project, request)?;
    let staging = tempfile::Builder::new()
        .prefix("build-")
        .tempdir_in(&output)?;
    let (path, executable) = package(&project, request, &plan, staging.path(), cancel, &mut emit)?;
    // An iOS device package is an IPA: the bundle inside a Payload directory.
    let (archive_source, archive) = if request.platform == Platform::Ios {
        (
            staging.path().join("Payload"),
            staging.path().join("application.ipa"),
        )
    } else {
        (path.clone(), staging.path().join("application.zip"))
    };
    archive_path(&archive_source, &archive)?;
    let sha256 = hash(&archive)?;
    let artifact = Artifact {
        platform: request.platform,
        path,
        executable,
        identifier: if request.platform == Platform::Android {
            android_identifier(&plan, &project, request)?
        } else {
            project.identifier()?
        },
        archive,
        sha256,
        needs_device_signing: request.platform == Platform::Ios
            && project.config.ios.identity().is_none(),
    };
    fs::write(
        staging.path().join("artifact.json"),
        serde_json::to_vec_pretty(&artifact.portable(staging.path())?)?,
    )?;
    let _ = staging.keep();
    emit(Event::Artifact {
        artifact: artifact.clone(),
    });
    emit(Event::Complete {
        elapsed_ms: start.elapsed().as_millis(),
    });
    Ok(artifact)
}

enum Compiled {
    Done,
    /// The link refused to leave out the unwind tables.
    NeedsUnwindTables,
}

/// Runs the plan's compiler.
fn compile(
    request: &Request,
    plan: &Plan,
    shader_manifest: Option<&Path>,
    cancel: &Cancellation,
    emit: &mut impl FnMut(Event),
) -> Result<Compiled> {
    let mut command = Command::new(tools::tool(&plan.program)?);
    if plan.link_arguments.is_empty() {
        command.args(&plan.arguments);
    } else {
        // `cargo rustc` gives its last arguments to the application alone, so
        // the dependencies keep the files of earlier builds.
        command.arg("rustc").args(&plan.arguments[1..]).arg("--");
        for argument in &plan.link_arguments {
            command.arg(format!("-Clink-arg={argument}"));
        }
    }
    command.current_dir(&plan.directory).envs(&plan.environment);
    if let Some(manifest) = shader_manifest {
        command.env("CRANPOSE_SHADER_MANIFEST", manifest);
    }
    tools::apply_environment(&mut command)?;
    if request.offline {
        command.env("CARGO_NET_OFFLINE", "true");
    }
    let mut log = String::new();
    let result = process::execute(command, Duration::from_secs(7200), cancel, |text| {
        log.push_str(text);
        emit(Event::Log { text: text.into() })
    });
    if result.is_err() && linux_link::refused(&log) {
        return Ok(Compiled::NeedsUnwindTables);
    }
    result.map(|()| Compiled::Done)
}

fn stage_metal_binary_archives(project: &Project, resources: &Path) -> Result<()> {
    let dir = project.target_dir.join("cranpose-shaders");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("Read {}", dir.display())),
    };
    let mut archives = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let is_archive = path.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".binary.metallib"));
        if is_archive {
            archives.push(path);
        }
    }
    archives.sort();
    for archive in archives {
        copy_resource(&archive, resources)?;
    }
    Ok(())
}

fn package(
    project: &Project,
    request: &Request,
    plan: &Plan,
    staging: &Path,
    cancel: &Cancellation,
    emit: &mut impl FnMut(Event),
) -> Result<(PathBuf, Option<PathBuf>)> {
    if request.platform == Platform::Android {
        let root = plan
            .directory
            .join(project.config.android.module.replace(':', "/"))
            .join("build/outputs/apk")
            .join(request.profile());
        let files = files_in(&root)?;
        let apks: Vec<_> = files
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "apk"))
            .collect();
        ensure!(
            apks.len() == 1,
            "Expected one APK in {}; found {}. Configure a single app variant.",
            root.display(),
            apks.len()
        );
        let path = staging.join("application.apk");
        fs::copy(&apks[0], &path)?;
        return Ok((path, None));
    }
    if request.platform == Platform::Web {
        let pkg = plan.expected_binary.as_ref().context("Expected pkg")?;
        ensure!(pkg.is_dir(), "wasm-pack did not produce {}", pkg.display());
        let path = staging.join("application");
        write_site(project, pkg, &path)?;
        let page = path.join(
            project
                .config
                .web
                .index
                .file_name()
                .context("Web page name")?,
        );
        if request.release {
            let served = path.join(pkg.file_name().context("pkg directory name")?);
            let text = crate::early_request::put_into(&page, &served)?;
            emit(Event::Log { text });
        }
        return Ok((path, Some(page)));
    }
    let source = plan
        .expected_binary
        .as_ref()
        .context("Expected executable")?;
    ensure!(
        source.is_file(),
        "Compiler did not produce {}",
        source.display()
    );
    let apple = matches!(request.platform.os(), "macos" | "ios");
    let path = if request.platform == Platform::Ios {
        staging.join("Payload/Application.app")
    } else if apple {
        staging.join("Application.app")
    } else {
        staging.join("application")
    };
    let contents = if request.platform.os() == "macos" {
        path.join("Contents")
    } else {
        path.clone()
    };
    let bin_dir = if request.platform.os() == "macos" {
        contents.join("MacOS")
    } else {
        contents.clone()
    };
    fs::create_dir_all(&bin_dir)?;
    let executable = bin_dir.join(source.file_name().context("Executable filename")?);
    fs::copy(source, &executable)?;
    let resources = if request.platform.os() == "macos" {
        contents.join("Resources")
    } else {
        contents.clone()
    };
    fs::create_dir_all(&resources)?;
    for asset in &project.config.app.assets {
        copy_resource(&project.root.join(asset), &resources)?;
    }
    for file in project.config.target(request.platform).runtime_files {
        copy_resource(&project.root.join(file), &bin_dir)?;
    }
    if apple {
        stage_metal_binary_archives(project, &resources)?;
        stage_capability_usage_strings(project, &resources)?;
        write_plist(project, request, &executable, &contents.join("Info.plist"))?;
        if request.platform.os() == "macos" {
            if let Some(icon) = &project.config.macos.icon {
                copy_resource(&project.root.join(icon), &resources)?;
            }
            for asset in &project.config.macos.resources {
                copy_resource(&project.root.join(asset), &resources)?;
            }
        }
        if request.platform.os() == "ios" {
            for asset in &project.config.ios.resources {
                copy_resource(&project.root.join(asset), &resources)?;
            }
            if request.platform == Platform::Ios && project.config.ios.identity().is_some() {
                let profile = project
                    .config
                    .ios
                    .provisioning_profile
                    .as_ref()
                    .context("Set ios.provisioning_profile beside ios.identity")?;
                fs::copy(
                    project.root.join(profile),
                    path.join("embedded.mobileprovision"),
                )?;
            }
        }
        if Host::default().os == "macos" {
            let identity = if request.platform.os() == "ios" {
                project.config.ios.identity()
            } else {
                project.config.macos.identity()
            }
            .unwrap_or("-");
            let entitlements = if request.platform.os() == "ios" {
                project.config.ios.entitlements.as_ref()
            } else {
                project.config.macos.entitlements.as_ref()
            };
            let mut sign = Command::new(tools::tool("codesign")?);
            sign.args(["--force", "--sign", identity]);
            if let Some(entitlements) = entitlements {
                sign.arg("--entitlements")
                    .arg(project.root.join(entitlements));
            }
            sign.arg(&path);
            process::execute(sign, Duration::from_secs(120), cancel, |text| {
                emit(Event::Log { text: text.into() })
            })?;
        }
    }
    Ok((path, Some(executable)))
}

fn android_identifier(plan: &Plan, project: &Project, request: &Request) -> Result<String> {
    let root = plan
        .directory
        .join(project.config.android.module.replace(':', "/"))
        .join("build/outputs/apk")
        .join(request.profile());
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("output-metadata.json"))?)?;
    let id = metadata["applicationId"]
        .as_str()
        .context("Android output metadata has no applicationId")?;
    ensure!(
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._".contains(c)),
        "Invalid APK application ID"
    );
    Ok(id.into())
}

fn capability_dirs(project: &Project) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(custom) = std::env::var_os("CRANPOSE_CAPABILITIES_DIR")
        && !custom.is_empty()
    {
        dirs.push(PathBuf::from(custom));
    }
    dirs.push(project.workspace_root.join("target").join("cranpose"));
    let target_caps = project.target_dir.join("cranpose");
    if !dirs.contains(&target_caps) {
        dirs.push(target_caps);
    }
    dirs
}

fn find_capability_usage_plist(project: &Project) -> Option<PathBuf> {
    let file_name = format!("{}-usage.plist", project.package.name);
    capability_dirs(project)
        .into_iter()
        .map(|dir| dir.join(&file_name))
        .find(|path| path.is_file())
}

fn stage_capability_usage_strings(project: &Project, resources: &Path) -> Result<()> {
    let dir_name = format!("{}-usage", project.package.name);
    let Some(dir) = capability_dirs(project)
        .into_iter()
        .map(|base| base.join(&dir_name))
        .find(|path| path.is_dir())
    else {
        return Ok(());
    };
    let mut entries = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("Read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() && path.extension().is_some_and(|ext| ext == "lproj") {
            entries.push(path);
        }
    }
    entries.sort();
    for lproj in entries {
        copy_resource(&lproj, resources)?;
    }
    Ok(())
}

fn write_plist(
    project: &Project,
    request: &Request,
    executable: &Path,
    destination: &Path,
) -> Result<()> {
    let base_plist = if request.platform.os() == "ios" {
        project.config.ios.plist.as_ref()
    } else {
        project.config.macos.plist.as_ref()
    };
    let mut value = base_plist
        .map(|p| plist::Value::from_file(project.root.join(p)))
        .transpose()?
        .unwrap_or_else(|| plist::Value::Dictionary(Default::default()));
    let dict = value
        .as_dictionary_mut()
        .context("Info.plist root must be a dictionary")?;
    if let Some(usage_path) = find_capability_usage_plist(project) {
        let usage = plist::Value::from_file(&usage_path)
            .with_context(|| format!("Read {}", usage_path.display()))?;
        let usage_dict = usage
            .as_dictionary()
            .with_context(|| format!("{} root must be a dictionary", usage_path.display()))?;
        for (key, val) in usage_dict {
            if !dict.contains_key(key) {
                dict.insert(key.clone(), val.clone());
            }
        }
    }
    for (key, value) in [
        (
            "CFBundleExecutable",
            executable
                .file_name()
                .context("Executable filename")?
                .to_string_lossy()
                .into_owned(),
        ),
        ("CFBundleIdentifier", project.identifier()?),
        ("CFBundleName", project.app_name().into()),
        ("CFBundleDisplayName", project.app_name().into()),
        ("CFBundlePackageType", "APPL".into()),
        (
            "CFBundleShortVersionString",
            project.package.version.to_string(),
        ),
    ] {
        dict.insert(key.into(), value.into());
    }
    if !dict.contains_key("CFBundleVersion") {
        dict.insert("CFBundleVersion".into(), "1".into());
    }
    if request.platform.os() == "macos" {
        if !dict.contains_key("NSHighResolutionCapable") {
            dict.insert("NSHighResolutionCapable".into(), true.into());
        }
        if !dict.contains_key("CFBundleIconFile")
            && let Some(icon) = &project.config.macos.icon
            && let Some(stem) = icon.file_stem().and_then(|s| s.to_str())
        {
            dict.insert("CFBundleIconFile".into(), stem.into());
        }
    }
    if request.platform.os() == "ios" {
        dict.insert("LSRequiresIPhoneOS".into(), true.into());
        for (key, value) in [
            ("MinimumOSVersion", "16.0".into()),
            // An iPhone with a ProMotion display draws an app at up to 120 Hz
            // only when its Info.plist has this key. The app draws at most 60
            // frames a second without it. iPads ignore it.
            ("CADisableMinimumFrameDurationOnPhone", true.into()),
            (
                "UILaunchScreen",
                plist::Value::Dictionary(Default::default()),
            ),
            (
                "UIDeviceFamily",
                plist::Value::Array(vec![1i64.into(), 2i64.into()]),
            ),
        ] {
            if !dict.contains_key(key) {
                dict.insert(key.into(), value);
            }
        }
    }
    value.to_file_xml(destination)?;
    Ok(())
}

pub fn files_in(path: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(path).with_context(|| format!("Read {}", path.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        ensure!(
            !kind.is_symlink(),
            "Symlink resources must be materialized explicitly: {}",
            entry.path().display()
        );
        if kind.is_dir() {
            files.extend(files_in(&entry.path())?);
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}
fn copy_resource(source: &Path, destination: &Path) -> Result<()> {
    ensure!(
        !source.symlink_metadata()?.file_type().is_symlink(),
        "Symlink resource {}",
        source.display()
    );
    let root = destination.join(source.file_name().context("Resource name")?);
    if source.is_dir() {
        fs::create_dir_all(&root)?;
        for file in files_in(source)? {
            let out = root.join(file.strip_prefix(source)?);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(file, out)?;
        }
    } else {
        fs::copy(source, root)?;
    }
    Ok(())
}
pub fn archive_path(source: &Path, destination: &Path) -> Result<()> {
    let base = source.parent().context("Archive source directory")?;
    let files = if source.is_dir() {
        files_in(source)?
    } else {
        vec![source.to_owned()]
    };
    let mut zip = zip::ZipWriter::new(fs::File::create(destination)?);
    for path in files {
        let name = path
            .strip_prefix(base)?
            .to_string_lossy()
            .replace('\\', "/");
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt;
            path.metadata()?.permissions().mode()
        };
        #[cfg(not(unix))]
        let permissions = 0o755;
        zip.start_file(
            name,
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .unix_permissions(permissions),
        )?;
        std::io::copy(&mut fs::File::open(path)?, &mut zip)?;
    }
    zip.finish()?.flush()?;
    Ok(())
}
pub fn hash(path: &Path) -> Result<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut file = fs::File::open(path)?;
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

pub fn run(
    artifact: &Artifact,
    device: Option<&str>,
    cancel: &Cancellation,
    mut emit: impl FnMut(Event),
) -> Result<()> {
    let host = Host::default();
    let mut commands = Vec::new();
    let mut installed_by_xtool = false;
    if artifact.platform == Platform::Web {
        return serve_page(artifact, cancel, emit);
    }
    let desktop = !matches!(artifact.platform.os(), "ios" | "android");
    emit(Event::Stage {
        message: "Launching application".into(),
    });
    if artifact.platform.simulator() {
        ensure!(host.os == "macos", "iOS simulators run on macOS");
        let device = device
            .context("Select a simulator with --device <UDID>; use devices --platform ios-sim")?;
        let mut install = Command::new(tools::tool("xcrun")?);
        install
            .args(["simctl", "install", device])
            .arg(&artifact.path);
        commands.push(install);
        let mut launch = Command::new(tools::tool("xcrun")?);
        launch.args(["simctl", "launch", device, &artifact.identifier]);
        commands.push(launch);
    } else if artifact.platform == Platform::Ios
        && (host.os != "macos" || artifact.needs_device_signing)
    {
        // xtool signs the app with the user's Apple account for this device and
        // installs it over USB. It registers the app under its own bundle ID.
        let device =
            device.context("Select an iPhone with --device <UDID>; use devices --platform ios")?;
        let mut install = Command::new(tools::find("xtool").context(
            "Installing on an iPhone from this computer needs xtool from https://xtool.sh",
        )?);
        install
            .args(["install", "--udid", device])
            .arg(&artifact.path);
        commands.push(install);
        installed_by_xtool = true;
    } else if artifact.platform == Platform::Ios {
        let device = device.context("Select an iOS device with --device <UDID>")?;
        let mut install = Command::new(tools::tool("xcrun")?);
        install
            .args(["devicectl", "device", "install", "app", "--device", device])
            .arg(&artifact.path);
        commands.push(install);
        let mut launch = Command::new(tools::tool("xcrun")?);
        launch.args([
            "devicectl",
            "device",
            "process",
            "launch",
            "--device",
            device,
            &artifact.identifier,
        ]);
        commands.push(launch);
    } else if artifact.platform == Platform::Android {
        ensure!(
            !artifact.identifier.is_empty()
                && artifact
                    .identifier
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._".contains(c)),
            "Invalid Android application ID"
        );
        let device = device.context(
            "Select an Android device with --device <serial>; use devices --platform android",
        )?;
        let mut install = Command::new(tools::tool("adb")?);
        install
            .args(["-s", device, "install", "-r"])
            .arg(&artifact.path);
        process::execute(install, Duration::from_secs(300), cancel, |text| {
            emit(Event::Log { text: text.into() })
        })?;
        let mut resolve = Command::new(tools::tool("adb")?);
        resolve.args([
            "-s",
            device,
            "shell",
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.LAUNCHER",
            &artifact.identifier,
        ]);
        let activity = android_activity(&process::capture(resolve, cancel)?, &artifact.identifier)?;
        let mut launch = Command::new(tools::tool("adb")?);
        launch.args(["-s", device, "shell", "am", "start", "-W", "-n", &activity]);
        let output = process::capture(launch, cancel)?;
        emit(Event::Log {
            text: output.clone(),
        });
        ensure!(
            output.lines().any(|line| line.trim() == "Status: ok"),
            "Android did not confirm launch: {output}"
        );
    } else {
        ensure!(
            artifact.platform.os() == host.os,
            "{} binaries need a matching OS, VM or explicit remote machine to run",
            artifact.platform.name()
        );
        let executable = artifact
            .executable
            .as_ref()
            .context("No executable recorded")?;
        let mut command = Command::new(executable);
        command.current_dir(executable.parent().context("Executable directory")?);
        commands.push(command);
    }
    for command in commands {
        process::execute_observed(
            command,
            Duration::from_secs(86400),
            cancel,
            |event| match event {
                process::ExecutionEvent::Started { .. } if desktop => emit(Event::Stage {
                    message: "Application running".into(),
                }),
                process::ExecutionEvent::Started { .. } => {}
                process::ExecutionEvent::Output { text } => emit(Event::Log { text: text.into() }),
            },
        )?;
    }
    emit(Event::Stage {
        message: if installed_by_xtool {
            "Application installed. Open it on the device; xtool gave it its own bundle ID."
        } else if matches!(artifact.platform.os(), "ios" | "android") {
            "Application launched"
        } else {
            "Application exited"
        }
        .into(),
    });
    Ok(())
}

/// Serves the page on this computer and opens it in the default browser,
/// until the run is cancelled.
fn serve_page(
    artifact: &Artifact,
    cancel: &Cancellation,
    mut emit: impl FnMut(Event),
) -> Result<()> {
    let page = artifact
        .executable
        .as_ref()
        .and_then(|page| page.file_name())
        .context("No web page recorded")?
        .to_string_lossy()
        .into_owned();
    let site = crate::web::Site::serve(&artifact.path)?;
    let url = site.url(&page);
    emit(Event::Stage {
        message: format!("Serving {url} until stopped"),
    });
    let opener = match Host::default().os.as_str() {
        "macos" => Some(("open", vec![url.clone()])),
        "windows" => Some((
            "cmd",
            vec!["/C".into(), "start".into(), String::new(), url.clone()],
        )),
        _ => tools::find("xdg-open").map(|_| ("xdg-open", vec![url.clone()])),
    };
    if let Some((program, arguments)) = opener
        && let Ok(program) = tools::tool(program)
    {
        let _ = Command::new(program).args(arguments).status();
    }
    loop {
        cancel.check()?;
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn android_activity(output: &str, identifier: &str) -> Result<String> {
    let prefix = format!("{identifier}/");
    let components: Vec<_> = output
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with(&prefix)
                && line
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._/$".contains(c))
        })
        .collect();
    ensure!(
        components.len() == 1,
        "Cannot resolve a unique Android launcher activity for {identifier}: {output}"
    );
    Ok(components[0].into())
}

pub fn devices(platform: Platform, cancel: &Cancellation) -> Result<String> {
    let mut command;
    if platform == Platform::Android {
        command = Command::new(tools::tool("adb")?);
        command.args(["devices", "-l"]);
    } else if platform.simulator() {
        command = Command::new(tools::tool("xcrun")?);
        command.args(["simctl", "list", "devices", "available", "--json"]);
    } else if platform == Platform::Ios && Host::default().os != "macos" {
        command = Command::new(tools::tool("xtool")?);
        command.args(["devices", "--no-wait"]);
    } else if platform == Platform::Ios {
        command = Command::new(tools::tool("xcrun")?);
        command.args(["devicectl", "list", "devices"]);
    } else {
        bail!(
            "{} uses a native OS; choose android, ios or ios-sim for devices",
            platform.name()
        );
    }
    process::capture(command, cancel)
}
