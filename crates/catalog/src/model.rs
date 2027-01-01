//! Catalog records.

use std::sync::Arc;

use lightcraft_develop::{DevelopSettings, WbMode};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PhotoId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AlbumId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StackId(pub u64);

/// A stack: photos grouped under a top photo (bursts, brackets, merge results with their sources).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stack {
    pub id: StackId,
    /// Members in stack order; `photos[0]` is the top of the stack. At least two.
    pub photos: Vec<PhotoId>,
    /// Collapsed stacks show only their top photo in the grid.
    #[serde(default)]
    pub collapsed: bool,
}

impl Stack {
    /// The top photo (`PhotoId(0)`, which no photo has, for an empty stack read from damaged or
    /// untrusted data).
    pub fn top(&self) -> PhotoId {
        self.photos.first().copied().unwrap_or(PhotoId(0))
    }
    pub fn position(&self, id: PhotoId) -> Option<usize> {
        self.photos.iter().position(|p| *p == id)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    #[default]
    Image,
    Raw,
    Video,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flag {
    #[default]
    None,
    Pick,
    Reject,
}

impl Flag {
    pub fn parse(s: &str) -> Option<Flag> {
        match s.to_ascii_lowercase().as_str() {
            "pick" | "picked" | "flagged" => Some(Flag::Pick),
            "reject" | "rejected" => Some(Flag::Reject),
            "none" | "unflagged" | "" => Some(Flag::None),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorLabel {
    Red,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl ColorLabel {
    pub const ALL: [ColorLabel; 5] = [ColorLabel::Red, ColorLabel::Yellow, ColorLabel::Green, ColorLabel::Blue, ColorLabel::Purple];
    pub fn parse(s: &str) -> Option<ColorLabel> {
        ColorLabel::ALL.into_iter().find(|c| format!("{c:?}").eq_ignore_ascii_case(s))
    }
}

/// Where the pixels come from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Source {
    /// A file on disk (native) or in the browser's storage (web).
    File { path: String },
    /// A procedurally generated demo scene (by `lightcraft-scenes` id).
    Demo { scene: u32 },
}

/// Copyright status (IPTC / XMP Rights Management `xmpRights:Marked`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopyrightStatus {
    /// Not stated (no `xmpRights:Marked`).
    #[default]
    Unknown,
    /// `xmpRights:Marked` = True.
    Copyrighted,
    /// `xmpRights:Marked` = False.
    PublicDomain,
}

impl CopyrightStatus {
    pub const ALL: [CopyrightStatus; 3] = [CopyrightStatus::Unknown, CopyrightStatus::Copyrighted, CopyrightStatus::PublicDomain];
    /// `unknown` / `copyrighted` / `publicDomain` (also `public domain`, `public-domain`).
    pub fn parse(s: &str) -> Option<CopyrightStatus> {
        match s.trim().to_ascii_lowercase().replace([' ', '-', '_'], "").as_str() {
            "unknown" | "" => Some(CopyrightStatus::Unknown),
            "copyrighted" => Some(CopyrightStatus::Copyrighted),
            "publicdomain" => Some(CopyrightStatus::PublicDomain),
            _ => None,
        }
    }
    /// The id used by commands (`photo.setMeta`'s `copyrightStatus`).
    pub fn id(self) -> &'static str {
        match self {
            CopyrightStatus::Unknown => "unknown",
            CopyrightStatus::Copyrighted => "copyrighted",
            CopyrightStatus::PublicDomain => "publicDomain",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            CopyrightStatus::Unknown => "Unknown",
            CopyrightStatus::Copyrighted => "Copyrighted",
            CopyrightStatus::PublicDomain => "Public Domain",
        }
    }
    /// As `xmpRights:Marked`: `Some(true)` copyrighted, `Some(false)` public domain.
    pub fn marked(self) -> Option<bool> {
        match self {
            CopyrightStatus::Unknown => None,
            CopyrightStatus::Copyrighted => Some(true),
            CopyrightStatus::PublicDomain => Some(false),
        }
    }
    pub fn from_marked(m: Option<bool>) -> CopyrightStatus {
        match m {
            None => CopyrightStatus::Unknown,
            Some(true) => CopyrightStatus::Copyrighted,
            Some(false) => CopyrightStatus::PublicDomain,
        }
    }
    pub fn is_unknown(&self) -> bool {
        *self == CopyrightStatus::Unknown
    }
}

/// A shutter speed as cameras write it (`1/250`, `0.5`, `2"`, `30s`) in seconds; `None` for
/// anything that isn't a positive, finite time.
pub fn parse_shutter_seconds(s: &str) -> Option<f64> {
    let s = s.trim().trim_end_matches(['s', '"']).trim();
    match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
            if n > 0.0 && d > 0.0 { Some(n / d) } else { None }
        }
        None => s.parse().ok(),
    }
    .filter(|v: &f64| v.is_finite() && *v > 0.0)
}

/// Descriptive + capture metadata.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Meta {
    pub camera: String,
    /// The maker, the lens's maker, the exact exposure time, the flash, the exposure compensation and the serial
    /// number ([`CameraDetails`]), read through [`Meta::details`] and changed through [`Meta::edit_details`]. Boxed
    /// (`None` when the file says none of them): about 100 B inline in every photo of a library otherwise, which took
    /// the record past its small allocation. Written as the fields themselves, as when they were inline.
    #[serde(flatten, deserialize_with = "details_or_none")]
    pub details: Option<Box<CameraDetails>>,
    pub lens: String,
    pub focal_mm: Option<f32>,
    pub aperture: Option<f32>,
    /// Shutter speed for display, from [`lightcraft_meta::format_exposure_time`] (`1/3`, `0.3571`, `2.5`).
    pub shutter: String,
    pub iso: Option<u32>,
    /// Place (sublocation, e.g. a landmark).
    pub location: String,
    pub city: String,
    pub state: String,
    pub country: String,
    pub gps: Option<(f64, f64)>,
    pub title: String,
    pub caption: String,
    /// Accessibility text and long description.
    pub alt_text: String,
    pub extended_description: String,
    pub copyright: String,
    /// Copyright status, rights usage terms and copyright info URL (IPTC Core rights fields).
    #[serde(skip_serializing_if = "CopyrightStatus::is_unknown")]
    pub copyright_status: CopyrightStatus,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub usage_terms: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub copyright_url: String,
    pub creator: String,
    pub keywords: Vec<String>,
    /// Face/pet/focus regions read from XMP (MWG-RS), on the upright (EXIF-oriented) photo.
    /// Removing or resizing one edits the catalog only; LightCraft never writes regions to XMP.
    /// Left out of the catalog JSON when empty (most photos), so older catalogs read unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<lightcraft_meta::Region>,
    /// Where the camera focused (read from the file's maker notes at import or Reload from Disk; Sony
    /// bodies whose files have been checked), on the upright (EXIF-oriented) photo. Read-only: never
    /// written to XMP. Left out of the catalog JSON when unknown, so older catalogs read unchanged. Boxed: 104 B
    /// inline in every photo of a library otherwise, for the few bodies that record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<Box<lightcraft_meta::FocusPoint>>,
}

/// The camera details of a photo's file beyond those every photo shows ([`Meta::details`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraDetails {
    /// The camera's maker, from Exif `Make` (`camera` is maker and model together).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub make: String,
    /// The lens's maker, from Exif `LensMake`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lens_make: String,
    /// The file's exact exposure time in seconds, kept beside the rounded `shutter` text so export
    /// writes the original duration; read through [`Meta::shutter_seconds`]. Left out of the catalog
    /// JSON when unknown, so older catalogs read unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure_time: Option<f64>,
    /// Whether the flash fired, from Exif `Flash`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flash: Option<bool>,
    /// Exposure compensation in EV, from Exif `ExposureBiasValue`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure_bias: Option<f32>,
    /// The camera body's serial number.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub serial_number: String,
    /// The film the photo was shot on (`Kodak Portra 400`), for a scan of film: set by hand or from a roll, read from and
    /// written to XMP as `AnalogExif:Film`. Here, not in [`Meta`], as few photos have one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub film_stock: String,
    /// The camera that exposed the film and its lens, as the photographer records them. They are not the Exif
    /// [`Meta::camera`] and [`Meta::lens`], which name the device that made the file (a scanner, or the camera that copied
    /// the negative).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub film_camera: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub film_lens: String,
}

/// [`Meta::details`] as the catalog JSON has them: none at all when the file gave none.
fn details_or_none<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Box<CameraDetails>>, D::Error> {
    let details = CameraDetails::deserialize(d)?;
    Ok((details != CameraDetails::default()).then(|| Box::new(details)))
}

/// The details of a photo whose file gave none.
static NO_DETAILS: CameraDetails = CameraDetails {
    make: String::new(),
    lens_make: String::new(),
    exposure_time: None,
    flash: None,
    exposure_bias: None,
    serial_number: String::new(),
    film_stock: String::new(),
    film_camera: String::new(),
    film_lens: String::new(),
};

impl Meta {
    /// The file's camera details ([`CameraDetails`]; all empty when it gave none).
    pub fn details(&self) -> &CameraDetails {
        self.details.as_deref().unwrap_or(&NO_DETAILS)
    }
    /// Change the camera details; none are kept when they end up empty.
    pub fn edit_details(&mut self, f: impl FnOnce(&mut CameraDetails)) {
        let mut details = self.details.take().map(|d| *d).unwrap_or_default();
        f(&mut details);
        self.details = (details != CameraDetails::default()).then(|| Box::new(details));
    }
    /// The film the photo was shot on (empty: none).
    pub fn film_stock(&self) -> &str {
        &self.details().film_stock
    }
    /// Set the film stock (trimmed; empty clears it).
    pub fn set_film_stock(&mut self, stock: &str) {
        let stock = stock.trim().to_string();
        self.edit_details(|d| d.film_stock = stock);
    }
    /// The camera that exposed the film, as the photographer recorded it (empty: none).
    pub fn film_camera(&self) -> &str {
        &self.details().film_camera
    }
    /// That camera's lens (empty: none).
    pub fn film_lens(&self) -> &str {
        &self.details().film_lens
    }
    /// The camera's Exif make and model: the maker as the file named it when it was read, else split from `camera`
    /// ([`camera_make_model`], for a photo from before the maker was kept: HB-284).
    pub fn make_and_model(&self) -> (&str, &str) {
        let maker = self.details().make.as_str();
        if maker.is_empty() {
            camera_make_model(&self.camera)
        } else {
            (maker, self.camera.strip_prefix(maker).and_then(|rest| rest.strip_prefix(' ')).unwrap_or(&self.camera))
        }
    }
    /// Shutter speed in seconds: the exact [`CameraDetails::exposure_time`] while `shutter` still shows it,
    /// otherwise whatever `shutter` says (set by hand, or a catalog from before the exact time was kept).
    pub fn shutter_seconds(&self) -> Option<f64> {
        self.details()
            .exposure_time
            .filter(|t| lightcraft_meta::format_exposure_time(*t).is_some_and(|text| text == self.shutter.trim()))
            .or_else(|| parse_shutter_seconds(&self.shutter))
    }

