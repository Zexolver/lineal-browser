//! Browser state: the current page, history, the address bar, and what keys and the mouse do.

use std::rc::Rc;
use std::time::Instant;

use blitz_traits::navigation::NavigationOptions;
use blitz_traits::net::{Body, EntryValue};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use keyboard_types::{Key, Modifiers};
use tokio::sync::mpsc::UnboundedSender;
use url::Url;

use crate::editor::{Edit, Editor};
use crate::engine::{Engine, Page};
use crate::net::{self, Document, Method, Outcome, Request};
use crate::pages::{self, About};
use crate::paint::Grid;

/// Keep the sources of this many history entries around each side of the current one.
const CACHED_ENTRIES: usize = 10;

pub enum Msg {
    Loaded {
        generation: u64,
        req: Request,
        push: bool,
        scroll: Option<f64>,
        result: Result<Outcome, String>,
    },
    /// A link was clicked or a form submitted inside the page.
    Navigate(NavigationOptions),
    /// A stylesheet or other resource arrived; the page needs a new layout.
    Redraw,
    /// Something page `page`'s scripts were waiting for arrived.
    Script {
        page: u64,
        event: crate::script::ScriptEvent,
    },
}

struct Entry {
    req: Request,
    scroll: f64,
    doc: Option<Rc<Document>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Selection {
    Cells((usize, usize), (usize, usize)),
    All,
}

pub enum Mode {
    Normal,
    /// Editing the address bar.
    Address(Editor),
}

pub struct Loading {
    pub url: String,
    pub since: Instant,
    task: tokio::task::AbortHandle,
}

/// Screen columns of the toolbar's clickable parts (set by the UI when drawing).
#[derive(Default, Clone)]
pub struct Toolbar {
    pub row: u16,
    pub back: (u16, u16),
    pub forward: (u16, u16),
    pub reload: (u16, u16),
    pub address: (u16, u16),
    /// The tab strip: its row, each tab's columns and its close button's column, and "+".
    pub tab_row: u16,
    pub tabs: Vec<(u16, u16, u16)>,
    pub new_tab: u16,
}

/// What one tab holds. The tab on screen keeps its state in `App` itself (most of the browser
/// only ever deals with that one); the others are parked here and swapped in when needed.
#[derive(Default)]
struct TabState {
    page: Option<Page>,
    url: Option<Url>,
    title: String,
    history: Vec<Entry>,
    index: usize,
    loading: Option<Loading>,
    generation: u64,
    hover: Option<Url>,
}

/// A tab as the tab strip shows it.
pub struct TabInfo {
    pub title: String,
    pub loading: Option<Instant>,
    pub current: bool,
}

pub struct App {
    client: crate::net::Http,
    tx: UnboundedSender<Msg>,
    engine: Engine,
    /// The current load's number (an answer for an older one is dropped).
    generation: u64,
    /// Load numbers are unique across tabs: an answer finds its tab by them.
    next_generation: u64,
    /// One slot per tab; the slot of the tab on screen is empty (its state is in `App`).
    tabs: Vec<Option<TabState>>,
    current: usize,
    pub page: Option<Page>,
    /// The URL shown in the address bar.
    pub url: Url,
    pub title: String,
    history: Vec<Entry>,
    index: usize,
    pub mode: Mode,
    pub loading: Option<Loading>,
    pub message: Option<(String, Instant)>,
    /// Link under the mouse pointer or focused, shown at the bottom like Firefox does.
    pub hover: Option<Url>,
    pub quit: bool,
    /// Asked "Quit Lineal?" and waiting for the answer (the next key).
    pub confirm_quit: bool,
    /// Text selected on screen with the mouse (page cells, where the drag started and where it
    /// is now), or the whole page (Ctrl+A).
    pub selection: Option<Selection>,
    /// Where a press on the page started, while the button is down.
    drag_from: Option<(usize, usize)>,
    /// Text to put on the system clipboard (the terminal does it; see `lib.rs`).
    pub clipboard: Option<String>,
    /// Content area on screen: x, y, columns, rows.
    pub viewport: (u16, u16, usize, usize),
    pub toolbar: Toolbar,
    grid: Option<Grid>,
    dirty: bool,
    search: String,
    /// `--js`: run in the first page built, as soon as it is.
    pub startup_js: Option<String>,
}

impl App {
    pub fn new(
        client: crate::net::Http,
        tx: UnboundedSender<Msg>,
        search: String,
        js: Option<crate::js::Engine>,
    ) -> App {
        let engine = Engine::new(client.clone(), tx.clone()).with_js(js, false);
        App {
            client,
            tx,
            engine,
            generation: 0,
            next_generation: 1,
            tabs: vec![None],
            current: 0,
            page: None,
            url: Url::parse("about:blank").unwrap(),
            title: String::new(),
            history: Vec::new(),
            index: 0,
            mode: Mode::Normal,
            loading: None,
            message: None,
            hover: None,
            quit: false,
            confirm_quit: false,
            selection: None,
            drag_from: None,
            clipboard: None,
            viewport: (0, 0, 80, 24),
            toolbar: Toolbar::default(),
            grid: None,
            dirty: true,
            search,
            startup_js: None,
        }
    }

