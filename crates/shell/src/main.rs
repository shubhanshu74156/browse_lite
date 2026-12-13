//! Browse Lite: a window with a tab strip, whose pages are web views (WebView2 on Windows,
//! WebKitGTK on Linux).
//!
//! The shell owns no tab logic. It turns clicks and page notifications into core
//! [`Event`]s and carries out the [`EngineCommand`]s the core answers with, so the
//! core's live-tab pool decides which tabs hold a running, frozen or no web view.
//!
//! Usage: browse-lite [--mobile|--desktop] [--max-live N] [--max-suspended N] [url]

// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod blocker;
#[cfg(target_os = "linux")]
mod media;
mod storage;
mod system;
mod update;
mod views;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use lite_browser_core::{
    BrowserCore, EngineCommand, Event, MemoryPolicy, MemoryPressureLevel, SpaceId, TabId, TabState,
};
use serde_json::{Value, json};
use storage::{
    Bookmarks, Download, Downloads, History, MEMORY_LIMITS, MEMORY_PROFILES, NavStack,
    SEARCH_ENGINES, SavedTab, Session, SessionFile, Settings,
};
use system::memory::Pressure;
use system::menu::Item;
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event as WinEvent, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Fullscreen, Window, WindowBuilder};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

/// Height of the tab strip plus toolbar, in logical pixels (matches chrome.html).
const TOOLBAR_HEIGHT: f64 = 82.0;
/// Height of the bookmarks bar when it is shown (matches chrome.html, border included).
const BOOKMARKS_BAR_HEIGHT: f64 = 31.0;
const PANEL_WIDTH: f64 = 420.0;
/// How often the core gets a `Tick` so idle tabs can be frozen or unloaded.
const TICK: Duration = Duration::from_secs(30);
const NEW_TAB: &str = "about:blank";
/// A tab that crashes again this soon after being recovered is left for the user to reload.
const CRASH_LOOP: Duration = Duration::from_secs(20);
const SUGGEST_ROW_HEIGHT: f64 = 32.0;
const MAX_SUGGESTIONS: usize = 7;
const MAX_CLOSED_TABS: usize = 25;

/// Messages from web views (which run on the UI thread but outside `App`) to the loop.
#[derive(Debug)]
pub enum UserEvent {
    /// JSON from the tab strip / toolbar page.
    Chrome(String),
    /// JSON from the address-bar suggestions popup.
    Popup(String),
    /// JSON from the library panel (bookmarks, history, downloads, settings).
    Panel(String),
    /// JSON from the new-tab page (search box and bookmarks).
    Home(String),
    /// A page's URL started loading (navigation or reload).
    PageStarted(TabId, String),
    PageFinished(TabId),
    PageTitle(TabId, String),
    Favicon(TabId, String),
    /// JSON from the script injected into pages, or a shortcut pressed in a page.
    PageMessage(TabId, String),
    /// Linux: a page signed in; ask in the toolbar whether to save the password (question
    /// id, question). WebView2 saves passwords itself on Windows.
    #[cfg_attr(windows, allow(dead_code))]
    SavePassword(TabId, u64, String),
    /// Linux: whether the codecs videos need are installed, or how installing them goes.
    #[cfg(target_os = "linux")]
    Media(media::Status),
    /// The page's history changed: back/forward state, or an in-page URL change (pushState).
    HistoryChanged(TabId),
    /// The page entered or left fullscreen (e.g. a video's fullscreen button).
    Fullscreen(TabId, bool),
    /// The tab's page process crashed or hung.
    Crashed(TabId),
    /// The whole WebView2 engine died.
    EngineCrashed,
    /// The tab strip / toolbar page crashed.
    ToolbarCrashed,
    /// The suggestions popup page crashed.
    PopupCrashed,
    /// The library panel page crashed.
    PanelCrashed,
    /// The new-tab page crashed.
    HomeCrashed,
    /// A JPEG picture of a tab's page (None if it failed), for the new-tab overlay.
    Captured(TabId, Option<Vec<u8>>),
    /// Find-in-page results: active match index and match count.
    FindStatus(TabId, i32, i32),
    /// The page asked for a new window (`target=_blank`, `window.open`).
    OpenInNewTab(String),
    /// A download started by this tab began, progressed or ended.
    Download(TabId, Download),
    /// A request of this tab was blocked by the ad blocker.
    Blocked(TabId),
    /// Freshly downloaded and compiled ad block lists.
    FiltersReady(Vec<u8>),
    /// The browser was launched again, or a link was opened from another app.
    Launched(Vec<String>),
    /// How short the computer is on memory, and the percent of RAM in use.
    Memory(Pressure, u32),
    /// Memory per tab and of all WebView2 processes together, in KB.
    MemoryUsage(Vec<(TabId, u64)>, u64),
    Update(update::Status),
}

/// One row of the address-bar suggestions.
#[derive(Debug, Clone)]
struct Row {
    kind: &'static str,
    title: String,
    url: String,
}

/// A closed tab, kept for Ctrl+Shift+T.
#[derive(Debug, Clone)]
struct ClosedTab {
    tab: SavedTab,
    index: usize,
    space: SpaceId,
}

struct App {
    window: Window,
    chrome: WebView,
    chrome_ready: bool,
    /// Address-bar suggestions; a separate view so it can overlap the page.
    popup: WebView,
    /// Library panel; also a separate view, sliding over the page's right side.
    panel: WebView,
    panel_ready: bool,
    /// The new-tab page: a search box and the bookmarks, shown over an empty tab.
    home: WebView,
    home_ready: bool,
    /// The empty tab the new-tab page is shown for, if any.
    home_shown: Option<TabId>,
    /// Put the cursor in the new-tab page's search box once it is shown and ready.
    focus_home: bool,
    /// Ctrl+T over a page: the new-tab search is shown over this tab, its page blurred
    /// behind it, and no tab is opened until something is picked.
    summon: Option<TabId>,
    /// The tab whose picture is being taken, before the overlay opens over it.
    summon_pending: Option<TabId>,
    /// Section shown in the panel, when it is open.
    panel_open: Option<String>,
    /// A "save password?" question for a tab, shown in the toolbar while that tab is
    /// active: (tab, question id, question).
    save_password: Option<(TabId, u64, String)>,
    /// Linux: the codecs videos need, and whether their toolbar bar was closed.
    #[cfg(target_os = "linux")]
    media: media::Status,
    #[cfg(target_os = "linux")]
    media_hidden: bool,
    panel_section: String,
    history_query: String,
    views: HashMap<TabId, WebView>,
    core: BrowserCore,
    context: WebContext,
    proxy: EventLoopProxy<UserEvent>,
    minimized: bool,
    /// Put the cursor in the address bar at the next render (new empty tab).
    focus_url: bool,
    blocker: Rc<blocker::Blocker>,
    history: History,
    session: SessionFile,
    settings: Settings,
    /// Memory limits came from command-line flags, so the settings' profile is not applied.
    policy_from_flags: bool,
    bookmarks: Bookmarks,
    downloads: Downloads,
    /// Running downloads per tab, so the core keeps those tabs loaded.
    downloading: HashMap<TabId, HashSet<u64>>,
    /// Each tab's back/forward list, which outlives its view.
    nav: HashMap<TabId, NavStack>,
    scroll: HashMap<TabId, f64>,
    /// Scroll positions to restore once a reloaded tab finishes loading.
    pending_scroll: HashMap<TabId, f64>,
    closed: Vec<ClosedTab>,
    loading: HashSet<TabId>,
    crashed: HashSet<TabId>,
    recovered_at: HashMap<TabId, Instant>,
    fullscreen: Option<TabId>,
    rows: Vec<Row>,
    selected: usize,
    popup_open: bool,
    chrome_height: f64,
    started: Instant,
    restarting: bool,
    /// A private window: InPrivate pages, nothing saved to disk.
    private: bool,
    /// Held while this is the main browser process; links from other apps arrive through it.
    primary: Option<system::instance::Primary>,
    pressure: (Pressure, u32),
    memory_total_kb: u64,
    update: update::Status,
    update_checked: Option<Instant>,
}

fn main() {
    if let Err(e) = run() {
        report_fatal(&e);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some(media::CHECK_FLAG) {
        media::print_missing();
        return Ok(());
    }
    let _ = system::current_exe(); // remember it before an update can rename the file
    let data_dir = data_dir();
    let in_data = |name: &str| data_dir.as_ref().map(|d| d.join(name));
    let settings = Settings::load(in_data("settings.json"));
    let args = parse_args(settings.search_prefix())?;

    match args.command {
        Some(Command::Install) => {
            return match system::install::install() {
                Ok(exe) => {
                    system::message(
                        &format!(
                            "Browse Lite is installed. Find it in {}.\n\nTo open web links in it, choose Make default browser in its settings.",
                            APP_MENU
                        ),
                        true,
                    );
                    let _ = std::process::Command::new(exe).spawn();
                    Ok(())
                }
                Err(e) => Err(e),
            };
        }
        Some(Command::Uninstall) => {
            system::install::uninstall(data_dir.as_deref());
            return Ok(());
        }
        None => {}
    }
    update::clean_up();

    // A second launch (or a link clicked in another app) goes to the running browser.
    let mut primary = None;
    if !args.private
        && let Some(dir) = &data_dir
    {
        match system::instance::claim(dir, &args.urls) {
            system::instance::Claim::Primary(p) => primary = Some(p),
            system::instance::Claim::HandedOff => return Ok(()),
            system::instance::Claim::Alone => {}
        }
    }

    let policy_from_flags = args.policy.is_some();
    let policy = args
        .policy
        .unwrap_or_else(|| memory_policy(&settings.memory, settings.memory_limit));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "linux")]
    media::check_soon(proxy.clone());
    if let Some(p) = &mut primary {
        p.listen(proxy.clone());
    }
    system::memory::watch(proxy.clone());
    let window = WindowBuilder::new()
        .with_title(if args.private {
            "Browse Lite (Private)"
        } else {
            "Browse Lite"
        })
        // No title bar: the tab strip moves the window and has its own minimize, maximize
        // and close buttons, shown when the mouse is over them.
        .with_decorations(false)
        .with_inner_size(LogicalSize::new(1200.0, 800.0))
        .with_min_inner_size(LogicalSize::new(480.0, 300.0));
    #[cfg(windows)]
    let window = {
        use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
        window
            // The icon embedded in the exe (assets/app.rc), for the title bar and taskbar.
            .with_window_icon(tao::window::Icon::from_resource(1, None).ok())
            // The shadow keeps the window's resizable edges.
            .with_undecorated_shadow(true)
    };
    let window = window
        .build(&event_loop)
        .map_err(|e| format!("could not create the window: {e}"))?;
    #[cfg(target_os = "linux")]
    set_linux_icon(&window);

    let mut context = WebContext::new(in_data("webview"));
    let blocker = Rc::new(blocker::Blocker::load(in_data("adblock")));
    blocker.set_enabled(settings.adblock);
    blocker.refresh_in_background(proxy.clone());
    views::adblock_start(&blocker);

    let ipc_view = |context: &mut WebContext,
                    html: &str,
                    visible: bool,
                    wrap: fn(String) -> UserEvent|
     -> Result<WebView, String> {
        let p = proxy.clone();
        let builder = WebViewBuilder::new_with_web_context(context)
            .with_html(html)
            .with_visible(visible)
            .with_focused(false)
            .with_ipc_handler(move |req| {
                let _ = p.send_event(wrap(req.body().clone()));
            });
        views::build_child(builder, &window)
            .map_err(|e| format!("could not start the web engine: {e}\n\n{ENGINE_HELP}"))
    };
    let chrome = ipc_view(
        &mut context,
        include_str!("chrome.html"),
        true,
        UserEvent::Chrome,
    )?;
    let popup = ipc_view(
        &mut context,
        include_str!("suggest.html"),
        false,
        UserEvent::Popup,
    )?;
    let panel = ipc_view(
        &mut context,
        include_str!("panel.html"),
        false,
        UserEvent::Panel,
    )?;
    views::on_crash(&chrome, proxy.clone(), || UserEvent::ToolbarCrashed);
    views::on_crash(&popup, proxy.clone(), || UserEvent::PopupCrashed);
    let home = ipc_view(
        &mut context,
        include_str!("newtab.html"),
        false,
        UserEvent::Home,
    )?;
    views::on_crash(&panel, proxy.clone(), || UserEvent::PanelCrashed);
    views::on_crash(&home, proxy.clone(), || UserEvent::HomeCrashed);

    // A private window keeps no history, session or download list on disk.
    let saved = |name: &str| if args.private { None } else { in_data(name) };
    let mut app = App {
        window,
        chrome,
        chrome_ready: false,
        popup,
        panel,
        panel_ready: false,
        home,
        home_ready: false,
        home_shown: None,
        focus_home: false,
        summon: None,
        summon_pending: None,
        panel_open: None,
        save_password: None,
        #[cfg(target_os = "linux")]
        media: media::Status::Unknown,
        #[cfg(target_os = "linux")]
        media_hidden: false,
        panel_section: "bookmarks".into(),
        history_query: String::new(),
        views: HashMap::new(),
        core: BrowserCore::new(policy),
        context,
        proxy,
        minimized: false,
        focus_url: false,
        blocker,
        history: History::load(saved("history.json")),
        session: SessionFile::new(saved("session.json")),
        settings,
        policy_from_flags,
        bookmarks: Bookmarks::load(in_data("bookmarks.json")),
        downloads: Downloads::load(saved("downloads.json")),
        downloading: HashMap::new(),
        nav: HashMap::new(),
        scroll: HashMap::new(),
        pending_scroll: HashMap::new(),
        closed: Vec::new(),
        loading: HashSet::new(),
        crashed: HashSet::new(),
        recovered_at: HashMap::new(),
        fullscreen: None,
        rows: Vec::new(),
        selected: 0,
        popup_open: false,
        chrome_height: 0.0,
        started: Instant::now(),
        restarting: false,
        private: args.private,
        primary,
        pressure: (Pressure::Normal, 0),
        memory_total_kb: 0,
        update: update::Status::Idle,
        update_checked: None,
    };
    app.layout();
    let restored = app.session.load().is_some_and(|s| app.restore(s));
    if !args.urls.is_empty() {
        app.open_urls(args.urls);
    } else if !restored {
        let url = app.settings.home.clone();
        app.dispatch(Event::OpenTab {
            url,
            space: None,
            background: false,
        });
    }

    let mut next_tick = Instant::now() + TICK;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(next_tick);
        match event {
            WinEvent::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                next_tick = Instant::now() + TICK;
                *control_flow = ControlFlow::WaitUntil(next_tick);
                app.tick();
            }
            WinEvent::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,
                WindowEvent::Resized(size) => {
                    // A minimized window reports a zero size: treat it like an app going to
                    // the background, so the core freezes the visible tab too.
                    let minimized = size.width == 0 || size.height == 0;
                    if minimized != app.minimized {
                        app.minimized = minimized;
                        app.dispatch(if minimized {
                            Event::AppBackgrounded
                        } else {
                            Event::AppForegrounded
                        });
                    }
                    if !minimized {
                        app.layout();
                        app.render(); // the maximize button's icon follows the window
                    }
                }
                WindowEvent::Moved(_) => app.hide_suggestions(),
                // The window frame itself took keyboard focus (at startup, or when the window
                // is activated): pass it on to the page, or the address bar on a new tab.
                WindowEvent::Focused(true) => app.focus_content(),
                WindowEvent::ScaleFactorChanged { .. } => app.layout(),
                _ => {}
            },
            WinEvent::UserEvent(ev) => {
                if app.user_event(ev) {
                    *control_flow = ControlFlow::Exit;
                }
            }
            WinEvent::LoopDestroyed => app.shutdown(),
            _ => {}
        }
    });
}

