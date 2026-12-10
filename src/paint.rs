//! Paints a Blitz document into a grid of terminal cells.
//!
//! Blitz's own painter (`blitz-paint`) drives this: it walks the laid-out page and issues 2D drawing
//! commands. We implement its `PaintScene` interface and split the commands three ways:
//!
//! * text runs become real terminal characters (glyph ids are mapped back to characters through the
//!   font's character map), in the CSS text color;
//! * thin horizontal/vertical lines (borders, underlines, text carets) become underlines or
//!   eighth-block line characters, because averaged into a cell they would just vanish;
//! * everything else (backgrounds, gradients, rounded boxes, shadows) is rasterized by `vello_cpu`
//!   into a small pixel canvas, which then gives each cell its colors, using half-block characters
//!   where the top and bottom of a cell differ.

use std::collections::HashMap;
use std::sync::Arc;

use anyrender::{Filter, Glyph, NormalizedCoord, Paint, PaintRef, PaintScene, RenderContext};
use anyrender_vello_cpu::VelloCpuScenePainter;
use blitz_dom::BaseDocument;
use kurbo::{Affine, Point, Rect, Shape, Stroke};
use peniko::{BlendMode, Fill, FontData, StyleRef};
use skrifa::MetadataProvider;

/// Size of one terminal cell in CSS pixels. Cells are about twice as tall as wide.
pub const CELL_W: f64 = 8.0;
pub const CELL_H: f64 = 16.0;

/// Lines thinner than this (in CSS px) are drawn as line characters instead of being rasterized.
const THIN: f64 = 3.0;

pub mod attr {
    pub const BOLD: u8 = 1;
    pub const ITALIC: u8 = 2;
    pub const UNDERLINE: u8 = 4;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub attrs: u8,
    /// What follows `ch` in the same cell, 0 = nothing: combining marks (accents, vowel signs)
    /// and the rest of an emoji sequence (joiners, skin tones, the emoji they join).
    pub marks: [u32; MARKS],
}

/// How many code points can follow a cell's character in it (a family emoji has six).
pub const MARKS: usize = 7;

impl Cell {
    /// What the terminal should print in this cell: the character plus its combining marks.
    pub fn symbol(&self) -> String {
        let mut s = String::from(self.ch);
        s.extend(self.marks.iter().filter(|&&m| m != 0).filter_map(|&m| char::from_u32(m)));
        s
    }

    /// Adds a mark (or the next part of an emoji sequence) if there is room.
    pub(crate) fn add_mark(&mut self, mark: char) {
        if let Some(slot) = self.marks.iter_mut().find(|m| **m == 0) {
            *slot = mark as u32;
        }
    }
}

impl Default for Cell {
    fn default() -> Self {
        Cell { ch: ' ', fg: [0, 0, 0], bg: [255, 255, 255], attrs: 0, marks: [0; MARKS] }
    }
}

pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    /// Which part of the page each row shows.
    pub map: RowMap,
}

impl Grid {
    /// An empty white page of this size (what is shown if painting failed).
    pub fn blank(cols: usize, rows: usize) -> Grid {
        let (map, _) = RowMap::new(&[], rows, rows as f64 * CELL_H);
        let cell = Cell { ch: ' ', fg: [0, 0, 0], bg: [255, 255, 255], attrs: 0, marks: [0; MARKS] };
        Grid { cols, rows, cells: vec![cell; cols * rows], map }
    }

    pub fn get(&self, col: usize, row: usize) -> &Cell {
        &self.cells[row * self.cols + col]
    }

    /// The text between two cells (in reading order, both included), one line per row; the
    /// blocks and lines that draw shapes count as blanks.
    pub fn text_between(&self, from: (usize, usize), to: (usize, usize)) -> String {
        let (from, to) = if (from.1, from.0) <= (to.1, to.0) { (from, to) } else { (to, from) };
        let mut lines = Vec::new();
        for row in from.1..=to.1.min(self.rows.saturating_sub(1)) {
            let (c0, c1) = (if row == from.1 { from.0 } else { 0 }, if row == to.1 { to.0 } else { self.cols - 1 });
            let mut line = String::new();
            let mut skip = false;
            for col in c0..=c1.min(self.cols - 1) {
                let cell = self.get(col, row);
                if std::mem::take(&mut skip) {
                    continue;
                }
                skip = crate::idfont::cells(cell.ch) == 2;
                let shape = matches!(cell.ch, '\u{2580}'..='\u{259f}' | '\u{2500}'..='\u{257f}');
                if shape { line.push(' ') } else { line += &cell.symbol() }
            }
            lines.push(line.trim_end().to_string());
        }
        lines.join("\n")
    }

    /// The visible text, one line per row (for `--dump`).
    pub fn text(&self) -> String {
        let mut s = String::new();
        for row in 0..self.rows {
            // A double-width character also owns the cell after it, which is not printed.
            let mut line = String::new();
            let mut skip = false;
            for col in 0..self.cols {
                let cell = self.get(col, row);
                if std::mem::take(&mut skip) {
                    continue;
                }
                skip = crate::idfont::cells(cell.ch) == 2;
                line += &cell.symbol();
            }
            let line = line.replace(['▀', '▔', '▁', '▏', '▕'], " ");
            s += line.trim_end();
            s.push('\n');
        }
        s.trim_end_matches('\n').to_string() + "\n"
    }
}

