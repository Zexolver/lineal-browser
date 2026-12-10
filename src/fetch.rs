//! What `fetch()` does on the network, and the rules that keep one site's scripts from reading
//! another site's data with the user's identity (the same-origin policy and CORS).
//!
//! * Requests to another origin carry cookies only if the script asks (`credentials: "include"`)
//!   *and* the other origin is part of the same site; never to unrelated sites.
//! * An answer from another origin can be read only if that server says so
//!   (`Access-Control-Allow-Origin`), and only the headers it exposes.
//! * Anything beyond a simple GET/HEAD/POST is first asked about with an `OPTIONS` preflight.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use url::Url;

use crate::net::Http;
use crate::script::{Credentials, FetchRequest, FetchResponse};

/// Bodies bigger than this are refused rather than held in memory.
const MAX_BODY: usize = 64 * 1024 * 1024;

/// Headers a script may not set: they are the browser's to decide.
const FORBIDDEN: &[&str] = &[
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "via",
];

/// Response headers any script may read from another origin without being told so.
const SAFELISTED_RESPONSE: &[&str] =
    &["cache-control", "content-language", "content-length", "content-type", "expires", "last-modified", "pragma"];

fn forbidden(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    FORBIDDEN.contains(&name.as_str()) || name.starts_with("proxy-") || name.starts_with("sec-")
}

/// The part of a host that identifies who runs it: `api.example.org` -> `example.org`.
/// (A short list of two-part suffixes instead of the full public suffix list: erring on the side
/// of "different site" only withholds cookies.)
fn site(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    if host.parse::<std::net::IpAddr>().is_ok() || !host.contains('.') {
        return Some(host.to_owned());
    }
    let labels: Vec<&str> = host.split('.').collect();
    let n = labels.len();
    let two_part_suffix = n >= 3
        && labels[n - 1].len() == 2
        && matches!(labels[n - 2], "co" | "com" | "org" | "net" | "gov" | "ac" | "edu" | "or" | "ne" | "go");
    let keep = if two_part_suffix { 3 } else { 2 };
    Some(labels[n.saturating_sub(keep)..].join("."))
}

pub fn same_site(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && site(a).is_some() && site(a) == site(b)
}

/// Whether a cross-origin request is "simple" enough to send without asking first.
fn needs_preflight(request: &FetchRequest) -> bool {
    if !matches!(request.method.as_str(), "GET" | "HEAD" | "POST") {
        return true;
    }
    request.headers.iter().any(|(name, value)| match name.to_ascii_lowercase().as_str() {
        "accept" | "accept-language" | "content-language" => false,
        "content-type" => {
            let kind = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            !matches!(kind.as_str(), "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain")
        }
        _ => true,
    })
}

/// Does this answer allow the page at `origin` to read it?
fn allowed(headers: &HeaderMap, origin: &str, with_credentials: bool) -> Result<(), String> {
    let allow = headers.get("access-control-allow-origin").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    let origin_ok = allow == origin || (allow == "*" && !with_credentials);
    if !origin_ok {
        return Err(format!("the server does not allow requests from {origin} (CORS)"));
    }
    if with_credentials {
        let credentials = headers.get("access-control-allow-credentials").and_then(|v| v.to_str().ok()).unwrap_or("");
        if !credentials.trim().eq_ignore_ascii_case("true") {
            return Err("the server does not allow requests with credentials (CORS)".into());
        }
    }
    Ok(())
}

fn list(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .collect()
}

/// How an answer arrives: whole, or (for streams of events, whose end may be a long way off) its
/// head now and its body as it comes.
pub enum Answer {
    Whole(FetchResponse),
    Streaming(FetchResponse, reqwest::Response),
}

/// Whether an answer of this type is a stream that scripts read as it comes (server-sent
/// events, lines of JSON).
fn streams(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name == "content-type" && {
            let kind = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            matches!(
                kind.as_str(),
                "text/event-stream" | "application/x-ndjson" | "application/jsonl" | "application/json-seq"
            )
        }
    })
}

