//! What sites keep, per site in each container, in the container's `storage` folder:
//! `localStorage` (one small JSON file per origin) and IndexedDB databases (one file each,
//! `idb-<origin>-<name>.json`: a line saying whose it is, then the database as `idb.js` writes
//! it). Files are written the same way (and as often) as the cookie jar. In private mode, and
//! for pages without a real origin (`file:`, `data:`), all of it stays in memory.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// What one site may keep: 5 MiB, counted as browsers do (UTF-16 code units of keys and values).
const QUOTA: usize = 5 * 1024 * 1024;

#[derive(Default)]
struct Site {
    /// In the order they were first set.
    items: Vec<(String, String)>,
    dirty: bool,
}

fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

impl Site {
    fn size(&self) -> usize {
        self.items.iter().map(|(k, v)| units(k) + units(v)).sum()
    }
}

/// All IndexedDB databases of one site may take this much.
const DATABASE_QUOTA: usize = 200 * 1024 * 1024;

/// An IndexedDB database as text, once read or written (`None`: there is none).
struct Database {
    text: Option<String>,
    dirty: bool,
}

pub struct WebStorage {
    /// `None`: nothing is written.
    dir: Option<PathBuf>,
    sites: Mutex<HashMap<String, Site>>,
    /// (origin, database name) -> what is known of it.
    databases: Mutex<HashMap<(String, String), Database>>,
}

fn short_hash(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref()[..12].iter().map(|b| format!("{b:02x}")).collect()
}

impl WebStorage {
    pub fn memory() -> WebStorage {
        WebStorage { dir: None, sites: Mutex::new(HashMap::new()), databases: Mutex::new(HashMap::new()) }
    }

    pub fn open(dir: PathBuf) -> WebStorage {
        WebStorage { dir: Some(dir), sites: Mutex::new(HashMap::new()), databases: Mutex::new(HashMap::new()) }
    }

    /// The file for an origin; `None` if it isn't kept on disk.
    fn file(&self, origin: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        if origin == "null" {
            return None;
        }
        let digest = ring::digest::digest(&ring::digest::SHA256, origin.as_bytes());
        let name: String = digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect();
        Some(dir.join(format!("{name}.json")))
    }

    fn with_site<R>(&self, origin: &str, f: impl FnOnce(&mut Site) -> R) -> R {
        let mut sites = self.sites.lock().unwrap();
        if !sites.contains_key(origin) {
            let items = self
                .file(origin)
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                // A file for another origin (it would take a hash collision) or a damaged one: start empty.
                .filter(|saved| saved["origin"] == origin)
                .and_then(|saved| serde_json::from_value::<Vec<(String, String)>>(saved["items"].clone()).ok())
                .unwrap_or_default();
            sites.insert(origin.to_owned(), Site { items, dirty: false });
        }
        f(sites.get_mut(origin).expect("inserted just above"))
    }

    /// Everything the site keeps, in order.
    pub fn items(&self, origin: &str) -> Vec<(String, String)> {
        self.with_site(origin, |site| site.items.clone())
    }

    pub fn set(&self, origin: &str, key: &str, value: &str) -> Result<(), String> {
        self.with_site(origin, |site| {
            let old = site.items.iter().position(|(k, _)| k == key);
            let freed = old.map_or(0, |i| units(key) + units(&site.items[i].1));
            if site.size() - freed + units(key) + units(value) > QUOTA {
                return Err(format!("This site's storage is full ({} MiB)", QUOTA / 1024 / 1024));
            }
            match old {
                Some(i) => site.items[i].1 = value.to_owned(),
                None => site.items.push((key.to_owned(), value.to_owned())),
            }
            site.dirty = true;
            Ok(())
        })
    }

    pub fn remove(&self, origin: &str, key: &str) {
        self.with_site(origin, |site| {
            let before = site.items.len();
            site.items.retain(|(k, _)| k != key);
            site.dirty |= site.items.len() != before;
        });
    }

    pub fn clear(&self, origin: &str) {
        self.with_site(origin, |site| {
            site.dirty |= !site.items.is_empty();
            site.items.clear();
        });
    }

    fn database_file(&self, origin: &str, name: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        (origin != "null").then(|| dir.join(format!("idb-{}-{}.json", short_hash(origin), short_hash(name))))
    }

    /// An IndexedDB database as `idb.js` wrote it, if there is one.
    pub fn database(&self, origin: &str, name: &str) -> Option<String> {
        let mut databases = self.databases.lock().unwrap();
        let key = (origin.to_owned(), name.to_owned());
        if !databases.contains_key(&key) {
            let text =
                self.database_file(origin, name).and_then(|path| std::fs::read_to_string(path).ok()).and_then(|file| {
                    let (head, body) = file.split_once('\n')?;
                    let head: serde_json::Value = serde_json::from_str(head).ok()?;
                    (head["origin"] == origin && head["name"] == name).then(|| body.to_owned())
                });
            databases.insert(key.clone(), Database { text, dirty: false });
        }
        databases[&key].text.clone()
    }

    /// Keeps (or with `None`, forgets) an IndexedDB database.
    pub fn set_database(&self, origin: &str, name: &str, text: Option<String>) -> Result<(), String> {
        let mut databases = self.databases.lock().unwrap();
        let others: usize = databases
            .iter()
            .filter(|((o, n), _)| o == origin && n != name)
            .filter_map(|(_, d)| d.text.as_ref().map(String::len))
            .sum();
        if others + text.as_ref().map_or(0, String::len) > DATABASE_QUOTA {
            return Err(format!("This site's databases are full ({} MiB)", DATABASE_QUOTA / 1024 / 1024));
        }
        databases.insert((origin.to_owned(), name.to_owned()), Database { text, dirty: true });
        Ok(())
    }

