//! Desktop integration: one browser process per profile that later launches hand their
//! links to, registering as a browser, installing and uninstalling, native menus and
//! memory signals.
//!
//! The logic shared by every platform lives here; `windows.rs` and `linux.rs` provide the
//! native pieces (profile lock, dialogs, menus, install locations, memory readings).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

pub use platform::{ask, browser, install, message};
#[cfg(target_os = "linux")]
pub use platform::{data_home as linux_data_home, shell_open};

pub const APP_NAME: &str = "Browse Lite";

/// The path this process was started from, read once at startup. On Linux the running
/// file can be renamed by an update, after which `std::env::current_exe` names the old copy.
pub fn current_exe() -> Option<PathBuf> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    EXE.get_or_init(|| std::env::current_exe().ok()).clone()
}

/// 128 unpredictable bits as hex, from the per-process random keys of `RandomState`.
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..2)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u32(i);
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos()),
            );
            format!("{:016x}", h.finish())
        })
        .collect()
}

// ----- single instance -----

/// One browser process per profile. Launching the browser again, or clicking a link in
/// another app, hands the URL to the running browser instead of starting a second one
/// that would fight it over the session file.
pub mod instance {
    use super::platform::lock::{self, Lock, ProfileLock};
    use super::*;

    const FILE: &str = "instance.json";

    pub enum Claim {
        /// This is the browser process; links from later launches arrive through it.
        Primary(Primary),
        /// The running browser took our links: exit.
        HandedOff,
        /// Another browser holds the profile but did not answer: run anyway.
        Alone,
    }

    pub struct Primary {
        lock: ProfileLock,
        file: PathBuf,
        listener: Option<TcpListener>,
        token: String,
    }

    pub fn claim(dir: &Path, urls: &[String]) -> Claim {
        let held = match lock::acquire(dir) {
            Lock::Held(l) => l,
            Lock::Failed => return Claim::Alone,
            Lock::Taken => {
                // The other browser may still be starting up: give it a few seconds to listen.
                for _ in 0..25 {
                    if hand_off(dir, urls).is_ok() {
                        return Claim::HandedOff;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                return Claim::Alone;
            }
        };
        let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) else {
            return Claim::Alone;
        };
        let port = listener.local_addr().map_or(0, |a| a.port());
        let token = random_token();
        let file = dir.join(FILE);
        let _ = fs::create_dir_all(dir);
        let info = json!({ "port": port, "token": token, "pid": std::process::id() });
        if fs::write(&file, info.to_string()).is_err() {
            return Claim::Alone;
        }
        Claim::Primary(Primary {
            lock: held,
            file,
            listener: Some(listener),
            token,
        })
    }

    /// Whether a browser process is using the profile in `dir`.
    pub fn is_running(dir: &Path) -> bool {
        lock::in_use(dir)
    }

    impl Primary {
        /// Starts taking links from later launches; each arrives as `UserEvent::Launched`.
        pub fn listen(&mut self, proxy: EventLoopProxy<UserEvent>) {
            let Some(listener) = self.listener.take() else {
                return;
            };
            let token = self.token.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    if let Some(urls) = receive(stream, &token)
                        && proxy.send_event(UserEvent::Launched(urls)).is_err()
                    {
                        break;
                    }
                }
            });
        }

        /// Gives up the profile so a new process (a restart) becomes the browser.
        pub fn release(self) {
            let _ = fs::remove_file(&self.file);
            self.lock.release();
        }
    }

    /// Reads `token\n{"urls":[..]}\n`. Anything else (a web page probing localhost, say)
    /// is dropped without a reply.
    fn receive(stream: TcpStream, token: &str) -> Option<Vec<String>> {
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let mut reply = stream.try_clone().ok()?;
        let mut lines = BufReader::new(std::io::Read::take(stream, 64 * 1024)).lines();
        if lines.next()?.ok()?.trim() != token {
            return None;
        }
        let msg: Value = serde_json::from_str(&lines.next()?.ok()?).ok()?;
        let urls = msg["urls"]
            .as_array()?
            .iter()
            .filter_map(|u| u.as_str().map(String::from))
            .collect();
        reply.write_all(b"ok\n").ok()?;
        Some(urls)
    }

    fn hand_off(dir: &Path, urls: &[String]) -> Result<(), String> {
        let text = fs::read_to_string(dir.join(FILE)).map_err(|e| e.to_string())?;
        let info: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let port = info["port"].as_u64().ok_or("no port")? as u16;
        let token = info["token"].as_str().ok_or("no token")?;
        if let Some(pid) = info["pid"].as_u64() {
            // Let the running browser bring its window to the front.
            lock::allow_foreground(pid as u32);
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let mut s =
            TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(3)))
            .map_err(|e| e.to_string())?;
        writeln!(s, "{token}\n{}", json!({ "urls": urls })).map_err(|e| e.to_string())?;
        let mut answer = String::new();
        BufReader::new(s)
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        (answer.trim() == "ok")
            .then_some(())
            .ok_or_else(|| "refused".into())
    }
}

