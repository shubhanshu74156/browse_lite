//! Creating page views and the engine-specific parts of carrying out engine commands:
//! WebView2 on Windows (below), WebKitGTK on Linux (`views/linux.rs`).

use std::rc::Rc;

use lite_browser_core::TabId;
use tao::event_loop::EventLoopProxy;
use tao::window::Window;
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

use crate::UserEvent;
use crate::blocker::Blocker;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::passwords::{answer as save_password_answer, forget_all as forget_saved_passwords};

/// WebView2 saves passwords itself, without asking through the toolbar.
#[cfg(windows)]
pub fn save_password_answer(_: u64, _: bool) {}
#[cfg(target_os = "linux")]
pub use linux::{
    bring_to_front, build_child, can_go, capture, clear_browsing_data, downloads, find_start,
    find_step, find_stop, go_back, go_forward, on_crash, open_file, process_id, resume,
    set_low_memory, stop, suspend,
};
#[cfg(target_os = "linux")]
use linux::{install_blocker, install_hooks, install_tier2_hooks};

#[cfg(target_os = "linux")]
pub use linux::{
    adblock_rules_changed, adblock_settings_changed, adblock_site_toggled, adblock_start,
};

/// WebView2 asks about each request (see `install_blocker`): nothing to set up or update.
#[cfg(windows)]
pub fn adblock_start(_: &Rc<Blocker>) {}
#[cfg(windows)]
pub fn adblock_rules_changed() {}
#[cfg(windows)]
pub fn adblock_settings_changed() {}

/// The ad blocker was turned on or off for a site: reload the page (`view`) under the
/// new setting.
#[cfg(windows)]
pub fn adblock_site_toggled(view: Option<&WebView>) {
    if let Some(v) = view {
        let _ = v.reload();
    }
}

/// Adds a view to the window, as a child window of it.
#[cfg(windows)]
pub fn build_child(builder: WebViewBuilder, window: &Window) -> wry::Result<WebView> {
    builder.build_as_child(window)
}

/// Injected into every page: reports media playback and half-filled forms (which the
/// core uses to keep such tabs loaded), ad-hiding data and the scroll position.
const PAGE_SCRIPT: &str = r#"
(() => {
  if (window.top !== window || !window.ipc) return;
  const send = (m) => window.ipc.postMessage(JSON.stringify(m));

  let playing = false;
  const media = () => {
    const now = [...document.querySelectorAll('video, audio')]
      .some((m) => !m.paused && !m.ended && !m.muted && m.volume > 0);
    if (now !== playing) { playing = now; send({ t: 'media', on: now }); }
  };
  for (const ev of ['play', 'playing', 'pause', 'ended', 'volumechange', 'emptied']) {
    document.addEventListener(ev, media, true);
  }

  let dirty = false;
  document.addEventListener('input', (e) => {
    const el = e.target;
    const field = el && (/^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName) || el.isContentEditable);
    if (field && !dirty) { dirty = true; send({ t: 'form', on: true }); }
  }, true);
  document.addEventListener('submit', () => {
    if (dirty) { dirty = false; send({ t: 'form', on: false }); }
  }, true);

  // Ad hiding: report the page's class names and ids (new ones as they appear); the
  // browser answers with CSS through window.__liteHide.
  const seenClasses = new Set(), seenIds = new Set();
  let pending = null;
  const collect = (root) => {
    const classes = [], ids = [];
    const visit = (el) => {
      if (el.id && !seenIds.has(el.id)) { seenIds.add(el.id); ids.push(el.id); }
      for (const c of el.classList || []) if (!seenClasses.has(c)) { seenClasses.add(c); classes.push(c); }
    };
    if (root.nodeType === 1) { visit(root); root.querySelectorAll('[id],[class]').forEach(visit); }
    return { classes, ids };
  };
  const report = (root, first) => {
    const { classes, ids } = collect(root);
    if (first || classes.length || ids.length) send({ t: 'cosmetic', first, classes, ids });
  };
  window.__liteHide = (css) => {
    if (!css) return;
    const style = document.createElement('style');
    style.textContent = css;
    (document.head || document.documentElement).append(style);
  };
  const start = () => {
    report(document.documentElement, true);
    new MutationObserver(() => {
      if (pending) return;
      pending = setTimeout(() => {
        pending = null;
        report(document.documentElement, false);
      }, 400);
    }).observe(document.documentElement, { childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'id'] });
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start, { once: true });
  else start();

  // Scroll position, so an unloaded tab can come back where it was.
  let scrollTimer = null;
  window.addEventListener('scroll', () => {
    if (scrollTimer) return;
    scrollTimer = setTimeout(() => { scrollTimer = null; send({ t: 'scroll', y: window.scrollY }); }, 500);
  }, { passive: true });
  // Called by the browser after restoring a tab; waits (up to ~3 s) for the page to be tall enough.
  window.__liteScrollTo = (y) => {
    let tries = 0;
    const go = () => {
      if (document.documentElement.scrollHeight >= y + innerHeight / 2 || tries++ > 20) window.scrollTo(0, y);
      else setTimeout(go, 150);
    };
    go();
  };
})();
"#;

