//! Standalone development runner shared with Cranpose Studio.

use anyhow::{Context, Result, bail, ensure};
use cargo_metadata::TargetKind;
use cranpose_dev_runner::runner::{self, Reporter, SessionOutcome};
use std::path::PathBuf;

use crate::{Cancellation, Host, Request, project};

/// Options for `cranpose-build dev`.
#[derive(Clone, Debug)]
pub struct DevRequest {
    /// Path to the application's `Cargo.toml`.
    pub manifest_path: PathBuf,
    /// Package to run, resolved from the workspace when omitted.
    pub package: Option<String>,
    /// Binary target, resolved from the package when omitted.
    pub bin: Option<String>,
    /// Example target. Pass this instead of `bin`.
    pub example: Option<String>,
    /// Comma-separated Cargo features.
    pub features: Vec<String>,
    /// Directory for the private workspace and downloaded tools.
    pub cache_dir: Option<PathBuf>,
    /// Enable preview descriptors and recomposition counters.
    pub preview: bool,
    /// Disable live patching and use Cargo watch-and-restart.
    pub no_hot_reload: bool,
    /// Disable file watching.
    pub no_watch: bool,
    /// Report structural edits without restarting the process.
    pub no_auto_rebuild: bool,
    /// Emit the Studio JSON event stream instead of terminal progress.
    pub json: bool,
}

/// Runs a desktop Cranpose application with editor-independent hot reload.
pub fn run(request: &DevRequest, cancel: &Cancellation) -> Result<()> {
    if request.bin.is_some() && request.example.is_some() {
        bail!("pass either --bin or --example, not both");
    }
    let manifest = request
        .manifest_path
        .canonicalize()
        .context("find Cargo.toml")?;
    let metadata_request = Request {
        manifest: manifest.clone(),
        package: request.package.clone(),
        binary: request.bin.clone(),
        platform: Host::default().native(),
        release: false,
        offline: false,
        target_dir: None,
        output_dir: None,
        device: None,
    };
    let project = project::Project::load(&metadata_request, cancel)?;
    if let Some(example) = &request.example {
        ensure!(
            project.package.targets.iter().any(|target| {
                target.name == *example && target.kind.contains(&TargetKind::Example)
            }),
            "Unknown example {example}"
        );
    }
    let (target, kind) = if let Some(example) = &request.example {
        (example.clone(), "example")
    } else {
        let bin = request
            .bin
            .clone()
            .map(Ok)
            .unwrap_or_else(|| project.binary(&metadata_request))?;
        (bin, "bin")
    };
    // `original` is Cargo's workspace root, not `manifest.parent()`, so
    // workspace-member manifests are handled correctly. `plain_path` strips
    // Windows extended-length prefixes so containment checks compare reliably.
    let workspace_root = cranpose_dev_runner::workspace::plain_path(
        project
            .workspace_root
            .canonicalize()
            .context("resolve Cargo workspace root")?,
    );
    let cache = request
        .cache_dir
        .clone()
        .unwrap_or_else(|| crate::tools::managed_root().join("dev"));
    let cache =
        cranpose_dev_runner::workspace::resolve_external_directory(&cache, &workspace_root)?;
    // Check containment before creating anything; canonicalize again
    // afterwards to catch a changed symlink target.
    std::fs::create_dir_all(&cache).context("create development cache")?;
    let cache = cranpose_dev_runner::workspace::plain_path(
        cache
            .canonicalize()
            .context("canonicalize development cache")?,
    );
    if cache.starts_with(&workspace_root) {
        bail!("development cache resolves inside the application workspace");
    }

    let reporter = if request.json {
        Reporter::json()
    } else {
        Reporter::terminal()
    };
    loop {
        let options = runner::RunOptions {
            root: workspace_root.clone(),
            package: project.package.name.to_string(),
            target: target.clone(),
            kind: kind.to_string(),
            cache: cache.clone(),
            features: request.features.clone(),
            hot_reload: !request.no_hot_reload,
            watch: !request.no_watch,
            preview: request.preview,
            json: request.json,
            auto_rebuild: !request.no_auto_rebuild,
        };
        match runner::run_with_cancel(options, cancel, &reporter)? {
            SessionOutcome::Stopped => break,
            SessionOutcome::RebuildRequired if cancel.is_cancelled() => break,
            SessionOutcome::RebuildRequired => {}
        }
    }
    Ok(())
}