    /// The camera's maker and model as people name them, for display; None when the file names no camera. The maker
    /// loses its company words ("OLYMPUS IMAGING CORP." is Olympus) and a name in capitals is written as a name
    /// ("SONY" is Sony; an initialism such as "DJI" stays); the model is kept as the camera writes it, without the
    /// maker said again ("NIKON CORPORATION NIKON Z 8" is Nikon Z 8). [`CameraDetails::make`] says which words of `camera` are
    /// the maker's; for a photo added before it was kept, the first word is.
    pub fn camera_name(&self) -> Option<String> {
        let (camera, make) = (self.camera.trim(), self.details().make.trim());
        let after_make = camera.strip_prefix(make).filter(|rest| !make.is_empty() && (rest.is_empty() || rest.starts_with(char::is_whitespace)));
        let (maker, model) = match after_make {
            Some(model) => (make, model),
            None => camera.split_once(char::is_whitespace).unwrap_or((camera, "")),
        };
        let maker: Vec<&str> = maker.split_whitespace().filter(|w| !company_word(w)).collect();
        let said: Vec<String> = maker.iter().map(|w| word_key(w)).collect();
        let model: Vec<&str> = if after_make.is_some() {
            // drop the end of the make said again, with or without its company words ("NIKON", "ACME CAMERA SYSTEMS",
            // or "KODAK" after "EASTMAN KODAK COMPANY"), then the make's own company words ("NIKON CORPORATION"); any
            // other word, a company word included, is the model's; an end of company words alone is not the make
            // ("ACME COMPUTER Computer 1000")
            let model: Vec<&str> = model.split_whitespace().collect();
            let keys: Vec<String> = model.iter().map(|w| word_key(w)).collect();
            let named = |end: &&[String]| keys.starts_with(end) && end.iter().any(|w| !company_word(w));
            let longest = |of: &[String]| (0..of.len()).filter_map(|i| of.get(i..)).find(named).map_or(0, <[String]>::len);
            let full: Vec<String> = make.split_whitespace().map(word_key).collect();
            let run = longest(&full).max(longest(&said));
            let own: Vec<String> = make.split_whitespace().filter(|w| company_word(w)).map(word_key).collect();
            let rest = model.get(run..).unwrap_or_default();
            rest.iter().skip_while(|w| run > 0 && own.contains(&word_key(w))).copied().collect()
        } else {
            // the maker taken from the first word: drop the company words it left behind when they hold a legal form
            // ("CASIO COMPUTER CO.,LTD.", with the maker said again among them), otherwise only the maker said again
            // ("ACME Computer 1000" keeps Computer)
            let model: Vec<&str> = model.split_whitespace().collect();
            let run: Vec<&str> = model.iter().copied().take_while(|w| said.contains(&word_key(w)) || company_word(w)).collect();
            let drop = if run.iter().any(|w| legal_form(w)) { run.len() } else { run.iter().take_while(|w| said.contains(&word_key(w))).count() };
            model.get(drop..).unwrap_or_default().to_vec()
        };
        let words: Vec<String> = maker.iter().map(|w| maker_word(w)).chain(model.into_iter().map(str::to_string)).collect();
        (!words.is_empty()).then(|| words.join(" "))
    }
}

/// A word of a camera's name as words are compared: its letters and digits in lower case ("CORP." is corp, "CO.,LTD."
/// coltd).
fn word_key(w: &str) -> String {
    w.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Is `w` a word of a maker's company name ("IMAGING CORP.", "COMPANY, LTD.", "CAMERA AG"), or punctuation alone?
fn company_word(w: &str) -> bool {
    const DESCRIPTIVE: &str = "imaging camera computer optical electronics";
    let key = word_key(w);
    key.is_empty() || legal_form(w) || DESCRIPTIVE.split(' ').any(|c| c == key)
}

/// Is `w` the legal form of a company ("CORP.", "CO.,LTD.", "AG")? Unlike "CAMERA" or "COMPUTER", no model starts
/// with one.
fn legal_form(w: &str) -> bool {
    const FORMS: &str = "corporation corp company co ltd coltd limited inc llc gmbh ag";
    let key = word_key(w);
    FORMS.split(' ').any(|c| c == key)
}

/// A word of a maker's name as a name: one in capitals of more than three letters ("OLYMPUS") or in lower case
/// ("samsung") with only its first letter a capital; an initialism ("DJI"), a name in mixed case ("GoPro") and a word
/// with digits or punctuation as written.
fn maker_word(w: &str) -> String {
    let letters = w.chars().all(char::is_alphabetic);
    let capitals = w.chars().all(char::is_uppercase) && w.chars().count() > 3;
    let lower = w.chars().all(char::is_lowercase);
    if !(letters && (capitals || lower)) {
        return w.to_string();
    }
    let mut chars = w.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect()).unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub name: String,
    pub created: String,
    #[serde(deserialize_with = "crate::shared::read", serialize_with = "crate::compact::develop_out")]
    pub settings: Arc<DevelopSettings>,
    #[serde(default)]
    pub auto: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryStep {
    pub label: String,
    #[serde(deserialize_with = "crate::shared::read", serialize_with = "crate::compact::develop_out")]
    pub settings: Arc<DevelopSettings>,
    /// When the step was made (the session's clock: UTC, no zone, as `Version::created`); `None` for steps made
    /// before steps kept a time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Whether History added this step below a photo's first edit, holding the photo's settings before it (the
    /// [`IMPORT_STEP`](crate::IMPORT_STEP), #4203). Older catalogs have no such step: an edit they labelled Import is
    /// an ordinary step, trimmed like the others.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Photo {
    pub id: PhotoId,
    pub source: Source,
    pub file_name: String,
    #[serde(default)]
    pub kind: MediaKind,
    pub format: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub file_size: u64,
    /// ISO 8601 local capture time.
    #[serde(default)]
    pub captured: Option<String>,
    pub imported: String,
    #[serde(default)]
    pub meta: Meta,
    #[serde(default)]
    pub rating: u8,
    #[serde(default)]
    pub flag: Flag,
    #[serde(default)]
    pub label: Option<ColorLabel>,
    #[serde(deserialize_with = "crate::shared::read_current", serialize_with = "crate::compact::develop_out")]
    pub develop: Arc<DevelopSettings>,
    #[serde(default)]
    pub edited: Option<String>,
    #[serde(default)]
    pub versions: Vec<Version>,
    #[serde(default)]
    pub history: Vec<HistoryStep>,
    /// The History step the photo's settings are at, when it isn't the latest one (Go to History
    /// Step moved back): later steps stay listed and can be returned to until a new edit drops
    /// them. `None` (and catalogs written before the cursor existed) = the latest step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_cursor: Option<usize>,
    /// In "Recently Deleted".
    #[serde(default)]
    pub deleted: bool,
    /// In "Hidden": left out of All Photos, albums, search and People until the user unlocks Hidden
    /// or turns on Show Hidden ([`crate::HiddenMode`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Seen while browsing a folder on disk (Local), not added to the library: only folder views
    /// show it until it is added.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
    /// The file was protected (locked) in the camera: it carried the file system's Read-Only attribute when it was
    /// imported. Cameras set it with their protect function; `Filter::locked` finds these photos.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Video duration in seconds.
    #[serde(default)]
    pub duration: Option<f64>,
    /// Raw files: the camera's as-shot white balance (Kelvin, tint).
    #[serde(default)]
    pub as_shot_wb: Option<(f64, f64)>,
    /// The probed file's white-balance scale when it differs from the catalog's camera metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_relative_wb: Option<bool>,
    /// Hash of the file's bytes (hex), for duplicate detection and preview-cache keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// Raw input and verified DNG output. A later replacement must not claim the old raw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dng_origin: Option<Box<(String, String)>>,
    /// Lens corrections embedded in the file (DNG `WarpRectilinear` / `FixVignetteRadial`), applied when
    /// "Enable Profile Corrections" is on. Boxed: the corrections are 1.7 KB and few photos have them, and every photo of
    /// a library is in memory (the record was 2.8 KB a photo with them inline). Written as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_lens: Option<Box<lightcraft_develop::EmbeddedLens>>,
    /// Database and lookup rules last used to read this raw without finding a profile or completing a partial one.
    /// An ordinary sweep skips a matching stamp (#3767). A pending replacement marker requests a retry
    /// even for a complete database profile. A pending replacement and a miss from another database
    /// can coexist. Empty when neither applies.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lens_checked: String,
    /// An Apple ProRAW carrying its camera's local tone mapping (DNG `ProfileGainTableMap`): new
    /// photos start with "Camera local tone mapping" on ([`Photo::camera_defaults`]). Omitted when
    /// false, so photos imported before it existed keep their defaults.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub proraw_local_tone: bool,
    /// A virtual copy: the photo it was copied from (it shares that photo's file but has its own
    /// settings, metadata and history).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_of: Option<PhotoId>,
    /// Virtual copies' name ("Copy 1"). (`Box<str>`: the record is held to a small allocation.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_name: Option<Box<str>>,
    /// The settings import gave the photo when a user default (a raw/JPEG default preset, see
    /// the engine's import defaults) changed them from [`Photo::camera_defaults`]. They count as
    /// unedited, and Reset returns to them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::shared::read_optional",
        serialize_with = "crate::compact::develop_opt_out"
    )]
    pub import_look: Option<Arc<DevelopSettings>>,
    /// The photo's profile id when another app's XMP sidecar (one without LightCraft's develop settings, `lc:settings`)
    /// was last read into it: an import, Read Metadata from File, a re-read. LightCraft's read never applies that
    /// sidecar's profile reference (`crs:Look`), so its first save beside it keeps the reference while the photo still
    /// has this profile, and removes it once the profile changed (the engine's sidecar save). `None` when no such
    /// sidecar was read, or a save has since written LightCraft's settings beside the reference.
    /// Boxed, as [`Photo::stand_in_for`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_read_profile: Option<Box<String>>,
    /// Assisted culling scores (`None` until analysed). Boxed: few photos are culled, and with the place a burst
    /// arranged by hand keeps ([`Analysis::rank`]) the record no longer fit its 1,024 B block. Written as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<Box<Analysis>>,
    /// A raw file whose sensor data can't be decoded yet (an unsupported raw variant): why (the
    /// raw decoder's reason, e.g. "Nikon Huffman-compressed NEF …"). The photo is shown and
    /// edited from the camera's embedded JPEG preview — a rendered image with the camera's
    /// picture style baked in — so it is treated as a rendered (non-raw) source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_only: Option<String>,
    /// The app or decoder version that checked [`Photo::preview_only`]. ORFs use their decoder
    /// identity so a support change within the same app version also invalidates the result.
    /// Also set for supported ORF files: compressed ORF support was withdrawn after #3775, so
    /// old sensor-decodable records need rechecking too. Empty for other supported formats and
    /// legacy records. A stale stamp is rechecked when the library opens (issue #662).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preview_checked: String,
    /// A Local record: the fingerprint of its state when the browse catalogued it, to tell
    /// whether the user changed anything since (see [`crate::local`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_baseline: Option<u64>,
    /// The original is one of the files in the user's library folders on the sync server, read
    /// there in place: its path, starting with the folder's name (`Photos/2024/Trip/IMG_1.CR3`).
    /// Set by the server when it finds the file (and when the file moves); `None` for every other
    /// photo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_path: Option<String>,
    /// The original stays where the user keeps it (their Apple Photos library, or a folder on one device), added with
    /// Keep Originals Where They Are: it is never copied into the library nor uploaded to the sync server, and only the
    /// record, its edits and small previews travel. `None` for every other photo. Set when the photo is added. (Boxed: 40 B
    /// inline in every photo of a library otherwise.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Box<Origin>>,
    /// The file the person keeps, when [`Photo::source`] is a stand-in made from it (`photo.attachDecoded`: a DNG in the library's
    /// `Derived` folder, the host's development of a raw this build cannot decode). What the photo's place in a folder, a Local
    /// record's identity, "already imported", a folder move and the photo's XMP sidecar go by is that file
    /// ([`Photo::kept_path`]), not the stand-in. Set by [`crate::Op::SetStandIn`] (catalog format 24; before, the engine kept it
    /// in the library's `stand-ins.json`). A path on this device, like [`Photo::source`]'s: never sent to the sync server
    /// ([`crate::sync::portable`]). (Boxed: the record is held to a small allocation, see the catalog's tests.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in_for: Option<Box<String>>,
    /// The file an import made this photo's file from, when it converted it (a DNG from a CR3, a JPEG XL from a JPEG). The photo's
    /// own [`Photo::content_hash`], size and format are the converted file's; this is what tells that the original, met again, is
    /// this photo ([`Photo::content_hashes`]). `None` for every other photo. Set when the photo is added (catalog format 25).
    /// Also the raw a stand-in was developed from ([`Photo::stand_in_for`]), without a format: its DNG is developed as the DNG it
    /// is ([`Photo::camera_format`]). That one is this device's, and never sent ([`crate::sync::portable`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub converted_from: Option<Box<ConvertedFrom>>,
}

