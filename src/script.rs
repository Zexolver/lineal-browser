//! Scripts in a page: answers the host calls of `js/dom.js` against the Blitz document, and runs
//! the page's scripts.
//!
//! Nodes are known to scripts by their Blitz node id. Nodes a script removes are detached, never
//! dropped: a script may still hold them, and a dropped id could be reused by a different node.

use std::time::Instant;

use blitz_dom::{BaseDocument, LocalName, NodeData, NodeId, QualName, ns};
use url::Url;

use crate::js::{self, JsError, Value, op};
use crate::websocket::{SocketCommand, SocketEvent};
use crate::worker::{Worker, WorkerEvent};

/// What survives between host calls.
struct State {
    url: Url,
    started: Instant,
    /// Set in `--dump`: time only moves when the page is told to wait, so output is repeatable.
    virtual_now: Option<f64>,
    /// When (ms on the page clock) the script wants its timers run next.
    wake: Option<f64>,
    /// Where a script asked to go, and whether that replaces the current history entry.
    navigate: Option<(Url, bool)>,
    /// A mutation happened since layout was last computed.
    stale_layout: bool,
    /// Script elements that running code added to the page and that need fetching.
    requested: Vec<NodeId>,
    fetcher: Box<dyn Fetcher>,
    /// The page's import map (empty if it has none).
    import_map: js::modules::ImportMap,
    /// Module sources fetched ahead of the engine asking for them, by address. An entry is
    /// taken out when the engine loads it (the engine keeps the compiled module itself).
    modules: std::collections::HashMap<String, Result<String, String>>,
    /// What scripts decided about the user event being delivered: may its default action run?
    event_default: bool,
    /// Answers to `fetch()` calls that the script hasn't collected yet.
    fetches: std::collections::HashMap<u64, Result<FetchResponse, String>>,
    next_fetch: u64,
    /// The engine this page runs on: its workers get a runtime each of the same kind.
    engine: js::Engine,
    workers: std::collections::HashMap<u64, Worker>,
    next_worker: u64,
    /// Workers waiting for their script to arrive: id, address, whether it is a module.
    worker_scripts: Vec<(u64, Url, bool)>,
    /// What scripts did to the session history that the browser has yet to take note of.
    history: Vec<HistoryChange>,
    next_socket: u64,
    /// WebSockets opened and not yet closed.
    live_sockets: usize,
    /// Streaming answers (fetch ids) whose body is still coming.
    streams: std::collections::HashSet<u64>,
    /// The page's WebAssembly, once it uses any.
    wasm: Option<Box<crate::wasm::Wasm>>,
    /// Where the caret is in an element the page edits (see `CARET`).
    caret: Option<(NodeId, usize)>,
    /// Text the page copied, for the browser to put on the clipboard.
    clipboard: Option<String>,
}

/// Something a page's scripts did to the session history.
#[derive(Debug, Clone, PartialEq)]
pub enum HistoryChange {
    /// `history.pushState`: a new entry, at this address, for the same page.
    Pushed(Url),
    /// `history.replaceState`: the current entry is at this address now.
    Replaced(Url),
    /// The page moved this many entries, among those it made itself.
    Moved(isize),
    /// The page asks to move this many entries, which leads out of it.
    Go(isize),
}

/// A page may have this many workers at a time (each is a thread and a JavaScript world).
const MAX_WORKERS: usize = 16;

impl State {
    fn note(&mut self, change: HistoryChange) {
        // Nobody may be taking these (`--dump` has no history): keep only the recent ones.
        if self.history.len() >= 256 {
            self.history.drain(..128);
        }
        self.history.push(change);
    }

    fn now(&self) -> f64 {
        self.virtual_now.unwrap_or_else(|| self.started.elapsed().as_secs_f64() * 1000.0)
    }
}

/// A page's JavaScript world.
pub struct Scripting {
    rt: Box<dyn js::Runtime>,
    state: State,
    /// Uncaught errors from the page's scripts (also in the console).
    pub errors: Vec<String>,
    /// Things the user should know that are Lineal's doing, not the page's.
    pub notices: Vec<String>,
    /// Whether the engine can run ES modules at all.
    engine_modules: bool,
    /// Module addresses asked of the network so far, and how many haven't answered.
    module_wanted: std::collections::HashSet<Url>,
    module_pending: usize,
    /// The parser's scripts still to run, in order.
    queue: std::collections::VecDeque<Queued>,
    /// Scripts added by scripts, waiting for their text.
    dynamic: Vec<Queued>,
    /// Fetched script texts by address (kept: the same script may be asked for twice).
    arrived: std::collections::HashMap<Url, Result<String, String>>,
    /// `DOMContentLoaded` and `load` have been fired.
    loaded: bool,
    /// Inline scripts run so far, to name them in error messages.
    ran: usize,
}

struct PageHost<'a> {
    doc: &'a mut BaseDocument,
    state: &'a mut State,
}

/// Node ids are 64-bit (slot + version); every id Blitz hands out so far fits a script number
/// exactly (it would take millions of reuses of one slot not to).
fn node_id(n: f64) -> Option<NodeId> {
    (n >= 0.0 && n.fract() == 0.0 && n < 9_007_199_254_740_992.0).then(|| NodeId::from_u64(n as u64))
}

fn id_arg(args: &[Value], i: usize) -> Result<NodeId, String> {
    args.get(i).and_then(Value::num).and_then(node_id).ok_or_else(|| "host call: expected a node".to_string())
}

fn str_arg(args: &[Value], i: usize) -> Result<&str, String> {
    args.get(i).and_then(Value::str).ok_or_else(|| "host call: expected a string".to_string())
}

fn num(id: NodeId) -> Value {
    Value::Num(id.as_u64() as f64)
}

fn node_value(id: Option<NodeId>) -> Value {
    id.map(num).unwrap_or(Value::Null)
}

fn pack(ids: impl IntoIterator<Item = NodeId>) -> Value {
    Value::Str(ids.into_iter().map(|id| id.as_u64().to_string()).collect::<Vec<_>>().join(","))
}

fn attr_name(name: &str) -> QualName {
    QualName::new(None, ns!(), LocalName::from(name))
}

impl PageHost<'_> {
    fn node(&self, id: NodeId) -> Result<&blitz_dom::Node, String> {
        self.doc.get_node(id).ok_or_else(|| "host call: no such node".to_string())
    }

    fn sibling(&self, id: NodeId, step: isize) -> Result<Value, String> {
        let Some(parent) = self.node(id)?.parent else { return Ok(Value::Null) };
        let children = &self.node(parent)?.children;
        let at = children.iter().position(|c| *c == id).map(|i| i as isize + step);
        Ok(node_value(at.filter(|i| *i >= 0).and_then(|i| children.get(i as usize).copied())))
    }

    /// Detaches every child (see the module note on why nothing is dropped).
    fn detach_children(&mut self, id: NodeId) -> Result<(), String> {
        let children = self.node(id)?.children.clone();
        let mut mutator = self.doc.mutate();
        for child in children {
            mutator.remove_node(child);
        }
        Ok(())
    }

    /// Scripts measure right after changing things; give them fresh numbers.
    fn fresh_layout(&mut self) {
        if std::mem::take(&mut self.state.stale_layout) {
            crate::engine::resolve(self.doc);
        }
    }

    fn selector_error(selector: &str) -> String {
        format!("'{selector}' is not a valid selector")
    }
}

