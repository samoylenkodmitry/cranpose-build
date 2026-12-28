//! Makes a packaged page ask for its module, and for the programs or the
//! pipelines of its first screen, while the browser still reads the page's
//! document.

use std::{fs, path::Path};

use anyhow::{Context, Result};
use cranpose_first_screen_code::{Error, FileNames, FirstScreenFiles, PageModules, request_early};

use crate::first_screen_code::module_of;

/// The file of the exact GLSL of the first screen's WebGL stages, which a
/// page with first-screen records fetches beside its wasm.
pub const FIRST_SCREEN_GLSL: &str = "first_screen_glsl.txt";

/// The file of what the first screen creates on a WebGPU device, which a page
/// fetches beside its wasm at its first start.
pub const FIRST_SCREEN_WEBGPU: &str = "first_screen_webgpu.json";

/// Puts the early request for the module in `pkg/` and for the files of the
/// first screen there into `document`, the page beside that folder, and says
/// what it did. A build that recorded no first screen has no such files. A
/// document that may load another module stays as it is.
pub fn put_into(document: &Path, pkg: &Path) -> Result<String> {
    let folder = document.parent().context("The folder of the page")?;
    let from_page = |file: &Path| -> Result<String> {
        let path = file
            .strip_prefix(folder)
            .context("pkg/ is not beside the page")?;
        Ok(path.to_string_lossy().replace('\\', "/"))
    };
    let module = from_page(&module_of(pkg)?)?;
    let written = |name: &str| {
        let file = pkg.join(name);
        file.is_file().then(|| from_page(&file)).transpose()
    };
    let programs = written(FIRST_SCREEN_GLSL)?;
    let pipelines = written(FIRST_SCREEN_WEBGPU)?;
    let files = FirstScreenFiles {
        programs: programs.as_deref(),
        pipelines: pipelines.as_deref(),
    };
    let page =
        fs::read_to_string(document).with_context(|| format!("Read {}", document.display()))?;
    let modules = PageModules {
        gpu: &module,
        cpu: None,
        names: FileNames::Fixed,
    };
    match request_early(&page, modules, files) {
        Ok(asks) => {
            fs::write(document, asks)?;
            let files = [Some(module), programs, pipelines].into_iter().flatten();
            let files = files.collect::<Vec<_>>().join(", ");
            Ok(format!(
                "The page asks for {files} while the browser reads its document"
            ))
        }
        Err(error @ Error::Document(_)) => {
            Ok(format!("The page's document stays as it is: {error}"))
        }
        Err(error) => Err(error.into()),
    }
}
