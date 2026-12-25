//! What a picture file holds besides one plain picture, for whoever makes a file of another format of it and must know what would
//! be lost; and its Exif block for a copy whose pixels are turned.

use craft_tiff::{ParseOptions, Tiff, tags};

use crate::exif::Tiff as Block;
use crate::{Format, sniff};

/// What a file holds besides its picture ([`extras`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extras {
    /// More pictures: the pages of a TIFF, the frames of an animation.
    pub pictures: bool,
    /// The layers of a TIFF saved with them.
    pub layers: bool,
    /// An HDR rendition as a gain map, whether or not [`crate::gainmap::read`] can use it.
    pub gain_map: bool,
    /// A depth map ([`crate::depth::depth`]).
    pub depth: bool,
    /// The clip of a motion photo, in the file itself.
    pub motion: bool,
}

/// `Photoshop's ImageSourceData`: a TIFF's layers.
const LAYERS_TAG: u16 = 37724;

/// Look `bytes` (a picture file of any format [`sniff`] knows) over for what isn't its picture. No pixels are decoded.
pub fn extras(bytes: &[u8]) -> Extras {
    let mut e = Extras::default();
    let Some(format) = sniff(bytes) else { return e };
    match format {
        Format::Tiff => {
            let opts = ParseOptions { max_ifds: 64, ..Default::default() };
            if let Ok(tiff) = Tiff::parse_with(bytes, &opts) {
                // (a reduced copy of the page, a preview, is no page)
                let pages = tiff.ifds.iter().filter(|i| i.u32(tags::NEW_SUBFILE_TYPE).unwrap_or(0) & 1 == 0);
                e.pictures = pages.count() > 1;
                e.layers = tiff.ifds.iter().any(|i| i.contains(LAYERS_TAG));
            }
        }
        // (`acTL` comes before the picture's data, `ANIM` right after the header chunk)
        Format::Png => e.pictures = before(bytes, b"IDAT").is_some_and(|head| holds(head, b"acTL")),
        Format::WebP => e.pictures = holds(bytes.get(..64).unwrap_or(bytes), b"ANIM"),
        Format::Avif => e.pictures = bytes.get(8..12) == Some(b"avis"),
        Format::Heif => e.pictures = matches!(bytes.get(8..12), Some(b"hevc" | b"hevx" | b"msf1")),
        _ => {}
    }
    if matches!(format, Format::Jpeg | Format::Heif | Format::Avif) {
        e.gain_map =
            holds(bytes, b"hdrgainmap") || holds(bytes, b"hdrgm:Version") || holds(bytes, b"urn:iso:std:iso:ts:21496") || holds(bytes, b"tmap");
        e.motion = [&b"MotionPhoto=\"1\""[..], b"MicroVideo=\"1\"", b"MotionPhoto_Data", b"mpvd"].iter().any(|mark| holds(bytes, mark));
        e.depth = holds(bytes, b"apdi:") && crate::depth::depth(bytes).is_some();
    }
    // (a `tmap` of three letters more can lie in any data: only a gain map that is there counts)
    if e.gain_map && !holds(bytes, b"hdrgainmap") && crate::gainmap::read(bytes).is_none() {
        e.gain_map = holds(bytes, b"hdrgm:Version");
    }
    e
}

fn holds(bytes: &[u8], what: &[u8]) -> bool {
    before(bytes, what).is_some()
}

/// The part of `bytes` before the first `what`.
fn before<'a>(bytes: &'a [u8], what: &[u8]) -> Option<&'a [u8]> {
    let first = *what.first()?;
    let mut from = 0;
    while let Some(at) = bytes.get(from..)?.iter().position(|b| *b == first) {
        let at = from + at;
        if bytes.get(at..)?.starts_with(what) {
            return bytes.get(..at);
        }
        from = at + 1;
    }
    None
}

/// `exif` (a TIFF-structured Exif block) saying its picture is stored as orientation `to`, 1 to 8; the rest stays as it is, where it is.
/// When the picture's sides change places (`turned`), the size the Exif gives is turned too, and its thumbnail, which still lies
/// the way the picture did, is taken out. A block that can't be read, or without an orientation, comes back as it is.
pub fn exif_with_orientation(exif: &[u8], to: u16, turned: bool) -> Vec<u8> {
    let mut out = exif.to_vec();
    if let Some(edits) = orientation_edits(exif, to, turned) {
        for (at, bytes) in edits {
            if let Some(place) = out.get_mut(at..at + bytes.len()) {
                place.copy_from_slice(&bytes);
            }
        }
    }
    out
}

