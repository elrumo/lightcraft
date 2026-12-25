//! Converting files as they are imported (`library.import`'s `convert`; off unless asked for): camera raws to DNG, pictures to HEIC,
//! JPEG or JPEG XL, each kind on its own.
//!
//! The photo is what matters, not the smaller file. A converted file is made in memory from the file as the import read it,
//! decoded again and compared with it, and only then written; the import takes the original instead, and says why
//! ([`Unconverted`]), when anything of it would be lost (an HDR rendition, transparency, more than 8 bits, a depth map, layers, a
//! burst's other pictures), when the result doesn't match, or when it isn't smaller. The source is never touched, by a Move
//! either: where the converted file is all the library keeps, the original stays where it was.
//!
//! The photo remembers what it was made from ([`lightcraft_catalog::Photo::converted_from`]), so the original imported again is
//! that photo.

mod picture;
mod raw;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, PoisonError, RwLock};

use lightcraft_catalog::MediaKind;
use lightcraft_raw::DngCompression;
use serde::Serialize;
use serde_json::Value;

use crate::media::ProbeInfo;

pub(crate) use raw::dng_of;

/// What an import converts. The default converts nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Convert {
    /// Camera raws become DNG.
    pub raw: Option<RawTo>,
    /// Pictures (JPEG, HEIC, PNG, TIFF…) become this.
    pub photos: Option<PhotosTo>,
    /// The original goes into the library's folder too, beside the converted file (it is not a photo of the library).
    pub keep_original: bool,
    /// Convert also when the result isn't smaller than the original.
    pub allow_bigger: bool,
}

/// How a raw's sensor values are stored in the DNG. All but the last three keep every value exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawTo {
    /// As they are: the largest files.
    Uncompressed,
    /// Lossless JPEG, what every DNG reader opens.
    Lossless,
    /// Lossless JPEG XL: smaller, for readers of DNG 1.7.
    Jxl,
    /// Lossy JPEG XL of the mosaic itself (nothing is demosaiced), at three qualities.
    JxlHigh,
    JxlMedium,
    JxlSmall,
}

impl RawTo {
    pub const ALL: [RawTo; 6] = [RawTo::Uncompressed, RawTo::Lossless, RawTo::Jxl, RawTo::JxlHigh, RawTo::JxlMedium, RawTo::JxlSmall];

    pub fn id(self) -> &'static str {
        match self {
            RawTo::Uncompressed => "uncompressed",
            RawTo::Lossless => "lossless",
            RawTo::Jxl => "jxl",
            RawTo::JxlHigh => "jxlHigh",
            RawTo::JxlMedium => "jxlMedium",
            RawTo::JxlSmall => "jxlSmall",
        }
    }

    pub fn parse(s: &str) -> Option<RawTo> {
        RawTo::ALL.into_iter().find(|r| r.id() == s)
    }

    /// Every sensor value is in the DNG as the raw had it.
    pub fn lossless(self) -> bool {
        self.distance().is_none()
    }

    /// The butteraugli distance of the lossy ones. (Of a mosaic's values on a gamma curve, so not what the number means for a
    /// picture: chosen by the error against the sensor's own noise, `docs/import-convert.md`.)
    fn distance(self) -> Option<f32> {
        match self {
            RawTo::JxlHigh => Some(0.1),
            RawTo::JxlMedium => Some(0.25),
            RawTo::JxlSmall => Some(0.5),
            RawTo::Uncompressed | RawTo::Lossless | RawTo::Jxl => None,
        }
    }

    pub(crate) fn compression(self) -> DngCompression {
        match self {
            RawTo::Uncompressed => DngCompression::Uncompressed,
            RawTo::Lossless => DngCompression::Lj92 { tile: 256 },
            _ => DngCompression::Jxl { tile: 512, distance: self.distance(), slow: false },
        }
    }
}

