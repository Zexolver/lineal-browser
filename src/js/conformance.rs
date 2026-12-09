//! What Lineal expects of any JavaScript engine, as checks both builds run against their engine.

use super::{Engine, JsError, take_console};

type Check = fn(&Engine) -> Result<(), String>;
/// A script's result plus the `(level, text)` lines it logged.
type Outcome = (Result<(), JsError>, Vec<(&'static str, String)>);

/// Runs every check against `engine`; returns a description of each failure (empty = all pass).
pub fn run(engine: &Engine) -> Vec<String> {
    let checks: [(&str, Check); 8] = [
        ("Intl formats dates, numbers and the rest", intl),
        ("scripts run and call into Rust", calls_into_rust),
        ("console levels are kept", console_levels),
        ("globals persist between scripts", globals_persist),
        ("promise jobs run before eval returns", promise_jobs),
        ("thrown and syntax errors are reported and survivable", errors),
        ("modern syntax real bundles rely on", modern_syntax),
        ("values print like string conversion", printing),
    ];
    checks.iter().filter_map(|(name, check)| check(engine).err().map(|e| format!("{name}: {e}"))).collect()
}

/// Evaluates the scripts in order in one fresh runtime; returns the last result and all output.
fn eval(engine: &Engine, scripts: &[&str]) -> Result<Outcome, String> {
    take_console();
    let mut rt = (engine.create)()?;
    let mut last = Ok(());
    for (i, source) in scripts.iter().enumerate() {
        last = rt.eval(&format!("check{i}.js"), source);
    }
    Ok((last, take_console().into_iter().map(|l| (l.level, l.text)).collect()))
}

fn expect_log(engine: &Engine, scripts: &[&str], want: &[&str]) -> Result<(), String> {
    let (result, log) = eval(engine, scripts)?;
    let got: Vec<&str> = log.iter().map(|(_, t)| t.as_str()).collect();
    match result {
        Ok(()) if got == want => Ok(()),
        Ok(()) => Err(format!("logged {got:?}, expected {want:?}")),
        Err(e) => Err(format!("failed with {e:?}")),
    }
}

fn calls_into_rust(e: &Engine) -> Result<(), String> {
    expect_log(e, &["console.log('sum', 1 + 2, [1, 2].map(x => x * 2).join('-'))"], &["sum 3 2-4"])
}

fn console_levels(e: &Engine) -> Result<(), String> {
    let script = "console.log('a'); console.warn('b'); console.error('c'); console.info('d'); console.debug('e')";
    let (result, log) = eval(e, &[script])?;
    result.map_err(|e| format!("{e:?}"))?;
    let want = [("log", "a"), ("warn", "b"), ("error", "c"), ("info", "d"), ("debug", "e")];
    let got: Vec<(&str, &str)> = log.iter().map(|(l, t)| (*l, t.as_str())).collect();
    if got == want { Ok(()) } else { Err(format!("got {got:?}")) }
}

fn globals_persist(e: &Engine) -> Result<(), String> {
    expect_log(e, &["var counter = 1; function bump() { return ++counter; }", "bump(); console.log(counter)"], &["2"])
}

fn promise_jobs(e: &Engine) -> Result<(), String> {
    let script = "Promise.resolve(7).then(v => console.log('then', v)); \
                  (async () => { await null; console.log('async done'); })(); console.log('sync')";
    expect_log(e, &[script], &["sync", "then 7", "async done"])
}

fn errors(e: &Engine) -> Result<(), String> {
    take_console();
    let mut rt = (e.create)()?;
    match rt.eval("boom.js", "throw new TypeError('nope')") {
        Err(JsError::Thrown(m)) if m.contains("TypeError") && m.contains("nope") => {}
        other => return Err(format!("a thrown TypeError gave {other:?}")),
    }
    match rt.eval("bad.js", "let = = 1;") {
        Err(JsError::Thrown(m)) if m.contains("SyntaxError") => {}
        other => return Err(format!("a syntax error gave {other:?}")),
    }
    // The runtime is still good afterwards.
    rt.eval("ok.js", "console.log('still alive')").map_err(|e| format!("after errors: {e:?}"))?;
    match take_console().first() {
        Some(line) if line.text == "still alive" => Ok(()),
        other => Err(format!("after errors logged {other:?}")),
    }
}

fn modern_syntax(e: &Engine) -> Result<(), String> {
    let script = r#"
        class A { #p = 2; static s = 3; get v() { return this.#p; } call() { return this.#f?.(); } #f = () => 5; }
        const a = new A(), o = { x: { y: null } };
        let z = o?.x?.y ?? 'dflt'; z &&= z + '!';
        const { v, ...rest } = { v: a.v, m: 1, n: 2 };
        function* g() { yield* [1, 2, 3]; }
        console.log(v + A.s + a.call(), z, Object.keys(rest).length, [...g()].at(-1),
            /(?<=a)b/.test('ab'), 'a-b'.replaceAll('-', ''), (2n ** 70n).toString().length,
            JSON.stringify(new Map([[1, 2]]).get(1)), typeof Proxy, typeof WeakRef);
    "#;
    expect_log(e, &[script], &["10 dflt! 2 3 true ab 22 2 function function"])
}

fn intl(e: &Engine) -> Result<(), String> {
    let script = r#"
        const d = new Date(Date.UTC(2026, 11, 8, 15, 4, 5));
        const utc = (o) => new Intl.DateTimeFormat("en-US", Object.assign({ timeZone: "UTC" }, o)).format(d);
        console.log([
            utc({}), utc({ dateStyle: "medium" }), utc({ dateStyle: "full" }), utc({ timeStyle: "short" }),
            utc({ year: "numeric", month: "long", day: "numeric" }), utc({ month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }),
            utc({ hour: "2-digit", minute: "2-digit", hour12: false }), utc({ weekday: "short" }),
        ].join(" | "));
        console.log([
            new Intl.NumberFormat("en-US").format(1234567.891), new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 }).format(2.5),
            new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" }).format(-1234.5), new Intl.NumberFormat("en-US", { style: "percent" }).format(0.256),
            new Intl.NumberFormat("en-US", { notation: "compact" }).format(1234), new Intl.NumberFormat("en-US", { notation: "compact" }).format(15300000),
            new Intl.NumberFormat("en-US", { minimumFractionDigits: 2 }).format(3), (1234.5).toLocaleString(), new Intl.NumberFormat("en", { useGrouping: false }).format(12345),
        ].join(" | "));
        const rtf = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
        console.log([
            new Intl.PluralRules("en").select(1), new Intl.PluralRules("en").select(2), new Intl.PluralRules("en", { type: "ordinal" }).select(22),
            rtf.format(-1, "day"), rtf.format(3, "hour"), new Intl.RelativeTimeFormat("en").format(-2, "minutes"),
            new Intl.ListFormat("en", { type: "conjunction" }).format(["a", "b", "c"]), new Intl.ListFormat("en", { type: "disjunction" }).format(["a", "b"]),
            ["b", "a", "B", "á", "10", "9"].sort(new Intl.Collator("en", { numeric: true }).compare).join(""),
            [...new Intl.Segmenter("en", { granularity: "word" }).segment("Hi, you!")].filter((s) => s.isWordLike).map((s) => s.segment).join("+"),
            [...new Intl.Segmenter().segment("e\u0301👍🏽x")].length,
            typeof Intl.DateTimeFormat().resolvedOptions().timeZone, new Intl.Locale("en-us").baseName, "a".localeCompare("b"),
            Intl.DateTimeFormat.supportedLocalesOf(["en-US", "fr"]).length, d.toLocaleDateString("en-US", { timeZone: "UTC" }),
        ].join(" | "));
    "#;
    expect_log(
        e,
        &[script],
        &[
            "12/8/2026 | Dec 8, 2026 | Tuesday, December 8, 2026 | 3:04 PM | December 8, 2026 | Dec 8, 3:04 PM | 15:04 | Tue",
            "1,234,567.891 | 3 | -$1,234.50 | 26% | 1.2K | 15M | 3.00 | 1,234.5 | 12345",
            "one | other | two | yesterday | in 3 hours | 2 minutes ago | a, b, and c | a or b | 910aábB | Hi+you | 3 | string | en-US | -1 | 2 | 12/8/2026",
        ],
    )
}

fn printing(e: &Engine) -> Result<(), String> {
    expect_log(
        e,
        &["console.log(1.5, true, null, undefined, 'é👍', [1, [2, 3]], -0)"],
        &["1.5 true null undefined é👍 1,2,3 0"],
    )
}

/// The page checks: pages of scripted assertions (`tests/*.html`) rendered with `engine`.
/// Returns a description of each failure (empty = all pass).
pub fn run_pages(engine: &Engine) -> Vec<String> {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => return vec![format!("tokio: {e}")],
    };
    let base = url::Url::parse("https://lineal.test/dir/page.html?x=1").expect("static URL");
    let pages: [(&str, &str, usize); 5] = [
        ("dom", include_str!("tests/dom.html"), 100),
        ("scripts", include_str!("tests/scripts.html"), 3),
        ("workers", include_str!("tests/workers.html"), 10),
        ("history", include_str!("tests/history.html"), 9),
        ("idb", include_str!("tests/idb.html"), 13),
    ];
    let mut failures = Vec::new();
    for (name, html, checks) in pages {
        let found = runtime.block_on(run_page(engine, html, &base, checks));
        failures.extend(found.into_iter().map(|f| format!("{name}: {f}")));
    }
    if engine.wasm {
        let found = runtime.block_on(run_page(engine, include_str!("tests/wasm.html"), &base, 16));
        failures.extend(found.into_iter().map(|f| format!("wasm: {f}")));
    }
    if engine.modules {
        failures.extend(run_module_page(engine, &runtime).into_iter().map(|f| format!("modules: {f}")));
    }
    failures.extend(run_fetch_page(engine, &runtime).into_iter().map(|f| format!("fetch: {f}")));
    failures
}