/// Builds a hidden page view for `id`; `ShowView` makes it visible.
#[allow(clippy::too_many_arguments)]
pub fn create(
    context: &mut WebContext,
    window: &Window,
    bounds: Rect,
    id: TabId,
    url: &str,
    proxy: &EventLoopProxy<UserEvent>,
    blocker: Rc<Blocker>,
    private: bool,
) -> wry::Result<WebView> {
    let (p1, p2, p3, p4) = (proxy.clone(), proxy.clone(), proxy.clone(), proxy.clone());
    let builder = WebViewBuilder::new_with_web_context(context)
        .with_url(url)
        .with_incognito(private)
        .with_bounds(bounds)
        .with_visible(false)
        .with_focused(false)
        .with_initialization_script(PAGE_SCRIPT)
        .with_ipc_handler(move |req| {
            let _ = p1.send_event(UserEvent::PageMessage(id, req.body().clone()));
        })
        .with_on_page_load_handler(move |event, url| {
            let _ = p2.send_event(match event {
                PageLoadEvent::Started => UserEvent::PageStarted(id, url),
                PageLoadEvent::Finished => UserEvent::PageFinished(id),
            });
        })
        .with_document_title_changed_handler(move |title| {
            let _ = p3.send_event(UserEvent::PageTitle(id, title));
        })
        .with_new_window_req_handler(move |url, _features| {
            let _ = p4.send_event(UserEvent::OpenInNewTab(url));
            NewWindowResponse::Deny
        });
    #[cfg(target_os = "linux")]
    let builder = builder.with_initialization_script(linux::FAVICON_SCRIPT);
    build_child(builder, window).inspect(|view| {
        install_blocker(view, id, blocker, proxy.clone());
        install_hooks(view, id, proxy.clone());
        install_tier2_hooks(view, id, proxy.clone());
        #[cfg(target_os = "linux")]
        if !private {
            use wry::WebViewExtUnix;
            linux::passwords::track(&view.webview(), id, proxy.clone());
        }
    })
}

