//! The log profile a clip's own file says it was recorded with.
//!
//! No code point of ITU-T H.273 names a camera's log curve, so a file's colour tags say BT.709, BT.2020 or nothing for a log clip, and the
//! camera writes its profile somewhere of its own, if at all. What is read here, and nothing guessed from the pictures:
//! - Sony's and Panasonic's acquisition XML (`CaptureGammaEquation` / `CaptureGamma`), in a `meta` or `uuid` box or under `moov/udta`.
//! - A metadata entry about the gamma whose value names a profile (ARRI's `com.arri.camera.ColorGammaSxS`).
//! - An iPhone's Apple Log: the only clips it writes with the BT.2020 matrix and an unspecified curve, with BT.2020 primaries (Apple Log)
//!   or unspecified ones (Apple Log 2).

use filmcraft_isobmff::{ByteSource, Mp4File};
use lightcraft_color::log::LogProfile;

use crate::yuv::Color;

/// The most of a file's metadata boxes read, together.
const MOST: u64 = 4 << 20;
/// The most boxes of one level looked at.
const BOXES: usize = 256;

/// The profile the file names, if it names one this version knows.
pub(crate) fn profile_of<S: ByteSource>(src: &S, mp4: &Mp4File, color: Color, make: Option<&str>) -> Option<LogProfile> {
    for (key, value) in &mp4.metadata.entries {
        if key.to_ascii_lowercase().contains("gamma")
            && let Some(p) = named(value, "")
        {
            return Some(p);
        }
    }
    if make.is_some_and(|m| m.trim().eq_ignore_ascii_case("apple")) && color.transfer == 2 && color.matrix == 9 {
        match color.primaries {
            9 => return Some(LogProfile::AppleLog),
            2 => return Some(LogProfile::AppleLog2),
            _ => {}
        }
    }
    metadata_boxes(src).iter().find_map(|text| of_xml(text))
}

/// The profile an acquisition XML somewhere in `bytes` names.
fn of_xml(bytes: &[u8]) -> Option<LogProfile> {
    let gamma = after(bytes, b"CaptureGammaEquation").or_else(|| after(bytes, b"CaptureGamma"))?;
    let gamut = after(bytes, b"CaptureColorPrimaries").or_else(|| after(bytes, b"CaptureGamut")).unwrap_or_default();
    named(&gamma, &gamut)
}

/// The value beside `name` in an XML: `name" value="…"` (Sony's items) or `<name>…<` (Panasonic's elements).
fn after(bytes: &[u8], name: &[u8]) -> Option<String> {
    let at = bytes.windows(name.len()).position(|w| w == name)? + name.len();
    let rest = bytes.get(at..)?;
    let rest = rest.get(..rest.len().min(200))?;
    let (from, end) = match rest.first()? {
        b'>' => (1, b'<'),
        _ => {
            let value = rest.windows(7).position(|w| w == b"value=\"")?;
            (value + 7, b'"')
        }
    };
    let value = rest.get(from..)?;
    let value = value.get(..value.iter().position(|b| *b == end)?)?;
    std::str::from_utf8(value).ok().map(str::to_string)
}

/// The profile a camera's `gamma` name stands for (any spelling: `s-log3-cine`, `V-LOG`, `LOG-C`), with the name of its `gamut` beside it.
pub(crate) fn named(gamma: &str, gamut: &str) -> Option<LogProfile> {
    use LogProfile as P;
    let plain = |s: &str| s.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    let (gamma, gamut) = (plain(gamma), plain(gamut));
    Some(match gamma.as_str() {
        "slog3cine" => P::SLog3Cine,
        // (the wider S-Gamut3 only when the file says so: cameras record S-Gamut3.Cine unless it is chosen)
        "slog3" if gamut == "sgamut3" => P::SLog3,
        "slog3" => P::SLog3Cine,
        "slog2" => P::SLog2,
        "vlog" | "vlogl" => P::VLog,
        "canonlog3" | "clog3" => match gamut.as_str() {
            "bt2020" | "rec2020" => P::CanonLog3Bt2020,
            "bt709" | "rec709" => P::CanonLog3Bt709,
            _ => P::CanonLog3,
        },
        "canonlog2" | "clog2" => P::CanonLog2,
        "canonlog" | "clog" => P::CanonLog,
        "nlog" => P::NLog,
        "flog" => P::FLog,
        "flog2" => P::FLog2,
        "flog2c" => P::FLog2C,
        "dlog" => P::DLog,
        "dlogm" => P::DLogM,
        "applelog" => P::AppleLog,
        "applelog2" => P::AppleLog2,
        "samsunglog" => P::SamsungLog,
        "llog" => P::LLog,
        "logc" | "logc3" => P::LogC3,
        "logc4" => P::LogC4,
        "log3g10" => P::Log3G10,
        _ => return None,
    })
}

