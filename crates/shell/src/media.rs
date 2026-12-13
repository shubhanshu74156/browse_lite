//! Linux: the codecs videos need. WebKitGTK plays video and audio through GStreamer, whose
//! codec plugins distributions ship as separate packages that are often not installed:
//! without them YouTube and other sites say the browser can't play the video. The browser
//! looks for them in the background at startup and offers to install what is missing
//! through PackageKit, which asks for the user's password itself.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

/// Run as `browse-lite --check-media`, the browser prints the missing plugin sets. A
/// separate process, so the browser itself never loads GStreamer's plugin registry.
pub const CHECK_FLAG: &str = "--check-media";

/// GStreamer's plugin sets, each shipped as one package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Set {
    Base,
    Good,
    Bad,
    Libav,
}

impl Set {
    const ALL: [Set; 4] = [Set::Base, Set::Good, Set::Bad, Set::Libav];

    fn name(self) -> &'static str {
        match self {
            Set::Base => "base",
            Set::Good => "good",
            Set::Bad => "bad",
            Set::Libav => "libav",
        }
    }

    /// The set's package for each distribution family, in the order of `FAMILIES`.
    fn packages(self) -> [&'static str; 4] {
        match self {
            Set::Base => [
                "gstreamer1.0-plugins-base",
                "gstreamer1-plugins-base",
                "gst-plugins-base",
                "gstreamer-plugins-base",
            ],
            Set::Good => [
                "gstreamer1.0-plugins-good",
                "gstreamer1-plugins-good",
                "gst-plugins-good",
                "gstreamer-plugins-good",
            ],
            Set::Bad => [
                "gstreamer1.0-plugins-bad",
                "gstreamer1-plugins-bad-free",
                "gst-plugins-bad",
                "gstreamer-plugins-bad",
            ],
            Set::Libav => [
                "gstreamer1.0-libav",
                "gstreamer1-plugin-libav",
                "gst-libav",
                "gstreamer-plugins-libav",
            ],
        }
    }
}

/// What sites play, as GStreamer elements: any one element of a group will do.
const NEEDED: &[(Set, &[&str])] = &[
    // Containers: WebM and MP4.
    (Set::Good, &["matroskademux"]),
    (Set::Good, &["qtdemux"]),
    // Stream parsers, which streamed video (YouTube's) needs besides the decoders.
    (Set::Bad, &["opusparse"]),
    (Set::Bad, &["vp9parse"]),
    (Set::Bad, &["h264parse"]),
    (Set::Good, &["aacparse"]),
    // Decoders, in software or in the graphics card.
    (Set::Base, &["opusdec", "avdec_opus"]),
    (
        Set::Good,
        &[
            "vp9dec",
            "avdec_vp9",
            "vavp9dec",
            "vaapivp9dec",
            "nvvp9dec",
            "v4l2slvp9dec",
        ],
    ),
    (
        Set::Libav,
        &[
            "avdec_h264",
            "openh264dec",
            "vah264dec",
            "vaapih264dec",
            "nvh264dec",
            "v4l2slh264dec",
            "v4l2h264dec",
        ],
    ),
    (
        Set::Libav,
        &["avdec_aac", "avdec_aac_fixed", "fdkaacdec", "faad"],
    ),
];

/// Distribution families (os-release ID and ID_LIKE words) and how each installs packages.
const FAMILIES: [(&[&str], &str); 4] = [
    (&["debian", "ubuntu"], "sudo apt install"),
    (&["fedora", "rhel"], "sudo dnf install"),
    (&["arch"], "sudo pacman -S --needed"),
    (&["suse", "opensuse"], "sudo zypper install"),
];

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Not checked yet, or the check could not run.
    Unknown,
    Fine,
    Missing(Vec<Set>),
    /// Installing, with PackageKit's percentage when it knows one.
    Installing(Vec<Set>, Option<u32>),
    /// Installed: open pages play video after a restart.
    Installed,
    Failed {
        sets: Vec<Set>,
        error: String,
        /// A terminal command that installs the packages, when the distribution is known.
        command: Option<String>,
    },
}

