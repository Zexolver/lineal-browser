//! Ad and tracker blocking with Brave's `adblock` engine and the uBlock Origin / EasyList filter lists.
//!
//! Lists live as plain `*.txt` files in `<data root>/filters/` (shared by all profiles: they are
//! public lists, not personal data). Drop your own `*.txt` list in there and it is loaded too.
//! The built-in lists are downloaded in the background when missing or older than a few days.
//! Only network rules are loaded: they stop a request before it is made, which is what saves time.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use adblock::Engine;
use adblock::lists::{FilterSet, ParseOptions, RuleTypes};
use adblock::request::Request as BlockRequest;
use tokio::sync::watch;
use url::Url;

/// (file name in the filters folder, where to download it from)
pub const LISTS: &[(&str, &str)] = &[
    ("ublock-filters.txt", "https://ublockorigin.github.io/uAssets/filters/filters.txt"),
    ("ublock-privacy.txt", "https://ublockorigin.github.io/uAssets/filters/privacy.txt"),
    ("ublock-unbreak.txt", "https://ublockorigin.github.io/uAssets/filters/unbreak.txt"),
    ("ublock-badware.txt", "https://ublockorigin.github.io/uAssets/filters/badware.txt"),
    ("ublock-quick-fixes.txt", "https://ublockorigin.github.io/uAssets/filters/quick-fixes.txt"),
    ("easylist.txt", "https://easylist.to/easylist/easylist.txt"),
    ("easyprivacy.txt", "https://easylist.to/easylist/easyprivacy.txt"),
];

/// Lists older than this are downloaded again.
pub const MAX_AGE: Duration = Duration::from_secs(3 * 24 * 3600);

pub fn filters_dir() -> Option<PathBuf> {
    crate::profile::data_root().map(|r| r.join("filters"))
}

pub struct Blocker {
    engine: RwLock<Option<Arc<Engine>>>,
    ready: watch::Sender<bool>,
    blocked: AtomicUsize,
}

impl Blocker {
    /// Never blocks anything (`--no-blocking`, private tests).
    pub fn disabled() -> Blocker {
        Blocker { engine: RwLock::new(None), ready: watch::channel(true).0, blocked: AtomicUsize::new(0) }
    }

    /// Not loaded yet: subresource fetches wait (in the background) until [`Blocker::load_from`] ran.
    pub fn loading() -> Blocker {
        Blocker { engine: RwLock::new(None), ready: watch::channel(false).0, blocked: AtomicUsize::new(0) }
    }

    /// Builds the engine from every `*.txt` in `dir` (CPU heavy: call from a blocking thread) and
    /// swaps it in. Returns how many lists were read. Always marks the blocker ready.
    pub fn load_from(&self, dir: &Path) -> usize {
        let texts = read_lists(dir);
        let count = texts.len();
        let engine = build(texts).map(Arc::new);
        *self.engine.write().unwrap() = engine;
        // `send_replace`, not `send`: with nobody subscribed yet `send` would drop the value.
        self.ready.send_replace(true);
        count
    }

    pub async fn wait_ready(&self) {
        let mut rx = self.ready.subscribe();
        let _ = rx.wait_for(|ready| *ready).await;
    }

    /// Should this subresource request be dropped? `source` is the page that wants it.
    pub fn should_block(&self, url: &Url, source: Option<&Url>, kind: &str) -> bool {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        let Some(engine) = self.engine.read().unwrap().clone() else { return false };
        let source = source.map(Url::as_str).unwrap_or("");
        let Ok(request) = BlockRequest::new(url.as_str(), source, kind, "GET") else { return false };
        let block = engine.check_network_request(&request).should_block();
        if block {
            self.blocked.fetch_add(1, Ordering::Relaxed);
        }
        block
    }

    /// How many requests were dropped so far.
    pub fn blocked(&self) -> usize {
        self.blocked.load(Ordering::Relaxed)
    }
}

/// What kind of resource a URL looks like, in the filter syntax's terms.
pub fn kind_for(url: &Url) -> &'static str {
    let path = url.path().to_ascii_lowercase();
    match path.rsplit('.').next().unwrap_or("") {
        "css" => "stylesheet",
        "js" | "mjs" => "script",
        _ => "other",
    }
}

fn read_lists(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "txt") && p.is_file())
        .collect();
    paths.sort();
    paths.iter().filter_map(|p| std::fs::read(p).ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).collect()
}

