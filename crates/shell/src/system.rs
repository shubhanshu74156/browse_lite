//! Windows integration: one browser process per user that other launches hand their links
//! to, registering as a browser, installing and uninstalling, native menus and memory signals.

// The shell is Windows-only (WebView2), so this module is not gated.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, HWND,
};
use windows::core::{HSTRING, Interface, PCWSTR};

use crate::UserEvent;

pub const APP_NAME: &str = "Browse Lite";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A stable FNV-1a hash, to name per-profile kernel objects.
fn fnv(s: &str) -> u64 {
    s.to_lowercase()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        })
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
        mutex: HANDLE,
        file: PathBuf,
        listener: Option<TcpListener>,
        token: String,
    }

    pub fn claim(dir: &Path, urls: &[String]) -> Claim {
        let name = HSTRING::from(format!(
            r"Local\BrowseLite.{:016x}",
            fnv(&dir.to_string_lossy())
        ));
        // SAFETY: plain Win32 calls; the handle is closed or kept for the process lifetime.
        let mutex =
            match unsafe { windows::Win32::System::Threading::CreateMutexW(None, false, &name) } {
                Ok(h) => h,
                Err(_) => return Claim::Alone,
            };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(mutex);
            }
            // The other browser may still be starting up: give it a few seconds to listen.
            for _ in 0..25 {
                if hand_off(dir, urls).is_ok() {
                    return Claim::HandedOff;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            return Claim::Alone;
        }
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
            mutex,
            file,
            listener: Some(listener),
            token,
        })
    }

    /// Whether a browser process is using the profile in `dir`.
    pub fn is_running(dir: &Path) -> bool {
        let name = HSTRING::from(format!(
            r"Local\BrowseLite.{:016x}",
            fnv(&dir.to_string_lossy())
        ));
        // SAFETY: as in `claim`.
        unsafe {
            match windows::Win32::System::Threading::CreateMutexW(None, false, &name) {
                Ok(h) => {
                    let taken = GetLastError() == ERROR_ALREADY_EXISTS;
                    let _ = CloseHandle(h);
                    taken
                }
                Err(_) => false,
            }
        }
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
            // SAFETY: the handle came from CreateMutexW and is closed once.
            unsafe {
                let _ = CloseHandle(self.mutex);
            }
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
            // SAFETY: plain Win32 call.
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid as u32)
            };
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

// ----- registry -----

mod reg {
    use super::*;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW,
        RegGetValueW, RegSetKeyValueW,
    };

    fn name_ptr(name: &Option<HSTRING>) -> PCWSTR {
        name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()))
    }

    pub fn set(key: &str, name: Option<&str>, value: &str) -> Result<(), String> {
        let data = wide(value);
        let name = name.map(HSTRING::from);
        // SAFETY: the buffers outlive the call; sizes are in bytes, NUL included.
        let err = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                name_ptr(&name),
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
        };
        (err == ERROR_SUCCESS)
            .then_some(())
            .ok_or_else(|| format!("could not write HKCU\\{key}: error {}", err.0))
    }

    pub fn set_dword(key: &str, name: &str, value: u32) -> Result<(), String> {
        // SAFETY: as above.
        let err = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                &HSTRING::from(name),
                REG_DWORD.0,
                Some((&value as *const u32).cast()),
                4,
            )
        };
        (err == ERROR_SUCCESS)
            .then_some(())
            .ok_or_else(|| format!("could not write HKCU\\{key}: error {}", err.0))
    }

    pub fn get(key: &str, name: Option<&str>) -> Option<String> {
        let name = name.map(HSTRING::from);
        let mut buf = vec![0u16; 2048];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: `len` is the buffer size in bytes.
        let err = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                name_ptr(&name),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if err != ERROR_SUCCESS {
            return None;
        }
        let chars = (len as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..chars]))
    }

    pub fn delete_tree(key: &str) {
        // SAFETY: plain Win32 call.
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key));
            let _ = windows::Win32::System::Registry::RegDeleteKeyW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
            );
        }
    }

    pub fn delete_value(key: &str, name: &str) {
        // SAFETY: plain Win32 call.
        unsafe {
            let _ =
                RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name));
        }
    }
}

// ----- default browser -----

/// Registers Browse Lite as a browser Windows can pick as the default. Windows 10 and 11
/// don't let apps make themselves the default: the user picks it in Settings, which
/// `open_default_apps` opens on our page.
pub mod browser {
    use super::*;