// ----- native menus -----

/// Pop-up menus are native so they can spill over the page, which the toolbar's web view can't.
pub mod menu {
    pub use super::platform::menu::popup;

    pub enum Item {
        Action {
            id: u32,
            label: String,
            checked: bool,
            enabled: bool,
        },
        Separator,
        Sub {
            label: String,
            items: Vec<Item>,
        },
    }

    impl Item {
        pub fn new(id: u32, label: impl Into<String>) -> Item {
            Item::Action {
                id,
                label: label.into(),
                checked: false,
                enabled: true,
            }
        }

        pub fn checked(mut self, on: bool) -> Item {
            if let Item::Action { checked, .. } = &mut self {
                *checked = on;
            }
            self
        }

        pub fn enabled(mut self, on: bool) -> Item {
            if let Item::Action { enabled, .. } = &mut self {
                *enabled = on;
            }
            self
        }
    }
}

// ----- memory -----

pub mod memory {
    pub use super::platform::memory::{load, measure};
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Pressure {
        Normal,
        Moderate,
        Critical,
    }

    /// Memory load (percent of RAM in use) at which the browser starts giving memory back.
    const MODERATE_LOAD: u32 = 85;
    const CRITICAL_LOAD: u32 = 93;
    /// While memory stays short, the warning is repeated this often so tabs opened since
    /// are trimmed too.
    const REPEAT: Duration = Duration::from_secs(30);

    pub fn pressure_for(load: u32, os_low: bool) -> Pressure {
        if os_low || load >= CRITICAL_LOAD {
            Pressure::Critical
        } else if load >= MODERATE_LOAD {
            Pressure::Moderate
        } else {
            Pressure::Normal
        }
    }

    /// Watches the system's low-memory signal and the memory load, and sends
    /// `UserEvent::Memory` when the level changes (and every 30 s while it is not normal).
    pub fn watch(proxy: EventLoopProxy<UserEvent>) {
        std::thread::spawn(move || {
            let signal = super::platform::memory::LowSignal::new();
            let mut last = Pressure::Normal;
            let mut since = std::time::Instant::now();
            loop {
                let load = load();
                let level = pressure_for(load, signal.is_low());
                if level != last || (level != Pressure::Normal && since.elapsed() >= REPEAT) {
                    if proxy.send_event(UserEvent::Memory(level, load)).is_err() {
                        break;
                    }
                    last = level;
                    since = std::time::Instant::now();
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pressure_levels() {
            assert_eq!(pressure_for(50, false), Pressure::Normal);
            assert_eq!(pressure_for(86, false), Pressure::Moderate);
            assert_eq!(pressure_for(95, false), Pressure::Critical);
            assert_eq!(pressure_for(40, true), Pressure::Critical);
            assert!(load() > 0 && load() <= 100);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_hex() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
