//! What a clip is: read from the `moov` box alone.

use filmcraft_isobmff::{AvcConfig, ByteSource, CodecConfig, ColorInfo, Mp4File, Track, TrackKind};

use lightcraft_color::log::LogProfile;

use crate::yuv::Color;
use crate::{Error, Result, guarded, logtag};

/// The facts about a clip the library keeps. Sizes are as displayed (after the rotation).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    /// Length in seconds.
    pub duration: f64,
    /// Displayed width and height in pixels.
    pub width: u32,
    pub height: u32,
    /// Clockwise quarter turns the file asks for (an iPhone held upright records 1).
    pub rotation: u8,
    /// Average frames per second (0 when unknown).
    pub fps: f64,
    /// `h264`, `hevc`, `av1`, `vp9`, `prores`, `mjpeg`, `dnxhd`, `apv` or `unknown`.
    pub codec: &'static str,
    /// The picture's format as people write it: `H.264`, `10-bit 4:2:2 HEVC`, `ProRes 422 HQ`, or the codec's four letters in quotes
    /// when it is none of [`Self::codec`]'s.
    pub format: String,
    /// Bits per sample of the picture (8 when the codec record doesn't say).
    pub bit_depth: u8,
    /// The picture is HDR (PQ or HLG transfer).
    pub hdr: bool,
    pub has_audio: bool,
    /// Number of video samples (frames).
    pub frames: usize,
    /// When it was recorded, as the file writes it (`2026-10-17T14:03:11+0200`), if it says.
    pub created: Option<String>,
    /// Where it was recorded (latitude, longitude in degrees), if it says.
    pub gps: Option<(f64, f64)>,
    pub make: Option<String>,
    pub model: Option<String>,
    /// The log profile the file says it was recorded with (most cameras' files don't say; `None`: an ordinary picture, or not said).
    pub log: Option<LogProfile>,
    /// Why this build's own decoders can't decode the picture (a codec or format that is not built in); `None` when they can. A
    /// frontend's decoder ([`crate::set_host_decoder`]) may still give its pictures.
    pub unsupported: Option<String>,
}

/// Does `head` (a file's first bytes, 12 or more) start like an MP4 / MOV movie? HEIF stills (`heic`, `mif1`, `avif`)
/// and audio-only files (`M4A `) are not videos.
pub fn is_video(head: &[u8]) -> bool {
    let Some(kind) = head.get(4..8) else { return false };
    if kind == b"ftyp" {
        let Some(brand) = head.get(8..12) else { return false };
        const BRANDS: &[&[u8; 4]] = &[
            b"isom", b"iso2", b"iso3", b"iso4", b"iso5", b"iso6", b"mp41", b"mp42", b"avc1", b"M4V ", b"M4VH", b"M4VP", b"qt  ", b"3gp4", b"3gp5",
            b"3gp6", b"3gp7", b"3g2a", b"mmp4", b"f4v ", b"dash", b"msdh", b"hvc1", b"hev1",
        ];
        return BRANDS.iter().any(|b| brand == &b[..]);
    }
    // QuickTime files from older cameras and editors start with a movie atom rather than `ftyp`
    matches!(kind, b"moov" | b"mdat" | b"wide")
}

/// Read a clip's header from `src`.
pub fn probe<S: ByteSource>(src: S) -> Result<VideoInfo> {
    guarded("reading the header", || {
        let mp4 = filmcraft_isobmff::open(&src)?;
        info_of(&src, &mp4)
    })
}

