//! Automatic updates for the installed browser.
//!
//! The update server is a JSON manifest at the address given when building
//! (`LITE_BROWSER_UPDATE_URL`):
//!
//! ```json
//! { "version": "0.2.0", "url": "https://example.com/browse-lite-0.2.0.exe", "sha256": "<64 hex>",
//!   "linux": { "url": "https://example.com/browse-lite-0.2.0-linux", "sha256": "<64 hex>" } }
//! ```
//!
//! `url` and `sha256` are the Windows build; Linux copies update only from `linux`, and
//! treat a manifest without it as having nothing for them.
//!
//! A newer version is downloaded next to the running exe, checked against the SHA-256,
//! and swapped in (Windows lets a running exe be renamed, not deleted). The new version
//! runs at the next start; the old file is deleted then.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MANIFEST_URL: Option<&str> = option_env!("LITE_BROWSER_UPDATE_URL");
const MAX_SIZE: u64 = 300 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Idle,
    Checking,
    UpToDate,
    Downloading(String),
    /// Installed; runs after a restart.
    Ready(String),
    Failed(String),
    /// Built without an update address.
    NotConfigured,
    /// Not running the installed copy (e.g. a development build).
    NotInstalled,
}

impl Status {
    pub fn to_json(&self) -> Value {
        let (state, detail) = match self {
            Status::Idle => ("idle", ""),
            Status::Checking => ("checking", ""),
            Status::UpToDate => ("upToDate", ""),
            Status::Downloading(v) => ("downloading", v.as_str()),
            Status::Ready(v) => ("ready", v.as_str()),
            Status::Failed(e) => ("failed", e.as_str()),
            Status::NotConfigured => ("notConfigured", ""),
            Status::NotInstalled => ("notInstalled", ""),
        };
        json!({ "state": state, "detail": detail })
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Status::Checking | Status::Downloading(_))
    }
}

pub fn configured() -> bool {
    MANIFEST_URL.is_some()
}

/// Checks for an update in the background. Progress and the result arrive as
/// `UserEvent::Update`.
pub fn check(proxy: EventLoopProxy<UserEvent>, installed_copy: bool) {
    let Some(url) = MANIFEST_URL else {
        let _ = proxy.send_event(UserEvent::Update(Status::NotConfigured));
        return;
    };
    if !installed_copy {
        let _ = proxy.send_event(UserEvent::Update(Status::NotInstalled));
        return;
    }
    let _ = proxy.send_event(UserEvent::Update(Status::Checking));
    std::thread::spawn(move || {
        let status = run(url, &proxy).unwrap_or_else(Status::Failed);
        let _ = proxy.send_event(UserEvent::Update(status));
    });
}

fn run(manifest_url: &str, proxy: &EventLoopProxy<UserEvent>) -> Result<Status, String> {
    let m = fetch_manifest(manifest_url)?;
    if !is_newer(&m.version, VERSION) {
        return Ok(Status::UpToDate);
    }
    let Some((url, sha256)) = m.download else {
        return Ok(Status::UpToDate); // no build of this version for this platform
    };
    let _ = proxy.send_event(UserEvent::Update(Status::Downloading(m.version.clone())));
    let bytes = ureq::get(&url)
        .call()
        .map_err(|e| format!("download failed: {e}"))?
        .body_mut()
        .with_config()
        .limit(MAX_SIZE)
        .read_to_vec()
        .map_err(|e| format!("download failed: {e}"))?;
    verify(&bytes, &sha256)?;
    let exe = crate::system::current_exe().ok_or("cannot find this program")?;
    swap_in(&exe, &bytes)?;
    Ok(Status::Ready(m.version))
}

struct Manifest {
    version: String,
    /// The download for this platform (address, SHA-256), if the version has one.
    download: Option<(String, String)>,
}

/// Where this platform's download is in the manifest: `None` for the top level.
#[cfg(windows)]
const PLATFORM_SECTION: Option<&str> = None;
#[cfg(target_os = "linux")]
const PLATFORM_SECTION: Option<&str> = Some("linux");

fn fetch_manifest(url: &str) -> Result<Manifest, String> {
    if !url.starts_with("https://") {
        return Err("the update address must use https".into());
    }
    let text = ureq::get(url)
        .call()
        .map_err(|e| format!("could not reach the update server: {e}"))?
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .map_err(|e| format!("could not read the update information: {e}"))?;
    parse_manifest(&text, PLATFORM_SECTION)
}

