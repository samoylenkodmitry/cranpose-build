use super::*;

const APP: &str = "#[composable]\nfn App() {\n    Text(\"a\");\n    Text(12);\n}\n\nstruct Palette { accent: f32 }\n\nfn main() {}\n";

#[test]
fn terminal_output_renders_compiler_json_instead_of_raw_objects() {
    for (line, text) in [
        (
            r#"{"$message_type":"diagnostic","level":"error","message":"cannot find function broken"}"#,
            Some("cannot find function broken"),
        ),
        (
            r#"{"$message_type":"diagnostic","level":"error","message":"cannot find function broken","rendered":"error[E0425]: cannot find function `broken`\n --> src/main.rs:2:5\n"}"#,
            Some("error[E0425]: cannot find function `broken`\n --> src/main.rs:2:5"),
        ),
        (
            r#"{"reason":"compiler-message","message":{"level":"warning","message":"unused","rendered":"warning: unused\n --> src/lib.rs:1:1\n"}}"#,
            Some("warning: unused\n --> src/lib.rs:1:1"),
        ),
        (
            "{\"level\":\"INFO\",\"message\":\"Hot-patching: \\u001b[32msrc/main.rs\\u001b[0m took \\u001b[33m623ms\\u001b[0m\"}",
            Some("Hot-patching: src/main.rs took 623ms"),
        ),
        ("   Compiling app v0.1.0", Some("   Compiling app v0.1.0")),
        (
            "Blocking waiting for file lock on build directory",
            Some("Blocking waiting for file lock on build directory"),
        ),
        (
            r#"{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#bytemuck@1.25.2","filenames":["C:\\target\\libbytemuck.rlib"],"fresh":false}"#,
            None,
        ),
        (
            "     Running `C:\\Users\\dev\\.rustup\\toolchains\\stable-x86_64-pc-windows-msvc\\bin\\rustc.exe --crate-name bytemuck --edition=2018 C:\\Users\\dev\\.cargo\\registry\\src\\index.crates.io-1949cf8c6b5b557f\\bytemuck-1.25.2\\src\\lib.rs`",
            None,
        ),
        ("       Fresh bytemuck v1.25.2", None),
        ("       Dirty app v0.1.0: the file changed", None),
        // A build script's own JSON is not Cargo's and stays visible.
        (
            r#"{"my-script":"report","ok":true}"#,
            Some(r#"{"my-script":"report","ok":true}"#),
        ),
    ] {
        assert_eq!(terminal_output(line).as_deref(), text, "{line}");
    }
}

#[test]
fn patched_events_report_dx_timing_and_end_to_end_latency() {
    let message = "Hot-patching: src/main.rs took 623ms";
    assert_eq!(
        patched_message(message, Some(Duration::from_millis(4520))),
        "Hot-patching: src/main.rs took 623ms (4.5s end to end)"
    );
    assert_eq!(patched_message(message, None), message);
}

#[test]
fn reporter_delivers_source_maps_through_the_caller_callback() {
    use std::sync::{Arc, Mutex};

    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = events.clone();
    let reporter = Reporter::callback(true, move |event| {
        captured.lock().expect("events").push(event);
    });

    reporter.studio(serde_json::json!({
        "cranposeDev": "sourceMap",
        "private": "C:/cache/launcher",
        "original": "C:/projects/app"
    }));

    let events = events.lock().expect("events");
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        Event::Studio(value)
            if value["cranposeDev"] == "sourceMap"
                && value["private"] == "C:/cache/launcher"
                && value["original"] == "C:/projects/app"
    ));
}

fn project() -> (tempfile::TempDir, DevWorkspace) {
    let temp = tempfile::tempdir().expect("temp");
    let root = temp.path().join("app");
    fs::create_dir_all(root.join("src")).expect("source directory");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    fs::write(root.join("src/main.rs"), APP).expect("source");
    let metadata = crate::workspace::Metadata {
        workspace_root: root.clone(),
        target_directory: root.join("target"),
        packages: vec![crate::workspace::Package {
            id: "app".into(),
            name: "app".into(),
            features: Default::default(),
            manifest_path: root.join("Cargo.toml"),
            dependencies: vec![],
            targets: vec![],
        }],
    };
    let workspace = DevWorkspace::prepare(
        &metadata,
        &temp.path().join("cache/project"),
        &temp.path().join("cache/macros"),
    )
    .expect("prepare");
    (temp, workspace)
}

