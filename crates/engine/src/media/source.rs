use super::{Arc, DcpProfile, Deserialize, DevelopSettings, MediaKind, Photo, Rgb32f, Rgba8, Serialize, SourceInfo};
use lightcraft_develop::Hdr;
use lightcraft_raster::SourcePixels;

/// Bump when the pipeline's output changes, to invalidate cached thumbnails.
/// 101: upstream's cache versions 90 to 100 merged into this fork, past both sides' numbers (this fork was at 90, upstream
/// at 100): accepted lens geometry when fitting a CR3 camera look against the embedded JPEG (#3138); bundled Nikon D780,
/// D750 and D90 camera profiles (#2093); a conditional-median tone fallback pooled over more than half a stop is refused
/// (#3618); a camera look is fitted and rendered without the file's baseline exposure on top; a camera look whose matrix
/// tinted grey keeps grey neutral (#5230); minority colours measured by the per-photo camera matrix are kept (#4972); the
/// evaluated-mask limit comes from the original photo's size (#5527); older Nikon NEFs are decoded with their as-shot
/// white balance (#6035); per-photo camera tone excludes highly saturated JPEG samples when the others support a curve
/// (#4898); the partial look's bright-pair retry (#631); a partial camera look of a model with measured spectral matrices
/// takes their colour (#3587).
/// 90: upstream's cache versions 84 to 89 merged into this fork, past both sides' numbers (this fork was at 85, upstream
/// at 89): full-size raw demosaic on the white-balanced mosaic with a clip mask (#1328); raw decoding keeps negative
/// channels (#2278); pushed shadows keep the camera profile's colour and tone (#2092); a lens database's vignetting
/// correction reaches the look fit only in the share the camera JPEG shows (#3943); eligible external lens profiles
/// for camera-preview colour alignment (#2675); a fitted matrix whose rows aren't led by their own channel is refused
/// (#3973).
pub const RENDER_CACHE_VERSION: u64 = 101;

/// Thumbnails render at one of these long edges (so window/cell size changes reuse the cache).
pub const THUMB_SIZES: [usize; 4] = [128, 256, 384, 512];

/// Face tiles are rendered at a multiple of this many pixels ([`crate::Session::face_job`]): the
/// tile's size follows the thumbnail slider and the screen's scale, and without steps every size
/// in between would render (and cache) every face again.
pub const FACE_EDGE_STEP: usize = 16;

/// The edge a face tile asked to be `edge` pixels across is rendered at: the next
/// [`FACE_EDGE_STEP`], 16..=512.
pub fn face_edge(edge: usize) -> usize {
    edge.clamp(16, SourceLevel::Thumb.max_edge()).div_ceil(FACE_EDGE_STEP).saturating_mul(FACE_EDGE_STEP).min(SourceLevel::Thumb.max_edge())
}

pub fn thumb_bucket(long_edge: usize) -> usize {
    THUMB_SIZES.iter().copied().find(|s| *s >= long_edge).unwrap_or(512)
}

/// Memory budgets.
pub(super) const THUMB_SOURCE_BYTES: usize = 384 << 20;

/// The least memory kept for rendered previews (when the budget allows it).
pub(super) const RENDERED_MEM_BYTES: usize = 128 << 20;

/// The smallest disk budget for the thumbnail and preview cache.
pub const DISK_CACHE_BYTES: u64 = 2 << 30;
/// Estimated space for a 2048 px JPEG and its grid thumbnails.
pub const DISK_CACHE_PER_PHOTO: u64 = 3 << 19;
/// The default disk budget for a library of `photos`: [`DISK_CACHE_BYTES`], or room for every
/// photo's previews ([`DISK_CACHE_PER_PHOTO`]) when that is more.
pub fn default_disk_cache_bytes(photos: usize) -> u64 {
    disk_cache_bytes(photos, 0)
}

/// Additional space for one view larger than the standard preview, by pixel count.
pub(crate) fn preview_extra_bytes(edge: usize) -> u64 {
    let edge = edge.clamp(2048, 8192) as u64;
    DISK_CACHE_PER_PHOTO * (edge * edge - 2048 * 2048) / (2048 * 2048)
}

/// Count a large selection only once. Apply the minimum after adding the allowance
/// for its previews, so a small library on a large display keeps the same floor.
pub(crate) fn disk_cache_bytes(photos: usize, extra: u64) -> u64 {
    let photos = photos as u64;
    let extra = extra.min(photos.saturating_mul(preview_extra_bytes(8192)));
    DISK_CACHE_BYTES.max(photos.saturating_mul(DISK_CACHE_PER_PHOTO).saturating_add(extra))
}
/// A cached view render this much smaller than asked for still serves the loupe (rounding: a
/// fit of the same frame into a box one pixel different).
pub(super) const VIEW_REUSE_SLACK: f64 = 0.01;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceLevel {
    Thumb,
    Preview,
    /// The original at its native resolution (exports larger than a preview).
    Full,
}

impl SourceLevel {
    pub fn max_edge(self) -> usize {
        match self {
            SourceLevel::Thumb => 512,
            SourceLevel::Preview => 2560,
            SourceLevel::Full => usize::MAX,
        }
    }
    /// Smallest level that can serve an output of `long_edge` pixels.
    pub fn for_size(long_edge: usize) -> SourceLevel {
        match long_edge {
            0..=520 => SourceLevel::Thumb,
            521..=2560 => SourceLevel::Preview,
            _ => SourceLevel::Full,
        }
    }
}

