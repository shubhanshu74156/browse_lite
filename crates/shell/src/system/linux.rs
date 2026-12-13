//! Linux integration: the profile lock file, a desktop entry (app menu and default
//! browser), installing into ~/.local, GTK dialogs and menus, and memory readings from /proc.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{APP_NAME, instance};

/// The name of the desktop entry, which is also how `xdg-settings` names the browser.
const DESKTOP_FILE: &str = "browse-lite.desktop";
const ICON_NAME: &str = "browse-lite";
const ICON_PNG: &[u8] = include_bytes!("../../assets/logo-256.png");

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// $XDG_DATA_HOME, or ~/.local/share.
pub fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".local/share")))
}

/// Runs a helper program quietly and returns what it printed, if it succeeded.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ----- profile lock -----

/// An exclusive lock on `instance.lock` in the profile marks the process that owns it.
/// The kernel drops it when the process exits, however it exits.
pub mod lock {
    use super::*;
    use std::fs::{File, OpenOptions, TryLockError};

    pub struct ProfileLock(File);

    pub enum Lock {
        Held(ProfileLock),
        /// Another process holds the profile.
        Taken,
        Failed,
    }

    pub fn acquire(dir: &Path) -> Lock {
        if fs::create_dir_all(dir).is_err() {
            return Lock::Failed;
        }
        let Ok(file) = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("instance.lock"))
        else {
            return Lock::Failed;
        };
        match file.try_lock() {
            Ok(()) => Lock::Held(ProfileLock(file)),
            Err(TryLockError::WouldBlock) => Lock::Taken,
            Err(TryLockError::Error(_)) => Lock::Failed,
        }
    }

    pub fn in_use(dir: &Path) -> bool {
        matches!(acquire(dir), Lock::Taken)
    }

    /// Window managers decide focus on their own here.
    pub fn allow_foreground(_pid: u32) {}

    impl ProfileLock {
        pub fn release(self) {
            let _ = self.0.unlock();
        }
    }
}

// ----- desktop entry and default browser -----

/// Browse Lite as a browser the desktop can pick as the default: a desktop entry that
/// takes web links and HTML files.
pub mod browser {
    use super::*;

    const MIME_TYPES: &[&str] = &[
        "text/html",
        "application/xhtml+xml",
        "image/svg+xml",
        "application/pdf",
        "x-scheme-handler/http",
        "x-scheme-handler/https",
    ];

    pub(super) fn desktop_file() -> Option<PathBuf> {
        data_home().map(|d| d.join("applications").join(DESKTOP_FILE))
    }

    fn icon_file() -> Option<PathBuf> {
        data_home().map(|d| {
            d.join("icons/hicolor/256x256/apps")
                .join(format!("{ICON_NAME}.png"))
        })
    }

    /// Quotes a path for a desktop entry's Exec line.
    fn exec_quote(path: &str) -> String {
        let mut out = String::from("\"");
        for c in path.chars() {
            if matches!(c, '"' | '`' | '$' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        out
    }

    fn entry(exe: &Path) -> String {
        let exe = exec_quote(&exe.display().to_string());
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Version=1.0\n\
             Name={APP_NAME}\n\
             GenericName=Web Browser\n\
             Comment=Browse the web with {APP_NAME}\n\
             Exec={exe} %U\n\
             Icon={ICON_NAME}\n\
             Terminal=false\n\
             Categories=Network;WebBrowser;\n\
             MimeType={};\n\
             StartupNotify=true\n\
             StartupWMClass=browse-lite\n\
             Actions=private;\n\
             \n\
             [Desktop Action private]\n\
             Name=New private window\n\
             Exec={exe} --private\n",
            MIME_TYPES.join(";")
        )
    }

    pub fn register(exe: &Path) -> Result<(), String> {
        let file = desktop_file().ok_or("HOME is not set")?;
        let icon = icon_file().ok_or("HOME is not set")?;
        for f in [&file, &icon] {
            if let Some(parent) = f.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
            }
        }
        fs::write(&icon, ICON_PNG)
            .map_err(|e| format!("could not write {}: {e}", icon.display()))?;
        fs::write(&file, entry(exe))
            .map_err(|e| format!("could not write {}: {e}", file.display()))?;
        notify_associations_changed();
        Ok(())
    }

    pub fn unregister() {
        if let Some(f) = desktop_file() {
            let _ = fs::remove_file(f);
        }
        if let Some(f) = icon_file() {
            let _ = fs::remove_file(f);
        }
        notify_associations_changed();
    }

