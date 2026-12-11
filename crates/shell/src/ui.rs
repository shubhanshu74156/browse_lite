//! The browser's own pages (toolbar, suggestions, library panel, new-tab page), each a
//! web view of its own so it can overlap the page.
//!
//! Every web view costs a WebView2 page process (30–60 MB). The toolbar is always shown,
//! but the others are hidden most of the time, so they are only loaded while in use:
//! created when first needed and closed once they have been hidden for a while.

use std::time::{Duration, Instant};

use tao::event_loop::EventLoopProxy;
use tao::window::Window;
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::UserEvent;
use crate::views;

/// How long a hidden page is kept loaded, so that reopening it soon after is instant.
const KEEP_HIDDEN: Duration = Duration::from_secs(120);

/// Builds a web view showing `html`, whose messages arrive as `wrap(json)`.
pub fn build(
    context: &mut WebContext,
    window: &Window,
    proxy: &EventLoopProxy<UserEvent>,
    html: &str,
    visible: bool,
    wrap: fn(String) -> UserEvent,
) -> Result<WebView, String> {
    let p = proxy.clone();
    WebViewBuilder::new_with_web_context(context)
        .with_html(html)
        .with_visible(visible)
        .with_focused(false)
        .with_ipc_handler(move |req| {
            let _ = p.send_event(wrap(req.body().clone()));
        })
        .build_as_child(window)
        .map_err(|e| {
            format!("could not start WebView2: {e}\n\nInstall the WebView2 Runtime from https://go.microsoft.com/fwlink/p/?LinkId=2124703")
        })
}

/// A page that is loaded on demand. Its page sends `{"t":"ready"}` once its script runs;
/// until then scripts sent to it are queued, and it is not shown (a page still loading
/// would flash white).
pub struct OnDemand {
    html: &'static str,
    wrap: fn(String) -> UserEvent,
    crashed: fn() -> UserEvent,
    view: Option<WebView>,
    ready: bool,
    queued: Vec<String>,
    visible: bool,
    hidden_since: Option<Instant>,
}

impl OnDemand {
    pub fn new(
        html: &'static str,
        wrap: fn(String) -> UserEvent,
        crashed: fn() -> UserEvent,
    ) -> Self {
        OnDemand {
            html,
            wrap,
            crashed,
            view: None,
            ready: false,
            queued: Vec::new(),
            visible: false,
            hidden_since: None,
        }
    }

    /// Creates the view if it isn't loaded. It stays hidden until shown.
    pub fn load(
        &mut self,
        context: &mut WebContext,
        window: &Window,
        proxy: &EventLoopProxy<UserEvent>,
    ) {
        if self.view.is_some() {
            return;
        }
        match build(context, window, proxy, self.html, false, self.wrap) {
            Ok(view) => {
                views::on_crash(&view, proxy.clone(), self.crashed);
                self.view = Some(view);
                self.ready = false;
                self.visible = false;
                self.hidden_since = Some(Instant::now());
            }
            Err(e) => eprintln!("{e}"),
        }
    }

    /// Whether the page has loaded and can be shown.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The page reported that it has loaded: runs the scripts sent before that.
    pub fn set_ready(&mut self) {
        self.ready = true;
        if let Some(v) = &self.view {
            for js in self.queued.drain(..) {
                let _ = v.evaluate_script(&js);
            }
        }
    }

    /// Runs `js` in the page now, or once it has loaded. Nothing happens when the page
    /// isn't loaded at all (it gets its state again when it is next loaded).
    pub fn eval(&mut self, js: &str) {
        match &self.view {
            Some(v) if self.ready => {
                let _ = v.evaluate_script(js);
            }
            Some(_) => self.queued.push(js.to_string()),
            None => {}
        }
    }

    pub fn set_bounds(&self, bounds: Rect) {
        if let Some(v) = &self.view {
            let _ = v.set_bounds(bounds);
        }
    }

    /// Shows the page above the other views, once it has loaded.
    pub fn show(&mut self) {
        if let Some(v) = self.view.as_ref().filter(|_| self.ready) {
            views::bring_to_front(v);
            if !self.visible {
                let _ = v.set_visible(true);
                self.visible = true;
            }
            self.hidden_since = None;
        }
    }

    pub fn hide(&mut self) {
        if let Some(v) = &self.view
            && self.visible
        {
            let _ = v.set_visible(false);
            self.visible = false;
            self.hidden_since = Some(Instant::now());
        }
    }

    pub fn is_shown(&self) -> bool {
        self.visible
    }

    /// Puts the view back on top of the other views, if it is shown.
    pub fn raise(&self) {
        if let Some(v) = self.view.as_ref().filter(|_| self.visible) {
            views::bring_to_front(v);
        }
    }

    pub fn focus(&self) {
        if let Some(v) = &self.view {
            let _ = v.focus();
        }
    }

    /// Closes the view (and its page process) if it has been hidden long enough.
    /// Returns true if it was closed.
    pub fn release_if_idle(&mut self) -> bool {
        let idle = self
            .hidden_since
            .is_some_and(|t| t.elapsed() >= KEEP_HIDDEN);
        if self.view.is_some() && !self.visible && idle {
            self.unload();
            return true;
        }
        false
    }

    /// Closes the view now (after a crash, say); it is created again when next needed.
    pub fn unload(&mut self) {
        self.view = None;
        self.ready = false;
        self.queued.clear();
        self.visible = false;
        self.hidden_since = None;
    }

    pub fn is_loaded(&self) -> bool {
        self.view.is_some()
    }
}