/// Favicons, browser keyboard shortcuts and downloads.
#[cfg(windows)]
fn install_tier2_hooks(view: &WebView, id: TabId, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{
        AcceleratorKeyPressedEventHandler, DownloadStartingEventHandler,
        FaviconChangedEventHandler, take_pwstr,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT, VK_TAB,
    };
    use windows::core::{Interface, PWSTR};
    use wry::WebViewExtWindows;

    let webview = view.webview();
    let mut token = 0i64;
    // SAFETY: COM calls on the UI thread that owns these WebView2 objects; strings are
    // taken (and freed) by `take_pwstr`.
    unsafe {
        if let Ok(wv15) = webview.cast::<ICoreWebView2_15>() {
            let p = proxy.clone();
            let _ = wv15.add_FaviconChanged(
                &FaviconChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(wv) = sender.and_then(|s| s.cast::<ICoreWebView2_15>().ok()) {
                        let mut uri = PWSTR::null();
                        wv.FaviconUri(&mut uri)?;
                        let uri = take_pwstr(uri);
                        if !uri.is_empty() {
                            let _ = p.send_event(UserEvent::Favicon(id, uri));
                        }
                    }
                    Ok(())
                })),
                &mut token,
            );
        }

        // Browser shortcuts, caught before the page sees them so no site can swallow them.
        let p = proxy.clone();
        let _ = view.controller().add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP;
                args.KeyEventKind(&mut kind)?;
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                    return Ok(());
                }
                let mut vk = 0u32;
                args.VirtualKey(&mut vk)?;
                let down = |k: u16| GetKeyState(i32::from(k)) < 0;
                let (ctrl, shift, alt) = (down(VK_CONTROL.0), down(VK_SHIFT.0), down(VK_MENU.0));
                if !ctrl || alt {
                    return Ok(());
                }
                let key = match vk {
                    v if v == u32::from(VK_TAB.0) => "Tab".to_string(),
                    0x31..=0x39 => char::from_u32(vk).unwrap_or('1').to_string(),
                    0x44 | 0x46 | 0x48 | 0x4A | 0x4C | 0x54 | 0x57 if !shift => {
                        char::from_u32(vk + 32).unwrap_or(' ').to_string() // d f h j l t w
                    }
                    0x4F | 0x54 if shift => char::from_u32(vk).unwrap_or(' ').to_string(), // O T
                    _ => return Ok(()),
                };
                args.SetHandled(true)?;
                let msg = serde_json::json!({ "t": "key", "k": key, "ctrl": true, "shift": shift, "alt": false });
                let _ = p.send_event(UserEvent::PageMessage(id, msg.to_string()));
                Ok(())
            })),
            &mut token,
        );

        if let Ok(wv4) = webview.cast::<ICoreWebView2_4>() {
            let _ = wv4.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    // Our own downloads list replaces WebView2's download flyout.
                    args.SetHandled(true)?;
                    let op = args.DownloadOperation()?;
                    downloads::track(id, op, proxy.clone());
                    Ok(())
                })),
                &mut token,
            );
        }
    }
}

/// Running downloads: WebView2's download objects, kept here so the UI can pause or cancel them.
#[cfg(windows)]
pub mod downloads {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::time::Instant;

    use lite_browser_core::TabId;
    use tao::event_loop::EventLoopProxy;
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{BytesReceivedChangedEventHandler, StateChangedEventHandler, take_pwstr};
    use windows::core::PWSTR;

    use crate::UserEvent;
    use crate::storage::Download;

    struct Running {
        op: ICoreWebView2DownloadOperation,
        paused: bool,
    }

    thread_local! {
        static RUNNING: RefCell<HashMap<u64, Running>> = RefCell::new(HashMap::new());
        static NEXT_KEY: Cell<u64> = const { Cell::new(1) };
    }

    pub(super) fn track(
        tab: TabId,
        op: ICoreWebView2DownloadOperation,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        let key = NEXT_KEY.with(|k| {
            let v = k.get();
            k.set(v + 1);
            v
        });
        RUNNING.with(|r| {
            r.borrow_mut().insert(
                key,
                Running {
                    op: op.clone(),
                    paused: false,
                },
            )
        });
        report(key, tab, &op, &proxy);

        let mut token = 0i64;
        let p = proxy.clone();
        let last = Cell::new(Instant::now());
        // SAFETY: COM calls on the UI thread that owns the download object.
        unsafe {
            let _ = op.add_BytesReceivedChanged(
                &BytesReceivedChangedEventHandler::create(Box::new(move |op, _| {
                    // Progress fires very often; four updates a second are plenty.
                    if let Some(op) = op.filter(|_| last.get().elapsed().as_millis() >= 250) {
                        last.set(Instant::now());
                        report(key, tab, &op, &p);
                    }
                    Ok(())
                })),
                &mut token,
            );
            let _ = op.add_StateChanged(
                &StateChangedEventHandler::create(Box::new(move |op, _| {
                    if let Some(op) = op {
                        report(key, tab, &op, &proxy);
                    }
                    Ok(())
                })),
                &mut token,
            );
        }
    }