    pub fn message(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), Instant::now()));
    }

    pub fn can_go_back(&self) -> bool {
        self.index > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.index + 1 < self.history.len()
    }

    /// Sets the content area; re-lays out the page if its size changed.
    pub fn set_viewport(&mut self, x: u16, y: u16, cols: usize, rows: usize) {
        if self.viewport != (x, y, cols, rows) {
            self.viewport = (x, y, cols, rows);
            if let Some(p) = &mut self.page {
                p.resize(cols, rows);
            }
            self.dirty = true;
        }
    }

    /// The painted page, repainting only when something changed.
    pub fn grid(&mut self) -> Option<&Grid> {
        if self.dirty || self.grid.is_none() {
            self.grid = self.page.as_mut().map(|p| p.paint());
            self.dirty = false;
            if let Some(p) = &self.page {
                let t = p.title();
                if !t.is_empty() {
                    self.title = t;
                }
            }
        }
        self.grid.as_ref()
    }

    pub fn scroll_fraction(&self) -> Option<(f64, f64)> {
        let (y, view, total) = self.page.as_ref()?.scroll_info();
        (total > view).then(|| (y / total, (y + view) / total))
    }

    // ---- navigation -----------------------------------------------------------------------

    pub fn navigate(&mut self, req: Request) {
        self.selection = None;
        self.load(req, true, None);
    }

    fn load(&mut self, mut req: Request, push: bool, scroll: Option<f64>) {
        self.mode = Mode::Normal;
        if pages::is_internal(&req.url) {
            match pages::about(&req.url, &self.search) {
                About::Redirect(url) => req = Request::get(url),
                About::Page(doc) => {
                    self.cancel();
                    self.show(req, Rc::new(doc), push, scroll, true);
                    return;
                }
            }
        }
        // Links to another part of the same page just scroll there.
        if push && req.method == Method::Get && self.loading.is_none() && self.page.is_some() {
            let (mut a, mut b) = (req.url.clone(), self.url.clone());
            a.set_fragment(None);
            b.set_fragment(None);
            if a == b
                && let Some(fragment) = req.url.fragment()
            {
                let fragment = fragment.to_string();
                self.save_scroll();
                let doc = self.history.get(self.index).and_then(|e| e.doc.clone());
                self.history.truncate(self.index + 1);
                self.history.push(Entry { req: req.clone(), scroll: 0.0, doc });
                self.index = self.history.len() - 1;
                self.url = req.url.clone();
                if let Some(p) = &mut self.page {
                    p.scroll_to_fragment(&fragment);
                }
                self.dirty = true;
                return;
            }
        }
        if !matches!(req.url.scheme(), "http" | "https" | "file") {
            self.message(format!("Lineal can't open {}: links", req.url.scheme()));
            return;
        }
        self.cancel();
        self.generation = self.fresh_generation();
        let (generation, tx, client, r) = (self.generation, self.tx.clone(), self.client.clone(), req.clone());
        let task = tokio::spawn(async move {
            let result = net::fetch(&client, &r).await;
            let _ = tx.send(Msg::Loaded { generation, req: r, push, scroll, result });
        });
        self.url = req.url.clone();
        self.loading = Some(Loading { url: req.url.to_string(), since: Instant::now(), task: task.abort_handle() });
    }

    fn cancel(&mut self) {
        if let Some(l) = self.loading.take() {
            l.task.abort();
            // Show the address of the page that's actually on screen again.
            if let Some(e) = self.history.get(self.index) {
                self.url = e.req.url.clone();
            }
        }
        self.generation = self.fresh_generation();
    }

    fn fresh_generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    // ---- tabs -----------------------------------------------------------------------------

    /// The tab on screen's state, taken out of `App` (which is left like a fresh tab).
    fn take_state(&mut self) -> TabState {
        TabState {
            page: self.page.take(),
            url: Some(std::mem::replace(&mut self.url, Url::parse("about:blank").expect("static URL"))),
            title: std::mem::take(&mut self.title),
            history: std::mem::take(&mut self.history),
            index: std::mem::take(&mut self.index),
            loading: self.loading.take(),
            generation: self.generation,
            hover: self.hover.take(),
        }
    }

    fn put_state(&mut self, state: TabState) {
        self.page = state.page;
        self.url = state.url.unwrap_or_else(|| Url::parse("about:blank").expect("static URL"));
        self.title = state.title;
        self.history = state.history;
        self.index = state.index;
        self.loading = state.loading;
        self.generation = state.generation;
        self.hover = state.hover;
        self.grid = None;
        self.dirty = true;
    }

    /// Runs `f` with tab `i` swapped in as if it were on screen, then puts things back.
    fn with_tab<R>(&mut self, i: usize, f: impl FnOnce(&mut App) -> R) -> R {
        if i == self.current {
            return f(self);
        }
        let parked = self.tabs[i].take().unwrap_or_default();
        let shown = self.take_state();
        self.put_state(parked);
        let result = f(self);
        let parked = self.take_state();
        self.put_state(shown);
        self.tabs[i] = Some(parked);
        result
    }

    pub fn tabs(&self) -> Vec<TabInfo> {
        (0..self.tabs.len())
            .map(|i| match self.tabs[i].as_ref() {
                Some(t) => {
                    TabInfo { title: t.title.clone(), loading: t.loading.as_ref().map(|l| l.since), current: false }
                }
                None => TabInfo {
                    title: self.title.clone(),
                    loading: self.loading.as_ref().map(|l| l.since),
                    current: true,
                },
            })
            .collect()
    }

    pub fn switch_tab(&mut self, i: usize) {
        if i == self.current || i >= self.tabs.len() {
            return;
        }
        self.selection = None;
        let shown = self.take_state();
        self.tabs[self.current] = Some(shown);
        let next = self.tabs[i].take().unwrap_or_default();
        self.put_state(next);
        self.current = i;
        self.mode = Mode::Normal;
        let (_, _, cols, rows) = self.viewport;
        if let Some(p) = &mut self.page {
            p.resize(cols, rows);
        }
    }

    /// Opens `req` in a new tab, on screen or behind the current one.
    pub fn new_tab(&mut self, req: Request, show: bool) {
        self.tabs.insert(self.current + 1, Some(TabState::default()));
        let at = self.current + 1;
        if show {
            self.switch_tab(at);
            self.navigate(req);
        } else {
            self.with_tab(at, |app| app.navigate(req));
        }
    }

    /// Closes tab `i`; closing the last one quits, as closing a browser's last tab does.
    pub fn close_tab(&mut self, i: usize) {
        if self.tabs.len() <= 1 {
            self.ask_quit();
            return;
        }
        if i == self.current {
            let next = if i + 1 < self.tabs.len() { i + 1 } else { i - 1 };
            self.switch_tab(next);
        }
        if let Some(Some(state)) = self.tabs.get_mut(i).map(Option::take)
            && let Some(l) = state.loading
        {
            l.task.abort();
        }
        self.tabs.remove(i);
        if self.current > i {
            self.current -= 1;
        }
    }

    /// The tab whose page (by Blitz document or by Lineal page id) this is.
    fn tab_of(&self, matches: impl Fn(&Page) -> bool) -> Option<usize> {
        (0..self.tabs.len()).find(|&i| match &self.tabs[i] {
            Some(t) => t.page.as_ref().is_some_and(&matches),
            None => self.page.as_ref().is_some_and(&matches),
        })
    }

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Loaded { generation, .. }
                if generation != self.generation && self.tabs.iter().flatten().any(|t| t.generation == generation) =>
            {
                // A load for a tab that isn't on screen.
                let i = (0..self.tabs.len())
                    .find(|&i| self.tabs[i].as_ref().is_some_and(|t| t.generation == generation))
                    .expect("found just above");
                self.with_tab(i, |app| app.on_msg(msg));
            }
            Msg::Loaded { generation, mut req, push, scroll, result } => {
                if generation != self.generation {
                    return;
                }
                // Only the reload itself revalidates; going back to this entry later shouldn't.
                req.revalidate = false;
                self.loading = None;
                match result {
                    Ok(Outcome::Doc(doc)) => self.show(req, Rc::new(doc), push, scroll, true),
                    Ok(Outcome::Downloaded { path, bytes }) => {
                        if let Some(e) = self.history.get(self.index) {
                            self.url = e.req.url.clone();
                        }
                        self.message(format!("Downloaded {} ({})", path.display(), human_size(bytes)));
                    }
                    Err(e) => {
                        let text = pages::error(req.url.as_str(), &e);
                        let doc = Document { url: req.url.clone(), mime: "text/html".into(), text, status: 0 };
                        self.show(req, Rc::new(doc), push, None, false);
                    }
                }
            }
            Msg::Navigate(options) => {
                // The page that asked (a link, a form) may be in a tab that isn't on screen.
                let tab = self.tab_of(|p| p.doc_id() == options.source_document).unwrap_or(self.current);
                let mut req = request_from(options);
                self.with_tab(tab, |app| {
                    req.referrer = Some(app.url.clone());
                    app.navigate(req)
                });
            }
            Msg::Redraw => {
                self.engine.redraw_seen();
                self.dirty = true;
            }
            Msg::Script { page, event } => {
                // (An answer for a page that has been left behind is dropped.)
                if let Some(tab) = self.tab_of(|p| p.id() == page) {
                    self.with_tab(tab, |app| {
                        if let Some(p) = &mut app.page {
                            p.script_event(event);
                        }
                        app.after_scripts();
                    });
                }
            }
        }
    }

    fn show(&mut self, req: Request, doc: Rc<Document>, push: bool, scroll: Option<f64>, cache: bool) {
        let cached = cache.then(|| doc.clone());
        if push || self.history.is_empty() {
            self.save_scroll();
            if !self.history.is_empty() {
                self.history.truncate(self.index + 1);
            }
            self.history.push(Entry { req: req.clone(), scroll: 0.0, doc: cached });
            self.index = self.history.len() - 1;
        } else if let Some(e) = self.history.get_mut(self.index) {
            e.req = req.clone();
            e.doc = cached;
        }
        for (i, e) in self.history.iter_mut().enumerate() {
            if i.abs_diff(self.index) > CACHED_ENTRIES {
                e.doc = None;
            }
        }
        self.open(&doc, scroll);
    }

    /// Builds the page for a document.
    fn open(&mut self, doc: &Document, scroll: Option<f64>) {
        let html = if doc.is_html() { doc.text.clone() } else { pages::plain_text(&doc.text) };
        let (_, _, cols, rows) = self.viewport;
        let mut page = self.engine.page(&html, &doc.url, cols, rows);
        if let Some(code) = self.startup_js.take() {
            page.run_script(&code);
        }
        if let Some(y) = scroll {
            page.scroll_to(y);
        }
        self.url = doc.url.clone();
        self.title = page.title();
        if self.title.is_empty() {
            self.title = doc.url.host_str().unwrap_or(doc.url.as_str()).to_string();
        }
        if doc.status >= 400 {
            self.message(format!("The server answered with error {}", doc.status));
        }
        self.page = Some(page);
        self.hover = None;
        self.dirty = true;
        self.after_scripts();
    }

    /// How long until any tab's scripts want to run again (their timers): tabs that aren't on
    /// screen keep running (a chat keeps its connection alive).
    pub fn script_wake(&self) -> Option<std::time::Duration> {
        let shown = self.page.as_ref().and_then(|p| p.script_wake());
        self.tabs.iter().flatten().filter_map(|t| t.page.as_ref()?.script_wake()).chain(shown).min()
    }

    /// Runs the timers that are due, in every tab. Returns whether the browser chrome changed.
    pub fn run_scripts(&mut self) -> bool {
        for i in 0..self.tabs.len() {
            let due = self.tabs[i].as_ref().and_then(|t| t.page.as_ref()?.script_wake()).is_some_and(|w| w.is_zero());
            if due {
                self.with_tab(i, |app| {
                    if let Some(p) = &mut app.page {
                        p.tick_scripts();
                    }
                    app.after_scripts();
                });
            }
        }
        let Some(page) = &mut self.page else { return false };
        page.tick_scripts();
        self.after_scripts()
    }

    /// Scripts just ran: pick up a new title or a navigation they asked for. Returns whether
    /// the browser chrome changed.
    fn after_scripts(&mut self) -> bool {
        let Some(page) = &self.page else { return false };
        let title = page.title();
        let retitled = !title.is_empty() && title != self.title;
        if retitled {
            self.title = title;
        }
        // What scripts did to the history (`history.pushState` and its kin): entries of the
        // same page, which Back and Forward move between without loading anything.
        let mut readdressed = false;
        let changes = if self.loading.is_none() {
            self.page.as_mut().map(|p| p.take_history_changes()).unwrap_or_default()
        } else {
            Vec::new()
        };
        for change in changes {
            use crate::script::HistoryChange;
            match change {
                HistoryChange::Pushed(url) => {
                    self.save_scroll();
                    self.history.truncate(self.index + 1);
                    self.history.push(Entry { req: Request::get(url), scroll: 0.0, doc: None });
                    self.index = self.history.len() - 1;
                }
                HistoryChange::Replaced(url) => {
                    if let Some(e) = self.history.get_mut(self.index) {
                        // The source kept for this entry is that of the address it was loaded from.
                        let same_page = |u: &Url| {
                            (
                                u.scheme().to_owned(),
                                u.host_str().map(str::to_owned),
                                u.path().to_owned(),
                                u.query().map(str::to_owned),
                            )
                        };
                        if same_page(&e.req.url) != same_page(&url) {
                            e.doc = None;
                        }
                        e.req = Request::get(url);
                    }
                }
                HistoryChange::Moved(delta) => {
                    if let Some(new) = self.index.checked_add_signed(delta).filter(|&i| i < self.history.len()) {
                        self.index = new;
                    }
                }
                HistoryChange::Go(delta) => self.go(delta),
            }
        }
        let Some(page) = &self.page else { return false };
        if self.loading.is_none()
            && let Some(url) = page.script_location().filter(|u| **u != self.url)
        {
            self.url = url.clone();
            readdressed = true;
        }
        if let Some(text) = self.page.as_mut().and_then(|p| p.take_clipboard()) {
            self.message(format!("Copied {} characters", text.chars().count()));
            self.clipboard = Some(text);
        }
        if let Some(notice) = self.page.as_mut().and_then(|p| p.take_script_notices().into_iter().next()) {
            self.message(notice);
        }
        self.follow_script_navigation();
        retitled || readdressed
    }

    /// A script set `location`: go there.
    fn follow_script_navigation(&mut self) {
        if let Some((url, replace)) = self.page.as_mut().and_then(|p| p.take_script_navigation()) {
            let mut req = Request::get(url);
            req.referrer = Some(self.url.clone());
            self.load(req, !replace, None);
        }
    }

    fn save_scroll(&mut self) {
        let y = self.page.as_ref().map(|p| p.scroll_info().0);
        if let (Some(e), Some(y)) = (self.history.get_mut(self.index), y) {
            e.scroll = y;
        }
    }

    fn go(&mut self, delta: isize) {
        let Some(new) = self.index.checked_add_signed(delta).filter(|&i| i < self.history.len()) else { return };
        // Between entries the page made itself, the page does the moving (and says so: see
        // `after_scripts`).
        if self.loading.is_none() && self.page.as_mut().is_some_and(|p| p.script_traverse(delta)) {
            return;
        }
        self.save_scroll();
        self.index = new;
        let (req, scroll, doc) = {
            let e = &self.history[new];
            (e.req.clone(), e.scroll, e.doc.clone())
        };
        match doc {
            Some(doc) => {
                self.cancel();
                self.open(&doc, Some(scroll));
                self.url = req.url;
            }
            None => self.load(req, false, Some(scroll)),
        }
    }

    fn reload(&mut self) {
        let Some(e) = self.history.get(self.index) else { return };
        let (mut req, scroll) = (e.req.clone(), self.page.as_ref().map(|p| p.scroll_info().0));
        req.revalidate = true;
        self.load(req, false, scroll);
    }

    pub fn resolve_input(&self, input: &str) -> Request {
        resolve_input(input, &self.search)
    }

    fn edit_address(&mut self) {
        let text = if self.url.scheme() == "about" { String::new() } else { self.url.to_string() };
        self.mode = Mode::Address(Editor::selected(&text));
    }

    // ---- input ----------------------------------------------------------------------------

    pub fn on_event(&mut self, ev: Event) {
        self.handle_event(ev);
        // The page's scripts may have reacted: a new title, or somewhere else to go.
        self.after_scripts();
        if self.page.as_mut().is_some_and(|p| p.take_bugs() > 0) {
            let at = crate::crash_log_path().map(|p| p.display().to_string()).unwrap_or_else(|| "the log".into());
            self.message(format!("Lineal survived a bug in its page engine; the details are in {at}"));
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k),
            Event::Mouse(m) => self.on_mouse(m),
            Event::Paste(text) => match &mut self.mode {
                Mode::Address(e) => e.paste(&text),
                Mode::Normal => {
                    if let Some(p) = self.page.as_mut().filter(|p| p.wants_keys()) {
                        for c in text.chars().filter(|c| !c.is_control()) {
                            p.key(Key::Character(c.to_string()), Some(&c.to_string()), Modifiers::empty());
                        }
                        self.dirty = true;
                    }
                }
            },
            Event::Resize(..) => self.dirty = true,
            _ => {}
        }
    }

    /// Converts screen coordinates to a cell inside the page.
    fn page_cell(&self, x: u16, y: u16) -> Option<(usize, usize)> {
        let (vx, vy, cols, rows) = self.viewport;
        let (col, row) = (x.checked_sub(vx)? as usize, y.checked_sub(vy)? as usize);
        (col < cols && row < rows).then_some((col, row))
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let cell = self.page_cell(m.column, m.row);
        match m.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                self.selection = None;
                let lines = if m.kind == MouseEventKind::ScrollDown { 3.0 } else { -3.0 };
                if let Some(p) = &mut self.page {
                    match cell {
                        Some((c, r)) => p.wheel(c, r, lines),
                        None => p.scroll_by(lines),
                    }
                    self.dirty = true;
                }
            }
            MouseEventKind::Moved => {
                if let (Some((c, r)), Some(p)) = (cell, &mut self.page) {
                    p.mouse_move(c, r);
                    let link = p.link_at(c, r);
                    if link != self.hover {
                        self.hover = link;
                    }
                    self.dirty = true;
                }
            }
            MouseEventKind::Down(MouseButton::Left) if m.row == self.toolbar.tab_row && cell.is_none() => {
                let t = self.toolbar.clone();
                if let Some(i) = t.tabs.iter().position(|&(a, b, _)| m.column >= a && m.column < b) {
                    if m.column == t.tabs[i].2 {
                        self.close_tab(i);
                    } else {
                        self.switch_tab(i);
                    }
                } else if m.column == t.new_tab {
                    self.new_tab(Request::get(Url::parse("about:home").expect("static URL")), true);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let (Some(from), Some(to)) = (self.drag_from, cell) {
                    self.selection = Some(Selection::Cells(from, to));
                }
            }
            MouseEventKind::Up(MouseButton::Left) => self.drag_from = None,
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = None;
                if let Some((c, r)) = cell {
                    self.drag_from = Some((c, r));
                    self.mode = Mode::Normal;
                    if let Some(p) = &mut self.page {
                        p.click(c, r);
                        self.dirty = true;
                    }
                    return;
                }
                let t = self.toolbar.clone();
                let inside = |(a, b): (u16, u16)| m.column >= a && m.column < b;
                if m.row == t.row {
                    if inside(t.back) {
                        self.go(-1);
                    } else if inside(t.forward) {
                        self.go(1);
                    } else if inside(t.reload) {
                        if self.loading.is_some() {
                            self.cancel();
                        } else {
                            self.reload();
                        }
                    } else if inside(t.address) && matches!(self.mode, Mode::Normal) {
                        self.edit_address();
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                // As in Firefox: a link opens in a new tab behind this one; a tab closes.
                if let Some(url) = cell.and_then(|(c, r)| self.page.as_mut()?.link_at(c, r)) {
                    self.new_tab(Request::get(url), false);
                } else if m.row == self.toolbar.tab_row
                    && let Some(i) = self.toolbar.tabs.iter().position(|&(a, b, _)| m.column >= a && m.column < b)
                {
                    self.close_tab(i);
                }
            }
            _ => {}
        }
    }

    /// Puts the selected text on the clipboard (through the terminal, as a copy button does).
    fn copy_selection(&mut self) {
        let text = match self.selection.take() {
            Some(Selection::All) => self.page.as_ref().map(|p| p.all_text()),
            Some(Selection::Cells(from, to)) => self.grid.as_ref().map(|g| g.text_between(from, to)),
            None => None,
        }
        .unwrap_or_default();
        self.dirty = true;
        if text.trim().is_empty() {
            return self.message("Nothing to copy there");
        }
        let n = text.chars().count();
        self.clipboard = Some(text);
        self.message(format!("Copied {n} characters"));
    }

    /// Quitting by a key asks first (Ctrl+C is easy to press by accident); asked again, it quits.
    fn ask_quit(&mut self) {
        if self.confirm_quit {
            self.quit = true;
        } else {
            self.confirm_quit = true;
            self.dirty = true;
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // The answer to "Quit Lineal?": y, Enter, or the quitting key again; anything else stays.
        if std::mem::take(&mut self.confirm_quit) {
            self.dirty = true;
            let again = ctrl && matches!(key.code, KeyCode::Char('c' | 'q' | 'w'));
            if again || matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter) {
                self.quit = true;
            }
            return;
        }
        // Ctrl+C copies what is selected; with nothing selected it is the quit key.
        if ctrl && key.code == KeyCode::Char('c') && self.selection.is_some() {
            return self.copy_selection();
        }
        // Browser-wide shortcuts work everywhere.
        match key.code {
            KeyCode::Char('q') if ctrl => return self.ask_quit(),
            KeyCode::Char('l') if ctrl => return self.edit_address(),
            KeyCode::Char('d') if alt => return self.edit_address(),
            KeyCode::F(6) => return self.edit_address(),
            KeyCode::Char('r') if ctrl => return self.reload(),
            KeyCode::F(5) => return self.reload(),
            KeyCode::Left if alt => return self.go(-1),
            KeyCode::Right if alt => return self.go(1),
            KeyCode::F(1) => return self.navigate(Request::get(Url::parse("about:help").unwrap())),
            KeyCode::Char('f') if ctrl => return self.message("Find in page is coming in a later build"),
            KeyCode::Char('t') if ctrl => {
                self.new_tab(Request::get(Url::parse("about:home").expect("static URL")), true);
                return self.edit_address();
            }
            KeyCode::Char('w') if ctrl => return self.close_tab(self.current),
            KeyCode::PageDown if ctrl => return self.switch_tab((self.current + 1) % self.tabs.len()),
            KeyCode::PageUp if ctrl => return self.switch_tab((self.current + self.tabs.len() - 1) % self.tabs.len()),
            KeyCode::Char(c @ '1'..='9') if alt => {
                let n = c as usize - '1' as usize;
                // Alt+9 is the last tab, as in Firefox.
                return self.switch_tab(if c == '9' { self.tabs.len() - 1 } else { n });
            }
            _ => {}
        }
        if let Mode::Address(editor) = &mut self.mode {
            match editor.key(key) {
                Edit::Submit => {
                    let text = editor.text();
                    let req = self.resolve_input(&text);
                    self.mode = Mode::Normal;
                    self.navigate(req);
                }
                Edit::Cancel => self.mode = Mode::Normal,
                _ => {}
            }
            return;
        }
        let Some(page) = &mut self.page else {
            if key.code == KeyCode::Char('c') && ctrl {
                self.ask_quit();
            }
            return;
        };
        self.dirty = true;
        // A focused text field gets the keys, like in any browser.
        if page.wants_keys() {
            match key.code {
                KeyCode::Esc => page.blur(),
                KeyCode::Tab => {
                    page.focus_next(true);
                }
                KeyCode::BackTab => {
                    page.focus_next(false);
                }
                code => {
                    if let Some((k, text)) = to_key(code) {
                        let mut mods = Modifiers::empty();
                        if ctrl {
                            mods |= Modifiers::CONTROL;
                        }
                        if alt {
                            mods |= Modifiers::ALT;
                        }
                        if key.modifiers.contains(KeyModifiers::SHIFT) {
                            mods |= Modifiers::SHIFT;
                        }
                        page.key(k, if ctrl { None } else { text.as_deref() }, mods);
                    }
                }
            }
            return;
        }
        let rows = self.viewport.3 as f64;
        let moves_focus = matches!(key.code, KeyCode::Tab | KeyCode::BackTab);
        if ctrl && key.code == KeyCode::Char('a') {
            self.selection = Some(Selection::All);
            return;
        }
        self.selection = None;
        match key.code {
            KeyCode::Char('c') if ctrl => self.ask_quit(),
            KeyCode::Tab => {
                page.focus_next(true);
            }
            KeyCode::BackTab => {
                page.focus_next(false);
            }
            KeyCode::Enter => {
                if page.has_focus() {
                    page.activate_focused();
                } else {
                    page.focus_next(true);
                }
            }
            KeyCode::Down => page.scroll_by(2.0),
            KeyCode::Up => page.scroll_by(-2.0),
            KeyCode::PageDown | KeyCode::Char(' ') => page.scroll_by(rows - 2.0),
            KeyCode::PageUp => page.scroll_by(-(rows - 2.0)),
            KeyCode::Home => page.scroll_to(0.0),
            KeyCode::End => page.scroll_to(f64::MAX),
            KeyCode::Backspace => self.go(-1),
            KeyCode::Esc => {
                if self.loading.is_some() {
                    self.cancel();
                    self.message("Stopped");
                } else {
                    page.blur();
                }
            }
            _ => {}
        }
        // Like Firefox, show where a keyboard-focused link goes.
        if moves_focus {
            self.hover = self.page.as_ref().and_then(|p| p.focused_link());
        }
    }
}