// ----- the check -----

/// The `--check-media` process: prints each missing set's name on its own line.
pub fn print_missing() {
    for set in missing_here() {
        println!("{}", set.name());
    }
}

/// The plugin sets with something sites need missing, asking GStreamer in this process.
fn missing_here() -> Vec<Set> {
    type InitFn = unsafe extern "C" fn(*mut c_int, *mut c_void, *mut c_void) -> c_int;
    type FindFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type UnrefFn = unsafe extern "C" fn(*mut c_void);
    // SAFETY: dlopen/dlsym with NUL-terminated names; each symbol is cast to its documented
    // C signature: gst_init_check(int*, char***, GError**), gst_element_factory_find(const
    // char*) and gst_object_unref(gpointer). The library is never closed.
    unsafe {
        let lib = libc::dlopen(c"libgstreamer-1.0.so.0".as_ptr(), libc::RTLD_NOW);
        if lib.is_null() {
            return Vec::new(); // WebKit links GStreamer, so this does not happen
        }
        let sym = |name: &CStr| libc::dlsym(lib, name.as_ptr());
        let (init, find, unref) = (
            sym(c"gst_init_check"),
            sym(c"gst_element_factory_find"),
            sym(c"gst_object_unref"),
        );
        if init.is_null() || find.is_null() || unref.is_null() {
            return Vec::new();
        }
        let init = std::mem::transmute::<*mut c_void, InitFn>(init);
        let find = std::mem::transmute::<*mut c_void, FindFn>(find);
        let unref = std::mem::transmute::<*mut c_void, UnrefFn>(unref);
        if init(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == 0
        {
            return Vec::new();
        }
        let has = |element: &str| {
            let Ok(name) = std::ffi::CString::new(element) else {
                return false;
            };
            let factory = find(name.as_ptr());
            if factory.is_null() {
                return false;
            }
            unref(factory);
            true
        };
        let mut sets = Vec::new();
        for (set, group) in NEEDED {
            if !sets.contains(set) && !group.iter().any(|e| has(e)) {
                sets.push(*set);
            }
        }
        sets
    }
}

/// The missing sets, from a `--check-media` process; None when it could not run.
fn missing() -> Option<Vec<Set>> {
    let out = Command::new(crate::system::current_exe()?)
        .arg(CHECK_FLAG)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| parse(&String::from_utf8_lossy(&out.stdout)))
}

fn parse(text: &str) -> Vec<Set> {
    text.lines()
        .filter_map(|l| Set::ALL.into_iter().find(|s| s.name() == l.trim()))
        .collect()
}

/// Checks in the background, a little after startup so it does not slow the first page.
pub fn check_soon(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let status = match missing() {
            Some(sets) if sets.is_empty() => Status::Fine,
            Some(sets) => Status::Missing(sets),
            None => Status::Unknown,
        };
        let _ = proxy.send_event(UserEvent::Media(status));
    });
}

// ----- installing -----

/// Installs the packages of the missing sets, reporting progress and the result.
pub fn install(proxy: EventLoopProxy<UserEvent>, sets: Vec<Set>) {
    std::thread::spawn(move || {
        let report = move |s| {
            let _ = proxy.send_event(UserEvent::Media(s));
        };
        let progress = {
            let report = report.clone();
            let sets = sets.clone();
            move |p| report(Status::Installing(sets.clone(), p))
        };
        let failed = |error: String| Status::Failed {
            command: command(&sets, &os_release()),
            sets: sets.clone(),
            error,
        };
        report(match packagekit::install(&sets, progress) {
            Ok(()) => match missing() {
                Some(left) if !left.is_empty() => {
                    failed("some codecs are still missing after installing".into())
                }
                _ => Status::Installed,
            },
            Err(packagekit::Outcome::Cancelled) => Status::Missing(sets.clone()),
            Err(packagekit::Outcome::Failed(error)) => failed(error),
        });
    });
}

fn os_release() -> String {
    std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default()
}

