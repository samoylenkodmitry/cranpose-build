use anyhow::Result;
use cranpose_build::page_scripts;
use std::{fs, path::Path};

const SNIPPET: &str = "\
let file = fetch(new URL('../../first_screen_glsl.txt', import.meta.url));
export function firstScreen() { return file; }
export async function* files(folder) { yield folder; }
export const ready = await file;
";

const MODULE: &str = "\
import { firstScreen, ready as import1 } from './snippets/cranpose-0123/inline0.js';
import { kept } from './snippets/other-4567/kept.js';
import * as import2 from \"./snippets/cranpose-0123/inline0.js\"
export { firstScreen };
";

const WHOLE: &str = "\
let __snippet0;
{
const snippetUrl = new URL(\"./snippets/cranpose-0123/inline0.js\", import.meta.url).href;
let file = fetch(new URL('../../first_screen_glsl.txt', snippetUrl));
function firstScreen() { return file; }
async function* files(folder) { yield folder; }
const ready = await file;

__snippet0 = { firstScreen, files, ready };
}
const { firstScreen, ready: import1 } = __snippet0;
import { kept } from './snippets/other-4567/kept.js';
const import2 = __snippet0;
export { firstScreen };
";

fn page(root: &Path, kept: &str) -> Result<()> {
    for (path, text) in [
        ("app.js", MODULE),
        ("snippets/cranpose-0123/inline0.js", SNIPPET),
        ("snippets/other-4567/kept.js", kept),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap_or(root))?;
        fs::write(path, text)?;
    }
    Ok(())
}

#[test]
fn a_page_module_takes_the_snippets_it_imports() -> Result<()> {
    for kept in [
        "const kept = 1;\nexport { kept };\n",
        "export default 1;\nexport const kept = 1;\n",
        "import './more.js';\nexport const kept = 1;\n",
        "export function kept() { return import('./more.js'); }\n",
    ] {
        let root = tempfile::Builder::new().prefix("cranpose pkg ").tempdir()?;
        page(root.path(), kept)?;
        assert_eq!(page_scripts::into_module(root.path())?, 1, "{kept}");
        assert_eq!(fs::read_to_string(root.path().join("app.js"))?, WHOLE);
        assert_eq!(page_scripts::into_module(root.path())?, 0);
        assert_eq!(fs::read_to_string(root.path().join("app.js"))?, WHOLE);
    }
    Ok(())
}

#[test]
fn a_module_that_imports_a_missing_snippet_fails() -> Result<()> {
    let root = tempfile::tempdir()?;
    page(root.path(), "")?;
    fs::remove_dir_all(root.path().join("snippets/cranpose-0123"))?;
    let error = page_scripts::into_module(root.path()).err();
    assert!(error.is_some_and(|error| error.to_string().contains("cranpose-0123/inline0.js")));
    assert_eq!(fs::read_to_string(root.path().join("app.js"))?, MODULE);
    Ok(())
}