    const PROG_ID: &str = "BrowseLiteHTML";
    const CLIENT: &str = r"Software\Clients\StartMenuInternet\BrowseLite";
    const FILE_TYPES: &[&str] = &[".htm", ".html", ".shtml", ".xht", ".xhtml", ".svg", ".pdf"];
    const SCHEMES: &[&str] = &["http", "https"];

    pub fn register(exe: &Path) -> Result<(), String> {
        let exe = exe.display().to_string();
        let icon = format!("{exe},0");
        let classes = format!(r"Software\Classes\{PROG_ID}");
        reg::set(&classes, None, "Browse Lite Document")?;
        reg::set(&format!(r"{classes}\DefaultIcon"), None, &icon)?;
        reg::set(
            &format!(r"{classes}\shell\open\command"),
            None,
            &format!("\"{exe}\" \"%1\""),
        )?;
        let app = format!(r"{classes}\Application");
        reg::set(&app, Some("ApplicationName"), APP_NAME)?;
        reg::set(&app, Some("ApplicationIcon"), &icon)?;

        reg::set(CLIENT, None, APP_NAME)?;
        reg::set(&format!(r"{CLIENT}\DefaultIcon"), None, &icon)?;
        reg::set(
            &format!(r"{CLIENT}\shell\open\command"),
            None,
            &format!("\"{exe}\""),
        )?;
        let caps = format!(r"{CLIENT}\Capabilities");
        reg::set(&caps, Some("ApplicationName"), APP_NAME)?;
        reg::set(&caps, Some("ApplicationIcon"), &icon)?;
        reg::set(
            &caps,
            Some("ApplicationDescription"),
            "A lightweight browser that keeps memory use low.",
        )?;
        reg::set(
            &format!(r"{caps}\StartMenu"),
            Some("StartMenuInternet"),
            "BrowseLite",
        )?;
        for ext in FILE_TYPES {
            reg::set(&format!(r"{caps}\FileAssociations"), Some(ext), PROG_ID)?;
        }
        for scheme in SCHEMES {
            reg::set(&format!(r"{caps}\URLAssociations"), Some(scheme), PROG_ID)?;
        }
        reg::set(r"Software\RegisteredApplications", Some(APP_NAME), &caps)?;
        notify_associations_changed();
        Ok(())
    }

    pub fn unregister() {
        reg::delete_tree(&format!(r"Software\Classes\{PROG_ID}"));
        reg::delete_tree(CLIENT);
        reg::delete_value(r"Software\RegisteredApplications", APP_NAME);
        notify_associations_changed();
    }

    /// The exe Windows starts for links, if Browse Lite is registered.
    pub fn registered_exe() -> Option<String> {
        let cmd = reg::get(
            &format!(r"Software\Classes\{PROG_ID}\shell\open\command"),
            None,
        )?;
        Some(cmd.trim_start_matches('"').split('"').next()?.to_string())
    }

    /// Whether web links open in Browse Lite.
    pub fn is_default() -> bool {
        let key = r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice";
        reg::get(key, Some("ProgId")).is_some_and(|p| p == PROG_ID)
    }

    /// Opens Windows' Default apps settings on Browse Lite's page.
    pub fn open_default_apps() {
        shell_open(&format!(
            "ms-settings:defaultapps?registeredAppUser={APP_NAME}"
        ));
    }