/// A terminal command installing the sets' packages, for the distribution os-release names.
fn command(sets: &[Set], os_release: &str) -> Option<String> {
    let words: Vec<&str> = os_release
        .lines()
        .filter_map(|l| l.strip_prefix("ID=").or_else(|| l.strip_prefix("ID_LIKE=")))
        .flat_map(|v| v.trim_matches(['"', '\'']).split_whitespace())
        .collect();
    let family = FAMILIES
        .iter()
        .position(|(ids, _)| words.iter().any(|w| ids.contains(w)))?;
    let packages: Vec<&str> = sets.iter().map(|s| s.packages()[family]).collect();
    Some(format!("{} {}", FAMILIES[family].1, packages.join(" ")))
}

/// Puts text on the clipboard.
pub fn copy(text: &str) {
    gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(text);
}

/// PackageKit's system service: resolve the package names, then install.
mod packagekit {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use gtk::prelude::*;
    use gtk::{gio, glib};

    use super::Set;

    const NAME: &str = "org.freedesktop.PackageKit";
    const PATH: &str = "/org/freedesktop/PackageKit";
    const TRANSACTION: &str = "org.freedesktop.PackageKit.Transaction";
    // PackageKit's enums: PK_FILTER_ENUM_ARCH and PK_TRANSACTION_FLAG_ENUM_ONLY_TRUSTED as
    // bits, PK_INFO_ENUM_INSTALLED/AVAILABLE, PK_EXIT_ENUM_SUCCESS/CANCELLED, and
    // PK_ERROR_ENUM_TRANSACTION_CANCELLED/NOT_AUTHORIZED.
    const FILTER_ARCH: u64 = 1 << 18;
    const ONLY_TRUSTED: u64 = 1 << 1;
    const INSTALLED: u32 = 1;
    const AVAILABLE: u32 = 2;
    const EXIT_SUCCESS: u32 = 1;
    const EXIT_CANCELLED: u32 = 3;
    const ERROR_CANCELLED: u32 = 17;
    const ERROR_NOT_AUTHORIZED: u32 = 48;

    #[derive(Debug)]
    pub enum Outcome {
        /// The user cancelled, or closed the password prompt.
        Cancelled,
        Failed(String),
    }

