//! A picture as a HEIC, a JPEG or a JPEG XL: its pixels, its colours and what the file says of them.
//!
//! The picture is encoded with the colour profile it has where the new format can hold it, with its Exif block as it is (the maker
//! note's offsets stay right) and its XMP packet. Then the new file is decoded and both pictures are compared by area
//! ([`same_look`]): not how much detail a quality keeps, which is what a quality is for, but that it is the same picture, the
//! same way up, in the same colours.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use lightcraft_codecs::gainmap::{self, JpegGainMap};
use lightcraft_codecs::{
    ChromaSubsampling, DecodeOptions, Decoded, EncodeImage, EncodeMeta, Format, JxlColour, JxlOptions, NamedSpace, SpaceOrigin, Trc, encode::Samples,
    icc,
};
use lightcraft_geom::Orientation;
use lightcraft_raster::{Image, Rgb32f};

use super::{Job, Made, No, PhotoFormat, PhotosTo, WhyKept, failed, no};

/// Share of a picture's pixels that may lie outside the new file's colours (noise at the edge of a gamut).
const OUT_OF_GAMUT: f64 = 1e-4;

impl Job<'_> {
    pub(super) fn picture(&self, bytes: &[u8]) -> Result<Made, No> {
        let Some(to) = self.convert.photos else { return Err(failed("pictures aren't converted")) };
        let format = match lightcraft_codecs::sniff(bytes) {
            Some(f @ (Format::Jpeg | Format::Png | Format::Tiff | Format::WebP | Format::Avif | Format::Heif | Format::Jxl | Format::Bmp)) => f,
            Some(f) => return no(WhyKept::Unsupported, format!("{} files aren't converted", f.extension().to_uppercase())),
            None => return no(WhyKept::Unsupported, "a file of an unknown kind"),
        };
        let extras = lightcraft_codecs::extras(bytes);
        if extras.pictures || extras.layers {
            return no(WhyKept::Several, if extras.layers { "the file holds layers" } else { "the file holds more than one picture" });
        }
        if extras.motion {
            return no(WhyKept::Motion, "a motion photo: its clip is in the same file");
        }
        if extras.depth && to.format != PhotoFormat::Heic {
            return no(WhyKept::Depth, "the file holds a depth map, which the other format can't");
        }
        // (a HEIC's HDR rendition can go into a JPEG; nothing here writes one into a JPEG XL)
        let gain = if extras.gain_map && to.format == PhotoFormat::Jpeg { gainmap::read(bytes) } else { None };
        if extras.gain_map && gain.is_none() && to.format != PhotoFormat::Heic {
            return no(WhyKept::Hdr, "the photo has an HDR rendition, which would be lost");
        }
        self.go_on()?;
        let made = match to.format {
            PhotoFormat::Heic => self.heic(bytes, to.quality)?,
            PhotoFormat::Jxl if to.lossless && format == Format::Jpeg => repacked(bytes)?,
            _ => encoded(bytes, format, to, gain)?,
        };
        self.go_on()?;
        self.check_size(made.len(), bytes.len())?;
        let kept = lightcraft_codecs::extras(&made);
        if extras.gain_map && !kept.gain_map {
            return no(WhyKept::Hdr, "the photo's HDR rendition didn't get into the new file");
        }
        if extras.depth && !kept.depth {
            return no(WhyKept::Depth, "the photo's depth map didn't get into the new file");
        }
        same_look(bytes, &made)?;
        Ok(Made { bytes: made, extension: to.format.extension() })
    }

    /// The host writes the file, beside where it will be: a name of its own, gone again when this returns.
    fn heic(&self, bytes: &[u8], quality: u8) -> Result<Vec<u8>, No> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        struct Gone(std::path::PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let Some(encoder) = super::heic_encoder() else { return no(WhyKept::Unsupported, "this app has no HEIC encoder") };
        let d = lightcraft_codecs::decode(bytes, DecodeOptions::fit(LOOK, LOOK)).map_err(failed)?;
        check_samples(&d, false)?;
        if see_through(&d) {
            return no(WhyKept::Transparency, "the picture has transparent parts");
        }
        drop(d);
        std::fs::create_dir_all(self.dir).map_err(failed)?;
        let name = format!(".converting-{}-{}.heic", std::process::id(), NEXT.fetch_add(1, Relaxed));
        let out = Gone(self.dir.join(name));
        encoder(std::path::Path::new(self.path), &out.0, quality).map_err(failed)?;
        let made = std::fs::read(&out.0).map_err(|e| failed(format!("the encoder wrote no file ({e})")))?;
        match lightcraft_codecs::sniff(&made) {
            Some(Format::Heif) => Ok(made),
            _ => Err(failed("the encoder wrote something else than a HEIC file")),
        }
    }
}

