//! A camera raw as a DNG: its sensor values, everything its own file says of the shot, and the colour it opens with here.

use std::path::Path;

use lightcraft_raw::{DngCarry, DngCompression, MadeFrom, RawImage, SourceFile};

use super::{Job, Made, No, WhyKept, failed, no};

/// The largest camera preview a DNG keeps as it is. A bigger one (many cameras store a second full-size picture) is made
/// [`PREVIEW_EDGE`] long: what the grid and other programs show of the file, not what is developed.
const MAX_PREVIEW: usize = 1_200_000;
const PREVIEW_EDGE: u32 = 2048;
const PREVIEW_QUALITY: u8 = 85;

impl Job<'_> {
    pub(super) fn raw(&self, bytes: &[u8]) -> Result<Made, No> {
        let Some(to) = self.convert.raw else { return Err(failed("raw files aren't converted")) };
        let pictures = lightcraft_raw::cr3_pictures(bytes);
        if pictures > 1 {
            return no(WhyKept::Several, format!("a burst of {pictures} pictures in one file"));
        }
        let raw = match lightcraft_raw::decode(bytes) {
            Ok(raw) => raw,
            Err(e) => return no(WhyKept::Unsupported, e.to_string()),
        };
        self.go_on()?;
        let name = Path::new(self.path).file_name().map(|n| n.to_string_lossy().to_string());
        let from = SourceFile {
            name: name.clone().unwrap_or_default(),
            size: bytes.len() as u64,
            hash: self.info.content_hash.clone().unwrap_or_default(),
            format: self.info.format.clone(),
        };
        let made = dng_of(raw, bytes, name.as_deref(), to.compression(), None, Some(from)).map_err(failed)?;
        // (uncompressed is asked for by those who know that it is bigger)
        if to != super::RawTo::Uncompressed {
            self.check_size(made.len(), bytes.len())?;
        }
        Ok(Made { bytes: made, extension: "dng" })
    }
}

/// The DNG of `raw`, decoded from the file `bytes` called `name`, checked: decoded again, it gives the same sensor values (for a lossy
/// `compression`, within what it is allowed). It carries what the raw says of itself (Exif, GPS, maker note, lens, preview, `packet` as its
/// XMP) and the colour the raw opens with, for other programs. With `from`, the file it is made of, it also stays that raw here
/// ([`lightcraft_raw::made_from`]): it opens with the raw's own look and white-balance scale. Without, it is a DNG like any other.
pub(crate) fn dng_of(
    mut raw: RawImage,
    bytes: &[u8],
    name: Option<&str>,
    compression: DngCompression,
    packet: Option<String>,
    from: Option<SourceFile>,
) -> Result<Vec<u8>, String> {
    let mut carry = DngCarry::from_raw(bytes, &raw.metadata);
    match from {
        Some(file) => {
            let mut of = MadeFrom::new(file, &raw);
            of.look = crate::camera_preview::with_kept_look(&mut raw, bytes);
            carry.made_from(&of);
        }
        None => crate::camera_preview::with_starting_colour(&mut raw, bytes),
    }
    carry.preview = carry.preview.map(|jpeg| preview(jpeg, bytes));
    if let Some(name) = name {
        carry.original_name(name);
    }
    let dng = lightcraft_raw::write_dng_carrying(&raw, &carry.options(compression, packet), &carry).map_err(|e| e.to_string())?;
    lightcraft_raw::verify_rewrite(&raw, &dng, compression, Some(&carry), carry.masks.len())
        .map_err(|e| format!("the DNG made of it doesn't hold the same raw data ({e})"))?;
    Ok(dng)
}

/// The camera's `jpeg` out of the raw `bytes` as the DNG's preview: not too big, and in sRGB, which is what a DNG's preview is taken to be
/// (a camera set to Adobe RGB says so in its maker note, not in the JPEG).
fn preview(jpeg: Vec<u8>, bytes: &[u8]) -> Vec<u8> {
    let srgb = lightcraft_raw::embedded_preview_color_space(bytes).is_none_or(|s| s == lightcraft_raw::PreviewColorSpace::Srgb);
    if srgb && jpeg.len() <= MAX_PREVIEW {
        return jpeg;
    }
    let options = lightcraft_codecs::DecodeOptions::fit(PREVIEW_EDGE, PREVIEW_EDGE);
    let made = crate::files::decode_raw_preview(bytes, options, None).and_then(|d| {
        let pixels = d.to_srgb8();
        let icc = lightcraft_codecs::icc::write_named(lightcraft_codecs::NamedSpace::Srgb);
        let meta = lightcraft_codecs::encode::EncodeMeta { icc: Some(&icc), ..Default::default() };
        let image = lightcraft_codecs::EncodeImage::rgba8(&pixels);
        lightcraft_codecs::encode_jpeg(&image, PREVIEW_QUALITY, lightcraft_codecs::ChromaSubsampling::S420, &meta).ok()
    });
    made.filter(|m| !srgb || m.len() < jpeg.len()).unwrap_or(jpeg)
}
