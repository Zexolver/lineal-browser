//! A persistent HTTP cache (one per container).
//!
//! Follows the usual rules: `Cache-Control: max-age` / `Expires` say how long an entry is fresh,
//! stale entries are revalidated with `ETag` / `Last-Modified` (a `304` costs no body), `no-store`
//! is never stored, and anything that varies on more than `Accept-Encoding` is skipped. Responses
//! with no freshness information are only kept if they can be revalidated, and are then
//! revalidated every time. Only `200` responses to plain GETs are stored.
//!
//! Entry file: a few `name: value` header lines, a blank line, then the body.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, EXPIRES, HeaderMap, LAST_MODIFIED, VARY};
use url::Url;

const MAGIC: &str = "LINEAL-CACHE 1";
/// Bigger responses aren't worth the disk.
pub const MAX_ENTRY: usize = 8 * 1024 * 1024;
/// When the cache folder grows past this, the oldest entries go.
const MAX_TOTAL: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Final URL after redirects.
    pub url: Url,
    pub status: u16,
    pub content_type: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Unix seconds until which the entry is fresh (0: always revalidate).
    pub fresh_until: u64,
    pub body: Vec<u8>,
}

pub enum Lookup {
    Fresh(Entry),
    /// Has validators: ask the server whether it changed.
    Stale(Entry),
    Miss,
}

