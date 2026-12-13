//! Windows: embeds the app icon and version information into browse-lite.exe.
//! Linux: builds the WebKitGTK web process extension (linux/web-extension.c), which the
//! program embeds and loads into its page processes (see `views/linux.rs`).

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/browse-lite.ico");
    #[cfg(windows)]
    embed_windows_resources();
    // Build scripts run on the host: check the target too.
    #[cfg(target_os = "linux")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        build_web_extension();
    }
}

/// Compiles linux/web-extension.c into $OUT_DIR/libbrowse-lite-extension.so.
#[cfg(target_os = "linux")]
fn build_web_extension() {
    println!("cargo:rerun-if-changed=linux/web-extension.c");
    let webkit = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("webkit2gtk-web-extension-4.1")
        .expect("WebKitGTK development files (on Debian and Ubuntu: sudo apt install libwebkit2gtk-4.1-dev)");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap())
        .join("libbrowse-lite-extension.so");
    let mut cmd = cc::Build::new()
        .cargo_metadata(false)
        .get_compiler()
        .to_command();
    cmd.args(["-shared", "-fPIC", "-O2", "-Wall", "-Werror", "-o"])
        .arg(&out)
        .arg("linux/web-extension.c");
    for dir in &webkit.include_paths {
        cmd.arg("-I").arg(dir);
    }
    for dir in &webkit.link_paths {
        cmd.arg("-L").arg(dir);
    }
    for lib in &webkit.libs {
        cmd.arg(format!("-l{lib}"));
    }
    let status = cmd.status().expect("could not run the C compiler");
    assert!(status.success(), "could not build linux/web-extension.c");
}

#[cfg(windows)]
fn embed_windows_resources() {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let version = env("CARGO_PKG_VERSION");
    let mut parts = version
        .split(['.', '-'])
        .map(|p| p.parse::<u16>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0).to_string();
    let (major, minor, patch) = (next(), next(), next());
    let dir = std::path::PathBuf::from(env("CARGO_MANIFEST_DIR")).join("assets");
    // rc.exe wants doubled backslashes inside string literals.
    let icon = dir
        .join("browse-lite.ico")
        .display()
        .to_string()
        .replace('\\', "\\\\");
    let rc = std::fs::read_to_string(dir.join("app.rc"))
        .expect("assets/app.rc")
        .replace("@MAJOR@", &major)
        .replace("@MINOR@", &minor)
        .replace("@PATCH@", &patch)
        .replace("@VERSION@", &version)
        .replace("@ICON@", &icon);
    let out = std::path::PathBuf::from(env("OUT_DIR")).join("app.rc");
    std::fs::write(&out, rc).expect("write app.rc");
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_optional()
        .expect("could not embed the icon and version information");
}
