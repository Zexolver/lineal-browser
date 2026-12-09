//! Profiles and containers: named, isolated data (today: just cookies).
//!
//! A profile lives in `<data root>/profiles/<name>/`. Nothing is shared between profiles, so logging
//! into a site in one never shows in another. An *ephemeral* profile keeps everything in memory.
//!
//! Inside a profile, *containers* split the data further, like Firefox's Multi-Account Containers:
//! the same site can be logged into twice, or one site kept away from the others. The `default`
//! container's data sits in the profile folder itself; the others in `containers/<name>/`.

use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use cookie_store::{CookieStore, RawCookie};

use crate::cache::HttpCache;
use reqwest::header::HeaderValue;
use url::Url;

pub const DEFAULT_PROFILE: &str = "default";
pub const DEFAULT_CONTAINER: &str = "default";

/// Where Lineal keeps its data: `$LINEAL_DATA`, else the platform's usual per-user data folder.
pub fn data_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LINEAL_DATA").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).or_else(|| home().map(|h| h.join("AppData/Roaming")))
    } else if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".local/share")))
    };
    base.map(|b| b.join("lineal"))
}

/// Profile and container names become folder names, so keep them to a safe alphabet.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub struct Profile {
    /// `None` for an ephemeral (private) profile: nothing touches the disk.
    dir: Option<PathBuf>,
}

impl Profile {
    pub fn ephemeral() -> Profile {
        Profile { dir: None }
    }

    pub fn open(name: &str) -> Result<Profile, String> {
        let root = data_root().ok_or("cannot find a data folder (set LINEAL_DATA)")?;
        Profile::open_in(&root, name)
    }

    pub fn open_in(root: &Path, name: &str) -> Result<Profile, String> {
        if !valid_name(name) {
            return Err(format!("bad profile name `{name}` (use letters, digits, - and _; at most 64)"));
        }
        let dir = root.join("profiles").join(name);
        create_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Profile { dir: Some(dir) })
    }

    /// The cookie jar of one container (created on first use). Each container has its own.
    pub fn cookie_jar(&self, container: &str) -> Result<Arc<Jar>, String> {
        let Some(dir) = self.container_dir(container)? else { return Ok(Arc::new(Jar::load(None))) };
        Ok(Arc::new(Jar::load(Some(dir.join("cookies.json")))))
    }

    /// The container's HTTP cache. Private mode has none.
    pub fn http_cache(&self, container: &str) -> Result<Arc<HttpCache>, String> {
        let Some(dir) = self.container_dir(container)? else { return Ok(Arc::new(HttpCache::disabled())) };
        Ok(Arc::new(HttpCache::open(dir.join("cache"))))
    }

    /// The container's `localStorage` (in memory only in private mode).
    pub fn web_storage(&self, container: &str) -> Result<Arc<crate::storage::WebStorage>, String> {
        Ok(Arc::new(match self.container_dir(container)? {
            Some(dir) => crate::storage::WebStorage::open(dir.join("storage")),
            None => crate::storage::WebStorage::memory(),
        }))
    }

    /// The folder holding one container's data (created on first use); `None` when ephemeral.
    fn container_dir(&self, container: &str) -> Result<Option<PathBuf>, String> {
        if !valid_name(container) {
            return Err(format!("bad container name `{container}` (use letters, digits, - and _; at most 64)"));
        }
        let Some(dir) = &self.dir else { return Ok(None) };
        let dir = if container == DEFAULT_CONTAINER { dir.clone() } else { dir.join("containers").join(container) };
        create_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Some(dir))
    }
}

/// A cookie jar that can be saved to disk. Only cookies with an expiry date are saved; session cookies
/// end with the session, as in Firefox.
pub struct Jar {
    store: RwLock<CookieStore>,
    path: Option<PathBuf>,
    dirty: AtomicBool,
}

impl Jar {
    fn load(path: Option<PathBuf>) -> Jar {
        let store = path
            .as_ref()
            .and_then(|p| std::fs::File::open(p).ok())
            // A damaged file just means starting with an empty jar.
            .and_then(|f| cookie_store::serde::json::load(BufReader::new(f)).ok())
            .unwrap_or_default();
        Jar { store: RwLock::new(store), path, dirty: AtomicBool::new(false) }
    }