/// Where to find the app once installed, for messages.
#[cfg(windows)]
const APP_MENU: &str = "the Start menu";
#[cfg(target_os = "linux")]
const APP_MENU: &str = "your applications menu";

/// What to do when the web engine is missing or broken.
#[cfg(windows)]
const ENGINE_HELP: &str =
    "Install the WebView2 Runtime from https://go.microsoft.com/fwlink/p/?LinkId=2124703";
#[cfg(target_os = "linux")]
const ENGINE_HELP: &str =
    "Install WebKitGTK (on Debian and Ubuntu: sudo apt install libwebkit2gtk-4.1-0).";

/// The window icon on Linux: the logo, as desktop entries name it (`browse-lite`) only for
/// installed copies.
#[cfg(target_os = "linux")]
fn set_linux_icon(window: &Window) {
    use gtk::gdk_pixbuf::PixbufLoader;
    use gtk::prelude::*;
    use tao::platform::unix::WindowExtUnix;
    let loader = PixbufLoader::new();
    if loader
        .write(include_bytes!("../assets/logo-256.png"))
        .is_ok()
        && loader.close().is_ok()
        && let Some(icon) = loader.pixbuf()
    {
        window.gtk_window().set_icon(Some(&icon));
    }
}

/// Where the profile lives on Linux: $XDG_DATA_HOME/browse-lite (~/.local/share/browse-lite).
#[cfg(target_os = "linux")]
fn data_dir() -> Option<PathBuf> {
    system::linux_data_home().map(|d| d.join("browse-lite"))
}

/// Where the profile lives: %LOCALAPPDATA%rowse-lite. Data from before the rename
/// (%LOCALAPPDATA%ite-browser) is moved there on first start; while another copy still
/// uses the old folder it can't be moved, and the old folder is used instead.
#[cfg(windows)]
fn data_dir() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let (new, old) = (base.join("browse-lite"), base.join("lite-browser"));
    if !new.exists() && old.is_dir() && std::fs::rename(&old, &new).is_err() {
        return Some(old);
    }
    Some(new)
}

/// Memory limits for a settings profile (see `storage::MEMORY_PROFILES`), with an optional
/// cap in MB on the memory of loaded tabs (0 = none).
fn memory_policy(profile: &str, limit_mb: u32) -> MemoryPolicy {
    let desktop = MemoryPolicy::desktop();
    let policy = match profile {
        "saver" => MemoryPolicy {
            max_live: 3,
            max_suspended: 2,
            suspend_after_secs: 3 * 60,
            discard_after_secs: 20 * 60,
            ..desktop
        },
        "performance" => MemoryPolicy {
            max_live: 10,
            max_suspended: 10,
            suspend_after_secs: 30 * 60,
            discard_after_secs: 4 * 60 * 60,
            ..desktop
        },
        // WebKitGTK has nothing like WebView2's TrySuspend, which also hands memory back: a
        // frozen page keeps nearly all of its memory, so only unloading frees it. Linux keeps
        // one frozen tab, for going straight back, and unloads the rest sooner.
        #[cfg(target_os = "linux")]
        _ => MemoryPolicy {
            max_suspended: 1,
            discard_after_secs: 30 * 60,
            ..desktop
        },
        #[cfg(not(target_os = "linux"))]
        _ => desktop,
    };
    MemoryPolicy {
        memory_budget_kb: (limit_mb > 0).then(|| u64::from(limit_mb) * 1024),
        ..policy
    }
}

impl App {
    /// Feeds an event to the core, carries out its commands and redraws the tab strip.
    fn dispatch(&mut self, event: Event) -> Option<TabId> {
        match self.core.handle(event) {
            Ok(out) => {
                self.execute(out.commands);
                self.render();
                out.opened_tab
            }
            Err(e) => {
                // Only user actions on tabs that no longer exist can fail; nothing to undo.
                eprintln!("ignored: {e}");
                None
            }
        }
    }

    fn execute(&mut self, commands: Vec<EngineCommand>) {
        for cmd in commands {
            match cmd {
                EngineCommand::CreateView {
                    id,
                    url,
                    restore_state,
                } => {
                    // Our saved state: the URL the view was on when it was unloaded, and how
                    // far it was scrolled.
                    let saved =
                        restore_state.and_then(|s| serde_json::from_slice::<Value>(&s).ok());
                    let url = saved
                        .as_ref()
                        .and_then(|v| v["url"].as_str())
                        .map_or(url, String::from);
                    if let Some(y) = saved.as_ref().and_then(|v| v["scroll"].as_f64())
                        && y > 0.0
                    {
                        self.pending_scroll.insert(id, y);
                    }
                    self.create_view(id, &url);
                }
                EngineCommand::DestroyView {
                    id, capture_state, ..
                } => {
                    let view = self.views.remove(&id);
                    let url = view.as_ref().and_then(|v| v.url().ok());
                    drop(view);
                    self.loading.remove(&id);
                    self.crashed.remove(&id);
                    if self.core.tab(id).is_none() {
                        self.recovered_at.remove(&id);
                    }
                    if capture_state {
                        let state = url.map(|u| {
                            json!({ "url": u, "scroll": self.scroll.get(&id).copied().unwrap_or(0.0) })
                                .to_string()
                                .into_bytes()
                        });
                        let reply = Event::ViewDestroyed {
                            id,
                            saved_state: state,
                            snapshot_path: None,
                        };
                        if let Ok(out) = self.core.handle(reply) {
                            self.execute(out.commands);
                        }
                    }
                }
                EngineCommand::SuspendView { id } => {
                    if let Some(v) = self.views.get(&id) {
                        let _ = v.set_visible(false);
                        views::suspend(v);
                    }
                }
                EngineCommand::ResumeView { id } => {
                    if let Some(v) = self.views.get(&id) {
                        views::resume(v);
                    }
                }
                EngineCommand::SetLowMemoryMode { id, on } => {
                    if let Some(v) = self.views.get(&id) {
                        views::set_low_memory(v, on);
                    }
                }
                EngineCommand::ShowView { id } => self.show_view(id),
            }
        }
    }

    fn create_view(&mut self, id: TabId, url: &str) {
        let bounds = self.content_bounds();
        match views::create(
            &mut self.context,
            &self.window,
            bounds,
            id,
            url,
            &self.proxy,
            self.blocker.clone(),
            self.private,
        ) {
            Ok(view) => {
                self.views.insert(id, view);
            }
            Err(e) => eprintln!("could not create a view for {id}: {e}"),
        }
    }

    fn show_view(&mut self, id: TabId) {
        // Switching tabs ends fullscreen, find and the suggestions of the old tab.
        if let Some(fs) = self.fullscreen.filter(|fs| *fs != id) {
            if let Some(v) = self.views.get(&fs) {
                let _ =
                    v.evaluate_script("document.fullscreenElement && document.exitFullscreen()");
            }
            self.set_fullscreen(None);
        }
        for v in self.views.values() {
            views::find_stop(v);
        }
        let _ = self
            .chrome
            .evaluate_script("window.closeFind && closeFind()");
        self.hide_suggestions();

        if self.crashed.contains(&id) {
            self.recreate_view(id);
        }
        for (tab, v) in &self.views {
            let _ = v.set_visible(*tab == id);
        }
        // The panel must stay above the newly shown page.
        if self.panel_open.is_some() {
            views::bring_to_front(&self.panel);
        }
        let blank = self.core.tab(id).is_some_and(|t| t.url == NEW_TAB);
        if blank {
            self.focus_home = true;
        } else if let Some(v) = self.views.get(&id) {
            let _ = v.focus();
        }
    }

    /// Replaces a crashed tab's view with a fresh one on the same page.
    fn recreate_view(&mut self, id: TabId) {
        let Some(tab) = self.core.tab(id) else {
            return;
        };
        let (url, state) = (tab.url.clone(), tab.state);
        if state == TabState::Discarded {
            return; // no view to replace; it is created when the tab is shown
        }
        self.views.remove(&id);
        self.crashed.remove(&id);
        self.loading.remove(&id);
        self.recovered_at.insert(id, Instant::now());
        self.create_view(id, &url);
        if let Some(v) = self.views.get(&id) {
            if Some(id) == self.core.active_tab() && !self.minimized {
                let _ = v.set_visible(true);
                let _ = v.focus();
            } else if state == TabState::Suspended {
                views::suspend(v);
            }
        }
    }