impl js::Host for PageHost<'_> {
    fn resolve_module(&mut self, specifier: &str, referrer: &str) -> Result<String, String> {
        // An inline module's "address" is the page's, with a marker after `#`.
        let base = Url::parse(referrer).unwrap_or_else(|_| self.state.url.clone());
        self.state.import_map.resolve(specifier, &base).map(|url| url.to_string())
    }

    fn load_module(&mut self, url: &str) -> Result<String, String> {
        if let Some(fetched) = self.state.modules.remove(url) {
            return fetched.map_err(|why| format!("Could not load the module {url}: {why}"));
        }
        // Not fetched ahead (named only at run time): fetch it now if that's possible, and with
        // it everything it imports, however deep, a level at a time with each level's modules
        // all in flight together. The engine asks for them one by one, and fetching each only
        // then cost a round trip apiece with the page frozen (tens of seconds on Brave Search).
        let parsed = Url::parse(url).map_err(|e| e.to_string())?;
        let mut level = vec![parsed];
        let mut seen: std::collections::HashSet<Url> = level.iter().cloned().collect();
        while !level.is_empty() {
            let Some(results) = self.state.fetcher.fetch_all_now(&level) else {
                return Err(format!("The module {url} was not loaded ahead of time"));
            };
            let mut next = Vec::new();
            for (module, result) in level.iter().zip(results) {
                if let Ok(source) = &result {
                    for specifier in js::imports::static_imports(source) {
                        if let Ok(dep) = self.state.import_map.resolve(&specifier, module)
                            && !self.state.modules.contains_key(dep.as_str())
                            && seen.insert(dep.clone())
                        {
                            next.push(dep);
                        }
                    }
                }
                self.state.modules.insert(module.to_string(), result);
            }
            level = next;
        }
        self.state
            .modules
            .remove(url)
            .unwrap_or_else(|| Err("it was not fetched".into()))
            .map_err(|why| format!("Could not load the module {url}: {why}"))
    }

    fn call(&mut self, op: u32, args: &[Value]) -> Result<Value, String> {
        Ok(match op {
            op::NOW => Value::Num(self.state.now()),
            op::WAKE => {
                let delay = args.first().and_then(Value::num).unwrap_or(-1.0);
                self.state.wake = (delay >= 0.0).then(|| self.state.now() + delay);
                Value::Undefined
            }
            op::LOCATION => Value::Str(self.state.url.to_string()),
            op::URL_PARSE | op::URL_SET => js::url_call(op, args),
            op::USER_AGENT => Value::Str(crate::net::USER_AGENT.into()),
            op::ROOT => num(self.doc.root_node().id),
            op::NAVIGATE | op::SET_LOCATION => {
                let Ok(target) = self.state.url.join(str_arg(args, 0)?) else {
                    return Err("Invalid URL".into());
                };
                if op == op::SET_LOCATION {
                    // (`file:` origins are opaque and never equal, hence the comparison by parts.)
                    let site =
                        |u: &Url| (u.scheme().to_owned(), u.host_str().map(str::to_owned), u.port_or_known_default());
                    if site(&target) != site(&self.state.url) {
                        return Err("history: the new URL must be of the same origin".into());
                    }
                    self.state.url = target.clone();
                    match args.get(1) {
                        Some(Value::Num(_)) => {} // a move: reported with HISTORY_GO
                        Some(how) if how.truthy() => self.state.note(HistoryChange::Replaced(target)),
                        _ => self.state.note(HistoryChange::Pushed(target)),
                    }
                } else {
                    self.state.navigate = Some((target, args.get(1).is_some_and(Value::truthy)));
                }
                Value::Undefined
            }

            op::NODE_INFO => match self.doc.get_node(id_arg(args, 0)?).map(|n| &n.data) {
                Some(NodeData::Element(el)) => {
                    let space = if el.name.ns == ns!(svg) {
                        's'
                    } else if el.name.ns == ns!(mathml) {
                        'm'
                    } else {
                        'h'
                    };
                    Value::Str(format!("1:{space}:{}", el.name.local))
                }
                Some(NodeData::Text(_)) => Value::Str("3".into()),
                Some(NodeData::Comment { .. }) => Value::Str("8".into()),
                Some(NodeData::Document(_)) => Value::Str("9".into()),
                _ => Value::Null,
            },
            op::PARENT => node_value(self.node(id_arg(args, 0)?)?.parent),
            op::FIRST_CHILD => node_value(self.node(id_arg(args, 0)?)?.children.first().copied()),
            op::LAST_CHILD => node_value(self.node(id_arg(args, 0)?)?.children.last().copied()),
            op::NEXT_SIBLING => self.sibling(id_arg(args, 0)?, 1)?,
            op::PREV_SIBLING => self.sibling(id_arg(args, 0)?, -1)?,
            op::CHILDREN => pack(self.node(id_arg(args, 0)?)?.children.iter().copied()),

            op::CREATE_ELEMENT => {
                let space = match args.get(1).and_then(Value::str) {
                    Some("s") => ns!(svg),
                    Some("m") => ns!(mathml),
                    _ => ns!(html),
                };
                let name = QualName::new(None, space, LocalName::from(str_arg(args, 0)?));
                num(self.doc.mutate().create_element(name, Vec::new()))
            }
            op::CREATE_TEXT => num(self.doc.mutate().create_text_node(str_arg(args, 0)?)),
            op::CREATE_COMMENT => num(self.doc.mutate().create_comment_node(str_arg(args, 0)?)),
            op::INSERT => {
                let (parent, node) = (id_arg(args, 0)?, id_arg(args, 1)?);
                self.node(parent)?;
                self.node(node)?;
                self.state.stale_layout = true;
                match args.get(2).and_then(Value::num).and_then(node_id) {
                    Some(before) => {
                        if self.node(before)?.parent != Some(parent) {
                            return Err("The reference node is not a child of this node".into());
                        }
                        self.doc.mutate().insert_nodes_before(before, &[node]);
                    }
                    None => self.doc.mutate().append_children(parent, &[node]),
                }
                Value::Undefined
            }
            op::REMOVE => {
                let node = id_arg(args, 0)?;
                self.node(node)?;
                self.state.stale_layout = true;
                self.doc.mutate().remove_node(node);
                Value::Undefined
            }
            op::CLONE => {
                let id = id_arg(args, 0)?;
                let deep = args.get(1).is_some_and(Value::truthy);
                let copy = match &self.node(id)?.data {
                    NodeData::Element(_) if deep => self.doc.mutate().deep_clone_node(id),
                    NodeData::Element(el) => {
                        let (name, attrs) = (el.name.clone(), el.attrs().to_vec());
                        self.doc.mutate().create_element(name, attrs)
                    }
                    NodeData::Text(text) => {
                        let content = text.content.clone();
                        self.doc.mutate().create_text_node(&content)
                    }
                    NodeData::Comment { contents } => {
                        let contents = contents.clone();
                        self.doc.mutate().create_comment_node(&contents)
                    }
                    _ => return Err("This node cannot be cloned".into()),
                };
                num(copy)
            }

            op::GET_ATTR => {
                let name = LocalName::from(str_arg(args, 1)?);
                self.node(id_arg(args, 0)?)?.attr(name).map(|v| Value::Str(v.to_owned())).unwrap_or(Value::Null)
            }
            op::SET_ATTR => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                self.state.stale_layout = true;
                self.doc.mutate().set_attribute(id, attr_name(str_arg(args, 1)?), str_arg(args, 2)?);
                Value::Undefined
            }
            op::REMOVE_ATTR => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                self.state.stale_layout = true;
                self.doc.mutate().clear_attribute(id, attr_name(str_arg(args, 1)?));
                Value::Undefined
            }
            op::ATTR_NAMES => {
                let names: Vec<&str> =
                    self.node(id_arg(args, 0)?)?.attrs().unwrap_or(&[]).iter().map(|a| &*a.name.local).collect();
                Value::Str(names.join(" "))
            }
            op::GET_DATA => match &self.node(id_arg(args, 0)?)?.data {
                NodeData::Text(text) => Value::Str(text.content.clone()),
                NodeData::Comment { contents } => Value::Str(contents.clone()),
                _ => Value::Str(String::new()),
            },
            op::SET_DATA => {
                let (id, text) = (id_arg(args, 0)?, str_arg(args, 1)?);
                if matches!(self.node(id)?.data, NodeData::Comment { .. }) {
                    if let Some(node) = self.doc.get_node_mut(id) {
                        node.data = NodeData::Comment { contents: text.to_owned() };
                    }
                } else {
                    self.state.stale_layout = true;
                    self.doc.mutate().set_node_text(id, text);
                }
                Value::Undefined
            }
            op::TEXT_CONTENT => Value::Str(self.node(id_arg(args, 0)?)?.text_content()),
            op::SET_TEXT_CONTENT => {
                let (id, text) = (id_arg(args, 0)?, str_arg(args, 1)?);
                self.detach_children(id)?;
                self.state.stale_layout = true;
                if !text.is_empty() {
                    let mut mutator = self.doc.mutate();
                    let child = mutator.create_text_node(text);
                    mutator.append_children(id, &[child]);
                }
                Value::Undefined
            }
            op::INNER_HTML => {
                let mut html = String::new();
                let node = self.node(id_arg(args, 0)?)?;
                let raw = node.element_data().is_some_and(|el| RAW_TEXT.contains(&&*el.name.local));
                for child in &node.children {
                    serialize(self.doc, *child, raw, &mut html);
                }
                Value::Str(html)
            }
            op::SET_INNER_HTML => {
                let (id, html) = (id_arg(args, 0)?, str_arg(args, 1)?);
                self.detach_children(id)?;
                self.state.stale_layout = true;
                self.doc.mutate().set_inner_html(id, html);
                Value::Undefined
            }
            op::OUTER_HTML => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                let mut html = String::new();
                serialize(self.doc, id, false, &mut html);
                Value::Str(html)
            }

            op::QUERY => {
                let (scope, selector) = (id_arg(args, 0)?, str_arg(args, 1)?);
                self.node(scope)?;
                node_value(self.doc.query_selector_in(scope, selector).map_err(|_| Self::selector_error(selector))?)
            }
            op::QUERY_ALL => {
                let (scope, selector) = (id_arg(args, 0)?, str_arg(args, 1)?);
                self.node(scope)?;
                pack(self.doc.query_selector_all_in(scope, selector).map_err(|_| Self::selector_error(selector))?)
            }
            op::MATCHES => {
                let (id, selector) = (id_arg(args, 0)?, str_arg(args, 1)?);
                self.node(id)?;
                Value::Bool(self.doc.matches_selector(id, selector).map_err(|_| Self::selector_error(selector))?)
            }
            op::BY_ID => node_value(self.doc.get_element_by_id(str_arg(args, 0)?)),
            op::ELEMENT_FROM_POINT => {
                let coord =
                    |i: usize| args.get(i).and_then(Value::num).filter(|n| n.is_finite()).unwrap_or(-1.0) as f32;
                self.fresh_layout();
                node_value(self.doc.element_from_point(coord(0), coord(1)))
            }
            op::RECT => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                self.fresh_layout();
                // Blitz moves an element's own box by the element's own scroll offset (its
                // contents are where they should be): put it back.
                let own = self.node(id)?.scroll_offset();
                match self.doc.get_client_bounding_rect(id) {
                    Some(r) => Value::Str(format!("{},{},{},{}", r.x + own.x, r.y + own.y, r.width, r.height)),
                    None => Value::Str("0,0,0,0".into()),
                }
            }
            op::SCROLL_INFO => {
                self.fresh_layout();
                let text = match args.first().and_then(Value::num).and_then(node_id) {
                    Some(id) if self.doc.try_root_element().map(|r| r.id) != Some(id) => {
                        let node = self.node(id)?;
                        let (layout, scroll) = (node.final_layout(), node.scroll_offset());
                        format!(
                            "{},{},{},{},{},{},{},{}",
                            scroll.x,
                            scroll.y,
                            node.scroll_width(),
                            node.scroll_height(),
                            node.client_width(),
                            node.client_height(),
                            layout.border.left,
                            layout.border.top
                        )
                    }
                    // The root element and the viewport: the document scrolls in the window.
                    _ => {
                        let scroll = self.doc.viewport_scroll();
                        let (w, h) = self.doc.viewport().window_size;
                        let scale = self.doc.viewport().scale_f64();
                        let (w, h) = (w as f64 / scale, h as f64 / scale);
                        let root = self.doc.try_root_element();
                        let (sw, sh) = root.map_or((w, h), |r| (r.scroll_width() as f64, r.scroll_height() as f64));
                        format!("{},{},{},{},{},{},0,0", scroll.x, scroll.y, sw.max(w), sh.max(h), w, h)
                    }
                };
                Value::Str(text)
            }
            op::SCROLL_TO => {
                self.fresh_layout();
                let x = args.get(1).and_then(Value::num).unwrap_or(0.0);
                let y = args.get(2).and_then(Value::num).unwrap_or(0.0);
                let relative = args.get(3).is_some_and(Value::truthy);
                let root = self.doc.try_root_element().map(|r| r.id);
                match args.first().and_then(Value::num).and_then(node_id).filter(|id| Some(*id) != root) {
                    Some(id) => {
                        self.node(id)?;
                        let instant = blitz_dom::ScrollBehavior::Instant;
                        if relative {
                            self.doc.scroll_by(id, x, y, instant)
                        } else {
                            self.doc.scroll_to(id, x, y, instant)
                        }
                    }
                    None => {
                        let now = self.doc.viewport_scroll();
                        let (dx, dy) = if relative { (x, y) } else { (x - now.x, y - now.y) };
                        self.doc.scroll_viewport_by(dx, dy);
                    }
                }
                Value::Undefined
            }
            op::SCROLL_INTO_VIEW => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                self.fresh_layout();
                let position = |i: usize| match args.get(i).and_then(Value::str) {
                    Some("center") => blitz_dom::ScrollLogicalPosition::Center,
                    Some("end") => blitz_dom::ScrollLogicalPosition::End,
                    Some("nearest") => blitz_dom::ScrollLogicalPosition::Nearest,
                    _ => blitz_dom::ScrollLogicalPosition::Start,
                };
                self.doc.scroll_into_view(id, blitz_dom::ScrollBehavior::Instant, position(1), position(2));
                Value::Undefined
            }
            op::COMPUTED_STYLE => {
                let (id, name) = (id_arg(args, 0)?, str_arg(args, 1)?);
                self.node(id)?;
                self.fresh_layout();
                Value::Str(computed_style(self.doc, id, name).unwrap_or_default())
            }
            op::VIEWPORT => {
                let viewport = self.doc.viewport();
                let (w, h) = viewport.window_size;
                let scale = viewport.scale_f64().max(0.01);
                let scroll = self.doc.viewport_scroll();
                Value::Str(format!("{},{},{},{}", w as f64 / scale, h as f64 / scale, scroll.x, scroll.y))
            }

            op::GET_VALUE => {
                let node = self.node(id_arg(args, 0)?)?;
                let typed =
                    node.element_data().and_then(|el| el.text_input_data()).map(|d| d.editor.raw_text().to_owned());
                let textarea = node.element_data().is_some_and(|el| &*el.name.local == "textarea");
                let initial = || {
                    if textarea {
                        Some(node.text_content())
                    } else {
                        node.attr(LocalName::from("value")).map(str::to_owned)
                    }
                };
                // Blitz starts a textarea's editor empty instead of with its text, so an empty
                // editor there means "not typed in yet".
                let typed = typed.filter(|t| !(textarea && t.is_empty()));
                Value::Str(typed.or_else(initial).unwrap_or_default())
            }
            op::SET_VALUE => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                // Blitz updates the control's editor from the attribute.
                self.doc.mutate().set_attribute(id, attr_name("value"), str_arg(args, 1)?);
                Value::Undefined
            }
            op::GET_CHECKED => {
                let node = self.node(id_arg(args, 0)?)?;
                Value::Bool(node.element_data().and_then(|el| el.checkbox_input_checked()).unwrap_or(false))
            }
            op::SET_CHECKED => {
                let (id, checked) = (id_arg(args, 0)?, args.get(1).is_some_and(Value::truthy));
                let slot = self
                    .doc
                    .get_node_mut(id)
                    .and_then(|n| n.element_data_mut())
                    .and_then(|el| el.checkbox_input_checked_mut());
                if let Some(slot) = slot {
                    *slot = checked;
                }
                Value::Undefined
            }
            op::FOCUS => {
                let id = id_arg(args, 0)?;
                self.node(id)?;
                self.doc.set_focus_to(id);
                Value::Undefined
            }
            op::BLUR => {
                self.doc.clear_focus();
                Value::Undefined
            }
            op::FORM_SUBMIT => {
                let form = id_arg(args, 0)?;
                self.node(form)?;
                let submitter = args.get(1).and_then(Value::num).and_then(node_id).unwrap_or(form);
                self.doc.submit_form(form, submitter);
                Value::Undefined
            }
            op::CLIPBOARD => {
                self.state.clipboard = Some(str_arg(args, 0)?.to_owned());
                Value::Undefined
            }
            op::CARET => {
                self.state.caret = match args.first() {
                    Some(Value::Num(n)) => {
                        node_id(*n).map(|id| (id, args.get(1).and_then(Value::num).unwrap_or(0.0) as usize))
                    }
                    _ => None,
                };
                Value::Undefined
            }
            op::EVENT_RESULT => {
                self.state.event_default = args.first().is_none_or(Value::truthy);
                Value::Undefined
            }
            op::RUN_SCRIPT => {
                self.state.requested.push(id_arg(args, 0)?);
                Value::Undefined
            }
            op::FETCH_START => {
                let url = self.state.url.join(str_arg(args, 1)?).map_err(|_| "Invalid URL".to_string())?;
                let headers = str_arg(args, 2)?
                    .lines()
                    .filter_map(|line| line.split_once(": ").map(|(k, v)| (k.to_owned(), v.to_owned())))
                    .collect();
                // A body made of bytes arrives as one character per byte.
                let binary = args.get(4).is_some_and(Value::truthy);
                let body = args.get(3).and_then(Value::str).map(|text| {
                    if binary { text.chars().map(|c| c as u32 as u8).collect() } else { text.as_bytes().to_vec() }
                });
                let credentials = match args.get(5).and_then(Value::str) {
                    Some("omit") => Credentials::Omit,
                    Some("include") => Credentials::Include,
                    _ => Credentials::SameOrigin,
                };
                let request = FetchRequest {
                    method: str_arg(args, 0)?.to_ascii_uppercase(),
                    url,
                    headers,
                    body,
                    credentials,
                    no_cors: args.get(6).and_then(Value::str) == Some("no-cors"),
                };
                let id = self.state.next_fetch;
                self.state.next_fetch += 1;
                self.state.fetcher.request(id, &self.state.url, request);
                Value::Num(id as f64)
            }
            op::FETCH_HEAD => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                Value::Str(match self.state.fetches.get(&id) {
                    Some(Ok(r)) => {
                        let kind = if r.opaque {
                            "1"
                        } else if r.streaming {
                            "s"
                        } else {
                            "0"
                        };
                        let mut head = format!("ok\n{}\n{}\n{}\n{kind}", r.status, r.status_text, r.url);
                        for (name, value) in &r.headers {
                            head += &format!("\n{name}: {value}");
                        }
                        head
                    }
                    Some(Err(why)) => format!("error\n{why}"),
                    None => "error\nno such request".into(),
                })
            }
            op::FETCH_TEXT | op::FETCH_BYTES => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                match self.state.fetches.remove(&id) {
                    Some(Ok(r)) if op == op::FETCH_TEXT => Value::Str(String::from_utf8_lossy(&r.body).into_owned()),
                    Some(Ok(r)) => Value::Str(r.body.iter().map(|b| *b as char).collect()),
                    _ => Value::Str(String::new()),
                }
            }
            op::FETCH_ABORT => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                self.state.streams.remove(&id);
                self.state.fetcher.abort(id);
                self.state.fetches.remove(&id);
                Value::Undefined
            }
            op::COOKIE_GET => Value::Str(self.state.fetcher.cookies(&self.state.url)),
            op::COOKIE_SET => {
                self.state.fetcher.set_cookie(&self.state.url, str_arg(args, 0)?);
                Value::Undefined
            }
            op::STORAGE_ITEMS..=op::STORAGE_CLEAR | op::IDB_LOAD..=op::IDB_NAMES => {
                let Some(storage) = self.state.fetcher.storage() else {
                    return Ok(match op {
                        op::STORAGE_ITEMS | op::IDB_NAMES => Value::Str("[]".into()),
                        op::IDB_LOAD => Value::Null,
                        _ => Value::Undefined,
                    });
                };
                let origin = self.state.url.origin().ascii_serialization();
                match op {
                    op::STORAGE_ITEMS => {
                        Value::Str(serde_json::to_string(&storage.items(&origin)).unwrap_or_else(|_| "[]".into()))
                    }
                    op::STORAGE_SET => {
                        storage.set(&origin, str_arg(args, 0)?, str_arg(args, 1)?)?;
                        Value::Undefined
                    }
                    op::STORAGE_REMOVE => {
                        storage.remove(&origin, str_arg(args, 0)?);
                        Value::Undefined
                    }
                    op::IDB_LOAD => storage.database(&origin, str_arg(args, 0)?).map_or(Value::Null, Value::Str),
                    op::IDB_SAVE => {
                        let text = args.get(1).and_then(Value::str).map(str::to_owned);
                        storage.set_database(&origin, str_arg(args, 0)?, text)?;
                        Value::Undefined
                    }
                    op::IDB_NAMES => Value::Str(
                        serde_json::to_string(&storage.database_names(&origin)).unwrap_or_else(|_| "[]".into()),
                    ),
                    _ => {
                        storage.clear(&origin);
                        Value::Undefined
                    }
                }
            }
            op::HISTORY_GO => {
                let delta = args.first().and_then(Value::num).unwrap_or(0.0) as isize;
                let done = args.get(1).is_some_and(Value::truthy);
                self.state.note(if done { HistoryChange::Moved(delta) } else { HistoryChange::Go(delta) });
                Value::Undefined
            }
            op::WASM_COMPILE..=op::WASM_VALIDATE => {
                let wasm = self.state.wasm.get_or_insert_with(|| Box::new(crate::wasm::Wasm::new()));
                let text = |i: usize| args.get(i).and_then(Value::str).unwrap_or("");
                let int = |i: usize| args.get(i).and_then(Value::num).unwrap_or(0.0);
                let handle = |i: usize| int(i) as usize;
                let bytes = |i: usize| -> Vec<u8> { text(i).chars().map(|c| c as u32 as u8).collect() };
                match op {
                    op::WASM_COMPILE => Value::Num(wasm.compile(&bytes(0))? as f64),
                    op::WASM_VALIDATE => Value::Bool(wasm.validate(&bytes(0))),
                    op::WASM_MODULE_INFO => Value::Str(wasm.module_info(handle(0))?),
                    op::WASM_INSTANTIATE => Value::Num(wasm.instantiate(handle(0), int(1) as u64, text(2))? as f64),
                    op::WASM_EXPORTS => Value::Str(wasm.exports(handle(0))?),
                    op::WASM_CALL => Value::Str(wasm.call(handle(0), text(1))?),
                    op::WASM_RESUME => Value::Str(wasm.resume(int(0) as u64, text(1))?),
                    op::WASM_ABORT => {
                        wasm.abort(int(0) as u64);
                        Value::Undefined
                    }
                    op::WASM_FUNC_TYPE => Value::Str(wasm.func_type(handle(0))?),
                    op::WASM_MEMORY_NEW => Value::Num(wasm.memory_new(int(0), int(1))? as f64),
                    op::WASM_MEMORY_GROW => Value::Str(wasm.memory_grow(handle(0), int(1))?),
                    op::WASM_MEMORY_SYNC => Value::Num(wasm.memory_sync(handle(0))? as f64),
                    op::WASM_TABLE_NEW => Value::Num(wasm.table_new(text(0), int(1), int(2), text(3))? as f64),
                    op::WASM_TABLE => Value::Str(wasm.table(handle(0), text(1), int(2), text(3))?),
                    op::WASM_GLOBAL_NEW => {
                        Value::Num(wasm.global_new(text(0), args.get(1).is_some_and(Value::truthy), text(2))? as f64)
                    }
                    _ => Value::Str(wasm.global(handle(0), text(1), text(2))?),
                }
            }
            op::WS_OPEN => {
                let url = self.state.url.join(str_arg(args, 0)?).map_err(|_| "The WebSocket address is not valid")?;
                if !matches!(url.scheme(), "ws" | "wss") || url.fragment().is_some() {
                    return Err(format!("{url} is not a WebSocket address"));
                }
                if url.scheme() == "ws" && self.state.url.scheme() == "https" {
                    return Err("A secure page may not open an insecure (ws:) WebSocket".into());
                }
                let protocols: Vec<String> =
                    str_arg(args, 1)?.split(',').filter(|p| !p.is_empty()).map(str::to_owned).collect();
                let id = self.state.next_socket;
                self.state.next_socket += 1;
                if !self.state.fetcher.socket_open(id, &self.state.url, url, protocols) {
                    return Err("WebSockets are not available here".into());
                }
                self.state.live_sockets += 1;
                Value::Num(id as f64)
            }
            op::WS_SEND => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                let data = str_arg(args, 1)?;
                let command = if args.get(2).is_some_and(Value::truthy) {
                    SocketCommand::Binary(data.chars().map(|c| c as u32 as u8).collect())
                } else {
                    SocketCommand::Text(data.to_owned())
                };
                self.state.fetcher.socket_send(id, command);
                Value::Undefined
            }
            op::WS_CLOSE => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                let code = args.get(1).and_then(Value::num).unwrap_or(1000.0) as u16;
                let reason = args.get(2).and_then(Value::str).unwrap_or("").to_owned();
                self.state.fetcher.socket_send(id, SocketCommand::Close(code, reason));
                Value::Undefined
            }
            op::IN_WORKER => Value::Bool(false),
            op::WORKER_START => {
                let url = self.state.url.join(str_arg(args, 0)?).map_err(|_| "The worker's address is not valid")?;
                // A worker runs with the page's rights, so its script must be the page's own.
                let own = matches!(url.scheme(), "blob" | "data")
                    || (url.scheme(), url.host_str(), url.port_or_known_default())
                        == (self.state.url.scheme(), self.state.url.host_str(), self.state.url.port_or_known_default());
                if !own {
                    return Err(format!("A worker's script must come from the page's own site, which {url} does not"));
                }
                if self.state.workers.len() >= MAX_WORKERS {
                    return Err("This page has too many workers already".into());
                }
                let Some(send) = self.state.fetcher.events() else {
                    return Err("Workers are not available here".into());
                };
                let id = self.state.next_worker;
                self.state.next_worker += 1;
                let tell = Box::new(move |event| send(ScriptEvent::Worker { id, event }));
                let worker = Worker::start(self.state.engine, url.clone(), tell)?;
                let module = args.get(2).is_some_and(Value::truthy);
                match args.get(1).and_then(Value::str) {
                    Some(source) => worker.run(Ok(source.to_owned()), module),
                    None => {
                        self.state.worker_scripts.push((id, url.clone(), module));
                        self.state.fetcher.fetch(url);
                    }
                }
                self.state.workers.insert(id, worker);
                Value::Num(id as f64)
            }
            op::WORKER_POST => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                if let Some(worker) = self.state.workers.get(&id) {
                    worker.post(str_arg(args, 1)?.to_owned());
                }
                Value::Undefined
            }
            op::WORKER_STOP => {
                let id = args.first().and_then(Value::num).unwrap_or(0.0) as u64;
                self.state.workers.remove(&id);
                self.state.worker_scripts.retain(|(worker, ..)| *worker != id);
                Value::Undefined
            }
            _ => return Err(format!("host call {op} is not available")),
        })
    }
}