/// The file a photo's file was converted from ([`Photo::converted_from`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvertedFrom {
    /// Hash of the original's bytes, as [`Photo::content_hash`] is of the photo's file.
    pub hash: String,
    /// The original's size in bytes.
    #[serde(default)]
    pub size: u64,
    /// The original's file name and format, as the import found it.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub format: String,
}

/// Where the original of a photo kept where it is lives ([`Photo::origin`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub kind: OriginKind,
    /// Apple Photos: the asset's cloud identifier, the same on every device signed in to one iCloud Photos library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
    /// The sync device that added the photo (its id on the server; 0 when it wasn't signed in).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub device: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OriginKind {
    /// An asset of the device's Apple Photos library.
    Photos,
    /// A file in a folder on the device's disk.
    Folder,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What assisted culling measured on a photo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    /// Focus: 0 (blurred) .. 100 (crisp), from the detail in the photo's sharpest area.
    pub sharpness: f32,
    /// Exposure: share of clipped pixels, 0..1 (shadows + highlights).
    pub clipped: f32,
    /// Similar-shot group (burst), when the photo has neighbours that look alike.
    pub group: Option<u32>,
    /// The best photo of its group.
    pub best: bool,
    /// Set when the person arranged this photo's burst by hand (Window ▸ Bursts, or
    /// `photo.moveToBurst`): its place in [`Analysis::group`], 0 being the pick, or `Some(0)` for
    /// a photo taken out of every burst. Culling run again keeps such a photo's burst, place and
    /// pick (unless asked to regroup). `None` while the burst is as culling made it; left out of the
    /// catalog JSON then, so older catalogs read unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u32>,
}

impl Analysis {
    /// Whether the person placed this photo by hand (see [`Analysis::rank`]).
    pub fn by_hand(&self) -> bool {
        self.rank.is_some()
    }
}

/// Raw formats whose files carry vendor white-balance multipliers but no colour matrices: their starting
/// look is fitted to the file's own JPEG (the engine's `camera_preview::file_local_look` lists the same
/// formats). `format` is the file's extension or Lightroom's `fileFormat` name, in any case. Whether such a
/// file's white balance is edited relative to its as-shot look or in Kelvin depends on the camera:
/// [`relative_wb_camera`].
pub fn relative_wb_format(format: &str) -> bool {
    ["ARW", "SR2", "NEF", "NRW", "RW2", "RWL", "RAW", "RAF", "CR3", "CR2", "PEF", "SRW", "ORF", "ORI", "ERF", "MRW", "CRW"]
        .iter()
        .any(|f| format.eq_ignore_ascii_case(f))
}

/// Whether a raw of `format` shot on `camera` (Exif make and model, as [`Meta::camera`] keeps them) is developed
/// with a white balance relative to its as-shot look (6500 K / 0 means as shot, as for rendered photographs):
/// a file without colour matrices ([`relative_wb_format`]) whose camera has none measured either, nor
/// white-balance presets to read Kelvin from. A camera with matrices in `lightcraft_raw::spectral` edits in Kelvin:
/// the matrices turn its as-shot multipliers into a temperature, and the slider back, while its colour look stays
/// whatever the file's fit gives (issue #730). A camera in `lightcraft_raw::kelvin_presets` does the same through
/// its own presets. The engine's render path (`files.rs`) decides the same way from the file; both must agree.
pub fn relative_wb_camera(format: &str, camera: &str) -> bool {
    relative_wb_format(format) && lightcraft_raw::spectral::find_camera(camera).is_none() && !lightcraft_raw::kelvin_presets::covers_camera(camera)
}

/// [`Photo::camera_format`] of a photo's `format` and what its file was converted from.
pub fn camera_format<'a>(format: &'a str, from: Option<&'a ConvertedFrom>) -> &'a str {
    from.map(|c| c.format.as_str()).filter(|f| !f.is_empty() && format.eq_ignore_ascii_case("DNG")).unwrap_or(format)
}

/// Exif makes of more than one word whose models don't repeat them (a model that does, like `NIKON CORPORATION`'s
/// `NIKON D850`, needs no entry), each with the brand [`camera_name`] shows it as. The makes of the brands the raw
/// readers know (`lightcraft_raw`'s vendor checks: Olympus / OM, Minolta, Epson, Kodak, Ricoh / Pentax, Samsung,
/// Mamiya, Leica, Fujifilm, Phase One) as their cameras write them (checked against the Exif makes of the app's test raws,
/// 2026-11-12), and a few phone and camera makers of rendered files. The longest one that starts the camera is its make.
// ponytail: a list; a make of several words missing from it splits after its first word. Keeping the make apart in the
// catalog would be exact, but changes the catalog format and sync (card #368, option 2).
pub const LONG_MAKES: &[(&str, &str)] = &[
    ("OLYMPUS IMAGING CORP.", "OLYMPUS"),
    ("OLYMPUS CORPORATION", "OLYMPUS"),
    ("OLYMPUS OPTICAL CO.,LTD", "OLYMPUS"),
    ("OM Digital Solutions", "OM"),
    ("Minolta Co., Ltd.", "Minolta"),
    ("MINOLTA CO.,LTD", "MINOLTA"),
    ("KONICA MINOLTA", "KONICA MINOLTA"),
    ("Konica Minolta Camera, Inc.", "Konica Minolta"),
    ("SEIKO EPSON CORP.", "EPSON"),
    ("Eastman Kodak Company", "Kodak"),
    ("RICOH IMAGING COMPANY, LTD.", "RICOH"),
    ("SAMSUNG TECHWIN", "SAMSUNG"),
    ("SAMSUNG TECHWIN Co.", "SAMSUNG"),
    ("Mamiya-OP Co.,Ltd.", "Mamiya"),
    ("Leica Camera AG", "Leica"),
    ("FUJI PHOTO FILM CO., LTD.", "FUJIFILM"),
    ("CASIO COMPUTER CO.,LTD.", "CASIO"),
    ("Phase One", "Phase One"),
    ("Phase One A/S", "Phase One"),
    ("Arashi Vision", "Insta360"),
    ("LG Electronics", "LG"),
    ("HMD Global", "Nokia"),
];

/// The Exif make and model a [`Meta::camera`] was joined from (`"Make Model"`), as the camera wrote them, for a file
/// that carries them again (an export). The make ends where the model repeats its first word (`"Canon Canon EOS R6"`
/// is `Canon` / `Canon EOS R6`, `"NIKON CORPORATION NIKON D850"` is `NIKON CORPORATION` / `NIKON D850`), else after a
/// make of several words ([`LONG_MAKES`]), else after the first word (`"SONY ILCE-7M3"`, `"Apple iPhone 15 Pro"`).
/// One word is a model without a make; an empty camera is neither (`""`).
pub fn camera_make_model(camera: &str) -> (&str, &str) {
    let camera = camera.trim();
    let mut words = Vec::new();
    let mut from = 0;
    for w in camera.split_whitespace() {
        let at = camera.get(from..).and_then(|s| s.find(w)).map_or(from, |i| from + i);
        words.push((at, w));
        from = at + w.len();
    }
    let split = |at: usize| (camera.get(..at).unwrap_or_default().trim_end(), camera.get(at..).unwrap_or_default().trim_start());
    let Some(&(_, first)) = words.first() else { return ("", "") };
    if let Some(&(at, _)) = words.iter().skip(1).find(|(_, w)| w.eq_ignore_ascii_case(first)) {
        return split(at);
    }
    let long = LONG_MAKES
        .iter()
        .map(|(m, _)| m)
        .filter(|m| {
            camera.get(..m.len()).is_some_and(|p| p.eq_ignore_ascii_case(m))
                && camera.get(m.len()..).is_some_and(|r| r.starts_with(char::is_whitespace))
        })
        .max_by_key(|m| m.len());
    match (long, words.get(1)) {
        (Some(m), _) => split(m.len()),
        (None, Some(&(at, _))) => split(at),
        (None, None) => ("", camera),
    }
}

/// The camera as one name to show (Info, the camera filter's choices, the TV viewer), from a [`Meta::camera`] key, which
/// stays what filters and per-camera lookups match on: the model when it starts with the make's brand (`"Canon Canon EOS
/// R6"` is `Canon EOS R6`, `"NIKON CORPORATION NIKON D850"` is `NIKON D850`), else the brand and the model (`SONY
/// ILCE-7M3`, `Apple iPhone 15 Pro`, `"OLYMPUS IMAGING CORP. E-M5"` is `OLYMPUS E-M5`), else whichever there is. The brand
/// of a make of several words is [`LONG_MAKES`]'s, else the make's first word.
pub fn camera_name(camera: &str) -> String {
    let (make, model) = camera_make_model(camera);
    if make.is_empty() || model.is_empty() {
        return if make.is_empty() { model } else { make }.to_string();
    }
    let brand =
        LONG_MAKES.iter().find(|(m, _)| m.eq_ignore_ascii_case(make)).map(|(_, b)| *b).or_else(|| make.split_whitespace().next()).unwrap_or(make);
    let branded = model.get(..brand.len()).is_some_and(|p| p.eq_ignore_ascii_case(brand))
        && model.get(brand.len()..).is_some_and(|rest| !rest.starts_with(char::is_alphanumeric));
    if branded { model.to_string() } else { format!("{brand} {model}") }
}

