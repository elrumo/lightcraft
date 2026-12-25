//! JPEG XL tiles for a DNG (compression 52546), written with the pure-Rust `jixel` encoder.
//!
//! Three-sample 16-bit linear data (Apple ProRAW and the other `LinearRaw` DNGs) is tiled as it is. A mosaic (one
//! sample a pixel) is first split into its colour planes, stored side by side in the one raster
//! (`RowInterleaveFactor` / `ColumnInterleaveFactor`, DNG 1.7.1): neighbours of the same colour predict each other, those of a
//! mosaic don't. The mosaic stays a mosaic: every sensor value is there, and the reader puts them back in their places.
//!
//! [`crate::DngCompression::Jxl`] is lossless for `distance: None`. For `Some(distance)` (a butteraugli distance; 1 is
//! visually lossless) the samples are first put on a gamma curve and a 65536-entry `LinearizationTable` maps the decoded
//! codes back to linear: lossy coding of linear values would spend its error budget on the highlights and wreck the
//! shadows. The curve spans the values the sensor gives ([`Curve::of`]). The reader (`craft_raw::jxl`) returns a lossy tile's
//! samples as stored, so the table is applied on top, as for lossy JPEG.

use crate::{RawError, Result};
use rayon::prelude::*;

/// Largest tile edge: tile buffers grow with the square (see `dngwrite::MAX_DEFLATE_TILE`).
pub(crate) const MAX_TILE: u32 = 2048;
/// Distance range a request is clamped to. Below the minimum the file is not smaller than lossless; above the
/// maximum the picture falls apart.
pub(crate) const DISTANCE_RANGE: (f32, f32) = (0.05, 15.0);
/// Gamma of the lossy codes (the same power curve as the lossy JPEG DNG).
const GAMMA: f64 = 2.2;

/// Most distinct sample values a lossless tile DNG recodes as a palette (see [`palette`]).
const MAX_PALETTE: usize = 4096;

/// A sparse sample set as dense codes: when `samples` hold few distinct values (Apple ProRAW's 16-bit samples sit on a
/// lattice of about 1600 values, the 11-bit codes of its own linearization table) the values are replaced by their rank
/// and a `LinearizationTable` (rank → value) maps them back exactly, as the DNG that came out of the camera did. The
/// coder then sees 11-bit codes, not a 16-bit lattice whose gaps it would have to learn: the lossless file is about a
/// third of the size. `None` when the values are too many (or all the same) for that to pay.
pub(crate) fn palette(samples: &[u16]) -> Option<(Vec<u16>, Vec<u16>)> {
    let mut present = vec![false; 65536];
    for &v in samples {
        present[usize::from(v)] = true;
    }
    let table: Vec<u16> = (0..=65535u16).filter(|&v| present[usize::from(v)]).collect();
    if table.len() < 2 || table.len() > MAX_PALETTE {
        return None;
    }
    let mut rank = vec![0u16; 65536];
    for (i, &v) in table.iter().enumerate() {
        rank[usize::from(v)] = i as u16;
    }
    let codes = samples.iter().map(|&v| rank[usize::from(v)]).collect();
    Some((table, codes))
}

/// `tile` aligned down to a multiple of 16 and clamped to [`MAX_TILE`].
pub(crate) fn tile_edge(tile: u32) -> usize {
    (tile.max(16) & !15).min(MAX_TILE) as usize
}

/// [`tile_edge`] made small enough for the picture: the readers (this one included) refuse a file whose tile grid holds
/// more than four times the picture's samples, so a tile edge far above the picture's is halved until the grid fits.
pub(crate) fn fit_tile(tile: u32, w: usize, h: usize) -> usize {
    let mut edge = tile_edge(tile);
    let area = w.saturating_mul(h);
    while edge > 16 && w.div_ceil(edge).saturating_mul(h.div_ceil(edge)).saturating_mul(edge * edge) > area.saturating_mul(4) {
        edge = (edge / 2) & !15;
        edge = edge.max(16);
    }
    edge
}