#[derive(Clone, Copy)]
struct Text {
    /// Glyph origin x (CSS px).
    x: f64,
    ch: char,
    rgb: [u8; 3],
    attrs: u8,
    /// Baseline position (CSS px).
    baseline: f64,
    /// Which run of glyphs it came in, in paint order: where two runs fall on the same cells, the
    /// later one (painted on top) wins.
    run: u32,
}

#[derive(Clone, Copy)]
struct Line {
    /// Start and end along the line, and its position across it (CSS px, viewport space).
    from: f64,
    to: f64,
    at: f64,
    rgb: [u8; 3],
    /// An edge of a box (a stroked rectangle): drawn with line-drawing characters that join up
    /// at corners and crossings, so tables and framed boxes come out as outlines.
    boxed: bool,
    /// The edge of a round shape: its corners are drawn rounded (╭ ╮ ╰ ╯).
    round: bool,
}

/// Per-font info: glyph id -> char, and whether the face is bold.
type FontInfo = (HashMap<u32, char>, bool);

struct TermScene<'a> {
    raster: VelloCpuScenePainter,
    cols: usize,
    height: f64,
    text: Vec<Text>,
    hlines: Vec<Line>,
    vlines: Vec<Line>,
    /// Runs of glyphs painted so far (see [`Text::run`]).
    runs: u32,
    clips: Vec<Rect>,
    /// The opacity of each layer pushed (multiplied through): what is painted in a layer at
    /// opacity 0 (a menu or dialog faded out) is not seen.
    alphas: Vec<f32>,
    fonts: &'a mut HashMap<(u64, u32), FontInfo>,
}

