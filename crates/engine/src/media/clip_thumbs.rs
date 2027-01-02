//! Edited clips' thumbnails drawn by a frontend's own video renderer (HB-769).
//!
//! A native frontend plays a clip with its edits drawn by its own renderer (LightBites: the Apple renderer, through Core
//! Image), whose white balance and contrast on a video frame are not this engine's: the grid, the filmstrip and the albums
//! showed an edited clip darker and cooler than it played. With a drawer set ([`set_host_clip_drawer`]) an edited clip's
//! thumbnail is that renderer's picture of the frame: this engine still picks and decodes the frame (the clip's poster, or
//! the cover it was given), keys and caches the thumbnail and shows its stand-ins; only the development is the frontend's.
//! Where it draws none (an edit it lacks, a frame it can't take), this engine's render is the thumbnail, as before.

use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use lightcraft_develop::DevelopSettings;
use lightcraft_develop::controls::{self, WbShown};
use lightcraft_raster::{Rgb32f, Rgba8};

use super::render::{RenderJob, RenderResult};
use super::{Histogram, Rendered};

/// What a frontend is asked to draw.
pub struct ClipThumbAsk<'a> {
    /// The clip's file (it may not be on this device: a synced clip shows its preview).
    pub original: Option<&'a str>,
    /// The frame: linear Rec. 2020, upright, uncropped, as this engine develops it: the picture as shown, or for a clip with a log profile
    /// (`develop.video.log`) the light of the scene, highlights above 1.
    pub picture: &'a Rgb32f,
    /// Where it is in the clip, in seconds of presentation time (`None`: not known, the frame of a clip whose original is
    /// not here, from its preview).
    pub time: Option<f64>,
    /// The clip's settings, as `develop.get` gives them.
    pub develop: serde_json::Value,
    /// Its sliders, as `develop.controls` lists them for it.
    pub controls: serde_json::Value,
    /// The thumbnail's long edge, at most.
    pub edge: usize,
}

/// A frontend's picture of an edited clip's thumbnail: 8-bit sRGB, the crop applied, at most [`ClipThumbAsk::edge`] on its
/// long side (a larger one is shrunk).
pub type ClipThumbDrawer = dyn Fn(&ClipThumbAsk<'_>) -> Result<Rgba8, String> + Send + Sync;

fn slot() -> &'static RwLock<Option<Arc<ClipThumbDrawer>>> {
    static SLOT: OnceLock<RwLock<Option<Arc<ClipThumbDrawer>>>> = OnceLock::new();
    SLOT.get_or_init(Default::default)
}

/// Have a frontend draw edited clips' thumbnails from now on (`None`: this engine's renders). Set it before the first thumbnail
/// is asked for: a thumbnail already in the cache stays what it is until the clip's edit changes.
pub fn set_host_clip_drawer(drawer: Option<Arc<ClipThumbDrawer>>) {
    *slot().write().unwrap_or_else(PoisonError::into_inner) = drawer;
}

