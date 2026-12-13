//! What the browser keeps on disk between runs: the open tabs (session) and browsing history.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Writes through a temporary file so a crash mid-write never leaves a half file behind.
fn write_atomic(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

// ----- session -----

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub favicon: Option<String>,
    /// The tab's back/forward list, kept across unloads and restarts.
    pub nav: NavStack,
    /// Scroll position of the current page, in CSS pixels.
    pub scroll: f64,
    /// Index into `Session::spaces`.
    pub space: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Session {
    pub tabs: Vec<SavedTab>,
    /// Index into `tabs`.
    pub active: usize,
    /// Names of the spaces, in order. Empty means just the default space.
    pub spaces: Vec<String>,
}

impl Session {
    pub fn load(path: &Path) -> Option<Session> {
        Self::from_json(&fs::read_to_string(path).ok()?)
    }

    fn from_json(text: &str) -> Option<Session> {
        let v: Value = serde_json::from_str(text).ok()?;
        let tabs: Vec<SavedTab> = v["tabs"]
            .as_array()?
            .iter()
            .filter_map(|t| {
                Some(SavedTab {
                    url: t["url"].as_str()?.to_string(),
                    title: t["title"].as_str().unwrap_or("").to_string(),
                    pinned: t["pinned"].as_bool().unwrap_or(false),
                    favicon: t["favicon"].as_str().map(String::from),
                    nav: NavStack::from_json(&t["nav"]),
                    scroll: t["scroll"].as_f64().unwrap_or(0.0),
                    space: t["space"].as_u64().unwrap_or(0) as usize,
                })
            })
            .filter(|t| !t.url.is_empty())
            .collect();
        let active = (v["active"].as_u64().unwrap_or(0) as usize).min(tabs.len().saturating_sub(1));
        let spaces: Vec<String> = v["spaces"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mut tabs = tabs;
        for t in &mut tabs {
            if t.space >= spaces.len().max(1) {
                t.space = 0;
            }
        }
        Some(Session {
            tabs,
            active,
            spaces,
        })
    }

    pub fn to_json(&self) -> String {
        let tabs: Vec<Value> = self
            .tabs
            .iter()
            .map(|t| {
                json!({
                    "url": t.url, "title": t.title, "pinned": t.pinned, "favicon": t.favicon,
                    "nav": t.nav.to_json(), "scroll": t.scroll, "space": t.space,
                })
            })
            .collect();
        json!({ "tabs": tabs, "active": self.active, "spaces": self.spaces }).to_string()
    }
}

// ----- per-tab back/forward list -----

const MAX_NAV: usize = 50;

/// A tab's back/forward list as seen from the URLs it visits. WebView2 can't save or
/// restore a view's history, so this mirror lets Back keep working after a tab was
/// unloaded or the browser restarted.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NavStack {
    entries: Vec<String>,
    pos: usize,
}

impl NavStack {
    /// Records that the tab is now showing `url`. Going to the previous or next entry
    /// counts as moving back or forward; anything else is a new page that drops the
    /// forward entries.
    pub fn visit(&mut self, url: &str) {
        if self.entries.is_empty() {
            self.entries.push(url.to_string());
            self.pos = 0;
        } else if self.entries[self.pos] == url {
        } else if self.pos > 0 && self.entries[self.pos - 1] == url {
            self.pos -= 1;
        } else if self.entries.get(self.pos + 1).is_some_and(|e| e == url) {
            self.pos += 1;
        } else {
            self.entries.truncate(self.pos + 1);
            self.entries.push(url.to_string());
            if self.entries.len() > MAX_NAV {
                self.entries.remove(0);
            }
            self.pos = self.entries.len() - 1;
        }
    }

    pub fn back_url(&self) -> Option<&str> {
        (self.pos > 0).then(|| self.entries[self.pos - 1].as_str())
    }

    pub fn forward_url(&self) -> Option<&str> {
        self.entries.get(self.pos + 1).map(String::as_str)
    }

    fn to_json(&self) -> Value {
        json!({ "entries": self.entries, "pos": self.pos })
    }

    fn from_json(v: &Value) -> NavStack {
        let entries: Vec<String> = v["entries"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let pos = (v["pos"].as_u64().unwrap_or(0) as usize).min(entries.len().saturating_sub(1));
        NavStack { entries, pos }
    }
}

/// Saves the session whenever it changes (cheap to call often).
pub struct SessionFile {
    path: Option<PathBuf>,
    last: String,
}

impl SessionFile {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            last: String::new(),
        }
    }

    pub fn load(&self) -> Option<Session> {
        Session::load(self.path.as_ref()?)
    }

    pub fn save(&mut self, session: &Session) {
        let text = session.to_json();
        if text != self.last {
            if let Some(p) = &self.path {
                write_atomic(p, &text);
            }
            self.last = text;
        }
    }
}