    fn notify_associations_changed() {
        use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        // SAFETY: plain shell call without item pointers.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}

/// Opens a URI or file with the app Windows associates with it.
pub fn shell_open(target: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // SAFETY: the strings outlive the call.
    unsafe {
        ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &HSTRING::from(target),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

// ----- install -----

/// Installs for the current user only, so no administrator rights are needed: the exe
/// goes to %LOCALAPPDATA%\Programs\Browse Lite, with a Start menu shortcut and an
/// entry in Settings > Apps that runs `--uninstall`.
pub mod install {
    use super::*;

    const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\BrowseLite";

    pub fn dir() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs").join(APP_NAME))
    }

    pub fn exe() -> Option<PathBuf> {
        dir().map(|d| d.join("browse-lite.exe"))
    }

    fn shortcut() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|d| {
            PathBuf::from(d)
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join(format!("{APP_NAME}.lnk"))
        })
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }

    /// Whether this process runs the installed copy.
    pub fn is_installed_copy() -> bool {
        match (std::env::current_exe(), exe()) {
            (Ok(me), Some(installed)) => same_file(&me, &installed),
            _ => false,
        }
    }

    pub fn is_installed() -> bool {
        exe().is_some_and(|e| e.is_file())
    }

    /// Copies this exe into place and registers it. Returns the installed exe.
    pub fn install() -> Result<PathBuf, String> {
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let (dir, exe) = dir().zip(exe()).ok_or("LOCALAPPDATA is not set")?;
        if !same_file(&me, &exe) {
            fs::create_dir_all(&dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            fs::copy(&me, &exe).map_err(|e| {
                format!(
                    "could not copy the browser to {}: {e}\n\nIf the installed Browse Lite is running, close it and try again.",
                    exe.display()
                )
            })?;
        }
        if let Some(lnk) = shortcut() {
            create_shortcut(&exe, &lnk)
                .map_err(|e| format!("could not create the Start menu shortcut: {e}"))?;
        }
        let exe_s = exe.display().to_string();
        reg::set(UNINSTALL_KEY, Some("DisplayName"), APP_NAME)?;
        reg::set(
            UNINSTALL_KEY,
            Some("DisplayVersion"),
            env!("CARGO_PKG_VERSION"),
        )?;
        reg::set(UNINSTALL_KEY, Some("DisplayIcon"), &format!("{exe_s},0"))?;
        reg::set(UNINSTALL_KEY, Some("Publisher"), APP_NAME)?;
        reg::set(
            UNINSTALL_KEY,
            Some("InstallLocation"),
            &dir.display().to_string(),
        )?;
        reg::set(
            UNINSTALL_KEY,
            Some("UninstallString"),
            &format!("\"{exe_s}\" --uninstall"),
        )?;
        reg::set_dword(UNINSTALL_KEY, "NoModify", 1)?;
        reg::set_dword(UNINSTALL_KEY, "NoRepair", 1)?;
        let kb = fs::metadata(&exe).map_or(0, |m| m.len() / 1024);
        reg::set_dword(UNINSTALL_KEY, "EstimatedSize", kb as u32)?;
        browser::register(&exe)?;
        Ok(exe)
    }

    /// `--uninstall`, from Settings > Apps: asks, then removes the shortcut, the registry
    /// entries and the program folder, and optionally the browsing data in `data_dir`.
    pub fn uninstall(data_dir: Option<&Path>) {
        if data_dir.is_some_and(instance::is_running) {
            message(
                "Browse Lite is running. Close all its windows, then uninstall again.",
                false,
            );
            return;
        }
        if !ask("Remove Browse Lite from this computer?") {
            return;
        }
        let wipe_data = data_dir.is_some()
            && ask(
                "Also delete your browsing data?\n\nThis removes bookmarks, history, saved passwords, cookies and settings. Choose No to keep them for a later reinstall.",
            );
        if let Some(lnk) = shortcut() {
            let _ = fs::remove_file(lnk);
        }
        reg::delete_tree(UNINSTALL_KEY);
        browser::unregister();

        // This exe can't delete itself while running: a hidden cmd does it once we exit.
        let mut dirs: Vec<PathBuf> = dir().into_iter().collect();
        if wipe_data {
            dirs.extend(data_dir.map(Path::to_path_buf));
        }
        let removals: Vec<String> = dirs
            .iter()
            .map(|d| format!("rmdir /s /q \"{}\"", d.display()))
            .collect();
        if !removals.is_empty() {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = std::process::Command::new("cmd")
                .raw_arg(format!(
                    "/d /c ping -n 3 127.0.0.1 >nul & {}",
                    removals.join(" & ")
                ))
                .current_dir(std::env::temp_dir())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        message("Browse Lite was removed.", true);
    }

    fn create_shortcut(target: &Path, lnk: &Path) -> windows::core::Result<()> {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            IPersistFile,
        };
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        let target = HSTRING::from(target.as_os_str());
        // SAFETY: COM calls on this thread; COM may already be initialized (then this is a no-op).
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&target)?;
            link.SetIconLocation(&target, 0)?;
            link.SetDescription(&HSTRING::from("Browse the web with Browse Lite"))?;
            let file: IPersistFile = link.cast()?;
            file.Save(&HSTRING::from(lnk.as_os_str()), true)?;
        }
        Ok(())
    }
}

// ----- dialogs -----

/// A Yes/No question. Returns true for Yes.
pub fn ask(text: &str) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO, MessageBoxW};
    // SAFETY: plain Win32 call with valid strings.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(APP_NAME),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