impl TermScene<'_> {
    fn alpha(&self) -> f32 {
        self.alphas.last().copied().unwrap_or(1.0)
    }

    fn clip(&self) -> Rect {
        self.clips.last().copied().unwrap_or(Rect::new(f64::MIN, f64::MIN, f64::MAX, f64::MAX))
    }

    /// Records thin solid lines; returns false if the shape should be rasterized instead.
    /// A small round shape (a status dot, the disc behind an icon or avatar) comes out of the
    /// half-block cells as a lumpy blob: it is drawn as one `●` in its colour instead.
    fn small_round(&mut self, transform: Affine, paint: &PaintRef<'_>, shape: &impl Shape) -> bool {
        let Paint::Solid(color) = paint else { return false };
        let c = transform.as_coeffs();
        let rgba = color.to_rgba8();
        if (rgba.a as f32) * self.alpha() < 100.0 || c[1] != 0.0 || c[2] != 0.0 {
            return false;
        }
        let rect = match (shape.as_rounded_rect(), shape.as_circle()) {
            (Some(rr), _) => {
                let r = rr.rect();
                let radii = rr.radii();
                let least = radii.top_left.min(radii.top_right).min(radii.bottom_left).min(radii.bottom_right);
                if least < r.width().min(r.height()) * 0.4 {
                    return false;
                }
                r
            }
            (None, Some(circle)) => circle.bounding_box(),
            // (Blitz gives rounded boxes as paths: one filling about a circle's share of its
            // bounds is round.)
            _ => {
                let (b, area) = (shape.bounding_box(), shape.area().abs());
                if !b.area().is_finite() || b.area() <= 0.0 || !(0.6..0.86).contains(&(area / b.area())) {
                    return false;
                }
                b
            }
        };
        let r = transform.transform_rect_bbox(rect);
        if r.width() < 3.0 || r.height() < 3.0 {
            return false;
        }
        if r.width() > CELL_W * 6.0 || r.height() > CELL_H * 3.0 {
            // A bigger disc (an icon's backdrop, a large avatar): its outline, rounded, rather
            // than a lumpy blob; a long round-ended bar or button is left as it is.
            let aspect = r.width() / r.height();
            if !(0.6..=1.7).contains(&aspect) || r.width() > CELL_W * 24.0 {
                return false;
            }
            let clip = self.clip();
            let rgb = [rgba.r, rgba.g, rgba.b];
            let (x0, x1, y0, y1) = (r.x0.max(clip.x0), r.x1.min(clip.x1), r.y0.max(clip.y0), r.y1.min(clip.y1));
            if x0 < x1 && y0 < y1 {
                for y in [r.y0 + 1.0, r.y1 - 1.0] {
                    self.hlines.push(Line { from: x0, to: x1, at: y, rgb, boxed: true, round: true });
                }
                for x in [r.x0 + 1.0, r.x1 - 1.0] {
                    self.vlines.push(Line { from: y0, to: y1, at: x, rgb, boxed: true, round: true });
                }
            }
            return true;
        }
        let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
        if !self.clip().contains(kurbo::Point::new(cx, cy)) {
            return true;
        }
        self.runs += 1;
        // Placed as a glyph whose body is at the shape's middle.
        let (x, baseline) = (cx - CELL_W / 2.0, cy + CELL_H / 3.0);
        self.text.push(Text { x, ch: '●', rgb: [rgba.r, rgba.g, rgba.b], attrs: 0, baseline, run: self.runs });
        true
    }

    /// An opaque box painted over text and lines hides them, as it does in a browser (a popup,
    /// a tooltip, a panel sliding over another): without this they showed through, jumbled with
    /// the box's own text.
    fn cover(&mut self, transform: Affine, paint: &PaintRef<'_>, shape: &impl Shape) {
        let Paint::Solid(color) = paint else { return };
        let c = transform.as_coeffs();
        if color.to_rgba8().a < 250 || self.alpha() < 0.98 || c[1] != 0.0 || c[2] != 0.0 {
            return;
        }
        // A box (Blitz gives rounded ones as paths): a shape that fills its bounding box.
        let rect = match (shape.as_rect(), shape.as_rounded_rect()) {
            (Some(r), _) => r,
            (None, Some(rr)) => rr.rect(),
            _ => {
                // (Not a frame with a hole, or a shape without bounds: shadows are drawn so.)
                let (b, area) = (shape.bounding_box(), shape.area().abs());
                if !b.area().is_finite() || !area.is_finite() || b.area() <= 0.0 || area < b.area() * 0.85 {
                    return;
                }
                b
            }
        };
        if !rect.area().is_finite() {
            return;
        }
        let r = transform.transform_rect_bbox(rect).intersect(self.clip());
        if r.width() < CELL_W || r.height() < CELL_H * 0.75 {
            return;
        }
        let inside = |x: f64, y: f64| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1;
        self.text.retain(|t| !inside(t.x + CELL_W / 2.0, t.baseline - CELL_H / 3.0));
        self.hlines.retain(|l| !(inside(l.from + 1.0, l.at) && inside(l.to - 1.0, l.at)));
        self.vlines.retain(|l| !(inside(l.at, l.from + 1.0) && inside(l.at, l.to - 1.0)));
    }

    /// A thin border around a box (how Blitz draws a uniform one: one stroked rectangle, maybe
    /// slightly rounded) becomes its four edges as box lines.
    fn box_outline(&mut self, transform: Affine, paint: &PaintRef<'_>, shape: &impl Shape) -> bool {
        let Paint::Solid(color) = paint else { return false };
        let c = color.to_rgba8();
        let c_ = transform.as_coeffs();
        if (c.a as f32) * self.alpha() < 40.0 || c_[1] != 0.0 || c_[2] != 0.0 {
            return false;
        }
        let rect = match (shape.as_rect(), shape.as_rounded_rect()) {
            (Some(r), _) => r,
            (None, Some(rr))
                if rr.radii().as_single_radius().is_some_and(|r| r <= 8.0) || rr.radii().top_left <= 8.0 =>
            {
                rr.rect()
            }
            _ => return false,
        };
        let r = transform.transform_rect_bbox(rect);
        // Too small to frame anything a terminal can show (a checkbox, a dot).
        if r.width() < CELL_W * 2.0 || r.height() < CELL_H * 0.9 {
            return false;
        }
        let clip = self.clip();
        let rgb = [c.r, c.g, c.b];
        let (x0, x1) = (r.x0.max(clip.x0), r.x1.min(clip.x1));
        let (y0, y1) = (r.y0.max(clip.y0), r.y1.min(clip.y1));
        if x0 >= x1 || y0 >= y1 {
            return true;
        }
        for y in [r.y0, r.y1] {
            if y >= clip.y0 && y <= clip.y1 {
                self.hlines.push(Line { from: x0, to: x1, at: y, rgb, boxed: true, round: false });
            }
        }
        for x in [r.x0, r.x1] {
            if x >= clip.x0 && x <= clip.x1 {
                self.vlines.push(Line { from: y0, to: y1, at: x, rgb, boxed: true, round: false });
            }
        }
        true
    }

    fn thin_line(&mut self, transform: Affine, paint: &PaintRef<'_>, shape: &impl Shape, stroke_w: f64) -> bool {
        let Paint::Solid(color) = paint else { return false };
        let c = color.to_rgba8();
        if (c.a as f32) * self.alpha() < 40.0 {
            return true; // nearly invisible: drop it
        }
        // Only axis-aligned shapes keep their shape under a bounding box.
        if transform.as_coeffs()[1] != 0.0 || transform.as_coeffs()[2] != 0.0 {
            return false;
        }
        let b = transform.transform_rect_bbox(shape.bounding_box().inflate(stroke_w / 2.0, stroke_w / 2.0));
        let b = b.intersect(self.clip());
        if b.is_zero_area() {
            return true;
        }
        let rgb = [c.r, c.g, c.b];
        if b.height() <= THIN && b.width() >= CELL_W * 0.75 {
            self.hlines.push(Line { from: b.x0, to: b.x1, at: (b.y0 + b.y1) / 2.0, rgb, boxed: false, round: false });
            true
        } else if b.width() <= THIN && b.height() >= CELL_H * 0.4 {
            self.vlines.push(Line { from: b.y0, to: b.y1, at: (b.x0 + b.x1) / 2.0, rgb, boxed: false, round: false });
            true
        } else {
            false
        }
    }
}

