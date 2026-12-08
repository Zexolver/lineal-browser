//! "Identity" fonts: synthetic fonts that cover all of Unicode, generated in memory.
//!
//! A terminal draws the characters itself, so Lineal never needs glyph *shapes*. It needs just two
//! things from a font: which character a glyph stands for, and how many cells wide it is. Real
//! fonts are bad at both: a character no installed font covers comes back as "missing glyph", and
//! their widths don't fit the cell grid. So instead of depending on whatever fonts a machine has,
//! we build our own: one font per Unicode plane in which a glyph's number is the code point's low
//! 16 bits plus one, with an advance of exactly 0, 1 or 2 cells (from `unicode-width`) and no
//! outlines at all.
//! Text shaped with them maps back to characters without loss, on every system alike.

use std::sync::OnceLock;

use parley::fontique::Blob;
use unicode_width::UnicodeWidthChar;

/// (plane, highest low-16 code point value to cover). Planes 4-13 and 15-16 hold no characters
/// Lineal could show (unassigned or private use).
const PLANES: &[(u32, u32)] = &[
    (0, 0xFFFD),  // Basic Multilingual Plane
    (1, 0xFFFD),  // emoji, mathematical alphabets, historic scripts
    (2, 0xFFFD),  // CJK extensions
    (3, 0x3FFF),  // more CJK extensions
    (14, 0x0FFF), // tags and variation selectors
];

pub struct IdFont {
    pub plane: u32,
    pub family: String,
    pub blob: Blob<u8>,
}

static FONTS: OnceLock<Vec<IdFont>> = OnceLock::new();

/// The identity fonts, built on first use. `upem`, `narrow` (the advance of one cell in font
/// units), `ascent` and `descent` come from the bundled monospace font so both share one grid.
pub fn fonts(upem: u16, narrow: u16, ascent: i16, descent: i16) -> &'static [IdFont] {
    FONTS.get_or_init(|| {
        PLANES
            .iter()
            .map(|&(plane, last)| {
                let family = format!("Lineal Identity {plane}");
                let data = build(plane, last, &family, upem, narrow, ascent, descent);
                IdFont { plane, family, blob: Blob::new(std::sync::Arc::new(data)) }
            })
            .collect()
    })
}

/// If `blob_id` is one of our fonts, the character that glyph `gid` stands for.
pub fn char_for(blob_id: u64, gid: u32) -> Option<Option<char>> {
    let font = FONTS.get()?.iter().find(|f| f.blob.id() == blob_id)?;
    Some(gid.checked_sub(1).and_then(|low| char::from_u32(font.plane << 16 | low)))
}

/// Characters that never show: variation selectors, joiners, direction marks, soft hyphens,
/// controls, and emoji skin-tone modifiers (terminals disagree on whether those merge with the
/// emoji before them, so the plain emoji is the only thing that lines up everywhere).
pub fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c as u32,
            0xAD | 0x34F
                | 0x61C
                | 0x180B..=0x180F
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0x1F3FB..=0x1F3FF
                | 0xE0000..=0xE0FFF
        )
}

/// Cells a character takes: 0 (combining marks and invisible characters), 1 or 2.
pub fn cells(c: char) -> u16 {
    if invisible(c) { 0 } else { c.width().unwrap_or(0) as u16 }
}