    // ----- session -----

    /// Reopens the tabs of the last run. Background tabs stay unloaded until shown.
    fn restore(&mut self, s: Session) -> bool {
        if s.tabs.is_empty() {
            return false;
        }
        let first = self.core.spaces()[0].id;
        let mut spaces = vec![first];
        if let Some(name) = s.spaces.first() {
            let _ = self.core.rename_space(first, name.as_str());
        }
        for name in s.spaces.iter().skip(1) {
            spaces.push(self.core.create_space(name.as_str()));
        }
        // New tabs open right after the active one, so after the first tab the rest are
        // opened last-to-first to end up in their saved order.
        let mut ids = vec![None; s.tabs.len()];
        for i in std::iter::once(0).chain((1..s.tabs.len()).rev()) {
            ids[i] = self.dispatch(Event::OpenTab {
                url: s.tabs[i].url.clone(),
                space: spaces.get(s.tabs[i].space).copied(),
                background: i != 0,
            });
        }
        for (tab, id) in s.tabs.iter().zip(&ids) {
            let Some(id) = *id else { continue };
            self.apply_saved(id, tab);
        }
        if let Some(Some(id)) = ids.get(s.active).filter(|_| s.active != 0) {
            self.dispatch(Event::ActivateTab { id: *id });
        }
        true
    }

    /// Gives a freshly opened tab the title, icon, pin, back/forward list and scroll
    /// position it had before.
    fn apply_saved(&mut self, id: TabId, tab: &SavedTab) {
        let title = (!tab.title.is_empty()).then(|| tab.title.clone());
        if title.is_some() || tab.favicon.is_some() {
            self.dispatch(Event::PageUpdated {
                id,
                url: None,
                title,
                favicon_url: tab.favicon.clone(),
            });
        }
        if tab.pinned {
            self.dispatch(Event::PinTab { id, pinned: true });
        }
        self.nav.insert(id, tab.nav.clone());
        if tab.scroll > 0.0 {
            self.pending_scroll.insert(id, tab.scroll);
        }
    }

    fn saved_tab(&self, id: TabId) -> Option<SavedTab> {
        let t = self.core.tab(id)?;
        Some(SavedTab {
            url: t.url.clone(),
            title: if t.title == t.url {
                String::new()
            } else {
                t.title.clone()
            },
            pinned: t.pinned,
            favicon: t.favicon_url.clone(),
            nav: self.nav.get(&id).cloned().unwrap_or_default(),
            scroll: self
                .scroll
                .get(&id)
                .or(self.pending_scroll.get(&id))
                .copied()
                .unwrap_or(0.0),
            space: self
                .core
                .spaces()
                .iter()
                .position(|s| s.id == t.space_id)
                .unwrap_or(0),
        })
    }

    fn current_session(&self) -> Session {
        let tabs: Vec<SavedTab> = self
            .core
            .tabs()
            .filter_map(|t| self.saved_tab(t.id))
            .collect();
        let active = self
            .core
            .tabs()
            .position(|t| Some(t.id) == self.core.active_tab())
            .unwrap_or(0);
        let spaces = self.core.spaces().iter().map(|s| s.name.clone()).collect();
        Session {
            tabs,
            active,
            spaces,
        }
    }

    fn shutdown(&mut self) {
        if self.restarting {
            return; // already saved; a new process owns the files now
        }
        let session = self.current_session();
        self.session.save(&session);
        self.history.save();
        self.downloads.save();
    }

    // ----- events -----

    /// Every 30 s: idle tabs are frozen or unloaded, memory is measured, history saved,
    /// and once a day the browser looks for an update.
    fn tick(&mut self) {
        self.dispatch(Event::Tick);
        self.history.save();
        if !self.views.is_empty() {
            system::memory::measure(
                self.views.iter().map(|(id, v)| (*id, v)),
                self.proxy.clone(),
            );
        }
        let due = match self.update_checked {
            None => self.started.elapsed() >= Duration::from_secs(60),
            Some(t) => t.elapsed() >= Duration::from_secs(24 * 60 * 60),
        };
        if due
            && self.settings.auto_update
            && !self.private
            && update::configured()
            && !self.update.is_busy()
            && !matches!(self.update, update::Status::Ready(_))
            && system::install::is_installed_copy()
        {
            self.update_checked = Some(Instant::now());
            update::check(self.proxy.clone(), true);
        }
    }

    /// Opens links handed to the browser (command line, other apps), each in a new tab.
    fn open_urls(&mut self, urls: Vec<String>) {
        for url in urls {
            self.dispatch(Event::OpenTab {
                url,
                space: None,
                background: false,
            });
        }
    }

    /// Ctrl+Shift+N: a separate private browser process.
    fn private_window(&self) {
        if let Some(exe) = system::current_exe() {
            let _ = std::process::Command::new(exe).arg("--private").spawn();
        }
    }

    /// Returns true when the app should quit.
    fn user_event(&mut self, ev: UserEvent) -> bool {
        #[cfg(debug_assertions)]
        if matches!(
            ev,
            UserEvent::PageStarted(..)
                | UserEvent::PageFinished(_)
                | UserEvent::HistoryChanged(_)
                | UserEvent::Fullscreen(..)
                | UserEvent::Crashed(_)
                | UserEvent::EngineCrashed
                | UserEvent::ToolbarCrashed
                | UserEvent::FindStatus(..)
                | UserEvent::Favicon(..)
                | UserEvent::Download(..)
                | UserEvent::Launched(_)
                | UserEvent::Memory(..)
                | UserEvent::MemoryUsage(..)
                | UserEvent::Update(_)
        ) {
            eprintln!("event: {ev:?}");
        }
        match ev {
            UserEvent::SavePassword(tab, id, question) => {
                // A newer question replaces an unanswered one.
                if let Some((_, old, _)) = self.save_password.replace((tab, id, question)) {
                    views::save_password_answer(old, false);
                }
                self.render();
            }
            UserEvent::Chrome(json) => {
                let Ok(msg) = serde_json::from_str::<Value>(&json) else {
                    return false;
                };
                return self.chrome_message(&msg);
            }
            UserEvent::Popup(json) => {
                let msg: Value = serde_json::from_str(&json).unwrap_or_default();
                if msg["t"] == "pick"
                    && let Some(row) = msg["i"].as_u64().and_then(|i| self.rows.get(i as usize))
                {
                    let url = row.url.clone();
                    self.hide_suggestions();
                    self.navigate(&url);
                }
            }
            UserEvent::Panel(json) => {
                let msg: Value = serde_json::from_str(&json).unwrap_or_default();
                return self.panel_message(&msg);
            }
            UserEvent::Home(json) => {
                let msg: Value = serde_json::from_str(&json).unwrap_or_default();
                return self.home_message(&msg);
            }
            UserEvent::PageStarted(id, url) => {
                // A new document: its media, form and blocked-ads state start over.
                self.blocker.reset_count(id);
                self.loading.insert(id);
                self.crashed.remove(&id);
                self.history.visit(&url);
                self.dispatch(Event::MediaStateChanged { id, playing: false });
                self.dispatch(Event::FormDirty { id, dirty: false });
                self.page_updated(id, Some(url), None);
            }
            UserEvent::PageFinished(id) => {
                self.loading.remove(&id);
                if let (Some(y), Some(v)) = (self.pending_scroll.remove(&id), self.views.get(&id)) {
                    let _ =
                        v.evaluate_script(&format!("window.__liteScrollTo && __liteScrollTo({y})"));
                    self.scroll.insert(id, y);
                }
                self.render();
            }
            UserEvent::PageTitle(id, title) => {
                if let Some(t) = self.core.tab(id) {
                    self.history.set_title(&t.url.clone(), &title);
                }
                self.page_updated(id, None, Some(title));
            }
            UserEvent::Favicon(id, uri) => {
                if let Some(t) = self.core.tab(id) {
                    self.bookmarks.set_favicon(&t.url.clone(), &uri);
                }
                self.dispatch(Event::PageUpdated {
                    id,
                    url: None,
                    title: None,
                    favicon_url: Some(uri),
                });
            }
            UserEvent::HistoryChanged(id) => {
                // A navigation was committed (redirects already resolved), or a single-page
                // site changed the URL without loading a new document.
                let url = self.views.get(&id).and_then(|v| v.url().ok());
                let known = self.core.tab(id).map(|t| t.url.clone());
                // A new view reports about:blank before its first page; that is not a visit.
                let placeholder = |u: &String| u == NEW_TAB && known.as_deref() != Some(NEW_TAB);
                if let Some(url) = url.filter(|u| !placeholder(u)) {
                    self.nav.entry(id).or_default().visit(&url);
                    if Some(&url) != known.as_ref() {
                        self.history.visit(&url);
                        self.scroll.insert(id, 0.0);
                        self.page_updated(id, Some(url), None);
                        return false;
                    }
                }
                self.render();
            }
            UserEvent::Fullscreen(id, on) => {
                if Some(id) == self.core.active_tab() {
                    self.set_fullscreen(on.then_some(id));
                } else if !on && self.fullscreen == Some(id) {
                    self.set_fullscreen(None);
                }
            }
            UserEvent::Crashed(id) => {
                self.loading.remove(&id);
                let looping = self
                    .recovered_at
                    .get(&id)
                    .is_some_and(|t| t.elapsed() < CRASH_LOOP);
                if looping {
                    self.crashed.insert(id);
                } else {
                    self.recreate_view(id);
                }
                self.render();
            }
            UserEvent::EngineCrashed => return self.engine_crashed(),
            UserEvent::ToolbarCrashed => {
                // Reload it; it sends "ready" again and then gets the full state.
                self.chrome_ready = false;
                let _ = self.chrome.load_html(include_str!("chrome.html"));
            }
            UserEvent::PopupCrashed => {
                self.hide_suggestions();
                let _ = self.popup.load_html(include_str!("suggest.html"));
            }
            UserEvent::PanelCrashed => {
                self.panel_ready = false;
                let _ = self.panel.load_html(include_str!("panel.html"));
            }
            UserEvent::HomeCrashed => {
                self.home_ready = false;
                let _ = self.home.load_html(include_str!("newtab.html"));
                // The reloaded page has lost the overlay's picture: close the overlay.
                self.summon = None;
                self.render();
            }
            UserEvent::Captured(id, jpeg) => {
                if self.summon_pending == Some(id) {
                    self.summon_pending = None;
                    if self.core.active_tab() == Some(id) {
                        self.show_summon(id, jpeg.as_deref());
                    }
                }
            }
            UserEvent::FindStatus(id, active, count) => {
                if Some(id) == self.core.active_tab() {
                    let _ = self
                        .chrome
                        .evaluate_script(&format!("findStatus({active}, {count})"));
                }
            }
            UserEvent::PageMessage(id, json) => {
                let Ok(msg) = serde_json::from_str::<Value>(&json) else {
                    return false;
                };
                let on = msg["on"].as_bool().unwrap_or(false);
                match msg["t"].as_str() {
                    Some("media") => {
                        self.dispatch(Event::MediaStateChanged { id, playing: on });
                    }
                    Some("form") => {
                        self.dispatch(Event::FormDirty { id, dirty: on });
                    }
                    Some("scroll") => {
                        if let Some(y) = msg["y"].as_f64() {
                            self.scroll.insert(id, y);
                            self.pending_scroll.remove(&id);
                        }
                    }
                    Some("key") => return self.shortcut(&msg),
                    Some("cosmetic") => self.hide_ads(id, &msg),
                    // Linux: the page reports its icon (WebView2 does on Windows).
                    Some("favicon") => {
                        if let Some(href) = msg["href"].as_str() {
                            return self.user_event(UserEvent::Favicon(id, href.to_string()));
                        }
                    }
                    _ => {}
                }
            }
            UserEvent::OpenInNewTab(url) => {
                self.dispatch(Event::OpenTab {
                    url,
                    space: None,
                    background: false,
                });
            }
            UserEvent::Download(tab, d) => self.download_update(tab, d),
            UserEvent::Blocked(id) => {
                if Some(id) == self.core.active_tab() {
                    self.render();
                }
            }
            UserEvent::FiltersReady(bytes) => {
                self.blocker.install(&bytes);
                views::adblock_rules_changed();
                self.render();
            }
            UserEvent::Launched(urls) => {
                // Bring the window forward, as starting the app again would.
                self.window.set_minimized(false);
                self.window.set_focus();
                if urls.is_empty() {
                    self.new_tab();
                } else {
                    self.open_urls(urls);
                }
            }
            UserEvent::Memory(level, load) => {
                let was = self.pressure.0;
                self.pressure = (level, load);
                let core_level = match level {
                    Pressure::Moderate => Some(MemoryPressureLevel::Moderate),
                    Pressure::Critical => Some(MemoryPressureLevel::Critical),
                    Pressure::Normal => None,
                };
                match core_level {
                    Some(level) => {
                        self.dispatch(Event::MemoryPressure { level });
                    }
                    None if was != Pressure::Normal => self.render(),
                    None => {}
                }
            }
            UserEvent::MemoryUsage(tabs, total_kb) => {
                self.memory_total_kb = total_kb;
                // New numbers may put the tabs over the memory limit.
                for (id, kb) in tabs {
                    if let Ok(out) = self.core.handle(Event::MemoryReport { id, kb }) {
                        self.execute(out.commands);
                    }
                }
                self.render();
                if self.panel_open.as_deref() == Some("settings") {
                    self.load_panel();
                }
            }
            #[cfg(target_os = "linux")]
            UserEvent::Media(status) => {
                self.media = status;
                if self.panel_open.as_deref() == Some("settings") {
                    self.load_panel();
                }
                self.render();
            }
            UserEvent::Update(status) => {
                self.update = status;
                if self.panel_open.as_deref() == Some("settings") {
                    self.load_panel();
                }
                self.render();
            }
        }
        false
    }