    /// The program the desktop starts for links, if Browse Lite is registered.
    pub fn registered_exe() -> Option<String> {
        let text = fs::read_to_string(desktop_file()?).ok()?;
        let exec = text.lines().find_map(|l| l.strip_prefix("Exec="))?;
        let exec = exec.strip_prefix('"')?;
        let mut out = String::new();
        let mut chars = exec.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next()?),
                '"' => return Some(out),
                c => out.push(c),
            }
        }
        None
    }

    /// Whether web links open in Browse Lite.
    pub fn is_default() -> bool {
        run("xdg-settings", &["get", "default-web-browser"]).is_some_and(|b| b == DESKTOP_FILE)
    }

    /// Makes Browse Lite the default browser. Unlike Windows, Linux desktops let an app
    /// do this itself; if that fails the user is told how to do it by hand.
    pub fn open_default_apps() {
        let set = run(
            "xdg-settings",
            &["set", "default-web-browser", DESKTOP_FILE],
        )
        .is_some();
        if !set || !is_default() {
            message(
                "Could not make Browse Lite the default browser.\n\nChoose it in your desktop's settings, under Default Applications.",
                false,
            );
        }
    }

    fn notify_associations_changed() {
        if let Some(dir) = desktop_file().as_deref().and_then(Path::parent) {
            let _ = run("update-desktop-database", &[&dir.to_string_lossy()]);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn exec_paths_are_quoted() {
            assert_eq!(exec_quote("/a b/c"), "\"/a b/c\"");
            assert_eq!(exec_quote("/x\"$y"), "\"/x\\\"\\$y\"");
        }
    }
}

/// Opens a URI or file with the app the desktop associates with it.
pub fn shell_open(target: &str) {
    let _ = Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

// ----- install -----

/// Installs for the current user only, so no root is needed: the program goes to
/// ~/.local/bin/browse-lite, with a desktop entry (app menu) and icon.
pub mod install {
    use super::*;

    pub fn dir() -> Option<PathBuf> {
        home().map(|h| h.join(".local/bin"))
    }

    pub fn exe() -> Option<PathBuf> {
        dir().map(|d| d.join("browse-lite"))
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

    /// Copies this program into place and registers it. Returns the installed program.
    pub fn install() -> Result<PathBuf, String> {
        use std::os::unix::fs::PermissionsExt;
        let me = crate::system::current_exe().ok_or("cannot find this program")?;
        let (dir, exe) = dir().zip(exe()).ok_or("HOME is not set")?;
        if !same_file(&me, &exe) {
            fs::create_dir_all(&dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
            // Copy next to it and rename over it, so a running installed copy keeps working.
            let tmp = dir.join(".browse-lite.new");
            fs::copy(&me, &tmp)
                .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)))
                .and_then(|()| fs::rename(&tmp, &exe))
                .map_err(|e| {
                    let _ = fs::remove_file(&tmp);
                    format!("could not copy the browser to {}: {e}", exe.display())
                })?;
        }
        browser::register(&exe)?;
        Ok(exe)
    }

    /// `--uninstall`: asks, then removes the program, its desktop entry and icon, and
    /// optionally the browsing data in `data_dir`.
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
        browser::unregister();
        // Unlike Windows, a running program can delete its own file.
        if let Some(exe) = exe() {
            let _ = fs::remove_file(exe);
        }
        if wipe_data && let Some(d) = data_dir {
            let _ = fs::remove_dir_all(d);
            // Kept in the desktop keyring, not in the data folder.
            crate::views::forget_saved_passwords();
        }
        message("Browse Lite was removed.", true);
    }
}

// ----- dialogs -----

/// GTK is started by the event loop; dialogs shown before it (install, uninstall,
/// startup errors) start it themselves. False when there is no display.
fn gtk_ready() -> bool {
    gtk::is_initialized_main_thread() || gtk::init().is_ok()
}

fn dialog(text: &str, kind: gtk::MessageType, buttons: gtk::ButtonsType) -> gtk::ResponseType {
    use gtk::prelude::*;
    let d = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::MODAL,
        kind,
        buttons,
        text,
    );
    d.set_title(APP_NAME);
    d.set_keep_above(true);
    let answer = d.run();
    // SAFETY: the dialog is ours and not used after this.
    unsafe { d.destroy() };
    answer
}