/// The contents of the boxes a camera keeps its metadata in: top-level `meta` and `uuid`, and `udta`, `meta` and `uuid` in `moov`.
fn metadata_boxes<S: ByteSource>(src: &S) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut left = MOST;
    let mut read = |from: u64, to: u64| {
        let size = to.saturating_sub(from);
        if size == 0 || size > left {
            return;
        }
        let Ok(n) = usize::try_from(size) else { return };
        let mut bytes = vec![0u8; n];
        if src.read_at(from, &mut bytes).is_ok() {
            left -= size;
            out.push(bytes);
        }
    };
    for (kind, from, to) in boxes(src, 0, src.len()) {
        match &kind {
            b"meta" | b"uuid" => read(from, to),
            b"moov" => {
                for (kind, from, to) in boxes(src, from, to) {
                    if matches!(&kind, b"udta" | b"meta" | b"uuid") {
                        read(from, to);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The boxes between `at` and `end`: kind, and where the contents start and stop.
fn boxes<S: ByteSource>(src: &S, mut at: u64, end: u64) -> Vec<([u8; 4], u64, u64)> {
    let mut out = Vec::new();
    while out.len() < BOXES && at.checked_add(8).is_some_and(|n| n <= end) {
        let mut head = [0u8; 16];
        let Some(short) = head.get_mut(..8) else { break };
        if src.read_at(at, short).is_err() {
            break;
        }
        let [a, b, c, d, k0, k1, k2, k3, ..] = head;
        let (mut size, mut start) = (u64::from(u32::from_be_bytes([a, b, c, d])), at + 8);
        if size == 1 {
            let mut long = [0u8; 8];
            if src.read_at(at + 8, &mut long).is_err() {
                break;
            }
            (size, start) = (u64::from_be_bytes(long), at + 16);
        } else if size == 0 {
            size = end - at;
        }
        let Some(next) = at.checked_add(size).filter(|n| *n >= start && *n <= end) else { break };
        out.push(([k0, k1, k2, k3], start, next));
        at = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32 + 8).to_be_bytes().to_vec();
        v.extend(kind);
        v.extend(body);
        v
    }

    const SONY: &[u8] = br#"<AcquisitionRecord><Group name="CameraUnitMetadataSet"><Item name="CaptureGammaEquation" value="s-log3-cine"/><Item name="CaptureColorPrimaries" value="s-gamut3-cine"/></Group>"#;

    #[test]
    fn the_acquisition_xml_names_the_profile() {
        assert_eq!(of_xml(SONY), Some(LogProfile::SLog3Cine));
        let wide = br#"<Item name="CaptureGammaEquation" value="s-log3"/><Item name="CaptureColorPrimaries" value="s-gamut3"/>"#;
        assert_eq!(of_xml(wide), Some(LogProfile::SLog3));
        assert_eq!(of_xml(b"<Gamma><CaptureGamma>V-Log</CaptureGamma></Gamma><CaptureGamut>V-Gamut</CaptureGamut>"), Some(LogProfile::VLog));
        // an ordinary picture, a value cut off, and no XML at all
        assert_eq!(of_xml(br#"<Item name="CaptureGammaEquation" value="rec709"/>"#), None);
        assert_eq!(of_xml(br#"<Item name="CaptureGammaEquation" value="s-lo"#), None);
        assert_eq!(of_xml(b"CaptureGamma"), None);
    }

    #[test]
    fn metadata_boxes_are_found_wherever_a_camera_writes_them() {
        let moov = boxed(b"moov", &[boxed(b"mvhd", &[0; 20]), boxed(b"udta", SONY)].concat());
        let file = [boxed(b"ftyp", b"XAVC"), boxed(b"mdat", &[7; 64]), moov].concat();
        assert_eq!(metadata_boxes(&file.as_slice()).iter().find_map(|t| of_xml(t)), Some(LogProfile::SLog3Cine));
        let top = [boxed(b"ftyp", b"XAVC"), boxed(b"meta", SONY)].concat();
        assert_eq!(metadata_boxes(&top.as_slice()).len(), 1);
        // sizes that lie end the walk, and no loop comes of them
        for lie in [[0xffu8; 4], [0, 0, 0, 2], [0, 0, 0, 1]] {
            let mut bad = boxed(b"meta", SONY);
            for (b, l) in bad.iter_mut().zip(lie) {
                *b = l;
            }
            assert!(metadata_boxes(&bad.as_slice()).is_empty(), "{lie:?}");
        }
    }

    #[test]
    fn names_are_read_in_any_spelling() {
        assert_eq!(named("LOG-C", ""), Some(LogProfile::LogC3));
        assert_eq!(named("Canon Log 3", "BT.2020"), Some(LogProfile::CanonLog3Bt2020));
        assert_eq!(named("S-Log3", ""), Some(LogProfile::SLog3Cine));
        assert_eq!(named("hypergamma4", ""), None);
        // every profile's own name leads to it, but for those a gamut tells apart and the ones no camera writes
        for p in LogProfile::ALL {
            let short = p.name().split(" (").next().unwrap_or_default();
            if let Some(found) = named(short, "") {
                assert_eq!(found.maker(), p.maker(), "{}", p.id());
            }
        }
    }
}