#[test]
fn saved_files_become_values_patches_or_rebuilds_with_reasons() {
    let (_temp, mut workspace) = project();
    let source = workspace.original.join("src/main.rs");
    let main = Path::new("src/main.rs");
    let mut compiled = compiled_sources(&workspace.sources);
    let save = |text: &str| fs::write(&source, text).expect("save");
    // A wider literal moves later columns but keeps the compiled schema.
    let wider = APP.replace("\"a\"", "\"a much longer label\"");
    save(&wider);
    assert_eq!(
        change(&workspace, &compiled, main, true),
        values(wider.clone())
    );
    workspace.sources.insert(main.into(), wider.clone());
    // Returning to the compiled text restores its values; it is not unchanged.
    save(APP);
    assert_eq!(
        change(&workspace, &compiled, main, true),
        values(APP.into())
    );
    // Structural body edits compile against the compiled source, not the edited text.
    let structural = wider.replace("    Text(12);\n", "    Text(12);\n    Text(\"added\");\n");
    save(&structural);
    assert_eq!(
        change(&workspace, &compiled, main, true),
        Change::Compile(structural.clone())
    );
    assert_eq!(
        change(&workspace, &compiled, main, false),
        Change::Restart("`src/main.rs` changed".into())
    );
    compiled.insert(main.into(), structural.clone().into());
    workspace.sources.insert(main.into(), structural.clone());
    assert_eq!(change(&workspace, &compiled, main, true), Change::Unchanged);
    let changed_literal = structural.replace("\"added\"", "\"updated\"");
    save(&changed_literal);
    assert_eq!(
        change(&workspace, &compiled, main, true),
        values(changed_literal)
    );
    save(&structural.replace("accent: f32", "accent: f64"));
    assert_eq!(
        change(&workspace, &compiled, main, true),
        Change::Restart("Struct `Palette` fields changed".into())
    );
    save(&structural.replace("fn main() {}", "fn main() {"));
    assert!(matches!(
        change(&workspace, &compiled, main, true),
        Change::Invalid(error) if error.starts_with("src/main.rs: ")
    ));
    fs::remove_file(&source).expect("remove");
    assert_eq!(
        change(&workspace, &compiled, main, true),
        Change::Restart("`src/main.rs` removed".into())
    );
}

#[test]
fn watched_paths_survive_windows_canonicalization() {
    let (_temp, workspace) = project();
    let root = &workspace.original;
    let source = root.join("src/main.rs");
    assert!(source.is_file());
    // Windows canonicalization prefixes absolute paths with `\\?\`. The root is
    // stored without that prefix, so the watcher must strip it before comparing.
    let canonical = source.canonicalize().expect("canonical source");
    let relative = relevant_path(root, &root.join("target"), canonical);
    assert_eq!(relative.as_deref(), Some(Path::new("src/main.rs")));
}

#[test]
fn other_files_rebuild_only_when_their_content_changes() {
    let (_temp, workspace) = project();
    let compiled = compiled_sources(&workspace.sources);
    let manifest = workspace.original.join("Cargo.toml");
    let original = fs::read_to_string(&manifest).expect("manifest");
    fs::write(&manifest, &original).expect("identical rewrite");
    assert_eq!(
        change(&workspace, &compiled, Path::new("Cargo.toml"), true),
        Change::Unchanged
    );
    fs::write(&manifest, format!("{original}[features]\nextra=[]\n")).expect("edit");
    assert_eq!(
        change(&workspace, &compiled, Path::new("Cargo.toml"), true),
        Change::Restart("`Cargo.toml` changed".into())
    );
    // Editors' short-lived files never existed in the private copy.
    assert_eq!(
        change(
            &workspace,
            &compiled,
            Path::new("assets/temporary.json"),
            true
        ),
        Change::Unchanged
    );
    fs::create_dir_all(workspace.original.join("assets")).expect("assets");
    fs::write(workspace.original.join("assets/icon.svg"), "<svg/>").expect("asset");
    assert_eq!(
        change(&workspace, &compiled, Path::new("assets/icon.svg"), true),
        Change::Restart("`assets/icon.svg` changed".into())
    );
    fs::write(workspace.original.join("build.rs"), "fn main() {}").expect("build script");
    assert_eq!(
        change(&workspace, &compiled, Path::new("build.rs"), true),
        Change::Restart("`build.rs` changed".into())
    );
    // A new module is written for the compiler; its `mod` item rebuilds the preview.
    fs::write(workspace.original.join("src/widgets.rs"), "fn chip() {}").expect("module");
    assert_eq!(
        change(&workspace, &compiled, Path::new("src/widgets.rs"), true),
        Change::Compile("fn chip() {}".into())
    );
}

