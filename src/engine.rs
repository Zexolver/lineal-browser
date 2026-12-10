//! The page engine: a Blitz document (Stylo CSS + Taffy layout) wired to Lineal's network stack,
//! history and terminal painter.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use blitz_dom::{BaseDocument, DocumentConfig};
use blitz_html::HtmlDocument;
use blitz_traits::events::{
    BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, BlitzWheelDelta, BlitzWheelEvent, KeyState, MouseEventButton,
    MouseEventButtons, PointerCoords, PointerDetails, UiEvent,
};
use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use blitz_traits::net::{Body, Bytes, NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, ShellProvider, Viewport};
use keyboard_types::{Code, Key, Location, Modifiers};
use parley::fontique::{Blob, Collection, CollectionOptions, GenericFamily, SourceCache};
use tokio::sync::mpsc::UnboundedSender;
use url::Url;

use crate::app::Msg;
use crate::paint::{CELL_H, CELL_W, Grid, Painter, RowMap};
use crate::script::Scripting;

/// The monospace font every page is drawn with, so text lands exactly on the character grid.
const FONT_REGULAR: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono.ttf");
const FONT_BOLD: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono-Bold.ttf");
const FONT_FAMILY: &str = "DejaVu Sans Mono";

/// Keyboard focus highlight (a terminal can't show a thin focus ring well).
const FOCUS_BG: &str = "#ffd75e";

/// Biggest subresource (stylesheet, image…) we download.
const MAX_RESOURCE: usize = 10 * 1024 * 1024;

/// Shared by all pages: fonts, network and the channel back to the app.
pub struct Engine {
    font_ctx: parley::FontContext,
    net: Arc<Net>,
    nav: Arc<Nav>,
    shell: Arc<Shell>,
    ua_css: String,
    /// The channel back to the app (answers to what scripts ask of the network).
    tx: UnboundedSender<Msg>,
    /// Numbers pages, so an answer meant for a page that is gone can be told apart.
    next_page: std::sync::atomic::AtomicU64,
    /// The JavaScript engine pages run their scripts with, if this build has one.
    js: Option<crate::js::Engine>,
    /// `--dump`: scripts see a clock that only moves when the page is told to wait.
    virtual_clock: bool,
}

impl Engine {
    pub fn new(client: crate::net::Http, tx: UnboundedSender<Msg>) -> Engine {
        let mut font_ctx = parley::FontContext {
            source_cache: SourceCache::new_shared(),
            // No system fonts: the identity fonts below cover every character, the same on every machine.
            collection: Collection::new(CollectionOptions { shared: true, system_fonts: false }),
        };
        let mut ours = Vec::new();
        for font in [FONT_REGULAR, FONT_BOLD] {
            let families = font_ctx.collection.register_fonts(Blob::new(Arc::new(font) as _), None);
            ours.extend(families.into_iter().map(|(id, _)| id));
        }
        ours.dedup();
        font_ctx.collection.register_fonts(Blob::new(Arc::new(blitz_dom::BULLET_FONT) as _), None);
        // Everything the bundled font lacks (other scripts, emoji, symbols) is covered by generated
        // "identity" fonts on the same grid; see `idfont`.
        let grid = skrifa::FontRef::new(FONT_REGULAR).ok().and_then(|f| {
            use skrifa::MetadataProvider;
            let (size, loc) = (skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default());
            let m = f.metrics(size, loc);
            let cell = f.glyph_metrics(size, loc).advance_width(f.charmap().map('M')?)?;
            Some((m.units_per_em, cell as u16, m.ascent as i16, m.descent as i16))
        });
        let (upem, cell, ascent, descent) = grid.unwrap_or((2048, 1233, 1901, -483));
        let mut identity = Vec::new();
        let mut identity_names = String::new();
        for font in crate::idfont::fonts(upem, cell, ascent, descent) {
            let families = font_ctx.collection.register_fonts(font.blob.clone(), None);
            identity.extend(families.into_iter().map(|(id, _)| id));
            identity_names += &format!(", '{}'", font.family);
        }
        // Our font comes first for every generic family too, so text that doesn't go through the
        // page stylesheet (form fields use a built-in `sans-serif`) still lands on the grid.
        // System fonts stay behind it as fallbacks for scripts it doesn't cover.
        for generic in [
            GenericFamily::SansSerif,
            GenericFamily::Serif,
            GenericFamily::Monospace,
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::UiSerif,
            GenericFamily::UiMonospace,
            GenericFamily::Cursive,
            GenericFamily::Fantasy,
        ] {
            font_ctx.collection.set_generic_families(generic, ours.iter().chain(&identity).copied());
        }
        // Pick the font size whose advance is exactly one cell wide.
        let advance = skrifa::FontRef::new(FONT_REGULAR)
            .ok()
            .and_then(|f| {
                use skrifa::MetadataProvider;
                let upem = f
                    .metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default())
                    .units_per_em as f64;
                let gid = f.charmap().map('M')?;
                let adv = f
                    .glyph_metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default())
                    .advance_width(gid)? as f64;
                Some(adv / upem)
            })
            .unwrap_or(0.602);
        let font_size = CELL_W / advance;
        // User-agent `!important` rules beat everything a page says (CSS cascade), which is how we
        // keep every page on the grid: one font, one size, one line height.
        // Tables use separate borders: Blitz's collapsed-border painting draws lines between all
        // rows even when a table has no borders, and 1-2px spacing is invisible in a terminal anyway.
        let ua_css = format!(
            "*, *::before, *::after, input, textarea, select, button {{ \
                font-family: '{FONT_FAMILY}'{identity_names} !important; font-size: {font_size:.4}px !important; \
                line-height: {CELL_H}px !important; letter-spacing: 0 !important; word-spacing: 0 !important; }} \
             a:focus, button:focus, select:focus, [tabindex]:focus, input[type=submit]:focus, \
             input[type=button]:focus, input[type=checkbox]:focus, input[type=radio]:focus {{ \
                background-color: {FOCUS_BG} !important; color: #15141a !important; outline: none !important; }} \
             input:focus, textarea:focus {{ outline: none !important; }} \
             table {{ border-collapse: separate !important; border-spacing: 0 !important; }}"
        );
        let shell = Arc::new(Shell { tx: tx.clone(), queued: std::sync::atomic::AtomicBool::new(false) });
        Engine {
            font_ctx,
            net: Arc::new(Net {
                client,
                rt: tokio::runtime::Handle::current(),
                pending: Arc::new(AtomicUsize::new(0)),
                source: Mutex::new(None),
                cache: Arc::new(Mutex::new(HashMap::new())),
                swatches: Mutex::new(HashMap::new()),
                shell: shell.clone(),
            }),
            nav: Arc::new(Nav { tx: tx.clone() }),
            shell,
            ua_css,
            tx,
            next_page: std::sync::atomic::AtomicU64::new(1),
            js: None,
            virtual_clock: false,
        }
    }

    /// Makes pages run their scripts with `js` (see [`Engine::page`]).
    pub fn with_js(mut self, js: Option<crate::js::Engine>, virtual_clock: bool) -> Engine {
        if js.is_some() {
            // With scripts running, the fallback content for "no JavaScript" must not show.
            self.ua_css += " noscript { display: none !important; }";
        }
        self.js = js;
        self.virtual_clock = virtual_clock;
        self
    }

    /// The app got the redraw request; later changes may ask again.
    pub fn redraw_seen(&self) {
        self.shell.queued.store(false, Ordering::Relaxed);
    }

    /// Subresource fetches still in flight.
    pub fn pending(&self) -> usize {
        self.net.pending.load(Ordering::Relaxed)
    }

    pub fn page(&self, html: &str, url: &Url, cols: usize, rows: usize) -> Page {
        let (w, h) = viewport_px(cols, rows);
        *self.net.source.lock().unwrap() = Some(url.clone());
        let config = DocumentConfig {
            viewport: Some(Viewport::new(w, h, 1.0, ColorScheme::Light)),
            base_url: Some(url.to_string()),
            ua_stylesheets: Some(vec![self.ua_css.clone()]),
            net_provider: Some(self.net.clone()),
            navigation_provider: Some(self.nav.clone()),
            shell_provider: Some(self.shell.clone()),
            font_ctx: Some(self.font_ctx.clone()),
            // Lets scripts parse HTML into the page (`innerHTML`).
            html_parser_provider: Some(Arc::new(blitz_html::HtmlProvider)),
            ..Default::default()
        };
        let mut doc = HtmlDocument::from_html(html, config);
        resolve(&mut doc);
        let id = self.next_page.fetch_add(1, Ordering::Relaxed);
        let script = self.js.as_ref().and_then(|js| {
            let fetcher = ScriptNet {
                net: self.net.clone(),
                tx: self.tx.clone(),
                page: id,
                requests: Mutex::new(HashMap::new()),
                sockets: Mutex::new(HashMap::new()),
            };
            Scripting::start(js, &mut doc, url, self.virtual_clock, Box::new(fetcher))
        });
        let mut page = Page {
            id,
            doc,
            net: self.net.clone(),
            painter: Painter::default(),
            map: RowMap::default(),
            pointer_cell: None,
            cols,
            rows,
            script,
            script_focus: None,
            bugs: 0,
        };
        if let Some(fragment) = url.fragment() {
            page.doc.scroll_to_fragment(fragment);
        }
        page
    }
}

/// Runs style and layout with CSS transitions and animations jumping straight to their end.
/// A terminal has nothing to animate with, and an element caught half way through a fade-in
/// would simply stay invisible; so the animation clock leaps ahead on every pass, and a pass
/// that started something is followed by one that finishes it.
pub(crate) fn resolve(doc: &mut BaseDocument) {
    static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let leap = || CLOCK.fetch_add(1, Ordering::Relaxed) as f64 * 1.0e6;
    // Blitz finds what is under the pointer at the end of each layout, in the text it laid out
    // before: text laid out from nodes that are gone since makes it panic (a user's Lineal did,
    // at start); such text is built again first.
    rebuild_text_of_gone_nodes(doc);
    // And whatever Blitz still panics on costs this layout, not the browser.
    let guarded = |doc: &mut BaseDocument| {
        if let Err(report) = crate::js::contain_traced(|| doc.resolve(leap())) {
            crate::crash_log(&format!("{} (laying out)\n{report}", doc.base_url()));
        }
    };
    guarded(doc);
    if doc.is_animating() {
        guarded(doc);
    }
    relayout_stale_text(doc, guarded);
    rebreak_text(doc);
    fix_containing_blocks(doc);
    hide_clipped_away(doc);
    place_hoisted(doc);
}

/// Text meant for screen readers only is kept out of sight with a clip that hides all of its
/// box (`clip-path: inset(50%)`, `clip: rect(0 0 0 0)`) on an absolutely positioned box with
/// `overflow: hidden`. Blitz paints neither clip, so the text showed ("Unread" all over
/// GitHub's issue list). Such a box gets no size: its overflow clip then hides what is in it.
fn hide_clipped_away(doc: &mut BaseDocument) {
    use style::computed_values::overflow_x::T as Overflow;
    use style::computed_values::position::T as Position;
    use style::properties::PropertyId;
    let (Ok(clip_path), Ok(clip)) =
        (PropertyId::parse_enabled_for_all_content("clip-path"), PropertyId::parse_enabled_for_all_content("clip"))
    else {
        return;
    };
    let (Err(clip_path), Err(clip)) = (clip_path.as_shorthand(), clip.as_shorthand()) else { return };
    let hidden: Vec<blitz_dom::NodeId> = doc
        .tree()
        .iter()
        .filter(|(_, node)| {
            let Some(styles) = node.primary_styles() else { return false };
            let clips = |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Clip);
            if !matches!(styles.clone_position(), Position::Absolute | Position::Fixed)
                || !clips(styles.clone_overflow_x())
                || !clips(styles.clone_overflow_y())
            {
                return false;
            }
            let size = node.final_layout().size;
            if size.width <= 0.0 && size.height <= 0.0 {
                return false;
            }
            let all = |id| clips_all(&styles.computed_value_to_string(id), size.width, size.height);
            all(clip_path) || all(clip)
        })
        .map(|(id, _)| id)
        .collect();
    for id in hidden {
        if let Some(node) = doc.get_node_mut(id) {
            node.final_layout_mut().size = Default::default();
            node.unrounded_layout_mut().size = Default::default();
        }
    }
}

/// Whether a computed `clip-path` (`inset(...)`) or `clip` (`rect(...)`) leaves nothing of a
/// box this big.
fn clips_all(value: &str, width: f32, height: f32) -> bool {
    let length = |token: &str, of: f32| -> Option<f32> {
        if let Some(p) = token.strip_suffix('%') {
            p.parse::<f32>().ok().map(|p| p / 100.0 * of)
        } else {
            token.strip_suffix("px").unwrap_or(token).parse().ok()
        }
    };
    let args = |prefix: &str| -> Option<Vec<String>> {
        let inner = value.trim().strip_prefix(prefix)?.strip_suffix(')')?;
        // (`inset()` may end with `round ...`: the corners do not matter here.)
        let inner = inner.split(" round ").next()?;
        Some(inner.split([' ', ',']).filter(|t| !t.is_empty()).map(str::to_owned).collect())
    };
    if let Some(a) = args("inset(") {
        // 1 to 4 values: top, right, bottom, left (as margins are written).
        let get = |i: usize| a.get(i).map(String::as_str);
        let (t, r, b, l) = match a.len() {
            1 => (get(0), get(0), get(0), get(0)),
            2 => (get(0), get(1), get(0), get(1)),
            3 => (get(0), get(1), get(2), get(1)),
            4 => (get(0), get(1), get(2), get(3)),
            _ => return false,
        };
        let v = |t: Option<&str>, of| t.and_then(|t| length(t, of));
        let (Some(t), Some(r), Some(b), Some(l)) = (v(t, height), v(r, width), v(b, height), v(l, width)) else {
            return false;
        };
        return t + b >= height || l + r >= width;
    }
    if let Some(a) = args("rect(") {
        // top, right, bottom, left as offsets from the top left corner; `auto` is the edge.
        let v = |i: usize, edge: f32| a.get(i).and_then(|t| if t == "auto" { Some(edge) } else { length(t, edge) });
        let (Some(t), Some(r), Some(b), Some(l)) = (v(0, 0.0), v(1, width), v(2, height), v(3, 0.0)) else {
            return false;
        };
        return b <= t || r <= l;
    }
    false
}

/// What the layout left wrong in a way laying it out again (from scratch) puts right: blocks
/// whose children it skipped, and text laid out from nodes that are gone. Each is (node, two
/// sizes in bits) so that what a second layout leaves as it was is not tried again.
fn stale_text(doc: &BaseDocument) -> Vec<(blitz_dom::NodeId, u32, u32)> {
    let tree = doc.tree();
    STUCK_TEXT.with_borrow(|stuck| {
        tree.iter()
            .filter_map(|(id, node)| {
                if !node.is_element() {
                    return None;
                }
                // A block in a block that has width, laid out with none of its own (and not
                // asking for that), was skipped by the layout: its parent kept a measurement's
                // size. GitHub's repository sidebar, once React had filled it in.
                if node.final_layout().size.width == 0.0
                    && in_block_flow(node)
                    && node.style().size.width.is_auto()
                    && node.style().max_size.width.is_auto()
                    && let Some(parent_id) = node.layout_parent.get()
                    && let Some(parent) = tree.get(parent_id)
                    && lays_out_blocks(parent)
                {
                    let p = parent.unrounded_layout();
                    let width = p.size.width - p.padding.left - p.padding.right - p.border.left - p.border.right;
                    let key = (parent_id, width.to_bits(), 0);
                    return (width > 1.0 && !stuck.contains(&key)).then_some(key);
                }
                let text = node.element_data()?.inline_layout_data.as_ref()?;
                // Text laid out from nodes that are gone: what is under the mouse would be looked
                // up among them, and Blitz panics on a missing node.
                if text.layout.styles().iter().any(|style| !tree.contains_key(style.brush.id)) {
                    let key = (id, u32::MAX, u32::MAX);
                    return (!stuck.contains(&key)).then_some(key);
                }
                // (Text broken for another width than its box's is broken again in place:
                // see `rebreak_text`.)
                None
            })
            .collect()
    })
}

