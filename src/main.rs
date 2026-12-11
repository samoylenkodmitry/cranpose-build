use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use cranpose_build::{Cancellation, Event, Host, Platform, Request, engine, github, tools};
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
#[command(
    version,
    about = "Build and launch Cranpose apps with local platform toolchains or GitHub macOS runners"
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Explain toolchain readiness. No downloads or changes.
    Doctor {
        #[arg(long)]
        platform: Option<Platform>,
    },
    /// Install Rust targets and pinned Cargo backends in a private directory.
    Setup {
        #[arg(long)]
        platform: Platform,
    },
    /// Show the exact local command without compiling.
    Plan(BuildArgs),
    /// Compile and package an application on this computer, or on GitHub with --on github.
    Build {
        #[command(flatten)]
        args: BuildArgs,
        #[arg(long, value_enum, default_value_t = Machine::Local)]
        on: Machine,
    },
    /// Compile, package, then launch on the native OS or selected device.
    Run {
        #[command(flatten)]
        args: BuildArgs,
        #[arg(long, value_enum, default_value_t = Machine::Local)]
        on: Machine,
    },
    /// Write .github/workflows/cranpose-build.yml, which --on github starts.
    InitCi {
        #[arg(long, default_value = "Cargo.toml")]
        manifest_path: PathBuf,
    },
    /// List Android devices or iOS devices/simulators.
    Devices {
        #[arg(long)]
        platform: Platform,
    },
    /// Run a desktop app with editor-independent hot reload.
    Dev(DevArgs),
    /// Launch a previously built artifact.json without compiling again.
    Launch {
        artifact: PathBuf,
        #[arg(long)]
        device: Option<String>,
    },
}
/// Where the application compiles. GitHub builds Apple platforms on a macOS runner.
#[derive(Clone, Copy, ValueEnum)]
enum Machine {
    Local,
    Github,
}
#[derive(Args)]
struct DevArgs {
    #[arg(long, default_value = "Cargo.toml")]
    manifest_path: PathBuf,
    #[arg(long)]
    package: Option<String>,
    #[arg(long)]
    bin: Option<String>,
    #[arg(long)]
    example: Option<String>,
    #[arg(long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    #[arg(long)]
    preview: bool,
    #[arg(long)]
    no_hot_reload: bool,
    #[arg(long)]
    no_watch: bool,
    #[arg(long)]
    no_auto_rebuild: bool,
}
#[derive(Args)]
struct BuildArgs {
    #[arg(long, default_value = "Cargo.toml")]
    manifest_path: PathBuf,
    #[arg(long)]
    package: Option<String>,
    #[arg(long)]
    bin: Option<String>,
    #[arg(long)]
    platform: Option<Platform>,
    #[arg(long)]
    release: bool,
    #[arg(long)]
    offline: bool,
    #[arg(long)]
    target_dir: Option<PathBuf>,
    #[arg(long)]
    output_dir: Option<PathBuf>,
    #[arg(long)]
    device: Option<String>,
    /// Fail the build when shader recording or strict shader precompilation fails.
    #[arg(long)]
    strict_shaders: bool,
    /// Merge recorded pipeline binary files into CRANPOSE_FIRST_SCREEN_PIPELINES (repeatable).
    #[arg(long = "pipeline-records", value_name = "PATH")]
    pipeline_records: Vec<PathBuf>,
}
impl From<BuildArgs> for Request {
    fn from(a: BuildArgs) -> Self {
        Self {
            manifest: a.manifest_path,
            package: a.package,
            binary: a.bin,
            platform: a.platform.unwrap_or_else(|| Host::default().native()),
            release: a.release,
            offline: a.offline,
            target_dir: a.target_dir,
            output_dir: a.output_dir,
            device: a.device,
            strict_shaders: a.strict_shaders,
            pipeline_records: a.pipeline_records,
        }
    }
}
fn emit(json: bool, event: Event) {
    if json {
        if let Ok(text) = serde_json::to_string(&event) {
            println!("{text}");
            let _ = std::io::stdout().flush();
        }
    } else {
        match event {
            Event::Stage { message } => eprintln!("{message}"),
            Event::Log { text } => eprintln!("{text}"),
            Event::Artifact { artifact } => println!(
                "{}\nArchive: {}\nSHA256: {}",
                artifact.path.display(),
                artifact.archive.display(),
                artifact.sha256
            ),
            Event::Complete { elapsed_ms } => {
                eprintln!("Finished in {:.2}s", elapsed_ms as f64 / 1000.0)
            }
            Event::Error { message } => eprintln!("{message}"),
        }
    }
}
fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let cancel = Cancellation::default();
    let signal = cancel.clone();
    if let Err(error) = ctrlc::set_handler(move || signal.cancel()) {
        eprintln!("Install cancellation handler: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let json = cli.json;
    let result = execute(cli, &cancel);
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            emit(
                json,
                Event::Error {
                    message: format!("{error:#}"),
                },
            );
            std::process::ExitCode::FAILURE
        }
    }
}
fn execute(cli: Cli, cancel: &Cancellation) -> Result<()> {
    match cli.command {
        Action::Doctor { platform } => {
            let platforms = platform
                .map(|p| vec![p])
                .unwrap_or_else(|| Platform::ALL.to_vec());
            let results: Vec<_> = platforms
                .into_iter()
                .map(|p| tools::doctor(p, cancel))
                .collect();
            if cli.json {
                println!("{}", serde_json::to_string(&results)?);
            } else {
                for d in &results {
                    println!(
                        "{} — {}",
                        d.platform.name(),
                        if d.ready { "ready" } else { "setup needed" }
                    );
                    for c in &d.checks {
                        println!(
                            "  {} {}: {}",
                            if c.ready { "+" } else { "!" },
                            c.name,
                            c.detail
                        );
                    }
                    println!("  {}", d.launch);
                }
            }
        }
        Action::Setup { platform } => tools::setup(platform, cancel, |text| {
            emit(cli.json, Event::Log { text: text.into() })
        })?,
        Action::Plan(args) => println!(
            "{}",
            serde_json::to_string_pretty(&engine::plan(&args.into(), cancel)?)?
        ),
        Action::Build { args, on } => {
            build(&args.into(), on, cancel, cli.json)?;
        }
        Action::Run { args, on } => {
            let request = args.into();
            let artifact = build(&request, on, cancel, cli.json)?;
            engine::run(&artifact, request.device.as_deref(), cancel, |event| {
                emit(cli.json, event)
            })?;
        }
        #[cfg(feature = "dev")]
        Action::Dev(args) => cranpose_build::dev::run(
            &cranpose_build::DevRequest {
                manifest_path: args.manifest_path,
                package: args.package,
                bin: args.bin,
                example: args.example,
                features: args.features,
                cache_dir: args.cache_dir,
                preview: args.preview,
                no_hot_reload: args.no_hot_reload,
                no_watch: args.no_watch,
                no_auto_rebuild: args.no_auto_rebuild,
                json: cli.json,
            },
            cancel,
        )?,
        #[cfg(not(feature = "dev"))]
        Action::Dev(args) => {
            let _ = args;
            anyhow::bail!("`cranpose-build dev` needs the `dev` feature");
        }
        Action::InitCi { manifest_path } => {
            let path = github::init(&manifest_path, cancel)?;
            println!("{}", path.display());
        }
        Action::Devices { platform } => println!("{}", engine::devices(platform, cancel)?),
        Action::Launch { artifact, device } => {
            let artifact = engine::Artifact::load(&artifact)?;
            engine::run(&artifact, device.as_deref(), cancel, |event| {
                emit(cli.json, event)
            })?;
        }
    }
    Ok(())
}
fn build(
    request: &Request,
    on: Machine,
    cancel: &Cancellation,
    json: bool,
) -> Result<engine::Artifact> {
    let emit = |event| emit(json, event);
    match on {
        Machine::Local => engine::build(request, cancel, emit),
        Machine::Github => github::build(request, cancel, emit),
    }
}
