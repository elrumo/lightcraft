use super::{Deserialize, Photo, Serialize, Session};

/// The develop settings a photo gets on import: raws start from their as-shot white balance with
/// default sharpening and the colour noise reduction the user chose ([`ImportDefaults::color_noise_reduction`]),
/// and file-embedded lens corrections on (as the camera intended); a user default preset
/// ([`ImportDefaults`]) goes on top.
pub fn import_defaults(p: &Photo) -> lightcraft_develop::DevelopSettings {
    p.import_defaults()
}

/// Does the photo still look as the camera rendered it (its embedded camera preview is then a
/// fair stand-in)? Not when a default preset or the camera's recorded detail
/// ([`ImportDefaults::camera_detail`]) changed it on import. As Shot counts as As Shot
/// whatever numbers it stores ([`Photo::develop_matches`]), as for [`Photo::is_edited`]. Remove Hot Pixels doesn't
/// count: raws imported since the box exists start with it on, older ones with it off (#4255), and the camera's JPEG
/// is the picture as imported either way.
pub fn has_import_look(p: &Photo) -> bool {
    // the colour noise reduction a raw was imported with ([`ImportDefaults::color_noise_reduction`]) smooths chroma noise
    // only, which the camera's own preview doesn't show either way; moving it afterwards is an edit
    let mut camera = p.camera_defaults();
    camera.detail.nr_color = p.import_defaults().detail.nr_color;
    camera.detail.nr_outliers = p.develop.detail.nr_outliers;
    p.develop_matches(camera)
}

/// The colour noise reduction (0–100) a raw developed from its sensor data is imported with when Settings → Import
/// doesn't say otherwise. (The camera defaults give a raw 25, Lightroom's; this is what [`ImportDefaults`] starts at.)
pub const DEFAULT_COLOR_NOISE_REDUCTION: f64 = 100.0;

/// User defaults applied on import (Settings → Import; saved in the library's `prefs.json`).
/// Presets are referenced by id; a preset that no longer exists is ignored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImportDefaults {
    /// Preset applied to raw files (`None` = the LightCraft default).
    pub raw_preset: Option<String>,
    /// Use a camera's own default (below) when the photo's camera has one.
    pub per_camera: bool,
    /// Start a raw from the sharpening, noise reduction, clarity and texture its camera recorded in the file
    /// (`crd:` XMP, [`crate::camera_detail`]), under the default preset; raws that record none keep the LightCraft
    /// default. Off by default, as Lightroom's Raw Defaults are Adobe Default until set to Camera Settings.
    pub camera_detail: bool,
    /// Per-camera raw defaults, keyed by the camera's make + model as shown in Info
    /// (`"Canon EOS R5"`).
    pub cameras: Vec<CameraDefault>,
    /// Preset applied to non-raw images (JPEG, PNG, TIFF, HEIC…; `None` = none).
    pub other_preset: Option<String>,
    /// Copyright notice given to imported photos that don't carry one (empty = none).
    pub copyright: String,
    /// Creator given to imported photos that don't name one (empty = none).
    pub creator: String,
    /// Metadata preset applied to every imported photo (`metadata.*`; `None` = none).
    pub metadata_preset: Option<String>,
    /// Auto import: a watched folder whose new photos are added as they arrive (`None` = off),
    /// copied into the library's Originals instead of added in place when `auto_copy`, and an
    /// album they go to.
    pub auto_folder: Option<String>,
    pub auto_copy: bool,
    /// The same preset or folder template as manual import. Older libraries file by day.
    pub auto_organize: Option<String>,
    pub auto_missing_date: super::MissingDate,
    pub auto_album: Option<String>,
    /// Auto import also looks in the watched folder's subfolders (off: its top level only).
    pub auto_subfolders: bool,
    /// Folder and file names scanning and importing skip, wherever they are below the folder
    /// chosen ([`is_ignored`]): `*.fcpbundle`, `Proxy Media`.
    pub ignore: Vec<String>,
    /// Open the import review when a camera or memory card is connected.
    pub show_on_card: bool,
    /// Colour noise reduction (0–100) a raw developed from its sensor data starts with, under the raw preset (a preset
    /// that sets Detail wins). It is part of the photo's import look, so it isn't an edit and Reset returns to it;
    /// photos already in the library keep what they have. Read through [`ImportDefaults::color_noise_reduction`].
    pub color_noise_reduction: f64,
}