impl RenderContext for TermScene<'_> {}

impl PaintScene for TermScene<'_> {
    fn reset(&mut self) {
        self.raster.reset();
        self.text.clear();
        self.hlines.clear();
        self.vlines.clear();
        self.clips.clear();
        self.alphas.clear();
    }

    fn push_layer(
        &mut self,
        blend: impl Into<BlendMode>,
        alpha: f32,
        transform: Affine,
        clip: &impl Shape,
        filter: Option<Arc<Filter>>,
        backdrop_filter: Option<Arc<Filter>>,
    ) {
        let r = transform.transform_rect_bbox(clip.bounding_box()).intersect(self.clip());
        self.clips.push(r);
        self.alphas.push(self.alpha() * alpha);
        self.raster.push_layer(blend, alpha, transform, clip, filter, backdrop_filter);
    }

    fn push_clip_layer(&mut self, transform: Affine, clip: &impl Shape) {
        let r = transform.transform_rect_bbox(clip.bounding_box()).intersect(self.clip());
        self.clips.push(r);
        self.alphas.push(self.alpha());
        self.raster.push_clip_layer(transform, clip);
    }

    fn pop_layer(&mut self) {
        self.clips.pop();
        self.alphas.pop();
        self.raster.pop_layer();
    }

    fn stroke<'b>(
        &mut self,
        style: &Stroke,
        transform: Affine,
        brush: impl Into<PaintRef<'b>>,
        brush_transform: Option<Affine>,
        shape: &impl Shape,
    ) {
        let brush = brush.into();
        if style.width <= THIN && self.box_outline(transform, &brush, shape) {
            return;
        }
        if style.width <= THIN && self.thin_line(transform, &brush, shape, style.width) {
            return;
        }
        self.raster.stroke(style, transform, brush, brush_transform, shape);
    }

    fn fill<'b>(
        &mut self,
        style: Fill,
        transform: Affine,
        brush: impl Into<PaintRef<'b>>,
        brush_transform: Option<Affine>,
        shape: &impl Shape,
    ) {
        let brush = brush.into();
        if self.thin_line(transform, &brush, shape, 0.0) {
            return;
        }
        if self.small_round(transform, &brush, shape) {
            return;
        }
        if matches!(style, Fill::NonZero) {
            self.cover(transform, &brush, shape);
        }
        self.raster.fill(style, transform, brush, brush_transform, shape);
    }

    fn draw_glyphs<'b, 's: 'b>(
        &'s mut self,
        font: &'b FontData,
        _font_size: f32,
        _hint: bool,
        _normalized_coords: &'b [NormalizedCoord],
        embolden: kurbo::Vec2,
        _style: impl Into<StyleRef<'b>>,
        brush: impl Into<PaintRef<'b>>,
        brush_alpha: f32,
        transform: Affine,
        glyph_transform: Option<Affine>,
        glyphs: impl Iterator<Item = Glyph> + Clone,
    ) {
        let rgb = match brush.into() {
            Paint::Solid(c) => {
                let c = c.to_rgba8();
                if c.a < 30 || brush_alpha * self.alpha() < 0.1 {
                    return; // invisible text
                }
                [c.r, c.g, c.b]
            }
            _ => [0, 0, 0],
        };
        self.runs += 1;
        let clip = self.clip();
        let blob = font.data.id();
        let (map, bold) = self.fonts.entry((blob, font.index)).or_insert_with(|| font_info(font));
        let mut attrs = 0;
        if *bold || embolden.x > 0.0 {
            attrs |= attr::BOLD;
        }
        // Synthesized italics come as a skew.
        if glyph_transform.is_some_and(|t| t.as_coeffs()[2] != 0.0) {
            attrs |= attr::ITALIC;
        }
        for g in glyphs {
            let p = transform * Point::new(g.x as f64, g.y as f64);
            // Test the middle of the glyph, not its origin: text often starts exactly on a clip edge.
            if !clip.contains(Point::new(p.x + CELL_W / 2.0, p.y - CELL_H / 3.0)) {
                continue;
            }
            // `p` is the glyph origin on the baseline.
            if p.x < -CELL_W / 2.0 || p.x >= self.cols as f64 * CELL_W || p.y < 0.0 || p.y > self.height + CELL_H {
                continue;
            }
            // Our identity fonts encode the character in the glyph number; real fonts need the map.
            let ch = match crate::idfont::char_for(blob, g.id) {
                Some(c) => c,
                None => map.get(&g.id).copied(),
            }
            .unwrap_or('\u{fffd}');
            self.text.push(Text { x: p.x, ch, rgb, attrs, baseline: p.y, run: self.runs });
        }
    }

    fn draw_box_shadow(&mut self, _transform: Affine, _rect: Rect, _brush: peniko::Color, _radius: f64, _std_dev: f64) {
        // Soft shadows are invisible at terminal resolution (and the CPU rasterizer paints
        // them as solid blocks), so they're skipped.
    }
}

