//! JavaScript, behind one small interface so engines can be swapped.
//!
//! Everything in Lineal talks to a [`Runtime`] trait object, made by an [`Engine`]. Two engines
//! implement it, each in a build of its own:
//!
//! * QuickJS (C, compiled from source into the binary; the lightest on memory): this package
//!   with `--features js-quickjs`;
//! * Brimstone (pure Rust): the separate package in `engines/brimstone`, which needs dependency
//!   pins of its own and so keeps its own lockfile.
//!
//! A plain build has no engine and no JavaScript at all.
//!
//! An engine supplies very little: evaluating scripts, running promise jobs, and one native
//! function, `__host(op, ...args)`, that passes simple values (numbers, strings, booleans) to
//! Rust and back. Everything scripts see on top of that (`console`, `document`, events, timers)
//! is written once, in JavaScript, in `dom.js`, and works the same on every engine.

use std::cell::{Cell, RefCell};

pub mod conformance;
pub mod imports;
pub mod modules;
#[cfg(feature = "js-quickjs")]
mod quickjs;

/// The value kinds that cross between a script and Rust. Lists travel packed into strings.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
}

impl Value {
    pub fn num(&self) -> Option<f64> {
        if let Value::Num(n) = self { Some(*n) } else { None }
    }

    pub fn str(&self) -> Option<&str> {
        if let Value::Str(s) = self { Some(s) } else { None }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Undefined | Value::Null => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
        }
    }
}

/// What answers a script's host calls: the page it runs in.
pub trait Host {
    /// Performs host call `op`. An `Err` is thrown in the script as an exception.
    fn call(&mut self, op: u32, args: &[Value]) -> Result<Value, String>;

    /// Turns what an `import` names into a module's address (import map, relative paths).
    fn resolve_module(&mut self, specifier: &str, _referrer: &str) -> Result<String, String> {
        Err(format!("Cannot resolve the module '{specifier}' here"))
    }

    /// The source text of the module at `url`. Engines ask synchronously, so it should already
    /// have been fetched.
    fn load_module(&mut self, url: &str) -> Result<String, String> {
        Err(format!("Cannot load the module {url} here"))
    }
}

