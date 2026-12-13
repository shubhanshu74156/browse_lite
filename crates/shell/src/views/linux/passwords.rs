//! Saved passwords, for Linux, where WebKitGTK has none (WebView2 saves them on Windows).
//! A script in each page's top frame (`passwords.js`, in a script world of its own) reports
//! submitted logins and asks for saved ones. The browser asks before saving, keeps them in
//! the desktop keyring (`keyring.rs`), and fills them only on the exact site (scheme, host
//! and port) they were saved on. Private windows neither save nor fill.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gtk::prelude::*;
use gtk::{gio, glib};
use webkit2gtk::{UserContentManagerExt, WebViewExt};

use lite_browser_core::TabId;
use tao::event_loop::EventLoopProxy;

use super::keyring::{self, Account};
use crate::UserEvent;

const SCRIPT: &str = include_str!("passwords.js");
const WORLD: &str = "browse-lite-passwords";
const HANDLER: &str = "blPasswords";

thread_local! {
    /// Sites being looked up in the keyring before a "save password?" question.
    static ASKING: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Questions shown in the toolbar, by id: what to store if the answer is yes.
    static PENDING: RefCell<Vec<(u64, Pending)>> = const { RefCell::new(Vec::new()) };
    static NEXT_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
    /// The username last entered on each site in each view, for sites that ask for it
    /// on one page and for the password on the next.
    static USERS: RefCell<HashMap<(usize, String), String>> = RefCell::new(HashMap::new());
}

struct Pending {
    site: String,
    host: String,
    accounts: Vec<Account>,
}

/// Offers saving and filling passwords in a (non-private) page view of tab `tab`. The
/// "save password?" question goes to the toolbar (`UserEvent::SavePassword`), which
/// answers through `answer`: a dialog could open behind the window on Wayland, and would
/// block the browser while open.
pub fn track(webview: &webkit2gtk::WebView, tab: TabId, proxy: EventLoopProxy<UserEvent>) {
    if !keyring::available() {
        return;
    }
    let Some(manager) = webview.user_content_manager() else {
        return;
    };
    if !manager.register_script_message_handler_in_world(HANDLER, WORLD) {
        return;
    }
    manager.add_script(&webkit2gtk::UserScript::for_world(
        SCRIPT,
        webkit2gtk::UserContentInjectedFrames::TopFrame,
        webkit2gtk::UserScriptInjectionTime::End,
        WORLD,
        &[],
        &[],
    ));
    let key = webview.as_ptr() as usize;
    webview.connect_destroy(move |_| {
        USERS.with(|u| u.borrow_mut().retain(|(k, _), _| *k != key));
    });
    let weak = webview.downgrade();
    manager.connect_script_message_received(Some(HANDLER), move |_, result| {
        let (Some(view), Some(value)) = (weak.upgrade(), result.js_value()) else {
            return;
        };
        use javascriptcore::ValueExt;
        on_message(&view, &value.to_str(), tab, &proxy);
    });
}

/// The site of a page address: `scheme://host[:port]`, for http(s) only.
fn origin(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    // Never "user:pass@" in what is stored.
    let authority = authority.rsplit('@').next()?.to_ascii_lowercase();
    if authority.is_empty() {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        // A port is digits after the last colon (an IPv6 address's last part isn't).
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => &authority,
    }
    .to_string();
    Some((format!("{scheme}://{authority}"), host))
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn on_message(
    view: &webkit2gtk::WebView,
    text: &str,
    tab: TabId,
    proxy: &EventLoopProxy<UserEvent>,
) {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    // The site the script ran on (it says, as the tab may have moved on since: logins
    // often redirect), which is the tab's top frame.
    let page = msg["o"]
        .as_str()
        .map(String::from)
        .or_else(|| view.uri().map(|u| u.to_string()));
    let Some((origin, host)) = page.as_deref().and_then(origin) else {
        return;
    };
    let key = (view.as_ptr() as usize, origin.clone());
    match msg["t"].as_str() {
        Some("want") => offer(view, origin),
        Some("user") => {
            if let Some(u) = msg["u"].as_str().map(str::trim).filter(|u| !u.is_empty()) {
                USERS.with(|users| users.borrow_mut().insert(key, u.to_string()));
            }
        }
        Some("submit") => {
            let mut username = msg["u"].as_str().unwrap_or("").trim().to_string();
            if username.is_empty() {
                username = USERS
                    .with(|u| u.borrow().get(&key).cloned())
                    .unwrap_or_default();
            }
            let password = msg["p"].as_str().unwrap_or("").to_string();
            #[cfg(debug_assertions)]
            eprintln!(
                "passwords: sign-in seen on {origin} (username: {})",
                !username.is_empty()
            );
            if !password.is_empty() && ASKING.with(|a| a.borrow_mut().insert(origin.clone())) {
                save(tab, proxy.clone(), origin, host, username, password);
            }
        }
        _ => {}
    }
}

/// Sends the page the accounts saved for its site, if it is still on that site.
fn offer(view: &webkit2gtk::WebView, site: String) {
    let weak = view.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let o = site.clone();
        let Ok(Ok(accounts)) = gio::spawn_blocking(move || keyring::lookup(&o)).await else {
            return;
        };
        let Some(view) = weak.upgrade() else { return };
        let still_there = view
            .uri()
            .and_then(|u| origin(u.as_str()))
            .is_some_and(|(o, _)| o == site);
        if accounts.is_empty() || !still_there {
            return;
        }
        let list: Vec<_> = accounts
            .iter()
            .map(|a| serde_json::json!({ "u": a.username, "p": a.password }))
            .collect();
        let script = format!(
            "window.__blFill && __blFill({})",
            serde_json::Value::from(list)
        );
        view.evaluate_javascript(
            &script,
            Some(WORLD),
            None,
            None::<&gio::Cancellable>,
            |_| {},
        );
    });
}

