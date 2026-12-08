//! Working out which module an `import` means: relative paths, absolute addresses, and the
//! page's import map (`<script type="importmap">`), which gives bare names like `react` an address.

use url::Url;

/// A page's import map.
#[derive(Default, Debug)]
pub struct ImportMap {
    imports: Vec<(String, Url)>,
    /// (address prefix the importing module must have, its own mappings), longest prefix first.
    scopes: Vec<(String, Vec<(String, Url)>)>,
}

impl ImportMap {
    /// Parses the JSON of an import map. Entries that make no sense are skipped, as browsers do.
    pub fn parse(json: &str, base: &Url) -> Result<ImportMap, String> {
        let value: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("import map: {e}"))?;
        let entries = |object: Option<&serde_json::Value>| -> Vec<(String, Url)> {
            let Some(serde_json::Value::Object(map)) = object else { return Vec::new() };
            let mut out: Vec<(String, Url)> = map
                .iter()
                .filter_map(|(key, target)| {
                    let target = base.join(target.as_str()?).ok()?;
                    // A key that is itself an address is compared in its resolved form.
                    Some((normalize(key, base).unwrap_or_else(|| key.clone()), target))
                })
                .collect();
            // Longest key first, so the most specific prefix wins.
            out.sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
            out
        };
        let mut scopes: Vec<(String, Vec<(String, Url)>)> = match value.get("scopes") {
            Some(serde_json::Value::Object(map)) => map
                .iter()
                .filter_map(|(prefix, inner)| Some((base.join(prefix).ok()?.to_string(), entries(Some(inner)))))
                .collect(),
            _ => Vec::new(),
        };
        scopes.sort_by_key(|scope| std::cmp::Reverse(scope.0.len()));
        Ok(ImportMap { imports: entries(value.get("imports")), scopes })
    }

    /// The address of the module that `specifier`, written in the module at `referrer`, means.
    pub fn resolve(&self, specifier: &str, referrer: &Url) -> Result<Url, String> {
        let as_url = normalize(specifier, referrer);
        let key = as_url.as_deref().unwrap_or(specifier);
        let referrer_text = referrer.as_str();
        for (prefix, mappings) in &self.scopes {
            let applies =
                referrer_text == prefix || (prefix.ends_with('/') && referrer_text.starts_with(prefix.as_str()));
            if applies && let Some(found) = lookup(mappings, key) {
                return Ok(found);
            }
        }
        if let Some(found) = lookup(&self.imports, key) {
            return Ok(found);
        }
        match as_url {
            Some(url) => Url::parse(&url).map_err(|e| e.to_string()),
            None => Err(format!(
                "Failed to resolve module specifier \"{specifier}\": relative references must start with \"/\", \"./\" or \"../\""
            )),
        }
    }
}

/// A specifier that is an address (relative or absolute) in resolved form; `None` for a bare name.
fn normalize(specifier: &str, base: &Url) -> Option<String> {
    if specifier.starts_with("./") || specifier.starts_with("../") || specifier.starts_with('/') {
        return base.join(specifier).ok().map(|u| u.to_string());
    }
    Url::parse(specifier).ok().map(|u| u.to_string())
}

fn lookup(mappings: &[(String, Url)], key: &str) -> Option<Url> {
    for (from, to) in mappings {
        if from == key {
            return Some(to.clone());
        }
        // "lodash/" maps everything under it, onto an address that ends with "/" too.
        if from.ends_with('/') && key.starts_with(from.as_str()) && to.as_str().ends_with('/') {
            return to.join(&key[from.len()..]).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn without_a_map_only_addresses_resolve() {
        let map = ImportMap::default();
        let from = url("https://site.test/app/main.js");
        assert_eq!(map.resolve("./dep.js", &from).unwrap().as_str(), "https://site.test/app/dep.js");
        assert_eq!(map.resolve("../lib/x.js", &from).unwrap().as_str(), "https://site.test/lib/x.js");
        assert_eq!(map.resolve("/root.js", &from).unwrap().as_str(), "https://site.test/root.js");
        assert_eq!(map.resolve("https://cdn.test/y.js", &from).unwrap().as_str(), "https://cdn.test/y.js");
        assert!(map.resolve("react", &from).unwrap_err().contains("react"));
        assert!(map.resolve("lib/x.js", &from).is_err(), "no ./ means a bare name");
    }

    #[test]
    fn bare_names_prefixes_and_remapped_addresses() {
        let json = r#"{ "imports": {
            "react": "https://cdn.test/react-abc.js",
            "react/jsx-runtime": "/assets/jsx.js",
            "lodash/": "https://cdn.test/lodash/",
            "./old.js": "./new.js",
            "https://cdn.test/y.js": "/local-y.js",
            "bad": 5
        } }"#;
        let map = ImportMap::parse(json, &url("https://site.test/page/")).unwrap();
        let from = url("https://site.test/page/main.js");
        assert_eq!(map.resolve("react", &from).unwrap().as_str(), "https://cdn.test/react-abc.js");
        assert_eq!(map.resolve("react/jsx-runtime", &from).unwrap().as_str(), "https://site.test/assets/jsx.js");
        assert_eq!(map.resolve("lodash/fp/map.js", &from).unwrap().as_str(), "https://cdn.test/lodash/fp/map.js");
        assert_eq!(map.resolve("./old.js", &from).unwrap().as_str(), "https://site.test/page/new.js");
        assert_eq!(map.resolve("https://cdn.test/y.js", &from).unwrap().as_str(), "https://site.test/local-y.js");
        assert!(map.resolve("bad", &from).is_err(), "a non-string target is ignored");
        assert!(map.resolve("react-dom", &from).is_err(), "'react' is not a prefix of 'react-dom'");
    }

    #[test]
    fn scopes_apply_to_modules_under_their_prefix() {
        let json = r#"{ "imports": { "dep": "/v1/dep.js" },
                        "scopes": { "/legacy/": { "dep": "/v0/dep.js" }, "/legacy/deep/": { "dep": "/deep/dep.js" } } }"#;
        let map = ImportMap::parse(json, &url("https://site.test/")).unwrap();
        let dep = |from: &str| map.resolve("dep", &url(from)).unwrap().path().to_owned();
        assert_eq!(dep("https://site.test/app/a.js"), "/v1/dep.js");
        assert_eq!(dep("https://site.test/legacy/a.js"), "/v0/dep.js");
        assert_eq!(dep("https://site.test/legacy/deep/a.js"), "/deep/dep.js");
    }

    #[test]
    fn broken_maps_are_reported() {
        assert!(ImportMap::parse("{ not json", &url("https://site.test/")).is_err());
        assert!(
            ImportMap::parse("[]", &url("https://site.test/"))
                .unwrap()
                .resolve("x", &url("https://site.test/"))
                .is_err()
        );
    }
}