/// A JPEG as a JPEG XL that gives the same JPEG again.
fn repacked(bytes: &[u8]) -> Result<Vec<u8>, No> {
    let (_, xmp) = lightcraft_meta::extract_with_xmp(bytes);
    let says = says(bytes, Format::Jpeg, 1, false, true);
    let orientation = lightcraft_codecs::read_header(bytes).map_err(failed)?.orientation;
    lightcraft_codecs::jpeg_to_jxl(bytes, says.exif.as_deref(), xmp.or(says.xmp).as_deref(), orientation).map_err(failed)
}

/// What a picture file says besides its pixels.
struct Says {
    exif: Option<Vec<u8>>,
    xmp: Option<String>,
}

/// The Exif block and XMP packet of `bytes` for a file whose picture is stored as `orientation` (the Exif says), with its sides
/// changed about (`turned`) or not; `as_is`: exactly the ones it has. A file without them (a TIFF's Exif is the file itself, IPTC is
/// neither) gets ones with what could be read.
fn says(bytes: &[u8], format: Format, orientation: u16, turned: bool, as_is: bool) -> Says {
    let (mut m, xmp) = lightcraft_meta::extract_with_xmp(bytes);
    // (the pixels say how they lie; what is written here says nothing of it)
    let bare = |m: &mut lightcraft_meta::Metadata| (m.orientation, m.width, m.height) = (None, None, None);
    bare(&mut m);
    let block = if format == Format::Tiff { None } else { lightcraft_meta::exif_block(bytes) };
    let exif = match block {
        Some(b) if as_is => Some(b.into_owned()),
        Some(b) => Some(lightcraft_codecs::exif_with_orientation(&b, orientation, turned)),
        None if m == lightcraft_meta::Metadata::default() => None,
        None => Some(lightcraft_meta::write_exif(&lightcraft_meta::Metadata { orientation: Some(Orientation::from_exif(orientation)), ..m.clone() })),
    };
    let xmp = match xmp {
        Some(x) if as_is => Some(x),
        // areas drawn on the picture (faces, a crop) are given as it was stored
        Some(x) if turned && (x.contains("mwg-rs:") || x.contains("crs:Crop")) => Some(lightcraft_meta::write_xmp(&m, None)),
        Some(x) => Some(with_xmp_orientation(&x, orientation)),
        // (keywords, a title: said in IPTC, which the new file has no place for)
        None => {
            let mut in_exif = exif.as_deref().map(lightcraft_meta::read_exif).unwrap_or_default();
            bare(&mut in_exif);
            Some(&m).filter(|m| **m != in_exif).map(|m| lightcraft_meta::write_xmp(m, None))
        }
    };
    Says { exif, xmp }
}

/// `xmp` with its `tiff:Orientation`, if it states one, saying `to`.
fn with_xmp_orientation(xmp: &str, to: u16) -> String {
    let mut out = xmp.to_string();
    for (open, close) in [("tiff:Orientation=\"", '"'), ("tiff:Orientation='", '\''), ("<tiff:Orientation>", '<')] {
        if let Some((head, rest)) = out.split_once(open)
            && let Some((value, tail)) = rest.split_once(close)
            && value.trim().len() == 1
        {
            out = format!("{head}{open}{to}{close}{tail}");
        }
    }
    out
}

/// Refuse pixels the new file can't hold: `deep` when it takes 16 bits.
fn check_samples(d: &Decoded, deep: bool) -> Result<(), No> {
    if d.cmyk {
        return no(WhyKept::Colours, "a CMYK picture");
    }
    if d.space.origin == SpaceOrigin::IccUnsupported {
        return no(WhyKept::Colours, "its colour profile can't be read");
    }
    if d.space.trc.as_ref().is_some_and(|t| t.iter().any(|t| matches!(t, Trc::Pq | Trc::Hlg))) {
        return no(WhyKept::Hdr, "an HDR picture");
    }
    if d.float {
        return no(WhyKept::Bits, "a floating-point picture");
    }
    if d.bit_depth > 8 && !deep {
        return no(WhyKept::Bits, format!("the picture has {} bits a colour, the other format 8", d.bit_depth));
    }
    Ok(())
}