    /// The WebView2 engine process died, taking every view with it: restart the browser,
    /// which reopens the saved tabs. Returns true to quit this instance.
    fn engine_crashed(&mut self) -> bool {
        if self.restarting {
            return true;
        }
        if self.started.elapsed() < Duration::from_secs(30) {
            self.shutdown();
            self.restarting = true;
            report_fatal(
                "The web engine (WebView2) stopped right after starting. Try reinstalling the WebView2 Runtime.",
            );
        } else {
            self.relaunch();
        }
        true
    }

    /// Starts a fresh browser process with the same flags to take over from this one,
    /// which must then quit. The session is saved first, so the new one reopens the tabs.
    fn relaunch(&mut self) {
        self.shutdown();
        self.restarting = true; // nothing more is saved by this process
        // Let the new process become the main browser instead of handing its start to us.
        if let Some(p) = self.primary.take() {
            p.release();
        }
        if let Some(exe) = system::current_exe() {
            let flags: Vec<String> = std::env::args()
                .skip(1)
                .filter(|a| a.starts_with("--"))
                .collect();
            let _ = std::process::Command::new(exe).args(flags).spawn();
        }
    }

    /// Answers a page's list of class names and ids with CSS hiding the ad elements among them.
    fn hide_ads(&self, id: TabId, msg: &Value) {
        let Some(view) = self.views.get(&id) else {
            return;
        };
        let Ok(page) = view.url() else {
            return;
        };
        let strings = |key: &str| -> Vec<String> {
            msg[key]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        let first = msg["first"].as_bool().unwrap_or(false);
        let css = self
            .blocker
            .hiding_css(&page, &strings("classes"), &strings("ids"), first);
        if !css.is_empty() {
            #[cfg(debug_assertions)]
            eprintln!(
                "adblock: hiding {} selectors on {page}",
                css.lines().count()
            );
            let _ = view.evaluate_script(&format!(
                "window.__liteHide && window.__liteHide({})",
                Value::from(css)
            ));
        }
    }

    // ----- toolbar -----

    fn chrome_message(&mut self, msg: &Value) -> bool {
        let tab = || msg["id"].as_u64().map(TabId);
        match msg["t"].as_str() {
            Some("ready") => {
                self.chrome_ready = true;
                self.render();
            }
            Some("nav") => {
                if let Some(input) = msg["url"].as_str() {
                    // A suggestion picked with the arrow keys wins over the typed text.
                    let url = match self.rows.get(self.selected) {
                        Some(row) if self.popup_open && self.selected > 0 => row.url.clone(),
                        _ => to_url(input, self.settings.search_prefix()),
                    };
                    self.hide_suggestions();
                    self.navigate(&url);
                }
            }
            Some("suggest") => {
                let q = msg["q"].as_str().unwrap_or("");
                let num = |k: &str| msg[k].as_f64().unwrap_or(0.0);
                self.show_suggestions(q, num("x"), num("y"), num("w"));
            }
            Some("suggestMove") => {
                if self.popup_open && !self.rows.is_empty() {
                    let d = msg["d"].as_i64().unwrap_or(0);
                    let last = self.rows.len() as i64 - 1;
                    self.selected = (self.selected as i64 + d).clamp(0, last) as usize;
                    self.paint_suggestions();
                }
            }
            Some("suggestHide") => self.hide_suggestions(),
            Some("new") => self.summon_new_tab(),
            // The window frame, drawn by the tab strip.
            Some("winMin") => self.window.set_minimized(true),
            Some("winMax") => self.window.set_maximized(!self.window.is_maximized()),
            Some("winClose") => return true,
            Some("winDrag") => {
                let _ = self.window.drag_window();
            }
            Some("winResizeTop") => {
                if !self.window.is_maximized() {
                    let _ = self
                        .window
                        .drag_resize_window(tao::window::ResizeDirection::North);
                }
            }
            Some("activate") => {
                if let Some(id) = tab() {
                    self.dispatch(Event::ActivateTab { id });
                }
            }
            Some("close") => {
                if let Some(id) = tab() {
                    return self.close_tab(id);
                }
            }
            Some("move") => {
                if let (Some(id), Some(index)) = (tab(), msg["index"].as_u64()) {
                    self.move_tab(id, index as usize);
                }
            }
            Some("tabMenu") => {
                if let Some(id) = tab() {
                    return self.tab_menu(id);
                }
            }
            Some("spaces") => {
                let at = msg["x"].as_f64().zip(msg["y"].as_f64());
                self.spaces_menu(at);
            }
            Some("ask") => {
                let yes = msg["yes"].as_bool().unwrap_or(false);
                match msg["kind"].as_str() {
                    Some("password") => {
                        let id = msg["id"].as_u64().unwrap_or(0);
                        if self
                            .save_password
                            .as_ref()
                            .is_some_and(|(_, q, _)| *q == id)
                        {
                            self.save_password = None;
                        }
                        views::save_password_answer(id, yes);
                    }
                    #[cfg(target_os = "linux")]
                    Some("media") => return self.media_answer(yes),
                    _ => {}
                }
                self.render();
            }
            Some("spaceName") => {
                let kind = msg["kind"].as_str().unwrap_or("");
                let name = msg["name"].as_str().unwrap_or("");
                self.named_space(kind, name, tab());
            }
            Some("restartUpdate") => {
                if matches!(self.update, update::Status::Ready(_)) {
                    self.relaunch();
                    return true;
                }
            }
            Some("pin") => {
                if let Some(id) = tab() {
                    let pinned = msg["on"].as_bool().unwrap_or(false);
                    self.dispatch(Event::PinTab { id, pinned });
                }
            }
            Some("shield") => {
                // Turn ad blocking off (or back on) for the current site, then reload it.
                if let Some(id) = self.core.active_tab() {
                    let url = self.core.tab(id).map(|t| t.url.clone()).unwrap_or_default();
                    self.blocker.toggle_site(&url);
                    views::adblock_site_toggled(self.views.get(&id));
                    self.render();
                }
            }
            Some("bookmark") => self.toggle_bookmark(),
            Some("bmRemove") => {
                if let Some(url) = msg["url"].as_str() {
                    self.bookmarks.remove(url);
                    self.refresh_after_bookmarks();
                }
            }
            Some("open") => self.open_url(msg),
            Some("panel") => {
                let s = msg["s"].as_str().unwrap_or("toggle");
                self.toggle_panel(s);
            }
            Some("back") => self.back(),
            Some("forward") => self.forward(),
            Some("reload") => self.reload(),
            Some("stop") => {
                if let Some(v) = self.active_view() {
                    views::stop(v);
                }
            }
            Some("find") => {
                let q = msg["q"].as_str().unwrap_or("");
                if let Some(v) = self.active_view() {
                    if q.is_empty() {
                        views::find_stop(v);
                        let _ = self.chrome.evaluate_script("findStatus(0, 0)");
                    } else if !views::find_start(v, q) {
                        find_with_js(v, q, false);
                        let _ = self.chrome.evaluate_script("findStatus(0, -1)");
                    }
                }
            }
            Some("findStep") => {
                let back = msg["back"].as_bool().unwrap_or(false);
                let q = msg["q"].as_str().unwrap_or("");
                if let Some(v) = self.active_view()
                    && !q.is_empty()
                    && !views::find_step(v, back)
                {
                    find_with_js(v, q, back);
                }
            }
            Some("findClose") => {
                if let Some(v) = self.active_view() {
                    views::find_stop(v);
                    let _ = v.focus();
                }
            }
            Some("key") => return self.shortcut(msg),
            _ => {}
        }
        false
    }

    /// Keyboard shortcuts, sent by the toolbar, the panel and pages.
    fn shortcut(&mut self, msg: &Value) -> bool {
        let ctrl = msg["ctrl"].as_bool().unwrap_or(false);
        let shift = msg["shift"].as_bool().unwrap_or(false);
        let alt = msg["alt"].as_bool().unwrap_or(false);
        match msg["k"].as_str().unwrap_or("") {
            "t" if ctrl => self.summon_new_tab(),
            "T" if ctrl && shift => self.reopen_closed_tab(),
            "N" if ctrl && shift => self.private_window(),
            "w" if ctrl => {
                if let Some(id) = self.core.active_tab() {
                    return self.close_tab(id);
                }
            }
            "l" if ctrl => {
                self.focus_url = true;
                let _ = self.chrome.focus();
                self.render();
            }
            "f" if ctrl => {
                if self.fullscreen.is_none() {
                    let _ = self.chrome.focus();
                    let _ = self.chrome.evaluate_script("openFind()");
                }
            }
            "d" if ctrl => self.toggle_bookmark(),
            "h" if ctrl => self.toggle_panel("history"),
            "j" if ctrl => self.toggle_panel("downloads"),
            "O" if ctrl && shift => self.toggle_panel("bookmarks"),
            "Tab" if ctrl => self.cycle_tab(if shift { -1 } else { 1 }),
            k if ctrl && k.len() == 1 && ("1"..="9").contains(&k) => {
                let ids = self.visible_tabs();
                let n: usize = k.parse().unwrap_or(1);
                // Ctrl+9 is always the last tab, like other browsers.
                let target = if n == 9 { ids.last() } else { ids.get(n - 1) };
                if let Some(id) = target.copied() {
                    self.dispatch(Event::ActivateTab { id });
                }
            }
            "F5" => self.reload(),
            "ArrowLeft" if alt => self.back(),
            "ArrowRight" if alt => self.forward(),
            _ => {}
        }
        false
    }

    // ----- navigation -----

    fn back(&mut self) {
        let Some(id) = self.core.active_tab() else {
            return;
        };
        let Some(v) = self.views.get(&id) else {
            return;
        };
        if views::can_go(v).0 {
            views::go_back(v);
        } else if let Some(url) = self.nav.get(&id).and_then(|n| n.back_url()) {
            // The view lost its own history when the tab was unloaded: use ours.
            let _ = v.load_url(url);
        }
    }

    fn forward(&mut self) {
        let Some(id) = self.core.active_tab() else {
            return;
        };
        let Some(v) = self.views.get(&id) else {
            return;
        };
        if views::can_go(v).1 {
            views::go_forward(v);
        } else if let Some(url) = self.nav.get(&id).and_then(|n| n.forward_url()) {
            let _ = v.load_url(url);
        }
    }

    /// Reloads the page; a crashed tab gets a fresh view instead.
    fn reload(&mut self) {
        let Some(id) = self.core.active_tab() else {
            return;
        };
        if self.crashed.contains(&id) {
            self.recreate_view(id);
            self.render();
        } else if let Some(v) = self.views.get(&id) {
            let _ = v.reload();
        }
    }

    fn new_tab(&mut self) {
        self.dispatch(Event::OpenTab {
            url: NEW_TAB.into(),
            space: None,
            background: false,
        });
        self.focus_home = true;
        self.render();
    }

    /// Returns true when the last tab was closed, which closes the browser.
    fn close_tab(&mut self, id: TabId) -> bool {
        if self.fullscreen == Some(id) {
            self.set_fullscreen(None);
        }
        let index = self.core.tabs().position(|t| t.id == id).unwrap_or(0);
        let space = self.core.tab(id).map(|t| t.space_id);
        if let Some(tab) = self.saved_tab(id).filter(|t| t.url != NEW_TAB)
            && let Some(space) = space
        {
            self.closed.push(ClosedTab { tab, index, space });
            if self.closed.len() > MAX_CLOSED_TABS {
                self.closed.remove(0);
            }
        }
        self.dispatch(Event::CloseTab { id });
        self.forget_tab(id);
        self.core.tabs().next().is_none()
    }

    fn forget_tab(&mut self, id: TabId) {
        if let Some((_, q, _)) = self.save_password.take_if(|(tab, _, _)| *tab == id) {
            views::save_password_answer(q, false);
        }
        self.nav.remove(&id);
        self.scroll.remove(&id);
        self.pending_scroll.remove(&id);
        self.downloading.remove(&id);
    }

    /// Ctrl+Shift+T: brings back the most recently closed tab, where it was.
    fn reopen_closed_tab(&mut self) {
        let Some(closed) = self.closed.pop() else {
            return;
        };
        let space = Some(closed.space).filter(|s| self.core.spaces().iter().any(|x| x.id == *s));
        let Some(id) = self.dispatch(Event::OpenTab {
            url: closed.tab.url.clone(),
            space,
            background: false,
        }) else {
            return;
        };
        self.dispatch(Event::ReorderTab {
            id,
            index: closed.index,
        });
        self.apply_saved(id, &closed.tab);
    }

    fn cycle_tab(&mut self, step: isize) {
        let ids = self.visible_tabs();
        let Some(pos) = ids
            .iter()
            .position(|id| Some(*id) == self.core.active_tab())
        else {
            return;
        };
        let next = (pos as isize + step).rem_euclid(ids.len() as isize) as usize;
        self.dispatch(Event::ActivateTab { id: ids[next] });
    }

    // ----- spaces -----

    /// The space the tab strip shows: the active tab's.
    fn current_space(&self) -> SpaceId {
        self.core
            .active_tab()
            .and_then(|id| self.core.tab(id))
            .map_or(self.core.spaces()[0].id, |t| t.space_id)
    }

    /// The current space's tabs, in display order.
    fn visible_tabs(&self) -> Vec<TabId> {
        let space = self.current_space();
        self.core
            .tabs()
            .filter(|t| t.space_id == space)
            .map(|t| t.id)
            .collect()
    }

    fn space_name(&self, id: SpaceId) -> String {
        self.core
            .spaces()
            .iter()
            .find(|s| s.id == id)
            .map_or_else(String::new, |s| s.name.clone())
    }

    /// Moves a tab to slot `index` among the shown tabs (a drag in the tab strip).
    fn move_tab(&mut self, id: TabId, index: usize) {
        let visible: Vec<TabId> = self
            .visible_tabs()
            .into_iter()
            .filter(|t| *t != id)
            .collect();
        let others: Vec<TabId> = self
            .core
            .tabs()
            .map(|t| t.id)
            .filter(|t| *t != id)
            .collect();
        let at = |t: &TabId| others.iter().position(|o| o == t);
        let global = match visible.get(index) {
            Some(before) => at(before).unwrap_or(others.len()),
            None => visible.last().and_then(at).map_or(others.len(), |p| p + 1),
        };
        self.dispatch(Event::ReorderTab { id, index: global });
    }

    /// Shows the tab used last in `space`, or a new tab if the space is empty.
    fn switch_space(&mut self, space: SpaceId) {
        let recent = self
            .core
            .tabs()
            .filter(|t| t.space_id == space)
            .max_by_key(|t| t.last_active_at)
            .map(|t| t.id);
        match recent {
            Some(id) => {
                self.dispatch(Event::ActivateTab { id });
            }
            None => {
                self.dispatch(Event::OpenTab {
                    url: NEW_TAB.into(),
                    space: Some(space),
                    background: false,
                });
                self.focus_home = true;
                self.render();
            }
        }
    }

    /// Moves a tab to another space. Moving the shown tab keeps the strip on this space
    /// (showing another of its tabs) unless it was the space's only tab.
    fn move_to_space(&mut self, id: TabId, space: SpaceId) {
        let from = self.current_space();
        let was_active = Some(id) == self.core.active_tab();
        self.dispatch(Event::MoveTab { id, space });
        if was_active
            && let Some(stay) = self
                .core
                .tabs()
                .filter(|t| t.space_id == from)
                .max_by_key(|t| t.last_active_at)
                .map(|t| t.id)
        {
            self.dispatch(Event::ActivateTab { id: stay });
        }
    }

    /// Asks for a space name in the toolbar; the answer comes back as `spaceName`.
    fn ask_space_name(&self, kind: &str, current: &str, tab: Option<TabId>) {
        let _ = self.chrome.focus();
        let tab = tab.map_or(Value::Null, |t| Value::from(t.0));
        let _ = self.chrome.evaluate_script(&format!(
            "askName({}, {}, {tab})",
            Value::from(kind),
            Value::from(current)
        ));
    }

    fn named_space(&mut self, kind: &str, name: &str, tab: Option<TabId>) {
        let name: String = name.trim().chars().take(40).collect();
        if name.is_empty() {
            return;
        }
        match kind {
            "rename" => {
                let _ = self.core.rename_space(self.current_space(), name);
                self.render();
            }
            "new" => {
                let id = self.core.create_space(name);
                self.switch_space(id);
            }
            "move" => {
                let id = self.core.create_space(name);
                match tab {
                    Some(tab) => self.move_to_space(tab, id),
                    None => self.render(),
                }
            }
            _ => {}
        }
    }

    fn delete_space(&mut self, space: SpaceId) {
        let doomed: Vec<TabId> = self
            .core
            .tabs()
            .filter(|t| t.space_id == space)
            .map(|t| t.id)
            .collect();
        let name = self.space_name(space);
        let question = match doomed.len() {
            0 => None,
            1 => Some(format!("Delete the space \"{name}\" and close its tab?")),
            n => Some(format!(
                "Delete the space \"{name}\" and close its {n} tabs?"
            )),
        };
        if question.is_some_and(|q| !system::ask(&q)) {
            return;
        }
        match self.core.remove_space(space, unix_now()) {
            Ok(cmds) => {
                self.execute(cmds);
                for id in doomed {
                    self.forget_tab(id);
                }
                if self.core.tabs().next().is_none() {
                    self.new_tab();
                }
                self.render();
            }
            Err(e) => eprintln!("ignored: {e}"),
        }
    }

    /// Shows a native menu at `at` (toolbar coordinates) or at the mouse.
    fn popup_menu(&mut self, items: &[Item], at: Option<(f64, f64)>) -> Option<u32> {
        self.hide_suggestions();
        system::menu::popup(&self.window, items, at)
    }

    fn spaces_menu(&mut self, at: Option<(f64, f64)>) {
        const SWITCH: u32 = 100;
        let current = self.current_space();
        let spaces: Vec<(SpaceId, String, usize)> = self
            .core
            .spaces()
            .iter()
            .map(|s| {
                let n = self.core.tabs().filter(|t| t.space_id == s.id).count();
                (s.id, s.name.clone(), n)
            })
            .collect();
        let mut items: Vec<Item> = spaces
            .iter()
            .enumerate()
            .map(|(i, (id, name, n))| {
                Item::new(SWITCH + i as u32, format!("{name}\t{n}")).checked(*id == current)
            })
            .collect();
        items.extend([
            Item::Separator,
            Item::new(1, "New space…"),
            Item::new(2, "Rename this space…"),
            Item::new(3, "Delete this space").enabled(spaces.len() > 1),
        ]);
        match self.popup_menu(&items, at) {
            Some(1) => self.ask_space_name("new", "", None),
            Some(2) => self.ask_space_name("rename", &self.space_name(current), None),
            Some(3) => self.delete_space(current),
            Some(n) if n >= SWITCH => {
                if let Some((id, ..)) = spaces.get((n - SWITCH) as usize) {
                    self.switch_space(*id);
                }
            }
            _ => {}
        }
    }

    /// Right-click on a tab. Returns true when the last tab was closed.
    fn tab_menu(&mut self, id: TabId) -> bool {
        const MOVE: u32 = 100;
        let Some(tab) = self.core.tab(id) else {
            return false;
        };
        let (pinned, url, title, favicon, space) = (
            tab.pinned,
            tab.url.clone(),
            tab.title.clone(),
            tab.favicon_url.clone(),
            tab.space_id,
        );
        let web = url.starts_with("http") || url.starts_with("file:");
        let bookmarked = self.bookmarks.contains(&url);
        let others: Vec<(SpaceId, String)> = self
            .core
            .spaces()
            .iter()
            .filter(|s| s.id != space)
            .map(|s| (s.id, s.name.clone()))
            .collect();
        let mut move_items: Vec<Item> = others
            .iter()
            .enumerate()
            .map(|(i, (_, name))| Item::new(MOVE + i as u32, name.clone()))
            .collect();
        if !move_items.is_empty() {
            move_items.push(Item::Separator);
        }
        move_items.push(Item::new(20, "New space…"));
        let shown = self.visible_tabs().len();
        let items = [
            Item::new(1, "Reload"),
            Item::new(2, "Duplicate").enabled(url != NEW_TAB),
            Item::new(3, if pinned { "Unpin" } else { "Pin" }),
            Item::new(
                4,
                if bookmarked {
                    "Remove bookmark"
                } else {
                    "Bookmark"
                },
            )
            .enabled(web),
            Item::Sub {
                label: "Move to space".into(),
                items: move_items,
            },
            Item::Separator,
            Item::new(5, "Close"),
            Item::new(6, "Close other tabs").enabled(shown > 1),
            Item::new(7, "Reopen closed tab").enabled(!self.closed.is_empty()),
        ];
        match self.popup_menu(&items, None) {
            Some(1) => {
                if self.crashed.contains(&id) {
                    self.recreate_view(id);
                    self.render();
                } else if let Some(v) = self.views.get(&id) {
                    let _ = v.reload();
                }
            }
            Some(2) => {
                if Some(id) != self.core.active_tab() {
                    self.dispatch(Event::ActivateTab { id });
                }
                if let Some(copy) = self.dispatch(Event::OpenTab {
                    url,
                    space: Some(space),
                    background: false,
                }) && let Some(nav) = self.nav.get(&id).cloned()
                {
                    self.nav.insert(copy, nav);
                }
            }
            Some(3) => {
                self.dispatch(Event::PinTab {
                    id,
                    pinned: !pinned,
                });
            }
            Some(4) => {
                self.bookmarks.toggle(&url, &title, favicon);
                self.refresh_after_bookmarks();
            }
            Some(5) => return self.close_tab(id),
            Some(6) => {
                for other in self.visible_tabs() {
                    let keep = other == id || self.core.tab(other).is_some_and(|t| t.pinned);
                    if !keep {
                        self.close_tab(other);
                    }
                }
            }
            Some(7) => self.reopen_closed_tab(),
            Some(20) => self.ask_space_name("move", "", Some(id)),
            Some(n) if n >= MOVE => {
                if let Some((s, _)) = others.get((n - MOVE) as usize) {
                    self.move_to_space(id, *s);
                }
            }
            _ => {}
        }
        false
    }

    fn navigate(&mut self, url: &str) {
        match self.core.active_tab() {
            Some(id) => {
                if self.crashed.contains(&id) {
                    self.page_updated(id, Some(url.to_string()), None);
                    self.recreate_view(id);
                } else {
                    if let Some(v) = self.views.get(&id) {
                        let _ = v.load_url(url);
                        let _ = v.focus();
                    }
                    self.page_updated(id, Some(url.to_string()), None);
                }
            }
            None => {
                self.dispatch(Event::OpenTab {
                    url: url.into(),
                    space: None,
                    background: false,
                });
            }
        }
    }

    /// Opens a URL from a bookmark or the history list: in the current tab, or in a new
    /// background tab for Ctrl+click and middle-click.
    fn open_url(&mut self, msg: &Value) {
        let Some(url) = msg["url"].as_str() else {
            return;
        };
        if msg["newTab"].as_bool().unwrap_or(false) {
            self.dispatch(Event::OpenTab {
                url: url.into(),
                space: None,
                background: true,
            });
        } else {
            self.close_panel();
            self.navigate(url);
        }
    }

    fn page_updated(&mut self, id: TabId, url: Option<String>, title: Option<String>) {
        self.dispatch(Event::PageUpdated {
            id,
            url,
            title,
            favicon_url: None,
        });
    }

    /// Gives keyboard focus to the active page, or to the search box for a new empty tab.
    fn focus_content(&mut self) {
        let active = self.core.active_tab();
        let blank = active
            .and_then(|id| self.core.tab(id))
            .is_some_and(|t| t.url == NEW_TAB);
        if blank || (active.is_some() && self.summon == active) {
            self.focus_home = true;
            self.render();
            return;
        }
        match active.and_then(|id| self.views.get(&id)) {
            Some(v) => {
                let _ = v.focus();
            }
            None => {
                let _ = self.chrome.focus();
                self.render();
            }
        }
    }

    fn active_view(&self) -> Option<&WebView> {
        self.core.active_tab().and_then(|id| self.views.get(&id))
    }

    // ----- bookmarks -----

    fn toggle_bookmark(&mut self) {
        let Some(t) = self.core.active_tab().and_then(|id| self.core.tab(id)) else {
            return;
        };
        if !(t.url.starts_with("http") || t.url.starts_with("file:")) {
            return;
        }
        let (url, title, favicon) = (t.url.clone(), t.title.clone(), t.favicon_url.clone());
        self.bookmarks.toggle(&url, &title, favicon);
        self.refresh_after_bookmarks();
    }

    fn refresh_after_bookmarks(&mut self) {
        self.layout(); // the bookmarks bar may have appeared or gone
        self.load_home();
        self.render();
        if self.panel_open.as_deref() == Some("bookmarks") {
            self.load_panel();
        }
    }

    // ----- downloads -----

    fn download_update(&mut self, tab: TabId, d: Download) {
        let key = d.key;
        let running = matches!(d.state.as_str(), "progress" | "paused");
        let is_new = !self.downloads.items.iter().any(|x| x.key == key);
        self.downloads.update(d);

        // Keep the tab that owns a running download loaded: unloading it would cancel it.
        let set = self.downloading.entry(tab).or_default();
        let was = !set.is_empty();
        if running {
            set.insert(key);
        } else {
            set.remove(&key);
        }
        let now = !set.is_empty();
        if was != now {
            self.dispatch(Event::DownloadStateChanged {
                id: tab,
                active: now,
            });
        }
        if is_new {
            // Show a new download right away, like other browsers' download bubbles.
            self.open_panel("downloads");
        } else if self.panel_open.as_deref() == Some("downloads") {
            self.load_panel();
        }
        self.render();
    }

    // ----- library panel -----

    fn toggle_panel(&mut self, section: &str) {
        match (&self.panel_open, section) {
            (Some(_), "toggle") => self.close_panel(),
            (Some(open), s) if open == s => self.close_panel(),
            (None, "toggle") => {
                let s = self.panel_section.clone();
                self.open_panel(&s);
            }
            (_, s) => self.open_panel(s),
        }
    }

    fn open_panel(&mut self, section: &str) {
        if self.fullscreen.is_some() {
            return;
        }
        self.hide_suggestions();
        self.panel_section = section.to_string();
        let was_open = self.panel_open.is_some();
        self.panel_open = Some(section.to_string());
        self.place_panel();
        if !was_open {
            views::bring_to_front(&self.panel);
            let _ = self.panel.set_visible(true);
        }
        let _ = self.panel.focus();
        self.load_panel();
    }

    fn close_panel(&mut self) {
        if self.panel_open.take().is_some() {
            let _ = self.panel.set_visible(false);
            self.focus_content();
        }
    }

    fn place_panel(&self) {
        let size = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor());
        let width = PANEL_WIDTH.min(size.width * 0.9);
        let top = self.chrome_height;
        let _ = self.panel.set_bounds(Rect {
            position: LogicalPosition::new(size.width - width, top).into(),
            size: LogicalSize::new(width, (size.height - top).max(0.0)).into(),
        });
    }