fn build(texts: Vec<String>) -> Option<Engine> {
    if texts.is_empty() {
        return None;
    }
    let mut set = FilterSet::new(false);
    let options = ParseOptions { rule_types: RuleTypes::NetworkOnly, ..ParseOptions::default() };
    for text in texts {
        set.add_filter_list(text, options);
    }
    Some(Engine::new_with_filter_set(set))
}

// ---- downloading ----------------------------------------------------------------------------

/// Outcome of looking at one built-in list.
pub enum Update {
    Downloaded(usize),
    UpToDate,
    Failed(String),
}

/// Downloads every built-in list that is missing or older than `max_age` (all of them if `force`).
/// Returns each list's name and what happened.
pub async fn update_lists(dir: &Path, max_age: Duration, force: bool) -> Vec<(&'static str, Update)> {
    let client = match crate::net::plain_client() {
        Ok(c) => c,
        Err(e) => return LISTS.iter().map(|(n, _)| (*n, Update::Failed(e.to_string()))).collect(),
    };
    let mut results = Vec::new();
    for (name, url) in LISTS {
        let path = dir.join(name);
        if !force && is_fresh(&path, max_age) {
            results.push((*name, Update::UpToDate));
            continue;
        }
        let result = match download_list(&client, url).await {
            Ok(text) => write_atomic(&path, text.as_bytes())
                .map(|()| Update::Downloaded(text.len()))
                .unwrap_or_else(|e| Update::Failed(e.to_string())),
            Err(e) => Update::Failed(e),
        };
        results.push((*name, result));
    }
    results
}