/// Blitz breaks an element's text into lines both when measuring and when laying out, in one
/// shared layout, so a measurement that comes after the final layout leaves the text broken for
/// another width than its box's (GitHub's issue titles stood a letter a line, its README ran off
/// its edge). Such text is broken again for its box, in place, and the boxes in it (labels,
/// buttons) moved along: the box is the right size, only its lines are not. (Laying it out again
/// does not help: a later measurement breaks it wrong again.)
fn rebreak_text(doc: &mut BaseDocument) {
    use parley::layout::{Alignment, AlignmentOptions};
    use style::values::specified::TextAlignKeyword;
    let scale = doc.viewport().scale();
    let stale: Vec<(blitz_dom::NodeId, f32, Alignment)> = doc
        .tree()
        .iter()
        .filter_map(|(id, node)| {
            if !node.is_element() {
                return None;
            }
            let text = node.element_data()?.inline_layout_data.as_ref()?;
            let l = node.unrounded_layout();
            let width = l.size.width
                - l.padding.left
                - l.padding.right
                - l.border.left
                - l.border.right
                - l.scrollbar_size.width;
            let broken_at = text.layout.layout_max_advance() / scale;
            let wrong =
                !text.layout.is_empty() && width > 0.0 && broken_at.is_finite() && (broken_at - width).abs() > 2.0;
            if !wrong {
                return None;
            }
            // As Blitz aligns it.
            let alignment = match node.primary_styles()?.clone_text_align() {
                TextAlignKeyword::Start => Alignment::Start,
                TextAlignKeyword::Left | TextAlignKeyword::MozLeft => Alignment::Left,
                TextAlignKeyword::Right | TextAlignKeyword::MozRight => Alignment::Right,
                TextAlignKeyword::Center | TextAlignKeyword::MozCenter => Alignment::Center,
                TextAlignKeyword::Justify => Alignment::Justify,
                TextAlignKeyword::End => Alignment::End,
            };
            Some((id, width, alignment))
        })
        .collect();
    for (id, width, alignment) in stale {
        let Some(text) =
            doc.get_node_mut(id).and_then(|n| n.element_data_mut()).and_then(|e| e.inline_layout_data.as_mut())
        else {
            continue;
        };
        // Where each box in the text (a label, a button) sits in its line, before and after.
        let boxes = |layout: &parley::Layout<blitz_dom::node::TextBrush>| {
            let mut at = HashMap::new();
            for line in layout.lines() {
                for item in line.items() {
                    if let parley::layout::PositionedLayoutItem::InlineBox(b) = item {
                        at.insert(b.id, (b.x, b.y));
                    }
                }
            }
            at
        };
        let before = boxes(&text.layout);
        text.layout.break_all_lines(Some(width * scale));
        text.layout.align(alignment, AlignmentOptions { align_when_overflowing: false });
        let after = boxes(&text.layout);
        // The boxes move with their place in the line (those taken out of the flow stay).
        for (box_id, (x, y)) in after {
            let Some(&(x0, y0)) = before.get(&box_id) else { continue };
            let (dx, dy) = ((x - x0) / scale, (y - y0) / scale);
            let Some(node) = doc.get_node_mut(blitz_dom::NodeId::from_u64(box_id)) else { continue };
            use style::computed_values::{float::T as Float, position::T as Position};
            let in_flow = node.primary_styles().is_some_and(|s| {
                !matches!(s.clone_position(), Position::Absolute | Position::Fixed) && s.clone_float() == Float::None
            });
            if in_flow && (dx != 0.0 || dy != 0.0) {
                node.unrounded_layout_mut().location.x += dx;
                node.unrounded_layout_mut().location.y += dy;
                node.final_layout_mut().location.x += dx;
                node.final_layout_mut().location.y += dy;
            }
        }
    }
}

/// Marks for building again (boxes and text) every element whose text layout names a node that
/// is no more.
fn rebuild_text_of_gone_nodes(doc: &mut BaseDocument) {
    let tree = doc.tree();
    // Each such element, with which gone nodes its text names.
    let gone: Vec<(blitz_dom::NodeId, u64)> = tree
        .iter()
        .filter_map(|(id, n)| {
            let text = n.element_data()?.inline_layout_data.as_ref()?;
            let mut missing: Vec<_> =
                text.layout.styles().iter().map(|s| s.brush.id).filter(|b| !tree.contains_key(*b)).collect();
            if missing.is_empty() {
                return None;
            }
            missing.dedup();
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            missing.hash(&mut hash);
            Some((id, hash.finish()))
        })
        .collect();
    let all = style::selector_parser::RestyleDamage::from_bits_retain(0b0111_1111);
    TEXT_OF_GONE_NODES.with_borrow_mut(|asked| {
        if asked.len() > 10_000 {
            asked.clear();
        }
        for (id, which) in gone {
            // Asked once for each time it goes stale: what Blitz doesn't build again then, it
            // never will (an `svg`'s text), and asking on every layout made each cost about eight
            // times as much (167 of them on Fluxer). Such text stays as it is: dropping it loses
            // text that is drawn.
            if asked.insert((id, which))
                && let Some(node) = doc.get_node_mut(id)
            {
                node.insert_damage(all);
                node.set_restyle_hint(style::invalidation::element::restyle_hints::RestyleHint::restyle_subtree());
            }
        }
    });
}

thread_local! {
    /// Elements [`rebuild_text_of_gone_nodes`] asked to be built again, with which gone nodes
    /// their text named.
    static TEXT_OF_GONE_NODES: std::cell::RefCell<std::collections::HashSet<(blitz_dom::NodeId, u64)>> = Default::default();
}

/// Whether an element is a block box in normal flow (not floated or taken out of it).
fn in_block_flow(node: &blitz_dom::Node) -> bool {
    use style::computed_values::float::T as Float;
    use style::computed_values::position::T as Position;
    let Some(styles) = node.primary_styles() else { return false };
    matches!(styles.clone_position(), Position::Static | Position::Relative | Position::Sticky)
        && styles.clone_float() == Float::None
        && styles.clone_display() == style::values::specified::box_::Display::Block
}

/// Whether an element lays its children out as blocks, one under another at its full width.
fn lays_out_blocks(node: &blitz_dom::Node) -> bool {
    use style::values::specified::box_::{Display, DisplayInside};
    let Some(display) = node.primary_styles().map(|s| s.clone_display()) else { return false };
    matches!(display.inside(), DisplayInside::Flow | DisplayInside::FlowRoot) && display != Display::Inline
        || display == Display::TableCell
}

thread_local! {
    /// Text that a second layout left as it was (some narrow breaks are right): not tried again.
    static STUCK_TEXT: std::cell::RefCell<std::collections::HashSet<(blitz_dom::NodeId, u32, u32)>> = Default::default();
}

/// Lays out again the text [`stale_text`] finds, once.
fn relayout_stale_text(doc: &mut BaseDocument, mut resolve: impl FnMut(&mut BaseDocument)) {
    let stale = stale_text(doc);
    if stale.is_empty() {
        return;
    }
    // Everything in them is built again (boxes, text layout) from the styles as they are now:
    // a stale layout can hold text shaped before its element had styles.
    let all = style::selector_parser::RestyleDamage::from_bits_retain(0b0111_1111);
    let mut todo: Vec<blitz_dom::NodeId> = stale.iter().map(|&(id, ..)| id).collect();
    while let Some(id) = todo.pop() {
        if let Some(node) = doc.get_node_mut(id) {
            node.insert_damage(all);
            todo.extend(node.children.iter().copied());
        }
    }
    for &(id, ..) in &stale {
        if let Some(node) = doc.get_node_mut(id) {
            node.set_restyle_hint(style::invalidation::element::restyle_hints::RestyleHint::restyle_subtree());
        }
    }
    resolve(doc);
    let still = stale_text(doc);
    STUCK_TEXT.with_borrow_mut(|stuck| {
        if stuck.len() > 10_000 {
            stuck.clear();
        }
        stuck.extend(still);
    });
}

/// Taffy places an absolutely positioned box against its parent; CSS places it against its
/// containing block, the nearest positioned ancestor (the page, for a fixed one). Pages count
/// on the difference: a text field's placeholder is put over it with `top: 0` from inside a
/// wrapper of its own, and under Taffy alone it lands below the field, where clicking it
/// misses the field. This moves such boxes to where their containing block puts them (insets
/// in percent, and widths stretched between two insets, are still worked out from the
/// parent), and widens the overflow areas between the two so clicks reach them there.
fn fix_containing_blocks(doc: &mut BaseDocument) {
    use style::computed_values::position::T as Position;
    let Some(root) = doc.try_root_element().map(|r| r.id) else { return };
    let scale = doc.viewport().scale_f64();
    let positioned = |n: &blitz_dom::Node| n.primary_styles().is_some_and(|s| s.clone_position() != Position::Static);
    let tree = doc.tree();
    // (box, its new place, the boxes between it and its containing block)
    let mut moves = Vec::new();
    for (id, node) in tree.iter() {
        let Some(position) = node.primary_styles().map(|s| s.clone_position()) else { continue };
        if !matches!(position, Position::Absolute | Position::Fixed) {
            continue;
        }
        let Some(parent) = node.layout_parent.get() else { continue };
        let (mut chain, mut block, mut at) = (Vec::new(), None, Some(parent));
        while let Some(a) = at {
            let Some(n) = tree.get(a) else { break };
            if a == root || (position == Position::Absolute && positioned(n)) {
                block = Some(n);
                break;
            }
            chain.push(a);
            at = n.layout_parent.get();
        }
        let (Some(block), false) = (block, chain.is_empty()) else { continue };
        // Where the parent's border box is in the containing block's.
        let (mut px, mut py) = (0.0f32, 0.0f32);
        for &a in &chain {
            let l = tree[a].final_layout().location;
            px += l.x;
            py += l.y;
        }
        // Where it goes in its parent, worked out from its insets (against the containing
        // block's padding box) and margins: not from where it is now, which may already be
        // this (a layout kept from before is not done again).
        let Some(styles) = node.primary_styles() else { continue };
        let (own, bl) = (node.final_layout(), block.final_layout());
        let (pad_w, pad_h) =
            (bl.size.width - bl.border.left - bl.border.right, bl.size.height - bl.border.top - bl.border.bottom);
        let inset = |value: style::values::computed::position::Inset, basis: f32| match value {
            style::values::generics::position::GenericInset::LengthPercentage(lp) => {
                Some(lp.resolve(style::values::computed::Length::new(basis)).px())
            }
            _ => None,
        };
        let (mut x, mut y) = (own.location.x, own.location.y);
        if let Some(left) = inset(styles.clone_left(), pad_w) {
            x = bl.border.left + left + own.margin.left - px;
        } else if let Some(right) = inset(styles.clone_right(), pad_w) {
            x = bl.size.width - bl.border.right - right - own.margin.right - own.size.width - px;
        }
        if let Some(top) = inset(styles.clone_top(), pad_h) {
            y = bl.border.top + top + own.margin.top - py;
        } else if let Some(bottom) = inset(styles.clone_bottom(), pad_h) {
            y = bl.size.height - bl.border.bottom - bottom - own.margin.bottom - own.size.height - py;
        }
        if (x, y) != (own.location.x, own.location.y) {
            moves.push((id, x, y, own.size, chain));
        }
    }
    for (id, x, y, size, chain) in moves {
        let Some(node) = doc.get_node_mut(id) else { continue };
        let (dx, dy) = (x - node.final_layout().location.x, y - node.final_layout().location.y);
        (node.final_layout_mut().location.x, node.final_layout_mut().location.y) = (x, y);
        node.unrounded_layout_mut().location.x += dx;
        node.unrounded_layout_mut().location.y += dy;
        // The box, in the coordinates of each box between it and its containing block.
        let (mut left, mut top) = (x, y);
        for a in chain {
            let Some(n) = doc.get_node_mut(a) else { break };
            let (right, bottom) = (left + size.width, top + size.height);
            let layout = n.final_layout_mut();
            let o = &mut layout.scrollable_overflow_rect;
            (o.left, o.top, o.right, o.bottom) =
                (o.left.min(left), o.top.min(top), o.right.max(right), o.bottom.max(bottom));
            let location = layout.location;
            let k = n.scrollable_overflow_mut();
            k.x0 = k.x0.min(left as f64 * scale);
            k.y0 = k.y0.min(top as f64 * scale);
            k.x1 = k.x1.max(right as f64 * scale);
            k.y1 = k.y1.max(bottom as f64 * scale);
            left += location.x;
            top += location.y;
        }
    }
}

/// Blitz works out where the elements lifted into a stacking context (positioned ones with a
/// z-index) sit, and the area they cover, before it lays the page out, from the previous
/// layout: one just added would sit at 0,0 with no size, unseen by clicks (and painted out of
/// place) until something else restyled the page. This redoes that from the fresh layout.
fn place_hoisted(doc: &mut BaseDocument) {
    let roots: Vec<blitz_dom::NodeId> =
        doc.tree().iter().filter(|(_, n)| n.stacking_context.is_some()).map(|(id, _)| id).collect();
    for root in roots {
        let Some(mut context) = doc.get_node_mut(root).and_then(|n| n.stacking_context.take()) else { continue };
        let tree = doc.tree();
        let clips = |n: &blitz_dom::Node| {
            use style::computed_values::overflow_x::T as Overflow;
            n.primary_styles()
                .is_some_and(|s| s.clone_overflow_x() != Overflow::Visible || s.clone_overflow_y() != Overflow::Visible)
        };
        // Elements lifted out of a box that clips (a scrolling list): see below.
        let mut unhoist = Vec::new();
        for child in context.children.iter_mut() {
            // The offsets of the boxes between the stacking context and the element.
            let (mut x, mut y) = (0.0f32, 0.0f32);
            let parent = tree.get(child.node_id).and_then(|n| n.layout_parent.get());
            let mut at = parent;
            let (mut reached, mut clipped) = (false, false);
            while let Some(id) = at {
                if id == root {
                    reached = true;
                    break;
                }
                let Some(node) = tree.get(id) else { break };
                clipped |= clips(node);
                let (location, scroll) = (node.final_layout().location, node.scroll_offset());
                x += location.x - scroll.x as f32;
                y += location.y - scroll.y as f32;
                at = node.layout_parent.get();
            }
            if reached {
                (child.position.x, child.position.y) = (x, y);
            }
            if reached
                && clipped
                && let Some(parent) = parent
            {
                unhoist.push((child.node_id, parent));
            }
        }
        // Blitz paints a lifted element with its stacking context, outside the clip of any box
        // between the two: a chat's messages (positioned, with a z-index) spilled out of their
        // scrolling list over the message box. Those are painted with their parent instead, in
        // that box's clip (on top of their siblings; their z-index counts for no more).
        if !unhoist.is_empty() {
            context.children.retain(|c| !unhoist.iter().any(|&(id, _)| id == c.node_id));
            context.negative_z_count = context.children.iter().take_while(|c| c.z_index < 0).count() as u32;
            for &(id, parent) in &unhoist {
                if let Some(p) = tree.get(parent) {
                    let mut list = p.paint_children.borrow_mut();
                    let list = list.get_or_insert_with(Default::default);
                    if !list.contains(&id) {
                        list.push(id);
                    }
                }
            }
        }
        context.compute_content_size(doc);
        if let Some(node) = doc.get_node_mut(root) {
            node.stacking_context = Some(context);
        }
    }
}

fn viewport_px(cols: usize, rows: usize) -> (u32, u32) {
    ((cols as f64 * CELL_W) as u32, (rows as f64 * CELL_H) as u32)
}

/// One loaded page.
pub struct Page {
    id: u64,
    pub doc: HtmlDocument,
    /// For the colours of pictures (see [`Net::swatch`]).
    net: Arc<Net>,
    painter: Painter,
    /// Row layout of the last paint, to turn screen rows back into page positions.
    map: RowMap,
    /// Where the mouse was last seen, as a cell.
    pointer_cell: Option<(usize, usize)>,
    cols: usize,
    rows: usize,
    /// The page's JavaScript world, when this build runs scripts.
    script: Option<Scripting>,
    /// The element scripts were last told has the focus.
    script_focus: Option<blitz_dom::NodeId>,
    /// Engine bugs survived (see [`Page::take_bugs`]).
    bugs: usize,
}