macro_rules! host_ops {
    ($($(#[$doc:meta])* $name:ident = $n:expr,)*) => {
        /// The host calls, by number. `dom.js` gets the same table as `__OPS`.
        pub mod op {
            $($(#[$doc])* pub const $name: u32 = $n;)*
        }
        const OP_TABLE: &[(&str, u32)] = &[$((stringify!($name), $n)),*];
    };
}

host_ops! {
    /// `(level, text)`: one `console.*` line.
    CONSOLE = 1,
    /// `() -> ms`: time since the page started.
    NOW = 2,
    /// `(ms | -1)`: when the script next needs `__lineal.tick()`.
    WAKE = 3,
    /// `() -> href`: the page's address.
    LOCATION = 4,
    /// `(href, base | null) -> "href\nprotocol\nhost\nhostname\nport\npathname\nsearch\nhash\norigin\nusername\npassword" | null`
    URL_PARSE = 5,
    /// `(href, part, value) -> packed URL | null`: a URL with one component changed.
    URL_SET = 6,
    USER_AGENT = 7,
    /// `() -> id | null`: the document node.
    ROOT = 8,
    /// `(url, replace)`: go to another page.
    NAVIGATE = 9,
    /// `(url, how)`: change the address without loading. `how` false: as a new history entry
    /// (`history.pushState`); true: in place of the current one (`replaceState`); 2: the page
    /// moved to an entry it already has (`history.back()` within the page).
    SET_LOCATION = 10,
    /// `(delta, done)`: a move through history by `delta` entries. `done` true: the page did it
    /// itself (it only went between its own `pushState` entries); false: it leads out of the
    /// page, and is the browser's to do.
    HISTORY_GO = 14,

    /// `(id) -> "1:h:div" | "3" | "8" | "9" | null`: node type, and for elements namespace + name.
    NODE_INFO = 20,
    PARENT = 21,
    FIRST_CHILD = 22,
    LAST_CHILD = 23,
    NEXT_SIBLING = 24,
    PREV_SIBLING = 25,
    /// `(id) -> "3,4,5"`
    CHILDREN = 26,
    /// `(name, namespace key) -> id`
    CREATE_ELEMENT = 30,
    CREATE_TEXT = 31,
    CREATE_COMMENT = 32,
    /// `(parent, node, before | null)`
    INSERT = 33,
    /// `(node)`: detaches it from its parent.
    REMOVE = 34,
    /// `(node, deep) -> id`
    CLONE = 35,
    GET_ATTR = 40,
    SET_ATTR = 41,
    REMOVE_ATTR = 42,
    /// `(id) -> "class href title"`
    ATTR_NAMES = 43,
    /// Text of a text or comment node.
    GET_DATA = 44,
    SET_DATA = 45,
    TEXT_CONTENT = 46,
    SET_TEXT_CONTENT = 47,
    INNER_HTML = 48,
    SET_INNER_HTML = 49,
    OUTER_HTML = 50,
    /// `(scope, selector) -> id | null`
    QUERY = 51,
    /// `(scope, selector) -> "3,4,5"`
    QUERY_ALL = 52,
    /// `(id, selector) -> bool`
    MATCHES = 53,
    BY_ID = 54,
    /// `(id) -> "x,y,width,height"` relative to the viewport.
    RECT = 55,
    /// `() -> "width,height,scrollX,scrollY"`
    VIEWPORT = 56,
    /// What a form control currently holds.
    GET_VALUE = 60,
    SET_VALUE = 61,
    GET_CHECKED = 62,
    SET_CHECKED = 63,
    /// `(id, property) -> computed value as CSS text` ("" if it has none).
    COMPUTED_STYLE = 57,
    /// `(id | null) -> "scrollLeft,scrollTop,scrollWidth,scrollHeight,clientWidth,clientHeight,clientLeft,clientTop"`
    /// for an element, or (null) for the viewport.
    SCROLL_INFO = 58,
    /// `(id | null, x, y, relative)`: scrolls an element (null: the viewport) to, or by, x and y.
    SCROLL_TO = 59,
    /// `(id, block, inline)`: scrolls whatever needs scrolling to show the element; each of
    /// "start", "center", "end", "nearest".
    SCROLL_INTO_VIEW = 68,
    /// `(id)`: gives an element the keyboard focus; `BLUR()` takes it away.
    FOCUS = 64,
    BLUR = 65,
    /// `(bool)`: whether the event Rust just had dispatched may still do its usual thing.
    EVENT_RESULT = 66,
    /// `(condition) -> bool`: whether the style engine supports it, as `@supports (...)` would say.
    CSS_SUPPORTS = 133,
    /// `(x, y) -> element | null`: the topmost element at a point of the viewport, as clicks
    /// find it.
    ELEMENT_FROM_POINT = 134,
    /// `(text)`: put on the system clipboard (the terminal's, through OSC 52).
    CLIPBOARD = 69,
    /// `(text node | element | null, offset)`: where the caret is, in an editable element that
    /// has the focus (an element: at its start). Null: no caret to show.
    CARET = 67,
    /// `(script element)`: a script added an external script to the page; fetch and run it.
    RUN_SCRIPT = 70,
    /// `(method, url, "name: value\n..." headers, body | null, body is bytes, credentials, mode) -> id`.
    /// `__lineal.fetched(id)` is called when the answer is in.
    FETCH_START = 71,
    /// `(id) -> "ok\nstatus\nstatus text\nurl\nopaque\nname: value\n..." | "error\nwhy"`
    FETCH_HEAD = 72,
    /// `(id) -> body as text` (UTF-8 decoded). Takes the body: it can be had once.
    FETCH_TEXT = 73,
    /// `(id) -> body`, one character per byte. Takes the body.
    FETCH_BYTES = 74,
    FETCH_ABORT = 75,
    /// `(form, submitter | null)`: submits the form (the browser navigates to its answer).
    FORM_SUBMIT = 78,
    /// `document.cookie`, read and written.
    COOKIE_GET = 76,
    COOKIE_SET = 77,
    /// `(n) -> n random bytes`, one character per byte.
    RANDOM = 11,
    /// `(algorithm, bytes) -> digest bytes`: SHA-1, SHA-256, SHA-384 or SHA-512.
    DIGEST = 12,
    /// `(hash, password bytes, salt bytes, iterations, length) -> key bytes`: PBKDF2 with HMAC.
    PBKDF2 = 13,
    /// `() -> "[[key, value], ...]"`: the page's site's `localStorage`.
    STORAGE_ITEMS = 15,
    /// `(key, value)`: throws when the site's storage is full.
    STORAGE_SET = 16,
    /// `(key)`
    STORAGE_REMOVE = 17,
    STORAGE_CLEAR = 18,
    /// `(encrypt, key bytes, iv bytes, additional data bytes, data bytes) -> bytes`: AES-GCM
    /// with a 128-bit tag (decrypting expects the tag at the end, as WebCrypto gives it).
    AES_GCM = 130,
    /// `(hash, key bytes, data bytes) -> mac bytes`: HMAC.
    HMAC = 131,
    /// `(format, compress, bytes) -> bytes`: "gzip", "deflate" (zlib) or "deflate-raw".
    COMPRESS = 132,
    /// `(name) -> text | null`: an IndexedDB database of the page's site, as idb.js wrote it.
    IDB_LOAD = 120,
    /// `(name, text | null)`: keeps (or forgets) one.
    IDB_SAVE = 121,
    /// `() -> "[name, ...]"`
    IDB_NAMES = 122,

    /// `(url, source | null, is module) -> id`: starts a worker. With no source, the script at
    /// `url` is fetched. `__lineal.workerEvent(id, kind, data)` is called with what it says.
    WORKER_START = 80,
    /// `(id, packed value)`: `worker.postMessage(...)`.
    WORKER_POST = 81,
    /// `(id)`: `worker.terminate()`.
    WORKER_STOP = 82,
    /// `() -> bool`: whether this script runs in a worker rather than a page.
    IN_WORKER = 83,
    /// In a worker, `(packed value)`: `postMessage(...)` to the page.
    WORKER_SEND = 84,
    /// In a worker: `close()`.
    WORKER_CLOSE = 85,
    /// In a worker, `(text)`: an error nothing there handled, for the page to hear of.
    WORKER_FAIL = 86,

    /// `(url, "protocol,protocol") -> id`: opens a WebSocket. What happens to it comes back
    /// through `__lineal.socket(id, kind, ...)`.
    WS_OPEN = 90,
    /// `(id, data, is binary)`: binary data one character per byte.
    WS_SEND = 91,
    /// `(id, code, reason)`
    WS_CLOSE = 92,

    /// WebAssembly (see `wasm.rs` for handles, value tokens and steps).
    /// `(bytes) -> module`
    WASM_COMPILE = 100,
    /// `(module) -> "i\tmodule\tname\tkind" and "e\tname\tkind" lines`
    WASM_MODULE_INFO = 101,
    /// `(module, link, imports) -> instance`
    WASM_INSTANTIATE = 102,
    /// `(instance) -> "name\tkind\thandle" lines`
    WASM_EXPORTS = 103,
    /// `(function, arguments) -> step`
    WASM_CALL = 104,
    /// `(call, results) -> step`
    WASM_RESUME = 105,
    /// `(call)`
    WASM_ABORT = 106,
    /// `(function) -> "params\tresults"`
    WASM_FUNC_TYPE = 107,
    /// `(initial, maximum) -> memory`
    WASM_MEMORY_NEW = 108,
    /// `(memory, delta) -> "old pages\tgeneration"`
    WASM_MEMORY_GROW = 109,
    /// `(memory) -> generation`: its bytes are where the engine can make a buffer of them.
    WASM_MEMORY_SYNC = 110,
    /// `(element type, initial, maximum, value) -> table`
    WASM_TABLE_NEW = 111,
    /// `(table, action, index, value) -> answer`
    WASM_TABLE = 112,
    /// `(type, mutable, value) -> global`
    WASM_GLOBAL_NEW = 113,
    /// `(global, action, value) -> answer`
    WASM_GLOBAL = 114,
    /// `(bytes) -> bool`
    WASM_VALIDATE = 115,
    /// `(kind, handle)`: JavaScript let go of a wasm handle (`e` function, memory, table or
    /// global; `i` instance; `m` module).
    WASM_FREE = 116,
}

/// For engine backends: what an `import` of `specifier` inside the module `referrer` refers to.
pub fn host_resolve_module(specifier: &str, referrer: &str) -> Result<String, String> {
    with_current_host(|host| host.resolve_module(specifier, referrer))
        .unwrap_or_else(|| Err(format!("Cannot resolve the module '{specifier}' outside a page")))
}

/// For engine backends: the source of the module at `url`.
pub fn host_load_module(url: &str) -> Result<String, String> {
    with_current_host(|host| host.load_module(url))
        .unwrap_or_else(|| Err(format!("Cannot load the module {url} outside a page")))
}

/// Runs `f` on the host of the script that is running, if there is one.
fn with_current_host<R>(f: impl FnOnce(&mut dyn Host) -> R) -> Option<R> {
    // Taken out while it runs, so a host call made from inside a host call cannot alias it.
    let ptr = HOST.take()?;
    // SAFETY: see `with_host`.
    let result = f(unsafe { &mut *ptr });
    HOST.set(Some(ptr));
    Some(result)
}

/// Whether Stylo supports a `@supports` condition ("(display: grid)", "selector(:has(a))",
/// "not (x: y) or (a: b)"). Text that isn't a condition is tried as one in parentheses, as
/// `CSS.supports` does.
fn css_supports(condition: &str) -> bool {
    use style::stylesheets::supports_rule::SupportsCondition;
    let url = style::stylesheets::UrlExtraData::from(url::Url::parse("about:blank").expect("static URL"));
    let context = style::parser::ParserContext::new(
        style::stylesheets::Origin::Author,
        &url,
        Some(style::stylesheets::CssRuleType::Style),
        style_traits::ParsingMode::DEFAULT,
        style::context::QuirksMode::NoQuirks,
        std::borrow::Cow::Owned(style::stylesheets::Namespaces::default()),
        None,
        None,
        Default::default(),
    );
    let eval = |text: &str| {
        let mut input = cssparser::ParserInput::new(text);
        let mut parser = cssparser::Parser::new(&mut input);
        parser.parse_entirely(SupportsCondition::parse).ok().map(|c| c.eval(&context))
    };
    eval(condition).or_else(|| eval(&format!("({condition})"))).unwrap_or(false)
}

/// The script every runtime starts with: `Intl` (engines here come without it), the host-call
/// table, `dom.js`, then IndexedDB (`idb.js`).
pub fn bootstrap() -> String {
    let table: Vec<String> = OP_TABLE.iter().map(|(name, n)| format!("{name}:{n}")).collect();
    let zone: String = local_time_zone().chars().filter(|c| c.is_ascii_alphanumeric() || "/_+-".contains(*c)).collect();
    format!(
        "globalThis.__intlHost={{timeZone:\"{zone}\"}};\n{}\nglobalThis.__OPS={{{}}};\n{}\n{}",
        include_str!("intl.js"),
        table.join(","),
        include_str!("dom.js"),
        include_str!("idb.js")
    )
}

/// The machine's time zone by name ("Europe/Berlin"), as far as it can be told without extra
/// libraries; `UTC` otherwise. (The engine does the actual local-time arithmetic.)
fn local_time_zone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() && !tz.starts_with('/') {
            return tz.to_owned();
        }
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|path| path.to_str().and_then(|p| p.split("zoneinfo/").nth(1)).map(str::to_owned))
        .or_else(|| std::fs::read_to_string("/etc/timezone").ok().map(|s| s.trim().to_owned()))
        .filter(|zone| !zone.is_empty())
        .unwrap_or_else(|| "UTC".into())
}

/// URL host calls, the same for every host. `[href, protocol, host, hostname, port, pathname,
/// search, hash, origin, username, password]` joined by newlines.
pub fn pack_url(url: &url::Url) -> String {
    let host = match (url.host_str(), url.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_owned(),
        _ => String::new(),
    };
    [
        url.as_str().to_owned(),
        format!("{}:", url.scheme()),
        host,
        url.host_str().unwrap_or("").to_owned(),
        url.port().map(|p| p.to_string()).unwrap_or_default(),
        url.path().to_owned(),
        url.query().filter(|q| !q.is_empty()).map(|q| format!("?{q}")).unwrap_or_default(),
        url.fragment().filter(|f| !f.is_empty()).map(|f| format!("#{f}")).unwrap_or_default(),
        url.origin().ascii_serialization(),
        url.username().to_owned(),
        url.password().unwrap_or("").to_owned(),
    ]
    .join("\n")
}

/// `URL_PARSE` and `URL_SET`.
pub fn url_call(op: u32, args: &[Value]) -> Value {
    let text = |i: usize| args.get(i).and_then(Value::str);
    let parsed = match op {
        op::URL_PARSE => match text(1) {
            Some(base) => url::Url::parse(base).ok().and_then(|b| b.join(text(0)?).ok()),
            None => text(0).and_then(|href| url::Url::parse(href).ok()),
        },
        _ => text(0).and_then(|href| url::Url::parse(href).ok()).and_then(|mut url| {
            let value = text(2)?;
            let ok = match text(1)? {
                "protocol" => url.set_scheme(value.trim_end_matches(':')).is_ok(),
                "host" => {
                    url.set_host(Some(value.split(':').next()?)).is_ok()
                        && value.split_once(':').is_none_or(|(_, p)| url.set_port(p.parse().ok()).is_ok())
                }
                "hostname" => url.set_host(Some(value)).is_ok(),
                "port" => url.set_port(if value.is_empty() { None } else { value.parse().ok() }).is_ok(),
                "pathname" => {
                    url.set_path(value);
                    true
                }
                "search" => {
                    let q = value.trim_start_matches('?');
                    url.set_query(if q.is_empty() { None } else { Some(q) });
                    true
                }
                "hash" => {
                    let f = value.trim_start_matches('#');
                    url.set_fragment(if f.is_empty() { None } else { Some(f) });
                    true
                }
                "username" => url.set_username(value).is_ok(),
                "password" => url.set_password(if value.is_empty() { None } else { Some(value) }).is_ok(),
                _ => false,
            };
            ok.then_some(url)
        }),
    };
    parsed.map(|u| Value::Str(pack_url(&u))).unwrap_or(Value::Null)
}

/// Answers host calls for a script that runs outside any page (the engine checks do).
struct NoPage(std::time::Instant);

impl Host for NoPage {
    fn call(&mut self, op: u32, args: &[Value]) -> Result<Value, String> {
        Ok(match op {
            op::NOW => Value::Num(self.0.elapsed().as_secs_f64() * 1000.0),
            op::WAKE | op::NAVIGATE | op::SET_LOCATION => Value::Undefined,
            op::LOCATION => Value::Str("about:blank".into()),
            op::URL_PARSE | op::URL_SET => url_call(op, args),
            op::USER_AGENT => Value::Str(crate::net::USER_AGENT.into()),
            op::ROOT => Value::Null,
            op::IN_WORKER => Value::Bool(false),
            _ => return Err("this script has no page".into()),
        })
    }
}

/// Scripts get at most this much memory.
pub const MEMORY_LIMIT: usize = 256 * 1024 * 1024;

/// One JavaScript world: its globals live as long as it does.
pub trait Runtime {
    /// Runs a classic script, then every promise job it queued.
    fn eval(&mut self, name: &str, source: &str) -> Result<(), JsError>;

    /// Runs an ES module whose address is `url`, with the modules it imports (asked of the
    /// [`Host`]), then every promise job that queued. A module still waiting on a top-level
    /// `await` when this returns is not an error.
    fn eval_module(&mut self, _url: &str, _source: &str) -> Result<(), JsError> {
        Err(JsError::Thrown("This JavaScript engine cannot load ES modules yet".into()))
    }

    /// How much memory the engine holds for this runtime (bytes, and live objects), if it says.
    fn memory(&self) -> Option<(usize, usize)> {
        None
    }
}

/// A JavaScript engine Lineal can be built with.
#[derive(Clone, Copy)]
pub struct Engine {
    pub name: &'static str,
    pub create: fn() -> Result<Box<dyn Runtime>, String>,
    /// Whether [`Runtime::eval_module`] works.
    pub modules: bool,
    /// Whether the engine can lend Rust's bytes to scripts as an ArrayBuffer (the natives
    /// `__hostBuffer` and `__hostDetach`), which WebAssembly memories need.
    pub wasm: bool,
}

/// The engine compiled into this package, if any.
pub fn builtin() -> Option<Engine> {
    #[cfg(feature = "js-quickjs")]
    return Some(quickjs::ENGINE);
    #[cfg(not(feature = "js-quickjs"))]
    None
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsError {
    /// The script threw, or didn't parse: the page's own problem, and the runtime carries on.
    Thrown(String),
    /// The engine itself failed. The runtime is unusable afterwards (the browser is fine).
    Crashed(String),
}

impl std::fmt::Display for JsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsError::Thrown(m) => write!(f, "{m}"),
            JsError::Crashed(m) => write!(f, "JavaScript engine failure: {m}"),
        }
    }
}