// ----- history -----

const MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    title: String,
    visits: u32,
    last_visit: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
}

pub struct History {
    entries: HashMap<String, Entry>,
    path: Option<PathBuf>,
    dirty: bool,
}

impl History {
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut entries = HashMap::new();
        let text = path.as_ref().and_then(|p| fs::read_to_string(p).ok());
        if let Some(Value::Array(rows)) = text.and_then(|t| serde_json::from_str(&t).ok()) {
            for r in rows {
                if let (Some(url), Some(title), Some(visits), Some(last)) =
                    (r[0].as_str(), r[1].as_str(), r[2].as_u64(), r[3].as_i64())
                {
                    entries.insert(
                        url.to_string(),
                        Entry {
                            title: title.to_string(),
                            visits: visits as u32,
                            last_visit: last,
                        },
                    );
                }
            }
        }
        Self {
            entries,
            path,
            dirty: false,
        }
    }

    /// Records a page visit. Only web pages are kept.
    pub fn visit(&mut self, url: &str) {
        self.visit_at(url, now());
    }

    fn visit_at(&mut self, url: &str, at: i64) {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return;
        }
        let e = self.entries.entry(url.to_string()).or_insert(Entry {
            title: String::new(),
            visits: 0,
            last_visit: at,
        });
        e.visits += 1;
        e.last_visit = at;
        self.dirty = true;
    }

    pub fn set_title(&mut self, url: &str, title: &str) {
        if let Some(e) = self.entries.get_mut(url)
            && e.title != title
        {
            e.title = title.to_string();
            self.dirty = true;
        }
    }

    /// Best history matches for address-bar input: every word must appear in the URL or
    /// title; ranked by how often and how recently the page was visited, with a big boost
    /// when the input is the start of the site's address.
    pub fn suggest(&self, input: &str, limit: usize) -> Vec<Suggestion> {
        self.suggest_at(input, limit, now())
    }

    fn suggest_at(&self, input: &str, limit: usize, now: i64) -> Vec<Suggestion> {
        let q = input.trim().to_lowercase();
        let words: Vec<&str> = q.split_whitespace().collect();
        if words.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(f64, &String, &Entry)> = self
            .entries
            .iter()
            .filter_map(|(url, e)| {
                let u = url.to_lowercase();
                let t = e.title.to_lowercase();
                if !words.iter().all(|w| u.contains(w) || t.contains(w)) {
                    return None;
                }
                let age_days = (now - e.last_visit).max(0) as f64 / 86_400.0;
                let mut score = f64::from(e.visits) / (1.0 + age_days / 7.0);
                let bare = u.split_once("://").map_or(u.as_str(), |(_, r)| r);
                let bare = bare.strip_prefix("www.").unwrap_or(bare);
                if bare.starts_with(&q) {
                    score *= 8.0;
                    // Prefer the site's front page over deep links when typing its name.
                    if bare.trim_end_matches('/').len() <= q.len() + 1
                        || !bare.trim_end_matches('/').contains('/')
                    {
                        score *= 2.0;
                    }
                }
                Some((score, url, e))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, url, e)| Suggestion {
                url: url.clone(),
                title: e.title.clone(),
            })
            .collect()
    }

    /// Most recent visits first; with a query, only entries whose URL or title contain it.
    pub fn list(&self, query: &str, limit: usize) -> Vec<(String, String, i64)> {
        let q = query.trim().to_lowercase();
        let mut rows: Vec<(String, String, i64)> = self
            .entries
            .iter()
            .filter(|(u, e)| {
                q.is_empty() || u.to_lowercase().contains(&q) || e.title.to_lowercase().contains(&q)
            })
            .map(|(u, e)| (u.clone(), e.title.clone(), e.last_visit))
            .collect();
        rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(limit);
        rows
    }

    pub fn remove(&mut self, url: &str) {
        if self.entries.remove(url).is_some() {
            self.dirty = true;
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.dirty = true;
    }

    /// Writes history to disk if it changed.
    pub fn save(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        if self.entries.len() > MAX_ENTRIES {
            let mut by_age: Vec<(i64, String)> = self
                .entries
                .iter()
                .map(|(u, e)| (e.last_visit, u.clone()))
                .collect();
            by_age.sort();
            for (_, url) in by_age.iter().take(self.entries.len() - MAX_ENTRIES) {
                self.entries.remove(url);
            }
        }
        if let Some(p) = &self.path {
            let rows: Vec<Value> = self
                .entries
                .iter()
                .map(|(u, e)| json!([u, e.title, e.visits, e.last_visit]))
                .collect();
            write_atomic(p, &Value::Array(rows).to_string());
        }
    }
}