/// One property of an element's computed style, as CSS text.
fn computed_style(doc: &BaseDocument, id: NodeId, name: &str) -> Option<String> {
    use style::properties::PropertyId;
    let node = doc.get_node(id)?;
    // Sizes are reported as laid out, which is what scripts want from them (`auto` is no use).
    if matches!(name, "width" | "height") && node.is_element() {
        let layout = node.final_layout();
        let px = if name == "width" { layout.content_box_width() } else { layout.content_box_height() };
        return Some(format!("{px}px"));
    }
    let styles = node.primary_styles()?;
    let property = PropertyId::parse_enabled_for_all_content(name).ok()?;
    match property.as_shorthand() {
        // Shorthands have no single value; `dom.js` puts the common ones together.
        Ok(_) => None,
        Err(longhand) => Some(styles.computed_value_to_string(longhand)),
    }
}

/// Elements whose text is not escaped when serialized.
const RAW_TEXT: &[&str] = &["script", "style", "xmp", "iframe", "noembed", "noframes", "plaintext"];
/// Elements with no end tag.
const VOID: &[&str] =
    &["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"];

/// Writes a node as HTML, the way `innerHTML` reads it back (the HTML fragment serialization
/// algorithm). `raw`: the parent is an element whose text is written as is.
fn serialize(doc: &BaseDocument, id: NodeId, raw: bool, out: &mut String) {
    let Some(node) = doc.get_node(id) else { return };
    match &node.data {
        NodeData::Element(el) => {
            let name = &*el.name.local;
            out.push('<');
            out.push_str(name);
            for attr in el.attrs() {
                out.push(' ');
                out.push_str(&attr.name.local);
                out.push_str("=\"");
                for c in attr.value.chars() {
                    match c {
                        '&' => out.push_str("&amp;"),
                        '"' => out.push_str("&quot;"),
                        '\u{a0}' => out.push_str("&nbsp;"),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            out.push('>');
            if VOID.contains(&name) {
                return;
            }
            let raw = RAW_TEXT.contains(&name);
            for child in &node.children {
                serialize(doc, *child, raw, out);
            }
            out.push_str("</");
            out.push_str(name);
            out.push('>');
        }
        NodeData::Text(text) if raw => out.push_str(&text.content),
        NodeData::Text(text) => {
            for c in text.content.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '\u{a0}' => out.push_str("&nbsp;"),
                    c => out.push(c),
                }
            }
        }
        NodeData::Comment { contents } => {
            out.push_str("<!--");
            out.push_str(contents);
            out.push_str("-->");
        }
        _ => {
            for child in &node.children {
                serialize(doc, *child, false, out);
            }
        }
    }
}

/// Is this `<script type>` one we run as a classic script?
fn is_classic(kind: Option<&str>) -> bool {
    let kind = kind.unwrap_or("").trim().to_ascii_lowercase();
    kind.is_empty()
        || matches!(
            kind.as_str(),
            "text/javascript"
                | "application/javascript"
                | "application/x-javascript"
                | "text/ecmascript"
                | "application/ecmascript"
        )
}

/// Something from the network that a page's scripts were waiting for.
pub enum ScriptEvent {
    /// The text at `url` arrived (or could not be had).
    Resource { url: Url, result: Result<String, String> },
    /// A `fetch()` got its answer (or failed, with why).
    Fetched { id: u64, result: Result<FetchResponse, String> },
    /// One of the page's workers has something to say.
    Worker { id: u64, event: WorkerEvent },
    /// More of a streaming answer's body.
    FetchChunk { id: u64, bytes: Vec<u8> },
    /// A streaming answer's body is over (or broke off, with why).
    FetchEnd { id: u64, error: Option<String> },
    /// Something happened to one of the page's WebSockets.
    Socket { id: u64, event: SocketEvent },
}

/// Which requests carry the user's cookies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Credentials {
    Omit,
    SameOrigin,
    Include,
}