/// An information (or, with `ok` false, a warning) message.
pub fn message(text: &str, ok: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MessageBoxW,
    };
    let icon = if ok {
        MB_ICONINFORMATION
    } else {
        MB_ICONWARNING
    };
    // SAFETY: plain Win32 call with valid strings.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(APP_NAME),
            MB_OK | icon,
        );
    }
}

// ----- native menus -----

/// Pop-up menus are native so they can spill over the page, which the toolbar's web view can't.
pub mod menu {
    use super::*;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HMENU, MF_CHECKED, MF_GRAYED,
        MF_POPUP, MF_SEPARATOR, MF_STRING, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu,
    };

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

    unsafe fn build(items: &[Item]) -> windows::core::Result<HMENU> {
        // SAFETY: the caller destroys the returned menu, which destroys its submenus.
        unsafe {
            let menu = CreatePopupMenu()?;
            for item in items {
                match item {
                    Item::Action {
                        id,
                        label,
                        checked,
                        enabled,
                    } => {
                        let mut flags = MF_STRING;
                        if *checked {
                            flags |= MF_CHECKED;
                        }
                        if !*enabled {
                            flags |= MF_GRAYED;
                        }
                        AppendMenuW(menu, flags, *id as usize, &HSTRING::from(label.as_str()))?;
                    }
                    Item::Separator => AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?,
                    Item::Sub { label, items } => {
                        let sub = build(items)?;
                        AppendMenuW(
                            menu,
                            MF_POPUP,
                            sub.0 as usize,
                            &HSTRING::from(label.as_str()),
                        )?;
                    }
                }
            }
            Ok(menu)
        }
    }

    /// Shows the menu at `at` (screen pixels) or at the mouse, and returns the chosen id.
    pub fn popup(hwnd: isize, items: &[Item], at: Option<(i32, i32)>) -> Option<u32> {
        // SAFETY: Win32 calls on the UI thread; the menu is destroyed before returning.
        unsafe {
            let menu = build(items).ok()?;
            let (x, y) = at.unwrap_or_else(|| {
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                (p.x, p.y)
            });
            let hwnd = HWND(hwnd as *mut _);
            // Without this the menu doesn't close when clicking elsewhere.
            let _ = SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                x,
                y,
                None,
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            (chosen.0 > 0).then_some(chosen.0 as u32)
        }
    }
}

// ----- memory -----

pub mod memory {
    use super::*;
    use lite_browser_core::TabId;
    use windows::Win32::System::Memory::{
        CreateMemoryResourceNotification, LowMemoryResourceNotification,
        QueryMemoryResourceNotification,
    };
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    use wry::WebView;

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

    /// Percent of physical memory in use.
    pub fn load() -> u32 {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: dwLength is set as the API requires.
        unsafe { GlobalMemoryStatusEx(&mut status) }.map_or(0, |_| status.dwMemoryLoad)
    }

