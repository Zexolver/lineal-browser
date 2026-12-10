//! Lineal: a lightweight web browser for the terminal.
//!
//! The program lives in this library so that builds with different JavaScript engines (see
//! [`js`]) can share all of it; `main.rs` only picks the engine.

mod app;
mod blocker;
mod cache;
mod editor;
mod engine;
mod fetch;
mod idfont;
pub mod js;
mod net;
mod pages;
mod paint;
mod profile;
mod script;
mod storage;
mod swatch;
mod ui;
mod wasm;
mod websocket;
mod worker;

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, EventStream,
};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::net::{Outcome, Request};

const USAGE: &str = "\
Lineal - a lightweight web browser for the terminal

Usage: lineal [options] [URL | file | search terms...]

Options:
  -d, --dump         render the page and print it as plain text
      --dump-html    render the page and print it as an HTML file of terminal cells
  -s, --source       print the page source
  -w, --width N      columns for --dump (default: terminal width or 100)
  -p, --profile NAME use a separate profile (own cookies); default: `default`
  -c, --container NAME  use a container inside the profile (own cookies); default: `default`
      --private      keep nothing on disk (no profile)
      --no-blocking  don't block ads and trackers
      --console      with --dump: also print everything the page's scripts log
      --log FILE     in the browser: add everything the pages' scripts log to FILE
      --smooth       blend colours at the edges of shapes (default: each cell takes the colour
                     covering most of it, so nothing comes out faint)
      --js CODE      run CODE in the page (for debugging pages): with --dump once it has
                     loaded, in the browser as soon as the first page is built
      --update-filters  download the ad-blocking filter lists now, then exit
  -h, --help         show this help
  -V, --version      show the version

Environment:
  LINEAL_SEARCH      search URL template, %s is replaced by the query
  LINEAL_HOME        start page when no URL is given (default about:home)
  LINEAL_READ_ONLY   if set, send sites nothing that could change anything: only GET/HEAD
                     requests, and on WebSockets only `op` 1, 2 and 6 (connect, heartbeat)

Press F1 inside Lineal for keys.";

/// `LINEAL_READ_ONLY`: send sites only reads (for looking at a real account while debugging,
/// with no chance of a script posting, reacting, marking read or changing a setting).
pub fn read_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LINEAL_READ_ONLY").is_some_and(|v| !v.is_empty()))
}

/// Whether a request with this method may go out (see [`read_only`]).
pub fn may_send(method: &str) -> bool {
    !read_only() || matches!(method.to_ascii_uppercase().as_str(), "GET" | "HEAD")
}

#[derive(PartialEq)]
enum Output {
    Browser,
    Text,
    Html,
    Source,
}

struct Args {
    input: String,
    output: Output,
    width: Option<usize>,
    profile: Option<String>,
    container: Option<String>,
    private: bool,
    blocking: bool,
    update_filters: bool,
    console: bool,
    js: Option<String>,
    log: Option<std::path::PathBuf>,
}

fn parse_args(engine: Option<&js::Engine>) -> Result<Args, String> {
    let mut args = Args {
        input: String::new(),
        output: Output::Browser,
        width: None,
        profile: None,
        container: None,
        private: false,
        blocking: true,
        update_filters: false,
        console: false,
        js: None,
        log: None,
    };
    let mut words = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                match engine {
                    Some(e) => println!("lineal {} (JavaScript: {})", env!("CARGO_PKG_VERSION"), e.name),
                    None => println!("lineal {} (no JavaScript)", env!("CARGO_PKG_VERSION")),
                }
                std::process::exit(0);
            }
            // Developer tool while JavaScript support is being built: run a script file with
            // this build's engine and print what it logs.
            "--eval-js" => {
                let path = it.next().ok_or("--eval-js needs a file")?;
                let engine = engine.ok_or("this build of Lineal has no JavaScript engine")?;
                std::process::exit(eval_js(engine, &path));
            }
            "-d" | "--dump" => args.output = Output::Text,
            "--dump-html" => args.output = Output::Html,
            "-s" | "--source" => args.output = Output::Source,
            "-w" | "--width" => {
                let n = it.next().ok_or("--width needs a number")?;
                args.width = Some(n.parse().map_err(|_| format!("bad width: {n}"))?);
            }
            "-p" | "--profile" => args.profile = Some(it.next().ok_or("--profile needs a name")?),
            "-c" | "--container" => args.container = Some(it.next().ok_or("--container needs a name")?),
            "--console" => args.console = true,
            "--js" => args.js = Some(it.next().ok_or("--js needs some code")?),
            "--log" => args.log = Some(it.next().ok_or("--log needs a file")?.into()),
            "--smooth" => paint::SMOOTH.store(true, std::sync::atomic::Ordering::Relaxed),
            "--no-blocking" => args.blocking = false,
            "--update-filters" => args.update_filters = true,
            "--private" => args.private = true,
            "--" => words.extend(it.by_ref()),
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option: {s}")),
            _ => words.push(a),
        }
    }
    if args.private && (args.profile.is_some() || args.container.is_some()) {
        return Err("--private cannot be combined with --profile or --container".into());
    }
    args.input = words.join(" ");
    Ok(args)
}