/// A request a script makes with `fetch()` or `XMLHttpRequest`.
pub struct FetchRequest {
    pub method: String,
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub credentials: Credentials,
    /// `mode: "no-cors"`: the request goes out, but the script may not read the answer.
    pub no_cors: bool,
}

pub struct FetchResponse {
    pub status: u16,
    pub status_text: String,
    /// The address after redirects.
    pub url: Url,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The script may know nothing about it (a `no-cors` answer from another origin).
    pub opaque: bool,
    /// The body follows in `FetchChunk` events, and a `FetchEnd`.
    pub streaming: bool,
}

/// How scripts get at the network. Answers come back as [`ScriptEvent`]s, through the app.
pub trait Fetcher {
    fn fetch(&self, url: Url);

    /// Starts a script's request for the page at `page`; the answer is a `Fetched` event.
    fn request(&self, id: u64, page: &Url, request: FetchRequest);

    /// Gives up on a request that hasn't been answered.
    fn abort(&self, _id: u64) {}

    /// `document.cookie` for the page at `url`.
    fn cookies(&self, _url: &Url) -> String {
        String::new()
    }

    fn set_cookie(&self, _url: &Url, _text: &str) {}

    /// Opens WebSocket `id` to `url` for the page at `page`; what happens to it comes back as
    /// `Socket` events. False if sockets can't be had here.
    fn socket_open(&self, _id: u64, _page: &Url, _url: Url, _protocols: Vec<String>) -> bool {
        false
    }