impl Page {
    /// This page's number (see [`Msg::Script`]).
    /// Blitz's id for the page's document (what navigation requests name as their source).
    pub fn doc_id(&self) -> usize {
        self.doc.id()
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Something this page's scripts were waiting for arrived.
    pub fn script_event(&mut self, event: crate::script::ScriptEvent) {
        if let Some(script) = &mut self.script {
            script.on_event(&mut self.doc, event);
        }
    }

    /// The JavaScript engine's memory for this page (bytes, live objects), and how many nodes the
    /// document has.
    pub fn memory(&self) -> (Option<(usize, usize)>, usize) {
        (self.script.as_ref().and_then(|s| s.memory()), self.doc.tree().len())
    }

    /// Text the page's scripts copied to the clipboard (taken, not kept).
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.script.as_mut().and_then(|s| s.take_clipboard())
    }

    /// How many WebSockets the page's scripts have open.
    pub fn live_sockets(&self) -> usize {
        self.script.as_ref().map_or(0, |s| s.live_sockets())
    }

    /// The page's scripts have all loaded and run (timers aside).
    pub fn scripts_idle(&self) -> bool {
        self.script.as_ref().is_none_or(|s| s.idle())
    }

    /// Runs the page's timers that are due.
    pub fn tick_scripts(&mut self) {
        if let Some(script) = &mut self.script {
            script.tick(&mut self.doc);
        }
    }

    /// Runs `code` in the page, as a script of its own would run (a debugging aid).
    pub fn run_script(&mut self, code: &str) {
        if let Some(script) = &mut self.script {
            script.run_code(&mut self.doc, code);
        }
    }

    /// For `--dump`, while waiting on the network: `ms` of page time passes.
    pub fn pass_script_time(&mut self, ms: f64) {
        if let Some(script) = &mut self.script {
            script.pass_time(&mut self.doc, ms);
        }
    }

    /// For `--dump`: lets `ms` of page time pass, running timers as they come due.
    pub fn settle_scripts(&mut self, ms: f64) {
        if let Some(script) = &mut self.script {
            script.settle(&mut self.doc, ms);
        }
    }

    /// How long until the page's timers next need [`Page::tick_scripts`].
    pub fn script_wake(&self) -> Option<std::time::Duration> {
        self.script.as_ref().and_then(|s| s.next_wake())
    }

    /// The page's address if its scripts changed it without loading (`history.pushState`).
    pub fn script_location(&self) -> Option<&Url> {
        self.script.as_ref().map(|s| s.location())
    }

    /// A script asked to go to another page (see [`Page::take_script_navigation`]).
    pub fn script_navigation_pending(&self) -> bool {
        self.script.as_ref().is_some_and(|s| s.navigation_pending())
    }

    /// Moves `delta` entries through history if that stays within this page (see
    /// [`crate::script::Scripting::traverse`]). False: it doesn't, and nothing happened.
    pub fn script_traverse(&mut self, delta: isize) -> bool {
        self.script.as_mut().is_some_and(|s| s.traverse(&mut self.doc, delta))
    }

    /// What the page's scripts did to the session history (taken, not kept).
    pub fn take_history_changes(&mut self) -> Vec<crate::script::HistoryChange> {
        self.script.as_mut().map(|s| s.take_history_changes()).unwrap_or_default()
    }

    /// Where a script asked to go (`location = ...`), and whether that replaces this page in history.
    pub fn take_script_navigation(&mut self) -> Option<(Url, bool)> {
        self.script.as_mut().and_then(|s| s.take_navigation())
    }

    /// Things about this page's scripts the user should be told once (taken, not kept).
    pub fn take_script_notices(&mut self) -> Vec<String> {
        self.script.as_mut().map(|s| std::mem::take(&mut s.notices)).unwrap_or_default()
    }

    /// Uncaught errors from the page's scripts so far.
    pub fn script_errors(&self) -> &[String] {
        self.script.as_ref().map(|s| s.errors.as_slice()).unwrap_or(&[])
    }

    /// The page's text as a reader sees it, roughly as `innerText` gives it: hidden elements,
    /// scripts and styles left out, each block on lines of its own (for Select All).
    pub fn all_text(&self) -> String {
        fn walk(doc: &BaseDocument, id: blitz_dom::NodeId, out: &mut String) {
            let Some(node) = doc.get_node(id) else { return };
            match &node.data {
                blitz_dom::NodeData::Text(t) => out.push_str(&t.content),
                blitz_dom::NodeData::Element(el) => {
                    if matches!(&*el.name.local, "script" | "style" | "noscript" | "template" | "head" | "title") {
                        return;
                    }
                    let Some(styles) = node.primary_styles() else { return };
                    use style::values::specified::box_::{Display, DisplayOutside};
                    let display = styles.clone_display();
                    if display == Display::None {
                        return;
                    }
                    let block = display.outside() == DisplayOutside::Block || &*el.name.local == "br";
                    if block && !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                    for &child in &node.children {
                        walk(doc, child, out);
                    }
                    if block && !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                _ => {
                    for &child in &node.children {
                        walk(doc, child, out);
                    }
                }
            }
        }
        let mut out = String::new();
        walk(&self.doc, self.doc.root_node().id, &mut out);
        // Runs of spaces as one, as the page shows them; at most one blank line in a row.
        let lines: Vec<String> = out.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
        let mut text = String::new();
        for line in lines {
            if line.is_empty() && (text.is_empty() || text.ends_with("\n\n")) {
                continue;
            }
            text.push_str(&line);
            text.push('\n');
        }
        text.trim_end().to_string()
    }

    pub fn title(&self) -> String {
        self.doc
            .find_title_node()
            .map(|n| n.text_content().split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default()
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        (self.cols, self.rows) = (cols, rows);
        let (w, h) = viewport_px(cols, rows);
        self.doc.set_viewport(Viewport::new(w, h, 1.0, ColorScheme::Light));
    }

    /// Applies loaded resources and re-runs style and layout.
    pub fn update(&mut self) {
        self.doc.handle_messages();
        resolve(&mut self.doc);
    }

    pub fn paint(&mut self) -> Grid {
        self.update();
        let doc: &mut BaseDocument = &mut self.doc;
        let painter = &mut self.painter;
        let (cols, rows) = (self.cols, self.rows);
        let mut grid = match crate::js::contain_traced(|| painter.paint(doc, cols, rows)) {
            Ok(grid) => grid,
            Err(report) => {
                crate::crash_log(&format!("{} (painting)\n{report}", self.doc.base_url()));
                self.bugs += 1;
                crate::paint::Grid::blank(cols, rows)
            }
        };
        let net = &self.net;
        type_emphasis(&self.doc, &mut grid);
        image_placeholders(&self.doc, &mut grid, &|url| net.swatch(url));
        field_placeholders(&self.doc, &mut grid);
        if let Some(caret) = self.script.as_ref().and_then(|s| s.caret()) {
            draw_caret(&self.doc, &mut grid, caret);
        }
        self.map = grid.map.clone();
        grid
    }

    /// Paints the whole page (not just the viewport), for `--dump`.
    pub fn paint_full(&mut self, max_rows: usize) -> Grid {
        self.update();
        let cols = self.cols;
        let mut out = Grid { cols, rows: 0, cells: Vec::new(), map: RowMap::default() };
        let mut y = 0.0;
        loop {
            self.scroll_to(y);
            let top = self.doc.viewport_scroll().y;
            let grid = self.paint();
            // Near the end, scrolling stops early; skip rows we already have.
            for (row, &(y0, _)) in grid.map.ranges.iter().enumerate() {
                if top + y0 >= y - 0.5 && out.rows < max_rows {
                    out.cells.extend_from_slice(&grid.cells[row * cols..(row + 1) * cols]);
                    out.rows += 1;
                }
            }
            let next = top + grid.map.end();
            if next <= y + 1.0 || next >= self.content_height() || out.rows >= max_rows {
                break;
            }
            y = next;
        }
        out
    }

    pub fn content_height(&self) -> f64 {
        let root = self.doc.root_element();
        root.final_layout().size.height.max(root.scroll_height()) as f64
    }

    /// (scroll position, viewport height, content height) in px, for the scroll indicator.
    pub fn scroll_info(&self) -> (f64, f64, f64) {
        // Dropping thin gaps (see `RowMap`) means a screen often shows more than its pixel height.
        let shown = if self.map.ranges.is_empty() { self.rows as f64 * CELL_H } else { self.map.end() };
        (self.doc.viewport_scroll().y, shown, self.content_height())
    }

    /// Scrolls the page; where the page itself doesn't move (it fits the screen, as apps with a
    /// scrolling pane of their own do, or it is at its end), whatever scrolls under the pointer
    /// (or the middle of the screen) moves instead.
    pub fn scroll_by(&mut self, rows: f64) {
        let before = self.doc.viewport_scroll().y;
        self.doc.scroll_viewport_by(0.0, rows * CELL_H);
        if self.doc.viewport_scroll().y != before {
            return;
        }
        let (col, row) = self.pointer_cell.unwrap_or((self.cols / 2, self.rows / 2));
        // (Blitz scrolls what is hovered, so the pointer has to be there.)
        self.mouse_move(col, row);
        self.wheel(col, row, rows);
    }

    pub fn scroll_to(&mut self, y: f64) {
        let max = (self.content_height() - self.rows as f64 * CELL_H).max(0.0);
        self.doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y: y.clamp(0.0, max) });
    }

    pub fn scroll_to_fragment(&mut self, fragment: &str) -> bool {
        self.doc.scroll_to_fragment(fragment)
    }

    /// Viewport y (px) of the middle of a screen row.
    fn row_y(&self, row: usize) -> f64 {
        self.map.center(row).unwrap_or((row as f64 + 0.5) * CELL_H)
    }

    fn coords(&self, col: usize, row: usize) -> PointerCoords {
        let x = (col as f64 + 0.5) * CELL_W;
        let y = self.row_y(row);
        let scroll = self.doc.viewport_scroll();
        PointerCoords {
            page_x: (x + scroll.x) as f32,
            page_y: (y + scroll.y) as f32,
            screen_x: x as f32,
            screen_y: y as f32,
            client_x: x as f32,
            client_y: y as f32,
        }
    }

    fn pointer(&self, col: usize, row: usize, pressed: bool) -> BlitzPointerEvent {
        BlitzPointerEvent {
            id: BlitzPointerId::Mouse,
            is_primary: true,
            coords: self.coords(col, row),
            button: MouseEventButton::Main,
            buttons: if pressed { MouseEventButtons::Primary } else { MouseEventButtons::None },
            mods: Modifiers::empty(),
            details: PointerDetails::default(),
            element: Default::default(),
            active_pointers: Default::default(),
        }
    }

    /// Blitz finds what is under the pointer in the last layout, which must not describe nodes
    /// that have changed (or gone) since: it panics on a missing one.
    fn layout_for_pointer(&mut self) {
        let root = self.doc.root_node();
        if root.has_dirty_descendants() || root.has_damaged_descendants() {
            self.update();
        }
    }

    fn send(&mut self, event: UiEvent) {
        self.layout_for_pointer();
        // A bug in the engine's handling of one event (Blitz has panicked finding what is under
        // the pointer) costs that event, not the browser.
        let handled = crate::js::contain_traced(|| {
            let Some(script) = &mut self.script else {
                let mut driver = blitz_dom::EventDriver::new(&mut self.doc, blitz_dom::NoopEventHandler);
                driver.handle_ui_event(event);
                return;
            };
            // Scripts hear of each event first and may cancel what it would normally do.
            let mut driver = blitz_dom::EventDriver::new(&mut self.doc, ScriptEvents { script });
            driver.handle_ui_event(event);
            if let Some(script) = &mut self.script {
                script.after_default(&mut self.doc);
            }
        });
        if let Err(report) = handled {
            self.engine_bug(report);
            return;
        }
        self.tell_scripts_of_focus();
    }

    /// Keeps the report of a bug the page survived, for the log and the status line.
    fn engine_bug(&mut self, report: String) {
        crate::crash_log(&format!("{}\n{report}", self.doc.base_url()));
        self.bugs += 1;
    }

    /// How many engine bugs this page has survived since last asked.
    pub fn take_bugs(&mut self) -> usize {
        std::mem::take(&mut self.bugs)
    }

    /// Scripts hear `focus` and `blur` however the focus moved: by Tab, by a click, or because
    /// the element that had it went away.
    fn tell_scripts_of_focus(&mut self) {
        let Some(script) = &mut self.script else { return };
        let now = self.doc.get_focussed_node_id();
        if now == self.script_focus {
            return;
        }
        match (now, self.script_focus) {
            (Some(id), _) => script.dispatch(&mut self.doc, Some(id), "focus", "{}"),
            (None, Some(old)) => script.dispatch(&mut self.doc, Some(old), "blur", "{}"),
            (None, None) => true,
        };
        self.script_focus = now;
    }

    pub fn mouse_move(&mut self, col: usize, row: usize) {
        self.pointer_cell = Some((col, row));
        let e = self.pointer(col, row, false);
        self.send(UiEvent::PointerMove(e));
    }

    /// A full click (down + up) at a cell. Links and form buttons end up in `Msg::Navigate`.
    pub fn click(&mut self, col: usize, row: usize) {
        self.pointer_cell = Some((col, row));
        let down = self.pointer(col, row, true);
        self.send(UiEvent::PointerDown(down));
        let up = self.pointer(col, row, false);
        self.send(UiEvent::PointerUp(up));
    }

    pub fn wheel(&mut self, col: usize, row: usize, lines: f64) {
        let coords = self.coords(col, row);
        self.send(UiEvent::Wheel(BlitzWheelEvent {
            delta: BlitzWheelDelta::Pixels(0.0, -lines * CELL_H),
            coords,
            buttons: MouseEventButtons::None,
            mods: Modifiers::empty(),
            element: Default::default(),
        }));
    }

    /// The link under a cell, if any.
    pub fn link_at(&mut self, col: usize, row: usize) -> Option<Url> {
        self.layout_for_pointer();
        let x = ((col as f64 + 0.5) * CELL_W) as f32;
        let y = self.row_y(row) as f32;
        let mut id = match crate::js::contain_traced(|| self.doc.element_from_point(x, y)) {
            Ok(id) => id,
            Err(report) => {
                self.engine_bug(report);
                return None;
            }
        };
        while let Some(node_id) = id {
            let node = self.doc.get_node(node_id)?;
            if tag(node) == Some("a")
                && let Some(href) = node.attr(blitz_dom::local_name!("href"))
            {
                return self.doc.base_url().join(href.trim()).ok();
            }
            id = node.parent;
        }
        None
    }

    /// Whether keyboard input should go to the page (a text field has focus).
    pub fn wants_keys(&self) -> bool {
        let Some(id) = self.doc.get_focussed_node_id() else { return false };
        let Some(node) = self.doc.get_node(id) else { return false };
        // In an element the page edits itself (contenteditable), its scripts take the keys.
        let mut up = Some(node);
        while let Some(n) = up {
            match n.attr(blitz_dom::local_name!("contenteditable")).map(str::to_ascii_lowercase).as_deref() {
                Some("false") => break,
                Some("" | "true" | "plaintext-only") => return true,
                _ => {}
            }
            up = n.parent.and_then(|p| self.doc.get_node(p));
        }
        tag(node) == Some("textarea")
            || (tag(node) == Some("input")
                && !matches!(
                    node.attr(blitz_dom::local_name!("type")).map(|t| t.to_ascii_lowercase()).as_deref(),
                    Some("checkbox" | "radio" | "submit" | "button" | "reset" | "image" | "hidden" | "file")
                ))
    }

    /// Where the focused link points, if a link has keyboard focus.
    pub fn focused_link(&self) -> Option<Url> {
        let node = self.doc.get_node(self.doc.get_focussed_node_id()?)?;
        if tag(node) != Some("a") {
            return None;
        }
        self.doc.base_url().join(node.attr(blitz_dom::local_name!("href"))?.trim()).ok()
    }

    pub fn has_focus(&self) -> bool {
        self.doc.get_focussed_node_id().is_some()
    }

    pub fn focus_next(&mut self, forward: bool) -> bool {
        let moved = if self.doc.get_focussed_node_id().is_none() {
            // Start from the top of what's on screen.
            self.first_focusable()
        } else if forward {
            self.doc.focus_next_node()
        } else {
            self.doc.focus_prev_node()
        };
        if let Some(id) = moved {
            self.reveal(id);
        }
        self.tell_scripts_of_focus();
        moved.is_some()
    }

    fn first_focusable(&mut self) -> Option<blitz_dom::NodeId> {
        let top = self.doc.viewport_scroll().y as f32;
        let mut stack = vec![self.doc.root_node().id];
        let mut first = None;
        while let Some(id) = stack.pop() {
            let node = self.doc.get_node(id)?;
            if node.is_focussable() {
                let y = node.absolute_position(0.0, 0.0).y;
                if y >= top {
                    first = Some(id);
                    break;
                }
                first.get_or_insert(id);
            }
            stack.extend(node.children.iter().rev().copied());
        }
        let id = first?;
        self.doc.set_focus_to(id);
        Some(id)
    }