    fn report(
        key: u64,
        tab: TabId,
        op: &ICoreWebView2DownloadOperation,
        proxy: &EventLoopProxy<UserEvent>,
    ) {
        // SAFETY: COM calls on the UI thread; strings are freed by `take_pwstr`.
        let d = unsafe {
            let (mut uri, mut path) = (PWSTR::null(), PWSTR::null());
            let _ = op.Uri(&mut uri);
            let _ = op.ResultFilePath(&mut path);
            let (mut received, mut total) = (0i64, -1i64);
            let _ = op.BytesReceived(&mut received);
            let _ = op.TotalBytesToReceive(&mut total);
            let mut state = COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
            let _ = op.State(&mut state);
            let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE;
            let _ = op.InterruptReason(&mut reason);
            let paused = RUNNING.with(|r| r.borrow().get(&key).is_some_and(|x| x.paused));
            let state = match state {
                COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => "done",
                _ if paused => "paused",
                COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS => "progress",
                _ if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED => "cancelled",
                _ => "failed",
            };
            Download {
                key,
                url: take_pwstr(uri),
                path: take_pwstr(path),
                state: state.to_string(),
                received,
                total,
                started: 0,
            }
        };
        if !matches!(d.state.as_str(), "progress" | "paused") {
            RUNNING.with(|r| r.borrow_mut().remove(&key));
        }
        let _ = proxy.send_event(UserEvent::Download(tab, d));
    }

    /// "pause", "resume" or "cancel" a running download.
    pub fn act(key: u64, action: &str) {
        RUNNING.with(|r| {
            let mut r = r.borrow_mut();
            let Some(run) = r.get_mut(&key) else {
                return;
            };
            // SAFETY: COM calls on the UI thread that owns the download object.
            unsafe {
                match action {
                    "pause" if run.op.Pause().is_ok() => run.paused = true,
                    "resume" if run.op.Resume().is_ok() => run.paused = false,
                    "cancel" => {
                        let _ = run.op.Cancel();
                    }
                    _ => {}
                }
            }
        });
    }
}

/// Deletes cookies, cache, saved passwords and site data of the browser's profile.
#[cfg(windows)]
pub fn clear_browsing_data(view: &WebView) {
    use webview2_com::ClearBrowsingDataCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use windows::core::Interface;
    use wry::WebViewExtWindows;
    // SAFETY: COM calls on the UI thread that owns this WebView2.
    unsafe {
        if let Ok(profile) = view
            .webview()
            .cast::<ICoreWebView2_13>()
            .and_then(|w| w.Profile())
            .and_then(|p| p.cast::<ICoreWebView2Profile2>())
        {
            let _ = profile.ClearBrowsingDataAll(&ClearBrowsingDataCompletedHandler::create(
                Box::new(|_| Ok(())),
            ));
        }
    }
}

/// Opens a downloaded file with its default app, or shows it in Explorer (`reveal`).
#[cfg(windows)]
pub fn open_file(path: &str, reveal: bool) {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("explorer");
    // Explorer wants `/select,"path"` exactly; the default quoting would wrap the switch too.
    if reveal {
        cmd.raw_arg(format!("/select,\"{path}\""));
    } else {
        cmd.raw_arg(format!("\"{path}\""));
    }
    let _ = cmd.spawn();
}