/// [`probe`] for a file on disk (reads only the box headers and `moov`).
#[cfg(not(target_arch = "wasm32"))]
pub fn probe_path(path: &std::path::Path) -> Result<VideoInfo> {
    let f = std::fs::File::open(path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
    probe(f)
}

/// The main video track: the first enabled one that has pictures.
pub(crate) fn video_track(mp4: &Mp4File) -> Option<(usize, &Track)> {
    mp4.tracks.iter().enumerate().find(|(_, t)| t.kind == TrackKind::Video && t.enabled && !t.samples.is_empty())
}

/// How the container says the track's samples are to be read.
pub(crate) fn color_of(track: &Track) -> Color {
    match track.video().and_then(|v| v.color.as_ref()) {
        Some(ColorInfo::Nclx { primaries, transfer, matrix, full_range }) => {
            Color { full_range: *full_range, primaries: *primaries, transfer: *transfer, matrix: *matrix }
        }
        Some(ColorInfo::Nclc { primaries, transfer, matrix }) => {
            Color { full_range: false, primaries: *primaries, transfer: *transfer, matrix: *matrix }
        }
        _ => Color::UNSPECIFIED,
    }
}

pub(crate) fn info_of<S: ByteSource>(src: &S, mp4: &Mp4File) -> Result<VideoInfo> {
    let (_, t) = video_track(mp4).ok_or_else(|| Error::Malformed("no video track".into()))?;
    let rotation = t.display_rotation().unwrap_or(0);
    let (mut w, mut h) = (t.width, t.height);
    if w == 0 || h == 0 {
        let v = t.video();
        (w, h) = v.map_or((0, 0), |v| (u32::from(v.width), u32::from(v.height)));
    }
    if w == 0 || h == 0 {
        return Err(Error::Malformed("the video track has no size".into()));
    }
    if rotation % 2 == 1 {
        std::mem::swap(&mut w, &mut h);
    }
    let track_secs = if t.timescale > 0 { t.duration as f64 / f64::from(t.timescale) } else { 0.0 };
    let movie_secs = if mp4.timescale > 0 { mp4.duration as f64 / f64::from(mp4.timescale) } else { 0.0 };
    let duration = [movie_secs, track_secs].into_iter().find(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0);
    let fps = if track_secs > 0.0 { t.samples.len() as f64 / track_secs } else { 0.0 };
    let meta = &mp4.metadata;
    let color = color_of(t);
    let format = t.codec().map_or_else(|| "unknown".to_string(), format_of);
    let (codec, bit_depth, own) = match t.codec() {
        Some(CodecConfig::Avc(c)) => ("h264", avc_depth(c), cfg!(feature = "h264") && matches!(c.profile, 66 | 77 | 88 | 100)),
        Some(CodecConfig::Hevc(c)) => {
            // (4:2:0 and 4:2:2: what cameras write)
            let own = matches!(c.chroma_format_idc, 1 | 2) && c.bit_depth_luma.max(c.bit_depth_chroma) <= 10;
            ("hevc", c.bit_depth_luma.max(8), cfg!(feature = "hevc") && own)
        }
        Some(CodecConfig::Av1(_)) => ("av1", 8, false),
        Some(CodecConfig::Vp9(_)) => ("vp9", 8, false),
        Some(CodecConfig::ProRes { .. }) => ("prores", 10, false),
        Some(CodecConfig::Jpeg { .. }) => ("mjpeg", 8, false),
        Some(CodecConfig::Dnx { .. }) => ("dnxhd", 8, false),
        Some(CodecConfig::Apv(_)) => ("apv", 10, false),
        _ => ("unknown", 8, false),
    };
    let unsupported = (!own).then(|| format!("{format} video is not supported yet"));
    let text = |k: &[&str]| k.iter().find_map(|k| meta.get(k)).map(str::to_string);
    let make = text(&["com.apple.quicktime.make", "©mak"]);
    Ok(VideoInfo {
        duration,
        width: w,
        height: h,
        rotation,
        fps: if fps.is_finite() { fps } else { 0.0 },
        codec,
        format,
        bit_depth,
        hdr: matches!(color.transfer, 16 | 18),
        has_audio: mp4.tracks.iter().any(|a| a.kind == TrackKind::Audio && !a.samples.is_empty()),
        frames: t.samples.len(),
        created: text(&["com.apple.quicktime.creationdate"]),
        gps: text(&["com.apple.quicktime.location.ISO6709", "©xyz"]).and_then(|s| parse_iso6709(&s)),
        log: logtag::profile_of(src, mp4, color, make.as_deref()),
        make,
        model: text(&["com.apple.quicktime.model", "©mod"]),
        unsupported,
    })
}

fn avc_depth(c: &AvcConfig) -> u8 {
    // High 10 / 4:2:2 / 4:4:4 profiles carry the depth in the record's extension: chroma byte, luma byte, chroma byte
    match c.profile {
        110 | 122 | 244 => c.ext.get(1).map_or(10, |b| (b & 7) + 8),
        _ => 8,
    }
}

/// What a codec record says the picture is, as people write it ([`VideoInfo::format`]).
fn format_of(codec: &CodecConfig) -> String {
    let named = |name: &str, depth: u8, chroma: &str| {
        let depth = if depth > 8 { format!("{depth}-bit") } else { String::new() };
        [depth.as_str(), chroma, name].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(" ")
    };
    match codec {
        CodecConfig::Avc(c) => {
            let chroma = match c.profile {
                122 => "4:2:2",
                44 | 244 => "4:4:4",
                _ => "",
            };
            match c.profile {
                66 | 77 | 88 | 100 | 110 | 122 | 44 | 244 => named("H.264", avc_depth(c), chroma),
                p => format!("H.264 profile {p}"),
            }
        }
        CodecConfig::Hevc(c) => {
            let chroma = match c.chroma_format_idc {
                0 => "monochrome",
                2 => "4:2:2",
                3 => "4:4:4",
                _ => "",
            };
            named("HEVC", c.bit_depth_luma.max(c.bit_depth_chroma), chroma)
        }
        CodecConfig::Av1(_) => "AV1".into(),
        CodecConfig::Vp9(_) => "VP9".into(),
        CodecConfig::ProRes { fourcc } => match &fourcc.0 {
            b"apch" => "ProRes 422 HQ",
            b"apcs" => "ProRes 422 LT",
            b"apco" => "ProRes 422 Proxy",
            b"ap4h" => "ProRes 4444",
            b"ap4x" => "ProRes 4444 XQ",
            _ => "ProRes 422",
        }
        .into(),
        CodecConfig::Jpeg { .. } => "Motion JPEG".into(),
        CodecConfig::Dnx { .. } => "DNxHD".into(),
        CodecConfig::Apv(_) => "APV".into(),
        CodecConfig::Unknown { fourcc, .. } => format!("\"{fourcc}\""),
        other => other.name().into(),
    }
}

/// `+48.8584+002.2945+010.000/` (ISO 6709, decimal degrees) → (latitude, longitude).
pub(crate) fn parse_iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim().trim_end_matches('/');
    let marks: Vec<usize> = s.char_indices().filter(|(_, c)| *c == '+' || *c == '-').map(|(i, _)| i).collect();
    let part = |n: usize| -> Option<f64> {
        let from = *marks.get(n)?;
        let to = marks.get(n + 1).copied().unwrap_or(s.len());
        s.get(from..to)?.parse::<f64>().ok().filter(|v| v.is_finite())
    };
    let (lat, lon) = (part(0)?, part(1)?);
    (lat.abs() <= 90.0 && lon.abs() <= 180.0).then_some((lat, lon))
}

