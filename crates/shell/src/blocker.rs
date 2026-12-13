//! Built-in ad and tracker blocking with Brave's `adblock` engine and EasyList/EasyPrivacy.
//!
//! Network requests are checked before they leave (see `views::install_blocker`), and
//! leftover ad boxes are hidden with the lists' cosmetic (CSS) rules. The compiled engine
//! is cached on disk so startup is instant; lists are re-downloaded in the background
//! when the cache is older than [`REFRESH_AFTER`].
//!
//! WebKitGTK (Linux) checks requests in its own network process, so there the lists'
//! network rules are also converted to WebKit content-blocker rules
//! ([`CONTENT_RULES`]), which WebKit compiles and applies itself.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use adblock::Engine;
use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;
use lite_browser_core::TabId;
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

const LISTS: &[&str] = &[
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
];
const REFRESH_AFTER: Duration = Duration::from_secs(4 * 24 * 60 * 60);
/// The lists' network rules in WebKit's content-blocker format (Linux), in the cache folder.
#[cfg(target_os = "linux")]
const CONTENT_RULES: &str = "content-rules.json";

pub struct Blocker {
    engine: RefCell<Option<Engine>>,
    /// Sites (hostnames) the user turned blocking off for.
    allowlist: RefCell<HashSet<String>>,
    /// Requests blocked per tab since its current page started loading.
    blocked: RefCell<HashMap<TabId, u32>>,
    dir: Option<PathBuf>,
    /// The global on/off switch from settings.
    enabled: Cell<bool>,
}

impl Blocker {
    /// Loads the cached engine and allowlist. Call [`refresh_in_background`](Self::refresh_in_background) next.
    pub fn load(dir: Option<PathBuf>) -> Self {
        let engine = dir
            .as_ref()
            .and_then(|d| fs::read(d.join("engine.dat")).ok())
            .and_then(|bytes| deserialize(&bytes));
        let allowlist = dir
            .as_ref()
            .and_then(|d| fs::read_to_string(d.join("allowlist.txt")).ok())
            .map(|s| {
                s.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            engine: RefCell::new(engine),
            allowlist: RefCell::new(allowlist),
            blocked: RefCell::new(HashMap::new()),
            dir,
            enabled: Cell::new(true),
        }
    }

    /// Downloads and compiles the filter lists on another thread if the cache is missing or
    /// old. The result arrives as `UserEvent::FiltersReady`.
    pub fn refresh_in_background(&self, proxy: EventLoopProxy<UserEvent>) {
        let cache = self.dir.as_ref().map(|d| d.join("engine.dat"));
        let fresh = cache
            .as_ref()
            .and_then(|p| fs::metadata(p).ok()?.modified().ok())
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < REFRESH_AFTER);
        #[cfg(target_os = "linux")]
        let fresh = fresh && self.content_rules_file().is_some_and(|f| f.is_file());
        if fresh && self.engine.borrow().is_some() {
            return;
        }
        #[cfg(target_os = "linux")]
        let rules_file = self.content_rules_file();
        std::thread::spawn(move || {
            let lists = match download_lists() {
                Ok(lists) => lists,
                Err(e) => {
                    eprintln!("adblock: could not update filter lists: {e}");
                    return;
                }
            };
            #[cfg(target_os = "linux")]
            if let Some(file) = rules_file {
                match content_rules(&lists) {
                    Ok(json) => {
                        if let Err(e) = write_atomically(&file, json.as_bytes()) {
                            eprintln!("adblock: could not save {}: {e}", file.display());
                        }
                    }
                    Err(e) => eprintln!("adblock: could not convert the lists for WebKit: {e}"),
                }
            }
            let bytes = compile(lists);
            if let Some(p) = cache {
                let _ = fs::create_dir_all(p.parent().expect("file in a dir"));
                let _ = fs::write(p, &bytes);
            }
            let _ = proxy.send_event(UserEvent::FiltersReady(bytes));
        });
    }

    /// The cache folder (where WebKit keeps its compiled rules too).
    #[cfg(target_os = "linux")]
    pub fn dir(&self) -> Option<&std::path::Path> {
        self.dir.as_deref()
    }