/// One `console.*` call from a script.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsoleLine {
    pub level: &'static str,
    pub text: String,
}

thread_local! {
    // Engine callbacks are plain function pointers, so what scripts hand to Rust is collected
    // per thread (a runtime never leaves the thread it was made on).
    static CONSOLE: RefCell<Vec<ConsoleLine>> = const { RefCell::new(Vec::new()) };
    // The host of the script running right now; see `with_host`.
    static HOST: Cell<Option<*mut (dyn Host + 'static)>> = const { Cell::new(None) };
    static IN_ENGINE: Cell<bool> = const { Cell::new(false) };
    /// Whether a contained panic's report carries a backtrace (see [`contain_traced`]).
    static BACKTRACES: Cell<bool> = const { Cell::new(false) };
    // Memory that scripts may see as an ArrayBuffer: id -> (address, length). See
    // `set_external_buffer`.
    static EXTERNAL: RefCell<std::collections::HashMap<u64, (usize, usize)>> = RefCell::new(std::collections::HashMap::new());
    // Set to make the script running on this thread stop where it is; see `interrupt_when`.
    static INTERRUPT: RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const { RefCell::new(None) };
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `f` (which evaluates scripts) with `host` answering their host calls.
pub fn with_host<R>(host: &mut dyn Host, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<*mut (dyn Host + 'static)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOST.set(self.0);
        }
    }
    // SAFETY: the pointer is only dereferenced by `host_call` on this thread while `f` runs,
    // i.e. while the `&mut` borrow it came from is alive, and `Restore` removes it afterwards
    // (also on unwinding). The lifetime is erased only to fit the thread-local's type.
    let ptr: *mut (dyn Host + '_) = host;
    let ptr: *mut (dyn Host + 'static) = unsafe { std::mem::transmute(ptr) };
    let _restore = Restore(HOST.replace(Some(ptr)));
    f()
}

/// Makes `len` bytes at `ptr` available to scripts on this thread as the ArrayBuffer `id` (a
/// WebAssembly memory). The bytes must stay where they are until this is called again for `id`
/// and scripts have let go of the old buffer (`dom.js` detaches it), and until the runtime is
/// gone.
pub fn set_external_buffer(id: u64, ptr: *mut u8, len: usize) {
    EXTERNAL.with_borrow_mut(|map| map.insert(id, (ptr as usize, len)));
}

/// Buffer `id` is no more (its memory was freed): scripts can't make a new one of it.
pub fn forget_external_buffer(id: u64) {
    EXTERNAL.with_borrow_mut(|map| map.remove(&id));
}

/// For engine backends: where the bytes of external buffer `id` are.
pub fn external_buffer(id: u64) -> Option<(*mut u8, usize)> {
    EXTERNAL.with_borrow(|map| map.get(&id).map(|&(ptr, len)| (ptr as *mut u8, len)))
}

/// Scripts on this thread are to stop in their tracks once `flag` is set (a worker that was
/// terminated may be in the middle of a long computation). Engines that can be interrupted
/// ask [`interrupted`] now and then.
pub fn interrupt_when(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    INTERRUPT.set(Some(flag));
}

/// For engine backends: whether the script running on this thread should be abandoned.
pub fn interrupted() -> bool {
    INTERRUPT.with_borrow(|flag| flag.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)))
}

/// For engine backends: what their native `__host` function does with the values it was given.
pub fn host_call(op: u32, args: &[Value]) -> Result<Value, String> {
    if op == op::CONSOLE {
        let level = match args.first().and_then(Value::str) {
            Some("info") => "info",
            Some("warn") => "warn",
            Some("error") => "error",
            Some("debug") => "debug",
            _ => "log",
        };
        console_push(level, args.get(1).and_then(Value::str).unwrap_or("").to_owned());
        return Ok(Value::Undefined);
    }
    // The same for every page and for none: no need to ask the host.
    match op {
        op::RANDOM => {
            use ring::rand::SecureRandom;
            let n = args.first().and_then(Value::num).unwrap_or(0.0).clamp(0.0, 65536.0) as usize;
            let mut bytes = vec![0u8; n];
            ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| "no randomness available".to_string())?;
            return Ok(Value::Str(bytes.iter().map(|b| *b as char).collect()));
        }
        op::DIGEST => {
            let algorithm = match args.first().and_then(Value::str).unwrap_or("").to_ascii_uppercase().as_str() {
                "SHA-1" => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
                "SHA-256" => &ring::digest::SHA256,
                "SHA-384" => &ring::digest::SHA384,
                "SHA-512" => &ring::digest::SHA512,
                other => return Err(format!("Unrecognized digest algorithm '{other}'")),
            };
            let data: Vec<u8> =
                args.get(1).and_then(Value::str).unwrap_or("").chars().map(|c| c as u32 as u8).collect();
            let digest = ring::digest::digest(algorithm, &data);
            return Ok(Value::Str(digest.as_ref().iter().map(|b| *b as char).collect()));
        }
        op::AES_GCM => {
            use ring::aead;
            let bytes = |i: usize| -> Vec<u8> {
                args.get(i).and_then(Value::str).unwrap_or("").chars().map(|c| c as u32 as u8).collect()
            };
            let key = bytes(1);
            let algorithm = match key.len() {
                16 => &aead::AES_128_GCM,
                32 => &aead::AES_256_GCM,
                n => return Err(format!("AES-GCM keys of {} bits are not supported here", n * 8)),
            };
            let key = aead::LessSafeKey::new(aead::UnboundKey::new(algorithm, &key).map_err(|_| "bad AES-GCM key")?);
            let iv = bytes(2);
            let nonce =
                aead::Nonce::try_assume_unique_for_key(&iv).map_err(|_| "AES-GCM here takes a 96-bit (12-byte) iv")?;
            let aad = aead::Aad::from(bytes(3));
            let mut data = bytes(4);
            let out: &[u8] = if args.first().is_some_and(Value::truthy) {
                key.seal_in_place_append_tag(nonce, aad, &mut data).map_err(|_| "AES-GCM encryption failed")?;
                &data
            } else {
                key.open_in_place(nonce, aad, &mut data).map_err(|_| "The data could not be decrypted")?
            };
            return Ok(Value::Str(out.iter().map(|b| *b as char).collect()));
        }
        op::CSS_SUPPORTS => return Ok(Value::Bool(css_supports(args.first().and_then(Value::str).unwrap_or("")))),
        op::COMPRESS => {
            use std::io::{Read, Write};
            let data: Vec<u8> =
                args.get(2).and_then(Value::str).unwrap_or("").chars().map(|c| c as u32 as u8).collect();
            let format = args.first().and_then(Value::str).unwrap_or("");
            let mut out = Vec::new();
            let level = flate2::Compression::default();
            let done = if args.get(1).is_some_and(Value::truthy) {
                match format {
                    "gzip" => flate2::write::GzEncoder::new(&mut out, level).write_all(&data),
                    "deflate" => flate2::write::ZlibEncoder::new(&mut out, level).write_all(&data),
                    "deflate-raw" => flate2::write::DeflateEncoder::new(&mut out, level).write_all(&data),
                    other => return Err(format!("Unsupported compression format '{other}'")),
                }
            } else {
                // Decompressed size is bounded, so a small bomb cannot take all the memory.
                let limit = 256 * 1024 * 1024;
                match format {
                    "gzip" => {
                        flate2::read::MultiGzDecoder::new(&data[..]).take(limit).read_to_end(&mut out).map(|_| ())
                    }
                    "deflate" => {
                        flate2::read::ZlibDecoder::new(&data[..]).take(limit).read_to_end(&mut out).map(|_| ())
                    }
                    "deflate-raw" => {
                        flate2::read::DeflateDecoder::new(&data[..]).take(limit).read_to_end(&mut out).map(|_| ())
                    }
                    other => return Err(format!("Unsupported compression format '{other}'")),
                }
            };
            done.map_err(|e| format!("The data could not be (de)compressed: {e}"))?;
            return Ok(Value::Str(out.iter().map(|b| *b as char).collect()));
        }
        op::HMAC => {
            let algorithm = match args.first().and_then(Value::str).unwrap_or("").to_ascii_uppercase().as_str() {
                "SHA-1" => ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
                "SHA-256" => ring::hmac::HMAC_SHA256,
                "SHA-384" => ring::hmac::HMAC_SHA384,
                "SHA-512" => ring::hmac::HMAC_SHA512,
                other => return Err(format!("Unrecognized hash '{other}' for HMAC")),
            };
            let bytes = |i: usize| -> Vec<u8> {
                args.get(i).and_then(Value::str).unwrap_or("").chars().map(|c| c as u32 as u8).collect()
            };
            let tag = ring::hmac::sign(&ring::hmac::Key::new(algorithm, &bytes(1)), &bytes(2));
            return Ok(Value::Str(tag.as_ref().iter().map(|b| *b as char).collect()));
        }
        op::PBKDF2 => {
            let bytes = |i: usize| -> Vec<u8> {
                args.get(i).and_then(Value::str).unwrap_or("").chars().map(|c| c as u32 as u8).collect()
            };
            let number = |i: usize| args.get(i).and_then(Value::num).unwrap_or(0.0);
            let algorithm = match args.first().and_then(Value::str).unwrap_or("").to_ascii_uppercase().as_str() {
                "SHA-1" => ring::pbkdf2::PBKDF2_HMAC_SHA1,
                "SHA-256" => ring::pbkdf2::PBKDF2_HMAC_SHA256,
                "SHA-384" => ring::pbkdf2::PBKDF2_HMAC_SHA384,
                "SHA-512" => ring::pbkdf2::PBKDF2_HMAC_SHA512,
                other => return Err(format!("Unrecognized hash '{other}' for PBKDF2")),
            };
            // A page decides the amount of work; this bounds how long one call can hold things up.
            let iterations = number(3);
            if !(1.0..=10_000_000.0).contains(&iterations) {
                return Err("PBKDF2 takes between 1 and 10,000,000 iterations here".into());
            }
            let iterations = std::num::NonZeroU32::new(iterations as u32).ok_or("PBKDF2 needs iterations")?;
            let mut key = vec![0u8; number(4).clamp(0.0, 4096.0) as usize];
            ring::pbkdf2::derive(algorithm, iterations, &bytes(2), &bytes(1), &mut key);
            return Ok(Value::Str(key.iter().map(|b| *b as char).collect()));
        }
        _ => {}
    }
    with_current_host(|host| host.call(op, args))
        .unwrap_or_else(|| {
            thread_local!(static START: std::time::Instant = std::time::Instant::now());
            NoPage(START.with(|s| *s)).call(op, args)
        })
        // Which call it was helps tell where a page's script went wrong.
        .map_err(|why| match OP_TABLE.iter().find(|&&(_, n)| n == op) {
            Some((name, _)) if why.starts_with("host call:") => format!("{why} ({name})"),
            _ => why,
        })
}