    /// Scrolls so the node is visible.
    fn reveal(&mut self, id: blitz_dom::NodeId) {
        let Some(node) = self.doc.get_node(id) else { return };
        let y = node.absolute_position(0.0, 0.0).y as f64;
        let h = node.final_layout().size.height as f64;
        let (top, view) = (self.doc.viewport_scroll().y, self.rows as f64 * CELL_H);
        if y < top || y + h > top + view {
            self.scroll_to(y - view / 3.0);
        }
    }

    /// Enter on the focused element: follow a link, press a button, or let a text field handle it.
    pub fn activate_focused(&mut self) {
        let Some(id) = self.doc.get_focussed_node_id() else { return };
        if self.wants_keys() {
            self.key(Key::Enter, None, Modifiers::empty());
            return;
        }
        let Some(node) = self.doc.get_node(id) else { return };
        let pos = node.absolute_position(0.0, 0.0);
        let size = node.final_layout().size;
        let scroll = self.doc.viewport_scroll();
        let col = ((pos.x as f64 + (size.width as f64 / 2.0).min(CELL_W)) / CELL_W).floor().max(0.0) as usize;
        let mid = pos.y as f64 - scroll.y + size.height as f64 / 2.0;
        let row = self.map.locate(mid).map_or(0, |(r, _)| r);
        self.click(col.min(self.cols.saturating_sub(1)), row.min(self.rows.saturating_sub(1)));
    }

    pub fn blur(&mut self) {
        self.doc.clear_focus();
        self.tell_scripts_of_focus();
    }

    /// Sends a key to the focused element.
    pub fn key(&mut self, key: Key, text: Option<&str>, modifiers: Modifiers) {
        for state in [KeyState::Pressed, KeyState::Released] {
            let event = BlitzKeyEvent {
                key: key.clone(),
                code: Code::Unidentified,
                modifiers,
                location: Location::Standard,
                is_auto_repeating: false,
                is_composing: false,
                state,
                text: text.map(Into::into),
            };
            self.send(if state == KeyState::Pressed { UiEvent::KeyDown(event) } else { UiEvent::KeyUp(event) });
        }
    }
}

/// Passes Blitz's DOM events on to the page's scripts.
struct ScriptEvents<'a> {
    script: &'a mut Scripting,
}

impl blitz_dom::EventHandler for ScriptEvents<'_> {
    fn handle_event(
        &mut self,
        _chain: &[blitz_dom::NodeId],
        event: &mut blitz_traits::events::DomEvent,
        doc: &mut dyn blitz_dom::Document,
        state: &mut blitz_traits::events::EventState,
    ) {
        use blitz_traits::events::DomEventData as D;
        let mods = |m: Modifiers| {
            format!(
                "altKey:{},ctrlKey:{},metaKey:{},shiftKey:{}",
                m.contains(Modifiers::ALT),
                m.contains(Modifiers::CONTROL),
                m.contains(Modifiers::META),
                m.contains(Modifiers::SHIFT)
            )
        };
        let init = match &event.data {
            D::Click(p)
            | D::DoubleClick(p)
            | D::ContextMenu(p)
            | D::MouseDown(p)
            | D::MouseUp(p)
            | D::PointerDown(p)
            | D::PointerUp(p)
            | D::MouseMove(p)
            | D::MouseOver(p)
            | D::MouseOut(p)
            | D::MouseEnter(p)
            | D::MouseLeave(p) => {
                format!("{{clientX:{},clientY:{},button:0,{}}}", p.coords.client_x, p.coords.client_y, mods(p.mods))
            }
            D::KeyDown(k) | D::KeyUp(k) | D::KeyPress(k) => {
                let key = k.key.to_string();
                format!(
                    "{{key:{},repeat:{},{}}}",
                    crate::script::json_string(&key),
                    k.is_auto_repeating,
                    mods(k.modifiers)
                )
            }
            D::Input(input) => format!("{{data:{}}}", crate::script::json_string(&input.value)),
            D::Focus(_) | D::Blur(_) | D::FocusIn(_) | D::FocusOut(_) | D::Scroll(_) => "{}".to_string(),
            // Pointer moves, wheel and the rest: nothing scripts on these sites need yet.
            _ => return,
        };
        let mut doc = doc.inner_mut();
        if !self.script.dispatch(&mut doc, Some(event.target), event.data.name(), &init) {
            state.prevent_default();
        }
    }
}

/// The element's tag name, if it is an element.
fn tag(node: &blitz_dom::Node) -> Option<&str> {
    node.element_data().map(|e| e.name.local.as_ref())
}

/// Images aren't drawn yet: show a box with the alt text where each one sits.
/// Images aren't fetched (a terminal can't show them well), so each `<img>` is drawn here, by
/// what it stands for: an emoji picture (chat apps swap emoji for pictures whose alt text is the
/// emoji) as the emoji itself, a small image (an avatar, an icon) as its initials or nothing, a
/// larger one as a box a shade off the page's background with its alt text. Never over text.
fn image_placeholders(doc: &BaseDocument, grid: &mut Grid, swatch: &dyn Fn(&Url) -> Arc<[[u8; 3]]>) {
    let scroll = doc.viewport_scroll();
    let mut stack = vec![doc.root_node().id];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else { continue };
        // (In document order, so what is drawn over something comes after it.)
        stack.extend(node.children.iter().rev().copied());
        // (Only elements have styles and boxes; asking a text node for them panics.)
        if !node.is_element() {
            continue;
        }
        let picture = tag(node) == Some("img");
        // A picture given as a CSS background, or an avatar (by its class, as sites name them:
        // its picture may be an SVG image, or an image of no size), with no text of its own.
        let textless = || {
            node.children
                .iter()
                .all(|&c| doc.get_node(c).is_none_or(|c| !c.is_text_node() || c.text_content().trim().is_empty()))
        };
        let avatar_class = |n: &blitz_dom::Node| {
            n.attr(blitz_dom::local_name!("class")).is_some_and(|c| c.to_ascii_lowercase().contains("avatar"))
        };
        // (One tile an avatar: not again for the parts of it, nor its status dot.)
        let inside_avatar = || {
            let mut up = node.parent;
            (0..4).any(|_| {
                let Some(p) = up.and_then(|p| doc.get_node(p)) else { return false };
                up = p.parent;
                avatar_class(p)
            })
        };
        let avatar = avatar_class(node)
            && node.text_content().trim().is_empty()
            && node.final_layout().size.width >= 12.0
            && !inside_avatar();
        let painted = background_picture(node);
        // A small rounded box in a colour (a server without a picture, a folder, an app's icon
        // button): cells can't round it, so it is made a square rather than a lumpy blob.
        // (A server's icon showing its initials while its picture won't come keeps the picture
        // in its style: it is drawn by its colour.)
        let stands_in = picture || ((painted || avatar) && textless());
        let fill = if stands_in { None } else { rounded_fill(node) };
        if !stands_in && fill.is_none() {
            continue;
        }
        let size = node.final_layout().size;
        if size.width < 4.0 || size.height < 4.0 {
            continue;
        }
        // (Where it is on the page, the scrolling of the boxes it is in included.)
        let pos = node.absolute_position(0.0, 0.0);
        let x0 = (pos.x as f64 / CELL_W).round().max(0.0) as usize;
        let x1 = (((pos.x + size.width) as f64 / CELL_W).round() as usize).min(grid.cols).max(x0 + 1);
        let (top, bottom) = (pos.y as f64 - scroll.y, pos.y as f64 + size.height as f64 - scroll.y);
        if bottom <= 0.0 || top >= grid.map.end() || x0 >= grid.cols {
            continue;
        }
        let (Some((y0, _)), Some((y1, _))) = (grid.map.locate(top.max(0.0)), grid.map.locate(bottom - 1.0)) else {
            continue;
        };
        let (rows, cols) = (y1 + 1 - y0, x1 - x0);
        // (Not under something drawn over it: a panel the list scrolls behind.)
        let centre = (pos.x + size.width / 2.0, (pos.y as f64 + size.height as f64 / 2.0 - scroll.y) as f32);
        if covered(doc, id, centre) {
            continue;
        }
        // The rows its square takes: as many as its height makes (a row a cell high, about 24px
        // of a square) about its middle, not every row it reaches into: rows are as tall as the
        // text beside them, and icons in a column would run together.
        let want = (size.height as f64 / 24.0).round().clamp(1.0, 3.0) as usize;
        let (m, f) = grid.map.locate((top.max(0.0) + bottom) / 2.0).unwrap_or((y0, 0.5));
        let (t0, t1) = match want {
            1 => (m, m),
            2 if f < 0.5 => (m.saturating_sub(1), m),
            2 => (m, m + 1),
            _ => (m.saturating_sub(1), m + 1),
        };
        let (t0, t1) = (t0.max(y0), t1.min(y1).min(grid.rows - 1));
        let (t0, t1) = if t0 <= t1 { (t0, t1) } else { (m, m) };
        if let Some((rgb, alpha)) = fill {
            let behind = behind_of(grid, x0..x1, t0..=t1);
            // A server without a picture, its initials on a box of the site's one colour: a
            // colour of its own instead, by its initials, as servers with pictures have.
            let text = node.text_content();
            let initials = text.trim();
            let blob = blend(rgb, behind, alpha);
            let tile = if (1..=3).contains(&initials.chars().count()) && initials.chars().all(|c| c.is_uppercase()) {
                tile_color(&initials.to_lowercase())
            } else {
                blob
            };
            tile_over(grid, x0..x1, t0..=t1, &[behind, blob], tile);
            continue;
        }
        // What it stands for: its alt text, else the label of it or of what holds it (a server's
        // icon in a button labelled with the server's name).
        let label = |n: &blitz_dom::Node| {
            [blitz_dom::local_name!("alt"), blitz_dom::local_name!("aria-label"), blitz_dom::local_name!("title")]
                .into_iter()
                .find_map(|a| n.attr(a).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned))
        };
        let mut alt = label(node).unwrap_or_default();
        let mut up = node.parent;
        // (One of a set, as the servers in a folder, the same element at the same size beside
        // it: what the set is labelled with is not its name.)
        let in_a_set = || {
            let Some(parent) = node.parent.and_then(|p| doc.get_node(p)) else { return false };
            let same = |n: &blitz_dom::Node| {
                if !n.is_element() {
                    return false;
                }
                let s = n.final_layout().size;
                tag(n) == tag(node) && (s.width - size.width).abs() <= 2.0 && (s.height - size.height).abs() <= 2.0
            };
            parent.children.iter().filter(|&&c| doc.get_node(c).is_some_and(same)).count() > 1
        };
        for _ in 0..if in_a_set() { 0 } else { 6 } {
            if !alt.is_empty() {
                break;
            }
            let Some(parent) = up.and_then(|p| doc.get_node(p)) else { break };
            alt = parent.attr(blitz_dom::local_name!("aria-label")).map(str::trim).unwrap_or("").to_owned();
            up = parent.parent;
        }
        // An avatar stands for a person: the one the entry it is in is labelled with (a chat
        // message: "Author, date: text"), else the name written after it (a user panel).
        if avatar && !picture {
            let mut up = node.parent;
            // (Apps often write it on the avatar: `data-user-name`, `data-…-username`.)
            // (The name shown, not the handle, if it has both.)
            let written = ["user-name", "username"].into_iter().find_map(|end| {
                node.attrs().into_iter().flatten().find_map(|a| {
                    let name = &*a.name.local;
                    (name.starts_with("data-") && name.ends_with(end))
                        .then(|| a.value.trim().to_owned())
                        .filter(|v| !v.is_empty())
                })
            });
            let entry = written.or_else(|| {
                (0..8).find_map(|_| {
                    let p = doc.get_node(up?)?;
                    up = p.parent;
                    let role = p.attr(blitz_dom::local_name!("role"))?;
                    matches!(role, "article" | "listitem" | "row" | "option" | "treeitem")
                        .then(|| p.attr(blitz_dom::local_name!("aria-label")).map(str::to_owned))
                        .flatten()
                })
            });
            if let Some(name) = entry.or_else(|| text_after(doc, id, 4)) {
                alt = name;
            }
        }
        // ("Test Guild, selected": the name is before the comma.)
        if !picture && let Some((name, _)) = alt.split_once(',') {
            alt = name.trim().to_owned();
        }
        let free = |c: &crate::paint::Cell| matches!(c.ch, ' ' | '▀');
        let text_color = |bg: [u8; 3]| if luminance(bg) > 128 { [90, 90, 100] } else { [170, 170, 180] };
        // An emoji, or a custom one (`:name:`): its text, where the picture would be.
        let emoji = !alt.is_empty()
            && alt.chars().count() <= 8
            && alt.chars().all(|c| !c.is_alphanumeric() && !c.is_ascii() || c == '\u{200d}' || c == '\u{fe0f}');
        let custom = alt.len() > 2 && alt.starts_with(':') && alt.ends_with(':');
        // (A picture in a line of text reaches into the rows around it: its middle is in its line.)
        let middle = grid.map.locate((top.max(0.0) + bottom) / 2.0).map_or(y0, |(r, _)| r);
        if emoji || custom {
            let row = middle;
            let room = if emoji { cols.max(2) } else { cols };
            let mut col = x0;
            let (mut glue, mut prev): (bool, Option<usize>) = (false, None);
            for ch in alt.chars().filter(|&c| emoji || c != ':') {
                let w = crate::idfont::cells(ch) as usize;
                if w == 0 || glue {
                    // A joiner, a skin tone, a variation selector, or what a joiner joins: part
                    // of the emoji before it.
                    if let Some(at) = prev {
                        grid.cells[row * grid.cols + at].add_mark(ch);
                    }
                    glue = ch == '\u{200d}';
                    continue;
                }
                if col + w > x0 + room || col + w > grid.cols {
                    break;
                }
                let cell = &mut grid.cells[row * grid.cols + col];
                if !free(cell) {
                    break;
                }
                let bg = cell.bg;
                *cell = crate::paint::Cell { ch, fg: text_color(bg), bg, attrs: 0, marks: [0; crate::paint::MARKS] };
                prev = Some(col);
                col += w;
            }
            continue;
        }
        // An avatar, an icon: a square in a colour of its own (the same for the same person or
        // server everywhere), with their initials, as apps show someone without a picture.
        // Nothing if it stands for nothing, unless it is one of a set (a folder's servers).
        if cols <= 10 && rows <= 5 {
            let initials: String = alt
                .split_whitespace()
                .filter_map(|w| w.chars().find(|c| c.is_alphanumeric()))
                .take(if cols >= 3 { 2 } else { 1 })
                .collect();
            let key = if alt.is_empty() {
                node.attr(blitz_dom::local_name!("src"))
                    .or(node.attr(blitz_dom::local_name!("style")))
                    .filter(|_| in_a_set())
                    .unwrap_or("")
                    .to_owned()
            } else {
                alt.to_lowercase()
            };
            if key.is_empty() {
                continue;
            }
            let behind = behind_of(grid, x0..x1, t0..=t1);
            // The picture's own colour once known, so a person's square matches their picture
            // (the first of its colours that stands out from the page: not the white around a
            // face on a white page).
            let apart = |c: &[u8; 3]| (0..3).map(|i| c[i].abs_diff(behind[i]) as u32).sum::<u32>() >= 60;
            let tile = picture_url(doc, node)
                .and_then(|u| swatch(&u).iter().copied().find(apart))
                .unwrap_or_else(|| tile_color(&key));
            tile_over(grid, x0..x1, t0..=t1, &[behind], tile);
            let row = t0 + (t1 - t0) / 2;
            let width = initials.chars().count();
            let start = x0 + cols.saturating_sub(width) / 2;
            for (i, ch) in initials.chars().enumerate() {
                if let Some(cell) = grid.cells.get_mut(row * grid.cols + start + i)
                    && start + i < grid.cols
                {
                    *cell = crate::paint::Cell {
                        ch: ch.to_uppercase().next().unwrap_or(ch),
                        fg: if luminance(tile) > 150 { [20, 20, 24] } else { [255, 255, 255] },
                        bg: tile,
                        attrs: crate::paint::attr::BOLD,
                        marks: [0; crate::paint::MARKS],
                    };
                }
            }
            continue;
        }
        if !picture {
            continue; // a large background picture is decoration
        }
        // A picture: a box a shade lighter (or darker) than what is behind it, with its alt text.
        let behind = grid.cells[y0 * grid.cols + x0].bg;
        let shade = |c: u8| if luminance(behind) > 128 { c.saturating_sub(18) } else { c.saturating_add(22) };
        let bg = behind.map(shade);
        for row in y0..(y1 + 1).min(grid.rows) {
            for col in x0..x1 {
                let cell = &mut grid.cells[row * grid.cols + col];
                if free(cell) {
                    *cell = crate::paint::Cell {
                        ch: ' ',
                        fg: text_color(bg),
                        bg,
                        attrs: 0,
                        marks: [0; crate::paint::MARKS],
                    };
                }
            }
        }
        if !alt.is_empty() {
            let row = y0 + (rows.saturating_sub(1)) / 2;
            for (i, ch) in alt.chars().take(cols).enumerate() {
                let cell = &mut grid.cells[row * grid.cols + x0 + i];
                if cell.bg == bg && cell.ch == ' ' {
                    cell.ch = ch;
                }
            }
        }
    }
}