    /// Sends the open section's data to the panel.
    fn load_panel(&self) {
        let Some(section) = self.panel_open.as_deref().filter(|_| self.panel_ready) else {
            return;
        };
        let data = match section {
            "bookmarks" => json!({ "items": self.bookmarks.to_json() }),
            "history" => {
                let items: Vec<Value> = self
                    .history
                    .list(&self.history_query, 500)
                    .into_iter()
                    .map(|(url, title, time)| json!({ "url": url, "title": title, "time": time }))
                    .collect();
                json!({ "items": items })
            }
            "downloads" => json!({ "items": self.downloads.to_json() }),
            "settings" => json!({
                "settings": self.settings.to_json(),
                "engines": SEARCH_ENGINES.iter().map(|(k, n, _)| json!([k, n])).collect::<Vec<_>>(),
                "memory": MEMORY_PROFILES.iter().map(|(k, n, d)| json!([k, n, d])).collect::<Vec<_>>(),
                "limits": MEMORY_LIMITS,
                "system": self.system_info(),
            }),
            _ => return,
        };
        let _ = self
            .panel
            .evaluate_script(&format!("load({}, {data})", Value::from(section)));
    }

    fn panel_message(&mut self, msg: &Value) -> bool {
        let s = |k: &str| msg[k].as_str().unwrap_or("").to_string();
        match msg["t"].as_str() {
            Some("ready") => {
                self.panel_ready = true;
                self.load_panel();
            }
            Some("close") => self.close_panel(),
            Some("section") => self.open_panel(&s("s")),
            Some("open") => self.open_url(msg),
            Some("bmRemove") => {
                self.bookmarks.remove(&s("url"));
                self.refresh_after_bookmarks();
            }
            Some("histQuery") => {
                self.history_query = s("q");
                self.load_panel();
            }
            Some("histRemove") => {
                self.history.remove(&s("url"));
                self.load_panel();
            }
            Some("histClear") => {
                self.history.clear();
                self.history.save();
                self.load_panel();
            }
            Some("dl") => {
                // By key when it has one: a new download shifts the list's indexes.
                let key = msg["key"].as_u64().filter(|&k| k != 0);
                let index = match key {
                    Some(k) => self.downloads.items.iter().position(|x| x.key == k),
                    None => msg["i"].as_u64().map(|i| i as usize),
                }
                .unwrap_or(usize::MAX);
                let Some(d) = self.downloads.items.get(index).cloned() else {
                    return false;
                };
                match msg["action"].as_str().unwrap_or("") {
                    "open" => views::open_file(&d.path, false),
                    "folder" => views::open_file(&d.path, true),
                    a @ ("pause" | "resume" | "cancel") => views::downloads::act(d.key, a),
                    "remove" => {
                        self.downloads.remove(index);
                        self.load_panel();
                        self.render();
                    }
                    "retry" => {
                        // Loading a download URL starts the download without leaving the page.
                        if let Some(v) = self.active_view() {
                            let _ = v.load_url(&d.url);
                        }
                    }
                    _ => {}
                }
            }
            Some("dlClear") => {
                self.downloads.clear_finished();
                self.load_panel();
                self.render();
            }
            Some("set") => {
                let key = s("key");
                if self.settings.set(&key, &msg["value"]) {
                    self.apply_setting(&key);
                }
                self.load_panel();
            }
            Some("makeDefault") => {
                // Links should open the installed copy when there is one, not a build folder.
                let exe = system::install::exe()
                    .filter(|e| e.is_file())
                    .or_else(system::current_exe);
                match exe.map(|e| system::browser::register(&e)) {
                    Some(Ok(())) => system::browser::open_default_apps(),
                    Some(Err(e)) => system::message(&e, false),
                    None => {}
                }
            }
            Some("install") => return self.install(),
            Some("checkUpdate") => {
                if !self.update.is_busy() {
                    self.update_checked = Some(Instant::now());
                    update::check(self.proxy.clone(), system::install::is_installed_copy());
                }
            }
            Some("restartUpdate") => {
                if matches!(self.update, update::Status::Ready(_)) {
                    self.relaunch();
                    return true;
                }
            }
            #[cfg(target_os = "linux")]
            Some("media") => match self.media {
                media::Status::Installed => {
                    self.relaunch();
                    return true;
                }
                _ => self.install_media(),
            },
            Some("privateWindow") => self.private_window(),
            Some("refresh") => self.load_panel(),
            Some("clearData") => {
                views::clear_browsing_data(&self.chrome);
                self.history.clear();
                self.history.save();
                self.load_panel();
            }
            Some("key") => return self.shortcut(msg),
            _ => {}
        }
        false
    }