    /// Something for socket `id` to do. Ignored if it is closed.
    fn socket_send(&self, _id: u64, _command: SocketCommand) {}

    /// The container's `localStorage`, if pages here have one that outlasts them.
    fn storage(&self) -> Option<std::sync::Arc<crate::storage::WebStorage>> {
        None
    }

    /// A way to hand this page's scripts an event from another thread (its workers use it).
    /// `None` if nothing here listens for such events.
    fn events(&self) -> Option<Box<dyn Fn(ScriptEvent) + Send>> {
        None
    }

    /// Fetches right now, blocking, for a module the engine asks for that wasn't fetched ahead
    /// (one named only at run time by `import(...)`). `None` if blocking isn't possible here.
    fn fetch_now(&self, _url: &Url) -> Option<Result<String, String>> {
        None
    }

    /// [`Fetcher::fetch_now`] for several at once (all in flight together), in their order.
    fn fetch_all_now(&self, urls: &[Url]) -> Option<Vec<Result<String, String>>> {
        urls.iter().map(|u| self.fetch_now(u)).collect()
    }
}

/// A script waiting its turn.
struct Queued {
    node: NodeId,
    /// An ES module rather than a classic script.
    module: bool,
    /// `None`: inline; the text is read when its turn comes (an earlier script may change it).
    src: Option<Url>,
    /// Added by a script rather than the parser: runs when it arrives, in no particular order,
    /// and its element gets a `load` or `error` event.
    dynamic: bool,
}

