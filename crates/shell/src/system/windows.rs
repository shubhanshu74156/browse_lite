//! Windows integration: the profile mutex, the registry (default browser, Apps & features),
//! installing, message boxes, native menus and memory readings.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use tao::event_loop::EventLoopProxy;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, HWND,
};
use windows::core::{HSTRING, Interface, PCWSTR};

use super::{APP_NAME, instance};
use crate::UserEvent;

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

// ----- profile lock -----

/// A named mutex per profile marks the process that owns it.
pub mod lock {
    use super::*;

    pub struct ProfileLock(HANDLE);

    pub enum Lock {
        Held(ProfileLock),
        /// Another process holds the profile.
        Taken,
        Failed,
    }

    fn name(dir: &Path) -> HSTRING {
        HSTRING::from(format!(
            r"Local\BrowseLite.{:016x}",
            fnv(&dir.to_string_lossy())
        ))
    }

    pub fn acquire(dir: &Path) -> Lock {
        // SAFETY: plain Win32 calls; the handle is closed or kept for the process lifetime.
        unsafe {
            match windows::Win32::System::Threading::CreateMutexW(None, false, &name(dir)) {
                Ok(h) if GetLastError() == ERROR_ALREADY_EXISTS => {
                    let _ = CloseHandle(h);
                    Lock::Taken
                }
                Ok(h) => Lock::Held(ProfileLock(h)),
                Err(_) => Lock::Failed,
            }
        }
    }

    pub fn in_use(dir: &Path) -> bool {
        matches!(acquire(dir), Lock::Taken)
    }

    /// Lets process `pid` bring its window to the front.
    pub fn allow_foreground(pid: u32) {
        // SAFETY: plain Win32 call.
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid) };
    }

    impl ProfileLock {
        pub fn release(self) {
            // SAFETY: the handle came from CreateMutexW and is closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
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
        match (crate::system::current_exe(), exe()) {
            (Some(me), Some(installed)) => same_file(&me, &installed),
            _ => false,
        }
    }

    pub fn is_installed() -> bool {
        exe().is_some_and(|e| e.is_file())
    }

    /// Copies this exe into place and registers it. Returns the installed exe.
    pub fn install() -> Result<PathBuf, String> {
        let me = crate::system::current_exe().ok_or("cannot find this program")?;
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
    use crate::system::menu::Item;
    use tao::platform::windows::WindowExtWindows;
    use tao::window::Window;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HMENU, MF_CHECKED, MF_GRAYED,
        MF_POPUP, MF_SEPARATOR, MF_STRING, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu,
    };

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

    /// Shows the menu at `at` (logical pixels in the window) or at the mouse, and returns
    /// the chosen id.
    pub fn popup(window: &Window, items: &[Item], at: Option<(f64, f64)>) -> Option<u32> {
        let scale = window.scale_factor();
        let origin = window.inner_position().ok();
        let at = at
            .zip(origin)
            .map(|((x, y), o)| (o.x + (x * scale) as i32, o.y + (y * scale) as i32));
        // SAFETY: Win32 calls on the UI thread; the menu is destroyed before returning.
        unsafe {
            let menu = build(items).ok()?;
            let (x, y) = at.unwrap_or_else(|| {
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                (p.x, p.y)
            });
            let hwnd = HWND(window.hwnd() as *mut _);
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

    /// Percent of physical memory in use.
    pub fn load() -> u32 {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: dwLength is set as the API requires.
        unsafe { GlobalMemoryStatusEx(&mut status) }.map_or(0, |_| status.dwMemoryLoad)
    }

    /// Windows' low-memory notification.
    pub struct LowSignal(Option<HANDLE>);

    impl LowSignal {
        pub fn new() -> LowSignal {
            // SAFETY: the handle is kept for the life of the process.
            LowSignal(
                unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) }.ok(),
            )
        }

        pub fn is_low(&self) -> bool {
            self.0.is_some_and(|h| {
                let mut state = windows::core::BOOL(0);
                // SAFETY: valid handle and out pointer.
                unsafe { QueryMemoryResourceNotification(h, &mut state) }.is_ok() && state.as_bool()
            })
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