    /// The lists' network rules for WebKit, once downloaded (see [`CONTENT_RULES`]).
    #[cfg(target_os = "linux")]
    pub fn content_rules_file(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(CONTENT_RULES))
    }

    /// The sites the ad blocker is off for, sorted.
    #[cfg(target_os = "linux")]
    pub fn allowlist(&self) -> Vec<String> {
        let mut hosts: Vec<String> = self.allowlist.borrow().iter().cloned().collect();
        hosts.sort();
        hosts
    }

    /// Whether pages at `page_url` get ads blocked: blocking is on and the site is not
    /// on the allowlist.
    pub fn blocks(&self, page_url: &str) -> bool {
        self.enabled.get() && !self.is_allowed(page_url)
    }

    /// Installs a freshly compiled engine (from [`refresh_in_background`](Self::refresh_in_background)).
    pub fn install(&self, bytes: &[u8]) {
        if let Some(engine) = deserialize(bytes) {
            *self.engine.borrow_mut() = Some(engine);
        }
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.set(on);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.get()
    }

    pub fn is_ready(&self) -> bool {
        self.engine.borrow().is_some()
    }

    // Network-level blocking runs on Windows only (see views::install_blocker).
    #[cfg_attr(not(windows), allow(dead_code))]
    /// Whether a page's subresource request should be blocked.
    /// `kind` is an adblock request type such as "script", "image" or "subdocument".
    pub fn should_block(&self, url: &str, page_url: &str, kind: &str) -> bool {
        if !url.starts_with("http") || !self.blocks(page_url) {
            return false;
        }
        let engine = self.engine.borrow();
        let Some(engine) = engine.as_ref() else {
            return false;
        };
        Request::new(url, page_url, kind, "GET")
            .is_ok_and(|req| engine.check_network_request(&req).should_block())
    }

    /// CSS that hides ad elements on `page_url`, given class names and ids found in the page.
    /// `first` adds the rules written for this site, which a page needs only once.
    /// Empty when there is nothing to hide.
    pub fn hiding_css(
        &self,
        page_url: &str,
        classes: &[String],
        ids: &[String],
        first: bool,
    ) -> String {
        if !self.enabled.get() || self.is_allowed(page_url) {
            return String::new();
        }
        let engine = self.engine.borrow();
        let Some(engine) = engine.as_ref() else {
            return String::new();
        };
        let res = engine.url_cosmetic_resources(page_url);
        let mut selectors: Vec<String> = if first {
            res.hide_selectors.into_iter().collect()
        } else {
            Vec::new()
        };
        if !res.generichide {
            selectors.extend(engine.hidden_class_id_selectors(classes, ids, &res.exceptions));
        }
        // One rule per selector: a selector the browser can't parse then drops only itself.
        selectors
            .iter()
            .map(|s| format!("{s}{{display:none!important}}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    // Network-level blocking runs on Windows only (see views::install_blocker).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn count_blocked(&self, tab: TabId) {
        *self.blocked.borrow_mut().entry(tab).or_default() += 1;
    }

    pub fn reset_count(&self, tab: TabId) {
        self.blocked.borrow_mut().remove(&tab);
    }

    pub fn blocked_count(&self, tab: TabId) -> u32 {
        self.blocked.borrow().get(&tab).copied().unwrap_or(0)
    }

    /// Whether blocking is turned off for this page's site (or a parent domain).
    pub fn is_allowed(&self, page_url: &str) -> bool {
        host_of(page_url).is_some_and(|host| covers(&self.allowlist.borrow(), &host))
    }

    /// Turns blocking off for the page's site, or back on. Returns the new "blocking on" state.
    pub fn toggle_site(&self, page_url: &str) -> bool {
        let Some(host) = host_of(page_url) else {
            return true;
        };
        let now_on = {
            let mut list = self.allowlist.borrow_mut();
            if covers(&list, &host) {
                // Remove the host and any parent entry that covered it.
                list.retain(|h| !is_same_or_parent(h, &host));
                true
            } else {
                list.insert(host);
                false
            }
        };
        self.save_allowlist();
        now_on
    }

    fn save_allowlist(&self) {
        if let Some(dir) = &self.dir {
            let mut hosts: Vec<_> = self.allowlist.borrow().iter().cloned().collect();
            hosts.sort();
            let _ = fs::create_dir_all(dir);
            let _ = fs::write(dir.join("allowlist.txt"), hosts.join("\n"));
        }
    }
}

/// Whether an allowlist entry is the host itself or one of its parent domains.
fn covers(list: &HashSet<String>, host: &str) -> bool {
    list.iter().any(|h| is_same_or_parent(h, host))
}

fn is_same_or_parent(entry: &str, host: &str) -> bool {
    host == entry || host.strip_suffix(entry).is_some_and(|p| p.ends_with('.'))
}

fn deserialize(bytes: &[u8]) -> Option<Engine> {
    let mut engine = Engine::default();
    engine.deserialize(bytes).ok()?;
    Some(engine)
}

fn download_lists() -> Result<Vec<String>, String> {
    LISTS
        .iter()
        .map(|url| {
            ureq::get(*url)
                .call()
                .map_err(|e| format!("{url}: {e}"))?
                .body_mut()
                .with_config()
                .limit(32 * 1024 * 1024)
                .read_to_string()
                .map_err(|e| format!("{url}: {e}"))
        })
        .collect()
}

fn compile(lists: Vec<String>) -> Vec<u8> {
    let mut set = FilterSet::new(false);
    for text in lists {
        set.add_filter_list(text, ParseOptions::default());
    }
    Engine::new_with_filter_set(set).serialize()
}

/// The lists' network rules as WebKit content-blocker JSON. Element hiding is left out:
/// the page script asks the engine for it, as on Windows (see `hiding_css`).
#[cfg(target_os = "linux")]
fn content_rules(lists: &[String]) -> Result<String, String> {
    use adblock::content_blocking::CbType;
    // The converter needs the rules' original text, which only a debug set keeps.
    let mut set = FilterSet::new(true);
    for text in lists {
        set.add_filter_list(text.clone(), ParseOptions::default());
    }
    let (rules, _) = set
        .into_content_blocking()
        .map_err(|()| "the filter set kept no rule text")?;
    let rules: Vec<_> = rules
        .into_iter()
        .filter(|r| matches!(r.action.typ, CbType::Block | CbType::IgnorePreviousRules))
        .collect();
    serde_json::to_string(&rules).map_err(|e| e.to_string())
}

/// Writes aside and renames, so a reader never sees half a file.
#[cfg(target_os = "linux")]
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().expect("file in a dir");
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".tmp-{}", std::process::id()));
    fs::write(&tmp, bytes)
        .and_then(|()| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

/// Lower-case hostname of an http(s) URL.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => host.split(':').next()?,
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn lists_convert_to_webkit_rules_without_element_hiding() {
        let list = "||ads.example^\n@@||ads.example/ok.js\n##.banner\n".to_string();
        let json = content_rules(&[list]).unwrap();
        let rules: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        let types: Vec<&str> = rules
            .iter()
            .map(|r| r["action"]["type"].as_str().unwrap())
            .collect();
        assert!(types.contains(&"block"));
        assert!(types.contains(&"ignore-previous-rules"));
        assert!(!types.contains(&"css-display-none"));
        // Exceptions come after the rules they undo.
        let block = types.iter().position(|t| *t == "block").unwrap();
        assert!(
            types
                .iter()
                .rposition(|t| *t == "ignore-previous-rules")
                .unwrap()
                > block
        );
    }

    fn blocker_with(rules: &str) -> Blocker {
        let mut set = FilterSet::new(false);
        set.add_filter_list(rules.to_string(), ParseOptions::default());
        let bytes = Engine::new_with_filter_set(set).serialize();
        let b = Blocker::load(None);
        b.install(&bytes);
        b
    }

    #[test]
    fn blocks_listed_requests_only() {
        let b = blocker_with("||ads.example^\n");
        assert!(b.should_block(
            "https://ads.example/banner.js",
            "https://news.test/",
            "script"
        ));
        assert!(!b.should_block(
            "https://cdn.news.test/app.js",
            "https://news.test/",
            "script"
        ));
        assert!(!b.should_block("data:image/png;base64,xx", "https://news.test/", "image"));
    }

    #[test]
    fn allowlisted_site_is_not_filtered() {
        let b = blocker_with("||ads.example^\nnews.test##.ad-box\n");
        assert!(
            !b.hiding_css("https://news.test/", &[], &[], true)
                .is_empty()
        );
        assert!(!b.toggle_site("https://www.news.test/a"));
        assert!(b.is_allowed("https://www.news.test/b"));
        assert!(!b.should_block(
            "https://ads.example/x.js",
            "https://www.news.test/",
            "script"
        ));
        assert!(b.toggle_site("https://www.news.test/a"));
        assert!(b.should_block(
            "https://ads.example/x.js",
            "https://www.news.test/",
            "script"
        ));
    }

    #[test]
    fn hides_cosmetic_matches() {
        let b = blocker_with("##.sponsored\nnews.test##.ad-box\n");
        let css = b.hiding_css("https://news.test/", &["sponsored".into()], &[], true);
        assert!(css.contains(".ad-box{display:none!important}"));
        assert!(css.contains(".sponsored{display:none!important}"));
        assert!(
            b.hiding_css("https://other.test/", &[], &[], true)
                .is_empty()
        );
    }

    #[test]
    fn hosts() {
        assert_eq!(
            host_of("https://Www.Example.com:8080/a?b").as_deref(),
            Some("www.example.com")
        );
        assert_eq!(
            host_of("http://user@host.test/").as_deref(),
            Some("host.test")
        );
        assert_eq!(host_of("about:blank"), None);
    }
}
