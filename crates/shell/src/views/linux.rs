//! The WebKitGTK side of carrying out engine commands: what `views.rs` does with WebView2
//! on Windows, done with the `webkit2gtk::WebView` behind each wry view.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use lite_browser_core::TabId;
use tao::event_loop::EventLoopProxy;
use tao::window::Window;
use webkit2gtk::{
    DownloadExt, FindControllerExt, FindOptions, SnapshotOptions, SnapshotRegion, URIRequestExt,
    URIResponseExt, WebContextExt, WebProcessTerminationReason, WebViewExt,
    WebsiteDataManagerExtManual, WebsiteDataTypes,
};
use wry::{WebView, WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};

use crate::UserEvent;
use crate::blocker::Blocker;

mod fetch;
mod keyring;
pub mod passwords;

/// WebKitGTK has no favicon address API: the page reports its icon link instead.
pub const FAVICON_SCRIPT: &str = r#"
(() => {
  if (window.top !== window || !window.ipc || !/^https?:$/.test(location.protocol)) return;
  let last = '';
  const report = () => {
    const link = [...document.querySelectorAll('link[rel~="icon" i], link[rel="shortcut icon" i]')]
      .find((l) => l.href);
    const href = link ? link.href : location.origin + '/favicon.ico';
    if (href !== last) { last = href; window.ipc.postMessage(JSON.stringify({ t: 'favicon', href })); }
  };
  const start = () => {
    report();
    new MutationObserver(report).observe(document.head || document.documentElement, { childList: true, subtree: true, attributes: true, attributeFilter: ['href', 'rel'] });
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start, { once: true });
  else start();
})();
"#;

/// The views are widgets in a GtkFixed that fills the window, placed by their bounds.
/// Unlike wry's child windows on Linux, this works on Wayland as well as X11.
fn container(window: &Window) -> gtk::Fixed {
    use tao::platform::unix::WindowExtUnix;
    let vbox = window
        .default_vbox()
        .expect("the window was built with its default box");
    if let Some(fixed) = vbox
        .children()
        .into_iter()
        .find_map(|c| c.downcast::<gtk::Fixed>().ok())
    {
        return fixed;
    }
    let fixed = gtk::Fixed::new();
    vbox.pack_start(&fixed, true, true, 0);
    fixed.show_all();
    fixed
}

pub fn build_child(builder: WebViewBuilder, window: &Window) -> wry::Result<WebView> {
    let builder = match process::extension_dir() {
        Some(dir) => builder.with_extensions_path(dir),
        None => builder,
    };
    let view = builder.build_gtk(&container(window))?;
    process::track(&view.webview());
    Ok(view)
}

fn tab_messages(proxy: &EventLoopProxy<UserEvent>, id: TabId, msg: serde_json::Value) {
    let _ = proxy.send_event(UserEvent::PageMessage(id, msg.to_string()));
}

// ----- per-view hooks -----

/// Browser keyboard shortcuts, caught before the page sees them so no site can swallow
/// them (the same keys as on Windows), and downloads.
pub(super) fn install_tier2_hooks(view: &WebView, id: TabId, proxy: EventLoopProxy<UserEvent>) {
    let webview = view.webview();
    let p = proxy.clone();
    webview.connect_key_press_event(move |_, event| {
        use gtk::gdk::{ModifierType, keys::constants as key};
        let state = event.state();
        let (ctrl, shift, alt) = (
            state.contains(ModifierType::CONTROL_MASK),
            state.contains(ModifierType::SHIFT_MASK),
            state.contains(ModifierType::MOD1_MASK),
        );
        if !ctrl || alt {
            return glib::Propagation::Proceed;
        }
        let keyval = event.keyval();
        let k = if keyval == key::Tab || keyval == key::ISO_Left_Tab {
            "Tab".to_string()
        } else {
            // Shift+1 is "!" on most layouts: go by the key, as Windows' virtual keys do.
            let c = keyval.to_lower().to_unicode().unwrap_or(' ');
            let digit = event
                .hardware_keycode()
                .checked_sub(9)
                .filter(|code| (1..=9).contains(code))
                .and_then(|code| char::from_digit(u32::from(code), 10));
            match (digit, c) {
                (Some(d), _) => d.to_string(),
                (None, '1'..='9') => c.to_string(),
                (None, 'd' | 'f' | 'h' | 'j' | 'l' | 't' | 'w') if !shift => c.to_string(),
                (None, 'o' | 't') if shift => c.to_ascii_uppercase().to_string(),
                _ => return glib::Propagation::Proceed,
            }
        };
        tab_messages(
            &p,
            id,
            serde_json::json!({ "t": "key", "k": k, "ctrl": true, "shift": shift, "alt": false }),
        );
        glib::Propagation::Stop
    });

    downloads::watch(&webview, id, proxy);
}