fn drawer() -> Option<Arc<ClipThumbDrawer>> {
    slot().read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// What an edited clip's thumbnail key and render key add: the thumbnails this engine drew of edited clips before a frontend
/// could draw them are not shown again. (Not whether a drawer is set: a key that changed with it would change under a frontend
/// that sets it after the first thumbnail, and under other users of this process.)
pub(crate) const EDITED_CLIP_SALT: u64 = 0x5be1_7c3d_9a40_e2f1;

/// A clip's sliders as `develop.controls` lists them: white balance on the relative scale, as for every rendered picture.
pub(crate) fn clip_controls(settings: &DevelopSettings) -> serde_json::Value {
    serde_json::Value::Array(controls::listed(settings, None, WbShown { relative: true, ..WbShown::default() }))
}

impl RenderJob {
    /// This job's thumbnail drawn by the frontend, when it is an edited clip's, a drawer is set and it gives a picture.
    pub(super) fn host_clip_thumb(&self) -> Option<RenderResult> {
        // (a plain thumbnail: the other jobs of a clip, the loupe's and an export's, are this engine's)
        if !self.edited_clip || self.cache.is_none() || !self.layers.is_empty() || self.slide.is_some() || self.hdr_view {
            return None;
        }
        let drawer = drawer()?;
        let (picture, time) = self.clip_frame()?;
        let edge = self.request.max_w.max(self.request.max_h);
        let original = match &self.origin {
            super::Source::File { path } => Some(path.as_str()),
            super::Source::Demo { .. } => None,
        };
        let ask = ClipThumbAsk { original, picture: &picture, time, develop: self.settings.to_json(), controls: clip_controls(&self.settings), edge };
        let image = match crate::guard::catch("a frontend's clip thumbnail", || drawer(&ask)) {
            Ok(Ok(img)) if img.width > 0 && img.height > 0 && img.data.len() == img.width.saturating_mul(img.height) => img,
            Ok(Ok(img)) => {
                log::info!(
                    "clip thumbnail: the frontend's picture of photo {} is {}×{} with {} pixels; this engine draws it",
                    self.photo.0,
                    img.width,
                    img.height,
                    img.data.len()
                );
                return None;
            }
            Ok(Err(e)) | Err(e) => {
                log::info!("clip thumbnail: the frontend did not draw photo {} ({e}); this engine does", self.photo.0);
                return None;
            }
        };
        let image = if image.width.max(image.height) > edge { super::shrink(&image, edge, edge) } else { image };
        if let Some((cache, key)) = &self.cache {
            cache.put_at(self.cache_generation, *key, Arc::new(image.clone()));
        }
        let histogram = Histogram::of_srgb8(&image);
        Some(RenderResult { rendered: Ok(Rendered { image, histogram, deep: None }), ..self.failed(String::new()) })
    }

    /// The frame an edited clip's thumbnail is drawn from, and its time: at the cover the clip was given, else the poster this
    /// engine picks, decoded from the original; the job's own source (the clip's preview, when the original is not here) when
    /// that can't be read.
    fn clip_frame(&self) -> Option<(Rgb32f, Option<f64>)> {
        let cover = self.settings.video.as_ref().and_then(|v| v.cover).filter(|t| t.is_finite() && *t >= 0.0);
        #[cfg(not(target_arch = "wasm32"))]
        if cover.is_none()
            && let super::Source::File { path } = &self.origin
            && let Ok((img, t)) = crate::files::load_video_poster(path, self.level.max_edge(), self.settings.video.as_ref().and_then(|v| v.log))
        {
            return Some((img, Some(t)));
        }
        let picture = self.source.load_source().ok()?.image.to_f32();
        Some((Arc::unwrap_or_clone(picture), cover))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_catalog::PhotoId;
    use serde_json::json;
    use std::sync::Mutex;

    /// An edited clip's thumbnail is the frontend's picture of the frame at the clip's poster (its time given), with the clip's
    /// settings and sliders; an unedited clip's is this engine's, and so is one the frontend declines.
    #[test]
    fn an_edited_clips_thumbnail_is_the_frontends_picture() {
        let dir = std::env::temp_dir().join(format!("lc-clip-thumbs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("IMG_1.MP4"), lightcraft_video::testdata::clip(20, 10, 2)).unwrap();
        let mut s = crate::Session::new().with_fs();
        let r = s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
        let id = PhotoId(r["imported"][0].as_u64().unwrap());
        let mine = dir.to_string_lossy().to_string();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let declines = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let declined = declines.clone();
        set_host_clip_drawer(Some(Arc::new(move |ask: &ClipThumbAsk<'_>| {
            // (this test's clip alone: other tests' clips render beside it)
            if !ask.original.is_some_and(|o| o.starts_with(&mine)) || declined.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("not drawn here".into());
            }
            seen.lock().unwrap().push((ask.time, ask.develop["light"]["contrast"].as_f64(), ask.edge, ask.picture.width.max(ask.picture.height)));
            assert!(ask.controls.as_array().is_some_and(|c| c.iter().any(|c| c["id"] == "wb.tempRel")), "the clip's sliders");
            Ok(Rgba8 { width: 4, height: 3, data: vec![[200, 10, 20, 255]; 12] })
        })));
        let red = |job: RenderJob| job.run().rendered.unwrap().image.data.iter().all(|p| p[..3] == [200, 10, 20]);

        let unedited = s.thumb_job(id, 128).unwrap();
        assert!(!unedited.edited_clip);
        assert!(!red(unedited), "an unedited clip's thumbnail is this engine's");
        assert!(asked.lock().unwrap().is_empty());

        s.execute("library.select", &json!({"ids": [id.0]})).unwrap();
        s.execute("develop.set", &json!({"control": "light.contrast", "value": 30.0})).unwrap();
        let edited = s.thumb_job(id, 128).unwrap();
        assert!(edited.edited_clip);
        assert!(red(edited), "the frontend's picture");
        let (time, contrast, edge, frame) = asked.lock().unwrap()[0];
        assert!(time.is_some_and(|t| (0.0..=2.0).contains(&t)), "the poster's time, {time:?}");
        assert_eq!((contrast, edge), (Some(30.0), 128));
        assert!(frame > 0 && frame <= super::super::SourceLevel::Thumb.max_edge(), "{frame}");
        // (cached: shown again without asking)
        assert!(red(s.thumb_job(id, 128).unwrap()));
        assert_eq!(asked.lock().unwrap().len(), 1);
        // a virtual copy with edits of its own: a thumbnail of its own
        let copy = PhotoId(s.execute("photo.virtualCopy", &json!({"ids": [id.0]})).unwrap()["ids"][0].as_u64().unwrap());
        s.execute("library.select", &json!({"ids": [copy.0]})).unwrap();
        s.execute("develop.set", &json!({"control": "light.contrast", "value": 35.0})).unwrap();
        assert!(red(s.thumb_job(copy, 128).unwrap()));
        assert_eq!(asked.lock().unwrap().len(), 2);
        s.media.take_rebuilt();
        // drawn again when the frontend's picture changed with nothing in the settings (a steadied clip measured): not
        // the cached one, and the copy's too, which shows the same file (HB-809)
        s.redraw_thumbnails(id);
        let mut again = s.media.take_rebuilt();
        again.sort();
        assert_eq!(again, [id, copy], "a host draws both again");
        assert!(red(s.thumb_job(id, 128).unwrap()));
        assert!(red(s.thumb_job(copy, 128).unwrap()));
        assert_eq!(asked.lock().unwrap().len(), 4, "both asked again, not taken from the cache");
        s.execute("library.select", &json!({"ids": [id.0]})).unwrap();

        // a frontend that declines leaves the thumbnail to this engine
        declines.store(true, std::sync::atomic::Ordering::Relaxed);
        s.execute("develop.set", &json!({"control": "light.contrast", "value": 40.0})).unwrap();
        assert!(!red(s.thumb_job(id, 128).unwrap()));
        set_host_clip_drawer(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sliders a clip's drawer gets are `develop.controls`' for a rendered picture: white balance on the relative scale.
    #[test]
    fn a_clips_sliders_show_white_balance_on_the_relative_scale() {
        let mut s = DevelopSettings::default();
        s.wb.temp = 5000.0;
        s.light.contrast = 30.0;
        let v = clip_controls(&s);
        let find = |id: &str| v.as_array().and_then(|a| a.iter().find(|c| c["id"] == id)).cloned().unwrap_or_default();
        assert!(find("wb.temp").is_null(), "Kelvin is not listed for a clip");
        assert!((find("wb.tempRel")["value"].as_f64().unwrap() - controls::kelvin_to_relative(5000.0)).abs() < 1e-9);
        assert_eq!(find("light.contrast")["value"].as_f64(), Some(30.0));
    }
}