/// crossterm key -> W3C key (what Blitz's text fields understand).
fn to_key(code: KeyCode) -> Option<(Key, Option<String>)> {
    Some(match code {
        KeyCode::Char(c) => (Key::Character(c.to_string()), Some(c.to_string())),
        KeyCode::Enter => (Key::Enter, None),
        KeyCode::Backspace => (Key::Backspace, None),
        KeyCode::Delete => (Key::Delete, None),
        KeyCode::Left => (Key::ArrowLeft, None),
        KeyCode::Right => (Key::ArrowRight, None),
        KeyCode::Up => (Key::ArrowUp, None),
        KeyCode::Down => (Key::ArrowDown, None),
        KeyCode::Home => (Key::Home, None),
        KeyCode::End => (Key::End, None),
        KeyCode::PageUp => (Key::PageUp, None),
        KeyCode::PageDown => (Key::PageDown, None),
        _ => return None,
    })
}

/// A navigation requested by the page (link or form) -> our request type.
fn request_from(options: NavigationOptions) -> Request {
    let post = options.method == blitz_traits::net::Method::POST;
    let body = match options.document_resource {
        Body::Form(form) => {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for entry in form.iter() {
                if let EntryValue::String(v) = &entry.value {
                    ser.append_pair(&entry.name, v);
                }
            }
            Some(ser.finish())
        }
        Body::Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        Body::Empty => None,
    };
    if post {
        Request {
            url: options.url,
            method: Method::Post,
            body: Some(body.unwrap_or_default()),
            revalidate: false,
            referrer: None,
        }
    } else {
        Request::get(options.url)
    }
}