fn parse_manifest(text: &str, section: Option<&str>) -> Result<Manifest, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|_| "the update information is not valid JSON")?;
    let field = |v: &Value, k: &str| {
        v[k].as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let version = field(&v, "version").ok_or("the update information has no version")?;
    let build = match section {
        None => &v,
        Some(name) if v[name].is_object() => &v[name],
        Some(_) => {
            return Ok(Manifest {
                version,
                download: None,
            });
        }
    };
    let url = field(build, "url")
        .filter(|u| u.starts_with("https://"))
        .ok_or("the update information has no https download address")?;
    let sha256 = field(build, "sha256")
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or("the update information has no valid SHA-256")?
        .to_ascii_lowercase();
    Ok(Manifest {
        version,
        download: Some((url, sha256)),
    })
}

fn verify(bytes: &[u8], sha256: &str) -> Result<(), String> {
    let digest: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if digest == sha256 {
        Ok(())
    } else {
        Err("the downloaded update is damaged or was tampered with (SHA-256 mismatch)".into())
    }
}

fn side_file(exe: &Path, ext: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(ext);
    exe.with_file_name(name)
}

/// Replaces `exe` with `bytes`, keeping the old file as `<exe>.old` until the next start.
fn swap_in(exe: &Path, bytes: &[u8]) -> Result<(), String> {
    let new = side_file(exe, ".new");
    let old = side_file(exe, ".old");
    fs::write(&new, bytes).map_err(|e| format!("could not save the update: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&new, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("could not save the update: {e}"))?;
    }
    let _ = fs::remove_file(&old);
    if let Err(e) = fs::rename(exe, &old) {
        let _ = fs::remove_file(&new);
        return Err(format!("could not replace the browser: {e}"));
    }
    if let Err(e) = fs::rename(&new, exe) {
        let _ = fs::rename(&old, exe);
        let _ = fs::remove_file(&new);
        return Err(format!("could not replace the browser: {e}"));
    }
    Ok(())
}

/// Deletes the previous version left behind by an update (it can't be deleted while it runs).
pub fn clean_up() {
    if let Some(exe) = crate::system::current_exe() {
        let _ = fs::remove_file(side_file(&exe, ".old"));
        let _ = fs::remove_file(side_file(&exe, ".new"));
    }
}

/// Compares dotted version numbers: "0.10.0" is newer than "0.9.3". A pre-release
/// suffix ("-beta") is ignored.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (mut a, mut b) = (parts(candidate), parts(current));
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("0.10.0", "0.9.3"));
        assert!(is_newer("1.0", "0.99.99"));
        assert!(is_newer("v0.2.1", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
    }

    #[test]
    fn manifest_must_be_https_with_a_hash() {
        let hash = "a".repeat(64);
        let ok = parse_manifest(
            &format!(
                r#"{{"version":"1.2.3","url":"https://x.test/a.exe","sha256":"{}"}}"#,
                hash.to_uppercase()
            ),
            None,
        )
        .unwrap();
        assert_eq!(ok.version, "1.2.3");
        assert_eq!(
            ok.download,
            Some(("https://x.test/a.exe".to_string(), hash.clone()))
        );
        assert!(
            parse_manifest(
                &format!(r#"{{"version":"1","url":"http://x.test/a.exe","sha256":"{hash}"}}"#),
                None
            )
            .is_err()
        );
        assert!(
            parse_manifest(
                r#"{"version":"1","url":"https://x.test/a.exe","sha256":"abc"}"#,
                None
            )
            .is_err()
        );
        assert!(parse_manifest("nope", None).is_err());
    }

    #[test]
    fn linux_updates_only_from_its_own_section() {
        let hash = "b".repeat(64);
        let windows_only =
            format!(r#"{{"version":"2","url":"https://x.test/a.exe","sha256":"{hash}"}}"#);
        let m = parse_manifest(&windows_only, Some("linux")).unwrap();
        assert_eq!((m.version.as_str(), m.download), ("2", None));

        let both = format!(
            r#"{{"version":"2","url":"https://x.test/a.exe","sha256":"{hash}","linux":{{"url":"https://x.test/a-linux","sha256":"{hash}"}}}}"#
        );
        let m = parse_manifest(&both, Some("linux")).unwrap();
        assert_eq!(m.download.unwrap().0, "https://x.test/a-linux");
        let m = parse_manifest(&both, None).unwrap();
        assert_eq!(m.download.unwrap().0, "https://x.test/a.exe");
        let bad = r#"{"version":"2","linux":{"url":"http://x.test/a","sha256":"x"}}"#;
        assert!(parse_manifest(bad, Some("linux")).is_err());
    }

    #[test]
    fn swap_keeps_the_old_file_and_verify_checks_the_hash() {
        let dir = std::env::temp_dir().join(format!("lite-update-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("app.exe");
        fs::write(&exe, b"old").unwrap();
        swap_in(&exe, b"new").unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(side_file(&exe, ".old")).unwrap(), b"old");
        let _ = fs::remove_dir_all(&dir);

        // SHA-256 of "abc".
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify(b"abc", abc).is_ok());
        assert!(verify(b"abd", abc).is_err());
    }
}