fn font_info(font: &FontData) -> FontInfo {
    let mut map = HashMap::new();
    let mut bold = false;
    if crate::idfont::char_for(font.data.id(), 0).is_some() {
        return (map, bold); // identity font: no table needed
    }
    if let Ok(f) = skrifa::FontRef::from_index(font.data.data(), font.index) {
        for (cp, gid) in f.charmap().mappings() {
            if let Some(c) = char::from_u32(cp) {
                map.entry(gid.to_u32()).or_insert(c);
            }
        }
        bold = f.attributes().weight.value() >= 600.0;
    }
    (map, bold)
}

/// Caches what we learn about fonts between frames.
#[derive(Default)]
pub struct Painter {
    fonts: HashMap<(u64, u32), FontInfo>,
}

impl Painter {
    /// Paints the document's current viewport into a `cols` x `rows` grid.
    pub fn paint(&mut self, doc: &mut BaseDocument, cols: usize, rows: usize) -> Grid {
        // Paint more than a screenful of page: dropping the thin gaps between lines of text
        // (see `RowMap`) usually makes the page shorter than its pixel height.
        let w = (cols as f64 * CELL_W) as u32;
        let h = ((rows as f64 * CELL_H * 1.5) as u32).clamp(1, 32000);
        let mut scene = TermScene {
            raster: VelloCpuScenePainter::new(w.max(1) as u16, h as u16),
            cols,
            height: h as f64,
            text: Vec::new(),
            hlines: Vec::new(),
            vlines: Vec::new(),
            runs: 0,
            clips: Vec::new(),
            alphas: Vec::new(),
            fonts: &mut self.fonts,
        };
        // Browsers paint a white canvas under the page.
        scene.raster.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, w as f64, h as f64),
        );
        blitz_paint::paint_scene(&mut scene, doc, 1.0, w, h, 0, 0);
        let text = std::mem::take(&mut scene.text);
        let (hlines, vlines) = (std::mem::take(&mut scene.hlines), std::mem::take(&mut scene.vlines));
        let pixmap = scene.raster.finish();
        let canvas = Canvas { pixels: pixmap.data(), width: w as usize, height: h as usize };
        compose(cols, rows, &canvas, text, &hlines, &vlines)
    }
}

/// Maps terminal rows to vertical ranges of the page (CSS px, from the top of the viewport).
///
/// Web pages put text lines at arbitrary pixel offsets (a 16px line, then a 5px gap…), which a
/// uniform 16px-per-row grid turns into randomly appearing blank rows. Instead every line of text
/// gets exactly one row, and the space between lines gets as many rows as it is tall, rounded,
/// so thin gaps disappear while real spacing, boxes and pictures keep their size.
#[derive(Clone, Debug, Default)]
pub struct RowMap {
    /// Source pixel range of each row.
    pub ranges: Vec<(f64, f64)>,
}

impl RowMap {
    /// Builds the map from the baselines of the text on screen.
    fn new(baselines: &[f64], rows: usize, height: f64) -> (RowMap, Vec<(f64, f64, usize)>) {
        // Group baselines into lines; sub/superscripts and table cells a few px off share a row.
        let mut lines: Vec<(f64, f64)> = Vec::new(); // (first baseline, last baseline)
        for &b in baselines {
            match lines.last_mut() {
                Some(l) if b - l.0 < CELL_H / 2.0 => l.1 = b,
                _ => lines.push((b, b)),
            }
        }
        let mut ranges = Vec::with_capacity(rows);
        let mut line_rows = Vec::with_capacity(lines.len()); // (first baseline, last baseline, row)
        let mut y = 0.0;
        let gap_rows = |ranges: &mut Vec<(f64, f64)>, from: f64, to: f64| {
            let n = ((to - from) / CELL_H + 0.35).floor().max(0.0) as usize;
            for i in 0..n {
                let step = (to - from) / n as f64;
                ranges.push((from + step * i as f64, from + step * (i + 1) as f64));
            }
        };
        for (first, last) in lines {
            if ranges.len() >= rows {
                break;
            }
            let (top, bottom) = ((first - 12.0).max(y), (last + 4.0).max(y + 1.0));
            if top > y {
                gap_rows(&mut ranges, y, top);
            }
            if ranges.len() >= rows {
                break;
            }
            line_rows.push((first, last, ranges.len()));
            ranges.push((top, bottom));
            y = bottom;
        }
        while ranges.len() < rows && y < height {
            let to = (y + CELL_H).min(height);
            ranges.push((y, to));
            y = to;
        }
        ranges.truncate(rows);
        (RowMap { ranges }, line_rows)
    }

    /// Where a page y (px) lands: (row, fraction within the row). Points in dropped gaps snap
    /// to the edge of the nearest row.
    pub fn locate(&self, y: f64) -> Option<(usize, f64)> {
        let i = self.ranges.partition_point(|r| r.1 <= y);
        let (y0, y1) = *self.ranges.get(i)?;
        if y >= y0 {
            return Some((i, (y - y0) / (y1 - y0).max(1e-6)));
        }
        // In a gap before row i.
        match i.checked_sub(1) {
            Some(prev) if y - self.ranges[prev].1 < y0 - y => Some((prev, 0.99)),
            _ => Some((i, 0.0)),
        }
    }