/// Performs one script request for the page at `page`: the whole answer, or for a stream its
/// head and the response to read the rest from.
pub async fn start(http: &Http, page: &Url, request: FetchRequest) -> Result<Answer, String> {
    let url = request.url.clone();
    if url.scheme() == "data" {
        let body = crate::engine::data_url(url.as_str()).ok_or("bad data: URL")?.to_vec();
        let kind = url.path().split([',', ';']).next().filter(|k| !k.is_empty()).unwrap_or("text/plain").to_owned();
        return Ok(Answer::Whole(FetchResponse {
            status: 200,
            status_text: "OK".into(),
            url,
            headers: vec![("content-type".into(), kind)],
            body,
            opaque: false,
            streaming: false,
        }));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{}: URLs cannot be fetched", url.scheme()));
    }
    if http.blocker.should_block(&url, Some(page), "xmlhttprequest") {
        return Err("blocked by the ad and tracker filter".into());
    }
    let same_origin = url.origin() == page.origin();
    let origin = page.origin().ascii_serialization();
    let with_credentials = match request.credentials {
        Credentials::Omit => false,
        Credentials::SameOrigin => same_origin,
        Credentials::Include => same_origin || same_site(&url, page),
    };
    let client = if with_credentials { &http.client } else { &http.anonymous };
    let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| "bad method".to_string())?;
    if !crate::may_send(method.as_str()) {
        return Err(format!("{} not sent: read-only (LINEAL_READ_ONLY)", method.as_str()));
    }
    let cors = !same_origin && !request.no_cors;

    if cors && needs_preflight(&request) {
        let names: Vec<String> =
            request.headers.iter().map(|(n, _)| n.to_ascii_lowercase()).filter(|n| !forbidden(n)).collect();
        let mut ask = http
            .anonymous
            .request(reqwest::Method::OPTIONS, url.clone())
            .header("origin", &origin)
            .header("access-control-request-method", request.method.as_str());
        if !names.is_empty() {
            ask = ask.header("access-control-request-headers", names.join(","));
        }
        let answer = ask.timeout(Duration::from_secs(30)).send().await.map_err(|e| e.to_string())?;
        if !answer.status().is_success() {
            return Err(format!("the server refused the preflight request ({})", answer.status().as_u16()));
        }
        allowed(answer.headers(), &origin, with_credentials)?;
        let methods = list(answer.headers(), "access-control-allow-methods");
        let simple = matches!(request.method.as_str(), "GET" | "HEAD" | "POST");
        if !simple && !methods.iter().any(|m| m == "*" || m.eq_ignore_ascii_case(&request.method)) {
            return Err(format!("the server does not allow the method {} (CORS)", request.method));
        }
        let headers = list(answer.headers(), "access-control-allow-headers");
        let wildcard = headers.iter().any(|h| h == "*") && !with_credentials;
        for name in &names {
            // These three need no permission; a non-simple `content-type` (one reason for the
            // preflight) does.
            let always_allowed = matches!(name.as_str(), "accept" | "accept-language" | "content-language");
            if !(wildcard || always_allowed || headers.contains(name)) {
                return Err(format!("the server does not allow the header {name} (CORS)"));
            }
        }
    }

    let mut builder = client.request(method, url.clone());
    for (name, value) in &request.headers {
        if forbidden(name) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            builder = builder.header(name, value);
        }
    }
    if !same_origin || !matches!(request.method.as_str(), "GET" | "HEAD") {
        builder = builder.header("origin", &origin);
    }
    // Only the origin is told to other sites, never the full address of the page.
    builder = builder.header("referer", if same_origin { page.as_str().to_owned() } else { format!("{origin}/") });
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    let mut response = builder.send().await.map_err(describe)?;
    let final_url = response.url().clone();
    // A redirect may have led somewhere else: judge by where the answer really came from.
    let cross = final_url.origin() != page.origin();
    if cross && request.no_cors {
        return Ok(Answer::Whole(FetchResponse {
            status: 0,
            status_text: String::new(),
            url: final_url,
            headers: Vec::new(),
            body: Vec::new(),
            opaque: true,
            streaming: false,
        }));
    }
    if cross {
        allowed(response.headers(), &origin, with_credentials)?;
    }
    let exposed = list(response.headers(), "access-control-expose-headers");
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned())))
        // Scripts never see cookies being set, on any origin.
        .filter(|(name, _)| name != "set-cookie" && name != "set-cookie2")
        .filter(|(name, _)| {
            !cross || SAFELISTED_RESPONSE.contains(&name.as_str()) || exposed.iter().any(|e| e == "*" || e == name)
        })
        .collect::<Vec<_>>();
    let status = response.status();
    if streams(&headers) {
        let head = FetchResponse {
            status: status.as_u16(),
            status_text: status.canonical_reason().unwrap_or("").to_owned(),
            url: final_url,
            headers,
            body: Vec::new(),
            opaque: false,
            streaming: true,
        };
        return Ok(Answer::Streaming(head, response));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(describe)? {
        if body.len() + chunk.len() > MAX_BODY {
            return Err("the answer is too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Answer::Whole(FetchResponse {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or("").to_owned(),
        url: final_url,
        headers,
        body,
        opaque: false,
        streaming: false,
    }))
}