pub fn resolve_input(input: &str, search: &str) -> Request {
    let s = input.trim();
    let url = if s.is_empty() {
        Url::parse("about:home").ok()
    } else if s.contains("://") || s.starts_with("about:") || s.starts_with("file:") {
        Url::parse(s).ok()
    } else if let Some(path) = local_path(s) {
        Url::from_file_path(path).ok()
    } else if !s.contains(char::is_whitespace) && looks_like_host(s) {
        let host = s.split(['/', ':', '?', '#']).next().unwrap_or("");
        let local = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok();
        Url::parse(&format!("{}://{s}", if local { "http" } else { "https" })).ok()
    } else {
        None
    };
    Request::get(url.unwrap_or_else(|| Url::parse(&pages::search_url(search, s)).expect("bad search URL template")))
}

fn looks_like_host(s: &str) -> bool {
    let host = s.split(['/', '?', '#']).next().unwrap_or("");
    let name =
        host.rsplit_once(':').map_or(host, |(h, p)| if p.chars().all(|c| c.is_ascii_digit()) { h } else { host });
    name == "localhost"
        || name.parse::<std::net::IpAddr>().is_ok()
        || (name.contains('.')
            && !name.starts_with('.')
            && !name.ends_with('.')
            && name.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.')
            && name.rsplit('.').next().is_some_and(|tld| tld.chars().any(|c| c.is_alphabetic())))
}