    pub fn install(sets: &[Set], progress: impl Fn(Option<u32>) + 'static) -> Result<(), Outcome> {
        let unavailable = || Outcome::Failed("PackageKit isn't available".into());
        // Signals arrive in the main context that is this thread's default when subscribing.
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let bus = gio::bus_get_sync(gio::BusType::System, None::<&gio::Cancellable>)
                .map_err(|_| unavailable())?;
            let names: Vec<String> = sets
                .iter()
                .flat_map(|s| s.packages())
                .map(String::from)
                .collect();
            let found = Rc::new(RefCell::new(Vec::new()));
            let into = found.clone();
            run(
                &bus,
                &ctx,
                "Resolve",
                (FILTER_ARCH, names).to_variant(),
                Duration::from_secs(120),
                move |signal, p| {
                    if signal == "Package"
                        && let (Some(info), Some(id)) =
                            (p.child_value(0).get::<u32>(), p.child_value(1).str())
                    {
                        into.borrow_mut().push((info, id.to_string()));
                    }
                },
            )?;
            let ids = to_install(&found.borrow());
            if ids.is_empty() {
                return Err(Outcome::Failed(
                    "no packages with the missing codecs were found".into(),
                ));
            }
            run(
                &bus,
                &ctx,
                "InstallPackages",
                (ONLY_TRUSTED, ids).to_variant(),
                Duration::from_secs(30 * 60),
                move |signal, p| {
                    if signal == "PropertiesChanged"
                        && let Some(v) = glib::VariantDict::new(Some(&p.child_value(1)))
                            .lookup_value("Percentage", None)
                        && let Some(n) = v.get::<u32>()
                    {
                        progress((n <= 100).then_some(n)); // 101: not known
                    }
                },
            )
        })
        .map_err(|_| unavailable())?
    }

    /// The package ids to install: each name's available package, unless it is installed.
    pub fn to_install(found: &[(u32, String)]) -> Vec<String> {
        let name = |id: &str| id.split(';').next().unwrap_or("").to_string();
        let mut ids: Vec<String> = Vec::new();
        for (info, id) in found {
            let n = name(id);
            let installed = found
                .iter()
                .any(|(i, other)| *i == INSTALLED && name(other) == n);
            if *info == AVAILABLE && !installed && !ids.iter().any(|i| name(i) == n) {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// Runs one transaction to its end; `on` sees its other signals.
    fn run(
        bus: &gio::DBusConnection,
        ctx: &glib::MainContext,
        method: &str,
        args: glib::Variant,
        limit: Duration,
        on: impl Fn(&str, &glib::Variant) + 'static,
    ) -> Result<(), Outcome> {
        let call = |path: &str, iface: &str, method: &str, args: Option<&glib::Variant>| {
            bus.call_sync(
                Some(NAME),
                path,
                iface,
                method,
                args,
                None,
                gio::DBusCallFlags::NONE,
                -1,
                None::<&gio::Cancellable>,
            )
            .map_err(|e| Outcome::Failed(e.message().to_string()))
        };
        let reply = call(PATH, NAME, "CreateTransaction", None)?;
        let Some(path) = reply.child_value(0).str().map(String::from) else {
            return Err(Outcome::Failed("PackageKit gave no transaction".into()));
        };
        let finished = Rc::new(Cell::new(None::<u32>));
        let error = Rc::new(RefCell::new(None::<(u32, String)>));
        let (fin, err) = (finished.clone(), error.clone());
        let _subscription = bus.subscribe_to_signal(
            Some(NAME),
            None,
            None,
            Some(&path),
            None,
            gio::DBusSignalFlags::NONE,
            move |s| match s.signal_name {
                "Finished" => fin.set(Some(s.parameters.child_value(0).get().unwrap_or(0))),
                "ErrorCode" => {
                    let code = s.parameters.child_value(0).get().unwrap_or(0);
                    let details = s.parameters.child_value(1).str().unwrap_or("").to_string();
                    *err.borrow_mut() = Some((code, details));
                }
                name => on(name, s.parameters),
            },
        );
        // Not a background job: PackageKit may then ask for the password.
        let hints = vec![
            "background=false".to_string(),
            "interactive=true".to_string(),
        ];
        call(&path, TRANSACTION, "SetHints", Some(&(hints,).to_variant()))?;
        call(&path, TRANSACTION, method, Some(&args))?;
        // Wake up every second, to give up if PackageKit stops answering.
        let tick = glib::timeout_source_new(
            Duration::from_secs(1),
            None,
            glib::Priority::DEFAULT,
            || glib::ControlFlow::Continue,
        );
        tick.attach(Some(ctx));
        let start = Instant::now();
        while finished.get().is_none() && start.elapsed() < limit {
            ctx.iteration(true);
        }
        tick.destroy();
        let error = error.take();
        match (finished.get(), error) {
            (Some(EXIT_SUCCESS), _) => Ok(()),
            (Some(EXIT_CANCELLED), _) => Err(Outcome::Cancelled),
            (_, Some((ERROR_CANCELLED | ERROR_NOT_AUTHORIZED, _))) => Err(Outcome::Cancelled),
            (_, Some((_, details))) if !details.is_empty() => Err(Outcome::Failed(details)),
            (None, _) => Err(Outcome::Failed("PackageKit stopped answering".into())),
            _ => Err(Outcome::Failed(
                "PackageKit could not install the packages".into(),
            )),
        }
    }
}

// ----- what the browser shows -----

/// The toolbar bar for a status, or None for no bar: a question with yes and no buttons.
pub fn bar(status: &Status) -> Option<Value> {
    let (text, yes, no, title) = match status {
        Status::Unknown | Status::Fine => return None,
        Status::Missing(_) => (
            "Videos on YouTube and many other sites won't play: media codecs are missing."
                .to_string(),
            Some("Install"),
            "Not now",
            "Installs GStreamer codec packages from your distribution. It asks for your password.",
        ),
        Status::Installing(_, percent) => (
            match percent {
                Some(p) => format!("Installing media codecs… {p}%"),
                None => "Installing media codecs…".to_string(),
            },
            None,
            "Hide",
            "",
        ),
        Status::Installed => (
            "Media codecs are installed. Restart Browse Lite to play videos.".to_string(),
            Some("Restart"),
            "Later",
            "Your tabs reopen after the restart.",
        ),
        Status::Failed { error, command, .. } => (
            match command {
                Some(c) => format!("Couldn't install media codecs ({error}). In a terminal: {c}"),
                None => format!(
                    "Couldn't install media codecs ({error}). Install your distribution's GStreamer \"bad\" and \"libav\" plugins."
                ),
            },
            command.as_ref().map(|_| "Copy command"),
            "Close",
            "",
        ),
    };
    Some(json!({ "kind": "media", "text": text, "yes": yes, "no": no, "title": title }))
}

/// The settings page's line about codecs, or null when there is nothing to say.
pub fn settings_row(status: &Status) -> Value {
    let (text, button) = match status {
        Status::Unknown | Status::Fine => return Value::Null,
        Status::Missing(_) => (
            "Some media codecs are missing, so videos on YouTube and other sites may not play."
                .to_string(),
            Some("Install…"),
        ),
        Status::Installing(..) => ("Installing media codecs…".to_string(), None),
        Status::Installed => (
            "Media codecs are installed. Restart to play videos.".to_string(),
            Some("Restart"),
        ),
        Status::Failed { error, .. } => (
            format!("Media codecs couldn't be installed: {error}."),
            Some("Try again"),
        ),
    };
    json!({ "text": text, "button": button })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_check_lists_missing_sets() {
        assert_eq!(
            parse("bad\nlibav\n\nnonsense\n"),
            vec![Set::Bad, Set::Libav]
        );
        assert!(parse("").is_empty());
    }

    #[test]
    fn commands_follow_the_distribution() {
        let sets = [Set::Bad, Set::Libav];
        let ubuntu = "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n";
        assert_eq!(
            command(&sets, ubuntu).as_deref(),
            Some("sudo apt install gstreamer1.0-plugins-bad gstreamer1.0-libav")
        );
        let mint = "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n";
        assert!(
            command(&sets, mint)
                .unwrap()
                .starts_with("sudo apt install")
        );
        assert_eq!(
            command(&sets, "ID=fedora\n").as_deref(),
            Some("sudo dnf install gstreamer1-plugins-bad-free gstreamer1-plugin-libav")
        );
        let tumbleweed = "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n";
        assert!(
            command(&sets, tumbleweed)
                .unwrap()
                .starts_with("sudo zypper install")
        );
        assert_eq!(command(&sets, "ID=nixos\n"), None);
    }

    #[test]
    fn only_packages_not_installed_are_installed() {
        let found = [
            (1, "gstreamer1.0-libav;1.28;amd64;installed".to_string()),
            (2, "gstreamer1.0-libav;1.29;amd64;updates".to_string()),
            (
                2,
                "gstreamer1.0-plugins-bad;1.28;amd64;universe".to_string(),
            ),
            (2, "gstreamer1.0-plugins-bad;1.28;amd64;other".to_string()),
        ];
        assert_eq!(
            packagekit::to_install(&found),
            vec!["gstreamer1.0-plugins-bad;1.28;amd64;universe"]
        );
    }

    #[test]
    fn bars_offer_the_next_step() {
        assert!(bar(&Status::Fine).is_none());
        let missing = bar(&Status::Missing(vec![Set::Bad])).unwrap();
        assert_eq!(
            (missing["yes"].as_str(), missing["no"].as_str()),
            (Some("Install"), Some("Not now"))
        );
        let installing = bar(&Status::Installing(vec![Set::Bad], Some(40))).unwrap();
        assert!(installing["text"].as_str().unwrap().ends_with("40%"));
        assert!(installing["yes"].is_null());
        let failed = Status::Failed {
            sets: vec![Set::Bad],
            error: "no network".into(),
            command: None,
        };
        assert!(bar(&failed).unwrap()["yes"].is_null());
    }
}