impl Default for ImportDefaults {
    fn default() -> Self {
        // (every field named, so a new one can't be forgotten here)
        ImportDefaults {
            raw_preset: None,
            per_camera: false,
            camera_detail: false,
            cameras: Vec::new(),
            other_preset: None,
            copyright: String::new(),
            creator: String::new(),
            metadata_preset: None,
            auto_folder: None,
            auto_copy: false,
            auto_organize: None,
            auto_missing_date: super::MissingDate::default(),
            auto_album: None,
            auto_subfolders: false,
            ignore: Vec::new(),
            show_on_card: false,
            color_noise_reduction: DEFAULT_COLOR_NOISE_REDUCTION,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CameraDefault {
    /// Make + model (`Meta::camera`).
    pub camera: String,
    /// Preset id; `None` = the LightCraft default for this camera.
    pub preset: Option<String>,
}

impl ImportDefaults {
    /// [`ImportDefaults::color_noise_reduction`] as a develop slider takes it: a value from a hand-edited or synced
    /// `prefs.json` that is out of range, or not a number, is brought back (not a number: the default).
    pub fn color_noise_reduction(&self) -> f64 {
        if self.color_noise_reduction.is_finite() { self.color_noise_reduction.clamp(0.0, 100.0) } else { DEFAULT_COLOR_NOISE_REDUCTION }
    }

    /// The preset id that applies to a photo of this kind and camera, if any.
    pub fn preset_for(&self, raw: bool, camera: &str) -> Option<&str> {
        if !raw {
            return self.other_preset.as_deref();
        }
        if self.per_camera
            && let Some(c) = self.cameras.iter().find(|c| !camera.is_empty() && c.camera.eq_ignore_ascii_case(camera))
        {
            return c.preset.as_deref();
        }
        self.raw_preset.as_deref()
    }
}

/// Whether a photo that comes with `sidecar` may keep the whole sensor of a raw its camera crops
/// ([`crate::media::ProbeInfo::camera_crop`]). Settings made elsewhere (Lightroom's, in a sidecar) are relative to the
/// camera's frame, which is the picture Lightroom shows: a photo that comes with any keeps that frame, as every photo
/// imported before has it.
pub(super) fn keeps_whole_sensor(sidecar: &Option<crate::sidecar::SidecarData>) -> bool {
    sidecar.as_ref().is_none_or(|sc| sc.develop.is_none() && sc.upright.is_none())
}

/// Give a photo the crop its file asks for ([`crate::media::ProbeInfo::default_crop`]) as part of its import look: the
/// photo isn't edited by it, Reset returns to it, and the crop tool can widen it to the whole picture the camera
/// recorded. Call it after [`apply_import_defaults`] (or whatever else sets the photo's starting settings).
pub fn apply_default_crop(p: &mut Photo, crop: Option<[f64; 4]>) {
    let Some([x0, y0, x1, y1]) = crop.filter(|c| c.iter().all(|v| v.is_finite()) && c[0] < c[2] && c[1] < c[3]) else { return };
    let mut d = (*p.develop).clone();
    d.crop.geometry.rect = lightcraft_geom::Rect::new(x0, y0, x1, y1);
    let look = std::sync::Arc::new(d);
    p.develop = look.clone();
    p.import_look = Some(look);
}

/// Give a video clip the log profile its file names ([`crate::media::ProbeInfo::log`]) as part of its import look: it opens with the
/// light and colours its camera recorded instead of flat and grey, isn't edited by it, and Reset returns to it. A profile its settings
/// already have (a sidecar's) stays. Call it after [`apply_import_defaults`] (or whatever else sets its starting settings).
pub fn apply_default_log(p: &mut Photo, log: Option<lightcraft_color::log::LogProfile>) {
    let Some(log) = log.filter(|_| p.kind == lightcraft_catalog::MediaKind::Video) else { return };
    if p.develop.video.is_some_and(|v| v.log.is_some()) {
        return;
    }
    let with = |d: &lightcraft_develop::DevelopSettings| {
        let mut d = d.clone();
        d.video = Some(lightcraft_develop::VideoEdit { log: Some(log), ..d.video.unwrap_or_default() });
        std::sync::Arc::new(d)
    };
    let look = with(&p.import_defaults());
    p.develop = with(&p.develop);
    p.import_look = Some(look);
}

/// What a photo's settings start from, before any default preset: the camera defaults, and for a raw developed from its
/// sensor data (not shown from its embedded JPEG) the colour noise reduction `d` asks for ([`ImportDefaults::color_noise_reduction`]).
fn starting_look(p: &Photo, d: &ImportDefaults) -> lightcraft_develop::DevelopSettings {
    let mut base = p.camera_defaults();
    if p.develops_raw() {
        base.detail.nr_color = d.color_noise_reduction();
    }
    base
}

/// Give a photo that comes in without a session (the sync server's folder scan and a visitor's upload) the look a desktop
/// import with the default settings gives it: [`starting_look`], remembered as its import look when it differs from the
/// camera's defaults, so the same file looks the same whichever way it came in. No default preset: those are a person's, in
/// Settings → Import. Call it before [`apply_default_crop`].
pub fn apply_plain_look(p: &mut Photo) {
    let camera = p.camera_defaults();
    let look = std::sync::Arc::new(starting_look(p, &ImportDefaults::default()));
    p.develop = look.clone();
    p.import_look = (*look != camera).then_some(look);
}

/// Give a freshly imported photo its default settings: the camera defaults, then the matching
/// default preset ([`ImportDefaults::preset_for`]), remembered as the photo's import look. Returns whether the photo
/// kept its own profile because the preset's is made for another camera ([`crate::presets::apply_preset_to_photo`]),
/// for the import's `keptOwnProfile`.
pub fn apply_import_defaults(s: &Session, p: &mut Photo) -> bool {
    apply_import_defaults_with(s, p, None)
}

/// [`apply_import_defaults`] for a photo whose file recorded `camera` detail ([`crate::media::ProbeInfo::camera_detail`]):
/// its import look starts from it when [`ImportDefaults::camera_detail`] is on.
pub(crate) fn apply_import_defaults_with(s: &Session, p: &mut Photo, camera: Option<&lightcraft_develop::CameraDetail>) -> bool {
    // metadata defaults fill gaps only: the file's own copyright / creator win
    let d = &s.import_defaults;
    if p.meta.copyright.trim().is_empty() && !d.copyright.trim().is_empty() {
        p.meta.copyright = d.copyright.trim().to_string();
    }
    if p.meta.creator.trim().is_empty() && !d.creator.trim().is_empty() {
        p.meta.creator = d.creator.trim().to_string();
    }
    if let Some(mp) = d.metadata_preset.as_ref().and_then(|n| s.metadata_presets.iter().find(|m| m.name.eq_ignore_ascii_case(n))) {
        crate::cmd::metadata::apply_to(&mut p.meta, &mp.fields);
    }
    apply_default_look(&s.import_defaults, &s.presets, &s.lut_profiles, camera, p)
}

/// The develop part of [`apply_import_defaults`]: what the photo starts from ([`starting_look`]), then the matching
/// default preset, remembered as the photo's import look. The photo's metadata is left as it is. Returns whether the
/// photo kept its own profile because the preset's is made for another camera, as [`apply_import_defaults`] does.
pub fn apply_import_look(s: &Session, p: &mut Photo) -> bool {
    apply_default_look(&s.import_defaults, &s.presets, &s.lut_profiles, None, p)
}

/// [`apply_import_look`] from the defaults, presets and imported profiles as they were when an import started (an
/// import's worker predicts the settings a photo will end with from them), for a photo whose file recorded `camera`
/// detail. That detail is part of the import look, under the default preset: Reset and Before return to it, and the
/// photo counts as unedited.
pub(crate) fn apply_default_look(
    defaults: &ImportDefaults,
    presets: &[lightcraft_develop::Preset],
    luts: &[crate::cmd::lut_profiles::LutProfile],
    camera: Option<&lightcraft_develop::CameraDetail>,
    p: &mut Photo,
) -> bool {
    let camera_defaults = p.camera_defaults();
    let mut start = starting_look(p, defaults);
    if let Some(c) = camera.filter(|_| defaults.camera_detail && p.develops_raw()) {
        c.apply_to(&mut start);
    }
    // a raw shown from its embedded JPEG gets the rendered-file default, not the raw one
    let preset = default_preset_in(defaults, presets, &p.meta.camera, p.develops_raw());
    let (look, kept) = match preset {
        // a preset carries no Upright correction (an old one may still hold one: not this photo's); its white balance
        // is prepared for this photo ([`crate::presets::apply_preset_to_photo`])
        Some(pr) => {
            let fits = |id: &str| crate::presets::profile_fits(luts, id, crate::presets::photo_camera(&p.meta));
            let (mut after, kept) = crate::presets::apply_preset_to_photo(pr, &start, None, 1.0, &crate::media::source_info(p), &fits);
            crate::upright_transfer::settle(p, &start, &mut after, &pr.settings, None);
            (after, kept)
        }
        None => (start, false),
    };
    let look = std::sync::Arc::new(look);
    p.develop = look.clone();
    // remembered only when it differs from what the camera gives: a photo with no user default has none
    p.import_look = (*look != camera_defaults).then_some(look);
    kept
}

/// The default preset a photo of `camera` gets ([`ImportDefaults::preset_for`]), when the library still has it.
pub(crate) fn default_preset_of<'a>(s: &'a Session, camera: &str, raw: bool) -> Option<&'a lightcraft_develop::Preset> {
    default_preset_in(&s.import_defaults, &s.presets, camera, raw)
}

/// [`default_preset_of`] among `presets`.
fn default_preset_in<'a>(
    defaults: &ImportDefaults,
    presets: &'a [lightcraft_develop::Preset],
    camera: &str,
    raw: bool,
) -> Option<&'a lightcraft_develop::Preset> {
    defaults.preset_for(raw, camera).and_then(|id| presets.iter().find(|x| x.id == id))
}

/// Whether any default preset of `d` names the Auto white balance mode: an import may then end with a photo on the
/// numbers of the photo the preset was saved from, which its own pixels replace.
pub(crate) fn defaults_bring_auto_wb(d: &ImportDefaults, presets: &[lightcraft_develop::Preset]) -> bool {
    let ids = [d.raw_preset.as_deref(), d.other_preset.as_deref()].into_iter().chain(d.cameras.iter().map(|c| c.preset.as_deref())).flatten();
    ids.filter_map(|id| presets.iter().find(|p| p.id == id)).any(crate::presets::preset_brings_auto_wb)
}