/// This build's app version: the support-check stamp for formats without a separate decoder identity.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The [`Photo::preview_checked`] stamp for a `preview_only` decided by this build: its version
/// when the photo is preview-only, empty otherwise.
pub fn preview_stamp(preview_only: &Option<String>) -> String {
    if preview_only.is_some() { APP_VERSION.to_string() } else { String::new() }
}

fn preview_check_version(format: &str) -> &'static str {
    if format.eq_ignore_ascii_case("orf") { lightcraft_raw::ORF_DECODER_VERSION } else { APP_VERSION }
}

/// A fresh probe's stamp using the format it actually found, including supported ORFs.
/// ORFs follow the decoder identity so an upgrade within the same app version is rechecked.
pub fn preview_stamp_for(format: &str, preview_only: &Option<String>) -> String {
    if format.eq_ignore_ascii_case("orf") { preview_check_version(format).to_string() } else { preview_stamp(preview_only) }
}

/// How the second half of [`Photo::dng_origin`] begins for a stand-in ([`Photo::developed_mark`]): its DNG's hash follows.
const DEVELOPED: &str = "stand-in:";

impl Photo {
    /// An alias for finding the converted photo: the hash of the raw its DNG was made of ([`Photo::dng_origin`]), or of the original an
    /// import converted ([`Photo::converted_from`]). Restore must still verify the photo's own file itself.
    pub fn imported_raw_hash(&self) -> Option<&str> {
        let dng = self.dng_origin.as_deref().filter(|(_, output)| self.content_hash.as_ref() == Some(output)).map(|(raw, _)| raw);
        let original = dng.or_else(|| self.converted_from.as_deref().map(|c| &c.hash));
        original.filter(|h| self.copy_of.is_none() && !h.is_empty()).map(String::as_str)
    }

    /// Keep the newest [`HISTORY_LIMIT`](crate::HISTORY_LIMIT) History steps, plus an Import step
    /// ([`HistoryStep::start`]) at the bottom; the cursor moves with its step, or to the oldest step
    /// kept after the Import step when its own is dropped. Returns how many were dropped.
    pub fn trim_history(&mut self) -> usize {
        let drop = crate::history_overflow(&self.history);
        let (from, n) = (drop.start, drop.len());
        if n > 0 {
            self.history.drain(drop);
            // a cursor after the dropped steps moves with its step; one on a dropped step goes to the oldest kept
            // after the Import step (or the Import step itself, if that was where it was)
            self.history_cursor = self.history_cursor.map(|c| if c < from { c } else { c.saturating_sub(n).max(from) });
        }
        n
    }

    /// The History step the settings are at (the cursor, clamped to the list; `None` = no history).
    pub fn history_index(&self) -> Option<usize> {
        let last = self.history.len().checked_sub(1)?;
        Some(self.history_cursor.map_or(last, |c| c.min(last)))
    }