fn see_through(d: &Decoded) -> bool {
    d.alpha.as_ref().is_some_and(|a| a.data.iter().any(|v| *v < 0.998))
}

/// The colours a file's samples are written in.
struct Colours {
    space: NamedSpace,
    /// One curve per channel.
    trc: [Trc; 3],
    /// The samples stay in the source's own space: nothing is converted, only the curve put back.
    own: bool,
    /// Also when they do, 8 bits hold them no worse than the source.
    same_curve: bool,
    icc: Option<Vec<u8>>,
    jxl: JxlColour,
}

fn standard(space: NamedSpace, own: bool) -> Colours {
    let t = if space == NamedSpace::Rec2020 { Trc::Rec709 } else { space.trc() };
    let jxl = match space {
        NamedSpace::DisplayP3 => JxlColour::DisplayP3,
        NamedSpace::Rec2020 => JxlColour::Rec2020,
        _ => JxlColour::Srgb,
    };
    Colours { space, trc: [t.clone(), t.clone(), t], own, same_curve: false, icc: Some(icc::write_named(space)), jxl }
}

/// The smallest of the spaces a JPEG XL names that holds every colour of `d` (`widest`: the widest that may be taken).
fn holding(d: &Decoded, widest: NamedSpace) -> Result<Colours, No> {
    for space in [NamedSpace::Srgb, NamedSpace::DisplayP3, NamedSpace::Rec2020] {
        if d.space.named == Some(space) {
            return Ok(standard(space, true));
        }
        let m = d.space.to_space(&space.rgb_space());
        let out = d.image.data.iter().filter(|p| m.apply_f32(**p).iter().any(|v| *v < -0.002 || *v > 1.002)).count();
        if out as f64 <= d.image.data.len() as f64 * OUT_OF_GAMUT {
            return Ok(standard(space, false));
        }
        if space == widest {
            break;
        }
    }
    no(WhyKept::Colours, "the picture has colours the other format can't hold")
}

/// The colours the new file gets: the source's own where it can say them.
fn colours(d: &Decoded, to: PhotosTo) -> Result<Colours, No> {
    let own = d.space.trc.clone().filter(|t| !t.iter().all(Trc::is_linear));
    let profile = d.icc.clone().filter(|_| d.space.origin == SpaceOrigin::IccMatrixTrc && !d.grayscale);
    // a lossy JPEG XL names its space, it can't carry a profile
    if to.format == PhotoFormat::Jxl && !to.lossless {
        let c = if d.grayscale { standard(NamedSpace::Srgb, true) } else { holding(d, NamedSpace::Rec2020)? };
        let same_curve = own.is_some_and(|t| t.iter().zip(&c.trc).all(|(a, b)| a.approx_eq(b, 1e-3)));
        return Ok(Colours { icc: None, same_curve, ..c });
    }
    let named = if d.grayscale { Some(NamedSpace::Srgb) } else { d.space.named };
    match (own, profile, named) {
        (Some(trc), Some(icc), space) => {
            Ok(Colours { space: space.unwrap_or(NamedSpace::Srgb), trc, own: true, same_curve: true, icc: Some(icc), jxl: JxlColour::Srgb })
        }
        (Some(trc), None, Some(space)) => {
            // (nothing said is sRGB, and says it still)
            let untagged = d.space.origin == SpaceOrigin::Untagged && to.format == PhotoFormat::Jpeg;
            let icc = if trc[0].approx_eq(&space.trc(), 1e-4) { icc::write_named(space) } else { icc::write_matrix_trc(&space.rgb_space(), &trc[0]) };
            Ok(Colours { space, trc, own: true, same_curve: true, icc: (!untagged).then_some(icc), jxl: JxlColour::Srgb })
        }
        _ if to.lossless => no(WhyKept::Colours, "its colour profile is of a kind that can't be kept exactly"),
        _ => holding(d, NamedSpace::DisplayP3),
    }
}

/// Encoded samples of `max` steps, `channels` each pixel, upright or as stored.
struct Codes {
    width: usize,
    height: usize,
    channels: u8,
    data: Vec<u16>,
}