    /// The names of the site's IndexedDB databases.
    pub fn database_names(&self, origin: &str) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        if let Some(dir) = self.dir.as_ref().filter(|_| origin != "null") {
            let prefix = format!("idb-{}-", short_hash(origin));
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let file = entry.file_name().to_string_lossy().into_owned();
                if !file.starts_with(&prefix) || !file.ends_with(".json") {
                    continue;
                }
                // Only the first line, which says whose it is.
                use std::io::BufRead;
                let mut head = String::new();
                let read = std::fs::File::open(entry.path()).map(|f| std::io::BufReader::new(f).read_line(&mut head));
                if let (Ok(Ok(_)), Ok(head)) = (read, serde_json::from_str::<serde_json::Value>(&head))
                    && head["origin"] == origin
                    && let Some(name) = head["name"].as_str()
                {
                    names.push(name.to_owned());
                }
            }
        }
        for ((o, name), database) in self.databases.lock().unwrap().iter() {
            if o == origin {
                names.retain(|n| n != name);
                if database.text.is_some() {
                    names.push(name.clone());
                }
            }
        }
        names.sort();
        names
    }

    /// Writes what changed since the last save. Each file is replaced whole (written aside, then
    /// renamed), so a crash never leaves half of one; a site with nothing left loses its file.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let mut result = self.save_databases(dir);
        let mut sites = self.sites.lock().unwrap();
        for (origin, site) in sites.iter_mut().filter(|(_, s)| s.dirty) {
            let Some(path) = self.file(origin) else {
                site.dirty = false;
                continue;
            };
            let written = (|| {
                if site.items.is_empty() {
                    return match std::fs::remove_file(&path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                        _ => Ok(()),
                    };
                }
                crate::profile::create_private_dir(dir)?;
                let tmp = path.with_extension("json.tmp");
                let mut file = crate::profile::create_private_file(&tmp)?;
                let saved = serde_json::json!({ "origin": origin, "items": site.items });
                file.write_all(saved.to_string().as_bytes())?;
                file.flush()?;
                drop(file);
                std::fs::rename(&tmp, &path)
            })();
            match written {
                Ok(()) => site.dirty = false,
                Err(e) => result = Err(e),
            }
        }
        result
    }
}

impl WebStorage {
    fn save_databases(&self, dir: &std::path::Path) -> std::io::Result<()> {
        let mut databases = self.databases.lock().unwrap();
        let mut result = Ok(());
        for ((origin, name), database) in databases.iter_mut().filter(|(_, d)| d.dirty) {
            let Some(path) = self.database_file(origin, name) else {
                database.dirty = false;
                continue;
            };
            let written = (|| match &database.text {
                None => match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                },
                Some(text) => {
                    crate::profile::create_private_dir(dir)?;
                    let tmp = path.with_extension("json.tmp");
                    let mut file = std::io::BufWriter::new(crate::profile::create_private_file(&tmp)?);
                    let head = serde_json::json!({ "origin": origin, "name": name });
                    writeln!(file, "{head}")?;
                    file.write_all(text.as_bytes())?;
                    file.flush()?;
                    drop(file);
                    std::fs::rename(&tmp, &path)
                }
            })();
            match written {
                Ok(()) => database.dirty = false,
                Err(e) => result = Err(e),
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_per_site_saved_and_read_back() {
        let dir = std::env::temp_dir().join(format!("lineal-test-storage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WebStorage::open(dir.clone());
        store.set("https://a.example", "token", "abc").unwrap();
        store.set("https://a.example", "n", "1").unwrap();
        store.set("https://a.example", "token", "xyz").unwrap();
        store.set("https://b.example", "token", "other").unwrap();
        store.set("null", "local", "file page").unwrap();
        store.remove("https://a.example", "n");
        store.save().unwrap();
        let again = WebStorage::open(dir.clone());
        assert_eq!(again.items("https://a.example"), [("token".to_string(), "xyz".to_string())]);
        assert_eq!(again.items("https://b.example"), [("token".to_string(), "other".to_string())]);
        assert!(again.items("null").is_empty(), "pages without an origin are not kept");
        again.clear("https://b.example");
        again.save().unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "a site with nothing left has no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn databases_kept_listed_and_forgotten() {
        let dir = std::env::temp_dir().join(format!("lineal-test-idb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WebStorage::open(dir.clone());
        store.set_database("https://a.example", "app", Some("{\"v\":1}\nsecond line".into())).unwrap();
        store.set_database("https://a.example", "cache", Some("x".into())).unwrap();
        store.set_database("https://b.example", "app", Some("other".into())).unwrap();
        store.save().unwrap();
        let again = WebStorage::open(dir.clone());
        assert_eq!(again.database("https://a.example", "app").as_deref(), Some("{\"v\":1}\nsecond line"));
        assert_eq!(again.database_names("https://a.example"), ["app", "cache"]);
        again.set_database("https://a.example", "cache", None).unwrap();
        assert_eq!(again.database_names("https://a.example"), ["app"]);
        again.save().unwrap();
        assert_eq!(WebStorage::open(dir.clone()).database_names("https://a.example"), ["app"]);
        assert_eq!(again.database("https://a.example", "missing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_site_refuses_more() {
        let store = WebStorage::memory();
        let big = "x".repeat(QUOTA / 2);
        store.set("https://a.example", "one", &big).unwrap();
        assert!(store.set("https://a.example", "two", &big).is_err());
        // Replacing a value counts what it frees.
        store.set("https://a.example", "one", &big).unwrap();
        assert_eq!(store.items("https://a.example").len(), 1);
    }
}