/// Pixels along the source's long edge that an output `out_long` pixels long needs: a crop shows
/// only part of the photo, so its pixels come from a source that many times larger (the source
/// level is chosen from this, or a tight crop shown at its own pixels would be a stretched preview).
/// The crop is bounded as the render bounds it (issue #2555), so one reaching far past the photo
/// doesn't pick a source too small for the frame it renders. Its rect is in the photo as shown
/// (turned by its orientation), so it is measured with the turned size.
pub(super) fn source_edge_needed(p: &Photo, settings: &DevelopSettings, apply_crop: bool, out_long: usize) -> usize {
    let (w, h) = (f64::from(p.width.max(1)), f64::from(p.height.max(1)));
    let (ow, oh) = if settings.orientation.swaps_axes() { (h, w) } else { (w, h) };
    let r = settings.crop.geometry.bounded(ow, oh).rect;
    let shown = if apply_crop { (r.width() * ow).max(r.height() * oh) } else { w.max(h) };
    if !shown.is_finite() || shown < 1.0 {
        return out_long;
    }
    let needed = out_long as f64 * w.max(h) / shown;
    if needed.is_finite() { needed.min(usize::MAX as f64 / 2.0) as usize } else { out_long }
}

/// The size (width, height as shown, before any crop of the photo's own) a photo was catalogued with, for a loader that
/// develops its file: a raw that its camera crops (a Panasonic's in-camera aspect ratio) is developed whole when the photo
/// was catalogued whole and cut to the camera's frame when it was catalogued at that. `None`: the file is not a photo's
/// (a candidate not in the catalog, a test), so it is developed as it always was, in the camera's frame.
pub type Catalogued = Option<(u32, u32)>;

/// How a raw file is decoded for a photo.
#[derive(Clone, Copy, Default)]
pub struct RawDecode<'a> {
    /// The photo's imported camera profile ([`crate::cmd::dcp_profiles`]): a raw file is developed with its colour model.
    pub dcp: Option<&'a DcpProfile>,
    /// Replace a raw's single outlier photosites first ([`DevelopSettings`] `detail.nr_outliers`).
    pub outliers: bool,
    /// The size the photo was catalogued with: which frame its raw is developed in ([`Catalogued`]).
    pub catalogued: Catalogued,
    /// The profile chosen by hand for the photo ([`lightcraft_develop::LensSource::Chosen`], issue #1049), which the
    /// render applies: the camera look is fitted with it, as with a profile the decode looks up itself, unless the file
    /// has its own correction (what its camera JPEG shows).
    pub lens: Option<&'a lightcraft_develop::EmbeddedLens>,
}

/// Decodes a file into a linear Rec.2020 image no larger than `max_edge` (set by the app), as the third argument says
/// (in the frame of a photo catalogued as [`RawDecode::catalogued`] says).
pub type FileLoader = Arc<dyn Fn(&str, usize, RawDecode<'_>) -> Result<(Rgb32f, SourceInfo), String> + Send + Sync>;

/// A synced photo's preview files as a host keeps them in memory (the browser), for a photo whose
/// original that host doesn't have: the bytes of the photo's smart preview, or its mini preview when the
/// long edge wanted is small, by the photo's content hash and the long edge wanted. `None`: the
/// original is here (or may be), or the preview isn't (yet).
pub type ProxyBytes = Arc<dyn Fn(&str, usize) -> Option<Arc<[u8]>> + Send + Sync>;

/// Photos whose arrived previews are remembered at most, until a host takes them ([`MediaCache::note_arrived`]).
pub(super) const ARRIVED_MAX: usize = 4096;

/// A grid cell waiting for its mini preview from the sync server ([`MediaCache::thumb_asks`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbAsk {
    /// [`MediaCache::thumb_tick`] when the cell was last asked for.
    pub tick: u64,
    /// Which came first within a tick: the cells are asked for in the order they are drawn.
    pub seq: u64,
    /// The cell is on screen, not only in the grid's reach above and below it: it is served first.
    pub shown: bool,
}