/// The distance a request means: clamped, and an error for NaN or infinity (which no clamp can read as intent).
pub(crate) fn clean_distance(distance: f32) -> Result<f32> {
    if distance.is_finite() {
        Ok(distance.clamp(DISTANCE_RANGE.0, DISTANCE_RANGE.1))
    } else {
        Err(RawError::Corrupt(format!("JPEG XL distance {distance} is not a number")))
    }
}

/// The gamma curve of a lossy tile DNG: the samples `lo..=hi` spread over the 16-bit codes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Curve {
    lo: u16,
    hi: u16,
}

impl Curve {
    /// The whole 16-bit range.
    const FULL: Self = Self { lo: 0, hi: u16::MAX };

    /// The curve of an image's samples. Data that uses the top of the 16-bit range (ProRAW) gets the whole of it; a 12- or 14-bit
    /// sensor's values are spread over all the codes, from the darkest sample that is not a stray (one in ten thousand may lie below
    /// it: dead pixels) to the brightest, so the noise below the black level is kept (cutting it off there would lift the shadows).
    pub(crate) fn of(samples: &[u16]) -> Self {
        let mut counts = vec![0u32; 65536];
        for &v in samples {
            if let Some(c) = counts.get_mut(usize::from(v)) {
                *c = c.saturating_add(1);
            }
        }
        let stray = samples.len() / 10_000;
        let mut seen = 0usize;
        let lo = counts.iter().position(|&c| {
            seen = seen.saturating_add(c as usize);
            seen > stray
        });
        let hi = counts.iter().rposition(|&c| c > 0);
        match (lo.and_then(|v| u16::try_from(v).ok()), hi.and_then(|v| u16::try_from(v).ok())) {
            (Some(lo), Some(hi)) if lo < hi && hi < 0x8000 => Self { lo, hi },
            _ => Self::FULL,
        }
    }

    /// Sample → code.
    fn code(self, v: u16) -> u16 {
        let t = f64::from(v.saturating_sub(self.lo)) / f64::from(self.hi.saturating_sub(self.lo).max(1));
        (t.min(1.0).powf(1.0 / GAMMA) * 65535.0).round().clamp(0.0, 65535.0) as u16
    }

    /// The `LinearizationTable`: code → sample.
    pub(crate) fn linearization(self) -> Vec<u16> {
        let (lo, span) = (f64::from(self.lo), f64::from(self.hi.saturating_sub(self.lo)));
        (0..=65535u32).map(|c| (lo + (f64::from(c) / 65535.0).powf(GAMMA) * span).round().clamp(0.0, 65535.0) as u16).collect()
    }
}

/// How many rows and columns apart a mosaic's samples of one colour are, as the interleave of its planes: the CFA's repeat, for the
/// repeats a sensor has (2×2 Bayer, 6×6 X-Trans, up to 8). 1×1 (no split) for any other.
pub(crate) fn planes_of(cfa: &crate::Cfa) -> (usize, usize) {
    let fits = |n: usize| (1..=8).contains(&n);
    if fits(cfa.height) && fits(cfa.width) { (cfa.height, cfa.width) } else { (1, 1) }
}

/// The `w × h` one-sample raster stored with `rows` × `cols` interleaved fields: field `g` holds the lines `g, g + n, g + 2n, …` and
/// the fields follow each other (the last are a line short when the size is not a multiple), as DNG 1.7.1 describes.
pub(crate) fn interleaved(samples: &[u16], w: usize, h: usize, (rows, cols): (usize, usize)) -> Vec<u16> {
    let order = |len: usize, n: usize| -> Vec<usize> { (0..n.max(1)).flat_map(|g| (g..len).step_by(n.max(1))).collect() };
    let columns = order(w, cols);
    let mut out = Vec::with_capacity(samples.len());
    for y in order(h, rows) {
        let line = y.checked_mul(w).and_then(|at| samples.get(at..at + w)).unwrap_or_default();
        out.extend(columns.iter().map(|&x| line.get(x).copied().unwrap_or(0)));
    }
    out
}