fn build(plane: u32, last: u32, family: &str, upem: u16, narrow: u16, ascent: i16, descent: i16) -> Vec<u8> {
    let glyphs = last + 2; // glyph 0 is "missing", then one per code point 0..=last
    let wide = narrow.saturating_mul(2);

    // hmtx: one (advance, left side bearing) pair per glyph.
    let mut hmtx = Vec::with_capacity(glyphs as usize * 4);
    hmtx.extend_from_slice(&narrow.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    for low in 0..=last {
        let advance = match char::from_u32(plane << 16 | low).map(cells) {
            Some(2) => wide,
            Some(1) => narrow,
            _ => 0,
        };
        hmtx.extend_from_slice(&advance.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes());
    }

    // cmap: a single format-12 group mapping the whole plane in order.
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&[0, 0, 0, 1]); // version 0, one encoding record
    cmap.extend_from_slice(&[0, 3, 0, 10]); // Windows, full Unicode
    cmap.extend_from_slice(&12u32.to_be_bytes()); // subtable offset
    cmap.extend_from_slice(&[0, 12, 0, 0]); // format 12, reserved
    cmap.extend_from_slice(&28u32.to_be_bytes()); // subtable length
    cmap.extend_from_slice(&0u32.to_be_bytes()); // language
    cmap.extend_from_slice(&1u32.to_be_bytes()); // one group
    cmap.extend_from_slice(&(plane << 16).to_be_bytes());
    cmap.extend_from_slice(&(plane << 16 | last).to_be_bytes());
    cmap.extend_from_slice(&1u32.to_be_bytes()); // first glyph

    let mut head = Vec::new();
    head.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // version
    head.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // font revision
    head.extend_from_slice(&0u32.to_be_bytes()); // checksum adjustment (unchecked by parsers)
    head.extend_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magic
    head.extend_from_slice(&0u16.to_be_bytes()); // flags
    head.extend_from_slice(&upem.to_be_bytes());
    head.extend_from_slice(&[0; 16]); // created, modified
    for v in [0i16, descent, wide as i16, ascent] {
        head.extend_from_slice(&v.to_be_bytes()); // bounding box
    }
    head.extend_from_slice(&0u16.to_be_bytes()); // mac style: regular
    head.extend_from_slice(&8u16.to_be_bytes()); // smallest readable size
    head.extend_from_slice(&2i16.to_be_bytes()); // direction hint
    head.extend_from_slice(&0i16.to_be_bytes()); // loca format
    head.extend_from_slice(&0i16.to_be_bytes()); // glyph data format

    let mut hhea = Vec::new();
    hhea.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for v in [ascent, descent, 0] {
        hhea.extend_from_slice(&v.to_be_bytes()); // ascender, descender, line gap
    }
    hhea.extend_from_slice(&wide.to_be_bytes()); // max advance
    for v in [0i16, 0, wide as i16, 1, 0, 0, 0, 0, 0, 0, 0] {
        hhea.extend_from_slice(&v.to_be_bytes()); // bearings, extent, caret, reserved, format
    }
    hhea.extend_from_slice(&(glyphs as u16).to_be_bytes()); // number of hmtx pairs

    // maxp version 0.5: just the glyph count (there are no outlines to describe).
    let mut maxp = Vec::new();
    maxp.extend_from_slice(&0x0000_5000u32.to_be_bytes());
    maxp.extend_from_slice(&(glyphs as u16).to_be_bytes());

    let mut os2 = Vec::new();
    os2.extend_from_slice(&4u16.to_be_bytes()); // version
    os2.extend_from_slice(&(narrow as i16).to_be_bytes()); // average width
    os2.extend_from_slice(&400u16.to_be_bytes()); // weight: regular
    os2.extend_from_slice(&5u16.to_be_bytes()); // width: normal
    os2.extend_from_slice(&[0; 2 + 20 + 2]); // embedding, sub/superscript + strikeout, family class
    os2.extend_from_slice(&[0; 10]); // panose
    os2.extend_from_slice(&[0; 16]); // unicode ranges
    os2.extend_from_slice(b"LINL"); // vendor
    os2.extend_from_slice(&0x0040u16.to_be_bytes()); // selection: regular
    os2.extend_from_slice(&0u16.to_be_bytes()); // first char (clamped)
    os2.extend_from_slice(&0xFFFFu16.to_be_bytes()); // last char (clamped)
    for v in [ascent, descent, 0] {
        os2.extend_from_slice(&v.to_be_bytes()); // typographic ascender, descender, line gap
    }
    os2.extend_from_slice(&(ascent.unsigned_abs()).to_be_bytes()); // win ascent
    os2.extend_from_slice(&(descent.unsigned_abs()).to_be_bytes()); // win descent
    os2.extend_from_slice(&[0; 8]); // code page ranges
    for v in [(ascent as i32 * 7 / 10) as i16, (ascent as i32 * 9 / 10) as i16] {
        os2.extend_from_slice(&v.to_be_bytes()); // x-height, cap height
    }
    os2.extend_from_slice(&[0; 6]); // default char, break char, max context

    let mut post = Vec::new();
    post.extend_from_slice(&0x0003_0000u32.to_be_bytes()); // version 3: no glyph names
    post.extend_from_slice(&0u32.to_be_bytes()); // italic angle
    post.extend_from_slice(&(-(upem as i32) / 10).clamp(-32768, 0).to_be_bytes()[2..]); // underline position
    post.extend_from_slice(&((upem / 20) as i16).to_be_bytes()); // underline thickness
    post.extend_from_slice(&1u32.to_be_bytes()); // fixed pitch
    post.extend_from_slice(&[0; 16]);

    let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
    let names =
        [(1u16, utf16(family)), (2, utf16("Regular")), (4, utf16(family)), (6, utf16(&family.replace(' ', "")))];
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&(names.len() as u16).to_be_bytes());
    name.extend_from_slice(&(6 + 12 * names.len() as u16).to_be_bytes());
    let mut offset = 0u16;
    for (id, text) in &names {
        for v in [3u16, 1, 0x409, *id, text.len() as u16, offset] {
            name.extend_from_slice(&v.to_be_bytes());
        }
        offset += text.len() as u16;
    }
    for (_, text) in &names {
        name.extend_from_slice(text);
    }

    // The table directory wants tables in tag order.
    let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"OS/2", os2),
        (b"cmap", cmap),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"maxp", maxp),
        (b"name", name),
        (b"post", post),
    ];
    tables.sort_by_key(|(tag, _)| **tag);
    let count = tables.len() as u16;
    let power = 1u16 << (15 - count.leading_zeros() as u16);
    let mut font = Vec::new();
    font.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for v in [count, power * 16, power.trailing_zeros() as u16, count * 16 - power * 16] {
        font.extend_from_slice(&v.to_be_bytes());
    }
    let mut offset = 12 + 16 * tables.len();
    for (tag, data) in &tables {
        font.extend_from_slice(*tag);
        font.extend_from_slice(&checksum(data).to_be_bytes());
        font.extend_from_slice(&(offset as u32).to_be_bytes());
        font.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        font.extend_from_slice(data);
        font.resize(font.len().next_multiple_of(4), 0);
    }
    debug_assert_eq!(tables.iter().find(|(t, _)| *t == b"OS/2").map(|(_, d)| d.len()), Some(96));
    font
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::MetadataProvider;

    fn test_fonts() -> &'static [IdFont] {
        fonts(2048, 1233, 1901, -483)
    }

    #[test]
    fn every_plane_parses_and_maps_code_points_to_glyphs_and_back() {
        for f in test_fonts() {
            let font = skrifa::FontRef::new(f.blob.data()).unwrap_or_else(|e| panic!("plane {}: {e}", f.plane));
            let charmap = font.charmap();
            for low in [0x41u32, 0x3042, 0xF600, 0xFFFD, 0x1, 0x0FFF] {
                let cp = f.plane << 16 | low;
                let Some(c) = char::from_u32(cp) else { continue };
                let covered = PLANES.iter().any(|&(p, last)| p == f.plane && low <= last);
                match charmap.map(c) {
                    Some(gid) => {
                        assert!(covered, "U+{cp:X}");
                        assert_eq!(gid.to_u32(), low + 1);
                        assert_eq!(char_for(f.blob.id(), gid.to_u32()), Some(Some(c)));
                    }
                    None => assert!(!covered, "U+{cp:X} should be covered"),
                }
            }
            // Glyph 0 is "missing" and never a character.
            assert_eq!(char_for(f.blob.id(), 0), Some(None));
        }
        assert_eq!(char_for(u64::MAX, 5), None, "not one of ours");
    }

    #[test]
    fn advances_are_whole_cells() {
        let advance = |c: char| {
            let f = test_fonts().iter().find(|f| f.plane == c as u32 >> 16).unwrap();
            let font = skrifa::FontRef::new(f.blob.data()).unwrap();
            let gid = font.charmap().map(c).unwrap();
            font.glyph_metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default())
                .advance_width(gid)
                .unwrap()
        };
        assert_eq!(advance('a'), 1233.0);
        assert_eq!(advance('→'), 1233.0);
        assert_eq!(advance('日'), 2466.0);
        assert_eq!(advance('한'), 2466.0);
        assert_eq!(advance('👍'), 2466.0);
        assert_eq!(advance('𠀀'), 2466.0); // plane 2
        assert_eq!(advance('\u{301}'), 0.0); // combining acute accent
        assert_eq!(advance('\u{200d}'), 0.0); // zero-width joiner
        assert_eq!(advance('\u{fe0f}'), 0.0); // variation selector
        assert_eq!(advance('𝕏'), 1233.0); // plane 1, narrow
        assert_eq!(advance('\u{1f3fd}'), 0.0); // skin-tone modifier: dropped, so no width
        assert_eq!(advance('\u{947}'), 0.0); // Devanagari vowel sign (combining)
    }

    #[test]
    fn invisible_characters_and_combining_marks_are_told_apart() {
        for c in ['\u{fe0f}', '\u{200d}', '\u{200b}', '\u{ad}', '\u{1f3fb}', '\u{202e}', '\n'] {
            assert!(invisible(c) && cells(c) == 0, "U+{:X}", c as u32);
        }
        // Combining marks take no cell either, but they are shown (on the character before them).
        for c in ['\u{301}', '\u{947}', '\u{94d}', '\u{e31}'] {
            assert!(!invisible(c) && cells(c) == 0, "U+{:X}", c as u32);
        }
        assert!(!invisible('a') && !invisible('日') && !invisible('👍'));
    }

    #[test]
    fn family_names_are_readable() {
        for f in test_fonts() {
            let font = skrifa::FontRef::new(f.blob.data()).unwrap();
            let name = font
                .localized_strings(skrifa::string::StringId::FAMILY_NAME)
                .english_or_first()
                .map(|s| s.chars().collect::<String>());
            assert_eq!(name.as_deref(), Some(f.family.as_str()));
            assert_eq!(font.attributes().weight.value(), 400.0);
        }
    }
}
