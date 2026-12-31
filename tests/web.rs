use anyhow::Result;
use cranpose_build::{
    Cancellation, Platform, Request, early_request, engine, first_screen_code::MarkedModule,
    function_order::put_alike_together, web,
};
use std::{fs, path::Path};

fn web_fixture(root: &Path) -> Result<()> {
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n\n[lib]\ncrate-type=['cdylib','rlib']\n\n[features]\ndefault=['desktop']\ndesktop=[]\nweb=[]\nrenderer-wgpu=[]\n",
    )?;
    fs::write(root.join("src/lib.rs"), "pub fn start() {}\n")?;
    fs::write(root.join("index.html"), "<!doctype html>\n")?;
    Ok(())
}

#[test]
fn a_web_plan_builds_the_page_module_with_the_web_features() -> Result<()> {
    let root = tempfile::Builder::new().prefix("cranpose web ").tempdir()?;
    web_fixture(root.path())?;
    let mut request = Request::new(root.path().join("Cargo.toml"), Platform::Web);
    request.release = true;
    let plan = engine::plan(&request, &Cancellation::default())?;
    assert_eq!(plan.program, "wasm-pack");
    let arguments = plan.arguments.join(" ");
    assert!(arguments.contains("--target web --release --out-dir"));
    assert!(arguments.contains("-- --locked --no-default-features --features web,renderer-wgpu"));
    assert!(plan.environment.contains_key("CARGO_TARGET_DIR"));
    assert!(
        plan.expected_binary
            .as_ref()
            .is_some_and(|pkg| pkg.ends_with("cranpose-web/release/pkg"))
    );
    Ok(())
}

#[test]
fn the_site_serves_files_under_its_root_only() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("cranpose site ")
        .tempdir()?;
    fs::create_dir(root.path().join("pkg dir"))?;
    fs::write(root.path().join("pkg dir/module.wasm"), [0, 97, 115, 109])?;
    fs::write(root.path().join("index.html"), "page")?;
    let site = web::Site::serve(root.path())?;

    let mut response = ureq::get(&site.url("pkg%20dir/module.wasm")).call()?;
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );
    assert_eq!(response.body_mut().read_to_vec()?, [0, 97, 115, 109]);
    assert_eq!(
        ureq::get(&site.url(""))
            .call()?
            .body_mut()
            .read_to_string()?,
        "page"
    );
    assert!(ureq::get(&site.url("missing.js")).call().is_err());

    assert_eq!(web::served_file(root.path(), "/../secret"), None);
    assert_eq!(
        web::served_file(root.path(), "/pkg%2F..%2F..%2Fsecret"),
        None
    );
    Ok(())
}

#[test]
fn the_recorder_takes_the_first_screen_a_page_leaves_at_each_viewport() -> Result<()> {
    if web::find_chrome().is_none() {
        eprintln!("skipped: no Chrome or Chromium");
        return Ok(());
    }
    let root = tempfile::Builder::new()
        .prefix("cranpose record ")
        .tempdir()?;
    // A page that answers the recorder as a Cranpose page does: when asked to
    // record, it leaves its first screen's records in a global, and on WebGL
    // the stages it built them with. It needs WebGL 2 as such a page does, on a
    // machine without a GPU too. On its own backend it draws on WebGPU (5) at a
    // desktop's viewport and on WebGL (4) at the phone's, as on a Chrome without
    // WebGPU. The last number tells a dense screen (3) from a plain one (2).
    fs::write(
        root.path().join("index.html"),
        "<!doctype html><meta name=\"viewport\" content=\"width=device-width\"><script>\
         if (!document.createElement('canvas').getContext('webgl2')) console.error('no WebGL 2');\
         else if (globalThis.__cranposeRecordFirstScreen) {\
           const desktop = innerWidth > 800;\
           const backend = location.search === '?backend=gl' || !desktop ? 4 : 5;\
           if (backend === 4) globalThis.__cranposeFirstScreenStages = desktop ? 'shape|vs|fs|WIDE=1\\nblit|vs|fs|\\n' : 'blit|vs|fs|\\n';\
           setTimeout(() => { globalThis.__cranposeFirstScreenPipelines = new Uint8Array([7, backend, desktop ? 1 + devicePixelRatio : 1]); }, 50);\
         }</script>",
    )?;
    let mut lines = Vec::new();
    let first_screen = web::record_first_screen(
        root.path(),
        "index.html",
        &Cancellation::default(),
        |line| lines.push(line.to_owned()),
    )?;
    assert_eq!(
        first_screen.pipelines,
        [7, 4, 1, 7, 4, 3, 7, 5, 3, 7, 4, 2, 7, 5, 2],
        "a phone's set once, then each desktop's on WebGL and on WebGPU"
    );
    assert_eq!(
        first_screen.stage_list(),
        "blit|vs|fs|\nshape|vs|fs|WIDE=1\n",
        "the WebGL stages of every run, each once"
    );
    assert_eq!(lines.len(), 6);
    Ok(())
}