/// Page events wry doesn't expose: fullscreen, crashes, in-page navigation (pushState) and
/// find results.
pub(super) fn install_hooks(view: &WebView, id: TabId, proxy: EventLoopProxy<UserEvent>) {
    let webview = view.webview();

    let p = proxy.clone();
    webview.connect_enter_fullscreen(move |_| {
        let _ = p.send_event(UserEvent::Fullscreen(id, true));
        false // let WebKit go fullscreen
    });
    let p = proxy.clone();
    webview.connect_leave_fullscreen(move |_| {
        let _ = p.send_event(UserEvent::Fullscreen(id, false));
        false
    });

    // Like WebView2's HistoryChanged: every committed navigation (the first page's
    // address is set before this hook, so the address alone would miss it), and pushState,
    // which changes the address without loading anything.
    let p = proxy.clone();
    webview.connect_load_changed(move |_, event| {
        if event == webkit2gtk::LoadEvent::Committed {
            let _ = p.send_event(UserEvent::HistoryChanged(id));
        }
    });
    let p = proxy.clone();
    webview.connect_uri_notify(move |_| {
        let _ = p.send_event(UserEvent::HistoryChanged(id));
    });

    let p = proxy.clone();
    webview.connect_web_process_terminated(move |_, reason| {
        if reason != WebProcessTerminationReason::TerminatedByApi {
            let _ = p.send_event(UserEvent::Crashed(id));
        }
    });

    let find = webview.find_controller();
    if let Some(find) = find {
        let key = view_key(&webview);
        let p = proxy.clone();
        find.connect_found_text(move |_, count| {
            let count = i32::try_from(count).unwrap_or(i32::MAX);
            let active = FIND.with(|f| {
                let mut f = f.borrow_mut();
                let state = f.entry(key).or_insert((1, 0));
                state.1 = count;
                state.0 = state.0.clamp(1, count.max(1));
                state.0
            });
            let _ = p.send_event(UserEvent::FindStatus(id, active, count));
        });
        find.connect_failed_to_find_text(move |_| {
            FIND.with(|f| f.borrow_mut().insert(key, (0, 0)));
            let _ = proxy.send_event(UserEvent::FindStatus(id, 0, 0));
        });
    }
    webview.connect_destroy(move |w| {
        FIND.with(|f| f.borrow_mut().remove(&view_key(w)));
    });
}

/// WebKitGTK checks requests in its own network process, so instead of answering each
/// request (as on Windows) every page view gets the lists as a compiled WebKit content
/// filter.
pub(super) fn install_blocker(
    view: &WebView,
    _: TabId,
    blocker: Rc<Blocker>,
    _: EventLoopProxy<UserEvent>,
) {
    adblock::track(&view.webview(), blocker);
}

pub use adblock::{
    rules_changed as adblock_rules_changed, settings_changed as adblock_settings_changed,
    site_toggled as adblock_site_toggled, start as adblock_start,
};

/// The ad blocker's network rules as a WebKit content filter (see `blocker.rs`), compiled
/// by WebKit into a store in the ad blocker's cache folder, loaded from there at startup
/// and shared by every page process.
///
/// Sites the ad blocker is off for are rules at the end of the same list, which tell
/// WebKit to ignore the rules before them on those sites. WebKit then decides for every
/// page and frame itself; attaching or removing the filter as tabs move between sites
/// would miss pages that WebKit moves to a new process. Turning a site on or off
/// recompiles the list (a few seconds, on WebKit's own thread); the page reloads after.
mod adblock {
    use std::ffi::CString;
    use std::path::PathBuf;
    use std::ptr;
    use std::time::Instant;

    use gtk::gio;
    use gtk::glib::translate::{FromGlibPtrFull, ToGlibPtr};
    use gtk::glib::{ffi as glib_ffi, gobject_ffi};
    use webkit2gtk::ffi;

    use super::*;

    /// The filter's name in the store and in each view's content manager.
    const ID: &str = "browse-lite-lists";

    /// A compiled filter (a reference-counted WebKit boxed type).
    struct Filter(*mut ffi::WebKitUserContentFilter);

    impl Drop for Filter {
        fn drop(&mut self) {
            // SAFETY: we own one reference, from a *_finish call.
            unsafe { ffi::webkit_user_content_filter_unref(self.0) };
        }
    }

    #[derive(Default)]
    struct State {
        blocker: Option<Rc<Blocker>>,
        store: Option<glib::Object>,
        filter: Option<Filter>,
        /// The compiled filter is being read at startup.
        loading: bool,
        /// A compile is running; `again` asks for another once it ends (the lists or
        /// the allowlist changed meanwhile).
        compiling: bool,
        again: bool,
        /// Views to reload once the running compile is in place.
        reload: Vec<webkit2gtk::WebView>,
        /// Page views, and whether the filter is attached to each.
        views: HashMap<usize, (webkit2gtk::WebView, bool)>,
    }

    thread_local! {
        static STATE: RefCell<State> = RefCell::new(State::default());
    }

    fn id() -> CString {
        CString::new(ID).expect("no NUL in the id")
    }

    fn blocker() -> Option<Rc<Blocker>> {
        STATE.with(|s| s.borrow().blocker.clone())
    }

    fn store_ptr() -> Option<*mut ffi::WebKitUserContentFilterStore> {
        STATE.with(|s| {
            s.borrow()
                .store
                .as_ref()
                .map(|o| o.as_ptr() as *mut ffi::WebKitUserContentFilterStore)
        })
    }

    /// What the compiled filter was made from: the lists file's time and the allowlist.
    /// Saved next to the store after each compile, so a start can tell it is out of date.
    fn source_stamp(blocker: &Blocker) -> Option<String> {
        let modified = std::fs::metadata(blocker.content_rules_file()?)
            .and_then(|m| m.modified())
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some(format!("{modified}\n{}", blocker.allowlist().join("\n")))
    }

    fn stamp_file(blocker: &Blocker) -> Option<PathBuf> {
        blocker.dir().map(|d| d.join("webkit").join("source.txt"))
    }