/// What the response headers allow.
#[derive(Debug, PartialEq)]
struct Policy {
    fresh_until: u64,
    etag: Option<String>,
    last_modified: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn header(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Decides whether (and for how long) a response may be cached.
fn policy(headers: &HeaderMap, now: u64) -> Option<Policy> {
    let control = header(headers, CACHE_CONTROL).unwrap_or_default().to_ascii_lowercase();
    let mut no_cache = false;
    let mut max_age = None;
    for directive in control.split(',').map(str::trim) {
        match directive.split_once('=').map(|(k, v)| (k.trim(), v.trim().trim_matches('"'))) {
            None if directive == "no-store" => return None,
            None if directive == "no-cache" => no_cache = true,
            Some(("max-age", v)) => max_age = v.parse::<u64>().ok(),
            _ => {}
        }
    }
    // `Vary` on anything but the encoding (which reqwest already undoes) would need per-variant entries.
    let vary = header(headers, VARY).unwrap_or_default().to_ascii_lowercase();
    if vary.split(',').map(str::trim).any(|v| !v.is_empty() && v != "accept-encoding") {
        return None;
    }
    let etag = header(headers, ETAG);
    let last_modified = header(headers, LAST_MODIFIED);

    let lifetime = if no_cache {
        0
    } else if let Some(secs) = max_age {
        secs
    } else if let Some(expires) = header(headers, EXPIRES) {
        // An unparsable `Expires` (like `0`) means already expired.
        let at = httpdate::parse_http_date(&expires).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        let date = header(headers, reqwest::header::DATE)
            .and_then(|d| httpdate::parse_http_date(&d).ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(now);
        at.map(|a| a.as_secs().saturating_sub(date)).unwrap_or(0)
    } else {
        0
    };
    let age = header(headers, reqwest::header::AGE).and_then(|a| a.parse::<u64>().ok()).unwrap_or(0);
    let fresh_until = if lifetime > age { now + (lifetime - age) } else { 0 };
    if fresh_until == 0 && etag.is_none() && last_modified.is_none() {
        return None; // nothing to reuse it with
    }
    Some(Policy { fresh_until, etag, last_modified })
}

pub struct HttpCache {
    dir: Option<PathBuf>,
}

impl HttpCache {
    /// No caching at all (private mode, tests).
    pub fn disabled() -> HttpCache {
        HttpCache { dir: None }
    }

    /// Opens (creating if needed) a cache folder and trims it in the background if it's too big.
    pub fn open(dir: PathBuf) -> HttpCache {
        let trim = dir.clone();
        std::thread::spawn(move || trim_to(&trim, MAX_TOTAL));
        HttpCache { dir: Some(dir) }
    }

    fn path(&self, key: &Url) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let hex: String = ring::digest::digest(&ring::digest::SHA256, key_string(key).as_bytes())
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Some(dir.join(&hex[..2]).join(&hex[2..]))
    }

    /// `revalidate` (a reload) treats even fresh entries as stale.
    pub async fn lookup(&self, key: &Url, revalidate: bool) -> Lookup {
        let Some(path) = self.path(key) else { return Lookup::Miss };
        let Ok(bytes) = tokio::fs::read(&path).await else { return Lookup::Miss };
        match parse_entry(&bytes, key) {
            Some(entry) if !revalidate && now() < entry.fresh_until => Lookup::Fresh(entry),
            Some(entry) if entry.etag.is_some() || entry.last_modified.is_some() => Lookup::Stale(entry),
            _ => Lookup::Miss,
        }
    }

    /// Stores a `200` response if its headers allow. Written in the background.
    pub fn store(&self, key: &Url, final_url: &Url, status: u16, headers: &HeaderMap, body: &[u8]) {
        if status != 200 || body.len() > MAX_ENTRY {
            return;
        }
        let Some(path) = self.path(key) else { return };
        let Some(policy) = policy(headers, now()) else { return };
        let entry = Entry {
            url: final_url.clone(),
            status,
            content_type: header(headers, CONTENT_TYPE).unwrap_or_default(),
            etag: policy.etag,
            last_modified: policy.last_modified,
            fresh_until: policy.fresh_until,
            body: body.to_vec(),
        };
        let key = key.clone();
        spawn_write(move || write_entry(&path, &key, &entry));
    }

    /// A `304` came back: the cached body is still good, so renew its freshness.
    pub fn refresh(&self, key: &Url, entry: &Entry, headers: &HeaderMap) {
        let Some(path) = self.path(key) else { return };
        let policy = policy(headers, now());
        let mut entry = entry.clone();
        match policy {
            Some(p) => {
                entry.fresh_until = p.fresh_until;
                entry.etag = p.etag.or(entry.etag);
                entry.last_modified = p.last_modified.or(entry.last_modified);
            }
            // The 304 says nothing new about freshness; keep revalidating.
            None => entry.fresh_until = 0,
        }
        let key = key.clone();
        spawn_write(move || write_entry(&path, &key, &entry));
    }

    #[cfg(test)]
    fn store_blocking(&self, key: &Url, final_url: &Url, headers: &HeaderMap, body: &[u8]) {
        let (Some(path), Some(policy)) = (self.path(key), policy(headers, now())) else { return };
        let entry = Entry {
            url: final_url.clone(),
            status: 200,
            content_type: header(headers, CONTENT_TYPE).unwrap_or_default(),
            etag: policy.etag,
            last_modified: policy.last_modified,
            fresh_until: policy.fresh_until,
            body: body.to_vec(),
        };
        write_entry(&path, key, &entry).unwrap();
    }
}

/// Writes happen off the async threads; the runtime waits for them when it shuts down.
fn spawn_write(job: impl FnOnce() -> std::io::Result<()> + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => {
            rt.spawn_blocking(move || {
                let _ = job();
            });
        }
        Err(_) => {
            let _ = job();
        }
    }
}

fn key_string(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.to_string()
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_entry(path: &Path, key: &Url, e: &Entry) -> std::io::Result<()> {
    let clean = |s: &str| !s.contains(['\r', '\n']);
    if ![e.content_type.as_str(), e.etag.as_deref().unwrap_or(""), e.last_modified.as_deref().unwrap_or("")]
        .into_iter()
        .all(clean)
    {
        return Ok(());
    }
    let mut out = format!("{MAGIC}\nurl: {}\nfinal-url: {}\nstatus: {}\n", key_string(key), e.url, e.status);
    out += &format!("fresh-until: {}\ncontent-type: {}\n", e.fresh_until, e.content_type);
    if let Some(v) = &e.etag {
        out += &format!("etag: {v}\n");
    }
    if let Some(v) = &e.last_modified {
        out += &format!("last-modified: {v}\n");
    }
    out.push('\n');
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(&e.body);

    let dir = path.parent().ok_or_else(|| std::io::Error::other("no parent"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".tmp-{}-{}", std::process::id(), TMP_COUNTER.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, path)
}

fn parse_entry(bytes: &[u8], key: &Url) -> Option<Entry> {
    let split = bytes.windows(2).position(|w| w == b"\n\n")?;
    let head = std::str::from_utf8(&bytes[..split]).ok()?;
    let mut lines = head.lines();
    if lines.next()? != MAGIC {
        return None;
    }
    let (mut url, mut final_url, mut status, mut fresh_until) = (None, None, None, 0);
    let (mut content_type, mut etag, mut last_modified) = (String::new(), None, None);
    for line in lines {
        let (k, v) = line.split_once(": ")?;
        match k {
            "url" => url = Some(v.to_owned()),
            "final-url" => final_url = Url::parse(v).ok(),
            "status" => status = v.parse().ok(),
            "fresh-until" => fresh_until = v.parse().ok()?,
            "content-type" => content_type = v.to_owned(),
            "etag" => etag = Some(v.to_owned()),
            "last-modified" => last_modified = Some(v.to_owned()),
            _ => {}
        }
    }
    // A hash collision or a copied file must not serve the wrong page.
    if url? != key_string(key) {
        return None;
    }
    Some(Entry {
        url: final_url?,
        status: status?,
        content_type,
        etag,
        last_modified,
        fresh_until,
        body: bytes[split + 2..].to_vec(),
    })
}

/// Deletes the oldest entries until the folder is under 80% of `limit`. Also sweeps leftover temp files.
fn trim_to(dir: &Path, limit: u64) {
    let mut files = Vec::new();
    let mut total = 0u64;
    let Ok(shards) = std::fs::read_dir(dir) else { return };
    for shard in shards.flatten() {
        let Ok(entries) = std::fs::read_dir(shard.path()) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            if entry.file_name().to_string_lossy().starts_with(".tmp-")
                && modified.elapsed().unwrap_or_default() > Duration::from_secs(3600)
            {
                let _ = std::fs::remove_file(entry.path());
                continue;
            }
            total += meta.len();
            files.push((modified, meta.len(), entry.path()));
        }
    }
    if total <= limit {
        return;
    }
    files.sort();
    for (_, len, path) in files {
        if total <= limit / 10 * 8 {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lineal-cache-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn policy_rules() {
        let p = |pairs: &[(&str, &str)]| policy(&headers(pairs), 1000);
        // max-age: fresh for that long
        assert_eq!(p(&[("cache-control", "public, max-age=60")]).unwrap().fresh_until, 1060);
        assert_eq!(p(&[("cache-control", "max-age=\"60\", immutable")]).unwrap().fresh_until, 1060);
        // Age counts against it
        assert_eq!(p(&[("cache-control", "max-age=60"), ("age", "20")]).unwrap().fresh_until, 1040);
        // no-store: never
        assert!(p(&[("cache-control", "no-store, max-age=60"), ("etag", "\"a\"")]).is_none());
        // no-cache: only with a validator, then always revalidate
        assert!(p(&[("cache-control", "no-cache")]).is_none());
        assert_eq!(p(&[("cache-control", "no-cache, max-age=60"), ("etag", "\"a\"")]).unwrap().fresh_until, 0);
        // nothing at all: useless
        assert!(p(&[]).is_none());
        // validators only: kept, revalidated every time
        let v = p(&[("last-modified", "Mon, 01 Jan 2024 00:00:00 GMT")]).unwrap();
        assert_eq!((v.fresh_until, v.last_modified.is_some()), (0, true));
        // Expires relative to Date
        let e = p(&[("expires", "Thu, 01 Jan 2026 01:00:00 GMT"), ("date", "Thu, 01 Jan 2026 00:00:00 GMT")]);
        assert_eq!(e.unwrap().fresh_until, 1000 + 3600);
        // Expires: 0 is already expired, so useless without validators
        assert!(p(&[("expires", "0")]).is_none());
        // max-age wins over Expires
        let both = p(&[("cache-control", "max-age=10"), ("expires", "Thu, 01 Jan 2099 00:00:00 GMT")]);
        assert_eq!(both.unwrap().fresh_until, 1010);
        // Vary beyond Accept-Encoding: skip
        assert!(p(&[("cache-control", "max-age=60"), ("vary", "Cookie")]).is_none());
        assert!(p(&[("cache-control", "max-age=60"), ("vary", "Accept-Encoding")]).is_some());
        assert!(p(&[("cache-control", "max-age=60"), ("vary", "*")]).is_none());
    }

    #[tokio::test]
    async fn store_lookup_roundtrip_and_states() {
        let dir = temp_dir("roundtrip");
        let cache = HttpCache::open(dir.clone());
        let key = Url::parse("https://example.org/app.js#frag").unwrap();
        let fin = Url::parse("https://cdn.example.org/app.js").unwrap();
        assert!(matches!(cache.lookup(&key, false).await, Lookup::Miss));

        let body = b"console.log('\xe2\x9c\x93');\n\nsecond paragraph";
        cache.store_blocking(
            &key,
            &fin,
            &headers(&[("cache-control", "max-age=3600"), ("etag", "\"v1\""), ("content-type", "text/javascript")]),
            body,
        );
        // Same URL without the fragment is the same entry; body survives blank lines intact.
        let same = Url::parse("https://example.org/app.js").unwrap();
        match cache.lookup(&same, false).await {
            Lookup::Fresh(e) => {
                assert_eq!(e.body, body);
                assert_eq!((e.url.as_str(), e.status, e.etag.as_deref()), (fin.as_str(), 200, Some("\"v1\"")));
                assert_eq!(e.content_type, "text/javascript");
            }
            _ => panic!("expected fresh"),
        }
        // A reload revalidates even fresh entries
        assert!(matches!(cache.lookup(&same, true).await, Lookup::Stale(_)));
        // A different URL is a miss
        assert!(matches!(cache.lookup(&Url::parse("https://example.org/b.js").unwrap(), false).await, Lookup::Miss));
        // Persists: a new handle on the same folder sees it
        assert!(matches!(HttpCache::open(dir.clone()).lookup(&same, false).await, Lookup::Fresh(_)));
        // A disabled cache never stores or finds anything
        let off = HttpCache::disabled();
        off.store_blocking(&same, &fin, &headers(&[("cache-control", "max-age=60")]), b"x");
        assert!(matches!(off.lookup(&same, false).await, Lookup::Miss));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn expired_entries_with_validators_are_stale_without_are_misses() {
        let dir = temp_dir("stale");
        let cache = HttpCache::open(dir.clone());
        let a = Url::parse("https://example.org/a").unwrap();
        let b = Url::parse("https://example.org/b").unwrap();
        cache.store_blocking(&a, &a, &headers(&[("etag", "\"x\"")]), b"a");
        assert!(matches!(cache.lookup(&a, false).await, Lookup::Stale(_)));
        // Hand-write an expired entry with no validators
        let e = Entry {
            url: b.clone(),
            status: 200,
            content_type: String::new(),
            etag: None,
            last_modified: None,
            fresh_until: 5,
            body: vec![],
        };
        write_entry(&cache.path(&b).unwrap(), &b, &e).unwrap();
        assert!(matches!(cache.lookup(&b, false).await, Lookup::Miss));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wrong_key_or_garbage_is_rejected() {
        let dir = temp_dir("garbage");
        let cache = HttpCache::open(dir.clone());
        let key = Url::parse("https://example.org/x").unwrap();
        let path = cache.path(&key).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not a cache entry").unwrap();
        assert!(matches!(cache.lookup(&key, false).await, Lookup::Miss));
        // An entry written for another URL under this file name is not served
        let other = Url::parse("https://example.org/other").unwrap();
        let e = Entry {
            url: other.clone(),
            status: 200,
            content_type: String::new(),
            etag: Some("\"e\"".into()),
            last_modified: None,
            fresh_until: u64::MAX,
            body: b"evil".to_vec(),
        };
        write_entry(&path, &other, &e).unwrap();
        assert!(matches!(cache.lookup(&key, false).await, Lookup::Miss));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trimming_removes_oldest_first() {
        let dir = temp_dir("trim");
        std::fs::create_dir_all(dir.join("aa")).unwrap();
        for (i, name) in ["old", "mid", "new"].iter().enumerate() {
            let p = dir.join("aa").join(name);
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let t = SystemTime::now() - Duration::from_secs(1000 - i as u64 * 100);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        trim_to(&dir, 250); // 300 bytes > 250: drop the oldest until <= 200
        assert!(!dir.join("aa/old").exists());
        assert!(dir.join("aa/mid").exists() && dir.join("aa/new").exists());
        trim_to(&dir, 1000); // under the limit: untouched
        assert!(dir.join("aa/mid").exists() && dir.join("aa/new").exists());
        trim_to(&dir, 150); // 200 bytes > 150: drop until <= 120
        assert!(!dir.join("aa/mid").exists());
        assert!(dir.join("aa/new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