/// The format a picture is converted to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoFormat {
    /// Written by the host's encoder ([`set_heic_encoder`]).
    Heic,
    Jpeg,
    Jxl,
}

impl PhotoFormat {
    pub const ALL: [PhotoFormat; 3] = [PhotoFormat::Heic, PhotoFormat::Jpeg, PhotoFormat::Jxl];

    pub fn id(self) -> &'static str {
        match self {
            PhotoFormat::Heic => "heic",
            PhotoFormat::Jpeg => "jpeg",
            PhotoFormat::Jxl => "jxl",
        }
    }

    pub fn parse(s: &str) -> Option<PhotoFormat> {
        PhotoFormat::ALL.into_iter().find(|f| f.id() == s)
    }

    fn extension(self) -> &'static str {
        match self {
            PhotoFormat::Heic => "heic",
            PhotoFormat::Jpeg => "jpg",
            PhotoFormat::Jxl => "jxl",
        }
    }

    /// Whether a file the import calls `format` is one already.
    fn is(self, format: &str) -> bool {
        let names: &[&str] = match self {
            PhotoFormat::Heic => &["HEIC", "HEIF", "HIF"],
            PhotoFormat::Jpeg => &["JPEG", "JPG", "JPE"],
            PhotoFormat::Jxl => &["JXL"],
        };
        names.iter().any(|n| format.eq_ignore_ascii_case(n))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhotosTo {
    pub format: PhotoFormat,
    /// 1 to 100; no part in a lossless conversion.
    pub quality: u8,
    /// JPEG XL only: a JPEG is repacked (the same JPEG can be made of it again), any other picture keeps every pixel's value.
    pub lossless: bool,
}

/// The quality a conversion has unless asked for another.
pub const DEFAULT_QUALITY: u8 = 85;

impl Convert {
    /// Nothing is converted.
    pub fn is_off(&self) -> bool {
        self.raw.is_none() && self.photos.is_none()
    }

    /// `library.import`'s `convert`: `{raw?: keep|dng, compression?, photos?: keep|heic|jpeg|jxl, quality?, lossless?, keepOriginal?,
    /// allowBigger?}`. An error says what can't be done, before anything is imported.
    pub fn parse(v: Option<&Value>) -> Result<Convert, String> {
        let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(Convert::default()) };
        let o = v.as_object().ok_or("`convert` must be {raw?, compression?, photos?, quality?, lossless?, keepOriginal?, allowBigger?}")?;
        const KEYS: [&str; 7] = ["raw", "compression", "photos", "quality", "lossless", "keepOriginal", "allowBigger"];
        if let Some(k) = o.keys().find(|k| !KEYS.contains(&k.as_str())) {
            return Err(format!("`convert` has no `{k}` ({})", KEYS.join(", ")));
        }
        let text = |k: &str| match o.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(format!("`convert.{k}` must be text")),
        };
        let flag = |k: &str| match o.get(k) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(format!("`convert.{k}` must be true or false")),
        };
        let raw = match text("raw")? {
            None | Some("keep") => None,
            Some("dng") => {
                let c = text("compression")?.unwrap_or("lossless");
                let ids = || RawTo::ALL.map(RawTo::id).join("|");
                Some(RawTo::parse(c).ok_or_else(|| format!("unknown `convert.compression` `{c}` ({})", ids()))?)
            }
            Some(r) => return Err(format!("unknown `convert.raw` `{r}` (keep|dng)")),
        };
        let quality = match o.get("quality") {
            None | Some(Value::Null) => DEFAULT_QUALITY,
            Some(q) => q
                .as_u64()
                .and_then(|q| u8::try_from(q).ok())
                .filter(|q| (1..=100).contains(q))
                .ok_or("`convert.quality` must be a whole number from 1 to 100")?,
        };
        let lossless = flag("lossless")?;
        let photos = match text("photos")? {
            None | Some("keep") => None,
            Some(f) => {
                let format = PhotoFormat::parse(f).ok_or_else(|| format!("unknown `convert.photos` `{f}` (keep|heic|jpeg|jxl)"))?;
                if format == PhotoFormat::Heic && heic_encoder().is_none() {
                    return Err("HEIC files are written by Apple's encoder, in the apps for Mac, iPhone and iPad: this app has none".into());
                }
                if lossless && format != PhotoFormat::Jxl {
                    return Err(format!("`convert.lossless` is for jxl: {f} files are always lossy here"));
                }
                Some(PhotosTo { format, quality, lossless })
            }
        };
        if cfg!(target_arch = "wasm32") && (raw.is_some() || photos.is_some()) {
            return Err("the web app imports files as they are".into());
        }
        Ok(Convert { raw, photos, keep_original: flag("keepOriginal")?, allow_bigger: flag("allowBigger")? })
    }

    /// Whether a file `info` describes is one this converts: `false` for what passes through without a word (a video, a DNG, a
    /// picture in the asked-for format already).
    pub(super) fn concerns(&self, info: &ProbeInfo) -> bool {
        if cfg!(target_arch = "wasm32") {
            return false;
        }
        match info.kind {
            MediaKind::Raw => self.raw.is_some() && !info.format.eq_ignore_ascii_case("DNG"),
            MediaKind::Image => self.photos.is_some_and(|p| !p.format.is(&info.format)),
            _ => false,
        }
    }
}