/// The first text after node `id` (in document order) within its ancestors, up to `levels` up.
fn text_after(doc: &BaseDocument, id: blitz_dom::NodeId, levels: usize) -> Option<String> {
    let mut at = doc.get_node(id)?.parent;
    for _ in 0..levels {
        let ancestor = at?;
        // Walk the ancestor's subtree in order, looking only once past the node.
        let mut passed = false;
        let mut stack = vec![ancestor];
        while let Some(n) = stack.pop() {
            if n == id {
                passed = true;
                continue;
            }
            let node = doc.get_node(n)?;
            // (Text that takes no room, kept for screen readers, isn't what is beside it.)
            let shown = || {
                node.parent.and_then(|p| doc.get_node(p)).is_some_and(|p| {
                    let size = p.final_layout().size;
                    size.width >= 2.0 && size.height >= 2.0
                })
            };
            if passed && node.is_text_node() && shown() {
                let text = node.text_content();
                let text = text.trim();
                // (Not a time or a date: "7:01 AM", "12/8/2026".)
                let dated = text.chars().any(|c| c.is_ascii_digit()) && text.contains([':', '/']);
                if text.chars().any(char::is_alphabetic) && !dated {
                    return Some(text.to_owned());
                }
            }
            if matches!(tag(node), Some("script" | "style")) {
                continue;
            }
            stack.extend(node.children.iter().rev().copied());
        }
        at = doc.get_node(ancestor)?.parent;
    }
    None
}

/// A small rounded box filled with a colour: the colour and how opaque it is.
fn rounded_fill(node: &blitz_dom::Node) -> Option<([u8; 3], f32)> {
    use blitz_dom::util::ToColorColor as _;
    let s = node.primary_styles()?;
    let size = node.final_layout().size;
    let (w, h) = (size.width, size.height);
    if !(12.0..=72.0).contains(&w) || !(12.0..=72.0).contains(&h) || !(0.6..=1.7).contains(&(w / h)) {
        return None;
    }
    let radius =
        s.get_border().border_top_left_radius.0.width.0.resolve(style::values::computed::CSSPixelLength::new(w));
    if radius.px() < w.min(h) * 0.15 {
        return None;
    }
    let c = s.get_background().background_color.resolve_to_absolute(&s.clone_color()).as_color_color().to_rgba8();
    let rgb = [c.r, c.g, c.b];
    let alpha = c.a as f32 / 255.0;
    // A faint tint of a colour (a folder's): strong enough to be seen in cells.
    let colourful = rgb.iter().max().unwrap_or(&0) - rgb.iter().min().unwrap_or(&0) >= 60;
    match alpha {
        a if a >= 0.5 => Some((rgb, a)),
        a if a >= 0.1 && colourful => Some((rgb, 0.45)),
        _ => None,
    }
}

/// `rgb` at `alpha` over `under`.
fn blend(rgb: [u8; 3], under: [u8; 3], alpha: f32) -> [u8; 3] {
    std::array::from_fn(|i| (rgb[i] as f32 * alpha + under[i] as f32 * (1.0 - alpha)).round() as u8)
}

/// The colour of the square standing for someone or something without a picture: one of a
/// few that white letters read well on, the same for the same name.
fn tile_color(key: &str) -> [u8; 3] {
    const COLOURS: [[u8; 3]; 10] = [
        [88, 101, 242],
        [59, 150, 90],
        [200, 64, 70],
        [196, 128, 24],
        [186, 64, 136],
        [26, 140, 128],
        [136, 84, 184],
        [44, 120, 180],
        [190, 96, 40],
        [96, 120, 136],
    ];
    let hash = key.bytes().fold(2_166_136_261_u32, |h, b| (h ^ b as u32).wrapping_mul(16_777_619));
    COLOURS[hash as usize % COLOURS.len()]
}

/// Whether something is drawn over element `id` at `point` (in the viewport): what is on top
/// there is neither it, nor in it, nor what holds it, and has a background of its own on the
/// way up to what holds both (a see-through overlay, as a link stretched over a card, isn't).
fn covered(doc: &BaseDocument, id: blitz_dom::NodeId, (x, y): (f32, f32)) -> bool {
    use blitz_dom::util::ToColorColor as _;
    let Ok(Some(top)) = crate::js::contain_traced(|| doc.element_from_point(x, y)) else { return false };
    let ancestors_of = |mut n: Option<blitz_dom::NodeId>| {
        let mut all = Vec::new();
        while let Some(at) = n {
            all.push(at);
            n = doc.get_node(at).and_then(|n| n.parent);
        }
        all
    };
    let mine = ancestors_of(Some(id));
    if mine.contains(&top) || ancestors_of(Some(top)).contains(&id) {
        return false;
    }
    ancestors_of(Some(top)).into_iter().take_while(|n| !mine.contains(n)).any(|n| {
        doc.get_node(n).and_then(|n| n.primary_styles()).is_some_and(|s| {
            let c =
                s.get_background().background_color.resolve_to_absolute(&s.clone_color()).as_color_color().to_rgba8();
            c.a >= 128 || background_picture(doc.get_node(n).unwrap())
        })
    })
}

/// The colour of the page around an icon's cells: the one most of the cells just outside them
/// show (its own corner cell may be its blob, or another icon's).
fn behind_of(grid: &Grid, cols: std::ops::Range<usize>, rows: std::ops::RangeInclusive<usize>) -> [u8; 3] {
    let (r0, r1, c0, c1) = (*rows.start(), *rows.end(), cols.start, cols.end);
    let mut seen: Vec<([u8; 3], usize)> = Vec::new();
    for row in r0.saturating_sub(1)..=(r1 + 1).min(grid.rows.saturating_sub(1)) {
        for col in c0.saturating_sub(1)..(c1 + 1).min(grid.cols) {
            if (r0..=r1).contains(&row) && (c0..c1).contains(&col) {
                continue;
            }
            let cell = &grid.cells[row * grid.cols + col];
            let halves = if matches!(cell.ch, '▀' | '▄') { [cell.fg, cell.bg] } else { [cell.bg, cell.bg] };
            for c in halves {
                match seen.iter_mut().find(|(s, _)| *s == c) {
                    Some((_, n)) => *n += 1,
                    None => seen.push((c, 1)),
                }
            }
        }
    }
    seen.into_iter().max_by_key(|&(_, n)| n).map_or_else(|| grid.cells[r0 * grid.cols + c0].bg, |(c, _)| c)
}

/// Makes the cells of an icon a square of `tile`: what shows the colours in `under` (the page
/// behind it, which the round corners a blob of cells leaves show; the box's own colour) and
/// outlines become `tile`; what is drawn on it stays.
fn tile_over(
    grid: &mut Grid,
    cols: std::ops::Range<usize>,
    rows: std::ops::RangeInclusive<usize>,
    under: &[[u8; 3]],
    tile: [u8; 3],
) {
    let near = |a: [u8; 3]| under.iter().any(|b| (0..3).all(|i| a[i].abs_diff(b[i]) <= 8));
    let behind = under[0];
    let close = |a: [u8; 3], b: [u8; 3]| (0..3).all(|i| a[i].abs_diff(b[i]) <= 8);
    // The colours the icon was drawn in (what of it spills out of the square goes, below).
    let mut drawn: Vec<[u8; 3]> = Vec::new();
    for row in rows.clone().filter(|&r| r < grid.rows) {
        for col in cols.clone().filter(|&c| c < grid.cols) {
            let cell = &grid.cells[row * grid.cols + col];
            let halves = if matches!(cell.ch, '▀' | '▄') { vec![cell.fg, cell.bg] } else { vec![cell.bg] };
            for c in halves {
                if !close(c, behind) && !drawn.iter().any(|&d| close(c, d)) && drawn.len() < 8 {
                    drawn.push(c);
                }
            }
        }
    }
    for row in rows.clone().filter(|&r| r < grid.rows) {
        for col in cols.clone().filter(|&c| c < grid.cols) {
            let cell = &mut grid.cells[row * grid.cols + col];
            if ('\u{2500}'..='\u{257f}').contains(&cell.ch) {
                cell.ch = ' '; // a line drawn round it
            }
            if near(cell.bg) {
                cell.bg = tile;
            }
            if matches!(cell.ch, '▀' | '▄') {
                if near(cell.fg) {
                    cell.fg = tile;
                }
                if cell.fg == cell.bg {
                    cell.ch = ' ';
                }
            }
        }
    }
    // A rounded box's cells reach out of the square it was made: those are the page again.
    let (r0, r1, c0, c1) = (*rows.start(), *rows.end(), cols.start, cols.end);
    for row in r0.saturating_sub(1)..=(r1 + 1).min(grid.rows.saturating_sub(1)) {
        for col in c0.saturating_sub(1)..(c1 + 1).min(grid.cols) {
            if (r0..=r1).contains(&row) && (c0..c1).contains(&col) {
                continue;
            }
            let cell = &mut grid.cells[row * grid.cols + col];
            if !matches!(cell.ch, ' ' | '▀' | '▄') {
                continue;
            }
            let spilt = |c: [u8; 3]| drawn.iter().any(|&d| close(c, d));
            if spilt(cell.bg) {
                cell.bg = behind;
            }
            if spilt(cell.fg) {
                cell.fg = behind;
            }
            if cell.ch != ' ' && cell.fg == cell.bg {
                cell.ch = ' ';
            }
        }
    }
}

/// Where the picture an image, a picture background or an avatar (by the picture in it) is.
fn picture_url(doc: &BaseDocument, node: &blitz_dom::Node) -> Option<Url> {
    use style::url::ComputedUrl;
    use style::values::computed::image::Image;
    let own = |n: &blitz_dom::Node| -> Option<Url> {
        if tag(n) == Some("img") {
            let src = n.attr(blitz_dom::local_name!("src")).filter(|s| !s.trim().is_empty())?;
            return doc.base_url().join(src.trim()).ok();
        }
        n.primary_styles()?.get_background().background_image.0.iter().find_map(|i| match i {
            Image::Url(ComputedUrl::Valid(u)) => Url::parse(u.as_str()).ok(),
            _ => None,
        })
    };
    if let Some(url) = own(node) {
        return Some(url);
    }
    // In an avatar: the picture a few levels in.
    let mut level = vec![node.id];
    for _ in 0..4 {
        let mut next = Vec::new();
        for id in level {
            for &c in doc.get_node(id).map(|n| n.children.as_slice()).unwrap_or(&[]) {
                let Some(child) = doc.get_node(c).filter(|c| c.is_element()) else { continue };
                if let Some(url) = own(child) {
                    return Some(url);
                }
                next.push(c);
            }
        }
        level = next;
    }
    None
}

/// Whether an element's background is a picture (which isn't fetched: see `image_placeholders`).
fn background_picture(node: &blitz_dom::Node) -> bool {
    use style::values::computed::image::Image;
    node.primary_styles()
        .is_some_and(|s| s.get_background().background_image.0.iter().any(|i| matches!(i, Image::Url(_))))
}

fn luminance([r, g, b]: [u8; 3]) -> u32 {
    (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000
}

/// The size the page gave text, which every cell shows alike (`Engine`'s user-agent sheet sets
/// one size for all, to keep text on the grid): text the page made bigger than most of its text
/// is bold, much bigger (a heading) bold and underlined, and small print italic, so the page
/// keeps its order of importance (fading small text made pages harder to read).
fn type_emphasis(doc: &BaseDocument, grid: &mut Grid) {
    let scroll = doc.viewport_scroll();
    let guard = doc.guard().read();
    let mut sizes: HashMap<blitz_dom::NodeId, f32> = HashMap::new();
    // Each run of text on screen: its cells and the size the page gave it.
    let mut runs: Vec<(usize, usize, usize, f32)> = Vec::new();
    let mut stack = vec![doc.root_node().id];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else { continue };
        stack.extend(node.children.iter().copied());
        let Some(text) = node.element_data().and_then(|e| e.inline_layout_data.as_ref()) else { continue };
        let pos = node.absolute_position(0.0, 0.0);
        let layout = node.final_layout();
        let (left, top) = (
            pos.x as f64 + (layout.border.left + layout.padding.left) as f64,
            pos.y as f64 + (layout.border.top + layout.padding.top) as f64 - scroll.y,
        );
        for line in text.layout.lines() {
            for item in line.items() {
                let parley::layout::PositionedLayoutItem::GlyphRun(run) = item else { continue };
                let y = top + run.baseline() as f64;
                if y < 0.0 || y > grid.map.end() {
                    continue;
                }
                let Some((row, _)) = grid.map.locate(y - 2.0) else { continue };
                let x0 = ((left + run.offset() as f64) / CELL_W).round().max(0.0) as usize;
                let x1 = (((left + (run.offset() + run.advance()) as f64) / CELL_W).round() as usize).min(grid.cols);
                if x0 >= x1 {
                    continue;
                }
                let size = author_font_size(doc, &guard, run.style().brush.id, &mut sizes);
                runs.push((row, x0, x1, size));
            }
        }
    }
    // Plain text is the size the page sets for all of it (its `body`'s).
    let body = doc.try_root_element().and_then(|html| {
        html.children.iter().copied().find(|&c| doc.get_node(c).is_some_and(|n| tag(n) == Some("body")))
    });
    let plain = body.map_or(16.0, |b| author_font_size(doc, &guard, b, &mut sizes));
    for (row, x0, x1, size) in runs {
        let attrs = match size / plain {
            r if r >= 1.5 => crate::paint::attr::BOLD | crate::paint::attr::UNDERLINE,
            r if r >= 1.15 => crate::paint::attr::BOLD,
            // Small print (a status under a name, a time, a caption): set apart, not faded.
            r if r <= 0.85 => crate::paint::attr::ITALIC,
            _ => continue,
        };
        for cell in &mut grid.cells[row * grid.cols + x0..row * grid.cols + x1] {
            if cell.ch != ' ' || attrs & crate::paint::attr::UNDERLINE != 0 {
                cell.attrs |= attrs;
            }
        }
    }
}

