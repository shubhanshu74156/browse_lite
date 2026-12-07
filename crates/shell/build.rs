//! Embeds the app icon and version information into browse-lite.exe (Windows only).

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/browse-lite.ico");
    #[cfg(windows)]
    embed_windows_resources();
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