/// `--eval-js FILE`: evaluates the file, prints `console.*` output, returns the exit code.
fn eval_js(engine: &js::Engine, path: &str) -> i32 {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lineal: {path}: {e}");
            return 2;
        }
    };
    js::install_panic_filter();
    let result = (engine.create)().map_err(js::JsError::Crashed).and_then(|mut rt| rt.eval(path, &source));
    for line in js::take_console() {
        match line.level {
            "log" => println!("{}", line.text),
            level => println!("[{level}] {}", line.text),
        }
    }
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("lineal: {e}");
            1
        }
    }
}

/// The whole program. `engine` is the JavaScript engine this build carries, if any.
pub fn run_cli(engine: Option<js::Engine>) -> ExitCode {
    let args = match parse_args(engine.as_ref()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lineal: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let search =
        std::env::var("LINEAL_SEARCH").ok().filter(|s| s.contains("%s")).unwrap_or(pages::DEFAULT_SEARCH.into());
    let input =
        if args.input.is_empty() { std::env::var("LINEAL_HOME").unwrap_or_default() } else { args.input.clone() };
    let req = app::resolve_input(&input, &search);

    if args.update_filters {
        return match runtime_for_update() {
            Ok(rt) => match rt.block_on(update_filters()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("lineal: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("lineal: {e}");
                ExitCode::FAILURE
            }
        };
    }
    // The browser uses the `default` profile unless told otherwise; dumps stay ephemeral unless
    // a profile or container is named, so scripts and benchmarks start from a clean slate.
    let named = args.profile.is_some() || args.container.is_some();
    let profile = if args.private {
        Ok(profile::Profile::ephemeral())
    } else if let Some(name) = &args.profile {
        profile::Profile::open(name)
    } else if args.output == Output::Browser || named {
        profile::Profile::open(profile::DEFAULT_PROFILE)
    } else {
        Ok(profile::Profile::ephemeral())
    };
    let profile = match profile {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lineal: {e}");
            return ExitCode::FAILURE;
        }
    };

    let container = args.container.clone().unwrap_or_else(|| profile::DEFAULT_CONTAINER.into());

    // Two helper threads do the network's work, so the main thread (the interface, layout and
    // scripts) can wait on a fetch when a script needs one right now.
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("lineal: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = match args.output {
        Output::Browser => runtime
            .block_on(run(
                req,
                search,
                profile,
                &container,
                args.blocking,
                engine,
                Debugging { js: args.js.clone(), log: args.log.clone() },
            ))
            .map_err(|e| e.to_string()),
        _ => runtime.block_on(dump(req, &search, &args, profile, &container, engine)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lineal: {e}");
            ExitCode::FAILURE
        }
    }
}

fn runtime_for_update() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

/// Where the reports of bugs Lineal survived go: `crash.log` in the data folder.
pub fn crash_log_path() -> Option<std::path::PathBuf> {
    profile::data_root().map(|d| d.join("crash.log"))
}

/// Adds a report to [`crash_log_path`] (with the version, to tell reports apart).
pub(crate) fn crash_log(report: &str) {
    let Some(path) = crash_log_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(file, "--- lineal {} at {when} (unix time)\n{report}\n", env!("CARGO_PKG_VERSION"));
    }
}

/// Help for debugging pages in the browser: `--js` and `--log`.
struct Debugging {
    js: Option<String>,
    log: Option<std::path::PathBuf>,
}

