//! Makes a packaged page ask for its module, and on WebGL for the programs of
//! its first screen, while the browser still reads the page's document.

use std::{fs, path::Path};

use anyhow::{Context, Result};
use cranpose_first_screen_code::{Error, request_early};

use crate::first_screen_code::module_of;

/// Puts the early request for the module in `pkg/` and for `links`, the file
/// there with the WebGL programs of the first screen, into `document`, the page
/// beside that folder, and says what it did. A build that recorded no first
/// screen has no such file. A document that may load another module stays as it
/// is.
pub fn put_into(document: &Path, pkg: &Path, links: &str) -> Result<String> {
    let folder = document.parent().context("The folder of the page")?;
    let from_page = |file: &Path| -> Result<String> {
        let path = file
            .strip_prefix(folder)
            .context("pkg/ is not beside the page")?;
        Ok(path.to_string_lossy().replace('\\', "/"))
    };
    let module = from_page(&module_of(pkg)?)?;
    let links = pkg.join(links);
    let links = links.is_file().then(|| from_page(&links)).transpose()?;
    let page =
        fs::read_to_string(document).with_context(|| format!("Read {}", document.display()))?;
    match request_early(&page, &module, links.as_deref()) {
        Ok(asks) => {
            fs::write(document, asks)?;
            let files = [Some(module), links].into_iter().flatten();
            let files = files.collect::<Vec<_>>().join(" and ");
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