fn local_path(s: &str) -> Option<std::path::PathBuf> {
    let expanded = match s.strip_prefix("~/") {
        Some(rest) => {
            std::path::PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?).join(rest)
        }
        None => std::path::PathBuf::from(s),
    };
    let explicit = s.starts_with(['/', '.', '~', '\\']) || s.get(1..3) == Some(":\\");
    if explicit || expanded.exists() { expanded.canonicalize().ok() } else { None }
}

pub fn human_size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KiB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_resolution() {
        let r = |s| resolve_input(s, pages::DEFAULT_SEARCH).url.to_string();
        assert_eq!(r("example.org"), "https://example.org/");
        assert_eq!(r("example.org/a?b"), "https://example.org/a?b");
        assert_eq!(r("localhost:8080"), "http://localhost:8080/");
        assert_eq!(r("http://x.y"), "http://x.y/");
        assert_eq!(r("rust tui"), "https://search.brave.com/search?q=rust+tui");
        assert_eq!(r("ratatui"), "https://search.brave.com/search?q=ratatui");
        assert_eq!(r(""), "about:home");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn quitting_by_a_key_asks_first() {
        use crossterm::event::{KeyEvent, KeyModifiers};
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = crate::net::client(
            crate::profile::Profile::ephemeral().cookie_jar("default").unwrap(),
            std::sync::Arc::new(crate::cache::HttpCache::disabled()),
            std::sync::Arc::new(crate::blocker::Blocker::disabled()),
        )
        .unwrap();
        let mut app = App::new(client, tx, pages::DEFAULT_SEARCH.to_owned(), None);
        let ctrl_c = || Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let key = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        app.on_event(ctrl_c());
        assert!(app.confirm_quit && !app.quit, "Ctrl+C asks");
        app.on_event(key('n'));
        assert!(!app.confirm_quit && !app.quit, "another key stays");
        app.on_event(ctrl_c());
        app.on_event(key('y'));
        assert!(app.quit, "y quits");
        app.quit = false;
        app.on_event(ctrl_c());
        app.on_event(ctrl_c());
        assert!(app.quit, "Ctrl+C twice quits");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dragging_selects_text_and_ctrl_c_copies_it() {
        use crossterm::event::{KeyEvent, KeyModifiers, MouseEvent};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = crate::net::client(
            crate::profile::Profile::ephemeral().cookie_jar("default").unwrap(),
            std::sync::Arc::new(crate::cache::HttpCache::disabled()),
            std::sync::Arc::new(crate::blocker::Blocker::disabled()),
        )
        .unwrap();
        let mut app = App::new(client, tx, pages::DEFAULT_SEARCH.to_owned(), None);
        app.set_viewport(0, 2, 80, 20);
        app.navigate(Request::get(Url::parse("about:home").unwrap()));
        app.on_msg(rx.recv().await.unwrap());
        let text = app.grid().unwrap().text();
        let (row, line) = text.lines().enumerate().find(|(_, l)| l.trim() == "Lineal").expect("the heading");
        let col = line.find("Lineal").unwrap();
        let mouse = |kind, c: usize| {
            Event::Mouse(MouseEvent { kind, column: c as u16, row: row as u16 + 2, modifiers: KeyModifiers::NONE })
        };
        app.on_event(mouse(MouseEventKind::Down(MouseButton::Left), col));
        app.on_event(mouse(MouseEventKind::Drag(MouseButton::Left), col + 3));
        app.on_event(mouse(MouseEventKind::Drag(MouseButton::Left), col + 5));
        app.on_event(mouse(MouseEventKind::Up(MouseButton::Left), col + 5));
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        app.on_event(ctrl('c'));
        assert_eq!(app.clipboard.take().as_deref(), Some("Lineal"));
        assert!(!app.confirm_quit, "copying is not quitting");
        // Select All takes the whole page, as text.
        app.on_event(ctrl('a'));
        app.on_event(ctrl('c'));
        let all = app.clipboard.take().unwrap();
        assert!(all.starts_with("Lineal\nA lightweight web browser") && all.contains("Hacker News"), "{all}");
        // With nothing selected, Ctrl+C is the quit key again.
        app.on_event(ctrl('c'));
        assert!(app.confirm_quit);
    }

    /// Tabs keep their own address and history, background loads land in their own tab, and
    /// closing tabs moves to a neighbour (and the last one quits).
    #[tokio::test(flavor = "current_thread")]
    async fn tabs_keep_their_own_pages() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = crate::net::client(
            crate::profile::Profile::ephemeral().cookie_jar("default").unwrap(),
            std::sync::Arc::new(crate::cache::HttpCache::disabled()),
            std::sync::Arc::new(crate::blocker::Blocker::disabled()),
        )
        .unwrap();
        let mut app = App::new(client, tx, pages::DEFAULT_SEARCH.to_owned(), None);
        let go = |s: &str| Request::get(Url::parse(s).unwrap());
        app.navigate(go("about:home"));
        app.on_msg(rx.recv().await.unwrap());
        assert_eq!(app.url.as_str(), "about:home");

        // A background tab loads without taking the screen.
        app.new_tab(go("about:blank"), false);
        app.on_msg(rx.recv().await.unwrap());
        assert_eq!(app.url.as_str(), "about:home", "the shown tab stays");
        assert_eq!(app.current, 0);
        assert_eq!(app.tabs().len(), 2);
        assert!(app.tabs()[0].current && !app.tabs()[1].current);

        app.switch_tab(1);
        assert_eq!(app.url.as_str(), "about:blank");
        assert_eq!(app.history.len(), 1, "the new tab has its own history");
        assert!(app.page.is_some());
        app.switch_tab(0);
        assert_eq!(app.url.as_str(), "about:home");

        // Closing the shown tab shows its neighbour; closing the last one quits.
        app.close_tab(0);
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(app.current, 0);
        assert_eq!(app.url.as_str(), "about:blank");
        assert!(!app.quit);
        app.close_tab(0);
        assert!(app.confirm_quit && !app.quit, "closing the last tab asks first");
        app.close_tab(0);
        assert!(app.quit);
    }
}
