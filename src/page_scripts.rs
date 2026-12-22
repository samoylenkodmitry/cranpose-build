//! The scripts that wasm-bindgen writes under `snippets/` of a page's `pkg/`.
//! The page's module imports them, so the browser asks for them once it has
//! the module and for the wasm once it has them: one more round trip before
//! the page's largest download.
use anyhow::{Context, Result};
use std::{collections::HashMap, fmt::Write, fs, path::Path};

/// Puts the snippets of each module in `pkg` into the module and returns how
/// many it moved. A snippet that imports, or that exports in a form this does
/// not read, stays an import. The files under `snippets/` stay.
pub fn into_module(pkg: &Path) -> Result<usize> {
    let mut count = 0;
    for file in fs::read_dir(pkg)? {
        let file = file?.path();
        if file.extension().is_none_or(|extension| extension != "js") {
            continue;
        }
        let module = fs::read_to_string(&file)?;
        let mut variables = HashMap::new();
        let mut whole = String::with_capacity(module.len());
        for line in module.split_inclusive('\n') {
            let Some(import) = SnippetImport::read(line) else {
                whole.push_str(line);
                continue;
            };
            if !variables.contains_key(import.path) {
                let source = fs::read_to_string(pkg.join(import.path))
                    .with_context(|| format!("The page's module imports {}", import.path))?;
                let variable = format!("__snippet{}", variables.len());
                let block = module_block(&variable, import.path, &source);
                whole.push_str(block.as_deref().unwrap_or_default());
                variables.insert(import.path, block.map(|_| variable));
            }
            match &variables[import.path] {
                Some(variable) => writeln!(whole, "const {} = {variable};", import.pattern)?,
                None => whole.push_str(line),
            }
        }
        let moved = variables.values().flatten().count();
        if moved > 0 {
            fs::write(&file, whole)?;
        }
        count += moved;
    }
    Ok(count)
}

/// An import of a snippet in a page's module.
struct SnippetImport<'a> {
    path: &'a str,
    /// The names the import binds, as a `const` declares them.
    pattern: String,
}

impl<'a> SnippetImport<'a> {
    fn read(line: &'a str) -> Option<Self> {
        let import = line
            .trim_end()
            .trim_end_matches(';')
            .strip_prefix("import ")?;
        let (names, path) = import.split_once(" from ")?;
        let quote = path
            .chars()
            .next()
            .filter(|quote| matches!(quote, '\'' | '"'))?;
        let path = path.strip_prefix(quote)?.strip_suffix(quote)?;
        let pattern = match names.strip_prefix("* as ") {
            Some(namespace) => namespace.to_owned(),
            None if names.starts_with('{') && names.ends_with('}') => names.replace(" as ", ": "),
            None => return None,
        };
        path.starts_with("./snippets/")
            .then_some(Self { path, pattern })
    }
}

/// The snippet at `path` as statements that leave its exports in `variable`.
/// They sit in a block of the module: a snippet keeps its own names and may
/// await there.
fn module_block(variable: &str, path: &str, source: &str) -> Option<String> {
    let mut exports = Vec::new();
    let mut body = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        match line.strip_prefix("export ") {
            Some(declaration) => {
                exports.push(declared_name(declaration)?);
                body.push_str(declaration);
            }
            None if line.trim_start().starts_with("export") => return None,
            None => body.push_str(line),
        }
    }
    let body = body.replace("import.meta.url", "snippetUrl");
    if body
        .split(|letter: char| !is_in_name(letter))
        .any(|word| word == "import")
    {
        return None;
    }
    let exports = exports.join(", ");
    Some(format!(
        "let {variable};\n{{\nconst snippetUrl = new URL({path:?}, import.meta.url).href;\n{body}\n{variable} = {{ {exports} }};\n}}\n"
    ))
}

/// The name that a function, a class or a `const` declares.
fn declared_name(declaration: &str) -> Option<&str> {
    let declaration = declaration.strip_prefix("async ").unwrap_or(declaration);
    let name = ["function", "class ", "const "]
        .iter()
        .find_map(|keyword| declaration.strip_prefix(keyword))?
        .trim_start_matches([' ', '*']);
    let end = name
        .find(|letter| !is_in_name(letter))
        .unwrap_or(name.len());
    (end > 0).then(|| &name[..end])
}

fn is_in_name(letter: char) -> bool {
    letter.is_alphanumeric() || matches!(letter, '_' | '$')
}