// ----- settings -----

/// Search engines offered in settings: (key, name, query URL prefix).
pub const SEARCH_ENGINES: &[(&str, &str, &str)] = &[
    ("duckduckgo", "DuckDuckGo", "https://duckduckgo.com/?q="),
    ("google", "Google", "https://www.google.com/search?q="),
    ("bing", "Bing", "https://www.bing.com/search?q="),
    (
        "brave",
        "Brave Search",
        "https://search.brave.com/search?q=",
    ),
    (
        "startpage",
        "Startpage",
        "https://www.startpage.com/do/search?q=",
    ),
];

/// Memory profiles offered in settings: (key, name, description).
/// Choices for the memory limit setting, in MB (0 = no limit).
pub const MEMORY_LIMITS: &[u32] = &[0, 1024, 2048, 4096, 8192];

/// Linux unloads sooner: a frozen page there keeps nearly all its memory (see `memory_policy`).
#[cfg(target_os = "linux")]
const BALANCED_TEXT: &str = "Up to 5 tabs loaded; idle tabs unload after 10–30 minutes.";
#[cfg(not(target_os = "linux"))]
const BALANCED_TEXT: &str = "Up to 5 tabs loaded; idle tabs unload after an hour.";

pub const MEMORY_PROFILES: &[(&str, &str, &str)] = &[
    (
        "saver",
        "Memory saver",
        "Up to 3 tabs loaded; idle tabs unload after 20 minutes.",
    ),
    ("balanced", "Balanced", BALANCED_TEXT),
    (
        "performance",
        "Performance",
        "Up to 10 tabs loaded; idle tabs unload after 4 hours.",
    ),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub search: String,
    pub home: String,
    pub adblock: bool,
    pub memory: String,
    pub bookmarks_bar: bool,
    /// Cap on the memory of loaded tabs, in MB; 0 means no cap.
    pub memory_limit: u32,
    pub auto_update: bool,
    /// Linux: offer to install missing media codecs at startup (off after "Not now").
    pub media_check: bool,
    path: Option<PathBuf>,
}

impl Settings {
    pub fn load(path: Option<PathBuf>) -> Self {
        let v: Value = path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let pick = |key: &str, allowed: &[(&str, &str, &str)], default: &str| {
            v[key]
                .as_str()
                .filter(|s| allowed.iter().any(|(k, ..)| k == s))
                .unwrap_or(default)
                .to_string()
        };
        Self {
            search: pick("search", SEARCH_ENGINES, "duckduckgo"),
            home: v["home"]
                .as_str()
                .unwrap_or("https://duckduckgo.com/")
                .to_string(),
            adblock: v["adblock"].as_bool().unwrap_or(true),
            memory: pick("memory", MEMORY_PROFILES, "balanced"),
            bookmarks_bar: v["bookmarksBar"].as_bool().unwrap_or(true),
            memory_limit: v["memoryLimit"]
                .as_u64()
                .map(|m| m as u32)
                .filter(|m| MEMORY_LIMITS.contains(m))
                .unwrap_or(0),
            auto_update: v["autoUpdate"].as_bool().unwrap_or(true),
            media_check: v["mediaCheck"].as_bool().unwrap_or(true),
            path,
        }
    }