#[test]
fn a_page_gets_what_its_first_screens_create_on_webgpu() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("cranpose webgpu ")
        .tempdir()?;
    // The app's web build resolves a stand-in for Cranpose, whose recorder
    // takes what a page leaves in `made`.
    web_fixture(root.path())?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n\n[lib]\ncrate-type=['cdylib','rlib']\n\n[features]\nweb=['dep:cranpose']\n\n[dependencies]\ncranpose={path='own cranpose',optional=true}\n",
    )?;
    let cranpose = root.path().join("own cranpose");
    fs::create_dir_all(cranpose.join("src/web"))?;
    fs::write(
        cranpose.join("Cargo.toml"),
        "[package]\nname='cranpose'\nversion='1.0.0'\nedition='2024'\n",
    )?;
    fs::write(cranpose.join("src/lib.rs"), "")?;
    let manifest = root.path().join("Cargo.toml");
    let cancel = Cancellation::default();
    let web_build = ["--offline", "--features", "web"].map(String::from);
    assert!(
        web::WebGpuRecorder::find(&manifest, &web_build, &cancel)?.is_none(),
        "a Cranpose without the recorder"
    );
    fs::write(
        cranpose.join("src/web/record_first_screen_webgpu.js"),
        "globalThis.__cranposeFirstScreenRecorder = {\
           recorded: async () => globalThis.made ?? null,\
           joined: async records => ({\
             file: 'first_screen_webgpu.json', text: JSON.stringify(records),\
             marker: 'let screens = null;', replacement: `let screens = ${records.length};`,\
           }),\
         };",
    )?;
    let recorder = web::WebGpuRecorder::find(&manifest, &web_build, &cancel)?
        .expect("the web build resolves the recorder");
    if web::find_chrome().is_none() {
        eprintln!("skipped: no Chrome or Chromium");
        return Ok(());
    }
    let site = root.path().join("the site");
    let snippets = site.join("pkg/snippets/cranpose-0123");
    fs::create_dir_all(&snippets)?;
    let script = snippets.join("inline0.js");
    fs::write(&script, "let screens = null;\n")?;
    let page = |made: &str| {
        format!(
            "<!doctype html><meta name=\"viewport\" content=\"width=device-width\"><script>\
             {made}\
             if (globalThis.__cranposeRecordFirstScreen) globalThis.__cranposeFirstScreenPipelines = new Uint8Array([5]);\
             </script>"
        )
    };
    fs::write(
        site.join("index.html"),
        page(
            "if (!location.search) globalThis.made = { z: 1.50, a: innerWidth * devicePixelRatio };",
        ),
    )?;
    let record = || web::record_first_screen_work(&site, "index.html", Some(&recorder), &cancel);
    let screens = record()?
        .webgpu
        .expect("the pages left their first screens");
    let pkg = site.join("pkg");
    assert_eq!(screens.embed(&pkg)?, "first_screen_webgpu.json");
    assert_eq!(
        fs::read_to_string(pkg.join("first_screen_webgpu.json"))?,
        r#"[{"z":1.5,"a":1081.5},{"z":1.5,"a":2560},{"z":1.5,"a":2049}]"#,
        "each viewport's record with its own order of keys"
    );
    assert_eq!(fs::read_to_string(&script)?, "let screens = 3;\n");
    assert!(
        screens.embed(&pkg).is_err(),
        "a page without the line reads no file"
    );
    fs::write(site.join("index.html"), page(""))?;
    assert!(record()?.webgpu.is_none(), "a page that drew on WebGL");
    Ok(())
}

