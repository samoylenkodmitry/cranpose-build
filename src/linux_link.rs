//! The last link of a Linux x64 release build. rustc links there with LLD,
//! whose options keep one copy of equal functions, pack the relocations and
//! leave the unwind tables out.

use crate::{Platform, Request, project::Project};
use anyhow::{Context, Result};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// The link fails with these words when native code has a `catch` or a
/// destructor that an exception runs. Such code reads the unwind tables.
const REFUSAL: &str = "native code of this application reads the unwind tables";

/// The first glibc whose loader reads packed relocations.
const PACKED_RELOCATIONS_GLIBC: (u32, u32) = (2, 36);

/// The link arguments of `binary`: none for an application that needs its
/// unwind tables, its symbols or a linker of its own.
pub(crate) fn arguments(
    project: &Project,
    request: &Request,
    backend: &str,
    binary: &str,
    environment: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    if request.platform != Platform::Linux || !request.release || backend != "cargo" {
        return Ok(Vec::new());
    }
    let settings = Settings::read(project, environment)?;
    if settings.chooses_linker() || !settings.aborts_on_panic() || !settings.strips_symbols() {
        return Ok(Vec::new());
    }
    let mut arguments = vec!["-Wl,--icf=all".to_owned()];
    if !keeps_unwind_tables(project, binary).exists() {
        arguments.push("-Wl,--no-eh-frame-hdr".into());
        arguments.push(format!("-T{}", script(project).display()));
    }
    if glibc().is_some_and(|version| version >= PACKED_RELOCATIONS_GLIBC) {
        arguments.push("-Wl,-z,pack-relative-relocs".into());
    }
    Ok(arguments)
}

/// Writes the linker script that [`arguments`] names.
pub(crate) fn write_script(project: &Project) -> Result<()> {
    let script = script(project);
    fs::create_dir_all(folder(project))?;
    fs::write(
        &script,
        format!(
            "SECTIONS {{
  /DISCARD/ : {{ *(.eh_frame) *.rcgu.o(.gcc_except_table .gcc_except_table.*) }}
  .native_except_table : {{ *(.gcc_except_table .gcc_except_table.*) }}
}} INSERT AFTER .text;
ASSERT(SIZEOF(.native_except_table) == 0, \"{REFUSAL}\")
"
        ),
    )
    .with_context(|| format!("Write {}", script.display()))
}

/// Whether the build that wrote `log` failed for the tables [`arguments`]
/// leaves out.
pub(crate) fn refused(log: &str) -> bool {
    log.contains(REFUSAL)
}

/// Makes this and later builds of `binary` keep the unwind tables.
pub(crate) fn keep_unwind_tables(project: &Project, binary: &str) -> Result<()> {
    fs::write(keeps_unwind_tables(project, binary), "")?;
    Ok(())
}

fn folder(project: &Project) -> PathBuf {
    project.target_dir.join("cranpose-linux-link")
}

fn script(project: &Project) -> PathBuf {
    folder(project).join("without-unwind-tables.ld")
}

fn keeps_unwind_tables(project: &Project, binary: &str) -> PathBuf {
    folder(project).join(format!("{binary}.keeps-unwind-tables"))
}

fn glibc() -> Option<(u32, u32)> {
    let output = Command::new("getconf")
        .arg("GNU_LIBC_VERSION")
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let (major, minor) = text.trim().strip_prefix("glibc ")?.split_once('.')?;
    Some((major.parse().ok()?, minor.split('.').next()?.parse().ok()?))
}

/// What the build's environment, Cargo's configuration files and the
/// workspace's manifest say, in the order in which Cargo prefers them.
struct Settings {
    environment: BTreeMap<String, String>,
    configurations: Vec<String>,
    manifest: String,
}

impl Settings {
    fn read(project: &Project, environment: &BTreeMap<String, String>) -> Result<Self> {
        let mut variables: BTreeMap<_, _> = std::env::vars().collect();
        variables.extend(environment.clone());
        let manifest = project.workspace_root.join("Cargo.toml");
        Ok(Self {
            configurations: configurations(&project.root, &variables),
            manifest: fs::read_to_string(&manifest)
                .with_context(|| format!("Read {}", manifest.display()))?,
            environment: variables,
        })
    }

    fn chooses_linker(&self) -> bool {
        let chooses = |text: &str| text.contains("linker") || text.contains("fuse-ld");
        self.configurations.iter().any(|text| chooses(text))
            || self.environment.iter().any(|(name, value)| {
                name.ends_with("_LINKER") && name.starts_with("CARGO_TARGET_")
                    || name.ends_with("RUSTFLAGS") && chooses(value)
            })
    }

    fn aborts_on_panic(&self) -> bool {
        self.release_value("panic").as_deref() == Some("abort")
    }

    fn strips_symbols(&self) -> bool {
        matches!(
            self.release_value("strip").as_deref(),
            Some("true" | "symbols")
        )
    }

    /// The release profile's value of `key`.
    fn release_value(&self, key: &str) -> Option<String> {
        let variable = format!("CARGO_PROFILE_RELEASE_{}", key.to_uppercase());
        self.environment.get(&variable).cloned().or_else(|| {
            self.configurations
                .iter()
                .chain([&self.manifest])
                .find_map(|text| {
                    let file: toml::Table = toml::from_str(text).ok()?;
                    let value = file.get("profile")?.get("release")?.get(key)?;
                    Some(
                        value
                            .as_str()
                            .map_or_else(|| value.to_string(), str::to_owned),
                    )
                })
        })
    }
}

/// The texts of Cargo's configuration files for a build in `directory`, the
/// nearest first.
fn configurations(directory: &Path, environment: &BTreeMap<String, String>) -> Vec<String> {
    let home = environment.get("CARGO_HOME").map_or_else(
        || Path::new(environment.get("HOME").map_or("", String::as_str)).join(".cargo"),
        PathBuf::from,
    );
    directory
        .ancestors()
        .map(|folder| folder.join(".cargo"))
        .chain([home])
        .filter_map(|folder| {
            fs::read_to_string(folder.join("config.toml"))
                .or_else(|_| fs::read_to_string(folder.join("config")))
                .ok()
        })
        .collect()
}
