# Cranpose Build

A Rust CLI and library for cross-platform builds, packaging and device launch.
Applications build on your computer. Apple platforms can also build on a GitHub
macOS runner when you pass `--on github`, so a Linux or Windows computer can make
macOS and iOS packages.

```console
cranpose-build doctor
cranpose-build setup --platform linux
cranpose-build plan --platform windows
cranpose-build build --platform windows --release
cranpose-build devices --platform android
cranpose-build run --platform android --device emulator-5554
cranpose-build run --platform ios-sim --device <simulator-UDID>
cranpose-build init-ci
cranpose-build build --platform mac --on github
cranpose-build run --platform ios --on github --device <iPhone-UDID>
cranpose-build build --platform web --release
cranpose-build dev --manifest-path /path/to/app/Cargo.toml
```

## Platforms

| Application | Build backend | Package and launch |
|---|---|---|
| macOS ARM64 / Intel | Native Cargo; a GitHub macOS runner with `--on github`; cargo-zigbuild with a user-provided Apple SDK elsewhere | `.app`, ad-hoc signing on macOS, native launch |
| Linux x64 / ARM64 | Native Cargo or cargo-zigbuild with Zig and required target libraries | Executable, assets and configured runtime libraries; native launch |
| Windows x64 / ARM64 | Native MSVC Cargo or cargo-xwin with LLVM and Microsoft SDK/CRT | Executable, assets and configured runtime libraries; native launch |
| Android | Existing Cranpose Gradle project, SDK and NDK | APK, adb install and launch |
| iOS devices / simulators | Cargo and Xcode on macOS, or a GitHub macOS runner with `--on github` | `.app` and device `.ipa`; Xcode device/simulator install and launch on macOS; xtool device install elsewhere |
| Web | wasm-pack; headless Chrome or Chromium records a release build's first screen | A page directory with the HTML page, `pkg/` and assets; `run` serves it on this computer and opens the default browser |

A Linux x64 release build leaves the unwind tables out of a program whose
`[profile.release]` sets `panic = "abort"` and `strip = true`. It also keeps one
copy of equal functions and packs the relocations. Together they make the
benchmark application of Cranpose 13.5 % smaller (15.3 MB instead of 17.6 MB).
A program keeps its tables if its C++ code catches exceptions or if its project
chooses a linker. The relocations are packed on a computer with glibc 2.36 or
newer, and the program then needs glibc 2.36.

Foreign applications still need their OS, VM or device to run. The iOS simulator
runs only on macOS. Apple SDKs are not redistributed. Native dependencies
may require a target sysroot: `doctor` checks base tools, while compilation reports
project-specific missing libraries. A desktop package is not automatically
static, notarized or store-ready.

## Apple apps from Linux or Windows

Apple's SDK license allows the SDK only on Apple computers, so macOS and iOS
code compiles on a Mac. GitHub-hosted macOS runners are free for public
repositories; private repositories spend the account's Actions minutes.

