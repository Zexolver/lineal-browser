//! The colour of a picture, for the square standing in for it.
//!
//! Pictures aren't drawn, but an avatar or a server's icon shown as a square in the picture's
//! own colour still tells people and places apart at a glance, as the picture would (see
//! `engine::image_placeholders`).

/// The most of a picture that is decoded (an avatar is far smaller).
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// Whether `bytes` are a picture (by how its formats start), whatever the address said. Lineal
/// doesn't draw pictures: Blitz is given none (it could decode some, as the `image` crate is
/// built for this module), only their colour is used.
pub fn is_picture(bytes: &[u8]) -> bool {
    let at = |i: usize, magic: &[u8]| bytes.get(i..i + magic.len()) == Some(magic);
    at(0, b"\x89PNG")
        || at(0, &[0xff, 0xd8, 0xff])
        || at(0, b"GIF8")
        || (at(0, b"RIFF") && at(8, b"WEBP"))
        || (at(4, b"ftyp") && (at(8, b"avif") || at(8, b"avis") || at(8, b"heic") || at(8, b"mif1")))
        || at(0, b"BM")
        || at(0, &[0, 0, 1, 0])
        || at(0, b"\xff\x0a")
        || at(0, b"\0\0\0\x0cJXL ")
}

/// The colours a picture shows most of, the most first (up to three), favouring colour over
/// grey a little (a face on a white background reads as the face's colour), from its encoded
/// bytes (PNG, JPEG, WebP or GIF). Empty if it isn't a picture.
pub fn colours_of(bytes: &[u8]) -> Vec<[u8; 3]> {
    colours(bytes).unwrap_or_default()
}

fn colours(bytes: &[u8]) -> Option<Vec<[u8; 3]>> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode().ok()?.thumbnail(24, 24).into_rgba8();
    Some(dominant(picture.pixels().map(|p| p.0)))
}

/// The colours most of `pixels` (RGBA) are near, the more colourful weighing more: the average
/// of the pixels near each, the most first, up to three. Transparent ones don't count.
fn dominant(pixels: impl Iterator<Item = [u8; 4]>) -> Vec<[u8; 3]> {
    // 8 levels per channel: 512 groups of near colours.
    let mut groups = vec![(0.0_f64, [0_u64; 3], 0_u64); 512];
    for [r, g, b, a] in pixels {
        if a < 128 {
            continue;
        }
        let (most, least) = (r.max(g).max(b), r.min(g).min(b));
        let saturation = if most == 0 { 0.0 } else { (most - least) as f64 / most as f64 };
        let group = &mut groups[(r as usize >> 5) << 6 | (g as usize >> 5) << 3 | b as usize >> 5];
        group.0 += 1.0 + 2.0 * saturation;
        for (sum, v) in group.1.iter_mut().zip([r, g, b]) {
            *sum += v as u64;
        }
        group.2 += 1;
    }
    let mut found: Vec<_> = groups.into_iter().filter(|g| g.2 > 0).collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.into_iter().take(3).map(|(_, sums, count)| sums.map(|s| (s / count) as u8)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let picture = image::RgbaImage::from_fn(width, height, |x, y| image::Rgba(pixel(x, y)));
        let mut out = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_picture_is_the_colour_it_shows_most() {
        // A red face on a white background, the face a third of it: red, by its colour.
        let face = png(30, 30, |x, _| if x < 10 { [200, 30, 40, 255] } else { [250, 250, 250, 255] });
        let found = colours_of(&face);
        let [r, g, b] = found[0];
        assert!(r > 150 && g < 80 && b < 80, "{r},{g},{b}");
        assert!(found[1][0] > 240, "then the background's white: {found:?}");
        // Mostly blue, the transparent corners not counting.
        let round = png(20, 20, |x, y| {
            if !(3..=16).contains(&x) && !(3..=16).contains(&y) { [0, 0, 0, 0] } else { [40, 90, 220, 255] }
        });
        let [r, g, b] = colours_of(&round)[0];
        assert!(r.abs_diff(40) <= 2 && g.abs_diff(90) <= 2 && b.abs_diff(220) <= 2, "{r},{g},{b}");
        assert!(is_picture(&face) && !is_picture(b"body { color: red }") && !is_picture(b""));
        // Not a picture at all.
        assert!(colours_of(b"<html>not found</html>").is_empty());
        assert!(colours_of(&[]).is_empty());
    }
}