impl Scripting {
    /// Starts JavaScript for a freshly parsed page: runs its scripts in document order, external
    /// ones as they arrive (see [`Scripting::on_event`]). `None` if the page has no scripts or the
    /// engine cannot start. With `virtual_clock`, time stands still except in
    /// [`Scripting::settle`].
    pub fn start(
        engine: &js::Engine,
        doc: &mut BaseDocument,
        url: &Url,
        virtual_clock: bool,
        fetcher: Box<dyn Fetcher>,
    ) -> Option<Scripting> {
        // A page without scripts costs nothing: no engine is started for it.
        if !doc.query_selector("script").is_ok_and(|found| found.is_some()) {
            return None;
        }
        let mut state = State {
            url: url.clone(),
            started: Instant::now(),
            virtual_now: virtual_clock.then_some(0.0),
            wake: None,
            navigate: None,
            stale_layout: false,
            requested: Vec::new(),
            fetcher,
            import_map: js::modules::ImportMap::default(),
            modules: std::collections::HashMap::new(),
            event_default: true,
            fetches: std::collections::HashMap::new(),
            next_fetch: 1,
            engine: *engine,
            workers: std::collections::HashMap::new(),
            next_worker: 1,
            worker_scripts: Vec::new(),
            history: Vec::new(),
            next_socket: 1,
            live_sockets: 0,
            streams: std::collections::HashSet::new(),
            wasm: None,
            caret: None,
            clipboard: None,
        };
        // The runtime's first act is `dom.js`, which already talks to the page.
        let created = js::with_host(&mut PageHost { doc, state: &mut state }, || (engine.create)());
        let rt = match created {
            Ok(rt) => rt,
            Err(e) => {
                js::take_console();
                eprintln!("lineal: JavaScript could not start: {e}");
                return None;
            }
        };
        let mut scripting = Scripting {
            rt,
            state,
            errors: Vec::new(),
            notices: Vec::new(),
            engine_modules: engine.modules,
            module_wanted: std::collections::HashSet::new(),
            module_pending: 0,
            queue: std::collections::VecDeque::new(),
            dynamic: Vec::new(),
            arrived: std::collections::HashMap::new(),
            loaded: false,
            ran: 0,
        };
        scripting.enqueue_page_scripts(doc);
        scripting.advance(doc);
        Some(scripting)
    }

    fn eval(&mut self, doc: &mut BaseDocument, name: &str, source: &str) -> Result<(), JsError> {
        let Scripting { rt, state, .. } = self;
        let result = js::with_host(&mut PageHost { doc, state }, || rt.eval(name, source));
        self.start_requested(doc);
        result
    }

    fn eval_module(&mut self, doc: &mut BaseDocument, url: &str, source: &str) -> Result<(), JsError> {
        let Scripting { rt, state, .. } = self;
        let result = js::with_host(&mut PageHost { doc, state }, || rt.eval_module(url, source));
        self.start_requested(doc);
        result
    }

    /// Runs glue code that must not fail; a failure here is a bug in `dom.js`, so it is reported.
    fn glue(&mut self, doc: &mut BaseDocument, source: &str) {
        if let Err(e) = self.eval(doc, "lineal:glue", source) {
            self.errors.push(format!("internal: {e}"));
        }
    }

    /// Scripts that running code just added to the page (`RUN_SCRIPT`): fetch them.
    fn start_requested(&mut self, doc: &mut BaseDocument) {
        for node in std::mem::take(&mut self.state.requested) {
            let src = doc.get_node(node).and_then(|n| n.attr(LocalName::from("src")));
            let Some(url) = src.and_then(|s| self.state.url.join(s).ok()) else { continue };
            self.glue(doc, &format!("console.debug({})", json_string(&format!("script requested {url}"))));
            self.dynamic.push(Queued { node, module: false, src: Some(url.clone()), dynamic: true });
            if !self.arrived.contains_key(&url) {
                self.state.fetcher.fetch(url);
            }
        }
    }