    pub fn save(&self) {
        if let Some(p) = &self.path {
            write_atomic(p, &self.to_json().to_string());
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "search": self.search, "home": self.home, "adblock": self.adblock,
            "memory": self.memory, "bookmarksBar": self.bookmarks_bar,
            "memoryLimit": self.memory_limit, "autoUpdate": self.auto_update,
            "mediaCheck": self.media_check,
        })
    }

    /// Sets one setting from the settings page. Returns false for unknown keys or values.
    pub fn set(&mut self, key: &str, value: &Value) -> bool {
        let valid = |list: &[(&str, &str, &str)], v: &str| list.iter().any(|(k, ..)| *k == v);
        match (key, value) {
            ("search", Value::String(s)) if valid(SEARCH_ENGINES, s) => self.search = s.clone(),
            ("memory", Value::String(s)) if valid(MEMORY_PROFILES, s) => self.memory = s.clone(),
            ("home", Value::String(s)) if !s.trim().is_empty() => self.home = s.trim().to_string(),
            ("adblock", Value::Bool(b)) => self.adblock = *b,
            ("bookmarksBar", Value::Bool(b)) => self.bookmarks_bar = *b,
            ("memoryLimit", Value::Number(n))
                if n.as_u64()
                    .is_some_and(|m| MEMORY_LIMITS.contains(&(m as u32))) =>
            {
                self.memory_limit = n.as_u64().unwrap_or(0) as u32;
            }
            ("autoUpdate", Value::Bool(b)) => self.auto_update = *b,
            ("mediaCheck", Value::Bool(b)) => self.media_check = *b,
            _ => return false,
        }
        self.save();
        true
    }

    pub fn search_prefix(&self) -> &'static str {
        SEARCH_ENGINES
            .iter()
            .find(|(k, ..)| *k == self.search)
            .map_or(SEARCH_ENGINES[0].2, |e| e.2)
    }
}

// ----- bookmarks -----

#[derive(Debug, Clone, PartialEq)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    pub favicon: Option<String>,
}

pub struct Bookmarks {
    pub items: Vec<Bookmark>,
    path: Option<PathBuf>,
}