    /// Opens the store and loads the compiled lists, compiling them if they are missing or
    /// out of date. Waits (up to half a second, usually a few milliseconds) for the
    /// compiled lists, so the first pages are filtered from their first request.
    pub fn start(blocker: &Rc<Blocker>) {
        let Some(dir) = blocker.dir().map(|d| d.join("webkit")) else {
            return;
        };
        let Ok(path) = CString::new(dir.to_string_lossy().as_bytes()) else {
            return;
        };
        // SAFETY: creates a new GObject; we take the returned (full) reference.
        let store = unsafe {
            glib::Object::from_glib_full(ffi::webkit_user_content_filter_store_new(path.as_ptr())
                as *mut gobject_ffi::GObject)
        };
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.blocker = Some(blocker.clone());
            s.store = Some(store);
            s.loading = true;
        });
        let Some(store) = store_ptr() else { return };
        let id = id();
        // SAFETY: valid store and string (copied by WebKit); the callback runs on this thread.
        unsafe {
            ffi::webkit_user_content_filter_store_load(
                store,
                id.as_ptr(),
                ptr::null_mut(),
                Some(on_loaded),
                ptr::null_mut(),
            );
        }
        let loading = || STATE.with(|s| s.borrow().loading);
        glib::timeout_add_local_once(std::time::Duration::from_millis(500), || {
            STATE.with(|s| s.borrow_mut().loading = false);
        });
        let context = glib::MainContext::default();
        while loading() {
            context.iteration(true);
        }
    }

    /// The lists file or the allowlist changed: compile them, then swap them in.
    pub fn rules_changed() {
        let Some(blocker) = blocker() else { return };
        let busy = STATE.with(|s| {
            let mut s = s.borrow_mut();
            if s.compiling {
                s.again = true;
            }
            std::mem::replace(&mut s.compiling, true)
        });
        if busy {
            return;
        }
        let json = blocker
            .content_rules_file()
            .and_then(|f| std::fs::read(f).ok())
            .and_then(|rules| with_allowlist(rules, &blocker.allowlist()));
        let (Some(store), Some(json)) = (store_ptr(), json) else {
            finish_compile();
            return;
        };
        let stamp = source_stamp(&blocker).unwrap_or_default();
        let job = Box::into_raw(Box::new((Instant::now(), stamp)));
        let bytes = glib::Bytes::from_owned(json);
        let id = id();
        // SAFETY: valid store, bytes and string; WebKit compiles on its own thread and
        // calls back on this one, where `on_saved` takes the box back.
        unsafe {
            ffi::webkit_user_content_filter_store_save(
                store,
                id.as_ptr(),
                bytes.to_glib_none().0,
                ptr::null_mut(),
                Some(on_saved),
                job.cast(),
            );
        }
    }

    /// The lists' rules followed by one rule per allowlisted site, which makes WebKit
    /// ignore the rules before it on pages of that site (and its subdomains).
    fn with_allowlist(mut rules: Vec<u8>, sites: &[String]) -> Option<Vec<u8>> {
        while rules.last().is_some_and(u8::is_ascii_whitespace) {
            rules.pop();
        }
        if rules.pop() != Some(b']') {
            return None;
        }
        for site in sites {
            let rule = serde_json::json!({
                "trigger": { "url-filter": ".*", "if-domain": [format!("*{site}")] },
                "action": { "type": "ignore-previous-rules" },
            });
            if rules.last() != Some(&b'[') {
                rules.push(b',');
            }
            rules.extend_from_slice(rule.to_string().as_bytes());
        }
        rules.push(b']');
        Some(rules)
    }

    /// The compile ended (or could not start): run the next one, or reload what waited.
    fn finish_compile() {
        let (again, reload) = STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.compiling = false;
            let again = std::mem::take(&mut s.again);
            let reload = if again {
                Vec::new()
            } else {
                std::mem::take(&mut s.reload)
            };
            (again, reload)
        });
        if again {
            rules_changed();
        }
        for view in reload {
            view.reload();
        }
    }

    unsafe extern "C" fn on_loaded(
        store: *mut gobject_ffi::GObject,
        result: *mut gio::ffi::GAsyncResult,
        _: glib_ffi::gpointer,
    ) {
        STATE.with(|s| s.borrow_mut().loading = false);
        let mut error = ptr::null_mut();
        // SAFETY: called by GIO with the store and result of our load call.
        let filter = unsafe {
            ffi::webkit_user_content_filter_store_load_finish(store.cast(), result, &mut error)
        };
        if filter.is_null() {
            // SAFETY: a failed call sets an error that we own.
            unsafe { take_error(error) };
        } else {
            install(Filter(filter));
        }
        // Not compiled yet, or from older lists or another allowlist (the browser quit
        // during a compile): compile now, using what was loaded until then.
        let Some(blocker) = blocker() else { return };
        let current = source_stamp(&blocker);
        let saved = stamp_file(&blocker).and_then(|f| std::fs::read_to_string(f).ok());
        if filter.is_null() || current.is_some() && current != saved {
            rules_changed();
        }
    }

    unsafe extern "C" fn on_saved(
        store: *mut gobject_ffi::GObject,
        result: *mut gio::ffi::GAsyncResult,
        job: glib_ffi::gpointer,
    ) {
        // SAFETY: the box made in `rules_changed`, taken back once.
        let (started, stamp) = *unsafe { Box::from_raw(job.cast::<(Instant, String)>()) };
        let mut error = ptr::null_mut();
        // SAFETY: called by GIO with the store and result of our save call.
        let filter = unsafe {
            ffi::webkit_user_content_filter_store_save_finish(store.cast(), result, &mut error)
        };
        if filter.is_null() {
            // SAFETY: a failed call sets an error that we own.
            let message = unsafe { take_error(error) };
            eprintln!("adblock: WebKit could not compile the filter lists: {message}");
        } else {
            #[cfg(debug_assertions)]
            eprintln!(
                "adblock: WebKit compiled the filter lists in {:.1} s",
                started.elapsed().as_secs_f32()
            );
            #[cfg(not(debug_assertions))]
            let _ = started;
            if let Some(file) = blocker().as_deref().and_then(stamp_file) {
                let _ = std::fs::write(file, stamp);
            }
            install(Filter(filter));
        }
        finish_compile();
    }

    /// The message of a GError we own, which is freed.
    unsafe fn take_error(error: *mut glib_ffi::GError) -> String {
        if error.is_null() {
            return "unknown error".into();
        }
        // SAFETY: a valid GError; its message is a NUL-terminated string.
        unsafe {
            let message = std::ffi::CStr::from_ptr((*error).message)
                .to_string_lossy()
                .into_owned();
            glib_ffi::g_error_free(error);
            message
        }
    }

    /// Uses a newly loaded or compiled filter in every page view.
    fn install(filter: Filter) {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            // Views holding the old filter let go of it by its name, then get the new one.
            for (view, attached) in s.views.values_mut() {
                if *attached {
                    attach(view, None);
                    *attached = false;
                }
            }
            s.filter = Some(filter);
        });
        settings_changed();
    }

    /// Adds (`Some`) or removes (`None`) the filter in a view's content manager.
    fn attach(view: &webkit2gtk::WebView, filter: Option<&Filter>) {
        let Some(manager) = view.user_content_manager() else {
            return;
        };
        let manager = manager.as_ptr();
        // SAFETY: a live content manager and filter; WebKit takes its own references.
        unsafe {
            match filter {
                Some(f) => ffi::webkit_user_content_manager_add_filter(manager, f.0),
                None => {
                    ffi::webkit_user_content_manager_remove_filter_by_id(manager, id().as_ptr())
                }
            }
        }
    }

    /// Puts the filter on every view while the ad blocker is on, or takes it off.
    fn update(s: &mut State) {
        let want = s.filter.is_some() && s.blocker.as_ref().is_some_and(|b| b.is_enabled());
        for (view, attached) in s.views.values_mut() {
            if want != *attached {
                attach(view, if want { s.filter.as_ref() } else { None });
                *attached = want;
            }
        }
    }

    /// The ad blocker was turned on or off in settings.
    pub fn settings_changed() {
        STATE.with(|s| update(&mut s.borrow_mut()));
    }

    /// The ad blocker was turned on or off for a site: recompile with the new allowlist,
    /// then reload `view`.
    pub fn site_toggled(view: Option<&WebView>) {
        if let Some(v) = view {
            STATE.with(|s| s.borrow_mut().reload.push(v.webview()));
        }
        rules_changed();
    }

    pub(super) fn track(webview: &webkit2gtk::WebView, blocker: Rc<Blocker>) {
        let key = view_key(webview);
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.blocker.get_or_insert(blocker);
            s.views.insert(key, (webview.clone(), false));
            update(&mut s);
        });
        webview.connect_destroy(move |_| {
            STATE.with(|s| s.borrow_mut().views.remove(&key));
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn allowlisted_sites_follow_the_lists() {
            let rules = br#"[{"a":1}]
"#
            .to_vec();
            let out = with_allowlist(rules, &["example.com".into()]).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(v.as_array().unwrap().len(), 2);
            assert_eq!(v[1]["trigger"]["if-domain"][0], "*example.com");
            assert_eq!(v[1]["action"]["type"], "ignore-previous-rules");
            let empty = with_allowlist(b"[]".to_vec(), &["a.b".into()]).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&empty).unwrap()[0]["trigger"]["if-domain"]
                    [0],
                "*a.b"
            );
            assert_eq!(with_allowlist(b"[]".to_vec(), &[]).unwrap(), b"[]");
            assert!(with_allowlist(b"nope".to_vec(), &[]).is_none());
        }
    }
}