pub(crate) fn console_push(level: &'static str, text: String) {
    CONSOLE.with_borrow_mut(|c| {
        // A script logging in a loop must not eat the machine's memory.
        if c.len() < 10_000 {
            c.push(ConsoleLine { level, text });
        }
    });
}

/// Everything scripts logged on this thread since the last call.
pub fn take_console() -> Vec<ConsoleLine> {
    CONSOLE.with_borrow_mut(std::mem::take)
}

/// Makes panics that happen inside an engine silent (they are caught and reported as
/// [`JsError::Crashed`]); any other panic still reaches the hook that was installed before.
/// Call again after anything else replaces the panic hook.
pub fn install_panic_filter() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if IN_ENGINE.get() {
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            let place = info.location().map(|l| format!(" ({}:{})", l.file(), l.line())).unwrap_or_default();
            let trace = if BACKTRACES.get() {
                format!("\n{}", std::backtrace::Backtrace::force_capture())
            } else {
                String::new()
            };
            LAST_PANIC.set(Some(format!("{message}{place}{trace}")));
        } else {
            previous(info);
        }
    }));
}

/// For engine backends written in Rust: runs engine code, turning a panic inside it into an error
/// instead of ending the process. Only works in builds whose panics unwind.
pub fn contain<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let was = IN_ENGINE.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    IN_ENGINE.set(was);
    result.map_err(|_| LAST_PANIC.take().unwrap_or_else(|| "panic".into()))
}