impl Bookmarks {
    pub fn load(path: Option<PathBuf>) -> Self {
        let items = path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|b| {
                Some(Bookmark {
                    url: b["url"].as_str()?.to_string(),
                    title: b["title"].as_str().unwrap_or("").to_string(),
                    favicon: b["favicon"].as_str().map(String::from),
                })
            })
            .collect();
        Self { items, path }
    }

    pub fn contains(&self, url: &str) -> bool {
        self.items.iter().any(|b| b.url == url)
    }

    /// Adds the page, or removes it if it was already bookmarked. Returns whether it is now bookmarked.
    pub fn toggle(&mut self, url: &str, title: &str, favicon: Option<String>) -> bool {
        let added = if self.contains(url) {
            self.items.retain(|b| b.url != url);
            false
        } else {
            self.items.push(Bookmark {
                url: url.to_string(),
                title: title.to_string(),
                favicon,
            });
            true
        };
        self.save();
        added
    }

    pub fn remove(&mut self, url: &str) {
        self.items.retain(|b| b.url != url);
        self.save();
    }

    /// Keeps bookmark icons up to date as pages report theirs.
    pub fn set_favicon(&mut self, url: &str, favicon: &str) {
        let mut changed = false;
        for b in self.items.iter_mut().filter(|b| b.url == url) {
            if b.favicon.as_deref() != Some(favicon) {
                b.favicon = Some(favicon.to_string());
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    /// Bookmarks whose URL or title contain every word of the input.
    pub fn suggest(&self, input: &str, limit: usize) -> Vec<Suggestion> {
        let q = input.trim().to_lowercase();
        let words: Vec<&str> = q.split_whitespace().collect();
        if words.is_empty() {
            return Vec::new();
        }
        self.items
            .iter()
            .filter(|b| {
                let (u, t) = (b.url.to_lowercase(), b.title.to_lowercase());
                words.iter().all(|w| u.contains(w) || t.contains(w))
            })
            .take(limit)
            .map(|b| Suggestion {
                url: b.url.clone(),
                title: b.title.clone(),
            })
            .collect()
    }

    pub fn to_json(&self) -> Value {
        Value::Array(
            self.items
                .iter()
                .map(|b| json!({ "url": b.url, "title": b.title, "favicon": b.favicon }))
                .collect(),
        )
    }

    fn save(&self) {
        if let Some(p) = &self.path {
            write_atomic(p, &self.to_json().to_string());
        }
    }
}

// ----- downloads -----

#[derive(Debug, Clone, PartialEq)]
pub struct Download {
    /// Identifies the download within this run.
    pub key: u64,
    pub url: String,
    pub path: String,
    /// "progress", "paused", "done", "failed" or "cancelled".
    pub state: String,
    pub received: i64,
    /// -1 when the server didn't say.
    pub total: i64,
    pub started: i64,
}

/// The downloads list shown in the library panel (newest first), kept across runs.
pub struct Downloads {
    pub items: Vec<Download>,
    path: Option<PathBuf>,
}

impl Downloads {
    pub fn load(path: Option<PathBuf>) -> Self {
        let items = path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|d| {
                // Downloads of an earlier run can't continue: show them as failed.
                let state = match d["state"].as_str()? {
                    "progress" | "paused" => {
                        // On Linux the browser fetches downloads itself, into `<file>.part`.
                        #[cfg(target_os = "linux")]
                        if let Some(file) = d["path"].as_str().filter(|p| !p.is_empty()) {
                            let _ = fs::remove_file(format!("{file}.part"));
                        }
                        "failed"
                    }
                    s => s,
                };
                Some(Download {
                    key: 0,
                    url: d["url"].as_str()?.to_string(),
                    path: d["path"].as_str().unwrap_or("").to_string(),
                    state: state.to_string(),
                    received: d["received"].as_i64().unwrap_or(0),
                    total: d["total"].as_i64().unwrap_or(-1),
                    started: d["started"].as_i64().unwrap_or(0),
                })
            })
            .collect();
        Self { items, path }
    }

    /// Adds or updates a download of this run.
    pub fn update(&mut self, d: Download) {
        let finished = d.state != "progress";
        match self.items.iter_mut().find(|x| x.key == d.key && d.key != 0) {
            Some(x) => {
                let started = x.started;
                *x = Download { started, ..d };
            }
            None => self.items.insert(
                0,
                Download {
                    started: now(),
                    ..d
                },
            ),
        }
        self.items.truncate(200);
        // Progress ticks are frequent; the file is written when a download starts or ends.
        if finished || self.items.first().is_some_and(|x| x.received == 0) {
            self.save();
        }
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.items.len() {
            self.items.remove(index);
            self.save();
        }
    }

    /// Removes finished downloads from the list (not the files).
    pub fn clear_finished(&mut self) {
        self.items
            .retain(|d| d.state == "progress" || d.state == "paused");
        self.save();
    }

    pub fn active(&self) -> impl Iterator<Item = &Download> {
        self.items
            .iter()
            .filter(|d| d.state == "progress" || d.state == "paused")
    }

    pub fn to_json(&self) -> Value {
        Value::Array(
            self.items
                .iter()
                .map(|d| {
                    json!({
                        "key": d.key, "url": d.url, "path": d.path, "state": d.state,
                        "received": d.received, "total": d.total, "started": d.started,
                    })
                })
                .collect(),
        )
    }

    pub fn save(&self) {
        if let Some(p) = &self.path {
            write_atomic(p, &self.to_json().to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_round_trip() {
        let mut nav = NavStack::default();
        nav.visit("https://a.test/1");
        nav.visit("https://a.test/");
        let s = Session {
            tabs: vec![
                SavedTab {
                    url: "https://a.test/".into(),
                    title: "A".into(),
                    pinned: true,
                    favicon: Some("https://a.test/favicon.ico".into()),
                    nav,
                    scroll: 420.5,
                    space: 0,
                },
                SavedTab {
                    url: "https://b.test/".into(),
                    title: "B \"quoted\"".into(),
                    space: 1,
                    ..SavedTab::default()
                },
            ],
            active: 1,
            spaces: vec!["Home".into(), "Work".into()],
        };
        assert_eq!(Session::from_json(&s.to_json()), Some(s));
        // A tab pointing at a space that no longer exists falls back to the first one.
        let lost =
            Session::from_json(r#"{"tabs":[{"url":"https://a.test/","space":4}],"spaces":["A"]}"#);
        assert_eq!(lost.unwrap().tabs[0].space, 0);
        assert_eq!(Session::from_json("not json"), None);
        let clamped =
            Session::from_json(r#"{"tabs":[{"url":"https://a.test/"}],"active":9}"#).unwrap();
        assert_eq!(clamped.active, 0);
    }

    #[test]
    fn nav_stack_follows_back_forward_and_new_pages() {
        let mut n = NavStack::default();
        assert_eq!(n.back_url(), None);
        for u in ["a", "b", "c"] {
            n.visit(u);
        }
        assert_eq!((n.back_url(), n.forward_url()), (Some("b"), None));
        n.visit("b"); // back
        assert_eq!((n.back_url(), n.forward_url()), (Some("a"), Some("c")));
        n.visit("b"); // reload: no change
        assert_eq!((n.back_url(), n.forward_url()), (Some("a"), Some("c")));
        n.visit("c"); // forward
        assert_eq!((n.back_url(), n.forward_url()), (Some("b"), None));
        n.visit("b");
        n.visit("d"); // new page drops the forward entry "c"
        assert_eq!((n.back_url(), n.forward_url()), (Some("b"), None));
        n.visit("b");
        assert_eq!(n.forward_url(), Some("d"));
        let round = NavStack::from_json(&n.to_json());
        assert_eq!(round, n);
    }

    #[test]
    fn settings_validate_values() {
        let mut s = Settings::load(None);
        assert_eq!((s.search.as_str(), s.adblock), ("duckduckgo", true));
        assert!(s.set("search", &json!("google")));
        assert_eq!(s.search_prefix(), "https://www.google.com/search?q=");
        assert!(!s.set("search", &json!("evil")));
        assert!(!s.set("adblock", &json!("yes")));
        assert!(s.set("adblock", &json!(false)));
        assert!(!s.adblock);
        assert!(!s.set("unknown", &json!(1)));
    }

    #[test]
    fn bookmarks_toggle_and_suggest() {
        let mut b = Bookmarks::load(None);
        assert!(b.toggle("https://rust-lang.org/", "Rust Programming Language", None));
        assert!(b.contains("https://rust-lang.org/"));
        assert_eq!(b.suggest("rust lang", 5).len(), 1);
        assert!(b.suggest("python", 5).is_empty());
        assert!(!b.toggle("https://rust-lang.org/", "", None));
        assert!(b.items.is_empty());
    }

    #[test]
    fn history_list_and_remove() {
        let mut h = History::load(None);
        h.visit_at("https://a.test/", 10);
        h.visit_at("https://b.test/", 20);
        h.set_title("https://a.test/", "Alpha");
        let all: Vec<String> = h.list("", 10).into_iter().map(|r| r.0).collect();
        assert_eq!(all, vec!["https://b.test/", "https://a.test/"]);
        assert_eq!(h.list("alpha", 10).len(), 1);
        h.remove("https://a.test/");
        assert_eq!(h.list("", 10).len(), 1);
        h.clear();
        assert!(h.list("", 10).is_empty());
    }

    #[test]
    fn history_suggestions_rank_by_site_prefix_and_frecency() {
        let mut h = History::load(None);
        let day = 86_400;
        h.visit_at("https://www.github.com/", 0);
        h.visit_at("https://news.test/github-story", 0);
        for _ in 0..5 {
            h.visit_at("https://news.test/github-story", 0);
        }
        h.visit_at("about:blank", 0);
        h.set_title("https://www.github.com/", "GitHub");
        let s = h.suggest_at("git", 5, day);
        assert_eq!(s[0].url, "https://www.github.com/");
        assert_eq!(s[0].title, "GitHub");
        assert_eq!(s.len(), 2);
        assert!(h.suggest_at("", 5, day).is_empty());
        assert!(h.suggest_at("nothing-matches", 5, day).is_empty());
        // Every word has to match.
        assert_eq!(h.suggest_at("news story", 5, day).len(), 1);
    }
}