    pub fn new(id: PhotoId, source: Source, file_name: &str, format: &str, width: u32, height: u32, imported: &str) -> Photo {
        Photo {
            id,
            source,
            file_name: file_name.to_string(),
            kind: MediaKind::Image,
            format: format.to_string(),
            width,
            height,
            file_size: 0,
            captured: None,
            imported: imported.to_string(),
            meta: Meta::default(),
            rating: 0,
            flag: Flag::None,
            label: None,
            develop: crate::shared::default_settings(),
            edited: None,
            versions: Vec::new(),
            history: Vec::new(),
            history_cursor: None,
            deleted: false,
            hidden: false,
            local: false,
            locked: false,
            duration: None,
            as_shot_wb: None,
            source_relative_wb: None,
            content_hash: None,
            dng_origin: None,
            embedded_lens: None,
            lens_checked: String::new(),
            proraw_local_tone: false,
            copy_of: None,
            copy_name: None,
            import_look: None,
            sidecar_read_profile: None,
            analysis: None,
            preview_only: None,
            preview_checked: String::new(),
            local_baseline: None,
            server_path: None,
            origin: None,
            stand_in_for: None,
            converted_from: None,
        }
    }
    /// The contents this photo is known by, each with the size of the file: its own file's, and that of the original an import
    /// converted it from ([`Photo::converted_from`]). A file with one of them is this photo again.
    pub fn content_hashes(&self) -> impl Iterator<Item = (u64, &str)> {
        let own = self.content_hash.as_deref().map(|h| (self.file_size, h));
        own.into_iter().chain(self.converted_from.as_deref().map(|c| (c.size, c.hash.as_str())).filter(|(_, h)| !h.is_empty()))
    }
    /// How the content hash of the raw a stand-in was developed from begins (16 digits): its DNG's folder is named after that hash.
    /// All there is of it for a photo developed by a build that didn't note the raw yet; `None` for one that has the note
    /// ([`Photo::converted_from`]), and for every photo that is not a stand-in.
    pub fn original_hash_start(&self) -> Option<&str> {
        let (Some(_), None, None, Source::File { path }) = (&self.stand_in_for, &self.converted_from, self.copy_of, &self.source) else {
            return None;
        };
        let folder = std::path::Path::new(path).parent()?.file_name()?.to_str()?;
        (folder.len() == 16 && folder.bytes().all(|b| b.is_ascii_hexdigit())).then_some(folder)
    }
    /// Whether a file with the content `hash` is this photo again: its own file, the original that file was converted from
    /// ([`Photo::content_hashes`]), or the raw a stand-in was developed from.
    pub fn is_known_by(&self, hash: &str) -> bool {
        self.content_hashes().any(|(_, own)| own == hash) || self.original_hash_start().is_some_and(|start| hash.starts_with(start))
    }
    /// The content hash of the raw that this photo's DNG was developed from by a host's decoder ([`Photo::stand_in_for`]), or how it
    /// begins (16 digits: [`Photo::original_hash_start`]). `None` for a photo that is its own file, one an import or a person
    /// converted included: its original is not kept as the photo's.
    pub fn raw_hash(&self) -> Option<&str> {
        self.stand_in_for.as_ref()?;
        self.converted_from.as_deref().map(|c| c.hash.as_str()).filter(|h| !h.is_empty()).or_else(|| self.original_hash_start())
    }
    /// The raw that this photo's DNG was developed from by a decoder of another device (its content hash, or how it begins): the
    /// photo is here without that raw, which joins it when it is imported (card #1126). `None` for one that has it
    /// ([`Photo::raw_hash`]), for a virtual copy, and once the photo has another file than that DNG.
    pub fn raw_elsewhere(&self) -> Option<&str> {
        let (raw, made) = self.dng_origin.as_deref().filter(|_| self.stand_in_for.is_none() && self.copy_of.is_none())?;
        (made.strip_prefix(DEVELOPED) == self.content_hash.as_deref() && self.content_hash.is_some() && !raw.is_empty()).then_some(raw)
    }
    /// What [`Photo::dng_origin`] says of a stand-in, for the library's other devices: the raw, and the DNG developed from it in a
    /// form that a build without [`Photo::raw_elsewhere`] doesn't take for the photo's own raw ([`Photo::imported_raw_hash`]): it would
    /// pass over a raw this library doesn't have. `None` when it says so already, and for every other photo.
    pub fn developed_mark(&self) -> Option<Box<(String, String)>> {
        let made = format!("{DEVELOPED}{}", self.content_hash.as_deref()?);
        let told = self.dng_origin.as_deref().is_some_and(|(_, m)| *m == made);
        self.raw_hash().filter(|_| !told && self.copy_of.is_none()).map(|raw| Box::new((raw.to_string(), made)))
    }
    /// Whether this photo's DNG was made of a raw by an import or by Convert to DNG, which keep that raw's hash ([`Photo::dng_origin`]).
    pub fn is_dng_of_a_raw(&self) -> bool {
        self.dng_origin.as_deref().is_some_and(|(_, made)| !made.starts_with(DEVELOPED))
    }
    /// Whether a file with the content `hash` is the raw this photo's DNG was developed from ([`Photo::raw_hash`]).
    pub fn is_developed_from(&self, hash: &str) -> bool {
        self.raw_hash().is_some_and(|raw| hash.starts_with(raw))
    }
    /// The file that is this photo for the folder it is in: the original a stand-in was developed from, else the photo's own
    /// file. `None` for a demo scene. (Where the pixels are read from, and whether the disk is there, go by [`Photo::source`].)
    pub fn kept_path(&self) -> Option<&str> {
        match (&self.stand_in_for, &self.source) {
            (Some(kept), _) => Some(kept.as_str()),
            (None, Source::File { path }) => Some(path),
            (None, Source::Demo { .. }) => None,
        }
    }
    /// The folder of [`Photo::server_path`] (`Photos/2024/Trip`).
    pub fn server_folder(&self) -> Option<&str> {
        self.server_path.as_deref().map(|p| p.rsplit_once('/').map_or("", |(dir, _)| dir))
    }
    /// Sets [`Photo::preview_only`] as this build decided it, with its stamp.
    pub fn set_preview_only(&mut self, preview_only: Option<String>) {
        self.preview_checked = self.preview_stamp(&preview_only);
        self.preview_only = preview_only;
    }
    /// The stamp for a fresh probe. Supported ORFs keep it too, so a decoder change is checked
    /// once, without repeatedly probing uncompressed ORFs on every library open.
    pub fn preview_stamp(&self, preview_only: &Option<String>) -> String {
        preview_stamp_for(&self.format, preview_only)
    }
    /// A preview-only photo or ORF checked by another app or decoder version (or before stamps
    /// existed), so this build should probe its file again (issues #662 and #3775).
    pub fn preview_only_stale(&self) -> bool {
        (self.preview_only.is_some() || self.format.eq_ignore_ascii_case("orf")) && self.preview_checked != preview_check_version(&self.format)
    }
    /// A raw file developed from its sensor data: not a rendered image, and not a raw shown from
    /// its embedded preview ([`Photo::preview_only`]).
    pub fn develops_raw(&self) -> bool {
        self.kind == MediaKind::Raw && self.preview_only.is_none()
    }
    /// A raw developed from a look fitted to its own JPEG (ARW, NEF, RW2, RAF, CR3, CR2, PEF, SRW, ORF: vendor
    /// WB multipliers, no colour matrices in the file; RWL and RAW are Leica's and the oldest Panasonic bodies'
    /// names for RW2 files). The engine's `camera_preview::file_local_look` covers the same formats.
    pub fn fitted_look(&self) -> bool {
        self.develops_raw() && relative_wb_format(self.camera_format())
    }
    /// White balance relative to the camera's as-shot look, as for rendered photographs: a
    /// [`Photo::fitted_look`] raw whose camera has no colour matrices measured either
    /// ([`relative_wb_camera`]). Other raws edit white balance in Kelvin. A scale stored from a verified
    /// read of the file ([`Photo::source_relative_wb`], set by Reload and Relink) overrides that
    /// rule of format and camera.
    pub fn relative_wb(&self) -> bool {
        self.develops_raw() && self.source_relative_wb.unwrap_or_else(|| relative_wb_camera(self.camera_format(), &self.meta.camera))
    }
    /// The raw format this photo is developed as: its file's, but for a DNG an import made of a camera's raw, which stays that raw (the
    /// decoder reads it as one, `lightcraft_raw::made_from`). Whatever goes by the maker's format goes by this; [`Photo::format`] is
    /// what the file is.
    pub fn camera_format(&self) -> &str {
        camera_format(&self.format, self.converted_from.as_deref())
    }
    /// Every settings holder of this photo that can carry segmentation grids: the develop
    /// settings, the versions', the history steps' and the import look. A snapshot's shared grid
    /// table ([`crate::Catalog`]'s `grids`) covers all of them, so a new holder belongs here.
    pub(crate) fn settings_holders(&self) -> impl Iterator<Item = &Arc<DevelopSettings>> {
        std::iter::once(&self.develop)
            .chain(self.versions.iter().map(|v| &v.settings))
            .chain(self.history.iter().map(|h| &h.settings))
            .chain(self.import_look.iter())
    }
    /// Every stored develop state, including the import look, history and versions.
    pub fn settings_holders_mut(&mut self) -> impl Iterator<Item = &mut Arc<DevelopSettings>> {
        let Photo { develop, versions, history, import_look, .. } = self;
        std::iter::once(develop)
            .chain(versions.iter_mut().map(|v| &mut v.settings))
            .chain(history.iter_mut().map(|h| &mut h.settings))
            .chain(import_look.as_mut())
    }
    /// The develop settings import gave this photo: [`Photo::camera_defaults`], or the user's
    /// default preset applied on top of them ([`Photo::import_look`]). Like the camera defaults,
    /// in the photo's own rendering process.
    pub fn import_defaults(&self) -> DevelopSettings {
        match &self.import_look {
            Some(l) => DevelopSettings { process: self.develop.process, ..(**l).clone() },
            None => self.camera_defaults(),
        }
    }
    /// The built-in defaults for this photo, before any user default preset: raws start from
    /// their as-shot white balance; lens corrections on when the file has them, and for a CR3, whose
    /// camera's vignetting correction is measured from its JPEG once it is decoded (the engine's
    /// `camera_preview::jpeg_vignetting`; no import probe sees it); the camera's local tone mapping on
    /// for Apple ProRAW that carries it (its `ProfileToneCurve` is made to follow the gain table map, so
    /// without the map the photo renders far too dark; Lightroom's default "Apple ProRaw" look applies
    /// the map at full strength). They
    /// carry the photo's own rendering process ([`lightcraft_develop::ProcessVersion`]): which
    /// process a photo renders with is not an edit, so comparisons with its defaults (edited?
    /// still as imported?) don't change when a newer process exists. A new photo has the latest.
    pub fn camera_defaults(&self) -> DevelopSettings {
        let relative = self.relative_wb();
        let wb = if relative { Some((6500.0, 0.0)) } else { self.as_shot_wb };
        let mut d = match wb {
            Some((t, tint)) => DevelopSettings::for_raw(t, tint),
            // (a raw edited in Kelvin whose as-shot white hasn't been read from its file yet, e.g. one imported before
            // its camera was known: still a raw's sharpening, colour noise reduction and Remove Hot Pixels)
            None if self.develops_raw() => DevelopSettings::for_raw(6500.0, 0.0),
            None => DevelopSettings::default(),
        };
        if self.develops_raw() && !relative {
            d.wb.scale = lightcraft_develop::WbScale::Kelvin;
        }
        if self.embedded_lens.is_some() || (self.develops_raw() && self.camera_format().eq_ignore_ascii_case("CR3")) {
            d.optics.lens_profile = true;
        }
        if self.proraw_local_tone && self.develops_raw() {
            d.profile.camera_local_tone = true;
        }
        d.process = self.develop.process;
        d
    }
    /// The file name's extension without the dot, as written (`CR2` for `IMG_0042.CR2`); empty
    /// when the name has none (`README`, a dot file such as `.hidden`).
    pub fn extension(&self) -> &str {
        self.file_name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()).map_or("", |(_, ext)| ext)
    }
    /// A video clip (an MP4, a MOV, …), which the image decoders can't read. Besides the kind, the
    /// format and the extension count: a Lightroom catalog lists its videos with the format `VIDEO`,
    /// and libraries made before they were imported as videos hold them as images.
    pub fn is_video(&self) -> bool {
        const EXTENSIONS: [&str; 12] = ["mp4", "mov", "m4v", "avi", "mts", "m2ts", "3gp", "mkv", "webm", "wmv", "mpg", "mpeg"];
        self.kind == MediaKind::Video
            || self.format.eq_ignore_ascii_case("VIDEO")
            || EXTENSIONS.iter().any(|e| self.extension().eq_ignore_ascii_case(e))
    }
    /// Width and height in pixels as the photo is shown: turned by its orientation and cut by its
    /// crop. Straightening and Constrain Crop shrink the crop without changing its shape, so the
    /// aspect is exact and the edges can read a little larger than an export.
    pub fn shown_size(&self) -> (f64, f64) {
        let (w, h) = (self.width as f64, self.height as f64);
        let (w, h) = if self.develop.orientation.swaps_axes() { (h, w) } else { (w, h) };
        let r = self.develop.crop.geometry.rect;
        // a crop read from a file or an agent is hostile: no NaN, nothing outside the frame (with
        // Generative Expand, nothing beyond the grown photo)
        let most = if self.develop.crop.expand { 1.0 + 2.0 * lightcraft_geom::EXPAND_MAX } else { 1.0 };
        let part = |len: f64| if len.is_finite() { len.clamp(0.0, most) } else { 1.0 };
        (w * part(r.width()), h * part(r.height()))
    }
    /// Cropped or straightened.
    pub fn is_cropped(&self) -> bool {
        !self.develop.crop.geometry.is_identity()
    }
    /// How many keywords the photo has: a hierarchical keyword (`travel|italy|rome`) is one, and
    /// the same keyword in different case or with stray spaces counts once; blank ones don't count.
    pub fn keyword_count(&self) -> usize {
        let mut seen: Vec<String> = self.meta.keywords.iter().map(|k| k.trim().to_lowercase()).filter(|k| !k.is_empty()).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }
    /// The people in the photo: the names on its face regions, trimmed, each once (names that
    /// differ only in case are one person, as first seen). Pets and unnamed faces are not people.
    pub fn people(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for r in self.meta.regions.iter().filter(|r| r.kind == lightcraft_meta::RegionKind::Face) {
            let Some(name) = r.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) else { continue };
            if !out.iter().any(|o| o.to_lowercase() == name.to_lowercase()) {
                out.push(name);
            }
        }
        out
    }
    /// In the library: not deleted and not only browsed (Local).
    pub fn in_library(&self) -> bool {
        !self.deleted && !self.local
    }
    /// In the library and not hidden itself. What counts and tallies the user sees are made of is
    /// [`crate::Catalog::shows`], which also leaves out the photos of hidden albums.
    pub fn visible(&self) -> bool {
        self.in_library() && !self.hidden
    }
    /// The file Missing Photos checks for this photo, if it is in scope: a library photo (not in
    /// Recently Deleted, not a Local-only record seen while browsing a folder) whose original is a
    /// file. Browse records are out of scope on purpose: browsing can leave tens of thousands of
    /// them in the catalog, they never show in library views (Missing Photos included), and a
    /// folder that is gone is simply not browsed again. The sidebar count, the Missing Photos view,
    /// `library.missing` and Find Missing Photos all use this one rule.
    pub fn library_file(&self) -> Option<&str> {
        match &self.source {
            Source::File { path } if self.in_library() => Some(path),
            _ => None,
        }
    }
    /// Whether the photo's settings are `defaults` ([`DevelopSettings::matches_default_look`]), As Shot counting as
    /// As Shot whatever numbers it stores: it reads the source's current white, and stored numbers can predate a
    /// decoder update or be on the relative scale of a raw imported before its camera was edited in Kelvin (issue
    /// #730).
    pub fn develop_matches(&self, mut defaults: DevelopSettings) -> bool {
        if self.develop.wb.mode == WbMode::AsShot && defaults.wb.mode == WbMode::AsShot {
            defaults.wb = self.develop.wb;
        }
        self.develop_is(defaults)
    }
    /// Edited by the user: settings differ from what import gave the photo, As Shot's stored numbers aside.
    /// Without an import look, Remove Hot Pixels is set aside too: such a photo doesn't record which default it had.
    pub fn is_edited(&self) -> bool {
        let mut defaults = self.import_defaults();
        // Remove Hot Pixels is on for raws imported since the box exists and off for older ones
        // (#4255). A photo without an import look doesn't record which it had, so neither is an edit;
        // an import look records the box, so a change to it is one.
        if self.import_look.is_none() {
            defaults.detail.nr_outliers = self.develop.detail.nr_outliers;
        }
        !self.develop_matches(defaults) && !self.develop.is_unedited()
    }
    /// Whether the photo's develop settings are `defaults`, the lens corrections switch aside when the file has no
    /// lens data: without any the switch corrects nothing, so a CR3 imported before CR3s started with it on (their
    /// correction is measured when decoded) still has its import settings and look. A remembered denoiser with no
    /// denoise amount is not a difference either ([`DevelopSettings::matches_default_look`]).
    pub fn develop_is(&self, mut defaults: DevelopSettings) -> bool {
        if self.embedded_lens.is_none() {
            defaults.optics.lens_profile = self.develop.optics.lens_profile;
        }
        self.develop.matches_default_look(defaults)
    }
    /// Capture time if known, else import time (sort key).
    pub fn date(&self) -> &str {
        self.captured.as_deref().unwrap_or(&self.imported)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub id: AlbumId,
    pub name: String,
    /// Containing folder (an album with `folder = true`).
    #[serde(default)]
    pub parent: Option<AlbumId>,
    /// Folders hold albums, not photos.
    #[serde(default)]
    pub folder: bool,
    #[serde(default)]
    pub photos: Vec<PhotoId>,
    #[serde(default)]
    pub cover: Option<PhotoId>,
    /// A smart album: its photos are every (non-deleted) photo matching these rules, evaluated
    /// live; `photos` stays empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart: Option<Box<crate::Filter>>,
    /// The Quick Collection: a regular album that B adds to (one per library).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quick: bool,
    /// Its place among the albums of the same kind in its folder, once the user ordered them by
    /// hand (see [`crate::Catalog::album_children`]); `None`: listed by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
    /// Hidden, with everything in it for a folder: it shows only under Hidden, and the photos of its albums leave
    /// every other view as hidden photos do ([`crate::Catalog::is_hidden`]). Unhidden, it is back where it was.
    /// Format version 22.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Its photos (a folder's: those of every album in it) are left out of All Photos; it stays in the sidebar, and
    /// they stay in every other view ([`crate::Catalog::left_out`]). Format version 22.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_out: bool,
    /// Custom Order: the photos in the order the user set by hand ([`crate::SortKey::Custom`],
    /// format version 28). Only members; photos added later (not listed) follow in the order they
    /// were added. Empty: no custom order yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub photo_order: Vec<PhotoId>,
}

impl Album {
    /// A regular (manual) album.
    pub fn new(id: AlbumId, name: impl Into<String>) -> Album {
        Album {
            id,
            name: name.into(),
            parent: None,
            folder: false,
            photos: Vec::new(),
            cover: None,
            smart: None,
            quick: false,
            order: None,
            hidden: false,
            left_out: false,
            photo_order: Vec::new(),
        }
    }
    pub fn is_smart(&self) -> bool {
        self.smart.is_some()
    }
}