    /// What the settings page shows about the browser itself.
    fn system_info(&self) -> Value {
        let installed_copy = system::install::is_installed_copy();
        json!({
            "version": update::VERSION,
            "private": self.private,
            "installed": system::install::is_installed(),
            "installedCopy": installed_copy,
            "isDefault": system::browser::is_default(),
            "registered": system::browser::registered_exe().is_some(),
            "update": self.update.to_json(),
            "updateConfigured": update::configured(),
            "memoryMb": self.memory_total_kb / 1024,
            "memoryLoad": self.pressure.1.max(system::memory::load()),
            "policyFromFlags": self.policy_from_flags,
            "media": self.media_row(),
        })
    }

    #[cfg(target_os = "linux")]
    fn media_row(&self) -> Value {
        media::settings_row(&self.media)
    }

    #[cfg(not(target_os = "linux"))]
    fn media_row(&self) -> Value {
        Value::Null
    }

    /// The question shown in the toolbar, if any: saving a password the active tab signed in
    /// with, else (Linux) the codecs videos need.
    fn ask_bar(&self, active: Option<TabId>) -> Value {
        if let Some((_, id, question)) = self
            .save_password
            .as_ref()
            .filter(|(tab, _, _)| Some(*tab) == active)
        {
            return json!({
                "kind": "password", "id": id, "text": question, "yes": "Save", "no": "Not now",
                "title": "Kept in your desktop keyring, and filled in only on this site.",
            });
        }
        #[cfg(target_os = "linux")]
        {
            // Missing codecs nobody asked about are mentioned at each launch, until "Not now".
            let unasked = matches!(self.media, media::Status::Missing(_));
            let quiet = unasked && (self.private || !self.settings.media_check);
            if !self.media_hidden
                && !quiet
                && let Some(bar) = media::bar(&self.media)
            {
                return bar;
            }
        }
        Value::Null
    }