async fn run(
    start: Request,
    search: String,
    profile: profile::Profile,
    container: &str,
    blocking: bool,
    js: Option<js::Engine>,
    debugging: Debugging,
) -> io::Result<()> {
    let mut log = match debugging.log {
        Some(path) => Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?,
        ),
        None => None,
    };
    let jar = profile.cookie_jar(container).map_err(io::Error::other)?;
    let cache = profile.http_cache(container).map_err(io::Error::other)?;
    let blocker = Arc::new(if blocking { blocker::Blocker::loading() } else { blocker::Blocker::disabled() });
    if blocking {
        start_blocking(blocker.clone());
    }
    let mut client = net::client(jar.clone(), cache, blocker).map_err(io::Error::other)?;
    client.storage = profile.web_storage(container).map_err(io::Error::other)?;
    let storage = client.storage.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    // ratatui's hook (installed by `init`) restores the screen, then runs this one.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
        previous(info);
    }));
    let mut terminal = ratatui::init();
    crossterm::execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    // (After ratatui's hook: panics the browser survives must not print over the screen.)
    js::install_panic_filter();

    let mut app = app::App::new(client, tx, search, js);
    app.startup_js = debugging.js;
    let size = terminal.size()?;
    app.set_viewport(0, 2, size.width as usize, size.height.saturating_sub(2) as usize);
    app.navigate(start);
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut save_tick = tokio::time::interval(Duration::from_secs(5));
    // Events update state right away; the (comparatively expensive) repaint happens at most once
    // per frame, so a burst of mouse moves doesn't queue up dozens of paints.
    const FRAME: Duration = Duration::from_millis(25);
    let mut last_draw = Instant::now() - FRAME;
    let mut pending = true;
    let result = loop {
        if pending && last_draw.elapsed() >= FRAME {
            if let Err(e) = terminal.draw(|f| ui::draw(f, &mut app)) {
                break Err(e);
            }
            last_draw = Instant::now();
            pending = false;
        }
        let wait = FRAME.saturating_sub(last_draw.elapsed());
        tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(ev)) => {
                    app.on_event(ev);
                    pending = true;
                }
                Some(Err(e)) => break Err(e),
                None => break Ok(()),
            },
            Some(msg) = rx.recv() => {
                app.on_msg(msg);
                while let Ok(msg) = rx.try_recv() {
                    app.on_msg(msg);
                }
                pending = true;
            }
            _ = tokio::time::sleep(wait), if pending => {}
            // The page's timers. Never sooner than a few milliseconds apart, so a script that
            // re-arms a zero-delay timer forever cannot spin the processor.
            _ = tokio::time::sleep(app.script_wake().unwrap_or_default().max(Duration::from_millis(4))), if app.script_wake().is_some() => {
                // (Changes to the page itself arrive as a redraw message.)
                pending |= app.run_scripts();
            }
            _ = save_tick.tick() => {
                let _ = jar.save();
                let _ = storage.save();
            }
            _ = tick.tick(), if app.loading.is_some() || app.message.is_some() => {
                if app.message.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(5)) {
                    app.message = None;
                }
                pending = true;
            }
        }
        // A page copied something: the terminal puts it on the clipboard (OSC 52, which most
        // terminals understand; at most 100 kB of text).
        if let Some(text) = app.clipboard.take() {
            let mut cut = text.as_str();
            while cut.len() > 100_000 {
                cut = &cut[..cut.floor_char_boundary(100_000)];
            }
            let _ = crossterm::execute!(
                io::stdout(),
                crossterm::style::Print(format!("\x1b]52;c;{}\x07", base64(cut.as_bytes())))
            );
        }
        // What scripts logged: to the --log file, or nowhere (rather than piling up).
        let lines = js::take_console();
        if let Some(file) = &mut log {
            for line in lines {
                let _ = writeln!(file, "[{}] {}", line.level, line.text);
            }
        }
        if app.quit {
            break Ok(());
        }
    };
    let _ = jar.save();
    let _ = storage.save();
    let _ = crossterm::execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    result
}

/// Loads the filter lists in the background, then keeps them up to date: missing or old lists
/// are downloaded and the blocker reloads. Never delays the UI.
fn start_blocking(blocker: Arc<blocker::Blocker>) {
    let Some(dir) = blocker::filters_dir() else {
        // Runs detached: nothing waits for the (empty) load.
        drop(tokio::task::spawn_blocking(move || blocker.load_from(std::path::Path::new(""))));
        return;
    };
    tokio::spawn(async move {
        let dir2 = dir.clone();
        let b = blocker.clone();
        let _ = tokio::task::spawn_blocking(move || b.load_from(&dir2)).await;
        let updated = blocker::update_lists(&dir, blocker::MAX_AGE, false).await;
        if updated.iter().any(|(_, u)| matches!(u, blocker::Update::Downloaded(_))) {
            let _ = tokio::task::spawn_blocking(move || blocker.load_from(&dir)).await;
        }
    });
}

