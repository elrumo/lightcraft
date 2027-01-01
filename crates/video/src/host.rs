//! Pictures from a decoder the frontend brings, for the clips this crate's own decoders don't take (4:2:2 HEVC, ProRes, AV1,
//! interlaced H.264…): a native frontend has the system's, which decodes in hardware what this build can't at all.
//!
//! It is asked only after this crate's decoders refused or failed, by [`crate::Clip`]'s `poster`, `frame_at` and `for_each_frame`,
//! so everything above them (thumbnails, the loupe, previews, `video.frame`, `video.export`) shows such a clip with no code of
//! its own. A clip neither can decode keeps this crate's reason, which names the format.

use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};

use lightcraft_color::transfer::linear_to_srgb;
use lightcraft_raster::Rgb32f;

/// The picture a frontend's decoder is asked for.
#[derive(Clone, Copy, Debug)]
pub struct HostAsk<'a> {
    pub path: &'a Path,
    /// The picture shown this many seconds into the clip.
    pub seconds: f64,
    /// At most about this many pixels on the long side (never larger than the clip).
    pub edge: usize,
    /// Not the picture as shown, in linear Rec.2020, but its signal as recorded: R'G'B' from 0 (black) to 1 (white) in the clip's own
    /// range and primaries, no colour management, what lies outside kept. A log clip is asked for so.
    pub signal: bool,
}

/// The picture asked for, upright; an error when it can't decode that clip. Called on worker threads, several at once.
pub type HostDecoder = dyn Fn(&HostAsk<'_>) -> Result<Rgb32f, String> + Send + Sync;

static HOST: RwLock<Option<Arc<HostDecoder>>> = RwLock::new(None);

/// Ask `decoder` for the pictures of clips this crate can't decode from now on (`None`: they stay without pictures).
pub fn set_host_decoder(decoder: Option<Arc<HostDecoder>>) {
    *HOST.write().unwrap_or_else(PoisonError::into_inner) = decoder;
}

fn host() -> Option<Arc<HostDecoder>> {
    HOST.read().unwrap_or_else(PoisonError::into_inner).clone()
}

pub(crate) fn installed() -> bool {
    host().is_some()
}

/// The picture the frontend's decoder gives, checked: it comes from outside this crate.
pub(crate) fn picture(ask: HostAsk<'_>) -> Result<Rgb32f, String> {
    let img = host().ok_or("no decoder")?(&HostAsk { edge: ask.edge.max(1), ..ask })?;
    let pixels = img.width.checked_mul(img.height).filter(|n| *n > 0 && *n == img.data.len());
    if pixels.is_none() || !img.data.iter().flatten().all(|v| v.is_finite()) {
        return Err(format!("a picture of {} × {} with {} pixels", img.width, img.height, img.data.len()));
    }
    Ok(img)
}

/// Mean brightness from black 0 to white 1, as displayed (about 4,000 pixels of it: a black-frame test, not a measurement).
pub(crate) fn mean_luma(img: &Rgb32f) -> f32 {
    let step = (img.data.len() / 4096).max(1);
    let (sum, n) = img.data.iter().step_by(step).fold((0.0f32, 0u32), |(sum, n), p| {
        let y = 0.2627 * p[0] + 0.678 * p[1] + 0.0593 * p[2];
        (sum + linear_to_srgb(y.clamp(0.0, 1.0)), n + 1)
    });
    if n == 0 { 0.0 } else { sum / n as f32 }
}

#[cfg(test)]
mod tests;
