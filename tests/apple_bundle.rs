#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::Result;
use cranpose_build::Config;
#[cfg(target_os = "macos")]
use cranpose_build::{Cancellation, Host, Request, engine, tools};
use std::fs;
#[cfg(target_os = "macos")]
use std::process::Command;

#[test]
fn reads_macos_bundle_configuration() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("CranposeBuild.toml"),
        "[macos]\n\
         plist = \"platform/macos/Info.plist\"\n\
         icon = \"assets/App.icns\"\n\
         resources = [\"assets/extra.txt\"]\n\
         entitlements = \"platform/macos/entitlements.plist\"\n",
    )?;
    let config = Config::read(root.path())?;
    assert_eq!(
        config.macos.plist.as_deref(),
        Some(std::path::Path::new("platform/macos/Info.plist"))
    );
    assert_eq!(
        config.macos.icon.as_deref(),
        Some(std::path::Path::new("assets/App.icns"))
    );
    assert_eq!(
        config.macos.entitlements.as_deref(),
        Some(std::path::Path::new("platform/macos/entitlements.plist"))
    );
    assert_eq!(config.macos.resources.len(), 1);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn macos_package_merges_usage_plist_and_stages_icon() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("cranpose macos bundle ")
        .tempdir()?;
    fs::create_dir_all(root.path().join("src"))?;
    fs::create_dir_all(root.path().join("assets"))?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='bundle-fixture'\nversion='0.2.0'\nedition='2024'\n",
    )?;
    fs::write(root.path().join("src/main.rs"), "fn main() {}\n")?;
    fs::write(root.path().join("assets/AppIcon.icns"), b"ICNS-STUB")?;
    fs::write(
        root.path().join("Info.plist"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>NSMicrophoneUsageDescription</key><string>Custom mic reason</string>\n\
         </dict></plist>\n",
    )?;
    fs::write(
        root.path().join("CranposeBuild.toml"),
        "[app]\nname = \"BundleFixture\"\nidentifier = \"dev.cranpose.bundlefixture\"\n\n\
         [macos]\nplist = \"Info.plist\"\nicon = \"assets/AppIcon.icns\"\n",
    )?;

    let status = Command::new(tools::tool("cargo")?)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root.path())
        .status()?;
    assert!(status.success());

    let target_dir = root.path().join("custom target");
    let caps_dir = target_dir.join("cranpose");
    fs::create_dir_all(caps_dir.join("bundle-fixture-usage/en.lproj"))?;
    fs::write(
        caps_dir.join("bundle-fixture-usage.plist"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>NSCameraUsageDescription</key><string>Use camera for video calls.</string>\n\
         <key>NSMicrophoneUsageDescription</key><string>Generated mic reason</string>\n\
         </dict></plist>\n",
    )?;
    fs::write(
        caps_dir.join("bundle-fixture-usage/en.lproj/InfoPlist.strings"),
        "\"NSCameraUsageDescription\" = \"Use camera for video calls.\";\n",
    )?;

    let mut request = Request::new(root.path().join("Cargo.toml"), Host::default().native());
    request.target_dir = Some(target_dir);
    let artifact = engine::build(&request, &Cancellation::default(), |_| {})?;

    let plist_val = plist::Value::from_file(artifact.path.join("Contents/Info.plist"))?;
    let dict = plist_val
        .as_dictionary()
        .context("Info.plist must be a dictionary")?;
    assert_eq!(
        dict.get("NSCameraUsageDescription")
            .and_then(plist::Value::as_string),
        Some("Use camera for video calls.")
    );
    assert_eq!(
        dict.get("NSMicrophoneUsageDescription")
            .and_then(plist::Value::as_string),
        Some("Custom mic reason")
    );
    assert_eq!(
        dict.get("CFBundleIconFile")
            .and_then(plist::Value::as_string),
        Some("AppIcon")
    );
    assert_eq!(
        dict.get("NSHighResolutionCapable")
            .and_then(plist::Value::as_boolean),
        Some(true)
    );
    let resources = artifact.path.join("Contents/Resources");
    assert_eq!(fs::read(resources.join("AppIcon.icns"))?, b"ICNS-STUB");
    assert!(resources.join("en.lproj/InfoPlist.strings").is_file());
    Ok(())
}