/// `--update-filters`: download every list now and say what happened.
async fn update_filters() -> Result<(), String> {
    let dir = blocker::filters_dir().ok_or("cannot find a data folder (set LINEAL_DATA)")?;
    let mut failed = false;
    for (name, result) in blocker::update_lists(&dir, blocker::MAX_AGE, true).await {
        match result {
            blocker::Update::Downloaded(bytes) => println!("{name}: {}", app::human_size(bytes as u64)),
            blocker::Update::UpToDate => println!("{name}: up to date"),
            blocker::Update::Failed(e) => {
                failed = true;
                println!("{name}: FAILED ({e})");
            }
        }
    }
    println!("filters folder: {}", dir.display());
    if failed { Err("some lists could not be downloaded".into()) } else { Ok(()) }
}

/// `--dump`, `--dump-html`, `--source`: load one page, wait for its stylesheets, print it.
async fn dump(
    mut req: Request,
    search: &str,
    args: &Args,
    profile: profile::Profile,
    container: &str,
    js: Option<js::Engine>,
) -> Result<(), String> {
    let (width, output, blocking, console) = (args.width, &args.output, args.blocking, args.console);
    let jar = profile.cookie_jar(container)?;
    let cache = profile.http_cache(container)?;
    // A dump uses whatever lists are on disk, loaded up front so the output reflects them.
    let blocker = Arc::new(if blocking { blocker::Blocker::loading() } else { blocker::Blocker::disabled() });
    if blocking {
        match blocker::filters_dir() {
            Some(dir) => {
                blocker.load_from(&dir);
            }
            None => {
                blocker.load_from(std::path::Path::new(""));
            }
        }
    }
    let mut client = net::client(jar.clone(), cache, blocker.clone()).map_err(|e| e.to_string())?;
    client.storage = profile.web_storage(container)?;
    let cols = width.or_else(|| crossterm::terminal::size().ok().map(|(w, _)| w as usize)).unwrap_or(100);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let engine = engine::Engine::new(client.clone(), tx).with_js(js, true);
    let mut out = io::stdout().lock();
    // A page's scripts may send the browser elsewhere (`location.replace(...)`); follow that a
    // few times, as the browser itself would.
    let mut hops = 0;
    let mut page = loop {
        let doc = loop {
            if pages::is_internal(&req.url) {
                match pages::about(&req.url, search) {
                    pages::About::Page(doc) => break doc,
                    pages::About::Redirect(url) => req = Request::get(url),
                }
                continue;
            }
            match net::fetch(&client, &req).await? {
                Outcome::Doc(doc) => break doc,
                Outcome::Downloaded { path, bytes } => {
                    eprintln!("Downloaded {} ({})", path.display(), app::human_size(bytes));
                    return Ok(());
                }
            }
        };
        let _ = jar.save();
        if *output == Output::Source {
            return out.write_all(doc.text.as_bytes()).map_err(|e| e.to_string());
        }
        let html = if doc.is_html() { doc.text.clone() } else { pages::plain_text(&doc.text) };
        let mut page = engine.page(&html, &doc.url, cols, 50);
        settle(&engine, &mut page, &mut rx).await;
        match page.take_script_navigation() {
            Some((url, _)) if hops < 5 => {
                hops += 1;
                if console {
                    eprintln!("lineal: [info] the page went on to {url}");
                }
                req = Request::get(url);
            }
            _ => break page,
        }
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    if let Some(code) = &args.js {
        page.run_script(code);
        // What the snippet set off (a click's effects, say) gets to play out too.
        settle(&engine, &mut page, &mut rx).await;
    }
    for line in js::take_console() {
        if console || matches!(line.level, "error" | "warn") {
            eprintln!("lineal: [{}] {}", line.level, line.text);
        }
    }
    for error in page.script_errors().iter().filter(|e| e.starts_with("internal") || e.starts_with("JavaScript engine"))
    {
        eprintln!("lineal: {error}");
    }
    for notice in page.take_script_notices() {
        eprintln!("lineal: {notice}");
    }
    if blocker.blocked() > 0 {
        eprintln!("lineal: blocked {} ad/tracker request(s)", blocker.blocked());
    }
    if console {
        let (js, nodes) = page.memory();
        if let Some((bytes, objects)) = js {
            eprintln!(
                "lineal: [debug] JavaScript heap {:.1} MB, {objects} objects; {nodes} document nodes",
                bytes as f64 / 1048576.0
            );
        }
    }
    // What the page's scripts kept (cookies they set, `localStorage`).
    let _ = jar.save();
    let _ = client.storage.save();
    let mut grid = page.paint_full(5000);
    if *output == Output::Html {
        // The colours of the avatars and icons painted (see `swatch`), asked for just now.
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.pending() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        grid = page.paint_full(5000);
    }
    let text = match output {
        Output::Html => grid_html(&grid),
        _ => grid.text(),
    };
    out.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

/// Lets a page come to rest: waits for what it asks of the network, lets its timers run, and
/// goes round again if those timers asked for more (an app fetching its next piece). Page time
/// passes at the real pace while the network is busy, so timers and requests interleave as they
/// would live; once it is quiet, two more (virtual) seconds pass. Stops early if the page asks
/// to go elsewhere.
async fn settle(engine: &engine::Engine, page: &mut engine::Page, rx: &mut mpsc::UnboundedReceiver<app::Msg>) {
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut last = Instant::now();
    let mut quiet_ms = 0.0;
    while Instant::now() < deadline && !page.script_navigation_pending() {
        if engine.pending() > 0 || !page.scripts_idle() {
            let next = tokio::time::timeout(Duration::from_millis(20), rx.recv()).await;
            if let Ok(Some(app::Msg::Script { page: id, event })) = next
                && id == page.id()
            {
                page.script_event(event);
            }
            page.pass_script_time(last.elapsed().as_secs_f64() * 1000.0);
            last = Instant::now();
            quiet_ms = 0.0;
            continue;
        }
        // Answers that arrived while nothing seemed pending. With WebSockets open, more can come
        // at any time: the quiet stretch is waited out for real then.
        let wait = if page.live_sockets() > 0 { Duration::from_millis(100) } else { Duration::ZERO };
        let mut first = tokio::time::timeout(wait, rx.recv()).await.ok().flatten();
        while let Some(msg) = first.take().or_else(|| rx.try_recv().ok()) {
            if let app::Msg::Script { page: id, event } = msg
                && id == page.id()
            {
                page.script_event(event);
            }
        }
        if quiet_ms >= 2000.0 {
            break;
        }
        page.pass_script_time(100.0);
        quiet_ms += 100.0;
        last = Instant::now();
    }
}

/// Standard base64 (for OSC 52).
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { TABLE[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// The rendered cells as HTML, colors included (handy for sharing or checking a rendering).
fn grid_html(grid: &paint::Grid) -> String {
    let mut out = String::from(
        "<!doctype html><html><body style='background:#222;margin:0'><pre style='font:16px/16px DejaVu Sans Mono,monospace;margin:0'>",
    );
    for row in 0..grid.rows {
        for col in 0..grid.cols {
            let c = grid.get(col, row);
            let mut extra = String::new();
            if c.attrs & paint::attr::BOLD != 0 {
                extra += ";font-weight:bold";
            }
            if c.attrs & paint::attr::UNDERLINE != 0 {
                extra += ";text-decoration:underline";
            }
            if c.attrs & paint::attr::ITALIC != 0 {
                extra += ";font-style:italic";
            }
            let ch = match c.ch {
                '<' => "&lt;".to_string(),
                '>' => "&gt;".into(),
                '&' => "&amp;".into(),
                _ => c.symbol(),
            };
            out += &format!(
                "<span style='color:rgb({},{},{});background:rgb({},{},{}){extra}'>{ch}</span>",
                c.fg[0], c.fg[1], c.fg[2], c.bg[0], c.bg[1], c.bg[2]
            );
        }
        out.push('\n');
    }
    out + "</pre></body></html>\n"
}

#[cfg(test)]
mod base64_tests {
    #[test]
    fn as_rfc_4648_has_it() {
        let cases = [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy"), ("é", "w6k=")];
        for (plain, encoded) in cases {
            assert_eq!(super::base64(plain.as_bytes()), encoded);
        }
    }
}