/// The `fetch` checks talk to two little servers here, one playing the page's own origin and one
/// playing another site, so that what may and may not cross between origins is checked for real.
fn run_fetch_page(engine: &Engine, runtime: &tokio::runtime::Runtime) -> Vec<String> {
    let bind = || std::net::TcpListener::bind("127.0.0.1:0");
    let (Ok(main), Ok(other), Ok(sockets)) = (bind(), bind(), bind()) else {
        return vec!["could not open test servers".into()];
    };
    let (main_port, other_port, socket_port) = match (main.local_addr(), other.local_addr(), sockets.local_addr()) {
        (Ok(a), Ok(b), Ok(c)) => (a.port(), b.port(), c.port()),
        _ => return vec!["test servers have no address".into()],
    };
    std::thread::spawn(move || test_server::serve(main, true));
    std::thread::spawn(move || test_server::serve(other, false));
    std::thread::spawn(move || test_server::sockets(sockets));
    let url = url::Url::parse(&format!("http://127.0.0.1:{main_port}/?other={other_port}&ws={socket_port}"))
        .expect("local URL");
    runtime.block_on(run_page(engine, include_str!("tests/fetch.html"), &url, 46))
}

/// A tiny HTTP server with the routes `tests/fetch.html` uses.
mod test_server {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// WebSockets: greets with the page's origin, echoes text (with "echo: ") and bytes
    /// (reversed), picks the subprotocol "chat" if offered, and closes with 4000 on "close".
    pub fn sockets(listener: TcpListener) {
        use tungstenite::handshake::server::{Request as Upgrade, Response};
        use tungstenite::{Message, protocol::CloseFrame, protocol::frame::coding::CloseCode};
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut origin = String::new();
                // The shape of this callback is tungstenite's.
                #[allow(clippy::result_large_err)]
                let pick = |request: &Upgrade, mut response: Response| {
                    origin = request.headers().get("origin").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                    let offered =
                        request.headers().get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if offered.split(',').any(|p| p.trim() == "chat") {
                        response.headers_mut().insert("sec-websocket-protocol", "chat".parse().expect("static header"));
                    }
                    Ok(response)
                };
                let Ok(mut socket) = tungstenite::accept_hdr(stream, pick) else { return };
                let _ = socket.send(Message::text(format!("hi from {origin}")));
                while let Ok(message) = socket.read() {
                    let reply = match message {
                        Message::Text(text) if text.as_str() == "close" => {
                            let frame = CloseFrame { code: CloseCode::from(4000), reason: "bye".into() };
                            let _ = socket.close(Some(frame));
                            continue;
                        }
                        Message::Text(text) => Message::text(format!("echo: {}", text.as_str())),
                        Message::Binary(bytes) => Message::binary(bytes.iter().rev().copied().collect::<Vec<u8>>()),
                        Message::Close(_) => continue,
                        _ => continue,
                    };
                    if socket.send(reply).is_err() {
                        break;
                    }
                }
            });
        }
    }

    pub fn serve(listener: TcpListener, main: bool) {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = connection(stream, main);
            });
        }
    }

    struct Request {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Request {
        fn header(&self, name: &str) -> &str {
            self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).unwrap_or("")
        }
    }

    fn connection(stream: TcpStream, main: bool) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut stream = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let mut parts = line.split_whitespace();
            let (method, target) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("/").to_owned());
            let mut headers = Vec::new();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header)? == 0 || header == "\r\n" {
                    break;
                }
                if let Some((k, v)) = header.trim_end().split_once(": ") {
                    headers.push((k.to_owned(), v.to_owned()));
                }
            }
            let length = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.parse().ok());
            let mut body = vec![0; length.unwrap_or(0)];
            reader.read_exact(&mut body)?;
            let path = target.split('?').next().unwrap_or("/").to_owned();
            // A stream of server-sent events, written a part at a time (the connection's end is
            // the body's end).
            if path == "/events" && main {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n")?;
                for part in [
                    "data: one\n\n",
                    ": a comment\ndata: two\ndata: lines\n\n",
                    "event: tick\nid: 7\ndata: 3\n\nretry: 60000\n\n",
                ] {
                    stream.write_all(part.as_bytes())?;
                    stream.flush()?;
                    std::thread::sleep(std::time::Duration::from_millis(80));
                }
                return Ok(());
            }
            let request = Request { method, path, headers, body };
            let (status, kind, extra, body) = if main { main_origin(&request) } else { other_origin(&request) };
            let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n", body.len());
            for (k, v) in extra {
                head += &format!("{k}: {v}\r\n");
            }
            stream.write_all(format!("{head}\r\n").as_bytes())?;
            stream.write_all(&body)?;
        }
    }

    type Reply = (&'static str, &'static str, Vec<(&'static str, String)>, Vec<u8>);

    fn json(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out += "\\\"",
                '\\' => out += "\\\\",
                '\r' => out += "\\r",
                '\n' => out += "\\n",
                c => out.push(c),
            }
        }
        out + "\""
    }

    fn main_origin(r: &Request) -> Reply {
        let text = |s: &str| s.as_bytes().to_vec();
        match r.path.as_str() {
            "/json" => (
                "200 OK",
                "application/json",
                vec![("X-Custom", "yes".into())],
                text(r#"{"hello": "w\u00f6rld", "n": 3}"#),
            ),
            "/echo" => {
                let body = format!(
                    r#"{{"method": {}, "body": {}, "type": {}, "cookie": {}, "auth": {}, "ua": {}, "x": {}}}"#,
                    json(&r.method),
                    json(&String::from_utf8_lossy(&r.body)),
                    json(r.header("content-type")),
                    json(r.header("cookie")),
                    json(r.header("authorization")),
                    json(&r.header("user-agent").chars().take(6).collect::<String>()),
                    json(r.header("x-mine")),
                );
                ("200 OK", "application/json", vec![], body.into_bytes())
            }
            "/login" => {
                let cookies = vec![
                    ("Set-Cookie", "visible=1; Path=/".into()),
                    ("Set-Cookie", "secret=hidden; Path=/; HttpOnly".into()),
                ];
                ("200 OK", "text/plain", cookies, text("in"))
            }
            "/bytes" => ("200 OK", "application/octet-stream", vec![], (0..=255).collect()),
            "/worker.js" => (
                "200 OK",
                "text/javascript",
                vec![],
                text("onmessage = (e) => postMessage(e.data + ' from ' + location.pathname + ' ' + typeof document);"),
            ),
            "/missing" => ("404 Not Found", "text/plain", vec![], text("nope")),
            "/slow" => {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                ("200 OK", "text/plain", vec![], text("late"))
            }
            "/redirect" => ("302 Found", "text/plain", vec![("Location", "/json".into())], vec![]),
            _ => ("404 Not Found", "text/plain", vec![], text("?")),
        }
    }

    fn other_origin(r: &Request) -> Reply {
        let text = |s: &str| s.as_bytes().to_vec();
        let origin = r.header("origin").to_owned();
        let with_credentials = || {
            vec![("Access-Control-Allow-Origin", origin.clone()), ("Access-Control-Allow-Credentials", "true".into())]
        };
        match (r.path.as_str(), r.method.as_str()) {
            ("/closed", _) => ("200 OK", "text/plain", vec![], text("secret data of another site")),
            ("/open", _) => {
                let headers = vec![
                    ("Access-Control-Allow-Origin", "*".into()),
                    ("X-Hidden", "h".into()),
                    ("X-Shown", "s".into()),
                    ("Access-Control-Expose-Headers", "X-Shown".into()),
                ];
                ("200 OK", "text/plain", headers, text("public"))
            }
            ("/api", "OPTIONS") => {
                let mut headers = with_credentials();
                headers.push(("Access-Control-Allow-Methods", "PUT, POST".into()));
                headers.push(("Access-Control-Allow-Headers", "content-type, authorization".into()));
                ("204 No Content", "text/plain", headers, vec![])
            }
            ("/api", method) => {
                let body = format!(
                    r#"{{"method": {}, "cookie": {}, "auth": {}}}"#,
                    json(method),
                    json(r.header("cookie")),
                    json(r.header("authorization"))
                );
                ("200 OK", "application/json", with_credentials(), body.into_bytes())
            }
            ("/nopreflight", "OPTIONS") => ("405 Method Not Allowed", "text/plain", vec![], text("no")),
            ("/nopreflight", _) => {
                ("200 OK", "text/plain", vec![("Access-Control-Allow-Origin", "*".into())], text("x"))
            }
            ("/setcookie", _) => {
                let mut headers = with_credentials();
                headers.push(("Set-Cookie", "other=1; Path=/".into()));
                ("200 OK", "text/plain", headers, text("ok"))
            }
            _ => ("404 Not Found", "text/plain", vec![], text("?")),
        }
    }
}

