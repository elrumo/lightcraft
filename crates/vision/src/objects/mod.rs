//! Which everyday things a photo shows, and how many of each: a person, a dog, two bicycles ([`ObjectEngine`]; YOLOX in
//! [`model`]). Derived data like the faces: keyed by the photo's content, never in the catalog, made again at will.

pub mod index;
#[cfg(all(feature = "onnx", not(target_arch = "wasm32")))]
pub mod model;

pub use index::{Kind, Kinds, ObjectIndex, kinds_of};

use lightcraft_raster::Rgba8;

use crate::store::Error;

/// Which model and version fills an index (the store's model id): the things another one found aren't mixed in.
pub const ENGINE: &str = "yolox-s-0.1.1";
/// The detector's file in its model folder.
pub const MODEL_FILE: &str = "yolox_s.onnx";
/// Things the detector is less sure of than this are not kept at all.
pub const SCORE_FLOOR: f32 = 0.15;
/// A thing counts when the detector is at least this sure of it. Between the two it is only suspected: not enough to
/// say that a photo shows a car, but enough not to say that it shows none.
pub const SCORE_MIN: f32 = 0.35;

/// The things the detector knows, in its order: COCO's 80 classes.
#[rustfmt::skip]
pub const CLASSES: [&str; 80] = [
    "person", "bicycle", "car", "motorcycle", "airplane", "bus", "train", "truck", "boat", "traffic light", "fire hydrant", "stop sign",
    "parking meter", "bench", "bird", "cat", "dog", "horse", "sheep", "cow", "elephant", "bear", "zebra", "giraffe", "backpack", "umbrella",
    "handbag", "tie", "suitcase", "frisbee", "skis", "snowboard", "sports ball", "kite", "baseball bat", "baseball glove", "skateboard",
    "surfboard", "tennis racket", "bottle", "wine glass", "cup", "fork", "knife", "spoon", "bowl", "banana", "apple", "sandwich", "orange",
    "broccoli", "carrot", "hot dog", "pizza", "donut", "cake", "chair", "couch", "potted plant", "bed", "dining table", "toilet", "tv",
    "laptop", "mouse", "remote", "keyboard", "cell phone", "microwave", "oven", "toaster", "sink", "refrigerator", "book", "clock", "vase",
    "scissors", "teddy bear", "hair drier", "toothbrush",
];

/// One thing in a photo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Detection {
    /// Its place in [`CLASSES`].
    pub class: u8,
    /// How sure the detector is, 0 to 1.
    pub score: f32,
    /// `[x0, y0, x1, y1]`, as fractions of the photo.
    pub rect: [f32; 4],
}

/// The model that finds things in photos, whatever runs it.
pub trait ObjectEngine: Send + Sync {
    /// Which model and version: what another one found isn't mixed in.
    fn engine(&self) -> &str;
    /// The things in a photo (display-referred, any size), most certain first.
    fn objects(&self, img: &Rgba8) -> Result<Vec<Detection>, Error>;
}