    #[cfg(test)]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Writes the jar if anything changed since the last save. Atomic: a crash never leaves half a file.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let tmp = path.with_extension("json.tmp");
        let result = (|| {
            let mut out = BufWriter::new(create_private_file(&tmp)?);
            cookie_store::serde::json::save(&self.store.read().unwrap(), &mut out).map_err(std::io::Error::other)?;
            out.flush()?;
            drop(out);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            self.dirty.store(true, Ordering::Relaxed);
        }
        result
    }

    /// `document.cookie` as a script at `url` reads it: `HttpOnly` cookies stay invisible.
    pub fn script_cookies(&self, url: &Url) -> String {
        let store = self.store.read().unwrap();
        let visible: Vec<String> = store
            .matches(url)
            .into_iter()
            .filter(|c| !c.http_only().unwrap_or(false))
            .map(|c| format!("{}={}", c.name(), c.value()))
            .collect();
        visible.join("; ")
    }

    /// `document.cookie = text` from a script at `url`. A script cannot create (or overwrite) an
    /// `HttpOnly` cookie.
    pub fn set_from_script(&self, url: &Url, text: &str) {
        let Ok(cookie) = RawCookie::parse(text.to_owned()) else { return };
        if cookie.http_only().unwrap_or(false) {
            return;
        }
        let mut store = self.store.write().unwrap();
        let hidden =
            store.matches(url).into_iter().any(|c| c.name() == cookie.name() && c.http_only().unwrap_or(false));
        if !hidden && store.insert_raw(&cookie, url).is_ok() {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.store.read().unwrap().iter_unexpired().count()
    }
}

impl reqwest::cookie::CookieStore for Jar {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let cookies = headers
            .filter_map(|v| v.to_str().ok())
            .filter_map(|s| RawCookie::parse(s.to_owned()).ok())
            .collect::<Vec<_>>();
        if cookies.is_empty() {
            return;
        }
        self.store.write().unwrap().store_response_cookies(cookies.into_iter(), url);
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let header = self
            .store
            .read()
            .unwrap()
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        if header.is_empty() { None } else { HeaderValue::from_str(&header).ok() }
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Cookie files hold login sessions, so on Unix only the owner may read them.
pub(crate) fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::cookie::CookieStore as _;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lineal-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn set(jar: &Jar, url: &str, cookie: &str) {
        let value = HeaderValue::from_str(cookie).unwrap();
        jar.set_cookies(&mut std::iter::once(&value), &Url::parse(url).unwrap());
    }

    fn get(jar: &Jar, url: &str) -> Option<String> {
        jar.cookies(&Url::parse(url).unwrap()).map(|v| v.to_str().unwrap().to_owned())
    }

