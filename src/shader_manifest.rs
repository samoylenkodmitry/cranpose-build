//! Writes and reads `CRANPOSE_SHADER_MANIFEST` JSON files emitted between the
//! opt-in `--cfg cranpose_shader_inventory` pass and the clean final link.

use crate::{Request, engine::Plan, project::Project, shader_inventory};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Schema version of the serialized `CRANPOSE_SHADER_MANIFEST` JSON payload.
pub const VERSION: u32 = 1;

const INVENTORY_CRATES: &[&str] = &["cranpose", "cranpose-macros", "cranpose-ui-graphics"];

/// Combined build-time shader inventory forwarded to the final Cargo pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShaderManifest {
    pub version: u32,
    pub modules: Vec<shader_inventory::ShaderModule>,
    pub pipeline_records: Option<PathBuf>,
}

/// Destination JSON file for the merged build-time shader manifest.
pub(crate) fn manifest_path(project: &Project, request: &Request) -> PathBuf {
    project.target_dir.join("cranpose-shaders").join(format!(
        "{}-{}-manifest.json",
        request.platform.name(),
        request.profile()
    ))
}

/// Dedicated Cargo target directory used by the inventory pass so the final
/// clean artifact's cache stays separate and free of inventory bytes.
pub(crate) fn inventory_target_dir(project: &Project) -> PathBuf {
    project.target_dir.join("cranpose-shader-inventory")
}

/// Returns `true` when `build()` should run the opt-in WGSL inventory pass
/// prior to the final clean native release compilation.
pub(crate) fn should_collect(project: &Project, request: &Request, plan: &Plan) -> bool {
    request.release
        && matches!(
            plan.backend.as_str(),
            "cargo" | "cargo-zigbuild" | "cargo-xwin"
        )
        && plan.expected_binary.is_some()
        && project
            .package
            .dependencies
            .iter()
            .any(|dep| INVENTORY_CRATES.contains(&dep.name.as_str()))
}

/// Encodes existing Cargo rustflags together with `--cfg cranpose_shader_inventory`
/// and `--cap-lints warn` using Cargo's ASCII unit-separator format.
pub fn encoded_inventory_rustflags(
    existing_encoded: Option<&str>,
    existing_plain: Option<&str>,
) -> String {
    let mut parts: Vec<String> = match existing_encoded {
        Some(encoded) if !encoded.is_empty() => encoded.split('\x1f').map(str::to_owned).collect(),
        _ => existing_plain
            .unwrap_or_default()
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect(),
    };
    parts.extend([
        "--cfg".to_owned(),
        "cranpose_shader_inventory".to_owned(),
        "--cap-lints".to_owned(),
        "warn".to_owned(),
    ]);
    parts.join("\x1f")
}

/// Replaces the path value following `--target-dir` so the inventory pass writes
/// artifacts into `inventory_target`.
pub(crate) fn rewrite_target_dir_args(
    arguments: &[String],
    inventory_target: &Path,
) -> Vec<String> {
    let replacement = inventory_target.display().to_string();
    let mut rewritten = Vec::with_capacity(arguments.len());
    let mut replace_next = false;
    for arg in arguments {
        if replace_next {
            rewritten.push(replacement.clone());
            replace_next = false;
            continue;
        }
        if arg == "--target-dir" {
            replace_next = true;
            rewritten.push(arg.clone());
        } else if arg.starts_with("--target-dir=") {
            rewritten.push(format!("--target-dir={replacement}"));
        } else {
            rewritten.push(arg.clone());
        }
    }
    rewritten
}

/// Serializes `modules` and optional `pipeline_records` path to `path`.
pub fn write_manifest(
    path: &Path,
    modules: Vec<shader_inventory::ShaderModule>,
    pipeline_records: Option<PathBuf>,
) -> Result<ShaderManifest> {
    let manifest = ShaderManifest {
        version: VERSION,
        modules,
        pipeline_records,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Create shader manifest directory {}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(&manifest).context("Serialize shader manifest JSON")?;
    fs::write(path, json).with_context(|| format!("Write shader manifest {}", path.display()))?;
    Ok(manifest)
}

/// Reads and deserializes a `CRANPOSE_SHADER_MANIFEST` JSON file from disk.
pub fn read_manifest(path: &Path) -> Result<ShaderManifest> {
    let bytes =
        fs::read(path).with_context(|| format!("Read shader manifest {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("Parse shader manifest JSON {}", path.display()))
}