/// For the browser's own pages (toolbar, suggestions): sends `event` when the page's
/// process crashes, so it can be reloaded.
pub fn on_crash(view: &WebView, proxy: EventLoopProxy<UserEvent>, event: fn() -> UserEvent) {
    view.webview()
        .connect_web_process_terminated(move |_, reason| {
            if reason != WebProcessTerminationReason::TerminatedByApi {
                let _ = proxy.send_event(event());
            }
        });
}

// ----- find in page -----

thread_local! {
    /// The active match (1-based) and match count of each view's search; WebKit only
    /// reports counts.
    static FIND: RefCell<HashMap<usize, (i32, i32)>> = RefCell::new(HashMap::new());
}

fn view_key(w: &webkit2gtk::WebView) -> usize {
    w.as_ptr() as usize
}

/// Searches the page and highlights every match. Results arrive as `UserEvent::FindStatus`.
pub fn find_start(view: &WebView, term: &str) -> bool {
    let webview = view.webview();
    let Some(find) = webview.find_controller() else {
        return false;
    };
    FIND.with(|f| f.borrow_mut().insert(view_key(&webview), (1, 0)));
    find.search(
        term,
        (FindOptions::CASE_INSENSITIVE | FindOptions::WRAP_AROUND).bits(),
        u32::MAX,
    );
    true
}

/// Moves to the next (or previous) match.
pub fn find_step(view: &WebView, backwards: bool) -> bool {
    let webview = view.webview();
    let Some(find) = webview.find_controller() else {
        return false;
    };
    FIND.with(|f| {
        if let Some((active, count)) = f.borrow_mut().get_mut(&view_key(&webview))
            && *count > 0
        {
            *active = if backwards {
                if *active <= 1 { *count } else { *active - 1 }
            } else if *active >= *count {
                1
            } else {
                *active + 1
            };
        }
    });
    if backwards {
        find.search_previous();
    } else {
        find.search_next();
    }
    true
}