#[test]
fn a_branch_that_no_first_screen_runs_leaves_its_function() -> Result<()> {
    if web::find_chrome().is_none() {
        eprintln!("skipped: no Chrome or Chromium");
        return Ok(());
    }
    let root = tempfile::Builder::new()
        .prefix("cranpose code ")
        .tempdir()?;
    // One branch for the phone, one for the desktop and one that no first
    // screen runs, each with enough code to be worth a move.
    let code = "(local.set $x (i32.add (i32.mul (local.get $x) (i32.const 1103515245)) (i32.const 123456789)))".repeat(6);
    let branch = |screen: u32| {
        format!("(if (i32.eq (local.get $screen) (i32.const {screen})) (then {code}))")
    };
    let wasm = wat::parse_str(format!(
        "(module (func (export \"draw\") (param $screen i32) (result i32) (local $x i32) {} {} {} (local.get $x)))",
        branch(0),
        branch(1),
        branch(2)
    ))?;
    let pkg = root.path().join("built/pkg");
    let site = root.path().join("the site");
    fs::create_dir_all(&pkg)?;
    fs::create_dir_all(site.join("pkg"))?;
    fs::write(pkg.join("page_bg.wasm"), &wasm)?;
    fs::write(
        site.join("index.html"),
        "<!doctype html><meta name=\"viewport\" content=\"width=device-width\"><script type=\"module\">\
         const { instance } = await WebAssembly.instantiateStreaming(fetch('pkg/page_bg.wasm'));\
         instance.exports.draw(innerWidth > 800 ? 1 : 0);\
         globalThis.__cranposeFirstScreenPipelines = new Uint8Array([5]);\
         </script>",
    )?;
    let module = MarkedModule::place(&pkg, &site.join("pkg"))?;
    let cancel = Cancellation::default();
    let work = web::record_first_screen_work(&site, "index.html", None, &cancel)?;
    let told = module.move_unrun_branches(&work.code)?;
    assert!(told.starts_with("Moved 1 branches"), "{told}");
    assert_ne!(fs::read(pkg.join("page_bg.wasm"))?, wasm);
    Ok(())
}

#[test]
fn far_copies_of_a_function_stand_together() -> Result<()> {
    // Sixteen functions of 6 KB and a copy of each after the last one.
    let function = |place: u32| {
        let mut constant = place % 16 + 1;
        let steps: String = (0..700)
            .map(|_| {
                constant = constant.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                format!("(i32.const {constant}) i32.add ")
            })
            .collect();
        format!("(func (export \"f{place}\") (param i32) (result i32) local.get 0 {steps})")
    };
    let functions: String = (0..32).map(function).collect();
    let pkg = tempfile::tempdir()?;
    let module = pkg.path().join("page_bg.wasm");
    fs::write(&module, wat::parse_str(format!("(module {functions})"))?)?;
    let near = |wasm: &[u8]| {
        let mut seen = std::collections::HashMap::new();
        wasm.windows(12)
            .enumerate()
            .filter(|&(at, text)| {
                seen.insert(text.to_vec(), at)
                    .is_some_and(|before| at - before < 32 * 1024)
            })
            .count()
    };
    let before = near(&fs::read(&module)?);
    let told = put_alike_together(pkg.path())?;
    assert!(told.starts_with("Put functions"), "{told}");
    let after = near(&fs::read(&module)?);
    assert!(
        after > before + 40_000,
        "{before} -> {after} bytes with a near copy"
    );

    let lines = wat::parse_str("(module (func) (@custom \".debug_line\" \"offsets\"))")?;
    fs::write(&module, &lines)?;
    let told = put_alike_together(pkg.path())?;
    assert!(told.starts_with("The module stays as it is"), "{told}");
    assert_eq!(fs::read(&module)?, lines);
    Ok(())
}