/// Page events wry doesn't expose: fullscreen, crashes, in-page navigation (pushState) and
/// find results. Also turns on saving passwords and form autofill.
#[cfg(windows)]
fn install_hooks(view: &WebView, id: TabId, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{
        ContainsFullScreenElementChangedEventHandler, FindActiveMatchIndexChangedEventHandler,
        FindMatchCountChangedEventHandler, HistoryChangedEventHandler, ProcessFailedEventHandler,
    };
    use windows::core::{BOOL, Interface};
    use wry::WebViewExtWindows;

    let webview = view.webview();
    let mut token = 0i64;
    // SAFETY: COM calls on the UI thread that owns these WebView2 objects.
    unsafe {
        if let Ok(settings) = webview
            .Settings()
            .and_then(|s| s.cast::<ICoreWebView2Settings4>())
        {
            let _ = settings.SetIsPasswordAutosaveEnabled(true);
            let _ = settings.SetIsGeneralAutofillEnabled(true);
        }

        let p = proxy.clone();
        let _ = webview.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(wv) = sender {
                    let mut on = BOOL::default();
                    wv.ContainsFullScreenElement(&mut on)?;
                    let _ = p.send_event(UserEvent::Fullscreen(id, on.as_bool()));
                }
                Ok(())
            })),
            &mut token,
        );

        let p = proxy.clone();
        let _ = webview.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |_, _| {
                let _ = p.send_event(UserEvent::HistoryChanged(id));
                Ok(())
            })),
            &mut token,
        );

        let p = proxy.clone();
        let _ = webview.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND_UNKNOWN_PROCESS_EXITED;
                args.ProcessFailedKind(&mut kind)?;
                let event = match kind {
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
                        Some(UserEvent::Crashed(id))
                    }
                    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
                        Some(UserEvent::EngineCrashed)
                    }
                    // Frame, GPU and helper processes restart on their own.
                    _ => None,
                };
                if let Some(e) = event {
                    let _ = p.send_event(e);
                }
                Ok(())
            })),
            &mut token,
        );

        if let Ok(find) = webview.cast::<ICoreWebView2_28>().and_then(|w| w.Find()) {
            let report = move |find: Option<ICoreWebView2Find>| -> windows::core::Result<()> {
                if let Some(f) = find {
                    let (mut active, mut count) = (0, 0);
                    f.ActiveMatchIndex(&mut active)?;
                    f.MatchCount(&mut count)?;
                    let _ = proxy.send_event(UserEvent::FindStatus(id, active, count));
                }
                Ok(())
            };
            let report2 = report.clone();
            let _ = find.add_MatchCountChanged(
                &FindMatchCountChangedEventHandler::create(Box::new(move |f, _| report(f))),
                &mut token,
            );
            let _ = find.add_ActiveMatchIndexChanged(
                &FindActiveMatchIndexChangedEventHandler::create(Box::new(move |f, _| report2(f))),
                &mut token,
            );
        }
    }
}

/// For the browser's own pages (toolbar, suggestions): sends `event` when the page's
/// process crashes, so it can be reloaded.
#[cfg(windows)]
pub fn on_crash(view: &WebView, proxy: EventLoopProxy<UserEvent>, event: fn() -> UserEvent) {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::ProcessFailedEventHandler;
    use wry::WebViewExtWindows;

    let mut token = 0i64;
    // SAFETY: COM calls on the UI thread that owns this WebView2.
    unsafe {
        let _ = view.webview().add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND_UNKNOWN_PROCESS_EXITED;
                args.ProcessFailedKind(&mut kind)?;
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
                {
                    let _ = proxy.send_event(event());
                }
                Ok(())
            })),
            &mut token,
        );
    }
}

/// Searches the page and highlights every match. Results arrive as `UserEvent::FindStatus`.
/// Returns false when this WebView2 runtime has no find API (the caller falls back to JS).
#[cfg(windows)]
pub fn find_start(view: &WebView, term: &str) -> bool {
    use webview2_com::FindStartCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use windows::core::{HSTRING, Interface};
    use wry::WebViewExtWindows;

    // SAFETY: COM calls on the UI thread that owns these WebView2 objects.
    unsafe {
        let Ok(find) = view
            .webview()
            .cast::<ICoreWebView2_28>()
            .and_then(|w| w.Find())
        else {
            return false;
        };
        let Ok(options) = view
            .environment()
            .cast::<ICoreWebView2Environment15>()
            .and_then(|e| e.CreateFindOptions())
        else {
            return false;
        };
        let _ = options.SetFindTerm(&HSTRING::from(term));
        let _ = options.SetShouldHighlightAllMatches(true);
        let done = FindStartCompletedHandler::create(Box::new(|_| Ok(())));
        find.Start(&options, &done).is_ok()
    }
}

