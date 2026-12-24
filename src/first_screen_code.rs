//! Moves the branches that a page's first screen does not run out of the wasm
//! functions that it runs. A browser compiles a wasm function whole at its
//! first call, on the thread that draws, so the branches that the first screen
//! skips hold up its first picture. The page runs once with a copy of its
//! module that marks each block of code that runs. Each branch without a mark
//! then takes a function of its own, which the browser compiles when the branch
//! first runs.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use cranpose_first_screen_code::{Error, MARKS_EXPORT, Moved, mark_blocks, move_branches};

/// The code that a page's first screens ran: the marks of its module, which a
/// [`MarkedModule`] copy leaves in a memory of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunCode {
    marks: Vec<u8>,
}

impl RunCode {
    /// The script that keeps the marks of the page's module for
    /// [`Self::reader`]. It runs ahead of the page's own scripts.
    pub(crate) fn keeper() -> String {
        format!(
            "for (const name of ['instantiate', 'instantiateStreaming']) {{
                const original = WebAssembly[name];
                WebAssembly[name] = async (...given) => {{
                    const made = await original.apply(WebAssembly, given);
                    globalThis.{MARKS_EXPORT} ??= (made.instance ?? made).exports.{MARKS_EXPORT};
                    return made;
                }};
            }}"
        )
    }

    /// The expression that gives the marks as text, a character a byte.
    pub(crate) fn reader() -> String {
        format!(
            "Array.from(new Uint8Array(globalThis.{MARKS_EXPORT}?.buffer ?? 0), mark => String.fromCharCode(mark)).join('')"
        )
    }

    /// Adds the marks that one run of the page left, the text of
    /// [`Self::reader`].
    pub(crate) fn add(&mut self, run: &str) -> Result<()> {
        let run = run
            .chars()
            .map(u8::try_from)
            .collect::<Result<Vec<_>, _>>()
            .context("The page's marks are not bytes")?;
        self.marks.resize(self.marks.len().max(run.len()), 0);
        for (mark, byte) in self.marks.iter_mut().zip(run) {
            *mark |= byte;
        }
        Ok(())
    }
}

/// The one module in a page's directory `pkg`.
pub(crate) fn module_of(pkg: &Path) -> Result<PathBuf> {
    let mut modules = Vec::new();
    for entry in fs::read_dir(pkg)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "wasm")
        {
            modules.push(path);
        }
    }
    ensure!(modules.len() == 1, "pkg/ holds {} modules", modules.len());
    Ok(modules.remove(0))
}

/// The module of the page in a `pkg/` directory, with a copy in a recording
/// site that marks the code that runs.
#[derive(Debug)]
pub struct MarkedModule {
    module: PathBuf,
    wasm: Vec<u8>,
}

impl MarkedModule {
    /// Puts the copy that marks its code in the place of the module of `pkg` in
    /// `site_pkg`, a copy of `pkg` for headless Chrome to open.
    pub fn place(pkg: &Path, site_pkg: &Path) -> Result<Self> {
        let module = module_of(pkg)?;
        let wasm = fs::read(&module)?;
        let name = module.file_name().context("Module name")?;
        fs::write(site_pkg.join(name), mark_blocks(&wasm)?)?;
        Ok(Self { module, wasm })
    }

    /// Rewrites the module of `pkg/` with each branch that `code` does not name
    /// in a function of its own, and says what it did. A module that holds
    /// offsets into its code, such as a debugger's lines, stays as it is.
    pub fn move_unrun_branches(self, code: &RunCode) -> Result<String> {
        match move_branches(&self.wasm, &code.marks) {
            Ok(Moved {
                wasm,
                branches,
                bytes,
            }) => {
                fs::write(&self.module, &wasm)?;
                Ok(format!(
                    "Moved {branches} branches, {bytes} bytes; the module has {} bytes, {} before",
                    wasm.len(),
                    self.wasm.len()
                ))
            }
            Err(error @ Error::CodeOffsets(_)) => Ok(format!("The module stays as it is: {error}")),
            Err(error) => Err(error.into()),
        }
    }
}