    #[test]
    fn names_are_validated() {
        assert!(valid_name("work"));
        assert!(valid_name("a-b_9"));
        for bad in ["", "..", "a/b", "a b", "é", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(Profile::open_in(&temp_root("names"), "../evil").is_err());
    }

    #[test]
    fn persistent_cookies_survive_and_session_cookies_do_not() {
        let root = temp_root("persist");
        let profile = Profile::open_in(&root, "work").unwrap();
        let jar = profile.cookie_jar(DEFAULT_CONTAINER).unwrap();
        set(&jar, "https://example.org/", "keep=1; Max-Age=3600; Path=/");
        set(&jar, "https://example.org/", "temp=2; Path=/");
        assert_eq!(get(&jar, "https://example.org/").as_deref().map(|s| s.contains("temp=2")), Some(true));
        assert!(jar.is_dirty());
        jar.save().unwrap();
        assert!(!jar.is_dirty());

        let again = Profile::open_in(&root, "work").unwrap().cookie_jar(DEFAULT_CONTAINER).unwrap();
        assert_eq!(get(&again, "https://example.org/").as_deref(), Some("keep=1"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profiles_are_isolated() {
        let root = temp_root("isolated");
        let a = Profile::open_in(&root, "a").unwrap().cookie_jar(DEFAULT_CONTAINER).unwrap();
        set(&a, "https://example.org/", "login=secret; Max-Age=3600");
        a.save().unwrap();
        let b = Profile::open_in(&root, "b").unwrap().cookie_jar(DEFAULT_CONTAINER).unwrap();
        assert_eq!(get(&b, "https://example.org/"), None);
        assert_eq!(b.count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn containers_are_isolated_within_a_profile() {
        let root = temp_root("containers");
        let profile = Profile::open_in(&root, "me").unwrap();
        let personal = profile.cookie_jar(DEFAULT_CONTAINER).unwrap();
        let work = profile.cookie_jar("work").unwrap();
        set(&personal, "https://example.org/", "who=personal; Max-Age=3600");
        set(&work, "https://example.org/", "who=work; Max-Age=3600");
        assert_eq!(get(&personal, "https://example.org/").as_deref(), Some("who=personal"));
        assert_eq!(get(&work, "https://example.org/").as_deref(), Some("who=work"));
        personal.save().unwrap();
        work.save().unwrap();

        // Separate files, and they reload separately.
        assert!(root.join("profiles/me/cookies.json").exists());
        assert!(root.join("profiles/me/containers/work/cookies.json").exists());
        let profile = Profile::open_in(&root, "me").unwrap();
        assert_eq!(get(&profile.cookie_jar("work").unwrap(), "https://example.org/").as_deref(), Some("who=work"));
        assert_eq!(get(&profile.cookie_jar("other").unwrap(), "https://example.org/"), None);
        // The same container name in another profile is a different container.
        let other = Profile::open_in(&root, "you").unwrap();
        assert_eq!(get(&other.cookie_jar("work").unwrap(), "https://example.org/"), None);
        assert!(profile.cookie_jar("../x").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scripts_never_see_or_replace_http_only_cookies() {
        let jar = Profile::ephemeral().cookie_jar(DEFAULT_CONTAINER).unwrap();
        let url = Url::parse("https://example.org/app/").unwrap();
        set(&jar, "https://example.org/", "session=secret; HttpOnly; Path=/");
        set(&jar, "https://example.org/", "theme=dark; Path=/");
        assert_eq!(jar.script_cookies(&url), "theme=dark");
        jar.set_from_script(&url, "lang=en; Path=/");
        jar.set_from_script(&url, "session=stolen; Path=/");
        jar.set_from_script(&url, "sneaky=1; HttpOnly");
        let mut seen: Vec<String> = jar.script_cookies(&url).split("; ").map(str::to_owned).collect();
        seen.sort();
        assert_eq!(seen, ["lang=en", "theme=dark"]);
        // The server still gets its own cookie, untouched.
        assert!(get(&jar, "https://example.org/app/").unwrap().contains("session=secret"));
        // And another site sees none of it.
        assert_eq!(jar.script_cookies(&Url::parse("https://other.test/").unwrap()), "");
    }

    #[test]
    fn ephemeral_profile_never_writes() {
        let jar = Profile::ephemeral().cookie_jar(DEFAULT_CONTAINER).unwrap();
        set(&jar, "https://example.org/", "a=1; Max-Age=3600");
        assert_eq!(get(&jar, "https://example.org/").as_deref(), Some("a=1"));
        jar.save().unwrap();
    }

    #[test]
    fn damaged_file_gives_empty_jar() {
        let root = temp_root("damaged");
        let profile = Profile::open_in(&root, "x").unwrap();
        std::fs::write(root.join("profiles/x/cookies.json"), "{ not json").unwrap();
        assert_eq!(profile.cookie_jar(DEFAULT_CONTAINER).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn cookie_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("perms");
        let jar = Profile::open_in(&root, "p").unwrap().cookie_jar(DEFAULT_CONTAINER).unwrap();
        set(&jar, "https://example.org/", "a=1; Max-Age=3600");
        jar.save().unwrap();
        let mode = std::fs::metadata(root.join("profiles/p/cookies.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