/// The font size (px) the page gives node `id`, before Lineal sets one for all: from its own
/// `font-size` (the page's, not Lineal's), else its parent's. Sizes `calc()` makes are taken
/// as the parent's.
fn author_font_size(
    doc: &BaseDocument,
    guard: &style::shared_lock::SharedRwLockReadGuard,
    id: blitz_dom::NodeId,
    sizes: &mut HashMap<blitz_dom::NodeId, f32>,
) -> f32 {
    use style::properties::PropertyDeclaration;
    use style_traits::ToCss;
    if let Some(&known) = sizes.get(&id) {
        return known;
    }
    let Some(node) = doc.get_node(id) else { return 16.0 };
    let parent = |sizes: &mut HashMap<_, _>| node.parent.map_or(16.0, |p| author_font_size(doc, guard, p, sizes));
    // (A text node is sized as its element.)
    if !node.is_element() {
        let size = parent(sizes);
        sizes.insert(id, size);
        return size;
    }
    let declared = node.primary_styles().and_then(|styles| {
        styles.rules().self_and_ancestors().find_map(|rule| {
            // (Not Lineal's own one size for all: the only `!important` user-agent rule. The
            // default sizes, a heading's, count.)
            if !rule.cascade_level().origin().is_author_origin() && rule.importance().important() {
                return None;
            }
            // (A rule's `!important` declarations and its others each have a level of their own.)
            let important = rule.importance().important();
            let block = rule.style_source()?.read(guard);
            // (The last one in a rule wins.)
            block.declaration_importance_iter().rev().filter(|(_, i)| i.important() == important).find_map(|(d, _)| {
                match d {
                    PropertyDeclaration::FontSize(size) => Some(size.to_css_string()),
                    _ => None,
                }
            })
        })
    });
    let size = match declared {
        None => parent(sizes),
        Some(css) => {
            let css = css.trim().to_ascii_lowercase();
            let number = |unit: &str| css.strip_suffix(unit).and_then(|n| n.trim().parse::<f32>().ok());
            let root = |sizes: &mut HashMap<_, _>| {
                doc.try_root_element()
                    .filter(|r| r.id != id)
                    .map_or(16.0, |r| author_font_size(doc, guard, r.id, sizes))
            };
            if let Some(px) = number("px") {
                px
            } else if let Some(pt) = number("pt") {
                pt * 4.0 / 3.0
            } else if let Some(rem) = number("rem") {
                rem * root(sizes)
            } else if let Some(em) = number("em") {
                em * parent(sizes)
            } else if let Some(percent) = number("%") {
                percent / 100.0 * parent(sizes)
            } else {
                match css.as_str() {
                    "xx-small" => 9.0,
                    "x-small" => 10.0,
                    "small" => 13.0,
                    "medium" => 16.0,
                    "large" => 18.0,
                    "x-large" => 24.0,
                    "xx-large" => 32.0,
                    "xxx-large" => 48.0,
                    "smaller" => parent(sizes) / 1.2,
                    "larger" => parent(sizes) * 1.2,
                    _ => parent(sizes),
                }
            }
        }
    };
    sizes.insert(id, size);
    size
}

/// Where (in page coordinates) the caret goes: at a UTF-16 `offset` into a text node, or at the
/// start of an element's content. Returns the top-left corner and the height.
fn caret_spot(doc: &BaseDocument, (id, offset): (blitz_dom::NodeId, usize)) -> Option<(f64, f64, f64)> {
    let node = doc.get_node(id)?;
    let content_start = |n: &blitz_dom::Node| {
        let pos = n.absolute_position(0.0, 0.0);
        let layout = n.final_layout();
        (
            pos.x as f64 + (layout.border.left + layout.padding.left) as f64,
            pos.y as f64 + (layout.border.top + layout.padding.top) as f64,
        )
    };
    let Some(text) = node.text_data() else {
        let (x, y) = content_start(node);
        return Some((x, y, CELL_H));
    };
    // The offset in the node's text, in bytes.
    let mut units = 0;
    let within = text.content.char_indices().find(|(_, c)| {
        let past = units >= offset;
        units += c.len_utf16();
        past
    });
    let within = within.map_or(text.content.len(), |(i, _)| i);
    let root = node.inline_root_ancestor()?;
    let inline = root.element_data()?.inline_layout_data.as_ref()?;
    // The inline root's text is its text nodes run together, with white space perhaps collapsed and
    // line breaks added: walk both, matching characters, to find where this node's offset falls.
    let laid: Vec<(usize, char)> = inline.text.char_indices().collect();
    let mut at = 0;
    let mut stack: Vec<blitz_dom::NodeId> = root.children.iter().rev().copied().collect();
    let mut found = None;
    'walk: while let Some(next) = stack.pop() {
        let Some(n) = doc.get_node(next) else { continue };
        if n.id != root.id && n.flags.is_inline_root() {
            continue; // laid out on its own
        }
        if let Some(t) = n.text_data() {
            for (i, ch) in t.content.char_indices() {
                if n.id == id && i >= within {
                    found = Some(at);
                    break 'walk;
                }
                let same = |c: char| c == ch || c.to_lowercase().eq(ch.to_lowercase());
                while at < laid.len() && !same(laid[at].1) && laid[at].1.is_whitespace() && !ch.is_whitespace() {
                    at += 1;
                }
                if at < laid.len() && same(laid[at].1) {
                    at += 1;
                }
            }
            if n.id == id {
                found = Some(at);
                break;
            }
        } else {
            stack.extend(n.children.iter().rev().copied());
        }
    }
    let byte = laid.get(found?).map_or(inline.text.len(), |(b, _)| *b);
    let layout = &inline.layout;
    let scale = layout.scale().max(f32::EPSILON) as f64;
    let caret = parley::Cursor::from_byte_index(layout, byte, parley::Affinity::Downstream).geometry(layout, 1.0);
    let (x, y) = content_start(root);
    Some((x + caret.x0 / scale, y + caret.y0 / scale, ((caret.y1 - caret.y0) / scale).max(1.0)))
}

/// Shows the caret of an element the page edits: the cell it is in, in reverse.
fn draw_caret(doc: &BaseDocument, grid: &mut Grid, caret: (blitz_dom::NodeId, usize)) {
    let Some((x, y, height)) = caret_spot(doc, caret) else { return };
    let mid = y + height / 2.0 - doc.viewport_scroll().y;
    if mid < 0.0 || mid >= grid.map.end() {
        return;
    }
    let Some((row, _)) = grid.map.locate(mid) else { return };
    let col = (x / CELL_W).floor().max(0.0) as usize;
    if col >= grid.cols {
        return;
    }
    let cell = &mut grid.cells[row * grid.cols + col];
    std::mem::swap(&mut cell.fg, &mut cell.bg);
    if cell.fg == cell.bg {
        cell.bg = [cell.fg[0] ^ 0xff, cell.fg[1] ^ 0xff, cell.fg[2] ^ 0xff];
    }
}

/// Blitz doesn't draw `placeholder` hints, so we do: in gray, inside empty text fields.
fn field_placeholders(doc: &BaseDocument, grid: &mut Grid) {
    let scroll = doc.viewport_scroll();
    let mut stack = vec![doc.root_node().id];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else { continue };
        stack.extend(node.children.iter().copied());
        if !matches!(tag(node), Some("input" | "textarea")) {
            continue;
        }
        let Some(hint) = node.attr(blitz_dom::local_name!("placeholder")).map(str::trim).filter(|h| !h.is_empty())
        else {
            continue;
        };
        let pos = node.absolute_position(0.0, 0.0);
        let layout = node.final_layout();
        let x0 = ((pos.x + layout.border.left + layout.padding.left) as f64 / CELL_W).ceil().max(0.0) as usize;
        let x1 = (((pos.x + layout.size.width - layout.border.right - layout.padding.right) as f64 / CELL_W).floor()
            as usize)
            .min(grid.cols);
        // The text row: middle of the box.
        let mid = pos.y as f64 + layout.size.height as f64 / 2.0 - scroll.y;
        if mid < 0.0 || mid >= grid.map.end() || x0 >= x1 {
            continue;
        }
        let Some((row, _)) = grid.map.locate(mid) else { continue };
        let cells = &mut grid.cells[row * grid.cols + x0..row * grid.cols + x1];
        if cells.iter().any(|c| !matches!(c.ch, ' ' | '▀' | '▁' | '▔' | '▏' | '▕')) {
            continue; // has a value (or the caret)
        }
        for (cell, ch) in cells.iter_mut().zip(hint.chars()) {
            cell.ch = ch;
            cell.fg = [117, 117, 128];
            cell.attrs = 0;
        }
    }
}

// ---- providers ------------------------------------------------------------------------------

struct Net {
    client: crate::net::Http,
    rt: tokio::runtime::Handle,
    pending: Arc<AtomicUsize>,
    /// The page being loaded: filter rules depend on who is asking.
    source: Mutex<Option<Url>>,
    /// Recently fetched subresources, so going back and forth doesn't refetch stylesheets.
    cache: Arc<Mutex<HashMap<Url, Bytes>>>,
    /// The colours of pictures shown as squares (see [`Net::swatch`]): none while being found
    /// out, or if there are none.
    swatches: Mutex<HashMap<Url, Arc<[[u8; 3]]>>>,
    /// To have the page painted again when a colour arrives.
    shell: Arc<Shell>,
}

impl Net {
    /// The colours of the picture at `url`, the most first (see [`crate::swatch`]), if known;
    /// else it is fetched (once) and the page painted again once it is.
    fn swatch(self: &Arc<Self>, url: &Url) -> Arc<[[u8; 3]]> {
        let mut swatches = self.swatches.lock().unwrap();
        if let Some(known) = swatches.get(url) {
            return known.clone();
        }
        if swatches.len() > 4096 {
            swatches.clear();
        }
        swatches.insert(url.clone(), Arc::from([]));
        drop(swatches);
        if !matches!(url.scheme(), "http" | "https" | "data" | "file") {
            return Arc::from([]);
        }
        let (net, url) = (self.clone(), url.clone());
        let source = self.source.lock().unwrap().clone();
        self.pending.fetch_add(1, Ordering::Relaxed);
        self.rt.spawn(async move {
            net.client.blocker.wait_ready().await;
            let blocked = net.client.blocker.should_block(&url, source.as_ref(), crate::blocker::kind_for(&url));
            let cached = net.cache.lock().unwrap().get(&url).cloned();
            let bytes = match (blocked, cached) {
                (true, _) => None,
                (false, Some(bytes)) => Some(bytes),
                (false, None) => match url.scheme() {
                    "data" => data_url(url.as_str()),
                    "file" => match url.to_file_path() {
                        Ok(p) => tokio::fs::read(p).await.ok().map(Bytes::from),
                        Err(_) => None,
                    },
                    _ => fetch_resource(&net.client, &Request::get(url.clone())).await.map(|(_, b)| b),
                },
            };
            let colours = match bytes {
                Some(b) => tokio::task::spawn_blocking(move || crate::swatch::colours_of(&b)).await.unwrap_or_default(),
                None => Vec::new(),
            };
            if !colours.is_empty() {
                net.swatches.lock().unwrap().insert(url, colours.into());
                net.shell.request_redraw();
            }
            net.pending.fetch_sub(1, Ordering::Relaxed);
        });
        Arc::from([])
    }
}

/// Resources we skip for now: fonts (we always use our own) and images (not drawn yet).
fn skipped(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    let ext = path.rsplit('.').next().unwrap_or("");
    matches!(
        ext,
        "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "avif"
            | "svg"
            | "ico"
            | "bmp"
    )
}

impl NetProvider for Net {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.clone();
        if skipped(&url) {
            return;
        }
        if let Some(bytes) = self.cache.lock().unwrap().get(&url).cloned() {
            let bytes = if crate::swatch::is_picture(&bytes) { Bytes::new() } else { bytes };
            self.rt.spawn_blocking(move || handler.bytes(url.to_string(), bytes));
            return;
        }
        let (client, pending, cache) = (self.client.clone(), self.pending.clone(), self.cache.clone());
        let source = self.source.lock().unwrap().clone();
        pending.fetch_add(1, Ordering::Relaxed);
        self.rt.spawn(async move {
            // Ad and tracker requests are dropped before they are made.
            client.blocker.wait_ready().await;
            let blocked = client.blocker.should_block(&url, source.as_ref(), crate::blocker::kind_for(&url));
            let result = if blocked {
                None
            } else {
                match url.scheme() {
                    "http" | "https" => fetch_resource(&client, &request).await.map(|(u, b)| (u.to_string(), b)),
                    "data" => data_url(url.as_str()).map(|b| (url.to_string(), b)),
                    "file" => match url.to_file_path() {
                        Ok(p) => tokio::fs::read(p).await.ok().map(|b| (url.to_string(), Bytes::from(b))),
                        Err(_) => None,
                    },
                    _ => None,
                }
            };
            match result {
                Some((final_url, bytes)) => {
                    {
                        let mut c = cache.lock().unwrap();
                        if c.len() > 200 {
                            c.clear();
                        }
                        c.insert(url.clone(), bytes.clone());
                    }
                    // Pictures aren't drawn (kept only for their colour: `Net::swatch`).
                    let bytes = if crate::swatch::is_picture(&bytes) { Bytes::new() } else { bytes };
                    // Parsing CSS can take a while; keep it off the UI thread.
                    let _ = tokio::task::spawn_blocking(move || handler.bytes(final_url, bytes)).await;
                }
                // Blocked or failed: answer with an empty resource (an empty stylesheet, like a browser
                // does). Blitz holds back layout until every stylesheet has answered, so silence
                // would leave the whole page blank.
                None => {
                    let _ = tokio::task::spawn_blocking(move || handler.bytes(url.to_string(), Bytes::new())).await;
                }
            }
            pending.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// The network as a page's scripts see it: through the same client, cache and filter as the
/// page's other resources, with answers delivered to the app as messages.
struct ScriptNet {
    net: Arc<Net>,
    tx: UnboundedSender<Msg>,
    page: u64,
    /// Requests in flight, so they can be given up on.
    requests: Mutex<HashMap<u64, tokio::task::AbortHandle>>,
    /// The page's open WebSockets. Dropping one's sender closes it (and all go with the page).
    sockets: Mutex<HashMap<u64, tokio::sync::mpsc::UnboundedSender<crate::websocket::SocketCommand>>>,
}

/// Fetches the text of a script or module for a page, unless the filter says no.
async fn script_text(net: Arc<Net>, url: Url) -> Result<String, String> {
    let source = net.source.lock().unwrap().clone();
    net.client.blocker.wait_ready().await;
    if net.client.blocker.should_block(&url, source.as_ref(), "script") {
        return Err("blocked by the ad and tracker filter".to_string());
    }
    let bytes = match url.scheme() {
        "http" | "https" => fetch_resource(&net.client, &Request::get(url.clone())).await.map(|(_, b)| b),
        "data" => data_url(url.as_str()),
        "file" => match url.to_file_path() {
            Ok(p) => tokio::fs::read(p).await.ok().map(Bytes::from),
            Err(_) => None,
        },
        _ => None,
    };
    bytes.map(|b| String::from_utf8_lossy(&b).into_owned()).ok_or_else(|| "it could not be fetched".to_string())
}

impl crate::script::Fetcher for ScriptNet {
    fn fetch(&self, url: Url) {
        let (net, tx, page) = (self.net.clone(), self.tx.clone(), self.page);
        net.pending.fetch_add(1, Ordering::Relaxed);
        self.net.rt.spawn(async move {
            let result = script_text(net.clone(), url.clone()).await;
            net.pending.fetch_sub(1, Ordering::Relaxed);
            let _ = tx.send(Msg::Script { page, event: crate::script::ScriptEvent::Resource { url, result } });
        });
    }

    fn request(&self, id: u64, page: &Url, request: crate::script::FetchRequest) {
        let (net, tx, number, page) = (self.net.clone(), self.tx.clone(), self.page, page.clone());
        net.pending.fetch_add(1, Ordering::Relaxed);
        let task = self.net.rt.spawn(async move {
            // Counted down even if the request is aborted half way.
            struct Done(Arc<AtomicUsize>);
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Relaxed);
                }
            }
            let _done = Done(net.pending.clone());
            net.client.blocker.wait_ready().await;
            use crate::script::ScriptEvent;
            let send = |event| {
                let _ = tx.send(Msg::Script { page: number, event });
            };
            match crate::fetch::start(&net.client, &page, request).await {
                Ok(crate::fetch::Answer::Streaming(head, mut body)) => {
                    send(ScriptEvent::Fetched { id, result: Ok(head) });
                    // A stream may go on for as long as the page is open: it is a connection
                    // now, not something being loaded.
                    drop(_done);
                    loop {
                        match body.chunk().await {
                            Ok(Some(chunk)) => send(ScriptEvent::FetchChunk { id, bytes: chunk.to_vec() }),
                            Ok(None) => break send(ScriptEvent::FetchEnd { id, error: None }),
                            Err(e) => break send(ScriptEvent::FetchEnd { id, error: Some(crate::fetch::describe(e)) }),
                        }
                    }
                }
                Ok(crate::fetch::Answer::Whole(response)) => send(ScriptEvent::Fetched { id, result: Ok(response) }),
                Err(why) => send(ScriptEvent::Fetched { id, result: Err(why) }),
            }
        });
        let mut requests = self.requests.lock().unwrap();
        requests.retain(|_, task| !task.is_finished());
        requests.insert(id, task.abort_handle());
    }

    fn abort(&self, id: u64) {
        if let Some(task) = self.requests.lock().unwrap().remove(&id) {
            task.abort();
        }
    }

    fn cookies(&self, url: &Url) -> String {
        self.net.client.jar.script_cookies(url)
    }

    fn set_cookie(&self, url: &Url, text: &str) {
        self.net.client.jar.set_from_script(url, text);
    }