/// The samples of `d` in `c`, `max` the highest; its alpha too when `alpha`. `exact`: each must be the very step the file held.
fn codes(d: &Decoded, c: &Colours, max: u16, alpha: bool, exact: bool) -> Result<Codes, No> {
    let m = if c.own { lightcraft_color::Mat3::IDENTITY } else { d.space.to_space(&c.space.rgb_space()) };
    let steps = usize::from(max);
    // the light at which each step gives way to the next, and the light of each step
    let edges = c.trc.each_ref().map(|t| (0..steps).map(|i| t.to_linear((i as f32 + 0.5) / steps as f32)).collect::<Vec<f32>>());
    let light = c.trc.each_ref().map(|t| (0..=steps).map(|i| t.to_linear(i as f32 / steps as f32)).collect::<Vec<f32>>());
    let channels = if alpha { 4 } else { 3 };
    let (width, height) = (d.image.width, d.image.height);
    let mut data = vec![0u16; width.saturating_mul(height).saturating_mul(channels)];
    let off = AtomicU64::new(0);
    let plane = d.alpha.as_ref().filter(|_| alpha);
    lightcraft_raster::par_rows(&mut data, width.saturating_mul(channels).max(1), |y, row| {
        let first = y.saturating_mul(width);
        for (x, (out, p)) in row.chunks_exact_mut(channels).zip(d.image.data.get(first..).unwrap_or_default()).enumerate() {
            let p = if c.own { *p } else { m.apply_f32(*p) };
            for ((o, v), (edges, light)) in out.iter_mut().zip(p).zip(edges.iter().zip(&light)) {
                let at = edges.partition_point(|e| *e <= v);
                *o = at as u16;
                if exact && light.get(at).is_none_or(|l| (l - v).abs() > 1e-6 + 1e-6 * v.abs()) {
                    off.fetch_add(1, Relaxed);
                }
            }
            if let (Some(a), Some(o)) = (plane.and_then(|a| a.data.get(first + x)), out.get_mut(3)) {
                *o = (a.clamp(0.0, 1.0) * f32::from(max)).round() as u16;
            }
        }
    });
    match off.into_inner() {
        0 => Ok(Codes { width, height, channels: channels as u8, data }),
        n => Err(failed(format!("{n} samples can't be kept exactly"))),
    }
}

impl Codes {
    fn turned(self, o: Orientation) -> Codes {
        fn image<const N: usize>(c: Codes, o: Orientation) -> Codes
        where
            [u16; N]: Default,
        {
            let data = c.data.as_chunks::<N>().0.to_vec();
            let i = Image { width: c.width, height: c.height, data }.into_oriented(o);
            Codes { width: i.width, height: i.height, channels: c.channels, data: i.data.into_iter().flatten().collect() }
        }
        if o == Orientation::Normal {
            self
        } else if self.channels == 4 {
            image::<4>(self, o)
        } else {
            image::<3>(self, o)
        }
    }

    /// Hand the picture to `f` as an encoder takes it: 8 bits when `max` is 255.
    fn encode<T>(&self, max: u16, f: impl FnOnce(&EncodeImage) -> T) -> T {
        let (w, h) = (self.width as u32, self.height as u32);
        if max == 255 {
            let bytes: Vec<u8> = self.data.iter().map(|v| *v as u8).collect();
            f(&EncodeImage::new(w, h, self.channels, Samples::U8(&bytes)))
        } else {
            f(&EncodeImage::new(w, h, self.channels, Samples::U16(&self.data)))
        }
    }
}