/// Ends the search and removes the highlights.
pub fn find_stop(view: &WebView) {
    let webview = view.webview();
    FIND.with(|f| f.borrow_mut().remove(&view_key(&webview)));
    if let Some(find) = webview.find_controller() {
        find.search_finish();
    }
}

// ----- navigation -----

/// Whether the page can go back / forward.
pub fn can_go(view: &WebView) -> (bool, bool) {
    let w = view.webview();
    (w.can_go_back(), w.can_go_forward())
}

pub fn go_back(view: &WebView) {
    view.webview().go_back();
}

pub fn go_forward(view: &WebView) {
    view.webview().go_forward();
}

/// Stops loading the page.
pub fn stop(view: &WebView) {
    view.webview().stop_loading();
}

// ----- pictures, stacking, data -----

/// Takes a JPEG picture of what the view shows; it arrives as `UserEvent::Captured`.
pub fn capture(view: &WebView, id: TabId, proxy: EventLoopProxy<UserEvent>) -> bool {
    view.webview().snapshot(
        SnapshotRegion::Visible,
        SnapshotOptions::NONE,
        None::<&gtk::gio::Cancellable>,
        move |result| {
            let jpeg = result.ok().and_then(|surface| {
                let image = gtk::cairo::ImageSurface::try_from(surface).ok()?;
                let (w, h) = (image.width(), image.height());
                let pixbuf = gtk::gdk::pixbuf_get_from_surface(&image, 0, 0, w, h)?;
                pixbuf.save_to_bufferv("jpeg", &[("quality", "85")]).ok()
            });
            let _ = proxy.send_event(UserEvent::Captured(id, jpeg));
        },
    );
    true
}

/// Puts the view above its sibling views (the panel, the new-tab page, the address-bar
/// suggestions). A `gtk::Fixed` draws its children in the order they were added, so the
/// view is taken out and put back last, where it was (as wry does to move a view).
pub fn bring_to_front(view: &WebView) {
    let w = view.webview();
    let Some(fixed) = w.parent().and_then(|p| p.downcast::<gtk::Fixed>().ok()) else {
        return;
    };
    let widget = w.clone().upcast::<gtk::Widget>();
    if fixed.children().last() == Some(&widget) {
        return;
    }
    let (x, y) = (fixed.child_x(&w), fixed.child_y(&w));
    fixed.remove(&w);
    fixed.put(&w, x, y);
}

/// Deletes cookies, cache and site data of the browser's profile.
pub fn clear_browsing_data(view: &WebView) {
    if let Some(manager) = view.webview().website_data_manager() {
        // A private window's data is its own; saved passwords belong to the profile.
        if !webkit2gtk::WebsiteDataManagerExt::is_ephemeral(&manager) {
            gtk::gio::spawn_blocking(passwords::forget_all);
        }
        manager.clear(
            WebsiteDataTypes::ALL,
            glib::TimeSpan::from_seconds(0),
            None::<&gtk::gio::Cancellable>,
            |_| {},
        );
    }
}

/// Freezes a hidden view: its page process gives memory back, then is stopped, so it runs
/// no scripts, timers or rendering (what WebView2's TrySuspend does on Windows).
pub fn suspend(view: &WebView) {
    process::freeze(&view.webview());
}

pub fn resume(view: &WebView) {
    process::thaw(&view.webview());
}

/// Under memory pressure, hidden views give memory back (WebView2's low memory level).
pub fn set_low_memory(view: &WebView, on: bool) {
    if on {
        process::trim(&view.webview(), |_| {});
    }
}

/// The page process of the view (see `system::memory::measure`).
pub fn process_id(view: &WebView) -> Option<u32> {
    process::pid(&view.webview())
}

/// Which process shows which view, from the web process extension (linux/web-extension.c),
/// and freezing those processes.
mod process {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use super::*;
    use webkit2gtk::{UserMessage, UserMessageExt};

    /// The extension, built by build.rs.
    const EXTENSION: &[u8] =
        include_bytes!(concat!(env!("OUT_DIR"), "/libbrowse-lite-extension.so"));

    struct Proc {
        pid: Option<u32>,
        /// The core wants the view frozen; the process is stopped once it has trimmed.
        want_frozen: bool,
        stopped: bool,
    }

    thread_local! {
        /// Every view the browser made (its own pages too, which must never be stopped).
        static PROCS: RefCell<HashMap<usize, Proc>> = RefCell::new(HashMap::new());
    }