#[cfg(test)]
mod edited_tests {
    use super::*;
    use lightcraft_develop::WbScale;

    #[test]
    fn a_video_is_known_by_its_kind_format_or_extension() {
        let file = |name: &str, format: &str| Photo::new(PhotoId(1), Source::Demo { scene: 0 }, name, format, 10, 10, "2026-10-01T00:00:00");
        let mut clip = file("a.jpg", "JPEG");
        clip.kind = MediaKind::Video;
        assert!(clip.is_video(), "by its kind");
        assert!(file("clip", "video").is_video(), "by the format a Lightroom catalog gives videos");
        for name in ["VID_1.mp4", "a.MOV", "b.m4v", "c.mts", "d.webm"] {
            assert!(file(name, "").is_video(), "{name}");
        }
        // (a name without an extension, or a dot file, has none)
        for (name, format) in [("a.jpg", "JPEG"), ("a.arw", "ARW"), ("a.heic", "HEIC"), ("mp4", ""), (".mov", "")] {
            assert!(!file(name, format).is_video(), "{name}");
        }
    }

    #[test]
    fn raw_with_import_settings_is_not_edited() {
        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.arw", "ARW", 10, 10, "2026-10-01T00:00:00");
        p.as_shot_wb = Some((5200.0, 4.0));
        p.develop = Arc::new(p.import_defaults());
        assert!(!p.is_edited(), "import look counts as unedited");
        let mut d = (*p.develop).clone();
        d.light.exposure = 0.5;
        p.develop = Arc::new(d);
        assert!(p.is_edited());
        p.develop = Arc::new(DevelopSettings::default());
        assert!(!p.is_edited(), "a full reset is unedited too");
    }

    /// Issue #4255: a raw imported before Remove Hot Pixels existed has the box off, one imported since
    /// has it on: neither is an edit, and a real edit on top of either still is one.
    #[test]
    fn remove_hot_pixels_on_or_off_is_not_an_edit() {
        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.arw", "ARW", 10, 10, "2026-10-01T00:00:00");
        p.kind = MediaKind::Raw;
        let now = p.import_defaults();
        assert!(now.detail.nr_outliers, "a raw imported now has the box on");
        let mut before = now.clone();
        before.detail.nr_outliers = false;
        for (settings, what) in [(before, "imported before the box"), (now, "imported now")] {
            p.develop = Arc::new(settings.clone());
            assert!(!p.is_edited(), "{what}");
            let mut edited = settings;
            edited.light.exposure = 0.5;
            p.develop = Arc::new(edited);
            assert!(p.is_edited(), "{what}: an edit still is one");
        }
    }

    /// A default preset's import look records the box, so switching only it is still an edit there.
    #[test]
    fn remove_hot_pixels_against_an_import_look_is_an_edit() {
        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.arw", "ARW", 10, 10, "2026-10-01T00:00:00");
        p.kind = MediaKind::Raw;
        let mut look = p.camera_defaults();
        look.light.exposure = 0.25;
        p.import_look = Some(Arc::new(look.clone()));
        p.develop = Arc::new(look.clone());
        assert!(!p.is_edited(), "the preset's look is as imported");
        look.detail.nr_outliers = !look.detail.nr_outliers;
        p.develop = Arc::new(look);
        assert!(p.is_edited(), "switching Remove Hot Pixels against the preset's look is an edit");
    }

    #[test]
    fn an_inactive_denoiser_choice_keeps_a_raw_unedited() {
        use lightcraft_develop::DenoiseModelPin;

        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.arw", "ARW", 10, 10, "2026-10-01T00:00:00");
        p.kind = MediaKind::Raw;
        p.as_shot_wb = Some((5200.0, 4.0));
        let pin = DenoiseModelPin { id: "example".into(), version: "1".into(), sha256: Some("a".repeat(64)) };
        let mut picked = p.import_defaults();
        picked.enhance.denoise_model = Some(pin.clone());
        p.develop = Arc::new(picked);
        assert!(!p.is_edited(), "choosing a model alone leaves the raw as imported");
        Arc::make_mut(&mut p.develop).light.exposure = 0.5;
        assert!(p.is_edited(), "the exposure adjustment still counts");

        let mut preset = p.camera_defaults();
        preset.light.exposure = 0.25;
        preset.enhance.denoise = 60.0;
        preset.enhance.denoise_on = Some(false);
        p.import_look = Some(Arc::new(preset.clone()));
        let mut picked = preset.clone();
        picked.enhance.denoise_model = Some(pin);
        p.develop = Arc::new(picked);
        assert!(!p.is_edited(), "choosing a model also preserves a preset's look with denoise off");

        preset.enhance.denoise_on = Some(true);
        p.import_look = Some(Arc::new(preset));
        Arc::make_mut(&mut p.develop).enhance.denoise_on = Some(true);
        assert!(p.is_edited(), "a different model at the preset's active amount changes the look");
    }

    #[test]
    fn the_process_a_photo_renders_with_is_not_an_edit() {
        use lightcraft_develop::ProcessVersion;
        // a photo on another process than the latest (a V1 photo once a later process is the
        // latest, or a photo saved by a newer LightCraft)
        let other = ProcessVersion(ProcessVersion::LATEST.0 + 1);
        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.dng", "DNG", 10, 10, "2026-10-01T00:00:00");
        p.kind = MediaKind::Raw;
        p.as_shot_wb = Some((5200.0, 4.0));
        assert_eq!(p.camera_defaults().process, ProcessVersion::LATEST, "a new photo gets the latest");
        p.develop = Arc::new(DevelopSettings { process: other, ..p.import_defaults() });
        assert_eq!((p.camera_defaults().process, p.import_defaults().process), (other, other));
        assert!(!p.is_edited(), "still as imported");
        // with a default preset's look as well
        let mut look = DevelopSettings::for_raw(5200.0, 4.0);
        look.light.exposure = 0.3;
        p.import_look = Some(Arc::new(look.clone()));
        p.develop = Arc::new(DevelopSettings { process: other, ..look });
        assert_eq!(p.import_defaults().process, other);
        assert!(!p.is_edited());
        let mut d = (*p.develop).clone();
        d.light.exposure = 1.0;
        p.develop = Arc::new(d);
        assert!(p.is_edited(), "an edit still is one");
    }