    /// The page y (px) in the middle of a row, for mouse hit testing.
    pub fn center(&self, row: usize) -> Option<f64> {
        self.ranges.get(row).map(|r| (r.0 + r.1) / 2.0)
    }

    /// How far down the page the last row reaches (px).
    pub fn end(&self) -> f64 {
        self.ranges.last().map_or(0.0, |r| r.1)
    }
}

struct Canvas<'a> {
    pixels: &'a [peniko::color::PremulRgba8],
    width: usize,
    height: usize,
}

impl Canvas<'_> {
    /// Average color of a pixel rectangle (clamped to the canvas).
    /// The colour of an area as a cell shows it: [`Canvas::avg`] in smooth mode, otherwise the
    /// colour covering most of it, so a shape's soft edge or a sliver of it doesn't leave a faint
    /// cell beside the solid ones.
    fn sample(&self, x0: usize, y0: f64, x1: usize, y1: f64) -> [u8; 3] {
        if SMOOTH.load(std::sync::atomic::Ordering::Relaxed) {
            self.avg(x0, y0, x1, y1)
        } else {
            self.dominant(x0, y0, x1, y1)
        }
    }

    fn dominant(&self, x0: usize, y0: f64, x1: usize, y1: f64) -> [u8; 3] {
        let y0 = (y0.max(0.0) as usize).min(self.height.saturating_sub(1));
        let y1 = (y1.ceil().max(0.0) as usize).clamp(y0 + 1, self.height.max(1));
        let over_white = |p: &peniko::color::PremulRgba8| {
            let white = 255 - p.a as u16;
            [(p.r as u16 + white) as u8, (p.g as u16 + white) as u8, (p.b as u16 + white) as u8]
        };
        let rows = || (y0..y1).flat_map(|y| &self.pixels[y * self.width + x0..y * self.width + x1]);
        // Most of a page is flat colour: one colour all over needs no counting.
        let Some(first) = rows().next() else { return [255; 3] };
        if rows().all(|p| p == first) {
            return over_white(first);
        }
        // (A few colours at most in a cell's half: counted on the stack.)
        const ROOM: usize = 16;
        let mut counts = [([0u8; 3], 0u32); ROOM];
        let mut used = 0;
        for p in rows() {
            let c = over_white(p);
            match counts[..used].iter_mut().find(|(k, _)| *k == c) {
                Some((_, n)) => *n += 1,
                None if used < ROOM => {
                    counts[used] = (c, 1);
                    used += 1;
                }
                None => {}
            }
        }
        counts[..used].iter().max_by_key(|(_, n)| *n).map_or([255; 3], |(c, _)| *c)
    }

    fn avg(&self, x0: usize, y0: f64, x1: usize, y1: f64) -> [u8; 3] {
        let y0 = (y0.max(0.0) as usize).min(self.height.saturating_sub(1));
        let y1 = (y1.ceil().max(0.0) as usize).clamp(y0 + 1, self.height.max(1));
        let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
        for y in y0..y1 {
            for p in &self.pixels[y * self.width + x0..y * self.width + x1] {
                // Premultiplied: composite over white, so anything left transparent shows as paper.
                let white = 255 - p.a as u32;
                r += p.r as u32 + white;
                g += p.g as u32 + white;
                b += p.b as u32 + white;
                n += 1;
            }
        }
        let n = n.max(1);
        [(r / n) as u8, (g / n) as u8, (b / n) as u8]
    }
}