#[test]
fn a_packaged_page_asks_for_its_files_early() -> Result<()> {
    use early_request::{FIRST_SCREEN_GLSL, FIRST_SCREEN_WEBGPU};

    let site = tempfile::tempdir()?;
    let pkg = site.path().join("pkg");
    fs::create_dir(&pkg)?;
    fs::write(pkg.join("app_bg.wasm"), "")?;
    let document = site.path().join("index.html");
    let page = |script: &str| {
        format!("<!doctype html><title>App</title><script type=\"module\">{script}</script>")
    };

    fs::write(&document, page("import init from './pkg/app.js'; init();"))?;
    let told = early_request::put_into(&document, &pkg)?;
    assert!(
        told.starts_with("The page asks for pkg/app_bg.wasm"),
        "{told}"
    );
    let asks = fs::read_to_string(&document)?;
    let request = asks.find("\"pkg/app_bg.wasm\"").expect("the early request");
    assert!(request < asks.find("<title>").expect("the title"), "{asks}");
    assert!(!asks.contains(FIRST_SCREEN_GLSL), "{asks}");
    assert!(!asks.contains(FIRST_SCREEN_WEBGPU), "{asks}");

    fs::write(pkg.join(FIRST_SCREEN_GLSL), "")?;
    fs::write(pkg.join(FIRST_SCREEN_WEBGPU), "")?;
    let told = early_request::put_into(&document, &pkg)?;
    assert!(
        told.starts_with(
            "The page asks for pkg/app_bg.wasm, pkg/first_screen_glsl.txt, \
             pkg/first_screen_webgpu.json"
        ),
        "{told}"
    );
    let asks = fs::read_to_string(&document)?;
    assert!(asks.contains("\"pkg/first_screen_glsl.txt\""), "{asks}");
    assert!(asks.contains("\"pkg/first_screen_webgpu.json\""), "{asks}");

    let chooses = page("import(gpu ? './pkg/app.js' : './pkg/cpu.js');");
    fs::write(&document, &chooses)?;
    let told = early_request::put_into(&document, &pkg)?;
    assert!(
        told.starts_with("The page's document stays as it is"),
        "{told}"
    );
    assert_eq!(fs::read_to_string(&document)?, chooses);
    Ok(())
}

/// An app whose web feature brings in a stand-in for Cranpose's
/// `cranpose-shader-precompile`: its `cranpose-first-screen-glsl` writes how many
/// stages it read.
fn glsl_writer_fixture(root: &Path) -> Result<()> {
    web_fixture(root)?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n\n[lib]\ncrate-type=['cdylib','rlib']\n\n[features]\ndefault=['desktop']\ndesktop=[]\nweb=['dep:cranpose-shader-precompile']\nrenderer-wgpu=[]\n\n[dependencies]\ncranpose-shader-precompile={path='shader precompile',optional=true}\n",
    )?;
    let templates = root.join("shader precompile");
    fs::create_dir_all(templates.join("src/bin"))?;
    fs::write(
        templates.join("Cargo.toml"),
        "[package]\nname='cranpose-shader-precompile'\nversion='1.0.0'\nedition='2024'\n",
    )?;
    fs::write(templates.join("src/lib.rs"), "")?;
    fs::write(
        templates.join("src/bin/cranpose-first-screen-glsl.rs"),
        "fn main() {\
           let args: Vec<String> = std::env::args().skip(1).collect();\
           let stages = std::fs::read_to_string(&args[0]).expect(\"stages\");\
           std::fs::write(&args[1], format!(\"{} stages\", stages.lines().count())).expect(\"out\");\
         }\n",
    )?;
    let status = std::process::Command::new(cranpose_build::tools::tool("cargo")?)
        .args(["generate-lockfile", "--offline"])
        .current_dir(&templates)
        .status()?;
    assert!(status.success());
    Ok(())
}

