//! Puts the functions of a page's module that are alike next to each other. The
//! linker leaves the copies of a generic function far apart. gzip looks for text
//! that it saw in the last 32 KB alone, so the page's download gets smaller.

use std::{fs, path::Path};

use anyhow::Result;
use cranpose_first_screen_code::{Error, order_functions};

use crate::first_screen_code::module_of;

/// Orders the functions of the module in `pkg/` and says what it did. This is
/// the last step on a module: the marks of its first screen belong to the module
/// as it was built, and an optimizer sorts the functions again. A module that
/// holds offsets into its code, such as a debugger's lines, stays as it is.
pub fn put_alike_together(pkg: &Path) -> Result<String> {
    let module = module_of(pkg)?;
    let wasm = fs::read(&module)?;
    match order_functions(&wasm) {
        Ok(ordered) => {
            fs::write(&module, &ordered)?;
            Ok(format!(
                "Put functions that are alike together; the module has {} bytes, {} before",
                ordered.len(),
                wasm.len()
            ))
        }
        Err(error @ Error::CodeOffsets(_)) => Ok(format!("The module stays as it is: {error}")),
        Err(error) => Err(error.into()),
    }
}
