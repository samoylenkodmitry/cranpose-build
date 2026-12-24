//! Makes a packaged page ask for its module while the browser still reads the
//! page's document.

use std::{fs, path::Path};

use anyhow::{Context, Result};
use cranpose_first_screen_code::{Error, request_early};

use crate::first_screen_code::module_of;

/// Puts the early request for the module in `pkg/` into `document`, the page
/// beside that folder, and says what it did. A document that may load another
/// module stays as it is.
pub fn put_into(document: &Path, pkg: &Path) -> Result<String> {
    let folder = document.parent().context("The folder of the page")?;
    let module = module_of(pkg)?;
    let from_page = module
        .strip_prefix(folder)
        .context("The module is not beside the page")?
        .to_string_lossy()
        .replace('\\', "/");
    let page =
        fs::read_to_string(document).with_context(|| format!("Read {}", document.display()))?;
    match request_early(&page, &from_page) {
        Ok(asks) => {
            fs::write(document, asks)?;
            Ok(format!(
                "The page asks for {from_page} while the browser reads its document"
            ))
        }
        Err(error @ Error::Document(_)) => {
            Ok(format!("The page's document stays as it is: {error}"))
        }
        Err(error) => Err(error.into()),
    }
}