    /// WebKit loads every library in a folder: the extension gets its own, named by its
    /// contents so a running copy of another version keeps its file. In the user's runtime
    /// folder (private to the user, emptied at logout).
    pub(super) fn extension_dir() -> Option<&'static Path> {
        static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
        DIR.get_or_init(|| {
            use sha2::{Digest, Sha256};
            let hash = Sha256::digest(EXTENSION);
            let name: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
            let dir = glib::user_runtime_dir().join(format!("browse-lite-ext-{name}"));
            let file = dir.join("libbrowse-lite-extension.so");
            if std::fs::read(&file).is_ok_and(|b| b == EXTENSION) {
                return Some(dir);
            }
            // Written aside and renamed, so a process that has it loaded is never disturbed.
            let tmp = dir.join(format!(".tmp-{}", std::process::id()));
            let written = std::fs::create_dir_all(&dir)
                .and_then(|()| std::fs::write(&tmp, EXTENSION))
                .and_then(|()| std::fs::rename(&tmp, &file));
            match written {
                Ok(()) => Some(dir),
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    eprintln!("web extension: could not write {}: {e}", file.display());
                    None
                }
            }
        })
        .as_deref()
    }

    /// Whether `pid` is one of our WebKit page processes (and not, after a crash, some
    /// unrelated process that got its number).
    fn is_our_page_process(pid: u32) -> bool {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let ppid = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse::<u32>().ok());
        // The kernel cuts command names to 15 characters.
        comm.trim_end() == "WebKitWebProces" && ppid == Some(std::process::id())
    }

    fn signal(pid: u32, sig: libc::c_int) {
        if is_our_page_process(pid) {
            // SAFETY: plain system call on a process we checked is our own child.
            unsafe { libc::kill(pid as libc::pid_t, sig) };
        }
    }

    fn pid_of(message: &UserMessage) -> Option<u32> {
        (message.name().as_deref() == Some("lite-pid"))
            .then(|| message.parameters()?.get::<u32>())
            .flatten()
            .filter(|&pid| is_our_page_process(pid))
    }

    fn set_pid(key: usize, pid: Option<u32>) {
        PROCS.with(|p| {
            let mut procs = p.borrow_mut();
            let Some(entry) = procs.get_mut(&key) else {
                return;
            };
            if entry.pid != pid {
                // A new process (a cross-site navigation, or a restart after a crash).
                if entry.stopped
                    && let Some(old) = entry.pid
                {
                    signal(old, libc::SIGCONT);
                }
                entry.stopped = false;
                entry.pid = pid;
            }
        })
    }

    pub(super) fn track(webview: &webkit2gtk::WebView) {
        let key = view_key(webview);
        PROCS.with(|p| {
            p.borrow_mut().insert(
                key,
                Proc {
                    pid: None,
                    want_frozen: false,
                    stopped: false,
                },
            )
        });
        webview.connect_user_message_received(move |_, message| match pid_of(message) {
            Some(pid) => {
                set_pid(key, Some(pid));
                true
            }
            None => false,
        });
        webview.connect_web_process_terminated(move |_, _| set_pid(key, None));
        // A view must never be dropped with its process stopped: WebKit would wait on it.
        webview.connect_destroy(move |_| {
            if let Some(Proc {
                pid: Some(pid),
                stopped: true,
                ..
            }) = PROCS.with(|p| p.borrow_mut().remove(&key))
            {
                signal(pid, libc::SIGCONT);
            }
        });
    }

    pub(super) fn pid(webview: &webkit2gtk::WebView) -> Option<u32> {
        PROCS.with(|p| p.borrow().get(&view_key(webview)).and_then(|e| e.pid))
    }

    /// Asks the page process to give memory back; `done` gets its process id once it has.
    pub(super) fn trim(webview: &webkit2gtk::WebView, done: impl FnOnce(Option<u32>) + 'static) {
        let message = UserMessage::new("lite-trim", None);
        webview.send_message_to_page(&message, None::<&gtk::gio::Cancellable>, move |reply| {
            done(reply.ok().as_ref().and_then(pid_of));
        });
    }

    pub(super) fn freeze(webview: &webkit2gtk::WebView) {
        let key = view_key(webview);
        let wanted = PROCS.with(|p| {
            p.borrow_mut()
                .get_mut(&key)
                .map(|e| e.want_frozen = true)
                .is_some()
        });
        if !wanted {
            return;
        }
        trim(webview, move |pid| {
            let Some(pid) = pid else { return };
            set_pid(key, Some(pid));
            PROCS.with(|p| {
                let mut procs = p.borrow_mut();
                // Another view shown by the same process keeps it running.
                let shared = procs
                    .iter()
                    .any(|(k, e)| *k != key && e.pid == Some(pid) && !e.want_frozen);
                if let Some(entry) = procs.get_mut(&key)
                    && entry.want_frozen
                    && !entry.stopped
                    && !shared
                {
                    signal(pid, libc::SIGSTOP);
                    entry.stopped = true;
                }
            });
        });
    }

    pub(super) fn thaw(webview: &webkit2gtk::WebView) {
        let key = view_key(webview);
        let key_pid = PROCS.with(|p| {
            let mut procs = p.borrow_mut();
            let entry = procs.get_mut(&key)?;
            entry.want_frozen = false;
            let pid = entry.pid.filter(|_| entry.stopped)?;
            entry.stopped = false;
            Some(pid)
        });
        if let Some(pid) = key_pid {
            // Every view of that process is awake again.
            PROCS.with(|p| {
                for e in p.borrow_mut().values_mut() {
                    if e.pid == Some(pid) {
                        e.stopped = false;
                    }
                }
            });
            signal(pid, libc::SIGCONT);
        }
    }
}

/// Opens a downloaded file with its default app, or shows its folder (`reveal`).
pub fn open_file(path: &str, reveal: bool) {
    let path = std::path::Path::new(path);
    if reveal {
        // The file manager's D-Bus interface selects the file; not every desktop has one.
        let uri = glib::filename_to_uri(path, None).map(|u| u.to_string());
        let shown = uri.is_ok_and(|uri| {
            std::process::Command::new("dbus-send")
                .args([
                    "--session",
                    "--dest=org.freedesktop.FileManager1",
                    "--type=method_call",
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1.ShowItems",
                    &format!("array:string:{uri}"),
                    "string:",
                ])
                .status()
                .is_ok_and(|s| s.success())
        });
        if !shown && let Some(dir) = path.parent() {
            crate::system::shell_open(&dir.to_string_lossy());
        }
    } else {
        crate::system::shell_open(&path.to_string_lossy());
    }
}