    /// Lens corrections start on for a raw whose file has lens data, and for every CR3: its camera's vignetting
    /// correction is measured from its JPEG only when it is decoded. A CR3 imported with them off (before CR3s started
    /// with them on) is still unedited while it has no lens data; once it has, the switch is an edit.
    #[test]
    fn cr3s_start_with_lens_corrections_on() {
        let raw = |name: &str, format: &str| {
            let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, name, format, 10, 10, "2026-10-01T00:00:00");
            p.kind = MediaKind::Raw;
            p
        };
        assert!(raw("a.cr3", "cr3").camera_defaults().optics.lens_profile);
        assert!(!raw("a.cr2", "CR2").camera_defaults().optics.lens_profile);
        assert!(!raw("a.arw", "ARW").camera_defaults().optics.lens_profile);
        let mut with_lens = raw("a.arw", "ARW");
        with_lens.embedded_lens = Some(Default::default());
        assert!(with_lens.camera_defaults().optics.lens_profile);
        let mut jpeg = raw("a.jpg", "CR3");
        jpeg.kind = MediaKind::Image;
        assert!(!jpeg.camera_defaults().optics.lens_profile, "only a raw that develops");
        let mut old = raw("a.cr3", "CR3");
        old.develop = Arc::new(DevelopSettings { optics: Default::default(), ..old.camera_defaults() });
        assert!(!old.develop.optics.lens_profile && !old.is_edited());
        assert!(old.develop_is(old.camera_defaults()), "still its import look (its embedded preview stands in)");
        old.embedded_lens = Some(Default::default());
        assert!(old.is_edited() && !old.develop_is(old.camera_defaults()), "with lens data to apply, off is an edit");
    }

    #[test]
    fn a_raw_starts_with_the_camera_local_tone_mapping_on() {
        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.dng", "DNG", 10, 10, "2026-10-01T00:00:00");
        p.kind = MediaKind::Raw;
        p.as_shot_wb = Some((5200.0, 4.0));
        // (on for every photo here, with or without a map in the file: without one there is nothing to apply)
        assert!(p.camera_defaults().profile.camera_local_tone, "no map");
        p.proraw_local_tone = true;
        assert!(p.camera_defaults().profile.camera_local_tone, "Apple ProRAW");
        p.develop = Arc::new(p.import_defaults());
        assert!(!p.is_edited(), "the option on is part of the import look, not an edit");
        // the flag is left out of the catalog when false, so older photos read back unchanged
        let mut plain = Photo::new(PhotoId(2), Source::Demo { scene: 0 }, "b.dng", "DNG", 10, 10, "2026-10-01T00:00:00");
        plain.kind = MediaKind::Raw;
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("proraw_local_tone"), "{json}");
        let back: Photo = serde_json::from_str(&json).unwrap();
        assert!(!back.proraw_local_tone);
        assert!(serde_json::from_str::<Photo>(&serde_json::to_string(&p).unwrap()).unwrap().proraw_local_tone, "kept when true");
    }

    #[test]
    fn a_stand_in_s_folder_says_how_its_raw_s_hash_begins() {
        let start = "0123456789abcdef";
        let at = |path: &str| {
            let mut p = Photo::new(PhotoId(1), Source::File { path: path.into() }, "a.dng", "DNG", 10, 10, "2026-10-01T00:00:00");
            p.stand_in_for = Some(Box::new("/Trip/a.nef".into()));
            p
        };
        let p = at("/lib/Derived/0123456789abcdef/a.dng");
        assert_eq!(p.original_hash_start(), Some(start));
        assert!(p.is_known_by("0123456789abcdef0123456789abcdef") && !p.is_known_by("0123456789abcdee0123456789abcdef"));
        // no hash to name the folder after; not a stand-in; a virtual copy; one that has the whole hash
        for path in ["/lib/Derived/photo-1/a.dng", "/lib/Derived/photo-1234567890/a.dng", "a.dng", ""] {
            assert_eq!(at(path).original_hash_start(), None, "{path}");
        }
        assert_eq!(Photo { stand_in_for: None, ..p.clone() }.original_hash_start(), None);
        assert_eq!(Photo { copy_of: Some(PhotoId(2)), ..p.clone() }.original_hash_start(), None);
        let whole = ConvertedFrom { hash: "0123456789abcdef0000000000000000".into(), ..Default::default() };
        let noted = Photo { converted_from: Some(Box::new(whole)), ..p };
        assert_eq!(noted.original_hash_start(), None);
        assert!(noted.is_known_by("0123456789abcdef0000000000000000") && !noted.is_known_by("0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn a_raw_converted_to_dng_stays_that_raw() {
        let raw = |format: &str, from: Option<&str>| {
            let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a", format, 10, 10, "2026-10-01T00:00:00");
            p.kind = MediaKind::Raw;
            p.meta.camera = "Pentax K-1".into();
            p.as_shot_wb = Some((5200.0, 4.0));
            p.converted_from = from.map(|f| Box::new(ConvertedFrom { hash: "ab".into(), size: 9, name: "a".into(), format: f.into() }));
            p
        };
        for format in ["NEF", "CR3", "RAF"] {
            let (was, is) = (raw(format, None), raw("DNG", Some(format)));
            assert_eq!((is.camera_format(), is.format.as_str()), (format, "DNG"));
            assert_eq!((is.relative_wb(), is.fitted_look()), (was.relative_wb(), was.fitted_look()), "{format}");
            assert_eq!(is.camera_defaults(), was.camera_defaults(), "{format}: the lens switch of a CR3 too");
        }
        // any other DNG is a DNG, and only a DNG stands for the raw it was made of
        for p in [raw("DNG", None), raw("DNG", Some("")), raw("DNG", Some("DNG"))] {
            assert!(!p.relative_wb() && !p.fitted_look() && p.camera_format() == "DNG");
        }
        assert_eq!(raw("JXL", Some("JPEG")).camera_format(), "JXL");
    }

    #[test]
    fn supported_raws_use_relative_white_balance() {
        for (name, format, relative) in [
            ("a.arw", "ARW", true),
            ("a.sr2", "sR2", true),
            ("a.nef", "NEF", true),
            ("a.nrw", "nrw", true),
            ("a.rw2", "RW2", true),
            ("a.rwl", "RWL", true),
            ("a.raw", "RAW", true),
            ("a.raf", "rAf", true),
            ("a.cr3", "cr3", true),
            ("a.srw", "SRW", true),
            ("a.cr2", "CR2", true),
            ("a.pef", "pef", true),
            ("a.orf", "ORF", true),
            ("a.ori", "ORI", true),
            ("a.erf", "ERF", true),
            ("a.mrw", "MRW", true),
            ("a.dng", "DNG", false),
        ] {
            let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, name, format, 10, 10, "2026-10-01T00:00:00");
            p.kind = MediaKind::Raw;
            p.meta.camera = "Acme X-1".into();
            p.as_shot_wb = Some((5200.0, 4.0));
            assert_eq!(p.relative_wb(), relative, "{format}");
            assert_eq!(p.fitted_look(), relative, "{format}");
            let wb = p.camera_defaults().wb;
            assert_eq!((wb.temp, wb.tint), if relative { (6500.0, 0.0) } else { (5200.0, 4.0) }, "{format}");
            assert_eq!(wb.scale, if relative { WbScale::Legacy } else { WbScale::Kelvin }, "{format}");
            p.develop = Arc::new(DevelopSettings::for_raw(5200.0, 4.0));
            assert!(!p.is_edited(), "{format}: old As Shot values are not an edit");
            let mut custom = (*p.develop).clone();
            custom.wb.mode = WbMode::Custom;
            p.develop = Arc::new(custom);
            assert!(p.is_edited(), "{format}: Custom WB is still an edit");
            // shown from the embedded preview: a rendered image, not a relative-WB raw
            p.preview_only = Some("unsupported".into());
            assert!(!p.relative_wb() && !p.fitted_look());
        }
    }

    /// HB-284: a camera joined as the catalog keeps it splits back into the Exif make and model the camera wrote.
    #[test]
    fn camera_splits_into_the_make_and_model_it_was_joined_from() {
        for (make, model) in [
            ("Canon", "Canon EOS R6"),
            ("Canon", "Canon EOS 5D Mark III"),
            ("NIKON CORPORATION", "NIKON D850"),
            ("NIKON CORPORATION", "NIKON Z 6_2"),
            ("SONY", "ILCE-7M3"),
            ("Apple", "iPhone 15 Pro"),
            ("FUJIFILM", "X-T4"),
            ("PENTAX Corporation", "PENTAX K-1"),
            ("Leica Camera AG", "LEICA Q2"),
            ("OLYMPUS IMAGING CORP.", "E-M5"),
            ("OM Digital Solutions", "OM-3"),
            ("OLYMPUS OPTICAL CO.,LTD", "E-10"),
            ("DJI", "FC3582"),
        ] {
            assert_eq!(camera_make_model(&format!("{make} {model}")), (make, model), "{make} / {model}");
        }
        // a file with a model but no make, and one with neither
        assert_eq!(camera_make_model("D850"), ("", "D850"));
        assert_eq!(camera_make_model(""), ("", ""));
        assert_eq!(camera_make_model("  "), ("", ""));
        // spaces inside the model stay as they were
        assert_eq!(camera_make_model(" Canon  Canon EOS  R6 "), ("Canon", "Canon EOS  R6"));
    }

    /// HB-368: every make the core's raw readers know, as their cameras write it, splits back to that make, and so does every
    /// make of several words in [`LONG_MAKES`] under a model that doesn't repeat it.
    #[test]
    fn every_make_the_readers_know_splits_back_to_itself() {
        for (make, model) in [
            ("Canon", "Canon EOS R5"),
            ("NIKON CORPORATION", "NIKON Z 8"),
            ("NIKON", "COOLPIX P1000"),
            ("SONY", "ILCE-1"),
            ("Hasselblad", "X2D 100C"),
            ("PENTAX Corporation", "PENTAX K-3"),
            ("PENTAX", "K10D"),
            ("RICOH IMAGING COMPANY, LTD.", "PENTAX K-1 Mark II"),
            ("RICOH IMAGING COMPANY, LTD.", "RICOH GR III"),
            ("SAMSUNG", "NX1"),
            ("SAMSUNG TECHWIN", "Pro 815"),
            ("SEIKO EPSON CORP.", "R-D1"),
            ("Eastman Kodak Company", "DCS Pro 14N"),
            ("KODAK", "DCS760C"),
            ("Mamiya-OP Co.,Ltd.", "MAMIYA ZD"),
            ("Leica Camera AG", "LEICA M11"),
            ("Leica Camera AG", "M8 Digital Camera"),
            ("FUJIFILM", "GFX100S"),
            ("FUJI PHOTO FILM CO., LTD.", "FinePixS2Pro"),
            ("OLYMPUS CORPORATION", "E-M1MarkII"),
            ("OM Digital Solutions", "OM-1"),
            ("Minolta Co., Ltd.", "DiMAGE A2"),
            ("MINOLTA CO.,LTD", "DiMAGE 7Hi"),
            ("KONICA MINOLTA", "DYNAX 7D"),
            ("Panasonic", "DC-S5M2"),
            ("SIGMA", "fp L"),
            ("Phase One", "IQ4 150MP"),
            ("Phase One A/S", "P45+"),
            ("Konica Minolta Camera, Inc.", "DiMAGE A2"),
            ("SAMSUNG TECHWIN Co.", "Pro 815"),
            ("LEICA CAMERA AG", "D-Lux 7"),
            ("Arashi Vision", "Insta360 X5"),
            ("CASIO COMPUTER CO.,LTD.", "EX-F1"),
            ("DJI", "FC3582"),
            ("Google", "Pixel 8 Pro"),
        ] {
            assert_eq!(camera_make_model(&format!("{make} {model}")), (make, model), "{make} / {model}");
        }
        for (make, _) in LONG_MAKES {
            assert_eq!(camera_make_model(&format!("{make} X1")), (*make, "X1"), "{make}");
            // in other cases too, as the make was written
            assert_eq!(camera_make_model(&format!("{} X1", make.to_lowercase())).1, "X1", "{make}");
        }
    }

    /// HB-366: the name shown for a camera says its brand once.
    #[test]
    fn a_camera_is_shown_with_its_brand_once() {
        for (camera, name) in [
            ("Canon Canon EOS R6", "Canon EOS R6"),
            ("NIKON CORPORATION NIKON D850", "NIKON D850"),
            ("PENTAX Corporation PENTAX K-1", "PENTAX K-1"),
            ("SONY ILCE-7M3", "SONY ILCE-7M3"),
            ("Apple iPhone 15 Pro", "Apple iPhone 15 Pro"),
            ("FUJIFILM X-T4", "FUJIFILM X-T4"),
            ("OLYMPUS IMAGING CORP. E-M5", "OLYMPUS E-M5"),
            ("OM Digital Solutions OM-3", "OM-3"),
            ("Eastman Kodak Company DCS Pro 14N", "Kodak DCS Pro 14N"),
            ("Arashi Vision Insta360 X5", "Insta360 X5"),
            ("Leica Camera AG LEICA Q2", "LEICA Q2"),
            ("Canon CanonX", "Canon CanonX"),
            // a model without a make, a make alone, nothing
            ("D850", "D850"),
            ("iPhone 15 Pro", "iPhone 15 Pro"),
            ("", ""),
            ("  ", ""),
        ] {
            assert_eq!(camera_name(camera), name, "{camera:?}");
        }
    }

    /// A raw without matrices in the file edits in Kelvin when its camera's matrices are measured (issue #730):
    /// the decision reads the catalog's camera string, and the photo's defaults say which scale they are on.
    #[test]
    fn raws_of_cameras_with_measured_matrices_use_kelvin_white_balance() {
        for (camera, format, relative) in [
            ("SONY ILCE-7M3", "ARW", false),
            ("SONY ILCE-7RM4A", "ARW", false),
            ("NIKON CORPORATION NIKON D850", "NEF", false),
            ("Canon Canon EOS 5D Mark III", "CR2", false),
            ("Canon Canon EOS R6m2", "CR3", false),
            ("Canon Canon EOS R6 Mark II", "CR3", false),
            ("Canon Canon EOS R7", "CR3", false),
            ("Canon Canon EOS 20D", "CR2", true),
            ("Panasonic DMC-GX85", "RW2", false),
            ("LEICA CAMERA AG D-LUX 7", "RWL", false),
            ("RICOH PENTAX K-3 Mark III", "PEF", false),
            ("SONY DSC-R1", "SR2", true),
            ("FUJIFILM X-T4", "RAF", false),
            ("ILCE-7M3", "ARW", false),
            ("SONY ILCE-7M2", "ARW", false),
            ("SONY ILCA-99M2", "ARW", false),
            ("SONY SLT-A33", "ARW", false),
            ("SONY ILCE-1", "ARW", false),
            ("", "ARW", true),
            ("SONY ILCE-7M3", "DNG", false),
            ("NIKON CORPORATION NIKON Z5_2", "NEF", false),
        ] {
            let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.raw", format, 10, 10, "2026-10-01T00:00:00");
            p.kind = MediaKind::Raw;
            p.meta.camera = camera.into();
            p.as_shot_wb = Some((4986.0, -2.0));
            assert_eq!(p.relative_wb(), relative, "{camera} {format}");
            assert_eq!(relative_wb_camera(format, camera), relative, "{camera} {format}");
            assert_eq!(p.fitted_look(), ["ARW", "SR2", "NEF", "CR2", "CR3", "RAF", "RW2", "RWL", "PEF"].contains(&format), "{camera} {format}");
            let wb = p.camera_defaults().wb;
            assert_eq!((wb.temp, wb.tint), if relative { (6500.0, 0.0) } else { (4986.0, -2.0) }, "{camera} {format}");
            assert_eq!(wb.scale, if relative { WbScale::Legacy } else { WbScale::Kelvin }, "{camera} {format}");
            // a photo from an older catalog: stored As Shot on the relative scale, still not an edit
            p.develop = Arc::new(DevelopSettings::for_raw(6500.0, 0.0));
            assert!(!p.is_edited(), "{camera} {format}: old As Shot values are not an edit");
            // its as-shot white not yet read through the matrices (6500 / 0 from the old import): defaults still As Shot
            p.as_shot_wb = Some((6500.0, 0.0));
            assert_eq!(p.camera_defaults().wb.mode, WbMode::AsShot);
            assert!(!p.is_edited());
        }
    }

    /// Olympus and OM System bodies whose files carry the camera's white-balance presets edit in Kelvin
    /// (`lightcraft_raw::kelvin_presets`); the older ones without a table stay on the relative scale. A raw shown from its
    /// JPEG is a rendered image whatever the camera.
    #[test]
    fn olympus_bodies_with_a_preset_table_use_kelvin_white_balance() {
        for (camera, format, relative) in [
            ("OLYMPUS CORPORATION E-1", "ORF", false),
            ("OLYMPUS IMAGING CORP. E-500", "ORF", false),
            ("OLYMPUS IMAGING CORP. XZ-2", "ORF", false),
            ("OLYMPUS IMAGING CORP. E-M5MarkII", "orf", false),
            ("OLYMPUS CORPORATION PEN-F", "ORF", false),
            ("OM Digital Solutions OM-3", "ORI", false),
            ("OLYMPUS OPTICAL CO.,LTD E-10", "ORF", true),
            ("OLYMPUS OPTICAL CO.,LTD E-20,E-20N,E-20P", "ORF", true),
            ("OLYMPUS IMAGING CORP. SP550UZ", "ORF", true),
            ("OLYMPUS IMAGING CORP. C5060WZ", "ORF", true),
            ("", "ORF", true),
        ] {
            let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "a.orf", format, 10, 10, "2026-10-01T00:00:00");
            p.kind = MediaKind::Raw;
            p.meta.camera = camera.into();
            p.as_shot_wb = Some((5300.0, 0.0));
            assert_eq!(p.relative_wb(), relative, "{camera}");
            assert_eq!(relative_wb_camera(format, camera), relative, "{camera}");
            let wb = p.camera_defaults().wb;
            assert_eq!((wb.temp, wb.tint), if relative { (6500.0, 0.0) } else { (5300.0, 0.0) }, "{camera}");
            assert_eq!(wb.scale, if relative { WbScale::Legacy } else { WbScale::Kelvin }, "{camera}");
            // a photo from before the Kelvin scale: stored As Shot on the relative scale, still not an edit
            p.develop = Arc::new(DevelopSettings::for_raw(6500.0, 0.0));
            assert!(!p.is_edited(), "{camera}: old As Shot values are not an edit");
            p.as_shot_wb = Some((6500.0, 0.0));
            assert_eq!(p.camera_defaults().wb.mode, WbMode::AsShot, "{camera}");
            assert!(!p.is_edited(), "{camera}");
            p.preview_only = Some("Olympus compressed ORF".into());
            assert!(!p.relative_wb(), "{camera}: shown from its JPEG");
        }
    }

    /// A raw whose camera is edited in Kelvin but whose as-shot white hasn't been read from its file yet (one imported
    /// before its camera was known) still starts from a raw's defaults: sharpening, colour noise reduction and Remove
    /// Hot Pixels, as import gave it. A raw shown from its embedded preview and a rendered photo don't.
    #[test]
    fn a_raw_whose_as_shot_white_is_not_read_yet_keeps_a_raws_defaults() {
        let mut p = Photo::new(PhotoId(1), Source::Demo { scene: 0 }, "IMG_1370.CR3", "CR3", 10, 10, "2026-10-01T00:00:00");
        p.kind = MediaKind::Raw;
        p.meta.camera = "Canon Canon EOS R8".into();
        assert!(!p.relative_wb(), "the R8 is edited in Kelvin");
        assert_eq!(p.as_shot_wb, None);
        let raw = DevelopSettings::for_raw(6500.0, 0.0);
        let d = p.camera_defaults();
        assert_eq!(d.detail, raw.detail, "a raw's sharpening, noise reduction and Remove Hot Pixels");
        assert_eq!((d.wb.mode, d.wb.scale), (WbMode::AsShot, WbScale::Kelvin));
        // imported while the camera was not known yet, on the relative scale: not an edit
        p.develop = Arc::new(raw);
        assert!(!p.is_edited());
        // a raw shown from its embedded preview develops nothing from raw data: no raw defaults
        p.preview_only = Some("not decodable yet".into());
        assert_eq!(p.camera_defaults(), DevelopSettings::default());
        // nor does a rendered photo
        let jpeg = Photo::new(PhotoId(2), Source::Demo { scene: 0 }, "a.jpg", "JPEG", 10, 10, "2026-10-01T00:00:00");
        assert_eq!(jpeg.camera_defaults(), DevelopSettings::default());
    }
}