/// `--smooth`: cells show the average colour of what they cover (soft edges come out faint)
/// rather than the colour covering most of it.
pub static SMOOTH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn compose(cols: usize, rows: usize, canvas: &Canvas, mut text: Vec<Text>, hlines: &[Line], vlines: &[Line]) -> Grid {
    text.sort_by(|a, b| a.baseline.total_cmp(&b.baseline));
    let baselines: Vec<f64> = text.iter().map(|t| t.baseline).collect();
    let (map, line_rows) = RowMap::new(&baselines, rows, canvas.height as f64);
    let rows = map.ranges.len().max(1);

    let mut cells = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        let (y0, y1) = map.ranges.get(row).copied().unwrap_or((canvas.height as f64, canvas.height as f64 + CELL_H));
        let ym = (y0 + y1) / 2.0;
        for col in 0..cols {
            let (x0, x1) = ((col as f64 * CELL_W) as usize, ((col + 1) as f64 * CELL_W) as usize);
            let (top, bottom) = (canvas.sample(x0, y0, x1, ym), canvas.sample(x0, ym, x1, y1));
            cells.push(if distance(top, bottom) < 24 {
                Cell { ch: ' ', fg: top, bg: canvas.sample(x0, y0, x1, y1), attrs: 0, marks: [0; MARKS] }
            } else {
                Cell { ch: '▀', fg: top, bg: bottom, attrs: 0, marks: [0; MARKS] }
            });
        }
    }
    // Text goes on its line's row, over the background right behind the glyph's body.
    let mut placed: Vec<(usize, f64, &Text)> = Vec::with_capacity(text.len());
    let mut line = 0;
    for t in &text {
        while line < line_rows.len() && t.baseline > line_rows[line].1 {
            line += 1;
        }
        let Some(&(_, _, row)) = line_rows.get(line) else { break };
        placed.push((row, t.x, t));
    }
    // Left to right along each row, never putting a glyph on the columns of the one before it:
    // proportional fonts (form fields) and sub-pixel drift would otherwise overwrite.
    placed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    // The last glyph placed of each run (row, col, width in cells), and the run each cell's
    // glyph came from.
    let mut last_of: HashMap<u32, (usize, usize, usize)> = HashMap::new();
    let mut owner: Vec<u32> = vec![u32::MAX; cols * rows];
    // Whether each run's last glyph was a joiner (the next one joins it).
    let mut joined: HashMap<u32, bool> = HashMap::new();
    for (i, &(row, x, t)) in placed.iter().enumerate() {
        let last = last_of.get(&t.run).copied();
        // The parts of an emoji sequence after its first (a joiner and what it joins, a variation
        // selector, a skin tone, a keycap, a flag's tags) go in the first's cell, so the terminal
        // gets the whole sequence to draw as one emoji.
        let joins =
            |c: char| matches!(c as u32, 0x200D | 0xFE0E | 0xFE0F | 0x20E3 | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F);
        if (joins(t.ch) || joined.get(&t.run).is_some_and(|&j| j))
            && let Some((r, c, _)) = last
            && r == row
            && cells[r * cols + c].ch != ' '
        {
            cells[r * cols + c].add_mark(t.ch);
            joined.insert(t.run, t.ch == '\u{200d}');
            continue;
        }
        joined.insert(t.run, false);
        // Invisible characters take no cell. The shaper leaves a zero-width space glyph in their
        // place, which shows up here as a space sharing its position with the next glyph.
        let shares_x = placed.get(i + 1).is_some_and(|&(r, nx, _)| r == row && (nx - x).abs() < 0.5);
        if crate::idfont::invisible(t.ch) || (t.ch == ' ' && shares_x) {
            continue;
        }
        let width = crate::idfont::cells(t.ch) as usize;
        if width == 0 {
            // A combining mark belongs to the character before it.
            if let Some((r, c, _)) = last
                && r == row
                && cells[r * cols + c].ch != ' '
            {
                cells[r * cols + c].add_mark(t.ch);
            }
            continue;
        }
        // The small bias keeps glyphs sitting a hair before a half cell on the same side.
        let mut col = (x / CELL_W + 0.1).round().max(0.0) as usize;
        if let Some((r, c, w)) = last
            && r == row
            && col < c + w
        {
            col = c + w;
        }
        if col >= cols {
            continue;
        }
        last_of.insert(t.run, (row, col, width));
        if t.ch == ' ' {
            continue;
        }
        // Another run's glyph already here: the one painted later is on top.
        let here = row * cols + col;
        if owner[here] != u32::MAX && owner[here] != t.run && owner[here] > t.run {
            continue;
        }
        owner[here] = t.run;
        if width == 2 && col + 1 < cols {
            owner[here + 1] = t.run;
        }
        let (x0, x1) = ((col as f64 * CELL_W) as usize, ((col + 1) as f64 * CELL_W) as usize);
        let qx = (x1 - x0) / 4;
        let bg = canvas.sample(x0 + qx, t.baseline - 9.0, x1 - qx, t.baseline - 1.0);
        cells[row * cols + col] = Cell { ch: t.ch, fg: t.rgb, bg, attrs: t.attrs, marks: [0; MARKS] };
    }
    let mut grid = Grid { cols, rows, cells, map };
    draw_lines(&mut grid, hlines, vlines);
    grid
}

fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
    a.iter().zip(&b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs()).sum()
}

fn is_text(c: &Cell) -> bool {
    !matches!(c.ch, ' ' | '▀' | '▔' | '▁' | '▏' | '▕' | '─' | '│') && !is_box_char(c.ch)
}

fn is_box_char(c: char) -> bool {
    matches!(c, '┌' | '┐' | '└' | '┘' | '├' | '┤' | '┬' | '┴' | '┼' | '╭' | '╮' | '╰' | '╯')
}