#[test]
fn rebuild_requests_wait_for_quiet_edits_and_can_be_withdrawn() {
    let start = Instant::now();
    let mut rebuild = Rebuild::default();
    assert_eq!(rebuild.due(start), None);
    rebuild.request("Struct `Palette` fields changed", start + REBUILD_DELAY);
    assert_eq!(rebuild.due(start + Duration::from_millis(100)), None);
    // Another restart-class save moves the deadline.
    rebuild.request(
        "Struct `Palette` fields changed",
        start + Duration::from_millis(300) + REBUILD_DELAY,
    );
    assert_eq!(rebuild.due(start + REBUILD_DELAY), None);
    assert_eq!(
        rebuild.due(start + Duration::from_millis(700)).as_deref(),
        Some("Struct `Palette` fields changed")
    );
    assert_eq!(rebuild.due(start + Duration::from_secs(5)), None);
    // A syntax error or a reverted edit withdraws the pending request.
    rebuild.request("`main` changed", start);
    rebuild.cancel();
    assert_eq!(rebuild.due(start + Duration::from_secs(5)), None);
}

#[test]
fn only_failed_patch_mechanics_request_a_rebuild() {
    let mut patches = Patches::default();
    let failed = |compile_error| Compiler::BuildFailed { compile_error };
    // The initial build failing is the user's to fix; there is no running patch base.
    assert_eq!(patches.report(failed(false)), None);
    patches.started(Path::new("src/main.rs"));
    assert_eq!(patches.report(Compiler::CompileError), None);
    assert_eq!(patches.report(failed(false)), None);
    // Workspace dependency crates embed their diagnostics in the failure itself.
    patches.started(Path::new("src/main.rs"));
    assert_eq!(patches.report(failed(true)), None);
    patches.started(Path::new("src/main.rs"));
    assert_eq!(patches.report(Compiler::Patched("patched".into())), None);
    assert_eq!(patches.report(failed(false)), None);
    patches.started(Path::new("src/main.rs"));
    assert_eq!(
        patches.report(failed(false)),
        Some(Outcome::Unbuilt("Hot patch could not be built".into()))
    );
    assert_eq!(
        patches.report(Compiler::PatchFailed(
            "Hot patch failed: Invalid build id".into()
        )),
        Some(Outcome::Behind("Hot patch failed: Invalid build id".into()))
    );
}

#[test]
fn a_patch_dropped_before_the_preview_connects_is_sent_again() {
    let main = Path::new("src/main.rs");
    let mut patches = Patches::default();
    patches.started(main);
    // An edit saved right after launch reaches the compiler before the preview.
    assert_eq!(patches.report(Compiler::Unconnected), Some(Outcome::Unsent));
    assert!(
        !patches.building,
        "a dropped patch must not hold back later edits"
    );
    assert_eq!(patches.unsent().collect::<Vec<_>>(), [main]);
    // The compiler keeps the dropped text, so a resend must differ from it
    // and from every earlier resend, and still be Rust.
    let dropped = "fn main() {}\n";
    let first = patches.resent_source(main, dropped).into_owned();
    patches.resent();
    assert_eq!(patches.report(Compiler::Unconnected), Some(Outcome::Unsent));
    let second = patches.resent_source(main, dropped).into_owned();
    assert_ne!(first, dropped);
    assert_ne!(second, first);
    for resent in [&first, &second] {
        syn::parse_file(resent).expect("a resent source parses");
    }
    assert_eq!(
        patches.resent_source(Path::new("Cargo.toml"), "[package]\n"),
        "[package]\n",
        "only Rust sources gain an item"
    );
    patches.resent();
    assert_eq!(patches.report(Compiler::Patched("patched".into())), None);
    assert_eq!(patches.unsent().count(), 0);

    // A preview that never connects asks for a restart instead of retrying forever.
    patches.started(main);
    for _ in 0..Patches::UNCONNECTED_LIMIT {
        assert_eq!(patches.report(Compiler::Unconnected), Some(Outcome::Unsent));
        patches.resent();
    }
    assert_eq!(
        patches.report(Compiler::Unconnected),
        Some(Outcome::Behind(
            "Hot patch failed: the preview is not connected to the compiler".into()
        ))
    );
    assert_eq!(patches.unsent().count(), 0);
}