/// One tile (`edge × edge` pixels of 1 or 3 16-bit samples) as a JPEG XL codestream.
#[cfg(not(target_arch = "wasm32"))]
fn encode_tile(buf: &[u16], edge: usize, cpp: usize, distance: Option<f32>, slow: bool) -> Result<Vec<u8>> {
    use jixel::{ColorEncoding, EncodeConfig, Speed};
    // (one plane is declared grey by the encoder's grey entry points; its slow search of a lossless one writes streams jxl-oxide
    // can't read, jixel 0.3.4, so a mosaic takes the fast one, which is within 1 % of its size)
    let slow = slow && cpp != 1;
    let config = EncodeConfig::default().with_color_encoding(ColorEncoding::srgb()).with_speed(if slow { Speed::Slow } else { Speed::Fast });
    let config = match distance {
        None => config.with_lossless(true),
        Some(d) => config.with_distance(d),
    };
    // the encoder is a dependency: an escaped panic becomes an error, as in craft-jxl
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if cpp == 1 { jixel::encode_image_gray_16bit(buf, edge, edge, &config) } else { jixel::encode_image_16bit(buf, edge, edge, &config) }
    }))
    .map_err(|_| RawError::Corrupt("the JPEG XL encoder failed on a tile".into()))?
    .map_err(|e| RawError::Corrupt(format!("JPEG XL tile: {e}")))
}

#[cfg(target_arch = "wasm32")]
fn encode_tile(_: &[u16], _: usize, _: usize, _: Option<f32>, _: bool) -> Result<Vec<u8>> {
    Err(RawError::Unsupported("JPEG XL tiles are not available on this target".into()))
}

/// How the tiles of one image are coded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Tiling {
    /// Samples per pixel (1 or 3).
    pub cpp: usize,
    /// Tile edge ([`fit_tile`]).
    pub tile: usize,
    /// `Some`: lossy, the samples coded on the curve.
    pub lossy: Option<(f32, Curve)>,
    pub slow: bool,
}

/// The tiles of the `w × h` `samples` (`cpp` a pixel), row-major, the last row and column of tiles padded by replicating the edge (as
/// the other tile writers do).
pub(crate) fn encode_tiles(samples: &[u16], w: usize, h: usize, how: Tiling) -> Result<Vec<Vec<u8>>> {
    let Tiling { cpp, tile, lossy, slow } = how;
    let (ta, td) = (w.div_ceil(tile.max(1)), h.div_ceil(tile.max(1)));
    let count = ta.checked_mul(td).ok_or(RawError::Limit("too many tiles"))?;
    let expected = w.checked_mul(h).and_then(|n| n.checked_mul(cpp)).ok_or(RawError::Limit("image too large"))?;
    if w == 0 || h == 0 || tile == 0 || !matches!(cpp, 1 | 3) || samples.len() < expected {
        return Err(RawError::Corrupt("JPEG XL tiles: the samples do not fill the image".into()));
    }
    let codes: Option<Vec<u16>> = lossy.map(|(_, curve)| (0..=u16::MAX).map(|v| curve.code(v)).collect());
    let coded = |v: u16| codes.as_ref().and_then(|c| c.get(usize::from(v)).copied()).unwrap_or(v);
    (0..count)
        .into_par_iter()
        .map(|i| {
            let (tx, ty) = (i % ta * tile, i / ta * tile);
            let mut buf = Vec::with_capacity(tile * tile * cpp);
            for y in 0..tile {
                let sy = (ty + y).min(h - 1);
                for x in 0..tile {
                    let at = (sy * w + (tx + x).min(w - 1)) * cpp;
                    buf.extend((0..cpp).map(|s| coded(samples.get(at + s).copied().unwrap_or(0))));
                }
            }
            encode_tile(&buf, tile, cpp, lossy.map(|(d, _)| d), slow)
        })
        .collect()
}