    /// Watches Windows' low-memory signal and the memory load, and sends
    /// `UserEvent::Memory` when the level changes (and every 30 s while it is not normal).
    pub fn watch(proxy: EventLoopProxy<UserEvent>) {
        std::thread::spawn(move || {
            // SAFETY: the handle is owned by this thread for the life of the process.
            let low =
                unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) }.ok();
            let mut last = Pressure::Normal;
            let mut since = std::time::Instant::now();
            loop {
                let os_low = low.is_some_and(|h| {
                    let mut state = windows::core::BOOL(0);
                    // SAFETY: valid handle and out pointer.
                    unsafe { QueryMemoryResourceNotification(h, &mut state) }.is_ok()
                        && state.as_bool()
                });
                let load = load();
                let level = pressure_for(load, os_low);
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

    fn private_bytes(pid: u32) -> Option<u64> {
        // SAFETY: the handle is closed below; the counters struct is sized as declared.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut c = PROCESS_MEMORY_COUNTERS_EX {
                cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                ..Default::default()
            };
            let ok = GetProcessMemoryInfo(
                h,
                (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                c.cb,
            )
            .is_ok();
            let _ = CloseHandle(h);
            ok.then_some(c.PrivateUsage as u64)
        }
    }

    /// Measures each tab's memory: the private memory of its page process, split evenly
    /// between tabs sharing that process. Answers with `UserEvent::MemoryUsage`, which
    /// also carries the total of every WebView2 process (browser, GPU, pages...).
    pub fn measure<'a>(
        views: impl Iterator<Item = (TabId, &'a WebView)>,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        use webview2_com::GetProcessExtendedInfosCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use wry::WebViewExtWindows;

        let mut frames: HashMap<u32, TabId> = HashMap::new();
        let mut env = None;
        for (id, view) in views {
            // SAFETY: COM calls on the UI thread that owns these WebView2s.
            unsafe {
                if let Ok(w) = view.webview().cast::<ICoreWebView2_20>() {
                    let mut frame = 0u32;
                    if w.FrameId(&mut frame).is_ok() {
                        frames.insert(frame, id);
                    }
                }
            }
            env.get_or_insert_with(|| view.environment());
        }
        let Some(env) = env.and_then(|e| e.cast::<ICoreWebView2Environment13>().ok()) else {
            #[cfg(debug_assertions)]
            eprintln!("memory: this WebView2 runtime cannot list its processes");
            return;
        };
        let handler =
            GetProcessExtendedInfosCompletedHandler::create(Box::new(move |result, list| {
                if let Err(e) = result {
                    #[cfg(debug_assertions)]
                    eprintln!("memory: listing processes failed: {e}");
                    return Err(e);
                }
                let Some(list) = list else { return Ok(()) };
                let mut per_tab: HashMap<TabId, u64> = HashMap::new();
                let mut total = 0u64;
                // SAFETY: COM calls on the UI thread, inside WebView2's completion callback.
                unsafe {
                    let mut count = 0u32;
                    list.Count(&mut count)?;
                    for i in 0..count {
                        let Ok(info) = list.GetValueAtIndex(i) else {
                            continue;
                        };
                        let Ok(process) = info.ProcessInfo() else {
                            continue;
                        };
                        let mut pid = 0i32;
                        let mut kind = COREWEBVIEW2_PROCESS_KIND::default();
                        process.ProcessId(&mut pid)?;
                        process.Kind(&mut kind)?;
                        let bytes = private_bytes(pid as u32).unwrap_or(0);
                        total += bytes;
                        if kind != COREWEBVIEW2_PROCESS_KIND_RENDERER {
                            continue;
                        }
                        let mut tabs: Vec<TabId> = Vec::new();
                        // Keep the collection alive while iterating: WebView2's iterator does not
                        // hold a reference to it, so GetCurrent would read freed memory.
                        let frame_list = info.AssociatedFrameInfos().ok();
                        if let Some(it) = frame_list.as_ref().and_then(|c| c.GetIterator().ok()) {
                            let mut has = windows::core::BOOL(0);
                            while it.HasCurrent(&mut has).is_ok() && has.as_bool() {
                                if let Ok(frame) = it
                                    .GetCurrent()
                                    .and_then(|f| f.cast::<ICoreWebView2FrameInfo2>())
                                {
                                    let mut fid = 0u32;
                                    if frame.FrameId(&mut fid).is_ok()
                                        && let Some(tab) = frames.get(&fid)
                                        && !tabs.contains(tab)
                                    {
                                        tabs.push(*tab);
                                    }
                                }
                                if it.MoveNext(&mut has).is_err() {
                                    break;
                                }
                            }
                        }
                        for tab in &tabs {
                            *per_tab.entry(*tab).or_default() += bytes / 1024 / tabs.len() as u64;
                        }
                    }
                }
                let _ = proxy.send_event(UserEvent::MemoryUsage(
                    per_tab.into_iter().collect(),
                    total / 1024,
                ));
                Ok(())
            }));
        // SAFETY: COM call on the UI thread.
        let started = unsafe { env.GetProcessExtendedInfos(&handler) };
        #[cfg(debug_assertions)]
        if let Err(e) = started {
            eprintln!("memory: could not list processes: {e}");
        }
        #[cfg(not(debug_assertions))]
        let _ = started;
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

    #[test]
    fn registry_values_round_trip() {
        let key = format!(r"Software\BrowseLiteTest{}", std::process::id());
        let sub = format!(r"{key}\Sub");
        let path = r"C:\x y\é.exe";
        reg::set(&sub, Some("Name"), path).unwrap();
        reg::set(&key, None, "default").unwrap();
        assert_eq!(reg::get(&sub, Some("Name")).as_deref(), Some(path));
        assert_eq!(reg::get(&key, None).as_deref(), Some("default"));
        reg::delete_value(&sub, "Name");
        assert_eq!(reg::get(&sub, Some("Name")), None);
        reg::delete_tree(&key);
        assert_eq!(reg::get(&key, None), None);
    }

    #[test]
    fn profile_names_ignore_case() {
        assert_eq!(fnv(r"C:\Users\A\lite"), fnv(r"c:\users\a\LITE"));
        assert_ne!(fnv("a"), fnv("b"));
    }
}