/// Writes the picture at a path as a HEIC file at another, at a quality of 1 to 100, with everything the original says of itself (Exif,
/// GPS, colour profile, orientation). Called on worker threads, several at once.
pub type HeicEncoder = dyn Fn(&Path, &Path, u8) -> Result<(), String> + Send + Sync;

static HEIC: RwLock<Option<Arc<HeicEncoder>>> = RwLock::new(None);

/// Have `encoder` write the HEIC files of imports from now on (`None`: they can't be asked for). The core has no HEIC encoder; the
/// system a native frontend runs on may.
pub fn set_heic_encoder(encoder: Option<Arc<HeicEncoder>>) {
    *HEIC.write().unwrap_or_else(PoisonError::into_inner) = encoder;
}

fn heic_encoder() -> Option<Arc<HeicEncoder>> {
    HEIC.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The formats pictures can be converted to here.
pub fn photo_formats() -> Vec<PhotoFormat> {
    if cfg!(target_arch = "wasm32") {
        return Vec::new();
    }
    PhotoFormat::ALL.into_iter().filter(|f| *f != PhotoFormat::Heic || heic_encoder().is_some()).collect()
}

/// Why a file was imported as it was though its kind was to be converted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WhyKept {
    /// The converted file would have been no smaller.
    Bigger,
    /// It holds an HDR rendition the other format would lose.
    Hdr,
    Transparency,
    /// A Portrait photo's depth map.
    Depth,
    /// More than 8 bits a sample, for a format of 8.
    Bits,
    /// Several pictures or layers in one file (a burst's roll, an animation, a layered TIFF).
    Several,
    /// A Live Photo, or a still with its clip in the same file.
    Motion,
    /// Colours the other format can't hold.
    Colours,
    /// Not a file this converts (a raw that can't be decoded yet, a GIF).
    Unsupported,
    /// The conversion went wrong, or its result didn't match the original.
    Failed,
}

/// A file imported as it was, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unconverted {
    pub path: String,
    pub reason: WhyKept,
    /// The reason in words (English).
    pub detail: String,
}

/// A photo whose file the import made.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Converted {
    pub id: u64,
    /// The file imported, and the one made of it.
    pub from: String,
    pub to: String,
    pub from_format: String,
    pub format: String,
    pub original_size: u64,
    pub size: u64,
    /// Where the original is in the library's folder ([`Convert::keep_original`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
}

/// Why nothing was made of a file.
#[derive(Debug)]
pub(super) enum No {
    Kept(WhyKept, String),
    Cancelled,
}

