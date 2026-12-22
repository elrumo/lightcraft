//! Linear ProPhoto as process V19's stages read it: its luminance weights and the matrices to and from linear
//! Rec.2020. Upstream's Process V4 Contrast and Blacks, which this module was named for, are not used here: this fork
//! fits its own to Lightroom ([`crate::tone`], docs/process-versions.md).

pub use craft_develop::light_v3::{PRO_Y, prophoto_matrices};