    /// Queues the parser's scripts: classic ones first, then the deferred ones and the modules,
    /// each group in document order (all of them run after parsing here, which is what `defer`
    /// and modules ask for anyway).
    fn enqueue_page_scripts(&mut self, doc: &mut BaseDocument) {
        let scripts: Vec<NodeId> = doc.query_selector_all("script").map(|ids| ids.to_vec()).unwrap_or_default();
        let mut deferred = Vec::new();
        let mut skipped_modules = 0;
        for node in scripts {
            let Some(el) = doc.get_node(node) else { continue };
            let has = |name: &str| el.attr(LocalName::from(name)).is_some();
            let kind = el.attr(LocalName::from("type")).unwrap_or("").trim().to_ascii_lowercase();
            if kind == "importmap" {
                // Only the first one counts, and only before any module has been asked for.
                if self.module_wanted.is_empty() {
                    match js::modules::ImportMap::parse(&el.text_content(), &self.state.url) {
                        Ok(map) => self.state.import_map = map,
                        Err(e) => self.notices.push(e),
                    }
                }
                continue;
            }
            let module = kind == "module";
            if module && !self.engine_modules {
                skipped_modules += 1;
                continue;
            }
            // `nomodule` scripts are the fallback for engines without modules.
            if !module && (!is_classic(Some(&kind)) || (has("nomodule") && self.engine_modules)) {
                continue; // data blocks never run
            }
            let src = match el.attr(LocalName::from("src")) {
                Some(src) => match self.state.url.join(src) {
                    Ok(url) => Some(url),
                    Err(_) => continue,
                },
                None => None,
            };
            let later = module || (src.is_some() && (has("defer") || has("async")));
            match (&src, module) {
                (Some(url), true) => self.want_module(url.clone()),
                (Some(url), false) => self.state.fetcher.fetch(url.clone()),
                // An inline module's imports can be fetched while earlier scripts run.
                (None, true) => {
                    let text = el.text_content();
                    let base = self.state.url.clone();
                    self.want_imports_of(&text, &base);
                }
                (None, false) => {}
            }
            let queued = Queued { node, module, src, dynamic: false };
            if later { deferred.push(queued) } else { self.queue.push_back(queued) }
        }
        self.queue.extend(deferred);
        if skipped_modules > 0 {
            self.notices.push(format!(
                "This build's JavaScript engine cannot load ES modules yet: {skipped_modules} module script(s) on this page did not run"
            ));
        }
    }

    /// Asks the network for a module, once.
    fn want_module(&mut self, url: Url) {
        if self.module_wanted.insert(url.clone()) {
            self.module_pending += 1;
            self.state.fetcher.fetch(url);
        }
    }

    /// Asks for everything `source` (the module at `base`) statically imports. Their own imports
    /// follow as each arrives.
    fn want_imports_of(&mut self, source: &str, base: &Url) {
        for specifier in js::imports::static_imports(source) {
            // What can't be resolved is the engine's to report, when it runs the import.
            if let Ok(url) = self.state.import_map.resolve(&specifier, base) {
                self.want_module(url);
            }
        }
    }

    /// Runs every script whose turn has come and whose text is here; then, once, the load events.
    fn advance(&mut self, doc: &mut BaseDocument) {
        // The page is on its way elsewhere: nothing more of it needs to load or run.
        if self.state.navigate.is_some() {
            self.queue.clear();
            self.dynamic.clear();
            self.loaded = true;
            return;
        }
        // Scripts added by scripts run as soon as they arrive.
        let mut i = 0;
        while i < self.dynamic.len() {
            let url = self.dynamic[i].src.clone().expect("dynamic scripts are external");
            match self.arrived.get(&url).cloned() {
                Some(result) => {
                    let queued = self.dynamic.remove(i);
                    self.run(doc, queued, Some(result));
                    i = 0; // running it may have added more
                }
                None => i += 1,
            }
        }
        while let Some(front) = self.queue.front() {
            let text = match &front.src {
                // A module runs once everything it imports, however deep, is here.
                _ if front.module && self.module_pending > 0 => return,
                Some(url) if front.module => {
                    Some(self.state.modules.remove(url.as_str()).unwrap_or_else(|| Err("it was not fetched".into())))
                }
                Some(url) => match self.arrived.get(url).cloned() {
                    Some(result) => Some(result),
                    None => return, // still on its way; later scripts wait for it
                },
                None => None,
            };
            let queued = self.queue.pop_front().expect("front exists");
            self.run(doc, queued, text);
            if self.state.navigate.is_some() {
                return self.advance(doc); // it asked to leave: stop here
            }
        }
        if !self.loaded {
            self.loaded = true;
            self.glue(doc, "__lineal.script(null); __lineal.loaded()");
        }
    }

    /// Runs one script. `fetched`: an external script's text, or why it could not be had.
    fn run(&mut self, doc: &mut BaseDocument, queued: Queued, fetched: Option<Result<String, String>>) {
        let node = queued.node.as_u64();
        // A script that left the document before its turn does not run.
        if doc.get_node(queued.node).is_none_or(|n| !n.flags.is_in_document()) && !queued.dynamic {
            return;
        }
        let (name, source) = match (&queued.src, fetched) {
            (Some(url), Some(Ok(text))) => (url.to_string(), text),
            (Some(url), Some(Err(why))) => {
                let message = format!("Could not load the script {url}: {why}");
                // (A filtered script is routine, not a problem worth a warning.)
                let level = if why.starts_with("blocked") { "debug" } else { "warn" };
                self.glue(
                    doc,
                    &format!("console.{level}({}); __lineal.scriptDone({node}, false)", json_string(&message)),
                );
                return;
            }
            _ => {
                self.ran += 1;
                let text = doc.get_node(queued.node).map(|n| n.text_content()).unwrap_or_default();
                let mut name = self.state.url.clone();
                name.set_fragment(Some(&format!("script{}", self.ran)));
                (name.to_string(), text)
            }
        };
        if source.trim().is_empty() {
            return;
        }
        let external = queued.src.is_some();
        if external {
            let kind = if queued.dynamic { "added script" } else { "script" };
            self.glue(
                doc,
                &format!("console.debug({})", json_string(&format!("{kind} {name} ({} bytes)", source.len()))),
            );
        }
        // (`document.currentScript` is null while a module runs.)
        self.glue(
            doc,
            &if queued.module { "__lineal.script(null)".to_string() } else { format!("__lineal.script({node})") },
        );
        let outcome =
            if queued.module { self.eval_module(doc, &name, &source) } else { self.eval(doc, &name, &source) };
        match outcome {
            Ok(()) => {}
            Err(JsError::Thrown(message)) => {
                // Like a browser: report it and carry on with the next script.
                self.glue(doc, &format!("__lineal.report({})", json_string(&message)));
                self.errors.push(message);
            }
            Err(JsError::Crashed(message)) => {
                self.errors.push(format!("JavaScript engine failure: {message}"));
                self.queue.clear();
                self.dynamic.clear();
                return;
            }
        }
        // (Only external scripts announce themselves with a `load` event.)
        let done = if external { format!("; __lineal.scriptDone({node}, true)") } else { String::new() };
        self.glue(doc, &format!("__lineal.script(null){done}"));
    }

    /// Delivers a user event to the page's scripts (`node`: its target, or the window).
    /// `init` is a JavaScript object literal with the event's details. Returns whether the
    /// event's usual effect (following a link, typing a character...) should still happen.
    pub fn dispatch(&mut self, doc: &mut BaseDocument, node: Option<NodeId>, kind: &str, init: &str) -> bool {
        self.state.event_default = true;
        let target = node.map(|n| n.as_u64().to_string()).unwrap_or_else(|| "null".into());
        self.glue(doc, &format!("__lineal.dispatch({target}, {}, {init})", json_string(kind)));
        self.state.event_default
    }