fn no<T>(why: WhyKept, detail: impl Into<String>) -> Result<T, No> {
    Err(No::Kept(why, detail.into()))
}

fn failed(e: impl std::fmt::Display) -> No {
    No::Kept(WhyKept::Failed, e.to_string())
}

/// A file made from another, checked, not written yet.
struct Made {
    bytes: Vec<u8>,
    extension: &'static str,
}

/// One file to convert.
pub(super) struct Job<'a> {
    pub path: &'a str,
    /// The file as the import read it.
    pub info: &'a ProbeInfo,
    pub convert: Convert,
    /// The file itself says when it was taken (`info` may have that from a sidecar).
    pub dated: bool,
    /// A Live Photo's still, whose clip is imported with it.
    pub live: bool,
    /// Where the converted file goes, and the name it is given there (with any extension; default: the original's).
    pub dir: &'a Path,
    pub name: Option<&'a str>,
    pub file_bytes: Option<&'a crate::merge::ByteReader>,
    pub known: &'a lightcraft_preview::KnownHashes,
    pub cancel: &'a AtomicBool,
}

/// What a conversion wrote.
#[derive(Debug)]
pub(super) struct Written {
    pub path: String,
    /// The new file as an import describes it, with what the original says of the photo itself.
    pub info: ProbeInfo,
}

impl Job<'_> {
    fn go_on(&self) -> Result<(), No> {
        if self.cancel.load(Relaxed) { Err(No::Cancelled) } else { Ok(()) }
    }

    /// Convert the file and write the result; the original is only read. Everything is checked before the first byte is written, and
    /// the written file is read back.
    pub(super) fn run(&self) -> Result<Written, No> {
        if self.live {
            return no(WhyKept::Motion, "a Live Photo keeps its own file: its picture and its clip belong together");
        }
        if let Some(why) = &self.info.preview_only {
            return no(WhyKept::Unsupported, format!("this raw can't be decoded yet ({why})"));
        }
        if self.info.camera_crop.is_some() {
            return no(WhyKept::Unsupported, "the camera's own frame in a raw of the whole sensor can't be kept in a DNG yet");
        }
        // the decoded pictures live beside each other: the samples and their copy read back
        let pixels = self.info.width as usize * self.info.height as usize;
        let per_pixel = if self.info.kind == MediaKind::Raw { 10 } else { 28 };
        let weight = pixels.saturating_mul(per_pixel).saturating_add(usize::try_from(self.info.file_size).unwrap_or(usize::MAX).saturating_mul(2));
        let _permit = crate::memory::work_gate().acquire(weight);
        self.go_on()?;
        let bytes = match self.file_bytes {
            Some(r) => r(self.path).map_err(failed)?,
            None => std::fs::read(self.path).map_err(failed)?,
        };
        // the file the photo's facts were read from, not one written over it since
        if let Some(h) = &self.info.content_hash
            && self.known.hash(&bytes).to_string() != *h
        {
            return Err(failed("the file changed while it was being imported"));
        }
        let made = match self.info.kind {
            MediaKind::Raw => self.raw(&bytes),
            _ => self.picture(&bytes),
        }?;
        let size = bytes.len();
        drop(bytes);
        self.go_on()?;
        let written = self.write(&made)?;
        log::info!("import {}: converted to {} ({} of {size} bytes)", self.path, written.path, made.bytes.len());
        Ok(written)
    }

    /// Refuse a conversion that saves nothing, unless that is wanted.
    fn check_size(&self, made: usize, original: usize) -> Result<(), No> {
        if made >= original && !self.convert.allow_bigger {
            let mb = |n: usize| format!("{:.1} MB", n as f64 / 1e6);
            return no(WhyKept::Bigger, format!("the converted file would be {}, the original is {}", mb(made), mb(original)));
        }
        Ok(())
    }

    /// Give the converted file its name, and check that an import of it finds the same photo.
    fn write(&self, made: &Made) -> Result<Written, No> {
        let name = self.name.map(str::to_string).or_else(|| Path::new(self.path).file_name().map(|n| n.to_string_lossy().to_string()));
        let stem = name.as_deref().map(|n| n.rsplit_once('.').map_or(n, |(s, _)| s)).filter(|s| !s.is_empty()).unwrap_or("photo");
        let info = crate::files::probe_bytes_in(&format!("{stem}.{}", made.extension), &made.bytes, self.known).map_err(failed)?;
        let info = same_photo(self.info, info, self.dated)?;
        std::fs::create_dir_all(self.dir).map_err(|e| failed(format!("{}: {e}", self.dir.display())))?;
        let free = |n: u32| if n == 0 { format!("{stem}.{}", made.extension) } else { format!("{stem}-{n}.{}", made.extension) };
        let mut names = (0u32..100_000).map(|n| self.dir.join(free(n)));
        let out: PathBuf =
            lightcraft_catalog::safe_file::write_new_unique(&mut names, &made.bytes).map_err(|e| failed(format!("could not write it ({e})")))?;
        // (the date a file without one in its metadata goes by, for whoever reads the folder next)
        if let Ok(t) = std::fs::metadata(self.path).and_then(|m| m.modified())
            && let Ok(f) = std::fs::File::options().write(true).open(&out)
        {
            let _ = f.set_modified(t);
        }
        Ok(Written { path: out.to_string_lossy().to_string(), info })
    }
}

