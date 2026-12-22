//! Crystal-layer film grain, the film grain of process V8 and later ([`crate::finish::FinishParams::crystal`]).
//!
//! After the model of Aurélien Pierre, *Stochastic photographic grain synthesis from
//! crystallographic structure simulation* (2023), implemented from the article's description of
//! the method; no code was taken from it or from any implementation. `docs/grain.md` has the
//! method, the calibration and the measurements.
//!
//! - **Emulsion.** A stack of layers. Each layer has one crystal shape (a regular polygon of 3–8
//!   vertices, a random rotation, a log-normal width) and is a Boolean model: Poisson seeds grown
//!   into crystals, at the density that leaves half the layer covered ([`FILLING`]).
//! - **Capture.** A point's grain is the number of layers covering it, less its mean: many
//!   independent layers of different crystal sizes give dense, soft, cloudy grain.
//! - **Print.** The light a point captures is proportional to the light falling on it, and the
//!   print shows less grain towards paper white: the grain is `Y·(1 − Y)` in linear light, so
//!   it fades out at black and at white. It is added in the display-encoded domain (first order),
//!   where it is symmetric: it neither darkens shadows nor greys blown highlights.
//!
//! **Resolution independence.** The emulsion is drawn once per setting on two periodic tiles
//! (tori) in frame coordinates, at twice the resolution of a 6000 px export ([`PITCH`]). Each
//! output pixel takes the exact mean of the emulsion under its footprint from the tiles' summed
//! area tables (a rotated frame's pixel: of an axis-aligned square of its size), so a preview
//! shows exactly the export's grain box-downscaled to its size, and an
//! export larger than 6000 px still has crystals rather than enlarged pixels. The layers are
//! split between two tori of different sizes ([`TORI`]); their pattern only repeats as a whole
//! after tens of thousands of pixels.
//!
//! **Cost.** Drawing the tiles takes a few milliseconds and is cached per setting
//! ([`CrystalGrain::new`]); a pixel then costs two box sums (16 table reads), on the CPU and in the
//! GPU kernel (`finish.wgsl`, which reads the same tables).
//!
//! Backed by `craft_develop::crystal`: this module adapts it to LightCraft's settings types.

use std::ops::Deref;

use lightcraft_develop::Grain;

pub use craft_develop::crystal::{CrystalLook, CrystalTile, FILLING, PITCH, REF_LONG, TILE_PER_LONG, TORI, lift, strength_levels};

/// The crystal grain of one render: `craft_develop::crystal::CrystalGrain` (its `tile`, `k` and `foot`, and its
/// `apply`, `row` and `apply_field`), made from LightCraft's [`Grain`]. (A wrapper rather than a copy per call, so a
/// pixel does not clone the tile's `Arc`.)
#[derive(Clone, Debug)]
pub struct CrystalGrain(craft_develop::crystal::CrystalGrain);

impl Deref for CrystalGrain {
    type Target = craft_develop::crystal::CrystalGrain;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn to_craft_grain(g: &Grain) -> craft_develop_model::Grain {
    craft_develop_model::Grain { amount: g.amount, size: g.size, roughness: g.roughness, seed: g.seed }
}

impl CrystalGrain {
    pub fn new(g: &Grain, px_per_long: f64) -> Option<CrystalGrain> {
        craft_develop::crystal::CrystalGrain::new(&to_craft_grain(g), px_per_long).map(CrystalGrain)
    }

    pub fn draft(g: &Grain, px_per_long: f64) -> Option<CrystalGrain> {
        craft_develop::crystal::CrystalGrain::draft(&to_craft_grain(g), px_per_long).map(CrystalGrain)
    }
}