    /// Linux: the answer to the codecs bar. Returns true when the browser restarts.
    #[cfg(target_os = "linux")]
    fn media_answer(&mut self, yes: bool) -> bool {
        match (&self.media, yes) {
            (media::Status::Missing(_), true) => self.install_media(),
            (media::Status::Missing(_), false) => {
                self.settings.media_check = false;
                self.settings.save();
                self.media_hidden = true;
            }
            (media::Status::Installed, true) => {
                self.relaunch();
                return true;
            }
            (media::Status::Failed { command, .. }, true) => {
                if let Some(c) = command {
                    media::copy(c);
                }
                self.media_hidden = true;
            }
            _ => self.media_hidden = true,
        }
        self.render();
        false
    }

    /// Linux: installs the missing codecs, from the bar or the settings page.
    #[cfg(target_os = "linux")]
    fn install_media(&mut self) {
        let sets = match &self.media {
            media::Status::Missing(sets) | media::Status::Failed { sets, .. } => sets.clone(),
            _ => return,
        };
        media::install(self.proxy.clone(), sets.clone());
        self.media = media::Status::Installing(sets, None);
        self.media_hidden = false;
        if self.panel_open.as_deref() == Some("settings") {
            self.load_panel();
        }
        self.render();
    }

    /// Installs from the settings page, then offers to switch to the installed copy.
    /// Returns true when this process should quit.
    fn install(&mut self) -> bool {
        match system::install::install() {
            Ok(exe) => {
                if system::install::is_installed_copy() {
                    system::message("Browse Lite is installed.", true);
                    self.load_panel();
                    return false;
                }
                if system::ask(&format!(
                    "Browse Lite is installed and in {}.\n\nRestart now from the installed copy? Your tabs will reopen.",
                    APP_MENU
                )) {
                    self.shutdown();
                    self.restarting = true;
                    if let Some(p) = self.primary.take() {
                        p.release();
                    }
                    let _ = std::process::Command::new(exe).spawn();
                    return true;
                }
                self.load_panel();
            }
            Err(e) => system::message(&e, false),
        }
        false
    }

    fn apply_setting(&mut self, key: &str) {
        match key {
            "adblock" => {
                self.blocker.set_enabled(self.settings.adblock);
                views::adblock_settings_changed();
                self.render();
            }
            "memory" | "memoryLimit" if !self.policy_from_flags => {
                let policy = memory_policy(&self.settings.memory, self.settings.memory_limit);
                let cmds = self.core.set_policy(policy, unix_now());
                self.execute(cmds);
                self.render();
            }
            "bookmarksBar" => {
                self.layout();
                self.render();
            }
            _ => {}
        }
    }

    // ----- new-tab page -----

    /// Shows the new-tab page over the active tab while that tab is empty, and hides it
    /// once the tab goes somewhere.
    fn sync_home(&mut self) {
        let active = self.core.active_tab();
        // The Ctrl+T overlay belongs to the tab it was opened over.
        if self.summon.is_some() && (self.summon != active || self.fullscreen.is_some()) {
            self.summon = None;
        }
        let blank = active.filter(|id| {
            self.fullscreen.is_none() && self.core.tab(*id).is_some_and(|t| t.url == NEW_TAB)
        });
        let want = blank.or(self.summon);
        if want != self.home_shown {
            if want.is_some() {
                // Each empty tab starts with an empty search box (the overlay was already
                // set up by `show_summon`). The tab's own blank view may have just been
                // created above this one, so come back on top, under the panel and the
                // address-bar suggestions.
                if blank.is_some() {
                    let _ = self.home.evaluate_script("window.reset && reset()");
                }
                views::bring_to_front(&self.home);
                if self.panel_open.is_some() {
                    views::bring_to_front(&self.panel);
                }
                if self.popup_open {
                    views::bring_to_front(&self.popup);
                }
                if self.home_shown.is_none() {
                    let _ = self.home.set_visible(true);
                }
            } else {
                let _ = self.home.set_visible(false);
            }
            self.home_shown = want;
        }
        if want.is_none() {
            self.focus_home = false;
        } else if self.focus_home && self.home_ready {
            self.focus_home = false;
            let _ = self.home.focus();
            let _ = self
                .home
                .evaluate_script("window.focusSearch && focusSearch()");
        }
    }

    /// Sends the bookmarks to the new-tab page.
    fn load_home(&self) {
        if !self.home_ready {
            return;
        }
        let data = json!({ "bookmarks": self.bookmarks.to_json(), "private": self.private });
        let _ = self.home.evaluate_script(&format!("init({data})"));
    }

    /// Ctrl+T or the + button: opens the new-tab search over the current page, which is
    /// pictured blurred behind it. On an empty tab, or when the page can't be pictured,
    /// it just puts the cursor in the search box / opens an empty tab.
    fn summon_new_tab(&mut self) {
        let Some(id) = self.core.active_tab() else {
            return self.new_tab();
        };
        let blank = self.core.tab(id).is_some_and(|t| t.url == NEW_TAB);
        if blank || self.summon == Some(id) {
            self.focus_home = true;
            self.render();
            return;
        }
        if self.fullscreen.is_some() || !self.home_ready {
            return self.new_tab();
        }
        self.hide_suggestions();
        let started = self
            .views
            .get(&id)
            .is_some_and(|v| views::capture(v, id, self.proxy.clone()));
        if started {
            self.summon_pending = Some(id);
        } else {
            self.show_summon(id, None);
        }
    }

    /// Opens the overlay over tab `id`, with the page's picture as its backdrop.
    fn show_summon(&mut self, id: TabId, jpeg: Option<&[u8]>) {
        let shot = jpeg.map_or(Value::Null, |b| {
            Value::from(format!("data:image/jpeg;base64,{}", base64(b)))
        });
        let _ = self.home.evaluate_script(&format!("summon({shot})"));
        self.summon = Some(id);
        self.focus_home = true;
        self.render();
    }

    /// Closes the overlay and goes back to the page under it.
    fn dismiss_summon(&mut self) {
        if let Some(id) = self.summon.take() {
            self.render();
            if let Some(v) = self.views.get(&id) {
                let _ = v.focus();
            }
        }
    }

    /// Goes to `url` from the new-tab page: in the empty tab itself, or, from the overlay,
    /// in a new tab. `background` opens it in a background tab instead.
    fn home_go(&mut self, url: String, background: bool) {
        self.hide_suggestions();
        if background || self.summon.is_some() {
            if !background {
                self.summon = None;
            }
            self.dispatch(Event::OpenTab {
                url,
                space: None,
                background,
            });
        } else {
            self.close_panel();
            self.navigate(&url);
        }
    }

    fn home_message(&mut self, msg: &Value) -> bool {
        let new_tab = msg["newTab"].as_bool().unwrap_or(false);
        match msg["t"].as_str() {
            Some("ready") => {
                self.home_ready = true;
                self.load_home();
                if self.home_shown.is_some() {
                    self.focus_home = true;
                }
                self.sync_home();
            }
            Some("query") => {
                let q = msg["q"].as_str().unwrap_or("").trim();
                let rows = rows_json(&self.suggestion_rows(q));
                let _ = self
                    .home
                    .evaluate_script(&format!("results({}, {rows})", Value::from(q)));
            }
            Some("go") => {
                let url = match (msg["url"].as_str(), msg["q"].as_str()) {
                    (Some(url), _) => url.to_string(),
                    (None, Some(q)) if !q.trim().is_empty() => {
                        to_url(q, self.settings.search_prefix())
                    }
                    _ => return false,
                };
                self.home_go(url, new_tab);
            }
            Some("open") => {
                if let Some(url) = msg["url"].as_str() {
                    self.home_go(url.to_string(), new_tab);
                }
            }
            Some("dismiss") => self.dismiss_summon(),
            Some("bmRemove") => {
                if let Some(url) = msg["url"].as_str() {
                    self.bookmarks.remove(url);
                    self.refresh_after_bookmarks();
                }
            }
            Some("key") => return self.shortcut(msg),
            _ => {}
        }
        false
    }

    // ----- fullscreen -----

    /// Gives the whole screen to the tab's page (`Some`), or brings the window back (`None`).
    fn set_fullscreen(&mut self, tab: Option<TabId>) {
        if self.fullscreen == tab {
            return;
        }
        self.fullscreen = tab;
        self.hide_suggestions();
        if tab.is_some() {
            self.close_panel();
        }
        self.window
            .set_fullscreen(tab.map(|_| Fullscreen::Borderless(None)));
        let _ = self.chrome.set_visible(tab.is_none());
        self.layout();
    }

    // ----- address-bar suggestions -----

    fn show_suggestions(&mut self, input: &str, x: f64, y: f64, width: f64) {
        let q = input.trim();
        if q.is_empty() || self.fullscreen.is_some() {
            self.hide_suggestions();
            return;
        }
        self.rows = self.suggestion_rows(q);
        self.selected = 0;
        let height = self.rows.len() as f64 * SUGGEST_ROW_HEIGHT + 10.0;
        let _ = self.popup.set_bounds(Rect {
            position: LogicalPosition::new(x, y + 4.0).into(),
            size: LogicalSize::new(width.max(300.0), height).into(),
        });
        self.paint_suggestions();
        if !self.popup_open {
            self.popup_open = true;
            views::bring_to_front(&self.popup);
            let _ = self.popup.set_visible(true);
        }
    }

    /// What typed text `q` could mean: a search or an address first, then matching
    /// bookmarks and history.
    fn suggestion_rows(&self, q: &str) -> Vec<Row> {
        let prefix = self.settings.search_prefix();
        let first = to_url(q, prefix);
        let mut rows = vec![Row {
            kind: if first.starts_with(prefix) {
                "search"
            } else {
                "go"
            },
            title: q.to_string(),
            url: first.clone(),
        }];
        let mut seen: HashSet<String> = HashSet::from([first]);
        let bookmarks = self
            .bookmarks
            .suggest(q, 3)
            .into_iter()
            .map(|s| ("bookmark", s));
        let history = self
            .history
            .suggest(q, MAX_SUGGESTIONS + 3)
            .into_iter()
            .map(|s| ("history", s));
        for (kind, s) in bookmarks.chain(history) {
            if rows.len() > MAX_SUGGESTIONS {
                break;
            }
            if seen.insert(s.url.clone()) {
                rows.push(Row {
                    kind,
                    title: s.title,
                    url: s.url,
                });
            }
        }
        rows
    }

    fn paint_suggestions(&self) {
        let rows = rows_json(&self.rows);
        let _ = self
            .popup
            .evaluate_script(&format!("show({rows}, {})", self.selected));
    }

    fn hide_suggestions(&mut self) {
        if self.popup_open {
            self.popup_open = false;
            let _ = self.popup.set_visible(false);
        }
        self.rows.clear();
        self.selected = 0;
    }

    // ----- layout and drawing -----

    fn bookmarks_bar_shown(&self) -> bool {
        self.settings.bookmarks_bar && !self.bookmarks.items.is_empty()
    }