// ----- downloads -----

/// Running downloads. WebKit starts each one; once it knows the file's name and address,
/// plain http(s) downloads are handed to `fetch`, which can pause and resume them (WebKit
/// can't). The rest (form posts, blob: and data: addresses) stay with WebKit, which can
/// only cancel them.
pub mod downloads {
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use webkit2gtk::{CookieManagerExt, SettingsExt, WebsiteDataManagerExt};

    use super::fetch;
    use super::*;
    use crate::storage::Download;

    enum Running {
        WebKit(webkit2gtk::Download),
        Own(fetch::Control),
    }

    thread_local! {
        static RUNNING: RefCell<HashMap<u64, Running>> = RefCell::new(HashMap::new());
        static NEXT_KEY: Cell<u64> = const { Cell::new(1) };
        /// Contexts whose download signal is connected; views share them.
        static HOOKED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
        /// Which tab each page view belongs to.
        static TABS: RefCell<HashMap<usize, TabId>> = RefCell::new(HashMap::new());
    }

    pub(super) fn watch(
        webview: &webkit2gtk::WebView,
        id: TabId,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        TABS.with(|t| t.borrow_mut().insert(view_key(webview), id));
        webview.connect_destroy(|w| {
            TABS.with(|t| t.borrow_mut().remove(&view_key(w)));
        });
        let Some(context) = webview.context() else {
            return;
        };
        let ctx_key = context.as_ptr() as usize;
        if !HOOKED.with(|h| h.borrow_mut().insert(ctx_key)) {
            return;
        }
        context.connect_download_started(move |_, download| {
            let tab = download
                .web_view()
                .and_then(|w| TABS.with(|t| t.borrow().get(&view_key(&w)).copied()));
            // Downloads started by the browser's own pages are not ours to list.
            if let Some(tab) = tab {
                track(tab, download, proxy.clone());
            }
        });
    }