1. Push the project to GitHub with `origin` as its remote, and sign in with the
   [GitHub CLI](https://cli.github.com) (`gh auth login`).
2. Run `cranpose-build init-ci`. It writes `.github/workflows/cranpose-build.yml`,
   which calls this repository's [Apple workflow](.github/workflows/apple.yml).
   Commit the file to the default branch and push it.
3. Run `cranpose-build build --platform ios --on github`. The tool commits the
   working tree, including untracked files that Git does not ignore, to a
   temporary `cranpose-build/*` branch without changing your index or files. It
   starts the workflow on that branch, waits for the run, downloads the package
   into `dist/cranpose/<platform>/<profile>` and deletes the branch. Ctrl+C
   cancels the run. The snapshot commit says `[skip ci]`, so push-triggered
   workflows skip it.

The run keeps the package as a workflow artifact for 14 days. Platforms are
`mac`, `mac-intel`, `ios`, `ios-sim` and `ios-sim-intel`.

A macOS package is an ad-hoc signed `.app`. Another Mac opens it after its owner
chooses **Open Anyway** in **System Settings > Privacy & Security**. Notarization,
which removes that step, needs a paid Apple Developer Program membership.

An iOS device build without `ios.identity` is an `.ipa` that a device installs
only after a signing tool signs it for that device. On Linux, or on Windows inside
WSL, `cranpose-build run --platform ios --device <UDID>` and `launch` call
[xtool](https://xtool.sh), which signs the app with your Apple account and installs
it over USB. `devices --platform ios` lists connected iPhones through xtool. With a
free Apple ID, the app expires after 7 days and the account can install 3 apps.
xtool registers the app under its own bundle ID, so open it on the device. Other
people install the same `.ipa` by signing it with their own Apple account, for
example with AltStore, SideStore or xtool. Sharing a signed app through TestFlight
or the App Store needs a paid membership.

## Install and setup

Download the ZIP for your OS and architecture from
[Releases](https://github.com/samoylenkodmitry/cranpose-build/releases/latest),
verify its accompanying SHA256, and extract `cranpose-build` (`.exe` on Windows).
Prebuilt downloads cover ARM64 and x86-64 macOS, Linux and Windows and do not
require Git. Put the executable on PATH or invoke it by its full path.

Alternatively, install from source with Cargo:

```console
cargo install --locked --git https://github.com/samoylenkodmitry/cranpose-build
```

`setup` installs the Rust target and pinned Cargo backend in `~/.cranpose-build`
(override with `CRANPOSE_BUILD_HOME`). Zig builds also get Zig 0.15.2 from its
official server, checked against its published SHA256. Setup does not install Git,
replace Rust, change shell profiles or accept SDK licenses. Rust, platform SDKs,
LLVM/MSVC and a JDK remain prerequisites; `doctor` provides their setup guidance.

On Windows, `doctor --platform windows` checks the Visual Studio installation
Rust links with: the MSVC build tools, a Windows SDK and, for x64 builds, C++
ATL. Cranpose's x64 renderer links Microsoft's static DirectX shader compiler,
which needs ATL's `atls.lib`; without it the link stops with `LNK1104`.
`setup` opens the Visual Studio Installer with the missing components selected,
or winget on a PC without Visual Studio, and you confirm the installation there.
Builds through cargo-xwin set `XWIN_INCLUDE_ATL=true` and keep their SDK in
`~/.cranpose-build/xwin-atl`, because cargo-xwin adds ATL only to a new cache.
`XWIN_CACHE_DIR` chooses another cache.
`LLVM_HOME`, `JAVA_HOME`, `ANDROID_HOME`, `SDKROOT` and Cargo's environment variables
are supported. SDK downloads require network access; builds can use `--offline`
after Cargo/Gradle dependencies are cached.

## Project configuration

Use the package directory or `--manifest-path` and `--package`. A simple desktop
binary needs no configuration. Optional `CranposeBuild.toml` beside Cargo.toml:

```toml
[app]
name = "My App"
identifier = "dev.example.myapp"
assets = ["assets"]

[targets.ios]
bin = "myapp-ios"
features = ["ios"]
no_default_features = true

[targets.linux.env]
PKG_CONFIG_SYSROOT_DIR = "/opt/my-linux-sysroot"

[android]
directory = "android"
module = "app"

# Pass existing Gradle project properties without modifying build scripts.
[android.properties]
showcaseAbi = "arm64-v8a"

[ios]
plist = "ios/Info.plist"
resources = ["ios/AppIcon.png"]
# A signed device build needs an identity and a matching provisioning profile.
# Without them, the device build is an IPA for xtool, AltStore or SideStore.
# identity = "Apple Development: ..."
# provisioning_profile = "local/development.mobileprovision"
# entitlements = "local/entitlements.plist"

[web]
index = "index.html"
```

An iOS package's `Info.plist` gets `CADisableMinimumFrameDurationOnPhone` set to
true unless the app's `ios.plist` sets the key. An iPhone with a ProMotion
display draws the app at most 60 frames a second without it.

Targets are `mac`, `mac-intel`, `linux`, `linux-arm`, `windows`, `windows-arm`,
`android`, `ios`, `ios-sim`, `ios-sim-intel` and `web`. OS configuration, such as
`targets.ios`, also applies to its variants. Desktop builds keep existing default
features. iOS selects the package's `ios` feature with defaults disabled unless
overridden. `runtime_files` can copy explicitly selected shared libraries beside
the executable; linkage remains the application's concern.

Builds use Cargo.lock with `--locked`. Source files and application release
configuration are unchanged. No hot-reload instrumentation is injected.
Outputs are isolated beneath `dist/cranpose/<platform>/<profile>`, including the
application, a ZIP (an IPA for iOS devices), its SHA256 and `artifact.json`. Use `--target-dir` for Cargo caches
and `--output-dir` for packages. A `.gitignore` in the output root keeps packages
out of Git. Failures do not publish successful artifacts.
The build directory is portable: copy it to the matching OS and run
`cranpose-build launch --artifact /path/to/build-directory/artifact.json`.
Manifest paths are relative to that directory; moving a package does not require
the original developer's checkout or home directory.

`--json` provides typed events for IDE integration. The Rust library exposes the
same planner, build, GitHub build, launch, doctor and cancellation APIs. Ctrl+C stops the owned
subprocess tree using the same Rust process SDK as Cranpose Studio.

Desktop launch reports `Application running` after successful OS process creation,
then `Application exited` after a successful exit. A failed spawn never reports
running. This status does not promise a rendered frame or application readiness.
Mobile tools retain `Application launched` after their successful device handoff;
their launcher process is not the application process.

## Web pages

`--platform web` builds the package's library with wasm-pack into
`<target-dir>/cranpose-web/<profile>/pkg`. A package with a `web` feature builds
with it and `renderer-wgpu`, without its default features, unless `targets.web`
sets them. The package directory holds the HTML page (`web.index`) that loads
`pkg/`.

A release build then opens the built page in headless Chrome, at a phone's, a
dense desktop's and a plain desktop's viewport, on WebGL and on WebGPU where
Chrome has it, records the render pipelines its first screen draws with, and
builds the module again with them embedded (`CRANPOSE_FIRST_SCREEN_PIPELINES`). The page builds those
pipelines as it starts, so the browser compiles them while the page composes its
first screen instead of during its first frame.
The build then writes `pkg/first_screen_glsl.txt`, the exact GLSL of the first
screen's WebGL stages. The program `cranpose-first-screen-glsl` writes it. The
build takes that program from the Cranpose packages of the app's own web build,
so its shaders are the page's. The program builds once into
`<target-dir>/cranpose-web/glsl-writer`. A page on WebGL fetches the file as it
loads and compiles each program of its first screen from that GLSL.
A page of Cranpose 0.36 or later has the app's own shaders in both files of its
first screen, as far as its first whole picture draws with them.
The build then opens the page once more at each viewport, on WebGL and on WebGPU.
Where the page drew on WebGPU, the build writes
`pkg/first_screen_webgpu.json`: the shaders, the layouts and the pipelines
that its first screen creates on the device. The recorder is a file of the app's
own Cranpose version. A version without it gets no such file. At a visitor's
first start of a build, the page fetches the file as it loads and creates those
pipelines while the browser still reads the WebAssembly. A later start reads no
file, as the browser keeps the compiled pipelines.
The same runs mark which code of the WebAssembly the first screen runs. A
browser compiles a function whole at its first call. The build gives each branch
that no run took a function of its own, so the browser compiles it when it first
runs. At last the build puts functions that are alike next to each other. The
page does the same work and its download is smaller: 7 to 8 % with gzip and 2 %
with brotli on Cranpose's own pages. `wasm-opt` sorts the functions again, so run
no other tool on the module after the build. A module that holds offsets into its
code, such as a debugger's lines, stays as it is.
The packaged page asks for the module while the browser still reads the page's
document. The build writes an inline script into the packaged copy of the
document for that. The page's own request takes the answer, so the browser loads
the module once. A page on WebGL asks for `first_screen_glsl.txt` there too, and a
first start on WebGPU for `first_screen_webgpu.json`. In a
first start on Android the script asks the browser for a WebGPU adapter to know
that and hands the answer to the page. A document that works out the names of its imports as it runs
stays as it is, because such a page may choose another module. A
Content-Security-Policy without inline scripts blocks the script. The page then
loads the module as before.
The site must serve the whole `pkg/` directory. The page asks for
`first_screen_glsl.txt` and `first_screen_webgpu.json` beside its `.wasm` file,
under the same names. A page that gets a 404 for one of them still starts and
compiles that part later.
A release build also puts the scripts under `pkg/snippets/` into the page's
module, so the browser asks for the WebAssembly one round trip sooner.
`doctor --platform web` reports whether Chrome was found; `CHROME` names its
executable. Without Chrome the build keeps the first module, and the page builds
its first screen's pipelines in its first frame.

## Hot reload

`cranpose-build dev` runs a desktop application in a normal window and watches
its source from a terminal. It needs no IDE and no JVM.

```console
cranpose-build dev
cranpose-build dev --manifest-path ../my-app/Cargo.toml --features desktop,renderer-wgpu
cranpose-build dev --example cards --preview
cranpose-build dev --no-auto-rebuild
cranpose-build --json dev
```

| Flag | Meaning |
|---|---|
| `--manifest-path <Cargo.toml>` | Application manifest, default `Cargo.toml`. |
| `--package <name>` | Package to run. Resolved from the workspace when omitted. |
| `--bin <name>` / `--example <name>` | Target to run. Resolved when omitted. Pass only one. |
| `--features <f1,f2>` | Extra Cargo features. |
| `--cache-dir <path>` | Private workspaces and downloaded tools. Defaults to `$CRANPOSE_BUILD_HOME/dev` (or `~/.cranpose-build/dev`); a path inside the application workspace is rejected. |
| `--preview` | Register `#[preview]` variants and recomposition counters. Studio uses this by default; terminal runs do not. |
| `--no-hot-reload` | Run with Cargo watch-and-restart instead of live patching. |
| `--no-watch` | Disable file watching. |
| `--no-auto-rebuild` | Report structural edits without restarting the process. |
| `--json` | Emit the `cranposeDev` JSON event stream used by editor extensions. |

Saved literal edits (string, number, bool, char, color and `format!` text) update
the running process without compilation and preserve `remember` state. Saved
function-body edits inside composables are applied through Dioxus `dx` and
Subsecond. Structural edits trigger an automatic rebuild and restart unless
`--no-auto-rebuild` is set. A syntax error keeps the last valid process alive
and recovers on the next valid save. Ctrl+C stops the compiler and the child
application process tree. The application workspace and its `Cargo.lock` stay
untouched: all instrumentation happens in a private copy.

With `--json`, stdout emits the same `{"cranposeDev": ...}` objects and mapped
compiler JSON lines as Cranpose Studio (`preparing`, `toolchain`, `workspace`,
`sourceMap`, `compiler`, `patching`, `patched`, `valuesApplied`,
`restartRequired`, `rebuildRequired`, `hotReloadFallback`, `error`, plus
`startupPhase`, `workspaceLease`, `dependencyCache` and `compilerAlias` when
`CRANPOSE_PROFILE_STARTUP` is set). Without `--json`, progress and rendered
compiler diagnostics go to stderr. Desktop targets supported by `dx` are in
scope. Mobile and web hot reload are not.

On Linux and macOS, the runner downloads and checksum-verifies the official
Dioxus CLI 0.7.10 on first use, then reuses it from the development cache for
desktop live patching. `CRANPOSE_DX` selects another Dioxus 0.7.10 executable.

The official Windows Dioxus CLI 0.7.10 omits Rust arguments that Cargo passes
through `@argfile` (tracked in `cranpose-build#46` and
`DioxusLabs/dioxus#6155`). Unless `CRANPOSE_DX` points to a Dioxus 0.7.10
executable with response-file capture, Windows emits `hotReloadFallback` and
runs Cargo watch-and-restart.

## Development

```console
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The test suite drives `cranpose-build dev` with a fake compiler, so it needs no
GPU and no downloaded `dx`. Library consumers that only build and package can
skip the development runner with `default-features = false`.

Tests compile/run a fixture, inspect packages, handle paths with spaces, preserve
Cargo configuration and reject failed builds, invalid configuration and bad
checksums. The template SDK tests streaming, cancellation and descendant exit on
three desktop OSes. Compilation alone does not establish GUI/runtime support.

The Android package identifier is read from Gradle's output metadata. Its signing
configuration and available ABIs remain those of the Android project.

[CONTRIBUTING.md](CONTRIBUTING.md) describes the pull request workflow.

## Credits

[Cranpose](https://github.com/samoylenkodmitry/Cranpose),
[Cranpose plugin SDK](https://github.com/samoylenkodmitry/cranpose-intellij-plugin-template),
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild),
[cargo-xwin](https://github.com/rust-cross/cargo-xwin), [Zig](https://ziglang.org),
Rust, LLVM, Android SDK/NDK and Xcode provide the underlying platform tools.
Their licenses continue to apply.