fn orientation_edits(exif: &[u8], to: u16, turned: bool) -> Option<Vec<(usize, Vec<u8>)>> {
    let block = Block::new(exif)?;
    let big = exif.starts_with(b"MM");
    let short = |v: u16| if big { v.to_be_bytes() } else { v.to_le_bytes() }.to_vec();
    let mut edits = Vec::new();
    let first = block.first_ifd()?;
    let (entries, next) = block.ifd(first)?;
    if let Some(e) = entries.iter().find(|e| e.tag == tags::ORIENTATION && e.typ == 3) {
        edits.push((e.value_pos, short(to)));
    }
    if turned {
        if next != 0 {
            edits.push((first.checked_add(2 + entries.len() * 12)?, vec![0; 4]));
        }
        // PixelXDimension and PixelYDimension change places: their entries' type, count and value do
        let sizes = entries.iter().find(|e| e.tag == tags::EXIF_IFD).and_then(|e| block.uint(e)).and_then(|at| block.ifd(at as usize));
        let side = |tag: u16| sizes.as_ref().and_then(|(s, _)| s.iter().find(|e| e.tag == tag)).map(|e| e.value_pos);
        if let (Some(x), Some(y)) = (side(0xA002), side(0xA003)) {
            let field = |at: usize| exif.get(at.checked_sub(6)?..at + 4).map(<[u8]>::to_vec);
            edits.push((x - 6, field(y)?));
            edits.push((y - 6, field(x)?));
        }
    }
    Some(edits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marks_of_more_than_a_picture_are_found() {
        assert_eq!(extras(b""), Extras::default());
        assert_eq!(extras(b"\xFF\xD8\xFF\xE1 nothing else"), Extras::default());
        assert!(extras(b"\xFF\xD8\xFF\xE1 Camera:MotionPhoto=\"1\" ftypmp42").motion);
        assert!(extras(b"\xFF\xD8\xFF\xE1 urn:com:apple:photo:2020:aux:hdrgainmap").gain_map);
        // (letters that happen to be there are no gain map)
        assert!(!extras(b"\xFF\xD8\xFF\xE1 a tmap").gain_map);
        assert!(extras(b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0\0\0\0\0\0\0ANIM").pictures);
        assert!(extras(b"\x89PNG\r\n\x1a\n....IHDR....acTL....IDAT").pictures);
        assert!(!extras(b"\x89PNG\r\n\x1a\n....IHDR....IDAT acTL").pictures);
    }

    /// IFD0 (orientation, Exif pointer) with a next IFD, and an Exif IFD with the picture's size.
    fn block(big: bool) -> Vec<u8> {
        let two = |v: u16| if big { v.to_be_bytes() } else { v.to_le_bytes() };
        let four = |v: u32| if big { v.to_be_bytes() } else { v.to_le_bytes() };
        let mut b = if big { b"MM".to_vec() } else { b"II".to_vec() };
        b.extend(two(42));
        b.extend(four(8));
        let mut ifd = |entries: &[(u16, u16, u32)], next: u32| {
            b.extend(two(entries.len() as u16));
            for (tag, typ, v) in entries {
                b.extend(two(*tag));
                b.extend(two(*typ));
                b.extend(four(1));
                if *typ == 3 { b.extend([two(*v as u16), [0; 2]].concat()) } else { b.extend(four(*v)) }
            }
            b.extend(four(next));
        };
        ifd(&[(0x0112, 3, 6), (0x8769, 4, 38)], 68);
        ifd(&[(0xA002, 4, 6000), (0xA003, 3, 4000)], 0);
        ifd(&[(0x0103, 3, 6)], 0);
        b
    }

    #[test]
    fn an_exif_block_is_turned_in_place() {
        for big in [false, true] {
            let exif = block(big);
            let plain = exif_with_orientation(&exif, 1, false);
            assert_eq!(crate::exif::summarize(&plain).orientation, Some(1));
            assert_eq!(plain.iter().zip(&exif).filter(|(a, b)| a != b).count(), 1, "one byte, the orientation");
            let turned = exif_with_orientation(&exif, 1, true);
            let read = Block::new(&turned).unwrap();
            let (ifd0, next) = read.ifd(8).unwrap();
            assert_eq!((read.uint(&ifd0[0]), next), (Some(1), 0));
            let (sizes, _) = read.ifd(38).unwrap();
            assert_eq!(sizes.iter().map(|e| (e.tag, read.uint(e))).collect::<Vec<_>>(), [(0xA002, Some(4000)), (0xA003, Some(6000))]);
            for cut in 0..exif.len() {
                assert_eq!(exif_with_orientation(&exif[..cut], 1, true).len(), cut);
            }
        }
    }
}