pub fn describe(e: reqwest::Error) -> String {
    use std::error::Error;
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        message = format!("{message}: {s}");
        source = s.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn request(method: &str, headers: &[(&str, &str)]) -> FetchRequest {
        FetchRequest {
            method: method.into(),
            url: url("https://api.example.org/x"),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: None,
            credentials: Credentials::SameOrigin,
            no_cors: false,
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn sites() {
        assert!(same_site(&url("https://web.fluxer.app/"), &url("https://api.fluxer.app/v1")));
        assert!(same_site(&url("https://github.com/"), &url("https://api.github.com/")));
        assert!(!same_site(&url("https://github.com/"), &url("https://evil.test/")));
        assert!(!same_site(&url("https://github.com/"), &url("http://github.com/")), "scheme matters");
        assert!(!same_site(&url("https://a.co.uk/"), &url("https://b.co.uk/")), "co.uk is a suffix, not a site");
        assert!(same_site(&url("https://x.a.co.uk/"), &url("https://y.a.co.uk/")));
        assert!(!same_site(&url("http://127.0.0.1/"), &url("http://127.0.0.2/")));
        assert!(same_site(&url("http://localhost:1/"), &url("http://localhost:2/")));
    }

    #[test]
    fn which_requests_ask_first() {
        assert!(!needs_preflight(&request("GET", &[])));
        assert!(!needs_preflight(&request(
            "POST",
            &[("Content-Type", "application/x-www-form-urlencoded; charset=utf-8")]
        )));
        assert!(!needs_preflight(&request("GET", &[("Accept", "application/json")])));
        assert!(needs_preflight(&request("POST", &[("Content-Type", "application/json")])));
        assert!(needs_preflight(&request("GET", &[("Authorization", "Bearer x")])));
        assert!(needs_preflight(&request("PUT", &[])));
        assert!(needs_preflight(&request("DELETE", &[])));
    }

    #[test]
    fn who_may_read_an_answer() {
        let origin = "https://app.example.org";
        assert!(allowed(&headers(&[("access-control-allow-origin", "*")]), origin, false).is_ok());
        assert!(allowed(&headers(&[("access-control-allow-origin", origin)]), origin, false).is_ok());
        assert!(allowed(&headers(&[]), origin, false).is_err(), "no header means no");
        assert!(allowed(&headers(&[("access-control-allow-origin", "https://other.test")]), origin, false).is_err());
        // With the user's cookies, a wildcard is not enough, and the server must opt in.
        assert!(allowed(&headers(&[("access-control-allow-origin", "*")]), origin, true).is_err());
        assert!(allowed(&headers(&[("access-control-allow-origin", origin)]), origin, true).is_err());
        let both = [("access-control-allow-origin", origin), ("access-control-allow-credentials", "true")];
        assert!(allowed(&headers(&both), origin, true).is_ok());
    }

    #[test]
    fn scripts_cannot_set_the_browsers_headers() {
        for name in [
            "Cookie",
            "Host",
            "Origin",
            "Referer",
            "User-Agent",
            "Sec-Fetch-Site",
            "Proxy-Authorization",
            "Content-Length",
        ] {
            assert!(forbidden(name), "{name}");
        }
        for name in ["Authorization", "Content-Type", "X-Requested-With", "Accept"] {
            assert!(!forbidden(name), "{name}");
        }
    }
}