#[test]
fn recognizes_hot_patch_outcomes_in_compiler_output() {
    for (line, report) in [
        (
            r#"{"level":"INFO","message":"Hot-patching: \u001b[32msrc/main.rs\u001b[0m took \u001b[33m623ms\u001b[0m","timestamp":"  5.07s"}"#,
            Some(Compiler::Patched(
                "Hot-patching: src/main.rs took 623ms".into(),
            )),
        ),
        (
            r#"{"$message_type":"diagnostic","children":[],"code":null,"level":"error","message":"cannot add `&str` to `i32`","spans":[]}"#,
            Some(Compiler::CompileError),
        ),
        (
            r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types"}}"#,
            Some(Compiler::CompileError),
        ),
        (
            r#"{"$message_type":"diagnostic","level":"warning","message":"unused variable"}"#,
            None,
        ),
        (
            r#"{"level":"ERROR","message":"\u001b[31mBuild failed\u001b[0m: Cargo build failed - no output location.","timestamp":"  3.22s"}"#,
            Some(Compiler::BuildFailed {
                compile_error: false,
            }),
        ),
        (
            r#"{"level":"ERROR","message":"Build failed: Failed to replay workspace crate 'app'\n 1: Failed to compile workspace dep crate 'app':\n {\"$message_type\":\"diagnostic\",\"message\":\"literal out of range for `i32`\",\"level\":\"error\"}"}"#,
            Some(Compiler::BuildFailed {
                compile_error: true,
            }),
        ),
        (
            r#"{"level":"ERROR","message":"Failed to hot-patch app: Invalid build id","timestamp":"  9.1s"}"#,
            Some(Compiler::PatchFailed(
                "Hot patch failed: Invalid build id".into(),
            )),
        ),
        (
            r#"{"level":"INFO","message":"Starting full rebuild: No debug symbols in the patch output.","timestamp":"  9.1s"}"#,
            Some(Compiler::PatchFailed(
                "Hot patch failed: No debug symbols in the patch output.".into(),
            )),
        ),
        (
            r#"{"level":"WARN","message":"No clients to hotreload - try reloading the app!","timestamp":"  9.1s"}"#,
            Some(Compiler::PatchFailed(
                "Hot patch failed: the preview is not connected to the compiler".into(),
            )),
        ),
        (
            r#"{"level":"WARN","message":"Ignoring patch rebuild for BuildId(0) since there is no existing build.","timestamp":"  1.14s"}"#,
            Some(Compiler::PatchFailed("Previous build failed".into())),
        ),
        (
            r#"{"level":"WARN","message":"Ignoring hotpatch since there is no ASLR reference. Is the client connected?","timestamp":" 61.54s"}"#,
            Some(Compiler::Unconnected),
        ),
        (
            r#"{"level":"INFO","message":"Build completed successfully in 1.2s, launching app! 💫"}"#,
            None,
        ),
        ("   Compiling app v0.1.0", None),
    ] {
        assert_eq!(compiler_report(line), report, "{line}");
    }
}

#[test]
fn compiler_diagnostics_map_windows_escaping_and_private_launcher_paths() {
    let windows =
        serde_json::json!({"message": {"spans": [{"file_name": r"C:\cache\session\src\main.rs"}]}})
            .to_string();
    let result: serde_json::Value = serde_json::from_str(&map_output(
        &windows,
        &[(
            PathBuf::from(r"C:\cache\session"),
            PathBuf::from(r"C:\project"),
        )],
    ))
    .expect("mapped JSON");
    assert_eq!(
        result["message"]["spans"][0]["file_name"],
        r"C:\project\src\main.rs"
    );
    let result = map_output(
        ".cranpose-dev/launcher/src/main.rs:12",
        &[(".cranpose-dev/launcher".into(), "/project/app".into())],
    );
    assert_eq!(result, "/project/app/src/main.rs:12");
}

#[test]
fn filters_build_and_editor_noise_before_debounce_without_losing_atomic_save_paths() {
    let directory = tempfile::tempdir().expect("directory");
    let root = directory.path().canonicalize().expect("root");
    let target = root.join("custom-output");
    for name in [
        "target/events.json",
        ".idea/workspace.xml",
        ".git/index.lock",
        "node_modules/lib.rs",
        ".gradle/settings.toml",
        ".intellijPlatform/index.json",
        ".venv/library.rs",
        "custom-output/build.rs",
        "src/.main.rs.swp",
    ] {
        assert_eq!(
            relevant_path(&root, &target, root.join(name)),
            None,
            "{name}"
        );
    }
    for name in [
        "src/main.rs",
        "Cargo.toml",
        "Cargo.lock",
        "assets/icon.png",
        "src/new.rs",
    ] {
        assert_eq!(
            relevant_path(&root, &target, root.join(name)),
            Some(name.into()),
            "{name}"
        );
    }
    assert!(
        relevant_path(
            &root,
            &target,
            root.parent().expect("parent").join("outside.rs")
        )
        .is_none()
    );
    fs::create_dir_all(root.join("src")).expect("src");
    fs::write(root.join("src/main.rs"), "fn main() {}").expect("source");
    let temporary = root.join("src/main.rs.tmp");
    fs::write(&temporary, "fn main() { println!(\"edited\"); }").expect("temporary");
    fs::rename(temporary, root.join("src/main.rs")).expect("atomic save");
    assert_eq!(
        relevant_path(&root, &target, root.join("src/main.rs")),
        Some("src/main.rs".into())
    );
    fs::remove_file(root.join("src/main.rs")).expect("remove");
    assert_eq!(
        relevant_path(&root, &target, root.join("src/main.rs")),
        Some("src/main.rs".into())
    );
}

fn values(source: String) -> Change {
    let catalog = Catalog::parse(&source).expect("catalog");
    Change::Values { source, catalog }
}