    fn content_bounds(&self) -> Rect {
        let size = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor());
        let top = if self.fullscreen.is_some() {
            0.0
        } else {
            self.chrome_height
        };
        Rect {
            position: LogicalPosition::new(0.0, top).into(),
            size: LogicalSize::new(size.width, (size.height - top).max(0.0)).into(),
        }
    }

    fn layout(&mut self) {
        self.hide_suggestions();
        self.chrome_height = TOOLBAR_HEIGHT
            + if self.bookmarks_bar_shown() {
                BOOKMARKS_BAR_HEIGHT
            } else {
                0.0
            };
        let width = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor())
            .width;
        let _ = self.chrome.set_bounds(Rect {
            position: LogicalPosition::new(0.0, 0.0).into(),
            size: LogicalSize::new(width, self.chrome_height).into(),
        });
        let bounds = self.content_bounds();
        for v in self.views.values() {
            let _ = v.set_bounds(bounds);
        }
        let _ = self.home.set_bounds(bounds);
        if self.panel_open.is_some() {
            self.place_panel();
        }
        self.sync_home();
    }

    /// What the toolbar's shield shows for the page at `url`.
    fn shield_state(&self, url: &str) -> &'static str {
        if blocker::host_of(url).is_none() || !self.blocker.is_enabled() {
            "none" // non-web pages, or ad blocking turned off in settings
        } else if !self.blocker.is_ready() {
            "loading" // first run: filter lists still downloading
        } else if self.blocker.is_allowed(url) {
            "off"
        } else {
            "on"
        }
    }

    /// Sends the whole tab list to the tab strip page, and saves the session if it changed.
    fn render(&mut self) {
        let session = self.current_session();
        self.session.save(&session);
        self.sync_home();
        if !self.chrome_ready {
            return;
        }
        let active = self.core.active_tab();
        let space = self.current_space();
        let tabs: Vec<Value> = self
            .core
            .tabs()
            .filter(|t| t.space_id == space)
            .map(|t| {
                let title = if t.url == NEW_TAB && t.title == NEW_TAB {
                    "New Tab"
                } else {
                    &t.title
                };
                json!({
                    "id": t.id.0,
                    "title": title,
                    "url": t.url,
                    "favicon": t.favicon_url,
                    "state": match t.state {
                        TabState::Live => "live",
                        TabState::Suspended => "suspended",
                        TabState::Discarded => "discarded",
                    },
                    "active": Some(t.id) == active,
                    "media": t.flags.playing_media,
                    "pinned": t.pinned,
                    "loading": self.loading.contains(&t.id),
                    "crashed": self.crashed.contains(&t.id),
                    "mem": t.reported_mem_kb.filter(|_| t.state != TabState::Discarded).map(|kb| kb / 1024),
                })
            })
            .collect();
        let url = active
            .and_then(|id| self.core.tab(id))
            .map_or(String::new(), |t| t.url.clone());
        let (mut can_back, mut can_forward) =
            self.active_view().map_or((false, false), views::can_go);
        if let Some(n) = active.and_then(|id| self.nav.get(&id)) {
            can_back |= n.back_url().is_some();
            can_forward |= n.forward_url().is_some();
        }
        let running: Vec<&Download> = self.downloads.active().collect();
        let (received, total): (i64, i64) = running
            .iter()
            .fold((0, 0), |(r, t), d| (r + d.received, t + d.total.max(0)));
        let percent = if !running.is_empty() && running.iter().all(|d| d.total > 0) && total > 0 {
            received * 100 / total
        } else {
            -1
        };
        let bar = self.bookmarks_bar_shown().then(|| self.bookmarks.to_json());
        let stats = self.core.stats();
        let state = json!({
            "tabs": tabs,
            "url": url,
            "live": stats.live,
            "suspended": stats.suspended,
            "discarded": stats.discarded,
            "focusUrl": std::mem::take(&mut self.focus_url),
            "shield": self.shield_state(&url),
            "blocked": active.map_or(0, |id| self.blocker.blocked_count(id)),
            "loading": active.is_some_and(|id| self.loading.contains(&id)),
            "canBack": can_back,
            "canForward": can_forward,
            "bookmarked": self.bookmarks.contains(&url),
            "bar": bar,
            "downloads": {
                "show": !self.downloads.items.is_empty(),
                "active": running.len(),
                "percent": percent,
            },
            "space": self.space_name(space),
            "spaces": self.core.spaces().len(),
            "private": self.private,
            "maximized": self.window.is_maximized(),
            "pressure": match self.pressure.0 {
                Pressure::Normal => Value::Null,
                Pressure::Moderate => "moderate".into(),
                Pressure::Critical => "critical".into(),
            },
            "memoryLoad": self.pressure.1,
            "ask": self.ask_bar(active),
            "updateReady": match &self.update {
                update::Status::Ready(v) => Value::from(v.as_str()),
                _ => Value::Null,
            },
        });
        let _ = self.chrome.evaluate_script(&format!("render({state})"));
        if let Some(t) = active.and_then(|id| self.core.tab(id)) {
            let title = if t.url == NEW_TAB {
                "New Tab"
            } else {
                &t.title
            };
            let suffix = if self.private { " (Private)" } else { "" };
            self.window
                .set_title(&format!("{title} - Browse Lite{suffix}"));
        }
    }
}

/// Standard base64 with padding, for data: URLs.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn rows_json(rows: &[Row]) -> Value {
    rows.iter()
        .map(|r| json!({ "kind": r.kind, "title": r.title, "url": r.url }))
        .collect()
}

/// Find for WebView2 runtimes without the find API: the page's own `window.find`.
fn find_with_js(view: &WebView, q: &str, backwards: bool) {
    let _ = view.evaluate_script(&format!(
        "window.find({}, false, {backwards}, true)",
        Value::from(q)
    ));
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Turns address-bar input into a URL: keeps URLs, adds https:// to hosts, and searches
/// the rest with the search engine whose query URL starts with `search`.
fn to_url(input: &str, search: &str) -> String {
    let s = input.trim();
    if s.contains("://") || s.starts_with("about:") || s.starts_with("file:") {
        return s.to_string();
    }
    let host = s.split(['/', '?', '#']).next().unwrap_or("");
    let looks_like_host = !s.contains(' ')
        && (host.contains('.') || host.starts_with("localhost"))
        && !host.starts_with('.')
        && !host.ends_with('.');
    if looks_like_host {
        let scheme = if host.starts_with("localhost") || host.starts_with("127.") {
            "http"
        } else {
            "https"
        };
        return format!("{scheme}://{s}");
    }
    let mut q = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                q.push(b as char)
            }
            b' ' => q.push('+'),
            _ => q.push_str(&format!("%{b:02X}")),
        }
    }
    format!("{search}{q}")
}

enum Command {
    Install,
    Uninstall,
}

struct Args {
    /// Set when memory flags were given; otherwise the settings' profile is used.
    policy: Option<MemoryPolicy>,
    urls: Vec<String>,
    private: bool,
    command: Option<Command>,
}

fn parse_args(search: &str) -> Result<Args, String> {
    parse_args_from(std::env::args().skip(1), search)
}

fn parse_args_from(mut args: impl Iterator<Item = String>, search: &str) -> Result<Args, String> {
    let mut out = Args {
        policy: None,
        urls: Vec::new(),
        private: false,
        command: None,
    };
    while let Some(a) = args.next() {
        let mut num = |name: &str| -> Result<u32, String> {
            args.next()
                .and_then(|v| v.parse().ok())
                .ok_or(format!("{name} needs a number"))
        };
        let policy = &mut out.policy;
        match a.as_str() {
            "--mobile" => *policy = Some(MemoryPolicy::mobile()),
            "--desktop" => *policy = Some(MemoryPolicy::desktop()),
            "--max-live" => {
                let n = num("--max-live")?;
                policy.get_or_insert_with(MemoryPolicy::desktop).max_live = n;
            }
            "--max-suspended" => {
                let n = num("--max-suspended")?;
                policy
                    .get_or_insert_with(MemoryPolicy::desktop)
                    .max_suspended = n;
            }
            "--private" => out.private = true,
            "--install" => out.command = Some(Command::Install),
            "--uninstall" => out.command = Some(Command::Uninstall),
            _ if a.starts_with("--") => return Err(format!("unknown flag {a}")),
            _ => out.urls.push(arg_to_url(&a, search)),
        }
    }
    Ok(out)
}

/// A command-line argument as a URL. Windows passes files opened with the browser (an
/// .html file double-clicked, say) as plain paths.
fn arg_to_url(arg: &str, search: &str) -> String {
    let path = std::path::Path::new(arg);
    if path.is_absolute()
        && path.exists()
        && let Ok(full) = std::fs::canonicalize(path)
    {
        let s = full.to_string_lossy().replace('\\', "/");
        // canonicalize gives a \\?\C:\... path on Windows and /home/... on Linux; file
        // URLs want file:///C:/... and file:///home/...
        let s = s.trim_start_matches("//?/").trim_start_matches('/');
        let encoded: String = s
            .chars()
            .map(|c| match c {
                ' ' => "%20".to_string(),
                '#' => "%23".to_string(),
                '%' => "%25".to_string(),
                '?' => "%3F".to_string(),
                c => c.to_string(),
            })
            .collect();
        return format!("file:///{encoded}");
    }
    to_url(arg, search)
}

/// Shows a fatal error: in the console, and in a dialog in release builds (no console).
fn report_fatal(msg: &str) {
    eprintln!("error: {msg}");
    #[cfg(all(windows, not(debug_assertions)))]
    views::message_box("Browse Lite", msg);
    #[cfg(all(target_os = "linux", not(debug_assertions)))]
    system::message(msg, false);
}

#[cfg(test)]
mod tests {
    use super::{Command, arg_to_url, base64, memory_policy, parse_args_from, to_url};

    const DDG: &str = "https://duckduckgo.com/?q=";

    #[test]
    fn base64_encoding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe]), "//4=");
    }

    #[test]
    fn address_bar_input() {
        assert_eq!(to_url("example.com", DDG), "https://example.com");
        assert_eq!(
            to_url("example.com/a b", DDG),
            "https://duckduckgo.com/?q=example.com%2Fa+b"
        );
        assert_eq!(to_url("https://x.org/p", DDG), "https://x.org/p");
        assert_eq!(to_url("localhost:3000", DDG), "http://localhost:3000");
        assert_eq!(
            to_url("rust lifetimes", DDG),
            "https://duckduckgo.com/?q=rust+lifetimes"
        );
        assert_eq!(to_url("c++", DDG), "https://duckduckgo.com/?q=c%2B%2B");
        assert_eq!(to_url("about:blank", DDG), "about:blank");
        assert_eq!(
            to_url("rust", "https://www.google.com/search?q="),
            "https://www.google.com/search?q=rust"
        );
    }

    #[test]
    fn memory_profiles_order_by_how_much_they_keep() {
        let (saver, balanced, perf) = (
            memory_policy("saver", 0),
            memory_policy("balanced", 0),
            memory_policy("performance", 0),
        );
        assert!(saver.max_live < balanced.max_live && balanced.max_live < perf.max_live);
        assert!(saver.discard_after_secs < balanced.discard_after_secs);
        assert!(balanced.discard_after_secs < perf.discard_after_secs);
        let views = |p: &lite_browser_core::MemoryPolicy| p.max_live + p.max_suspended;
        assert!(views(&saver) < views(&balanced) && views(&balanced) < views(&perf));
        assert_eq!(memory_policy("unknown", 0), balanced);
        assert_eq!(balanced.memory_budget_kb, None);
        assert_eq!(
            memory_policy("saver", 2048).memory_budget_kb,
            Some(2048 * 1024)
        );
    }

    #[test]
    fn command_line() {
        let args = |a: &[&str]| parse_args_from(a.iter().map(|s| s.to_string()), DDG);
        let a = args(&["--private", "example.com", "https://x.test/"]).unwrap();
        assert!(a.private && a.policy.is_none() && a.command.is_none());
        assert_eq!(a.urls, ["https://example.com", "https://x.test/"]);
        assert!(matches!(
            args(&["--uninstall"]).unwrap().command,
            Some(Command::Uninstall)
        ));
        assert_eq!(
            args(&["--max-live", "2"]).unwrap().policy.unwrap().max_live,
            2
        );
        assert!(args(&["--max-live"]).is_err());
        assert!(args(&["--bogus"]).is_err());

        // Windows passes files opened with the browser as paths.
        let file = std::env::temp_dir().join("lite browser #test.html");
        std::fs::write(&file, "<p>hi</p>").unwrap();
        let url = arg_to_url(&file.to_string_lossy(), DDG);
        let _ = std::fs::remove_file(&file);
        assert!(
            url.starts_with("file:///") && url.ends_with("/lite%20browser%20%23test.html"),
            "{url}"
        );
        assert!(!url.contains('\\') && !url.contains('?'), "{url}");
    }
}