/// Moves to the next (or previous) match. Returns false when there is no find API.
#[cfg(windows)]
pub fn find_step(view: &WebView, backwards: bool) -> bool {
    with_find(view, |f| unsafe {
        if backwards {
            f.FindPrevious()
        } else {
            f.FindNext()
        }
    })
}

/// Ends the search and removes the highlights.
#[cfg(windows)]
pub fn find_stop(view: &WebView) {
    with_find(view, |f| unsafe { f.Stop() });
}

#[cfg(windows)]
fn with_find(
    view: &WebView,
    f: impl FnOnce(
        &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Find,
    ) -> windows::core::Result<()>,
) -> bool {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_28;
    use windows::core::Interface;
    use wry::WebViewExtWindows;
    // SAFETY: COM calls on the UI thread that owns these WebView2 objects.
    match unsafe {
        view.webview()
            .cast::<ICoreWebView2_28>()
            .and_then(|w| w.Find())
    } {
        Ok(find) => f(&find).is_ok(),
        Err(_) => false,
    }
}

/// Whether the page can go back / forward.
#[cfg(windows)]
pub fn can_go(view: &WebView) -> (bool, bool) {
    use windows::core::BOOL;
    use wry::WebViewExtWindows;
    let wv = view.webview();
    let (mut back, mut fwd) = (BOOL::default(), BOOL::default());
    // SAFETY: COM calls on the UI thread that owns this WebView2.
    unsafe {
        let _ = wv.CanGoBack(&mut back);
        let _ = wv.CanGoForward(&mut fwd);
    }
    (back.as_bool(), fwd.as_bool())
}

#[cfg(windows)]
pub fn go_back(view: &WebView) {
    use wry::WebViewExtWindows;
    // SAFETY: as above.
    let _ = unsafe { view.webview().GoBack() };
}

#[cfg(windows)]
pub fn go_forward(view: &WebView) {
    use wry::WebViewExtWindows;
    // SAFETY: as above.
    let _ = unsafe { view.webview().GoForward() };
}

/// Stops loading the page.
#[cfg(windows)]
pub fn stop(view: &WebView) {
    use wry::WebViewExtWindows;
    // SAFETY: as above.
    let _ = unsafe { view.webview().Stop() };
}

/// Takes a JPEG picture of what the view shows; it arrives as `UserEvent::Captured`.
/// Returns false when the capture could not be started.
#[cfg(windows)]
pub fn capture(view: &WebView, id: TabId, proxy: EventLoopProxy<UserEvent>) -> bool {
    use webview2_com::CapturePreviewCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use windows::Win32::System::Com::STREAM_SEEK_SET;
    use windows::Win32::UI::Shell::SHCreateMemStream;
    use wry::WebViewExtWindows;

    // SAFETY: COM calls on the UI thread that owns this WebView2; the stream is kept
    // alive by the completion handler until it has been read.
    unsafe {
        let Some(stream) = SHCreateMemStream(None) else {
            return false;
        };
        let s = stream.clone();
        let done = CapturePreviewCompletedHandler::create(Box::new(move |result| {
            let bytes = result.ok().and_then(|_| {
                s.Seek(0, STREAM_SEEK_SET, None).ok()?;
                let mut out = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let mut read = 0u32;
                    let hr = s.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut read));
                    if hr.is_err() {
                        return None;
                    }
                    if read == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..read as usize]);
                }
                (!out.is_empty()).then_some(out)
            });
            let _ = proxy.send_event(UserEvent::Captured(id, bytes));
            Ok(())
        }));
        view.webview()
            .CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG,
                &stream,
                &done,
            )
            .is_ok()
    }
}