/// The module checks need several files that import each other, so they live in a temporary
/// folder and are loaded from there.
fn run_module_page(engine: &Engine, runtime: &tokio::runtime::Runtime) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("lineal-modules-{}-{}", std::process::id(), engine.name));
    let files: [(&str, &str); 7] = [
        ("main.js", include_str!("tests/modules/main.js")),
        (
            "lib/math.js",
            "export const double = (n) => n * 2; export let counter = 0; export function bump() { counter++; }",
        ),
        ("lib/a.js", "import { b } from './b.js'; export const value = 'a>' + b;"),
        ("lib/b.js", "import { c } from './c.js'; export const b = 'b>' + c;"),
        ("lib/c.js", "import { double } from './math.js'; export const c = 'c' + double(1);"),
        ("lib/cycle.js", "import { fromMain } from '../main.js'; export const readLater = () => fromMain;"),
        (
            "vendor/greeter-v2.js",
            "export const name = 'world'; export default function greet(n) { return 'hello ' + n; }",
        ),
    ];
    for (name, text) in files {
        let path = dir.join(name);
        let written =
            std::fs::create_dir_all(path.parent().expect("has a parent")).and_then(|()| std::fs::write(&path, text));
        if let Err(e) = written {
            return vec![format!("{}: {e}", path.display())];
        }
    }
    let Ok(base) = url::Url::from_file_path(dir.join("index.html")) else { return vec!["bad temp path".into()] };
    let failures = runtime.block_on(run_page(engine, include_str!("tests/modules/index.html"), &base, 9));
    let _ = std::fs::remove_dir_all(&dir);
    failures
}