#[cfg(test)]
mod tests {
    use filmcraft_isobmff::{FourCc, HevcConfig};

    use super::*;

    /// What a refusal says names the format, so a person knows which clip it is about (HB-1004).
    #[test]
    fn a_format_is_named_as_people_write_it() {
        let hevc = |chroma_format_idc, depth| {
            format_of(&CodecConfig::Hevc(HevcConfig { chroma_format_idc, bit_depth_luma: depth, bit_depth_chroma: depth, ..Default::default() }))
        };
        assert_eq!([hevc(1, 8), hevc(1, 10), hevc(2, 10)], ["HEVC", "10-bit HEVC", "10-bit 4:2:2 HEVC"]);
        assert_eq!([hevc(3, 8), hevc(0, 8), hevc(1, 12)], ["4:4:4 HEVC", "monochrome HEVC", "12-bit HEVC"]);
        let avc = |profile, ext: &[u8]| format_of(&CodecConfig::Avc(AvcConfig { profile, ext: ext.to_vec(), ..Default::default() }));
        assert_eq!([avc(100, &[]), avc(110, &[]), avc(122, &[2, 0, 0, 0])], ["H.264", "10-bit H.264", "4:2:2 H.264"]);
        assert_eq!(avc(118, &[]), "H.264 profile 118");
        assert_eq!(format_of(&CodecConfig::ProRes { fourcc: FourCc(*b"apch") }), "ProRes 422 HQ");
        assert_eq!(format_of(&CodecConfig::Unknown { fourcc: FourCc(*b"mp4v"), raw: Vec::new() }), "\"mp4v\"");
    }
}