#[cfg(test)]
mod shutter_tests {
    use super::*;

    #[test]
    fn shutter_seconds_prefers_the_exact_time_while_the_text_still_shows_it() {
        let mut m = Meta { shutter: "0.3571".into(), ..Default::default() };
        m.edit_details(|d| d.exposure_time = Some(1.0 / 2.8));
        assert_eq!(m.shutter_seconds(), Some(1.0 / 2.8));
        m.shutter = "1/3".into();
        m.edit_details(|d| d.exposure_time = Some(1.0 / 3.0));
        assert_eq!(m.shutter_seconds(), Some(1.0 / 3.0));
        // the text no longer matches the stored time (edited elsewhere): the text wins
        m.shutter = "1/250".into();
        assert_eq!(m.shutter_seconds(), Some(1.0 / 250.0));
        // an older catalog without the exact time
        m.edit_details(|d| d.exposure_time = None);
        m.shutter = "2.5".into();
        assert_eq!(m.shutter_seconds(), Some(2.5));
        // the exact time stays out of the JSON when unknown, and round-trips when known
        assert!(!serde_json::to_string(&m).unwrap().contains("exposure_time"));
        m.edit_details(|d| d.exposure_time = Some(2.5));
        let back: Meta = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back.details().exposure_time, Some(2.5));
    }

    #[test]
    fn a_fraction_needs_a_positive_numerator_and_denominator() {
        for s in ["-1/-250", "1/-250", "-1/250", "0/250"] {
            assert_eq!(parse_shutter_seconds(s), None, "{s}");
        }
        assert_eq!(parse_shutter_seconds("1/250"), Some(0.004));
    }
}

#[cfg(test)]
mod camera_name_tests {
    use super::*;

    fn name(make: &str, camera: &str) -> Option<String> {
        let mut meta = Meta { camera: camera.into(), ..Default::default() };
        meta.edit_details(|d| d.make = make.into());
        meta.camera_name()
    }

    #[test]
    fn a_cameras_name_is_its_maker_once_without_company_words_then_its_model_as_written() {
        for (make, camera) in [
            ("OLYMPUS IMAGING CORP.", "OLYMPUS IMAGING CORP. E-M5MarkII"),
            ("NIKON CORPORATION", "NIKON CORPORATION NIKON Z 8"),
            ("RICOH IMAGING COMPANY, LTD.", "RICOH IMAGING COMPANY, LTD. PENTAX K-1"),
            ("LEICA CAMERA AG", "LEICA CAMERA AG LEICA Q3"),
            ("Canon", "Canon Canon EOS R5"),
        ] {
            // the maker known, and a photo added before it was kept (its first word taken for the maker)
            for make in [make, ""] {
                let shown = name(make, camera).unwrap_or_else(|| panic!("{camera}: no name"));
                let (maker, model) = shown.split_once(' ').unwrap_or_else(|| panic!("{shown}: no model"));
                assert!(camera.ends_with(model), "{shown}: the model as {camera:?} writes it");
                assert!(!model.to_lowercase().contains(&maker.to_lowercase()), "{shown}: the maker said once");
                assert!(camera.to_lowercase().starts_with(&maker.to_lowercase()), "{shown}");
            }
        }
        // a maker in capitals is written as a name, an initialism or a name in mixed case as it is
        assert!(name("SONY", "SONY ILCE-7M4").is_some_and(|n| n.starts_with("Sony ")));
        assert!(name("DJI", "DJI FC3582").is_some_and(|n| n.starts_with("DJI ")));
        assert_eq!(name("", "Apple iPhone 15 Pro").as_deref(), Some("Apple iPhone 15 Pro"));
        // a maker of several words, and a model with no maker before it, as written
        assert_eq!(name("OM Digital Solutions", "OM Digital Solutions OM-1").as_deref(), Some("OM Digital Solutions OM-1"));
        assert_eq!(name("", "ILCE-7M4").as_deref(), Some("ILCE-7M4"));
        assert_eq!(name("", " "), None, "no camera");
        // a maker whose company words follow its name ("COMPUTER CO.,LTD."), known or taken from the first word
        for make in ["CASIO COMPUTER CO.,LTD.", ""] {
            assert_eq!(name(make, "CASIO COMPUTER CO.,LTD. EX-Z1050").as_deref(), Some("Casio EX-Z1050"), "make {make:?}");
        }
        // with the maker known, a company word that starts the model is the model's
        assert_eq!(name("ACME", "ACME Computer 1000").as_deref(), Some("Acme Computer 1000"));
        // but the maker said again in full, company words and all, is dropped
        let repeated = "NIKON CORPORATION NIKON CORPORATION Z 8";
        assert_eq!(name("NIKON CORPORATION", repeated).as_deref(), Some("Nikon Z 8"));
        // a model word that is only some word of the maker, or a company word the make never had, is the model's
        let om = "OM Digital Solutions Digital 1000";
        assert_eq!(name("OM Digital Solutions", om).as_deref(), Some("OM Digital Solutions Digital 1000"));
        assert_eq!(name("ACME", "ACME ACME Computer 1000").as_deref(), Some("Acme Computer 1000"));
        assert_eq!(name("ACME COMPUTER", "ACME COMPUTER Computer 1000").as_deref(), Some("Acme Computer 1000"));
        // with the maker taken from the first word, a company word with no legal form after it is the model's, and
        // the first word ends at any space
        assert_eq!(name("", "ACME Computer 1000").as_deref(), Some("Acme Computer 1000"));
        assert_eq!(name("", "CANON\tALPHA R5").as_deref(), Some("Canon ALPHA R5"));
        // the end of the maker said again is dropped ("EASTMAN KODAK" then "KODAK")
        let kodak = "EASTMAN KODAK COMPANY KODAK EASYSHARE C875 ZOOM DIGITAL CAMERA";
        let shown = name("EASTMAN KODAK COMPANY", kodak);
        assert_eq!(shown.as_deref(), Some("Eastman Kodak EASYSHARE C875 ZOOM DIGITAL CAMERA"));
        // the make said again with a company word inside it is dropped whole
        let systems = "ACME CAMERA SYSTEMS ACME CAMERA SYSTEMS 1000";
        assert_eq!(name("ACME CAMERA SYSTEMS", systems).as_deref(), Some("Acme Systems 1000"));
    }
}