    fn downloads_dir() -> PathBuf {
        let dir = glib::user_special_dir(glib::UserDirectory::Downloads)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads")))
            .unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// `name`, or `name (1)`, `name (2)`... so an existing (or half-downloaded) file is
    /// never overwritten.
    fn free_path(dir: &Path, name: &str) -> PathBuf {
        let name = Path::new(name)
            .file_name()
            .map_or_else(|| "download".into(), |n| n.to_string_lossy().into_owned());
        let path = dir.join(&name);
        if !fetch::taken(&path) {
            return path;
        }
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        (1..)
            .map(|i| dir.join(format!("{stem} ({i}){ext}")))
            .find(|p| !fetch::taken(p))
            .unwrap_or(path)
    }

    fn next_key() -> u64 {
        NEXT_KEY.with(|k| {
            let v = k.get();
            k.set(v + 1);
            v
        })
    }

    fn track(tab: TabId, download: &webkit2gtk::Download, proxy: EventLoopProxy<UserEvent>) {
        let key = next_key();
        RUNNING.with(|r| {
            r.borrow_mut()
                .insert(key, Running::WebKit(download.clone()))
        });
        report(key, tab, download, "progress", &proxy);

        // Set once the download is ours: WebKit's own signals are then ignored.
        let handed = Rc::new(Cell::new(false));
        // WebKitGTK (2.52) picks the file itself, without "decide-destination": decide
        // when the response arrives, which comes just before.
        let decided = Cell::new(false);
        let (h, p) = (handed.clone(), proxy.clone());
        download.connect_response_notify(move |d| {
            let Some(response) = d.response() else { return };
            if decided.replace(true) || d.destination().is_some() {
                return;
            }
            let dest = free_path(&downloads_dir(), &file_name(&response));
            if let Some(url) = repeatable_url(d) {
                h.set(true);
                d.cancel();
                hand_over(key, tab, d, url, dest, p.clone());
            } else if let Ok(uri) = glib::filename_to_uri(&dest, None) {
                d.set_destination(&uri);
            }
        });

        let (h, p) = (handed.clone(), proxy.clone());
        let last = Cell::new(Instant::now());
        download.connect_received_data(move |d, _| {
            // Progress fires very often; four updates a second are plenty.
            if !h.get() && last.get().elapsed().as_millis() >= 250 {
                last.set(Instant::now());
                report(key, tab, d, "progress", &p);
            }
        });
        let (h, p) = (handed.clone(), proxy.clone());
        let failed = Rc::new(Cell::new(false));
        let f = failed.clone();
        download.connect_failed(move |d, error| {
            f.set(true);
            if h.get() {
                return;
            }
            let state = if error.matches(webkit2gtk::DownloadError::CancelledByUser) {
                "cancelled"
            } else {
                "failed"
            };
            report(key, tab, d, state, &p);
        });
        // "finished" also follows "failed".
        download.connect_finished(move |d| {
            if !failed.get() && !handed.get() {
                report(key, tab, d, "done", &proxy);
            }
        });
    }

    /// The server's name for the file, or the last part of its address.
    fn file_name(response: &webkit2gtk::URIResponse) -> String {
        response
            .suggested_filename()
            .map(|n| n.to_string())
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                let uri = response.uri()?;
                let path = uri.split(['?', '#']).next()?;
                let last = path.rsplit('/').next()?;
                let name = glib::Uri::unescape_string(last, None::<&str>)
                    .map_or_else(|| last.to_string(), |n| n.to_string());
                (!name.is_empty()).then_some(name)
            })
            .unwrap_or_else(|| "download".into())
    }

    /// The address to fetch again, for a plain GET over http(s): after WebKit followed
    /// any redirects. None for downloads that can't be repeated.
    fn repeatable_url(d: &webkit2gtk::Download) -> Option<String> {
        let method = d.request().and_then(|r| r.http_method());
        if method.is_some_and(|m| !m.eq_ignore_ascii_case("GET")) {
            return None;
        }
        let url = d
            .response()
            .and_then(|r| r.uri())
            .or_else(|| d.request().and_then(|r| r.uri()))?
            .to_string();
        (url.starts_with("https://") || url.starts_with("http://")).then_some(url)
    }

    /// Fetches the download ourselves, as the page's browser would: with its user agent,
    /// the page as referrer and the site's cookies.
    fn hand_over(
        key: u64,
        tab: TabId,
        d: &webkit2gtk::Download,
        url: String,
        dest: PathBuf,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        let view = d.web_view();
        let mut headers = Vec::new();
        if let Some(ua) = view
            .as_ref()
            .and_then(WebViewExt::settings)
            .and_then(|s| s.user_agent())
        {
            headers.push(("User-Agent".to_string(), ua.to_string()));
        }
        if let Some(page) = view
            .as_ref()
            .and_then(|v| v.uri())
            .filter(|u| u.starts_with("http"))
        {
            headers.push(("Referer".to_string(), page.to_string()));
        }
        let path = dest.display().to_string();
        let report_url = url.clone();
        let control = fetch::Control::new(move |p| {
            let state = match &p.state {
                fetch::State::Progress => "progress",
                fetch::State::Paused => "paused",
                fetch::State::Done => "done",
                fetch::State::Cancelled => "cancelled",
                fetch::State::Failed(e) => {
                    eprintln!("download failed: {report_url}: {e}");
                    "failed"
                }
            };
            let _ = proxy.send_event(UserEvent::Download(
                tab,
                Download {
                    key,
                    url: report_url.clone(),
                    path: path.clone(),
                    state: state.to_string(),
                    received: p.received as i64,
                    total: p.total.map_or(-1, |t| t as i64),
                    started: 0,
                },
            ));
        });
        RUNNING.with(|r| r.borrow_mut().insert(key, Running::Own(control.clone())));

        let fetch_url = url.clone();
        let begin = move |cookie: Option<String>| {
            let req = fetch::Request {
                url: fetch_url,
                headers,
                cookie,
                dest,
            };
            fetch::start(req, control);
        };
        let cookies = view
            .and_then(|v| v.website_data_manager())
            .and_then(|m| m.cookie_manager());
        match cookies {
            Some(manager) => manager.cookies(&url, None::<&gtk::gio::Cancellable>, move |result| {
                let header = result.ok().map(|cookies| {
                    cookies
                        .into_iter()
                        .filter_map(|mut c| Some(format!("{}={}", c.name()?, c.value()?)))
                        .collect::<Vec<_>>()
                        .join("; ")
                });
                begin(header.filter(|h| !h.is_empty()));
            }),
            None => begin(None),
        }
    }

    fn report(
        key: u64,
        tab: TabId,
        d: &webkit2gtk::Download,
        state: &str,
        proxy: &EventLoopProxy<UserEvent>,
    ) {
        let url = d
            .request()
            .and_then(|r| r.uri())
            .map(|u| u.to_string())
            .unwrap_or_default();
        let path = d
            .destination()
            .and_then(|uri| glib::filename_from_uri(&uri).ok())
            .map(|(p, _)| p.display().to_string())
            .unwrap_or_default();
        let total = d
            .response()
            .map(|r| r.content_length())
            .filter(|&n| n > 0)
            .map_or(-1, |n| n as i64);
        let received = d.received_data_length() as i64;
        if state != "progress" {
            RUNNING.with(|r| r.borrow_mut().remove(&key));
        }
        let _ = proxy.send_event(UserEvent::Download(
            tab,
            Download {
                key,
                url,
                path,
                state: state.to_string(),
                received,
                total,
                started: 0,
            },
        ));
    }

    /// "pause", "resume" or "cancel" a running download. Downloads left with WebKit can
    /// only be cancelled.
    pub fn act(key: u64, action: &str) {
        // Out of the map first: cancelling a WebKit download reports (and edits the map)
        // right away.
        enum Target {
            WebKit(webkit2gtk::Download),
            Own(fetch::Control),
        }
        let target = RUNNING.with(|r| match r.borrow().get(&key) {
            Some(Running::WebKit(d)) => Some(Target::WebKit(d.clone())),
            Some(Running::Own(c)) => Some(Target::Own(c.clone())),
            None => None,
        });
        match (target, action) {
            (Some(Target::Own(c)), "pause") => c.pause(),
            (Some(Target::Own(c)), "resume") => c.resume(),
            (Some(Target::Own(c)), "cancel") => c.cancel(),
            (Some(Target::WebKit(d)), "cancel") => d.cancel(),
            _ => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn download_names_do_not_overwrite() {
            let dir = std::env::temp_dir().join(format!("bl-dl-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            assert_eq!(free_path(&dir, "a.txt"), dir.join("a.txt"));
            std::fs::write(dir.join("a.txt"), "").unwrap();
            assert_eq!(free_path(&dir, "a.txt"), dir.join("a (1).txt"));
            // A download in progress holds its name too.
            std::fs::write(dir.join("b.txt.part"), "").unwrap();
            assert_eq!(free_path(&dir, "b.txt"), dir.join("b (1).txt"));
            assert_eq!(free_path(&dir, "../../etc/x"), dir.join("x"));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