/// [`contain`], with a backtrace in the report: for bugs to be found from a user's log.
pub fn contain_traced<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let was = BACKTRACES.replace(true);
    let result = contain(f);
    BACKTRACES.set(was);
    result
}

#[cfg(test)]
mod contain_tests {
    #[test]
    fn a_contained_panic_is_reported_with_where_it_happened() {
        super::install_panic_filter();
        let report = super::contain_traced(|| -> u8 { panic!("deliberate") }).unwrap_err();
        assert!(report.starts_with("deliberate ("), "{report}");
        assert!(report.contains("contain_tests"), "the backtrace names the function: {report}");
        assert_eq!(super::contain(|| 7), Ok(7));
    }
}

#[cfg(test)]
mod table_tests {
    #[test]
    fn host_calls_have_numbers_of_their_own() {
        let mut seen = std::collections::HashMap::new();
        for (name, n) in super::OP_TABLE {
            if let Some(other) = seen.insert(n, name) {
                panic!("{name} and {other} are both host call {n}");
            }
        }
    }
}

#[cfg(all(test, feature = "js-quickjs"))]
mod tests {
    #[test]
    fn quickjs_passes_the_conformance_checks() {
        let failures = super::conformance::run(&super::quickjs::ENGINE);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn quickjs_passes_the_page_checks() {
        let failures = super::conformance::run_pages(&super::quickjs::ENGINE);
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