#[test]
fn the_glsl_writer_is_the_one_the_web_build_resolves() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("cranpose glsl ")
        .tempdir()?;
    glsl_writer_fixture(root.path())?;
    let manifest = root.path().join("Cargo.toml");
    let cancel = Cancellation::default();
    let web_build: Vec<String> = ["--offline", "--no-default-features", "--features", "web"]
        .map(String::from)
        .into();
    let writer = web::GlslWriter::find(&manifest, &web_build, &cancel)?
        .expect("the web build resolves the writer");
    let stages = root.path().join("first screen stages.txt");
    fs::write(&stages, "blit|vs|fs|\nshape|vs|fs|WIDE=1\n")?;
    let out = root.path().join("pkg dir/first_screen_glsl.txt");
    fs::create_dir_all(out.parent().expect("pkg dir"))?;
    writer.write(
        &stages,
        &out,
        &root.path().join("target/glsl writer"),
        &cancel,
        |_| {},
    )?;
    assert_eq!(fs::read_to_string(&out)?, "2 stages");
    assert!(
        web::GlslWriter::find(&manifest, &["--offline".into()], &cancel)?.is_none(),
        "the desktop build resolves no writer"
    );
    Ok(())
}

/// Cargo takes the sources of a Git dependency for ones that never change. Old
/// times on the files of the second revision stand for that here.
#[test]
fn the_glsl_writer_of_another_revision_builds_anew() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("cranpose glsl ")
        .tempdir()?;
    let cancel = Cancellation::default();
    let web_build: Vec<String> = ["--offline", "--no-default-features", "--features", "web"]
        .map(String::from)
        .into();
    let stages = root.path().join("stages.txt");
    fs::write(&stages, "blit|vs|fs|\n")?;
    let out = root.path().join("first_screen_glsl.txt");
    for revision in ["old", "new"] {
        let app = root.path().join(revision);
        fs::create_dir_all(&app)?;
        glsl_writer_fixture(&app)?;
        let source = app.join("shader precompile/src/bin/cranpose-first-screen-glsl.rs");
        let text = fs::read_to_string(&source)?.replace("stages\"", &format!("{revision}\""));
        fs::write(&source, text)?;
        for file in [
            source,
            app.join("shader precompile/src/lib.rs"),
            app.join("shader precompile/Cargo.toml"),
        ] {
            fs::File::options()
                .write(true)
                .open(file)?
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))?;
        }
        web::GlslWriter::find(&app.join("Cargo.toml"), &web_build, &cancel)?
            .expect("the web build resolves the writer")
            .write(
                &stages,
                &out,
                &root.path().join("glsl-writer"),
                &cancel,
                |_| {},
            )?;
        assert_eq!(fs::read_to_string(&out)?, format!("1 {revision}"));
    }
    Ok(())
}

#[test]
fn a_page_with_its_glsl_file_fetches_it_ahead_of_the_module() -> Result<()> {
    let root = tempfile::Builder::new().prefix("cranpose pkg ").tempdir()?;
    let snippets = root.path().join("snippets/cranpose-0123");
    fs::create_dir_all(&snippets)?;
    let script = snippets.join("inline0.js");
    let other = snippets.join("inline1.js");
    fs::write(
        &script,
        "let __cranposeFirstScreenGlsl = false;\nlet file;\n",
    )?;
    fs::write(&other, "let file;\n")?;
    web::fetch_first_screen_glsl_ahead(root.path())?;
    assert_eq!(
        fs::read_to_string(&script)?,
        "let __cranposeFirstScreenGlsl = true;\nlet file;\n"
    );
    assert_eq!(fs::read_to_string(&other)?, "let file;\n");
    web::fetch_first_screen_glsl_ahead(&root.path().join("a page without scripts"))?;
    Ok(())
}