/// Decodes a file whole into a linear Rec.2020 picture in half floats (a full-size original for 8-bit renders: half the
/// memory of floats, see [`lightcraft_raster::Rgb16f`]), as the second argument says.
pub type CompactLoader = Arc<dyn Fn(&str, RawDecode<'_>) -> Result<(SourcePixels, SourceInfo), String> + Send + Sync>;

/// [`FileLoader`] for a thumbnail: a raw file that keeps smaller copies of its raw image (Lightroom's merged DNGs)
/// develops the smallest that covers `max_edge` (set by the app); the flag says it did. Never used for an export,
/// which must render the full image.
pub type ReducedLoader = Arc<dyn Fn(&str, usize, RawDecode<'_>) -> Result<(Rgb32f, SourceInfo, bool), String> + Send + Sync>;

/// A raw file's embedded (camera-rendered) preview as display sRGB, oriented, no larger than
/// `max_edge` (set by the app). `None`: no usable preview.
pub type PreviewLoader = Arc<dyn Fn(&str, usize) -> Option<Rgba8> + Send + Sync>;

/// Makes a photo's denoised picture when it is not cached yet (an export does not wait for the background queue):
/// `Ok(true)` once it is there, `Ok(false)` when denoise does not apply to this photo (render it plain), `Err` when it
/// should have worked and did not.
pub type MakeProduct = Arc<dyn Fn() -> Result<bool, String> + Send + Sync>;

/// A raw photo's cached AI-denoised picture (see [`crate::denoise`]): where the file is and the key it must have been
/// made with. A file that is missing, damaged or made for something else is a cache miss, never an error.
#[derive(Clone)]
pub struct DenoiseSpec {
    pub product: std::path::PathBuf,
    pub key: String,
    /// Run before the picture is read, by a job that must not render without it (an export).
    pub make: Option<MakeProduct>,
}

/// Decodes a raw file once and develops it twice: as usual, and from the denoised picture in `spec` when that can be
/// read (`None` when it cannot). Both are at most `max_edge` long and the same size.
pub type PairLoader = Arc<dyn Fn(&str, usize, &DenoiseSpec, RawDecode<'_>) -> Result<(Rgb32f, Option<Rgb32f>, SourceInfo), String> + Send + Sync>;

/// A photo's denoised picture next to its plain one, and the last mix of the two that was asked for.
pub struct Twin {
    /// Which product a render actually decoded, so a delayed render cannot replace a different model's source.
    pub(super) product_key: String,
    pub image: SourcePixels,
    /// The Amount (in thousandths) and the picture mixed for it, so dragging other sliders keeps one source picture.
    mix: std::sync::Mutex<Option<(u32, SourcePixels)>>,
}

impl Twin {
    pub fn new(image: impl Into<SourcePixels>) -> Twin {
        Twin { image: image.into(), product_key: String::new(), mix: std::sync::Mutex::new(None) }
    }

    /// Bytes reserved for the twin and its lazy mix, before either cache cost can grow.
    fn bytes(&self) -> usize {
        self.image.bytes().saturating_mul(2)
    }
}

/// Rows a per-pixel step widens of a picture in half floats at a time ([`per_pixel`]).
const STRIP_ROWS: usize = 64;

/// `src` with the per-pixel step `f` applied, held as `src` is: a picture in floats is copied and stepped whole, one in
/// half floats a strip of rows at a time (widened, stepped and narrowed again), so a big original never has a whole
/// float copy made for it. `f` gets each strip with the row it starts at.
pub(crate) fn per_pixel(src: &SourcePixels, f: impl Fn(&mut Rgb32f, usize) + Sync + Send) -> SourcePixels {
    let half = match src {
        SourcePixels::F32(img) => {
            let mut out = (**img).clone();
            f(&mut out, 0);
            return out.into();
        }
        SourcePixels::F16(h) => h,
    };
    let w = half.width.max(1);
    let mut out = lightcraft_raster::Rgb16f::new(half.width, half.height);
    lightcraft_raster::par_rows(&mut out.data, w * STRIP_ROWS, |i, chunk| {
        let y0 = i * STRIP_ROWS;
        let mut strip = half.region(0, y0, half.width, y0 + chunk.len() / w);
        f(&mut strip, y0);
        for (o, p) in chunk.iter_mut().zip(&strip.data) {
            *o = p.map(half::f16::from_f32);
        }
    });
    out.into()
}

/// Pixels and the source interpretation learned while decoding; they must be cached together.
#[derive(Clone)]
pub struct DecodedSource {
    /// The picture: in floats, or for a full-size original in half floats ([`lightcraft_raster::Rgb16f`], half the
    /// memory; its 8-bit renders are the floats' within one level), which a render widens a window of at a time.
    pub image: SourcePixels,
    pub info: Option<SourceInfo>,
    /// A smart preview's stored camera tone curve: the one decoder fact its pixels need that the
    /// catalog's header facts lack (used when `info` is `None`).
    pub camera_tone: Option<lightcraft_pipeline::tone::CameraTone>,
    /// A smart preview's stored camera look (Camera Matching), like `camera_tone`.
    pub camera_match: Option<Arc<lightcraft_pipeline::CameraMatch>>,
    /// A smart preview's stored local tone mapping (Apple ProRAW's gain table map), like `camera_tone`.
    pub local_tone: Option<Arc<lightcraft_pipeline::local_tone::LocalTone>>,
    /// The same picture developed from the AI-denoised mosaic, when the photo has one cached.
    pub denoised: Option<Arc<Twin>>,
    /// The picture last developed in the camera's own look, and the one it was made from ([`Self::develop_input`]).
    pub camera_matched: Arc<std::sync::Mutex<Option<(SourcePixels, SourcePixels)>>>,
    /// The picture last restored by the settings' whole-photo Deblur, the one it was made from and what it was made with
    /// ([`Self::deblurred`]).
    pub restored: Arc<std::sync::Mutex<Option<(SourcePixels, u64, SourcePixels)>>>,
    /// The picture an HDR render starts from, made from the file's gain map or by SDR to HDR, the one it was made from
    /// and the SDR to HDR amount it was made for (its bits; 0 for a gain map) ([`Self::hdr_input`]).
    pub hdr_made: Arc<std::sync::Mutex<Option<(SourcePixels, u32, SourcePixels)>>>,
    /// The imported camera profile (`dcp:…` id) the raw file was developed with, if any: a cached source made with
    /// another one (or none) doesn't stand in for it.
    pub camera_profile: Option<String>,
    /// Decoded with a raw's single outlier photosites replaced (`detail.nr_outliers`).
    pub outliers: bool,
    /// The profile chosen by hand the raw was decoded with ([`RawDecode::lens`]): its camera look was fitted with it, so
    /// a cached source decoded with another one (or none) doesn't stand in for it.
    pub lens: Option<lightcraft_develop::EmbeddedLens>,
    /// These pixels came from the photo's smart preview (an offline original), not from its file.
    /// A refresh must never rebuild a proxy from itself: that would stamp its older look as current.
    pub from_proxy: bool,
    /// Developed from a smaller copy of the raw image that the file keeps ([`ReducedLoader`]), not from the image
    /// itself: good for a thumbnail, never for an export.
    pub reduced: bool,
}

impl DecodedSource {
    pub fn new(image: impl Into<SourcePixels>, info: Option<SourceInfo>) -> Self {
        DecodedSource {
            image: image.into(),
            info,
            camera_tone: None,
            camera_match: None,
            local_tone: None,
            denoised: None,
            camera_matched: Default::default(),
            restored: Default::default(),
            hdr_made: Default::default(),
            camera_profile: None,
            outliers: false,
            lens: None,
            from_proxy: false,
            reduced: false,
        }
    }

    /// Whether this source can stand for one decoded with the chosen profile `lens` ([`RawDecode::lens`]): a raw decode
    /// must match it; anything without a camera look fitted from the file (a rendered file, a smart preview, a demo
    /// scene) has nothing the profile would change.
    pub fn fits_lens(&self, lens: Option<&lightcraft_develop::EmbeddedLens>) -> bool {
        self.lens.as_ref() == lens || self.from_proxy || !self.info.as_ref().is_some_and(|i| i.raw)
    }

    /// Whether this source can stand for one decoded with `outliers`: a raw decode must match it; anything without a
    /// mosaic (a rendered file, a smart preview, a demo scene) has nothing the flag would change. A smart preview's
    /// facts say `raw` for a raw photo, so it is told apart by `from_proxy`.
    pub fn fits_outliers(&self, outliers: bool) -> bool {
        self.outliers == outliers || self.from_proxy || !self.info.as_ref().is_some_and(|i| i.raw)
    }

    /// A smart preview's picture with its stored camera tone curve, camera look and local tone mapping (no decoder
    /// facts).
    pub fn proxy(
        image: Rgb32f,
        camera_tone: Option<lightcraft_pipeline::tone::CameraTone>,
        camera_match: Option<Arc<lightcraft_pipeline::CameraMatch>>,
        local_tone: Option<Arc<lightcraft_pipeline::local_tone::LocalTone>>,
    ) -> Self {
        DecodedSource { camera_tone, camera_match, local_tone, from_proxy: true, ..DecodedSource::new(image, None) }
    }

    /// The picture and facts to develop `s` from: [`Self::image_for`] its Denoise amount with its whole-photo Deblur
    /// ([`Self::deblurred`]) and [`Self::info_or`] `header`, in the camera's own look when `s` has the Camera Matching profile and the source carries that look
    /// ([`lightcraft_pipeline::CameraMatch`]; any other source renders as with `lc.color`). That picture is made once
    /// and kept while the profile stays, so the stages after it are reused as sliders move; a thumbnail-size one is
    /// not kept (rendered once, and its cache entry's cost was counted when it was stored).
    pub fn develop_input(&self, s: &DevelopSettings, header: SourceInfo) -> (SourcePixels, SourceInfo) {
        let image = self.deblurred(self.image_for(s.denoise_amount()), s);
        let mut info = self.info_or(header);
        // (never held while the picture is made: the UI thread reads the cost through it)
        let kept = || self.camera_matched.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(m) = info.camera_match.clone().filter(|_| s.profile.id == lightcraft_pipeline::profiles::CAMERA) else {
            *kept() = None;
            return (image, info);
        };
        info.camera_tone = m.tone;
        let hit = kept().as_ref().filter(|(from, _)| from.ptr_eq(&image)).map(|(_, matched)| matched.clone());
        if let Some(matched) = hit {
            return (matched, info);
        }
        let matched = crate::camera_preview::camera_matched(&image, &m);
        if image.width().max(image.height()) > SourceLevel::Thumb.max_edge() {
            *kept() = Some((image, matched.clone()));
        }
        (matched, info)
    }

    /// The picture an HDR render of `image` (what [`Self::develop_input`] gave) with `hdr` starts from. A source with an
    /// HDR gain ([`SourceInfo::hdr_gain`]: an iPhone HEIC, an Ultra HDR JPEG) gets the highlights its gain map holds, up
    /// to the file's own headroom; a display-referred source without one (a JPEG, a PNG) gets the highlights SDR to HDR
    /// lifts above white ([`Hdr::expand_gain`]); a raw, and any source at an SDR to HDR of 0, is its own HDR input. The
    /// SDR render never uses it, so the SDR look is the base picture's. Made once and kept while `image` and the amount
    /// stay.
    ///
    /// A picture in half floats is widened whole for a gain map and the result kept in half floats.
    // ponytail: the gain map is applied to the whole picture at once; per strip if HDR edits of huge pictures matter
    pub fn hdr_input(&self, image: &SourcePixels, info: &SourceInfo, hdr: &Hdr) -> SourcePixels {
        let expand = if info.hdr_gain.is_some() || info.raw { 0.0 } else { hdr.expand_amount() };
        if info.hdr_gain.is_none() && expand <= 0.0 {
            return image.clone();
        }
        let key = expand.to_bits();
        let kept = || self.hdr_made.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let hit = kept().as_ref().filter(|(from, k, _)| from.ptr_eq(image) && *k == key).map(|(_, _, made)| made.clone());
        if let Some(made) = hit {
            return made;
        }
        let made: SourcePixels = match &info.hdr_gain {
            Some(gain) => {
                let Some(made) = hdr_from_gain(&image.to_f32(), gain) else { return image.clone() };
                match image {
                    SourcePixels::F32(_) => made.into(),
                    SourcePixels::F16(_) => lightcraft_raster::Rgb16f::from_f32(&made).into(),
                }
            }
            None => hdr_from_sdr(image, hdr),
        };
        *kept() = Some((image.clone(), key, made.clone()));
        made
    }

    /// `image`, this source's picture, with what the whole-photo Deblur of `s` changed in it
    /// ([`lightcraft_pipeline::deblur::whole`]). Made once and kept while `image`, the changes and the opacity stay, so the
    /// stages after it are reused as sliders move.
    pub fn deblurred(&self, image: SourcePixels, s: &DevelopSettings) -> SourcePixels {
        // (never held while the picture is made, as the camera's look)
        let kept = || self.restored.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((detail, opacity)) = lightcraft_develop::deblur::whole_of(&s.deblur) else {
            *kept() = None;
            return image;
        };
        let key = detail.digest() ^ u64::from(opacity.to_bits()).rotate_left(32) ^ u64::from(detail.range.to_bits());
        let hit = kept().as_ref().filter(|(from, k, _)| from.ptr_eq(&image) && *k == key).map(|(_, _, made)| made.clone());
        if let Some(made) = hit {
            return made;
        }
        let Some(gain) = lightcraft_pipeline::deblur::whole::WholeGain::new(detail, opacity, image.width(), image.height()) else {
            return image;
        };
        let made = per_pixel(&image, |strip, y0| gain.apply(strip, y0));
        *kept() = Some((image, key, made.clone()));
        made
    }

    /// The picture to develop for a Denoise `amount` (0 to 1, see [`DevelopSettings::denoise_amount`]): the plain one,
    /// the denoised one, or a mix of the two. A mix is made once per amount and kept, so the stages after it are
    /// reused until the amount changes.
    pub fn image_for(&self, amount: f32) -> SourcePixels {
        let Some(twin) = &self.denoised else { return self.image.clone() };
        if amount.is_nan() || amount <= 0.0 || twin.image.width() != self.image.width() || twin.image.height() != self.image.height() {
            return self.image.clone();
        }
        if amount >= 1.0 {
            return twin.image.clone();
        }
        let thousandths = (amount * 1000.0).round().clamp(1.0, 999.0) as u32;
        let mut memo = twin.mix.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((t, img)) = memo.as_ref()
            && *t == thousandths
        {
            return img.clone();
        }
        // (the same size, checked above: `blend` mixes each strip with the same rows of the twin)
        let (a, other) = (thousandths as f32 / 1000.0, twin.image.view());
        let mixed = per_pixel(&self.image, |strip, y0| {
            lightcraft_denoise::product::blend(strip, &other.region(0, y0, strip.width, y0 + strip.height), a);
        });
        *memo = Some((thousandths, mixed.clone()));
        mixed
    }

    /// Cache cost: pixels, decoder tables, mattes, denoised twin and room for its lazy mix.
    pub fn bytes(&self) -> usize {
        let mattes = self.info.as_ref().and_then(|i| i.mattes.as_ref()).map_or(0, |m| m.bytes());
        let local_tone = self.info.as_ref().and_then(|i| i.local_tone.as_ref()).or(self.local_tone.as_ref());
        let local = local_tone.map_or(0, |t| t.map.gains.capacity().saturating_mul(4));
        let color = self.info.as_ref().and_then(|i| i.camera_color.as_ref()).map_or(0, |c| c.bytes());
        let matched = self.camera_matched.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map_or(0, |(_, m)| m.bytes());
        let restored = self.restored.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map_or(0, |(_, _, m)| m.bytes());
        let hdr = self.hdr_made.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map_or(0, |(_, _, m)| m.bytes());
        let gain = self.info.as_ref().and_then(|i| i.hdr_gain.as_ref()).map_or(0, |g| g.gain.data.len());
        let twin = self.denoised.as_ref().map_or(0, |t| t.bytes());
        [std::mem::size_of::<SourceInfo>(), mattes, local, color, twin, matched, restored, hdr, gain]
            .into_iter()
            .fold(self.image.bytes().saturating_add(64), usize::saturating_add)
    }

    /// What to render these pixels against: the decoder's facts, else `header` (the catalog's)
    /// with any stored camera tone curve, camera look and local tone mapping. The original's size comes from `header`
    /// either way: the decoder only sees the level it decoded.
    ///
    /// A lens profile from the lens database is the catalog's too ([`pinned_lens`]): the decoder looks the lens up in
    /// the database in use when it reads the file, which may be newer than the one the photo's profile came from.
    pub fn info_or(&self, header: SourceInfo) -> SourceInfo {
        match &self.info {
            // (the imported profiles are the job's snapshot: the decoder never has them)
            Some(info) => SourceInfo {
                native_long: info.native_long.or(header.native_long),
                native_size: info.native_size.or(header.native_size),
                film_salt: header.film_salt,
                clip_time: header.clip_time,
                lens: pinned_lens(info.lens, header.lens),
                profiles: header.profiles,
                ..info.clone()
            },
            None => SourceInfo {
                camera_tone: self.camera_tone.or(header.camera_tone),
                camera_match: self.camera_match.clone().or(header.camera_match),
                local_tone: self.local_tone.clone().or(header.local_tone),
                ..header
            },
        }
    }
}

/// `img` fitted within `max_edge × max_edge` (never enlarged), read as it is held.
fn fit_view(img: lightcraft_raster::PixelView<'_>, max_edge: usize, filter: lightcraft_raster::resample::Filter) -> Rgb32f {
    let (w, h) = (img.width().max(1) as f64, img.height().max(1) as f64);
    let k = (max_edge as f64 / w.max(h)).min(1.0);
    lightcraft_raster::resample::resize_view(img, ((w * k).round() as usize).max(1), ((h * k).round() as usize).max(1), filter)
}

/// `image` (linear working light) with its file's gain map applied in full: the HDR rendition, SDR white = 1 and the
/// highlights above it up to the headroom the file declares. `None` when the map is unusable.
pub fn hdr_from_gain(image: &Rgb32f, gain: &lightcraft_codecs::gainmap::JpegGainMap) -> Option<Rgb32f> {
    let mut hdr = image.clone();
    lightcraft_codecs::gainmap::apply(&mut hdr.data, hdr.width, hdr.height, &gain.gain, &gain.meta, 1.0).ok()?;
    Some(hdr)
}

/// `image` (a display-referred picture in linear working light) with SDR to HDR's gain ([`Hdr::expand_gain`]) on each
/// pixel's luminance: the HDR rendition of a photo without HDR data of its own. Every channel of a pixel gets the same
/// gain, so its hue and saturation stay.
pub fn hdr_from_sdr(image: &SourcePixels, hdr: &Hdr) -> SourcePixels {
    let y = lightcraft_color::LUMA_2020;
    per_pixel(image, |strip, _| {
        for p in &mut strip.data {
            let g = hdr.expand_gain(y[0] * p[0] + y[1] * p[1] + y[2] * p[2]);
            *p = p.map(|v| v * g);
        }
    })
}

/// The lens profile a render uses: the file's own correction as decoded (`decoded`, it is part of the file), else the
/// catalog's database profile (`catalog`, [`lightcraft_catalog::Photo::embedded_lens`]). A file correction the
/// catalog still holds but the decode no longer finds (the original was replaced) is not restored, and a profile chosen
/// by hand ([`lightcraft_develop::LensSource::Chosen`]) is used over the file's own. A database profile
/// is never taken from the decode, so a cached render, a fresh decode and the Optics panel all use the one profile the photo holds, and a
/// change to it (a database update looked up again, `cmd::lens_refresh`) changes the render keys
/// ([`super::quick::lens_key`]).
pub(crate) fn pinned_lens(
    decoded: Option<lightcraft_develop::EmbeddedLens>,
    catalog: Option<lightcraft_develop::EmbeddedLens>,
) -> Option<lightcraft_develop::EmbeddedLens> {
    use lightcraft_develop::LensSource;
    match (decoded, catalog) {
        // a profile the user chose wins over the file's own correction (issue #1049)
        (_, Some(c)) if c.source == LensSource::Chosen => Some(c),
        (Some(l), _) if l.source == LensSource::File => Some(l),
        (_, catalog) => catalog.filter(|c| c.source == LensSource::Database),
    }
}

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one per job, moved with it
pub enum SourceRef {
    Loaded(Box<DecodedSource>),
    /// A larger decoded source of the photo, fitted to `max_edge` by the worker: the thumbnail of
    /// the photo open in the loupe is cut from its preview-level source instead of decoding the
    /// file again (a second or more for a 64 MP raw).
    Fit {
        from: Box<DecodedSource>,
        max_edge: usize,
    },
    Demo {
        scene: Box<lightcraft_scenes::Scene>,
        max_edge: usize,
    },
    File {
        path: String,
        max_edge: usize,
        loader: Option<FileLoader>,
        /// The photo's smart preview, used when the original can't be read (offline drive). The
        /// UI thread never checks whether the original is there; the render worker finds out.
        fallback: Option<crate::smart::PreviewPath>,
        /// The photo has a cached denoised picture: load it with the plain one (see [`PairLoader`]).
        denoise: Option<(DenoiseSpec, PairLoader)>,
        /// The photo's imported camera profile (id and profile): its raw file is developed with it.
        camera_profile: Option<(String, Arc<DcpProfile>)>,
        /// Replace a raw's single outlier photosites before developing it (`detail.nr_outliers`).
        outliers: bool,
        /// The profile chosen by hand for the photo ([`RawDecode::lens`]).
        lens: Option<Box<lightcraft_develop::EmbeddedLens>>,
        /// A thumbnail's loader, used instead of `loader` (see [`ReducedLoader`]); `None` for every other job.
        reduced: Option<ReducedLoader>,
        /// The size the photo was catalogued with: which frame its raw is developed in ([`Catalogued`]).
        catalogued: Catalogued,
        /// Load the whole picture in half floats with this, instead of `loader` (a full-size original for 8-bit
        /// renders: used when `max_edge` asks for the whole picture); `None` for every other job, a deep export's
        /// included.
        compact: Option<CompactLoader>,
    },
    /// A smart preview standing in for a missing original.
    Smart {
        path: crate::smart::PreviewPath,
        /// A single synchronous job keeps validated pixels if the proxy is unlinked before it runs.
        decoded: Option<Box<DecodedSource>>,
    },
    /// A synced photo whose original isn't on this device ([`crate::sync`]): its smart preview,
    /// else its mini preview (the other way round for thumbnails), whichever has been downloaded.
    Synced {
        smart: std::path::PathBuf,
        mini: std::path::PathBuf,
        max_edge: usize,
    },
    /// A synced photo whose original this device (a browser) doesn't have: its smart or mini
    /// preview, as the bytes the host holds ([`MediaCache::proxy_bytes`]).
    Bytes {
        bytes: Arc<[u8]>,
        max_edge: usize,
    },
}

impl SourceRef {
    /// The picture in floats (a full-size one held in half floats is widened: for readers of small pictures).
    pub fn load(&self) -> Result<Arc<Rgb32f>, String> {
        self.load_source().map(|s| s.image.to_f32())
    }

    /// Resolve this reference to pixels and decoder facts, trying a compatible proxy when its original cannot be read.
    pub fn load_source(&self) -> Result<DecodedSource, String> {
        let image = match self {
            SourceRef::Loaded(a) => return Ok((**a).clone()),
            SourceRef::Fit { from, max_edge } => {
                if from.image.width().max(from.image.height()) <= *max_edge {
                    return Ok((**from).clone());
                }
                // Lanczos, not a box average: a box at 2-3:1 halves the contrast of detail near
                // the output's resolution limit and aliases what is finer
                let image = fit_view(from.image.view(), *max_edge, lightcraft_raster::resample::Filter::Lanczos3);
                return Ok(DecodedSource {
                    image: image.into(),
                    denoised: None,
                    camera_matched: Default::default(),
                    restored: Default::default(),
                    hdr_made: Default::default(),
                    ..(**from).clone()
                });
            }
            SourceRef::Demo { scene, max_edge } => crate::demo::scene_pixels(scene, *max_edge)?,
            SourceRef::File { path, max_edge, loader, fallback, denoise, camera_profile, outliers, lens, reduced, catalogued, compact } => {
                let with = RawDecode {
                    dcp: camera_profile.as_ref().map(|(_, p)| p.as_ref()),
                    outliers: *outliers,
                    catalogued: *catalogued,
                    lens: lens.as_deref(),
                };
                let made_lens = lens.as_deref().copied();
                let made_with = camera_profile.as_ref().map(|(id, _)| id.clone());
                let decoded = |image: SourcePixels, info: SourceInfo, reduced: bool| DecodedSource {
                    reduced,
                    camera_profile: made_with.clone(),
                    outliers: *outliers,
                    lens: made_lens,
                    ..DecodedSource::new(image, Some(info))
                };
                // (a whole picture only: a read narrowed to the size an export needs is the loader's)
                let plain = || match (reduced, compact.as_ref().filter(|_| *max_edge == usize::MAX), loader) {
                    (Some(l), _, _) => l(path, *max_edge, with).map(|(image, info, reduced)| decoded(image.into(), info, reduced)),
                    (None, Some(c), _) => c(path, with).map(|(image, info)| decoded(image, info, false)),
                    (None, None, Some(l)) => l(path, *max_edge, with).map(|(image, info)| decoded(image.into(), info, false)),
                    (None, None, None) => Err(format!("no decoder available for {path}")),
                };
                // the denoised picture comes with the plain one from a single decode; when it cannot be read the
                // pair loader gives the plain picture alone (the cached file is never a reason to fail a render)
                let r = match denoise {
                    Some((spec, pair)) => {
                        // a job that needs the denoised picture has it made first; if that fails the job fails (no smart
                        // preview stands in: an export must not quietly come out without the denoise it was asked for)
                        let made = match &spec.make {
                            Some(make) => make()?,
                            None => true,
                        };
                        if made {
                            pair(path, *max_edge, spec, with).and_then(|(image, twin, info)| {
                                if spec.make.is_some() && twin.is_none() {
                                    return Err("the cached AI Denoise picture could not be read; clear the denoise cache and retry".into());
                                }
                                // (a full-size pair for 8-bit renders is held in half floats too, both pictures)
                                let keep = |img: Rgb32f| -> SourcePixels {
                                    if compact.is_some() && *max_edge == usize::MAX { SourcePixels::from(img).compact() } else { img.into() }
                                };
                                Ok(DecodedSource {
                                    denoised: twin.map(|t| Arc::new(Twin { product_key: spec.key.clone(), ..Twin::new(keep(t)) })),
                                    camera_profile: made_with.clone(),
                                    outliers: *outliers,
                                    lens: made_lens,
                                    ..DecodedSource::new(keep(image), Some(info))
                                })
                            })
                        } else {
                            plain()
                        }
                    }
                    None => plain(),
                };
                // An offline original renders from its smart preview (no decoder facts: header ones).
                return match (r, fallback) {
                    #[cfg(not(target_arch = "wasm32"))]
                    (Err(e), Some(sp)) if denoise.as_ref().is_none_or(|(spec, _)| spec.make.is_none()) && sp.any_file_exists() => {
                        sp.load().map_err(|e2| format!("{e}; smart preview: {e2}"))
                    }
                    (r, _) => r,
                };
            }
            #[cfg(not(target_arch = "wasm32"))]
            SourceRef::Smart { path, decoded } => return decoded.as_deref().cloned().map_or_else(|| path.load(), Ok),
            #[cfg(not(target_arch = "wasm32"))]
            SourceRef::Synced { smart, mini, max_edge } => {
                let order = if *max_edge <= crate::cloud_sync::MINI_EDGE { [mini, smart] } else { [smart, mini] };
                let Some(path) = order.into_iter().find(|p| crate::smart::is_valid(p)) else {
                    return Err("this photo's preview is still downloading".into());
                };
                let mut s = crate::smart::load(path)?;
                if s.image.width().max(s.image.height()) > *max_edge {
                    s.image = fit_view(s.image.view(), *max_edge, lightcraft_raster::resample::Filter::Mitchell).into();
                }
                return Ok(s);
            }
            #[cfg(target_arch = "wasm32")]
            SourceRef::Smart { .. } | SourceRef::Synced { .. } => return Err("smart previews are not available here".into()),
            SourceRef::Bytes { bytes, max_edge } => {
                let mut source = crate::smart::decode_source(bytes)?;
                if source.image.width().max(source.image.height()) > *max_edge {
                    source.image = fit_view(source.image.view(), *max_edge, lightcraft_raster::resample::Filter::Mitchell).into();
                }
                return Ok(source);
            }
        };
        Ok(DecodedSource::new(image, None))
    }
}

/// What an import learns from a file header (set by the app from `lightcraft-codecs`/`-raw`).
#[derive(Clone, Debug, Default)]
pub struct ProbeInfo {
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub kind: MediaKind,
    pub file_size: u64,
    pub captured: Option<String>,
    /// The file's modification time (ISO 8601, the clock of [`crate::import::system_clock`]): the
    /// capture date of a file whose metadata has none, as Lightroom does (exports saved without
    /// metadata would otherwise all land under "Unknown Date").
    pub file_modified: Option<String>,
    /// The file has the Read-Only attribute (a camera's protect function sets it): [`lightcraft_catalog::Photo::locked`].
    pub locked: bool,
    pub meta: lightcraft_catalog::Meta,
    /// The 35 mm equivalent focal length the file's Exif records (the library doesn't keep it): a full-frame body
    /// shooting a crop says so this way. A lens profile chosen by hand is read for that crop (issue #1049).
    pub focal_length_35mm: Option<f64>,
    pub as_shot_wb: Option<(f64, f64)>,
    /// Hash of the file's bytes (hex), for duplicate detection. When it is a 32-digit content hash of the whole file
    /// (as the native probe computes it: the old or the new, [`lightcraft_preview::KnownHashes`]),
    /// Import → Copy verifies each copy against it instead of reading the source again.
    pub content_hash: Option<String>,
    /// Lens corrections embedded in the file (DNG opcodes).
    pub embedded_lens: Option<lightcraft_develop::EmbeddedLens>,
    /// An Apple ProRAW carrying its local tone map (`ProfileGainTableMap`): its import turns Camera
    /// local tone mapping on.
    pub proraw_local_tone: bool,
    /// The sharpening, noise reduction, clarity and texture a raw's camera recorded in it (`crd:` XMP,
    /// [`crate::camera_detail`]): its import look starts from them when the Import setting asks.
    pub camera_detail: Option<lightcraft_develop::CameraDetail>,
    /// The file's embedded XMP packet, or one made from its Exif rating, for any format: its rating, label and
    /// keywords, and a raw's develop settings stored inside the file.
    pub xmp: Option<String>,
    /// The part of [`ProbeInfo::orientation`] the photo is shown by: the file's Exif orientation (a raw's decoder),
    /// without one only the file's XMP states. Face boxes read as drawn on the stored photo
    /// ([`lightcraft_meta::RegionFrame::Stored`]) turn by this alone.
    pub stated_orientation: Option<lightcraft_geom::Orientation>,
    /// A raw variant that can't be decoded yet: why. The file is described (and will be shown and
    /// edited) from its embedded preview; see [`lightcraft_catalog::Photo::preview_only`].
    pub preview_only: Option<String>,
    /// How the stored image is turned into the oriented one `width × height` describes (the
    /// file's EXIF orientation, as the decoder applies it); `None` when not known. Lightroom's
    /// saved Upright matrices are in the stored frame ([`crate::crs::SavedUpright`]).
    pub orientation: Option<lightcraft_geom::Orientation>,
    /// A video clip's length in seconds (`None` for a picture).
    pub duration: Option<f64>,
    /// The log profile a video clip's file says it was recorded with ([`lightcraft_video::VideoInfo::log`]). Import puts it into the
    /// clip's import look ([`crate::import::apply_default_log`]), so the clip opens as its camera saw the scene, unedited.
    pub log: Option<lightcraft_color::log::LogProfile>,
    /// A crop the file asks for by itself, `[x0, y0, x1, y1]` as fractions of the picture shown (after
    /// [`Self::orientation`]): an Olympus / OM System ORF shot at 3:2, 16:9 or 1:1 holds the whole 4:3 sensor area and
    /// its JPEG preview, and says which frame the camera's own JPEG was cut to
    /// ([`lightcraft_raw::olympus_aspect_frame`]). Import puts it into the photo's import look
    /// ([`crate::import::apply_default_crop`]), so it is not an edit and the crop tool can widen it.
    pub default_crop: Option<[f64; 4]>,
    /// What this raw's camera crops by itself, when it does ([`CameraCrop`]; a Panasonic's in-camera aspect ratio).
    /// `width` × `height` above are the camera's frame, as every photo imported before has them; a photo given the whole
    /// sensor's size and this frame as its import crop is what [`crate::import::commit_prepared`] makes of it.
    pub camera_crop: Option<CameraCrop>,
    /// The camera's raw this DNG was made of by an import, when it says so ([`lightcraft_raw::made_from`]): it is developed
    /// as that raw, and the photo has to know ([`lightcraft_catalog::Photo::converted_from`]).
    pub converted_from: Option<lightcraft_catalog::ConvertedFrom>,
}

/// A raw its camera crops by itself, and the frame it crops to. A Panasonic's embedded JPEG shows the whole area its
/// sensor recorded whatever the aspect-ratio setting, and the decoder develops only the frame the setting cuts. A photo
/// imported whole is catalogued with `whole` as its size and `frame` as its import crop, so the Crop tool can widen it to
/// the whole sensor; one catalogued with `framed` (every photo imported before) is developed in the camera's frame as it
/// always was ([`Catalogued`]).
#[derive(Clone, Debug, PartialEq)]
pub struct CameraCrop {
    /// The whole area's width and height, as shown (turned by the file's orientation).
    pub whole: (u32, u32),
    /// The camera's frame's width and height, as shown.
    pub framed: (u32, u32),
    /// The camera's frame in the whole area, `[x0, y0, x1, y1]` as fractions of it, as shown.
    pub frame: [f64; 4],
    /// The file's lens correction in the whole area's frame (the one the probe's own is in the camera's frame): what
    /// a photo catalogued whole is given.
    pub lens: Option<lightcraft_develop::EmbeddedLens>,
}

impl ProbeInfo {
    /// The file develops as a raw: not one shown from its embedded preview, which is a rendered file
    /// ([`lightcraft_catalog::Photo::develops_raw`] once the photo is made from this).
    pub fn develops_raw(&self) -> bool {
        self.kind == lightcraft_catalog::MediaKind::Raw && self.preview_only.is_none()
    }

    /// Read the face regions again in the frame `frame` says ([`crate::sidecar::XmpPrefs::region_frame`]). A probe
    /// reads them as [`lightcraft_meta::RegionFrame::Detect`] does, from the file alone; the library's setting is the session's, so
    /// it is applied to what the probe found: the packet's boxes as written are turned once, by the file's
    /// orientation the file states (not one only its XMP does), replacing the probe's. Nothing changes under `Detect`, with no regions, or when the packet's
    /// regions say how the photo was turned (`mwg-rs:Rotation`).
    pub fn reframe_regions(&mut self, frame: lightcraft_meta::RegionFrame) {
        if frame == lightcraft_meta::RegionFrame::Detect || self.meta.regions.is_empty() {
            return;
        }
        let Some(orientation) = self.stated_orientation else { return };
        let Some(xmp) = self.xmp.as_deref().and_then(|x| lightcraft_meta::parse_xmp(x).ok()) else { return };
        let Some(drawn_on) = xmp.region_frame_hint() else { return };
        if xmp.metadata.regions.is_empty() {
            return;
        }
        let stored = if orientation.swaps_axes() { (self.height, self.width) } else { (self.width, self.height) };
        self.meta.regions = xmp.metadata.regions;
        lightcraft_meta::upright_regions(&mut self.meta.regions, frame, drawn_on, orientation, Some(stored));
    }

    /// The stored image's frame: its orientation and its size before that orientation, when both
    /// are known (see [`crate::sidecar::SidecarData::set_frame`]).
    pub fn stored_frame(&self) -> Option<crate::sidecar::StoredFrame> {
        crate::sidecar::StoredFrame::of_shown(self.orientation?, f64::from(self.width), f64::from(self.height))
    }

    /// The format the file is developed as ([`lightcraft_catalog::Photo::camera_format`]).
    pub fn camera_format(&self) -> &str {
        lightcraft_catalog::camera_format(&self.format, self.converted_from.as_ref())
    }
}

/// Describes the file at a path. The content hash it gives is the one the file has in the library the
/// [`lightcraft_preview::KnownHashes`] describe ([`crate::Session::known_hashes`]): pass them, so a file the library had
/// before HB-532 keeps its old hash.
pub type FileProbe = Arc<dyn Fn(&str, &lightcraft_preview::KnownHashes) -> Result<ProbeInfo, String> + Send + Sync>;
