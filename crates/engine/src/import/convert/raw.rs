//! A camera raw as a DNG: its sensor values, everything its own file says of the shot, and the colour it opens with here.

use std::path::Path;

use lightcraft_raw::{DngCarry, DngCompression, RawImage};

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
        let made = dng_of(raw, bytes, name.as_deref(), to.compression(), None).map_err(failed)?;
        // (uncompressed is asked for by those who know that it is bigger)
        if to != super::RawTo::Uncompressed {
            self.check_size(made.len(), bytes.len())?;
        }
        Ok(Made { bytes: made, extension: "dng" })
    }
}

/// The DNG of `raw`, decoded from the file `bytes` called `name`, checked: decoded again, it gives the same sensor values (for a lossy
/// `compression`, within what it is allowed). It carries what the raw says of itself (Exif, GPS, maker note, lens, preview, `packet` as its
/// XMP) and the colour the raw opens with here, so it is the same photo.
pub(crate) fn dng_of(
    mut raw: RawImage,
    bytes: &[u8],
    name: Option<&str>,
    compression: DngCompression,
    packet: Option<String>,
) -> Result<Vec<u8>, String> {
    crate::camera_preview::with_starting_colour(&mut raw, bytes);
    let mut carry = DngCarry::from_raw(bytes, &raw.metadata);
    carry.preview = carry.preview.map(smaller_preview);
    if let Some(name) = name {
        carry.original_name(name);
    }
    let dng = lightcraft_raw::write_dng_carrying(&raw, &carry.options(compression, packet), &carry).map_err(|e| e.to_string())?;
    lightcraft_raw::verify_rewrite(&raw, &dng, compression, Some(&carry), carry.masks.len())
        .map_err(|e| format!("the DNG made of it doesn't hold the same raw data ({e})"))?;
    Ok(dng)
}

fn smaller_preview(jpeg: Vec<u8>) -> Vec<u8> {
    if jpeg.len() <= MAX_PREVIEW {
        return jpeg;
    }
    let small = lightcraft_codecs::decode(&jpeg, lightcraft_codecs::DecodeOptions::fit(PREVIEW_EDGE, PREVIEW_EDGE)).ok().and_then(|d| {
        let pixels = d.to_srgb8();
        let image = lightcraft_codecs::EncodeImage::rgba8(&pixels);
        lightcraft_codecs::encode_jpeg(&image, PREVIEW_QUALITY, lightcraft_codecs::ChromaSubsampling::S420, &Default::default()).ok()
    });
    small.filter(|s| s.len() < jpeg.len()).unwrap_or(jpeg)
}