/// `bytes` decoded and encoded again as a JPEG or a JPEG XL.
fn encoded(bytes: &[u8], format: Format, to: PhotosTo, gain: Option<JpegGainMap>) -> Result<Vec<u8>, No> {
    let jxl = to.format == PhotoFormat::Jxl;
    let d = lightcraft_codecs::decode(bytes, DecodeOptions::default()).map_err(failed)?;
    check_samples(&d, jxl)?;
    let alpha = see_through(&d);
    if alpha && !jxl {
        return no(WhyKept::Transparency, "the picture has transparent parts");
    }
    if to.lossless && !matches!(d.bit_depth, 1..=8 | 16) {
        return no(WhyKept::Bits, format!("{} bits a colour can't be kept exactly", d.bit_depth));
    }
    let c = colours(&d, to)?;
    // 16 bits where the source has them, and where 8 would be rounded twice
    let max = if jxl && (d.bit_depth > 8 || !(c.own && c.same_curve)) { u16::MAX } else { 255 };
    // a JPEG XL is stored upright (its orientation would be the codestream's to say); a JPEG as it was, turned by its Exif
    let stored = Orientation::from_exif(d.orientation);
    let (turn, says_orientation) = if jxl { (stored, 1) } else { (Orientation::Normal, d.orientation) };
    let says = says(bytes, format, says_orientation, turn.swaps_axes(), false);
    let picture = codes(&d, &c, max, alpha, to.lossless)?;
    let grey = d.grayscale;
    drop(d);
    let picture = picture.turned(turn);
    let meta = EncodeMeta { icc: c.icc.as_deref(), exif: says.exif.as_deref(), xmp: says.xmp.as_deref(), ppi: None };
    let sub = if to.quality >= 90 { ChromaSubsampling::S444 } else { ChromaSubsampling::S420 };
    let made = picture
        .encode(max, |image| match (&gain, jxl) {
            (_, true) => {
                let opts = JxlOptions { quality: to.quality, lossless: to.lossless, colour: c.jxl, ..Default::default() };
                lightcraft_codecs::encode_jxl(image, &opts, &meta)
            }
            (Some(g), _) => gainmap::encode_jpeg(image, &g.gain, &g.meta, to.quality, sub, &meta),
            (None, _) if grey => {
                let one: Vec<u8> = picture.data.as_chunks::<3>().0.iter().filter_map(|p| p.first()).map(|v| *v as u8).collect();
                // (a profile of three colours says nothing of one: grey without one is sRGB's, which its curve was made)
                let grey = EncodeImage::new(image.width, image.height, 1, Samples::U8(&one));
                lightcraft_codecs::encode_jpeg(&grey, to.quality, sub, &EncodeMeta { icc: None, ..meta })
            }
            _ => lightcraft_codecs::encode_jpeg(image, to.quality, sub, &meta),
        })
        .map_err(failed)?;
    if to.lossless {
        let back = lightcraft_codecs::decode(&made, DecodeOptions::default()).map_err(failed)?;
        let own = Colours { trc: back.space.trc.clone().unwrap_or_else(|| c.trc.clone()), own: true, ..c };
        let same = codes(&back, &own, max, alpha, false)?;
        if (same.width, same.height) != (picture.width, picture.height) || same.data != picture.data {
            return Err(failed("the lossless file doesn't give the same pixels back"));
        }
    }
    Ok(made)
}

/// The longest side both pictures are compared at, and how many cells it is cut into.
const LOOK: u32 = 1024;
const CELLS: usize = 48;
/// The most two pictures' cells may differ, on average and any one of them, on sRGB's scale of 0 to 1.
const MEAN_OFF: f32 = 0.012;
const MOST_OFF: f32 = 0.1;

/// Whether the file `made` shows the picture `source` does: both decoded as the import would, upright, and compared cell by cell.
pub(super) fn same_look(source: &[u8], made: &[u8]) -> Result<(), No> {
    let (a, b) = (cells(source)?, cells(made)?);
    if (a.width, a.height) != (b.width, b.height) {
        return Err(failed("the converted picture has another shape"));
    }
    let off = |p: &[f32; 3], q: &[f32; 3]| (0..3).filter_map(|c| Some((p.get(c)? - q.get(c)?).abs())).fold(0f32, f32::max);
    let (mut sum, mut most) = (0f32, 0f32);
    for (p, q) in a.data.iter().zip(&b.data) {
        let d = off(p, q);
        sum += d;
        most = if d.is_finite() { most.max(d) } else { f32::INFINITY };
    }
    let mean = sum / a.data.len().max(1) as f32;
    if mean > MEAN_OFF || most > MOST_OFF {
        return Err(failed(format!("the converted picture looks different (by {:.1} % on average, {:.1} % at most)", mean * 100.0, most * 100.0)));
    }
    Ok(())
}

/// The picture of the file `bytes` upright, a few dozen cells across: each the mean of its light, on sRGB's curve.
fn cells(bytes: &[u8]) -> Result<Rgb32f, No> {
    let d = lightcraft_codecs::decode(bytes, DecodeOptions::fit(LOOK, LOOK)).map_err(failed)?;
    let o = Orientation::from_exif(d.orientation);
    let sides = (d.source_width.max(1) as f32, d.source_height.max(1) as f32);
    let mut picture = d.into_working();
    // what a file keeps past white and under black, another clips
    picture.map_in_place(|p| p.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }));
    let long = sides.0.max(sides.1);
    let side = |s: f32, have: usize| ((s / long * CELLS as f32).round() as usize).clamp(1, have.max(1));
    let (w, h) = (side(sides.0, picture.width), side(sides.1, picture.height));
    let small = lightcraft_raster::resample::resize(&picture, w, h, lightcraft_raster::resample::Filter::Box).into_oriented(o);
    Ok(small.map(|p| p.map(lightcraft_color::transfer::linear_to_srgb)))
}