/// `made`, the converted file as an import reads it, as the photo `original` was: its dates and metadata, which the import has read
/// already (with a sidecar's), over the new file's own facts. Refused when the new file shows another picture or lost what it says
/// of itself, which someone who opens it elsewhere would miss. `dated`: the original itself says when it was taken.
fn same_photo(original: &ProbeInfo, made: ProbeInfo, dated: bool) -> Result<ProbeInfo, No> {
    if (made.width, made.height) != (original.width, original.height) {
        let of = |i: &ProbeInfo| format!("{} × {}", i.width, i.height);
        return Err(failed(format!("the converted file is {}, the original {}", of(&made), of(original))));
    }
    if let Some(why) = &made.preview_only {
        return Err(failed(format!("the converted file can't be decoded ({why})")));
    }
    let near = |a: Option<(f64, f64)>, b: Option<(f64, f64)>| match (a, b) {
        (Some(a), Some(b)) => (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4,
        (None, _) => true,
        _ => false,
    };
    let lost = [
        (dated && made.captured != original.captured, "capture time"),
        (!original.meta.camera.is_empty() && made.meta.camera != original.meta.camera, "camera"),
        (!near(original.meta.gps, made.meta.gps), "location"),
        (original.meta.iso.is_some() && made.meta.iso != original.meta.iso, "ISO"),
        (original.meta.aperture.is_some() && made.meta.aperture != original.meta.aperture, "aperture"),
        (original.kind == MediaKind::Raw && made.camera_format() != original.format, "camera raw format"),
        (original.kind == MediaKind::Raw && made.as_shot_wb != original.as_shot_wb, "white balance"),
    ];
    if let Some((_, what)) = lost.iter().find(|(gone, _)| *gone) {
        return Err(failed(format!("the converted file lost the photo's {what}")));
    }
    Ok(ProbeInfo {
        captured: original.captured.clone(),
        file_modified: original.file_modified.clone(),
        locked: original.locked,
        meta: original.meta.clone(),
        // (what a sidecar's crop and areas were drawn on)
        orientation: original.orientation,
        stated_orientation: original.stated_orientation,
        camera_detail: original.camera_detail,
        focal_length_35mm: original.focal_length_35mm,
        // (an Olympus body's aspect ratio is in its own maker note's place, which a DNG's reader doesn't ask)
        default_crop: made.default_crop.or(original.default_crop),
        ..made
    })
}