fn is_fresh(path: &Path, max_age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < max_age)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    let tmp = path.with_extension("txt.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Fetches one list and inlines its `!#include` files (uBlock's main list is mostly includes).
async fn download_list(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let base = Url::parse(url).map_err(|e| e.to_string())?;
    let mut text = fetch_text(client, &base).await?;
    // Included files may include further files; allow two more levels.
    for _ in 0..3 {
        let includes = include_names(&text);
        if includes.is_empty() {
            break;
        }
        let mut files = Vec::new();
        for name in includes {
            let Ok(target) = base.join(&name) else { continue };
            if target.host_str() != base.host_str() {
                continue; // a list may only pull in files from its own site
            }
            files.push((name, fetch_text(client, &target).await?));
        }
        text = inline_includes(&text, &files);
    }
    Ok(text)
}

async fn fetch_text(client: &reqwest::Client, url: &Url) -> Result<String, String> {
    let resp = client.get(url.clone()).send().await.map_err(|e| format!("{url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("{url}: HTTP {}", resp.status()));
    }
    let text = resp.text().await.map_err(|e| format!("{url}: {e}"))?;
    // An error page or captive portal must never replace a good list.
    if text.trim_start().starts_with('<') || !text.contains('\n') {
        return Err(format!("{url}: doesn't look like a filter list"));
    }
    Ok(text)
}

/// File names of `!#include` lines that are not inside a `!#if` block (those are for other platforms).
fn include_names(text: &str) -> Vec<String> {
    let mut depth = 0usize;
    let mut names = Vec::new();
    for line in text.lines() {
        if line.starts_with("!#if ") {
            depth += 1;
        } else if line.starts_with("!#endif") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 {
            if let Some(name) = line.strip_prefix("!#include ") {
                names.push(name.trim().to_owned());
            }
        }
    }
    names
}

/// Replaces each top-level `!#include NAME` line with that file's text.
fn inline_includes(text: &str, files: &[(String, String)]) -> String {
    let mut depth = 0usize;
    let mut out = String::with_capacity(text.len() + files.iter().map(|(_, t)| t.len()).sum::<usize>());
    for line in text.lines() {
        if line.starts_with("!#if ") {
            depth += 1;
        } else if line.starts_with("!#endif") {
            depth = depth.saturating_sub(1);
        }
        let included = (depth == 0)
            .then(|| line.strip_prefix("!#include "))
            .flatten()
            .and_then(|name| files.iter().find(|(n, _)| n == name.trim()));
        match included {
            Some((_, body)) => out.push_str(body),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocker_with(rules: &str) -> Blocker {
        let b = Blocker::loading();
        *b.engine.write().unwrap() = build(vec![rules.to_string()]).map(Arc::new);
        b.ready.send_replace(true);
        b
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn blocks_matching_requests_and_honours_exceptions() {
        let b = blocker_with(
            "||ads.example.net^\n||tracker.test/pixel\n@@||ads.example.net/allowed^\n||cdn.test^$third-party\n",
        );
        let page = url("https://news.example.org/story");
        assert!(b.should_block(&url("https://ads.example.net/banner.css"), Some(&page), "stylesheet"));
        assert!(b.should_block(&url("https://sub.ads.example.net/x.js"), Some(&page), "script"));
        assert!(b.should_block(&url("https://tracker.test/pixel?id=1"), Some(&page), "other"));
        assert!(!b.should_block(&url("https://tracker.test/other"), Some(&page), "other"));
        assert!(!b.should_block(&url("https://ads.example.net/allowed/x.js"), Some(&page), "script"));
        assert!(!b.should_block(&url("https://news.example.org/site.css"), Some(&page), "stylesheet"));
        // `$third-party` only applies to requests from other sites
        assert!(b.should_block(&url("https://cdn.test/a.js"), Some(&page), "script"));
        assert!(!b.should_block(&url("https://cdn.test/a.js"), Some(&url("https://cdn.test/")), "script"));
        // only http(s) is ever checked
        assert!(!b.should_block(&url("data:text/css,a{}"), Some(&page), "stylesheet"));
        assert_eq!(b.blocked(), 4);
    }

    #[tokio::test]
    async fn late_waiters_see_a_blocker_that_finished_loading_earlier() {
        let b = Blocker::loading();
        b.load_from(Path::new("/nonexistent-lineal-test-dir")); // nobody is waiting yet
        tokio::time::timeout(Duration::from_secs(2), b.wait_ready()).await.expect("must not wait forever");
    }

    #[test]
    fn disabled_and_empty_blockers_allow_everything() {
        let page = url("https://a.test/");
        assert!(!Blocker::disabled().should_block(&url("https://ads.example.net/x"), Some(&page), "other"));
        let dir = std::env::temp_dir().join(format!("lineal-blocker-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let b = Blocker::loading();
        assert_eq!(b.load_from(&dir), 0);
        assert!(!b.should_block(&url("https://ads.example.net/x"), Some(&page), "other"));
    }

    #[tokio::test]
    async fn waiters_are_released_when_loading_finishes() {
        let b = Arc::new(Blocker::loading());
        let waiter = tokio::spawn({
            let b = b.clone();
            async move { b.wait_ready().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        let dir = std::env::temp_dir().join(format!("lineal-blocker-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mine.txt"), "||ads.example.net^\n").unwrap();
        std::fs::write(dir.join("ignored.json"), "||evil.test^\n").unwrap();
        assert_eq!(b.load_from(&dir), 1);
        waiter.await.unwrap();
        let page = url("https://a.test/");
        assert!(b.should_block(&url("https://ads.example.net/x"), Some(&page), "other"));
        assert!(!b.should_block(&url("https://evil.test/x"), Some(&page), "other"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn includes_are_resolved_except_inside_if_blocks() {
        let main = "! Title\n||a.test^\n!#include general.txt\n!#if env_mobile\n!#include mobile.txt\n!#endif\n!#include 2026.txt\n";
        assert_eq!(include_names(main), ["general.txt", "2026.txt"]);
        let files =
            vec![("general.txt".to_string(), "||g.test^\n".to_string()), ("2026.txt".into(), "||y.test^\n".into())];
        let out = inline_includes(main, &files);
        assert!(out.contains("||g.test^") && out.contains("||y.test^") && out.contains("||a.test^"));
        assert!(!out.contains("!#include general.txt") && !out.contains("!#include 2026.txt"));
        assert!(out.contains("!#include mobile.txt"), "platform-specific includes are left alone");
    }

    #[test]
    fn resource_kinds() {
        assert_eq!(kind_for(&url("https://a.test/x.CSS?v=1")), "stylesheet");
        assert_eq!(kind_for(&url("https://a.test/x.js")), "script");
        assert_eq!(kind_for(&url("https://a.test/x")), "other");
    }

    #[test]
    fn freshness_uses_file_age() {
        let dir = std::env::temp_dir().join(format!("lineal-blocker-age-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("l.txt");
        assert!(!is_fresh(&path, MAX_AGE), "missing file");
        write_atomic(&path, b"! x\n||a.test^\n").unwrap();
        assert!(is_fresh(&path, MAX_AGE));
        assert!(!is_fresh(&path, Duration::ZERO));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