/// What saving `username`/`password` means for the accounts already saved: None when
/// nothing changes, else the question to ask and the accounts to store.
fn plan(
    mut accounts: Vec<Account>,
    username: &str,
    password: &str,
    host: &str,
) -> Option<(String, Vec<Account>)> {
    let existing = accounts.iter().position(|a| a.username == username);
    if existing.is_some_and(|i| accounts[i].password == password) {
        return None;
    }
    let who = if username.is_empty() {
        String::new()
    } else {
        format!(" for \u{201c}{username}\u{201d}")
    };
    let question = match existing {
        Some(_) => format!("Update the saved password{who} on {host}?"),
        None => format!("Save the password{who} on {host}?"),
    };
    if let Some(i) = existing {
        accounts.remove(i);
    }
    accounts.insert(
        0,
        Account {
            username: username.to_string(),
            password: password.to_string(),
            used: now(),
        },
    );
    Some((question, accounts))
}

/// Looks up what is saved for the site, then asks in the toolbar if anything changes.
fn save(
    tab: TabId,
    proxy: EventLoopProxy<UserEvent>,
    site: String,
    host: String,
    username: String,
    password: String,
) {
    glib::MainContext::default().spawn_local(async move {
        let o = site.clone();
        let saved = gio::spawn_blocking(move || keyring::lookup(&o)).await;
        ASKING.with(|a| a.borrow_mut().remove(&site));
        let plan = match saved {
            Ok(Ok(accounts)) => plan(accounts, &username, &password, &host),
            // The keyring is locked and stayed so, or isn't there: nothing to offer.
            Ok(Err(e)) => {
                eprintln!("passwords: the keyring is not available: {e}");
                None
            }
            Err(_) => None,
        };
        let Some((question, accounts)) = plan else {
            return;
        };
        let id = NEXT_ID.with(|n| n.replace(n.get() + 1));
        PENDING.with(|p| {
            let mut p = p.borrow_mut();
            // One question per site; a few at most (unanswered ones are dropped).
            p.retain(|(_, q)| q.site != site);
            p.push((
                id,
                Pending {
                    site,
                    host,
                    accounts,
                },
            ));
            let extra = p.len().saturating_sub(8);
            p.drain(..extra);
        });
        let _ = proxy.send_event(UserEvent::SavePassword(tab, id, question));
    });
}

/// The toolbar's answer to question `id`.
pub fn answer(id: u64, save: bool) {
    let pending = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let i = p.iter().position(|(k, _)| *k == id)?;
        Some(p.remove(i).1)
    });
    let Some(Pending {
        site,
        host,
        accounts,
    }) = pending.filter(|_| save)
    else {
        return;
    };
    glib::MainContext::default().spawn_local(async move {
        let result = gio::spawn_blocking(move || keyring::store(&site, &host, &accounts)).await;
        if let Ok(Err(e)) = result {
            crate::system::message(&format!("The password could not be saved: {e}"), false);
        }
    });
}

/// Deletes every saved password (clearing browsing data, or uninstalling with it).
pub fn forget_all() {
    if keyring::available()
        && let Err(e) = keyring::clear(None)
    {
        eprintln!("passwords: could not clear the keyring: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_are_scheme_host_and_port() {
        let o = |u: &str| origin(u).map(|(o, _)| o);
        assert_eq!(
            o("https://Example.com/login?x=1").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            o("http://a.test:8080/").as_deref(),
            Some("http://a.test:8080")
        );
        assert_eq!(
            o("https://user:pw@a.test/").as_deref(),
            Some("https://a.test")
        );
        assert_eq!(origin("https://a.test:8443/x").unwrap().1, "a.test");
        assert_eq!(origin("https://[::1]:8443/").unwrap().1, "[::1]");
        assert_eq!(o("file:///etc/passwd"), None);
        assert_eq!(o("about:blank"), None);
    }

    #[test]
    fn saving_asks_only_about_changes() {
        let acc = |u: &str, p: &str| Account {
            username: u.into(),
            password: p.into(),
            used: 1,
        };
        let saved = vec![acc("ann", "a1"), acc("bob", "b1")];
        assert!(plan(saved.clone(), "ann", "a1", "x.test").is_none());
        let (q, list) = plan(saved.clone(), "bob", "b2", "x.test").unwrap();
        assert!(q.starts_with("Update the saved password for \u{201c}bob\u{201d} on x.test?"));
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[0].username.as_str(), list[0].password.as_str()),
            ("bob", "b2")
        );
        let (q, list) = plan(saved, "cy", "c1", "x.test").unwrap();
        assert!(q.starts_with("Save the password for"));
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].username, "cy");
    }
}