    fn socket_open(&self, id: u64, page: &Url, url: Url, protocols: Vec<String>) -> bool {
        use crate::websocket::{Connect, SocketEvent, http_equivalent};
        let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.sockets.lock().unwrap().insert(id, commands);
        let (net, tx, number, page) = (self.net.clone(), self.tx.clone(), self.page, page.clone());
        // Counted as network activity until it has connected (or failed to).
        net.pending.fetch_add(1, Ordering::Relaxed);
        self.net.rt.spawn(async move {
            let connecting = std::sync::atomic::AtomicBool::new(true);
            let tell = |event: SocketEvent| {
                if connecting.swap(false, Ordering::Relaxed) {
                    net.pending.fetch_sub(1, Ordering::Relaxed);
                }
                let _ = tx.send(Msg::Script { page: number, event: crate::script::ScriptEvent::Socket { id, event } });
            };
            net.client.blocker.wait_ready().await;
            let http = http_equivalent(&url);
            if net.client.blocker.should_block(&http, Some(&page), "websocket") {
                tell(SocketEvent::Error("blocked by the ad and tracker filter".into()));
                tell(SocketEvent::Closed { code: 1006, reason: String::new(), clean: false });
                return;
            }
            let cookies = reqwest::cookie::CookieStore::cookies(&*net.client.jar, &http);
            crate::websocket::run(Connect { url, page, protocols, cookies }, receiver, &tell).await;
            if connecting.load(Ordering::Relaxed) {
                net.pending.fetch_sub(1, Ordering::Relaxed);
            }
        });
        true
    }

    fn socket_send(&self, id: u64, command: crate::websocket::SocketCommand) {
        let mut sockets = self.sockets.lock().unwrap();
        sockets.retain(|_, s| !s.is_closed());
        if let Some(socket) = sockets.get(&id) {
            let _ = socket.send(command);
        }
    }

    fn storage(&self) -> Option<Arc<crate::storage::WebStorage>> {
        Some(self.net.client.storage.clone())
    }

    fn events(&self) -> Option<Box<dyn Fn(crate::script::ScriptEvent) + Send>> {
        let (tx, page) = (self.tx.clone(), self.page);
        Some(Box::new(move |event| {
            let _ = tx.send(Msg::Script { page, event });
        }))
    }

    fn fetch_now(&self, url: &Url) -> Option<Result<String, String>> {
        // Waiting here only works if other threads keep the network moving meanwhile.
        if self.net.rt.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return None;
        }
        let (done, wait) = std::sync::mpsc::channel();
        let (net, url) = (self.net.clone(), url.clone());
        self.net.rt.spawn(async move {
            let _ = done.send(script_text(net, url).await);
        });
        Some(wait.recv_timeout(std::time::Duration::from_secs(30)).unwrap_or_else(|_| Err("it took too long".into())))
    }

    fn fetch_all_now(&self, urls: &[Url]) -> Option<Vec<Result<String, String>>> {
        if self.net.rt.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return None;
        }
        let waits: Vec<_> = urls
            .iter()
            .map(|url| {
                let (done, wait) = std::sync::mpsc::channel();
                let (net, url) = (self.net.clone(), url.clone());
                self.net.rt.spawn(async move {
                    let _ = done.send(script_text(net, url).await);
                });
                wait
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        Some(
            waits
                .into_iter()
                .map(|wait| {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    wait.recv_timeout(left).unwrap_or_else(|_| Err("it took too long".into()))
                })
                .collect(),
        )
    }
}

async fn fetch_resource(http: &crate::net::Http, req: &Request) -> Option<(Url, Bytes)> {
    use crate::cache::Lookup;
    if !crate::may_send(req.method.as_str()) {
        return None;
    }
    // Only plain GETs without credentials go through the HTTP cache.
    let cacheable = req.method == reqwest::Method::GET
        && matches!(req.body, Body::Empty)
        && !req.headers.contains_key(reqwest::header::AUTHORIZATION);
    let mut stale = None;
    if cacheable {
        match http.cache.lookup(&req.url, false).await {
            Lookup::Fresh(entry) => return Some((entry.url, Bytes::from(entry.body))),
            Lookup::Stale(entry) => stale = Some(entry),
            Lookup::Miss => {}
        }
    }
    let mut builder = http.client.request(req.method.clone(), req.url.clone()).headers(req.headers.clone());
    if let Body::Bytes(b) = &req.body {
        builder = builder.body(b.clone());
    }
    if let Some(entry) = &stale {
        if let Some(etag) = &entry.etag {
            builder = builder.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(date) = &entry.last_modified {
            builder = builder.header(reqwest::header::IF_MODIFIED_SINCE, date);
        }
    }
    let mut resp = builder.send().await.ok()?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        let entry = stale?;
        http.cache.refresh(&req.url, &entry, resp.headers());
        return Some((entry.url, Bytes::from(entry.body)));
    }
    if !resp.status().is_success() {
        return None;
    }
    let url = resp.url().clone();
    let (status, response_headers) = (resp.status().as_u16(), resp.headers().clone());
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESOURCE {
            return None;
        }
    }
    if cacheable {
        http.cache.store(&req.url, &url, status, &response_headers, &body);
    }
    Some((url, Bytes::from(body)))
}

/// Decodes a `data:` URL.
pub(crate) fn data_url(url: &str) -> Option<Bytes> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    if meta.ends_with(";base64") {
        base64_decode(data).map(Bytes::from)
    } else {
        let decoded: Vec<u8> = url::form_urlencoded::parse(format!("x={}", data.replace('+', "%2B")).as_bytes())
            .next()?
            .1
            .into_owned()
            .into();
        Some(Bytes::from(decoded))
    }
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'%' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

struct Nav {
    tx: UnboundedSender<Msg>,
}

impl NavigationProvider for Nav {
    fn navigate_to(&self, options: NavigationOptions) {
        let _ = self.tx.send(Msg::Navigate(options));
    }
}

struct Shell {
    tx: UnboundedSender<Msg>,
    /// A redraw request is on its way to the app and hasn't been seen yet.
    queued: std::sync::atomic::AtomicBool,
}

impl ShellProvider for Shell {
    fn request_redraw(&self) {
        // A script can change the page thousands of times in a row; one request is enough until
        // the app has seen it (see `Engine::redraw_seen`).
        if !self.queued.swap(true, Ordering::Relaxed) {
            let _ = self.tx.send(Msg::Redraw);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls() {
        assert_eq!(data_url("data:text/css;base64,Ym9keXt9").as_deref(), Some(&b"body{}"[..]));
        assert_eq!(data_url("data:text/css,a%20b").as_deref(), Some(&b"a b"[..]));
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn typing_into_a_field() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let engine = Engine::new(
            crate::net::client(
                crate::profile::Profile::ephemeral().cookie_jar("default").unwrap(),
                std::sync::Arc::new(crate::cache::HttpCache::disabled()),
                std::sync::Arc::new(crate::blocker::Blocker::disabled()),
            )
            .unwrap(),
            tx,
        );
        let url = Url::parse("about:blank").unwrap();
        let mut page = engine.page("<input name=q>", &url, 40, 10);
        assert!(page.focus_next(true), "focus moved");
        eprintln!("focused: {:?} wants_keys={}", page.doc.get_focussed_node_id(), page.wants_keys());
        page.key(Key::Character("h".into()), Some("h"), Modifiers::empty());
        page.key(Key::Character("i".into()), Some("i"), Modifiers::empty());
        let id = page.doc.get_focussed_node_id().unwrap();
        let value = page
            .doc
            .get_node(id)
            .unwrap()
            .element_data()
            .unwrap()
            .text_input_data()
            .map(|d| d.editor.raw_text().to_string());
        eprintln!("value: {value:?}");
        let grid = page.paint();
        let text = grid.text();
        assert!(text.contains("hi"), "{text:?}");
    }
}

#[cfg(test)]
mod submit_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn enter_submits_forms() {
        for action in ["https://example.org/s", "https://lineal.invalid/search"] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let engine = Engine::new(
                crate::net::client(
                    crate::profile::Profile::ephemeral().cookie_jar("default").unwrap(),
                    std::sync::Arc::new(crate::cache::HttpCache::disabled()),
                    std::sync::Arc::new(crate::blocker::Blocker::disabled()),
                )
                .unwrap(),
                tx,
            );
            let url = Url::parse("about:home").unwrap();
            let html = format!("<form action=\"{action}\"><input name=q><button>Go</button></form>");
            let mut page = engine.page(&html, &url, 40, 10);
            page.focus_next(true);
            page.key(Key::Character("x".into()), Some("x"), Modifiers::empty());
            page.key(Key::Enter, None, Modifiers::empty());
            let mut got = None;
            while let Ok(msg) = rx.try_recv() {
                if let Msg::Navigate(o) = msg {
                    got = Some(o.url.to_string());
                }
            }
            assert_eq!(got, Some(format!("{action}?q=x")));
        }
    }
}

#[cfg(test)]
mod layout_fix_tests {
    use super::*;