    /// Back or forward by `delta` entries, if that stays among the entries this page made
    /// itself with `history.pushState`: the page is told (`popstate`) and nothing is loaded.
    /// Returns false if it leads out of the page.
    pub fn traverse(&mut self, doc: &mut BaseDocument, delta: isize) -> bool {
        self.state.event_default = false;
        self.glue(doc, &format!("__lineal.traverse({delta})"));
        self.state.event_default
    }

    /// What scripts did to the session history since this was last asked.
    pub fn take_history_changes(&mut self) -> Vec<HistoryChange> {
        std::mem::take(&mut self.state.history)
    }

    /// The usual effect of a user event has happened: scripts hear about what it changed
    /// (`change` on a ticked checkbox, for instance).
    pub fn after_default(&mut self, doc: &mut BaseDocument) {
        self.glue(doc, "__lineal.afterDefault()");
    }

    /// Runs `code` in the page; what it throws is reported like any script error.
    pub fn run_code(&mut self, doc: &mut BaseDocument, code: &str) {
        if let Err(JsError::Thrown(message)) = self.eval(doc, "lineal:--js", code) {
            self.glue(doc, &format!("__lineal.report({})", json_string(&message)));
        }
    }

    /// Something the scripts were waiting for arrived.
    pub fn on_event(&mut self, doc: &mut BaseDocument, event: ScriptEvent) {
        match event {
            ScriptEvent::Resource { url, result }
                if self.state.worker_scripts.iter().any(|(_, wanted, _)| *wanted == url) =>
            {
                let State { worker_scripts, workers, .. } = &mut self.state;
                worker_scripts.retain(|(id, wanted, module)| {
                    if *wanted != url {
                        return true;
                    }
                    if let Some(worker) = workers.get(id) {
                        worker.run(result.clone(), *module);
                    }
                    false
                });
            }
            ScriptEvent::Socket { id, event } => {
                let call = match event {
                    SocketEvent::Open(protocol) => {
                        format!("__lineal.socket({id}, \"open\", {})", json_string(&protocol))
                    }
                    SocketEvent::Text(text) => format!("__lineal.socket({id}, \"text\", {})", json_string(&text)),
                    SocketEvent::Binary(bytes) => {
                        let binary: String = bytes.iter().map(|b| *b as char).collect();
                        format!("__lineal.socket({id}, \"binary\", {})", json_string(&binary))
                    }
                    SocketEvent::Error(why) => format!("__lineal.socket({id}, \"error\", {})", json_string(&why)),
                    SocketEvent::Closed { code, reason, clean } => {
                        self.state.live_sockets = self.state.live_sockets.saturating_sub(1);
                        format!("__lineal.socket({id}, \"close\", {code}, {}, {clean})", json_string(&reason))
                    }
                };
                self.glue(doc, &call);
            }
            ScriptEvent::Worker { id, event } => {
                let Some(worker) = self.state.workers.get(&id) else { return };
                worker.heard();
                match event {
                    WorkerEvent::Message(data) => {
                        self.glue(doc, &format!("__lineal.workerEvent({id}, \"message\", {})", json_string(&data)));
                    }
                    WorkerEvent::Error(message) => {
                        self.glue(doc, &format!("__lineal.workerEvent({id}, \"error\", {})", json_string(&message)));
                    }
                    WorkerEvent::Console(line) => js::console_push(line.level, line.text),
                }
            }
            ScriptEvent::Resource { url, result } => {
                if self.module_wanted.contains(&url) && !self.state.modules.contains_key(url.as_str()) {
                    self.module_pending = self.module_pending.saturating_sub(1);
                    if let Ok(source) = &result {
                        self.want_imports_of(&source.clone(), &url);
                    }
                    self.state.modules.insert(url.to_string(), result);
                } else {
                    self.arrived.insert(url, result);
                }
            }
            ScriptEvent::FetchChunk { id, bytes } => {
                let binary: String = bytes.iter().map(|b| *b as char).collect();
                self.glue(doc, &format!("__lineal.fetchChunk({id}, {})", json_string(&binary)));
            }
            ScriptEvent::FetchEnd { id, error } => {
                self.state.streams.remove(&id);
                let error = error.map_or("null".into(), |e| json_string(&e));
                self.glue(doc, &format!("__lineal.fetchEnd({id}, {error})"));
            }
            ScriptEvent::Fetched { id, result } => {
                if result.as_ref().is_ok_and(|r| r.streaming) {
                    self.state.streams.insert(id);
                }
                self.state.fetches.insert(id, result);
                // The body stays here until the script reads it, or lets go of the response.
                self.glue(doc, &format!("__lineal.fetched({id})"));
            }
        }
        self.advance(doc);
    }

    /// The engine's memory for this page: bytes and live objects, if it says.
    pub fn memory(&self) -> Option<(usize, usize)> {
        self.rt.memory()
    }

    /// Text the page copied (taken, not kept).
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.state.clipboard.take()
    }

    /// Where the caret is in an element the page edits: a text node (or element) and an offset.
    pub fn caret(&self) -> Option<(NodeId, usize)> {
        self.state.caret
    }

    /// How many WebSockets the page has open (they can bring news at any time).
    pub fn live_sockets(&self) -> usize {
        self.state.live_sockets + self.state.streams.len()
    }

    /// Nothing is left to load or run (timers aside).
    pub fn idle(&self) -> bool {
        self.loaded
            && self.queue.is_empty()
            && self.dynamic.is_empty()
            && !self.state.workers.values().any(Worker::busy)
    }

    /// Runs timers that are due.
    pub fn tick(&mut self, doc: &mut BaseDocument) {
        if self.state.wake.is_some_and(|at| at <= self.state.now()) {
            self.state.wake = None;
            self.glue(doc, "__lineal.tick()");
        }
    }

    /// With a virtual clock: lets `ms` of page time pass (timers that come due run). Used while
    /// waiting on the network, so that timers and requests still interleave as they would live.
    pub fn pass_time(&mut self, doc: &mut BaseDocument, ms: f64) {
        let Some(now) = self.state.virtual_now else { return };
        let until = now + ms;
        let mut rounds = 0;
        while let Some(at) = self.state.wake.filter(|at| *at <= until && rounds < 10_000) {
            self.state.virtual_now = Some(at.max(self.state.virtual_now.unwrap_or(at)));
            self.tick(doc);
            rounds += 1;
        }
        self.state.virtual_now = Some(until);
    }

    /// For `--dump`: lets up to `budget_ms` of page time pass, running timers as they come due.
    pub fn settle(&mut self, doc: &mut BaseDocument, budget_ms: f64) {
        let mut rounds = 0;
        let limit = self.state.virtual_now.unwrap_or(0.0) + budget_ms;
        while let (Some(at), Some(now)) = (self.state.wake, self.state.virtual_now) {
            if at > limit || rounds >= 10_000 {
                break;
            }
            self.state.virtual_now = Some(at.max(now));
            self.tick(doc);
            rounds += 1;
        }
    }

    /// How long until the page's timers next need [`Scripting::tick`], if they do at all.
    pub fn next_wake(&self) -> Option<std::time::Duration> {
        let wait = (self.state.wake? - self.state.now()).max(0.0);
        Some(std::time::Duration::from_secs_f64(wait / 1000.0))
    }

    /// The page's address as scripts see it (`history.pushState` changes it without loading).
    pub fn location(&self) -> &Url {
        &self.state.url
    }

    pub fn navigation_pending(&self) -> bool {
        self.state.navigate.is_some()
    }

    /// Where a script asked to navigate, if it did.
    pub fn take_navigation(&mut self) -> Option<(Url, bool)> {
        self.state.navigate.take()
    }
}

/// A JavaScript string literal for `s`.
pub(crate) fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