/// A Yes/No question. Returns true for Yes.
pub fn ask(text: &str) -> bool {
    if !gtk_ready() {
        eprintln!("{text} (no display to ask on: answering no)");
        return false;
    }
    dialog(text, gtk::MessageType::Question, gtk::ButtonsType::YesNo) == gtk::ResponseType::Yes
}

/// An information (or, with `ok` false, a warning) message.
pub fn message(text: &str, ok: bool) {
    if !gtk_ready() {
        eprintln!("{text}");
        return;
    }
    let kind = if ok {
        gtk::MessageType::Info
    } else {
        gtk::MessageType::Warning
    };
    dialog(text, kind, gtk::ButtonsType::Ok);
}

// ----- native menus -----

pub mod menu {
    use std::cell::Cell;
    use std::rc::Rc;

    use gtk::prelude::*;
    use gtk::{gdk, glib};
    use tao::platform::unix::WindowExtUnix;
    use tao::window::Window;

    use crate::system::menu::Item;

    fn build(items: &[Item], chosen: &Rc<Cell<Option<u32>>>) -> gtk::Menu {
        let menu = gtk::Menu::new();
        for item in items {
            let widget: gtk::MenuItem = match item {
                Item::Action {
                    id,
                    label,
                    checked,
                    enabled,
                } => {
                    let w = if *checked {
                        let c = gtk::CheckMenuItem::with_label(label);
                        c.set_active(true);
                        c.upcast()
                    } else {
                        gtk::MenuItem::with_label(label)
                    };
                    w.set_sensitive(*enabled);
                    let (id, chosen) = (*id, chosen.clone());
                    w.connect_activate(move |_| chosen.set(Some(id)));
                    w
                }
                Item::Separator => gtk::SeparatorMenuItem::new().upcast(),
                Item::Sub { label, items } => {
                    let w = gtk::MenuItem::with_label(label);
                    w.set_submenu(Some(&build(items, chosen)));
                    w
                }
            };
            menu.append(&widget);
        }
        menu
    }

    /// Shows the menu at `at` (logical pixels in the window) or at the mouse, and returns
    /// the chosen id. Like the Windows menu, this waits until the menu closes.
    pub fn popup(window: &Window, items: &[Item], at: Option<(f64, f64)>) -> Option<u32> {
        let gtk_window = window.gtk_window();
        let gdk_window = gtk_window.window()?;
        let (x, y) = match at {
            Some((x, y)) => (x as i32, y as i32),
            None => {
                let pointer = gdk_window.display().default_seat()?.pointer()?;
                let (_, x, y, _) = gdk_window.device_position(&pointer);
                (x, y)
            }
        };
        let chosen = Rc::new(Cell::new(None));
        let menu = build(items, &chosen);
        menu.set_attach_widget(Some(gtk_window));
        menu.show_all();

        let main_loop = glib::MainLoop::new(None, false);
        let l = main_loop.clone();
        // An item's "activate" comes right after the menu's "deactivate": quit once it ran.
        menu.connect_deactivate(move |_| {
            let l = l.clone();
            glib::idle_add_local_once(move || l.quit());
        });
        menu.popup_at_rect(
            &gdk_window,
            &gdk::Rectangle::new(x, y, 1, 1),
            gdk::Gravity::NorthWest,
            gdk::Gravity::NorthWest,
            None,
        );
        if menu.is_visible() {
            main_loop.run();
        }
        // SAFETY: the menu is ours and not used after this.
        unsafe { menu.destroy() };
        chosen.get()
    }
}

// ----- memory -----

pub mod memory {
    use std::collections::HashMap;

    use lite_browser_core::TabId;
    use tao::event_loop::EventLoopProxy;
    use wry::WebView;

    use crate::UserEvent;

    /// A field of /proc/meminfo, in kB.
    fn meminfo(text: &str, field: &str) -> Option<u64> {
        text.lines()
            .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }

    /// Percent of physical memory in use (not available to new allocations).
    pub fn load() -> u32 {
        let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
            return 0;
        };
        match (meminfo(&text, "MemTotal"), meminfo(&text, "MemAvailable")) {
            (Some(total), Some(avail)) if total > 0 => {
                (100 - avail.min(total) * 100 / total) as u32
            }
            _ => 0,
        }
    }

    /// The kernel's memory pressure stall information (PSI): memory is short when tasks
    /// have been stalled waiting for it for a good part of the last 10 seconds.
    pub struct LowSignal;

    impl LowSignal {
        pub fn new() -> LowSignal {
            LowSignal
        }

        pub fn is_low(&self) -> bool {
            std::fs::read_to_string("/proc/pressure/memory").is_ok_and(|t| psi_low(&t))
        }
    }

    fn psi_low(text: &str) -> bool {
        let avg10 = |kind: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(kind))
                .and_then(|l| l.split_whitespace().find_map(|w| w.strip_prefix("avg10=")))
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        avg10("some ") >= 20.0 || avg10("full ") >= 5.0
    }

    /// Memory only this process uses (in RAM or swapped out), in kB: what Windows counts
    /// as a process's private bytes.
    fn private_kb(pid: u32) -> Option<u64> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
        let field = |name| meminfo(&text, name).unwrap_or(0);
        Some(field("Private_Clean") + field("Private_Dirty") + field("Swap"))
    }

    /// Our process and everything it started (WebKit's web, network and GPU processes).
    fn process_tree() -> Vec<u32> {
        let mut parents: HashMap<u32, u32> = HashMap::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for e in dir.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                // The command name in /proc/PID/stat is in parentheses and may contain spaces.
                let stat = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
                if let Some(ppid) = stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                    .and_then(|p| p.parse().ok())
                {
                    parents.insert(pid, ppid);
                }
            }
        }
        let mut tree = vec![std::process::id()];
        let mut i = 0;
        while i < tree.len() {
            let parent = tree[i];
            tree.extend(
                parents
                    .iter()
                    .filter(|&(_, &pp)| pp == parent)
                    .map(|(&p, _)| p),
            );
            i += 1;
        }
        tree
    }

    /// Measures each tab's memory: the private memory of its page process, split evenly
    /// between tabs sharing that process (the web process extension says which process
    /// shows which tab). Answers with `UserEvent::MemoryUsage`, which also carries the
    /// total of the browser and all its WebKit processes (pages, network, GPU).
    pub fn measure<'a>(
        views: impl Iterator<Item = (TabId, &'a WebView)>,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        let mut by_process: HashMap<u32, Vec<TabId>> = HashMap::new();
        for (id, view) in views {
            if let Some(pid) = crate::views::process_id(view) {
                by_process.entry(pid).or_default().push(id);
            }
        }
        // Reading /proc takes a few milliseconds: not on the UI thread.
        std::thread::spawn(move || {
            let per_tab = split_by_tab(&by_process, private_kb);
            let total: u64 = process_tree().into_iter().filter_map(private_kb).sum();
            let _ = proxy.send_event(UserEvent::MemoryUsage(per_tab, total));
        });
    }

    fn split_by_tab(
        by_process: &HashMap<u32, Vec<TabId>>,
        kb_of: impl Fn(u32) -> Option<u64>,
    ) -> Vec<(TabId, u64)> {
        let mut out = Vec::new();
        for (&pid, tabs) in by_process {
            if let Some(kb) = kb_of(pid) {
                out.extend(tabs.iter().map(|&t| (t, kb / tabs.len() as u64)));
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_meminfo_and_psi() {
            let m = "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:    4000000 kB\n";
            assert_eq!(meminfo(m, "MemTotal"), Some(16_000_000));
            assert_eq!(meminfo(m, "MemAvailable"), Some(4_000_000));
            assert_eq!(meminfo(m, "Mem"), None);
            let calm = "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
            let busy = "some avg10=31.50 avg60=4.00 avg300=1.00 total=9\nfull avg10=2.00 avg60=0.00 avg300=0.00 total=1\n";
            assert!(!psi_low(calm));
            assert!(psi_low(busy));
        }

        #[test]
        fn finds_own_process_memory() {
            assert!(process_tree().contains(&std::process::id()));
            assert!(private_kb(std::process::id()).is_some_and(|kb| kb > 0));
        }

        #[test]
        fn shared_processes_split_memory() {
            let (a, b, c) = (TabId(1), TabId(2), TabId(3));
            let map = HashMap::from([(10, vec![a, b]), (20, vec![c]), (30, vec![TabId(4)])]);
            let kb = |pid| match pid {
                10 => Some(1000),
                20 => Some(300),
                _ => None, // gone
            };
            let mut got = split_by_tab(&map, kb);
            got.sort_by_key(|(t, _)| t.0);
            assert_eq!(got, vec![(a, 500), (b, 500), (c, 300)]);
        }
    }
}