/// Loads one test page, lets its scripts and timers finish, and collects what went wrong.
/// The page logs `FAIL ...` lines and ends with `DONE n` (n = how many checks it made).
async fn run_page(engine: &Engine, html: &str, url: &url::Url, min_checks: usize) -> Vec<String> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let jar = match crate::profile::Profile::ephemeral().cookie_jar(crate::profile::DEFAULT_CONTAINER) {
        Ok(jar) => jar,
        Err(e) => return vec![e],
    };
    let cache = std::sync::Arc::new(crate::cache::HttpCache::disabled());
    let blocker = std::sync::Arc::new(crate::blocker::Blocker::disabled());
    let http = match crate::net::client(jar, cache, blocker) {
        Ok(http) => http,
        Err(e) => return vec![e.to_string()],
    };
    let pages = crate::engine::Engine::new(http, tx).with_js(Some(*engine), true);
    take_console();
    let mut page = pages.page(html, url, 80, 24);
    // External scripts arrive as messages, as in the browser.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut last = std::time::Instant::now();
    while (pages.pending() > 0 || !page.scripts_idle() || page.live_sockets() > 0)
        && std::time::Instant::now() < deadline
    {
        let next = tokio::time::timeout(std::time::Duration::from_millis(20), rx.recv()).await;
        if let Ok(Some(crate::app::Msg::Script { page: id, event })) = next
            && id == page.id()
        {
            page.script_event(event);
        }
        // At most the time one wait takes when all is well: a busy machine (tests and builds
        // running at once) must not let page timers run ahead of answers already on their way.
        page.pass_script_time((last.elapsed().as_secs_f64() * 1000.0).min(25.0));
        last = std::time::Instant::now();
    }
    page.settle_scripts(5000.0);
    let lines: Vec<String> = take_console().into_iter().map(|l| format!("[{}] {}", l.level, l.text)).collect();
    let mut failures: Vec<String> =
        lines.iter().filter(|l| l.contains("FAIL") || l.starts_with("[error]")).cloned().collect();
    failures.extend(page.script_errors().iter().map(|e| format!("script error: {e}")));
    match lines.iter().find_map(|l| l.strip_prefix("[log] DONE ")) {
        // Fewer checks than the page has means part of it silently didn't run.
        Some(count) if count.parse::<usize>().is_ok_and(|n| n >= min_checks) => {}
        other => failures.push(format!("the page did not finish its checks (DONE line: {other:?})")),
    }
    failures
}