/// Puts the view above its sibling views (for the address-bar suggestions popup).
#[cfg(windows)]
pub fn bring_to_front(view: &WebView) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    use wry::WebViewExtWindows;
    let mut hwnd = HWND::default();
    // SAFETY: Win32/COM calls on the UI thread; the window belongs to this view.
    unsafe {
        if view.controller().ParentWindow(&mut hwnd).is_ok() {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Checks every request the page makes (frames included) against the ad block lists and
/// answers blocked ones with an empty 403, so they never reach the network.
#[cfg(windows)]
fn install_blocker(
    view: &WebView,
    id: TabId,
    blocker: Rc<Blocker>,
    proxy: EventLoopProxy<UserEvent>,
) {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{WebResourceRequestedEventHandler, take_pwstr};
    use windows::core::{HSTRING, Interface, PWSTR, w};
    use wry::WebViewExtWindows;

    let webview = view.webview();
    let env = view.environment();
    // SAFETY: COM calls on the UI thread that owns these WebView2 objects; strings are
    // taken (and freed) by `take_pwstr`.
    unsafe {
        // Plain filters only see the main frame's requests; the _22 variant covers iframes.
        let added = match webview.cast::<ICoreWebView2_22>() {
            Ok(wv) => wv.AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            ),
            Err(_) => webview
                .AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL),
        };
        if let Err(e) = added {
            eprintln!("adblock: could not watch requests of {id}: {e}");
            return;
        }
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |sender, args| {
            let (Some(sender), Some(args)) = (sender, args) else {
                return Ok(());
            };
            let request = args.Request()?;
            let mut uri = PWSTR::null();
            request.Uri(&mut uri)?;
            let url = take_pwstr(uri);
            let mut source = PWSTR::null();
            sender.Source(&mut source)?;
            let page = take_pwstr(source);
            let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
            args.ResourceContext(&mut context)?;

            let kind = match context {
                // The page itself is never blocked; documents loaded into frames are.
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT if url == page => return Ok(()),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "subdocument",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
                | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH
                | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE => "xmlhttprequest",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
                _ => "other",
            };
            if blocker.should_block(&url, &page, kind) {
                let response =
                    env.CreateWebResourceResponse(None, 403, &HSTRING::from("Blocked"), w!(""))?;
                args.SetResponse(&response)?;
                blocker.count_blocked(id);
                #[cfg(debug_assertions)]
                eprintln!("adblock: blocked {kind} {url}");
                let _ = proxy.send_event(UserEvent::Blocked(id));
            }
            Ok(())
        }));
        let mut token = 0i64;
        if let Err(e) = webview.add_WebResourceRequested(&handler, &mut token) {
            eprintln!("adblock: could not watch requests of {id}: {e}");
        }
    }
}

/// Freezes a hidden view: no scripts, timers or rendering, and WebView2 trims its memory.
#[cfg(windows)]
pub fn suspend(view: &WebView) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use webview2_com::TrySuspendCompletedHandler;
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    if let Ok(wv) = view.webview().cast::<ICoreWebView2_3>() {
        let done = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
        // SAFETY: a valid COM interface used on the UI thread that owns it.
        let _ = unsafe { wv.TrySuspend(&done) };
    }
}

#[cfg(windows)]
pub fn resume(view: &WebView) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    if let Ok(wv) = view.webview().cast::<ICoreWebView2_3>() {
        // SAFETY: as in `suspend`.
        let _ = unsafe { wv.Resume() };
    }
}

#[cfg(windows)]
pub fn set_low_memory(view: &WebView, on: bool) {
    use wry::{MemoryUsageLevel, WebViewExtWindows};
    let _ = view.set_memory_usage_level(if on {
        MemoryUsageLevel::Low
    } else {
        MemoryUsageLevel::Normal
    });
}

#[cfg(windows)]
#[allow(dead_code)] // only used in release builds
pub fn message_box(title: &str, text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;
    // SAFETY: plain Win32 call with valid, NUL-terminated strings.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_ICONERROR,
        );
    }
}