    #[test]
    fn clips_that_hide_everything() {
        assert!(clips_all("inset(50%)", 48.0, 16.0));
        assert!(clips_all("inset(0px 100% 100% 0px)", 48.0, 16.0));
        assert!(clips_all("inset(8px 0px)", 48.0, 16.0));
        assert!(clips_all("rect(0px, 0px, 0px, 0px)", 48.0, 16.0));
        assert!(clips_all("rect(1px 1px 1px 1px)", 48.0, 16.0));
        assert!(!clips_all("inset(10%)", 48.0, 16.0));
        assert!(!clips_all("inset(0px round 4px)", 48.0, 16.0));
        assert!(!clips_all("none", 48.0, 16.0));
        assert!(!clips_all("auto", 48.0, 16.0));
        assert!(!clips_all("rect(0px, 20px, 10px, 0px)", 48.0, 16.0));
        assert!(!clips_all("rect(auto, auto, auto, auto)", 48.0, 16.0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bordered_boxes_are_drawn_as_outlines_that_join() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let jar = crate::profile::Profile::ephemeral().cookie_jar("default").unwrap();
        let cache = Arc::new(crate::cache::HttpCache::disabled());
        let http = crate::net::client(jar, cache, Arc::new(crate::blocker::Blocker::disabled())).unwrap();
        let engine = Engine::new(http, tx);
        let td = "border:1px solid #d0d7de; padding:6px 13px";
        let html = format!(
            r#"<body style="margin:0"><table style="border-collapse:collapse; margin-top:20px">
            <tr><td style="{td}">a</td><td style="{td}">b</td></tr><tr><td style="{td}">c</td><td style="{td}">d</td></tr></table>"#
        );
        let mut page = engine.page(&html, &Url::parse("https://lineal.test/").unwrap(), 40, 12);
        let text = page.paint().text();
        let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines, ["┌───┬───┐", "│ a │ b │", "├───┼───┤", "│ c │ d │", "└───┴───┘"], "{text}");
    }

    fn plain_engine() -> Engine {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let jar = crate::profile::Profile::ephemeral().cookie_jar("default").unwrap();
        let cache = Arc::new(crate::cache::HttpCache::disabled());
        let http = crate::net::client(jar, cache, Arc::new(crate::blocker::Blocker::disabled())).unwrap();
        Engine::new(http, tx)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pictures_are_drawn_by_what_they_stand_for() {
        let engine = plain_engine();
        let html = r#"<body style="margin:0; background:#222; color:#ddd">
            <p>hi <img alt="😀" src="x.png" style="width:20px;height:20px"> there</p>
            <p>name <img alt="Ada Lovelace" src="a.png" style="width:32px;height:32px"></p>
            <div style="width:24px;height:24px;border-radius:50%;background:#3a3"></div>"#;
        let mut page = engine.page(html, &Url::parse("https://lineal.test/").unwrap(), 40, 10);
        let grid = page.paint();
        let text = grid.text();
        assert!(
            text.lines().any(|l| l.contains("hi 😀") && l.contains("there")),
            "an emoji picture is the emoji: {text:?}"
        );
        assert!(text.lines().any(|l| l.trim() == "AL"), "an avatar is its initials: {text:?}");
        assert!(text.contains('●') && !text.contains('▀'), "a small disc is a dot, not a blob: {text:?}");
        assert!(grid.cells.iter().all(|c| c.bg != [228, 228, 234]), "no light grey boxes on a dark page");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_avatar_takes_the_colour_of_its_picture() {
        let dir = std::env::temp_dir().join(format!("lineal-swatch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("face.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([30, 160, 90, 255])).save(&file).unwrap();
        let src = Url::from_file_path(&file).unwrap();
        let engine = plain_engine();
        let html = format!(
            r#"<body style="margin:0; background:#222; color:#ddd"><p>.</p>
            <div class="avatar" data-user-name="Ann Bee" style="width:40px;height:40px"><img src="{src}" alt=""></div>"#
        );
        let mut page = engine.page(&html, &Url::parse("https://lineal.test/").unwrap(), 40, 10);
        let initials = |grid: &Grid| {
            grid.cells.iter().find(|c| c.ch == 'A').map(|c| (c.bg, grid.cells.iter().any(|n| n.ch == 'B')))
        };
        let (first, both) = initials(&page.paint()).expect("the avatar's initials");
        assert!(both, "both initials");
        assert_ne!(first, [30, 160, 90], "not known yet: a colour of its own meanwhile");
        for _ in 0..200 {
            if engine.pending() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (then, _) = initials(&page.paint()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(then.iter().zip([30, 160, 90]).all(|(a, b)| a.abs_diff(b) <= 2), "the picture's colour: {then:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pictures_are_not_drawn_whatever_their_address_says() {
        // No `.png` at the end (as avatars' addresses often are): Blitz would draw it if given it.
        let dir = std::env::temp_dir().join(format!("lineal-nopicture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("photo");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([200, 40, 180, 255]))
            .write_to(&mut std::fs::File::create(&file).unwrap(), image::ImageFormat::Png)
            .unwrap();
        let src = Url::from_file_path(&file).unwrap();
        let engine = plain_engine();
        let html = format!(r#"<body style="margin:0"><img src="{src}" style="width:160px;height:96px"><p>after</p>"#);
        let mut page = engine.page(&html, &Url::parse("https://lineal.test/").unwrap(), 40, 12);
        for _ in 0..200 {
            if engine.pending() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let grid = page.paint();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(grid.text().contains("after"));
        assert!(grid.cells.iter().all(|c| c.bg != [200, 40, 180] && c.fg != [200, 40, 180]), "the picture isn't drawn");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn text_keeps_its_importance_without_its_size() {
        let engine = plain_engine();
        let html = r#"<body style="margin:0; font-size:16px"><h1>Heading</h1>
            <p style="font-size:1.25rem">Lead</p><p>Plain words</p><p style="font-size:12px">Small print</p>"#;
        let mut page = engine.page(html, &Url::parse("https://lineal.test/").unwrap(), 40, 16);
        let grid = page.paint();
        use crate::paint::attr::{BOLD, ITALIC, UNDERLINE};
        let attrs_of = |word: &str| {
            let text = grid.text();
            let row = text.lines().position(|l| l.trim() == word).unwrap_or_else(|| panic!("{word} in {text:?}"));
            let col = text.lines().nth(row).unwrap().find(word).unwrap();
            grid.cells[row * grid.cols + col].attrs
        };
        assert_eq!(attrs_of("Heading") & (BOLD | UNDERLINE), BOLD | UNDERLINE, "a heading");
        assert_eq!(attrs_of("Lead") & (BOLD | UNDERLINE | ITALIC), BOLD, "bigger text");
        assert_eq!(attrs_of("Plain words"), 0, "plain text");
        assert_eq!(attrs_of("Small print") & ITALIC, ITALIC, "small print");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn what_scrolls_in_a_box_stays_in_it() {
        let engine = plain_engine();
        let line = |n| format!(r#"<div style="position:relative; z-index:1">line {n}</div>"#);
        let html = format!(
            r#"<body style="margin:0"><div id="s" style="height:96px; overflow:auto">{}</div><div>after the box</div>"#,
            (1..=10).map(line).collect::<String>()
        );
        let mut page = engine.page(&html, &Url::parse("https://lineal.test/").unwrap(), 40, 12);
        let text = page.paint().text();
        assert!(text.contains("line 6") && !text.contains("line 7"), "{text:?}");
        assert!(text.contains("after the box"), "nothing spills over what follows: {text:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_placeholder_stays_put_however_often_the_page_is_laid_out() {
        let engine = plain_engine();
        let html = r#"<body style="margin:0"><div style="height:32px"></div>
            <div style="position:relative; display:flex; flex-direction:column; height:16px">
              <div style="height:16px"></div><div><span style="position:absolute; top:0; left:0">here</span></div></div>
            <div>below</div>"#;
        let mut page = engine.page(html, &Url::parse("https://lineal.test/").unwrap(), 40, 10);
        let first = page.paint().text();
        for _ in 0..4 {
            let root = page.doc.root_element().id;
            page.doc.get_node_mut(root).unwrap().insert_damage(style::selector_parser::RestyleDamage::RELAYOUT);
            resolve(&mut page.doc);
        }
        assert_eq!(page.paint().text(), first);
        assert_eq!(first.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>(), ["here", "below"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn text_for_screen_readers_only_stays_out_of_sight() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let jar = crate::profile::Profile::ephemeral().cookie_jar("default").unwrap();
        let cache = Arc::new(crate::cache::HttpCache::disabled());
        let http = crate::net::client(jar, cache, Arc::new(crate::blocker::Blocker::disabled())).unwrap();
        let engine = Engine::new(http, tx);
        let html = r#"<p>before<span style="position:absolute; overflow:hidden; white-space:nowrap; clip-path:inset(50%)">secret</span> after</p>
            <p>more<span style="position:absolute; overflow:hidden; clip:rect(0 0 0 0)">hidden</span> text</p>
            <div style="position:relative; height:32px"><span style="position:absolute; overflow:hidden; clip-path:inset(1px)">shown</span></div>"#;
        let mut page = engine.page(html, &Url::parse("https://lineal.test/").unwrap(), 40, 10);
        let text = page.paint().text();
        assert!(text.contains("before after") && text.contains("more text"), "{text:?}");
        assert!(!text.contains("secret") && !text.contains("hidden"), "{text:?}");
        assert!(text.contains("shown"), "a clip that leaves something is not a hiding place: {text:?}");
    }
}

#[cfg(test)]
mod blocked_resource_tests {
    use super::*;

    /// Renders `html` and waits for its subresources; returns the page text.
    async fn render(blocker: crate::blocker::Blocker, html: &str) -> String {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let jar = crate::profile::Profile::ephemeral().cookie_jar("default").unwrap();
        let cache = std::sync::Arc::new(crate::cache::HttpCache::disabled());
        let http = crate::net::client(jar, cache, std::sync::Arc::new(blocker)).unwrap();
        let engine = Engine::new(http, tx);
        let mut page = engine.page(html, &Url::parse("https://news.example.org/").unwrap(), 40, 10);
        for _ in 0..200 {
            if engine.pending() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        page.paint().text()
    }

    fn blocker_with(rules: &str) -> crate::blocker::Blocker {
        let dir = std::env::temp_dir().join(format!("lineal-engine-block-{}-{}", std::process::id(), rules.len()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("t.txt"), rules).unwrap();
        let b = crate::blocker::Blocker::loading();
        b.load_from(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        b
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_blocked_stylesheet_does_not_blank_the_page() {
        let html = "<link rel=stylesheet href=\"https://ads.example.net/ad.css\"><p>still here</p>";
        let text = render(blocker_with("||ads.example.net^\n"), html).await;
        assert!(text.contains("still here"), "{text:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failing_stylesheet_does_not_blank_the_page() {
        // Nothing listens on port 1: the connection is refused straight away.
        let html = "<link rel=stylesheet href=\"http://127.0.0.1:1/missing.css\"><p>still here</p>";
        let text = render(crate::blocker::Blocker::disabled(), html).await;
        assert!(text.contains("still here"), "{text:?}");
    }
}

#[cfg(test)]
mod unicode_tests {
    use super::*;

    /// Renders `html` and returns the grid.
    fn grid(html: &str) -> crate::paint::Grid {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let jar = crate::profile::Profile::ephemeral().cookie_jar("default").unwrap();
        let cache = std::sync::Arc::new(crate::cache::HttpCache::disabled());
        let blocker = std::sync::Arc::new(crate::blocker::Blocker::disabled());
        let engine = Engine::new(crate::net::client(jar, cache, blocker).unwrap(), tx);
        let mut page = engine.page(html, &Url::parse("about:blank").unwrap(), 60, 10);
        page.paint()
    }

    /// The column of the first cell showing `ch`.
    fn col_of(g: &crate::paint::Grid, ch: char) -> usize {
        (0..g.rows)
            .flat_map(|r| (0..g.cols).map(move |c| (c, r)))
            .find(|&(c, r)| g.get(c, r).ch == ch)
            .unwrap_or_else(|| panic!("{ch:?} not in {:?}", g.text()))
            .0
    }

    #[tokio::test(flavor = "current_thread")]
    async fn characters_no_font_covers_still_render() {
        let text = grid("<p>👍 🎉 🚀 日本語 한국어 नमस्ते สวัสดี 𝒜 ∑ → é Привет</p>").text();
        assert!(!text.contains('\u{fffd}'), "{text:?}");
        for part in ["👍 🎉 🚀", "日本語", "한국어", "नमस्ते", "สวัสดี", "𝒜 ∑ → é Привет"]
        {
            assert!(text.contains(part), "{part:?} missing from {text:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wide_characters_take_two_cells() {
        let g = grid("<p>a日本|b👍|c</p>");
        let a = col_of(&g, 'a');
        assert_eq!(col_of(&g, '日'), a + 1);
        assert_eq!(col_of(&g, '本'), a + 3);
        assert_eq!(col_of(&g, '|'), a + 5);
        assert_eq!(col_of(&g, 'b'), a + 6);
        assert_eq!(col_of(&g, '👍'), a + 7);
        assert_eq!(col_of(&g, 'c'), a + 10);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invisible_characters_leave_no_gap() {
        // heart + variation selector, thumbs-up + skin tone, family joined by zero-width joiners
        // (the skin tone goes with the thumb, in its cell; the shaper drops the joiner)
        let g = grid("<p>a❤\u{fe0f}b👍\u{1f3fd}c👨\u{200d}👩d</p>");
        assert_eq!(g.text().trim(), "a❤b👍\u{1f3fd}c👨👩d");
        let a = col_of(&g, 'a');
        assert_eq!(col_of(&g, 'b'), a + 2);
        assert_eq!(col_of(&g, 'c'), a + 5);
        assert_eq!(col_of(&g, 'd'), a + 10);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn combining_marks_join_the_character_before_them() {
        // स + virama, त + vowel sign; then Thai consonant + vowel + tone mark
        let g = grid("<p>a\u{938}\u{94d}\u{924}\u{947}|\u{e19}\u{e31}\u{e49}z</p>");
        let a = col_of(&g, 'a');
        let row = (0..g.rows).find(|&r| g.get(a, r).ch == 'a').unwrap();
        assert_eq!(g.get(a + 1, row).symbol(), "\u{938}\u{94d}");
        assert_eq!(g.get(a + 2, row).symbol(), "\u{924}\u{947}");
        assert_eq!(g.get(a + 3, row).ch, '|');
        assert_eq!(g.get(a + 4, row).symbol(), "\u{e19}\u{e31}\u{e49}");
        assert_eq!(g.get(a + 5, row).ch, 'z');
    }
}

/// User input reaching a page's scripts (needs a JavaScript engine in the build).
#[cfg(all(test, feature = "js-quickjs"))]
mod script_input_tests {
    use super::*;

    const PAGE: &str = r#"<!doctype html><body>
        <a id="link" href="/elsewhere">link</a>
        <form id="form" action="/submitted"><input id="field" name="q"><input type="checkbox" id="box"><button id="go">go</button></form>
        <script>
        const say = (s) => console.log(s);
        const field = document.getElementById("field");
        document.getElementById("link").addEventListener("click", (e) => { e.preventDefault(); history.pushState({}, "", "/routed"); say("link click, trusted " + e.isTrusted); });
        document.getElementById("form").addEventListener("submit", (e) => { e.preventDefault(); say("submit q=" + new FormData(e.target).get("q") + " by " + (e.submitter && e.submitter.id)); });
        field.addEventListener("keydown", (e) => { if (e.key === "x") e.preventDefault(); });
        field.addEventListener("input", () => say("input " + field.value));
        field.addEventListener("change", () => say("change " + field.value));
        field.addEventListener("focus", () => say("focus, active is field: " + (document.activeElement === field)));
        document.getElementById("box").addEventListener("change", (e) => say("box " + e.target.checked));
        </script>"#;

    fn page(tx: UnboundedSender<Msg>) -> Page {
        page_of(tx, PAGE)
    }

    fn page_of(tx: UnboundedSender<Msg>, html: &str) -> Page {
        let jar = crate::profile::Profile::ephemeral().cookie_jar("default").unwrap();
        let cache = Arc::new(crate::cache::HttpCache::disabled());
        let blocker = Arc::new(crate::blocker::Blocker::disabled());
        let http = crate::net::client(jar, cache, blocker).unwrap();
        let engine = Engine::new(http, tx).with_js(crate::js::builtin(), true);
        crate::js::take_console();
        engine.page(html, &Url::parse("https://lineal.test/start").unwrap(), 60, 20)
    }

    fn said() -> Vec<String> {
        crate::js::take_console().into_iter().map(|l| l.text).collect()
    }

    fn navigations(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Msg>) -> usize {
        let mut count = 0;
        while let Ok(msg) = rx.try_recv() {
            count += matches!(msg, Msg::Navigate(_)) as usize;
        }
        count
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_node_put_before_itself_stays_where_it_is() {
        // example.org's own script: `body.prepend(p)` with `p` already the first child.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let html = r##"<!doctype html><body><p id="a">a</p><p id="b">b</p><script>
            const b = document.body, a = document.getElementById("a");
            b.prepend(a);
            b.insertBefore(document.getElementById("b"), document.getElementById("b"));
            console.log([...b.children].map((e) => e.localName + (e.id ? "#" + e.id : "")).join(" "));
            </script>"##;
        let _page = page_of(tx, html);
        assert_eq!(said(), ["p#a p#b script"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_script_can_cancel_a_link_and_route_instead() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut page = page(tx);
        page.paint();
        assert!(page.focus_next(true), "the link takes focus");
        page.activate_focused();
        assert_eq!(said(), ["link click, trusted true"]);
        assert_eq!(navigations(&mut rx), 0, "the default (following the link) was cancelled");
        assert_eq!(page.script_location().unwrap().path(), "/routed");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn typing_reaches_scripts_and_a_cancelled_key_types_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut page = page(tx);
        page.focus_next(true);
        page.focus_next(true); // the text field
        for c in ["a", "x", "b"] {
            page.key(Key::Character(c.into()), Some(c), Modifiers::empty());
        }
        assert_eq!(said(), ["focus, active is field: true", "input a", "input ab"]);
        // Enter submits the form; the page's handler cancels that and reads what was typed.
        page.key(Key::Enter, None, Modifiers::empty());
        assert_eq!(said(), ["submit q=ab by null"]);
        assert_eq!(navigations(&mut rx), 0);
        // Leaving the field reports the change.
        page.focus_next(true);
        assert_eq!(said(), ["change ab"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn typing_into_an_element_the_page_edits_itself() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let html = r#"<!doctype html><body style="margin:0">
            <div id="ed" contenteditable style="height:48px">start</div>
            <script>
            const ed = document.getElementById("ed"), kinds = [];
            ed.addEventListener("beforeinput", (e) => kinds.push(e.inputType + (e.data ? ":" + e.data : "")));
            ed.addEventListener("focus", () => console.log("focus " + (document.activeElement === ed) + " " + ed.isContentEditable));
            window.report = () => console.log(kinds.join(",") + " | " + ed.innerHTML + " | " + getSelection().focusOffset);
            </script>"#;
        let mut page = page_of(tx, html);
        page.paint();
        page.click(1, 0);
        assert_eq!(said(), ["focus true true"]);
        assert!(page.wants_keys(), "the keys go to the page while an editable element has the focus");
        for c in ["h", "i"] {
            page.key(Key::Character(c.into()), Some(c), Modifiers::empty());
        }
        page.key(Key::Backspace, None, Modifiers::empty());
        page.key(Key::Enter, None, Modifiers::empty());
        page.key(Key::Character("x".into()), Some("x"), Modifiers::empty());
        page.key(Key::ArrowLeft, None, Modifiers::empty());
        page.key(Key::Character("y".into()), Some("y"), Modifiers::empty());
        page.run_script("report()");
        assert_eq!(
            said(),
            [
                "insertText:h,insertText:i,deleteContentBackward,insertParagraph,insertText:x,insertText:y | starth<br>yx | 1"
            ]
        );
        // The caret is drawn where it is: on the second line, between "y" and "x".
        let grid = page.paint();
        let cell = |col: usize, row: usize| &grid.cells[row * grid.cols + col];
        assert_eq!((cell(0, 1).ch, cell(1, 1).ch), ('y', 'x'));
        assert_ne!(cell(1, 1).bg, cell(0, 1).bg, "the cell after the caret is shown in reverse");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_mouse_on_text_a_script_just_replaced_is_safe() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let html = r#"<!doctype html><body style="margin:0"><p id="p">some words to point at</p><p><a href="/x">a link here</a></p>
            <script>window.swap = () => { const p = document.getElementById("p"); p.textContent = ""; p.append("new text"); document.querySelector("a").textContent = "other"; };</script>"#;
        let mut page = page_of(tx, html);
        page.paint();
        // The layout still describes the old text nodes when the mouse arrives.
        page.run_script("swap()");
        page.mouse_move(3, 0);
        page.mouse_move(3, 1);
        let _ = page.link_at(3, 1);
        page.click(3, 0);
        assert!(page.paint().text().contains("new text"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn keys_scroll_an_apps_own_pane_when_the_page_cannot_move() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let html = r#"<!doctype html><body style="margin:0; height:100vh; overflow:hidden">
            <div id="pane" style="height:100vh; overflow-y:auto"><div style="height:2000px">tall</div></div>
            <script>window.report = () => console.log("pane at " + document.getElementById("pane").scrollTop);</script>"#;
        let mut page = page_of(tx, html);
        page.paint();
        page.scroll_by(5.0);
        page.run_script("report()");
        assert_eq!(said(), [format!("pane at {}", 5.0 * CELL_H)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_copy_button_copies_and_a_script_alone_cannot() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let html = r#"<!doctype html><body style="margin:0">
            <button id="copy" style="width:200px;height:32px">Copy</button>
            <script>
            navigator.clipboard.writeText("sneaky").catch((e) => console.log("unasked: " + e.name));
            document.getElementById("copy").addEventListener("click", () => navigator.clipboard.writeText("git clone x").then(() => console.log("copied")));
            </script>"#;
        let mut page = page_of(tx, html);
        page.paint();
        assert_eq!(page.take_clipboard(), None);
        page.click(2, 0);
        page.run_script("0");
        assert_eq!(page.take_clipboard().as_deref(), Some("git clone x"));
        let mut lines = said();
        lines.sort();
        assert_eq!(lines, ["copied", "unasked: NotAllowedError"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_script_can_send_a_form() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let html = r#"<!doctype html><body>
            <form id="f" action="/sent" method="get"><input name="q" value="hello"><button id="b" name="via" value="button">go</button></form>
            <script>window.send = (how) => how === "submit" ? document.getElementById("f").submit() : document.getElementById("f").requestSubmit(document.getElementById("b"));</script>"#;
        let mut page = page_of(tx, html);
        page.run_script("send('submit')");
        let mut sent = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Msg::Navigate(options) = msg {
                sent.push(options.url.to_string());
            }
        }
        page.run_script("send('request')");
        while let Ok(msg) = rx.try_recv() {
            if let Msg::Navigate(options) = msg {
                sent.push(options.url.to_string());
            }
        }
        assert_eq!(sent, ["https://lineal.test/sent?q=hello", "https://lineal.test/sent?q=hello&via=button"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ticking_a_box_and_pressing_the_button() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut page = page(tx);
        page.paint(); // activating by keyboard clicks where the element is drawn
        for _ in 0..3 {
            page.focus_next(true);
        }
        said(); // (focus events are checked elsewhere)
        page.activate_focused(); // the checkbox
        assert_eq!(said(), ["box true"]);
        page.focus_next(true);
        said();
        page.activate_focused(); // the submit button
        assert_eq!(said(), ["submit q= by go"]);
        assert_eq!(navigations(&mut rx), 0);
    }
}