/// The edges of boxes, as line-drawing characters that meet in corners and crossings: each
/// line marks the cells it runs through, then each cell takes the character joining the
/// neighbours its lines lead to. Never over text.
fn draw_box_lines(grid: &mut Grid, hlines: &[Line], vlines: &[Line]) {
    let (cols, rows) = (grid.cols, grid.rows);
    // For each cell: a line running across it, or down it (with that line's colour).
    let mut across: Vec<Option<[u8; 3]>> = vec![None; cols * rows];
    let mut down: Vec<Option<[u8; 3]>> = vec![None; cols * rows];
    // Cells on the outline of a round shape (their corners are drawn rounded).
    let mut rounded = vec![false; cols * rows];
    let col_of = |x: f64| (x / CELL_W).floor();
    for l in hlines.iter().filter(|l| l.boxed) {
        let Some((row, _)) = grid.map.locate(l.at) else { continue };
        let (c0, c1) = (col_of(l.from).max(0.0) as usize, (col_of(l.to - 0.01).max(0.0) as usize).min(cols - 1));
        // An edge that lands on a row of text (no room for a row of its own) would run through
        // the gaps between the words: it is left out.
        if (c0..=c1).any(|c| is_text(grid.get(c, row))) {
            continue;
        }
        for c in c0..=c1 {
            across[row * cols + c] = Some(l.rgb);
            rounded[row * cols + c] |= l.round;
        }
    }
    for l in vlines.iter().filter(|l| l.boxed) {
        let col = col_of(l.at - 0.01);
        if col < 0.0 || col as usize >= cols {
            continue;
        }
        let col = col as usize;
        let (Some((r0, _)), Some((r1, _))) = (grid.map.locate(l.from), grid.map.locate(l.to)) else { continue };
        for r in r0..=r1.min(rows - 1) {
            down[r * cols + col] = Some(l.rgb);
            rounded[r * cols + col] |= l.round;
        }
    }
    for row in 0..rows {
        for col in 0..cols {
            let i = row * cols + col;
            let (h, v) = (across[i], down[i]);
            let Some(rgb) = h.or(v) else { continue };
            if is_text(&grid.cells[i]) {
                continue;
            }
            let left = h.is_some() && col > 0 && across[i - 1].is_some();
            let right = h.is_some() && col + 1 < cols && across[i + 1].is_some();
            let up = v.is_some() && row > 0 && down[i - cols].is_some();
            let below = v.is_some() && row + 1 < rows && down[i + cols].is_some();
            let ch = match (up, below, left, right) {
                (true, true, true, true) => '┼',
                (true, true, true, false) => '┤',
                (true, true, false, true) => '├',
                (false, true, true, true) => '┬',
                (true, false, true, true) => '┴',
                (false, true, false, true) => '┌',
                (false, true, true, false) => '┐',
                (true, false, false, true) => '└',
                (true, false, true, false) => '┘',
                (_, _, true, _) | (_, _, _, true) => '─',
                (true, _, _, _) | (_, true, _, _) => '│',
                // A lone cell: a line too short to show which way it runs.
                _ => {
                    if h.is_some() {
                        '─'
                    } else {
                        '│'
                    }
                }
            };
            let ch = match (ch, rounded[i]) {
                ('┌', true) => '╭',
                ('┐', true) => '╮',
                ('└', true) => '╰',
                ('┘', true) => '╯',
                (ch, _) => ch,
            };
            let cell = &mut grid.cells[i];
            cell.ch = ch;
            cell.fg = rgb;
        }
    }
}

fn draw_lines(grid: &mut Grid, hlines: &[Line], vlines: &[Line]) {
    draw_box_lines(grid, hlines, vlines);
    for l in hlines.iter().filter(|l| !l.boxed) {
        let Some((row, frac)) = grid.map.locate(l.at) else { continue };
        let c0 = (l.from / CELL_W).round().max(0.0) as usize;
        let c1 = ((l.to / CELL_W).round() as usize).min(grid.cols);
        if c0 >= c1 {
            continue;
        }
        // A line in the lower half of a row that has text over it is an underline. Any other line
        // through a row of text (a box edge that lands there) would just chop up the gaps between
        // words, so it's left out.
        let text_fg = (c0..c1).map(|c| grid.get(c, row)).find(|c| is_text(c)).map(|c| c.fg);
        // Real underlines are drawn in the text color (`currentColor`); anything else under text
        // is a background sliver or box edge.
        let underline = frac > 0.5 && text_fg.is_some_and(|fg| distance(fg, l.rgb) < 90);
        if text_fg.is_some() && !underline {
            continue;
        }
        for c in c0..c1 {
            let cell = &mut grid.cells[row * grid.cols + c];
            if underline {
                cell.attrs |= attr::UNDERLINE;
            } else if !is_text(cell) && distance(cell.bg, l.rgb) > 40 {
                cell.ch = if frac < 0.3 {
                    '▔'
                } else if frac > 0.7 {
                    '▁'
                } else {
                    '─'
                };
                cell.fg = l.rgb;
            }
        }
    }
    for l in vlines.iter().filter(|l| !l.boxed) {
        let col = (l.at / CELL_W).floor();
        if col < 0.0 || col as usize >= grid.cols {
            continue;
        }
        let col = col as usize;
        let frac = l.at / CELL_W - col as f64;
        let (Some((r0, _)), Some((r1, _))) = (grid.map.locate(l.from + 1.0), grid.map.locate(l.to - 1.0)) else {
            continue;
        };
        for r in r0..=r1.max(r0).min(grid.rows - 1) {
            let cell = &mut grid.cells[r * grid.cols + col];
            if !is_text(cell) && !matches!(cell.ch, '▔' | '▁' | '─') && distance(cell.bg, l.rgb) > 40 {
                cell.ch = if frac < 0.35 {
                    '▏'
                } else if frac > 0.65 {
                    '▕'
                } else {
                    '│'
                };
                cell.fg = l.rgb;
            }
        }
    }
}
