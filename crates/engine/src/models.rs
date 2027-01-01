//! The optional AI models as one list: what each is for, whether it is on this device and how
//! much space it takes, where it downloads from, whether the user turned it off. This is what
//! Settings → AI Models shows, and the `models.*` commands expose it to agents.
//!
//! The models themselves belong to their features: SAM 3 to `segment`, Super Resolution to
//! `enhance`, search by description, text in photos and people to `vision`. This layer only lists
//! them, starts and cancels their downloads through the feature's own functions, deletes their
//! files (never anything but the files the model is made of), and keeps the user's on / off
//! choice for the models that have one. The search, text and people models are switched on where
//! they are used (the search field, the People view), so they have no switch here.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Session;
#[cfg(feature = "enhance")]
use crate::enhance::Enhancer;
use crate::segment::{DownloadStatus, Segmenter};

/// One model as the apps show it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
    /// What it does for the user ("Object and Describe masks").
    pub purpose: String,
    /// This build and device can use the model at all (a phone has no SAM 3).
    pub available: bool,
    /// Why this device can't, when the build has the model (a phone that may use too little memory for it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    /// Its files are on this device.
    pub installed: bool,
    /// The user hasn't turned it off.
    pub enabled: bool,
    /// The user can turn it off here (the search, text and people models have their own switch
    /// where they are used).
    pub can_disable: bool,
    /// Size of the download.
    pub download_bytes: u64,
    /// Space it takes on this device now (a partial download counts).
    pub disk_bytes: u64,
    /// Its folder on this device.
    pub dir: Option<String>,
    /// Where it downloads from, in order: hosts only (never a path, query or credentials).
    pub sources: Vec<String>,
    pub licence: String,
    pub licence_url: String,
    pub credit: String,
    pub home_url: String,
    /// The licence restricts how the model may be used (an OpenRAIL licence's list of uses that
    /// aren't allowed): the download's consent says so.
    pub restricted: bool,
    /// This model's download while it runs, or why the last one failed.
    pub download: Option<DownloadStatus>,
}

/// What deleting a model freed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Deleted {
    pub bytes: u64,
    pub files: usize,
}

/// The ids of the models whose download this layer can start (besides the enhancement ones).
pub const SAM3: &str = "sam3";
pub const SEARCH: &str = "siglip2";
pub const TEXT: &str = "ppocr";
pub const FACES: &str = "faces";
pub const NSFW: &str = "nsfw";
/// The classifier's GPU weights.
pub const NSFW_GPU: &str = "nsfw-gpu";
/// The large classifier.
pub const NSFW_LARGE: &str = "nsfw-large";
/// The large classifier's GPU weights.
pub const NSFW_LARGE_GPU: &str = "nsfw-large-gpu";
/// The detector that finds things in photos.
pub const OBJECTS: &str = "objects";

/// The host of a download location ("https://user:pw@huggingface.co/a/b?x" → "huggingface.co").
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit('@').next().unwrap_or_default().to_string()
}

/// Unique hosts, in order.
fn hosts<'a>(urls: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for h in urls.into_iter().map(|u| host_of(u)).filter(|h| !h.is_empty()) {
        if !out.contains(&h) {
            out.push(h);
        }
    }
    out
}

/// A download's state from the search module's JSON, kept only while it runs or failed.
fn shown(v: &Value) -> Option<DownloadStatus> {
    let d = DownloadStatus::deserialize(v).unwrap_or_default();
    (d.running || d.error.is_some()).then_some(d)
}

/// The files a model is made of: each folder and the names in it (for its size and for deleting it).
type Files = Vec<(PathBuf, Vec<&'static str>)>;

struct Entry {
    info: ModelInfo,
    files: Files,
}

/// Bytes the model's files (and their `.part` downloads) take.
fn disk_bytes(files: &Files) -> u64 {
    files
        .iter()
        .flat_map(|(dir, names)| names.iter().flat_map(move |n| [dir.join(n), dir.join(format!("{n}.part"))]))
        .filter_map(|p| std::fs::metadata(p).ok())
        .filter(|m| m.is_file())
        .fold(0u64, |t, m| t.saturating_add(m.len()))
}

/// What a model is, as its feature knows it.
struct Facts {
    id: &'static str,
    label: &'static str,
    purpose: &'static str,
    credit: &'static str,
    home_url: &'static str,
    licence: &'static str,
    licence_url: &'static str,
    restricted: bool,
    download_bytes: u64,
    available: bool,
    unavailable: Option<String>,
    installed: bool,
    enabled: bool,
    can_disable: bool,
    dir: Option<PathBuf>,
    files: Files,
    mirrors: Vec<String>,
    download: Option<DownloadStatus>,
}

impl Facts {
    fn entry(self) -> Entry {
        let disk_bytes = disk_bytes(&self.files);
        Entry {
            info: ModelInfo {
                id: self.id.into(),
                label: self.label.into(),
                purpose: self.purpose.into(),
                available: self.available,
                unavailable: self.unavailable,
                installed: self.installed,
                enabled: self.enabled,
                can_disable: self.can_disable,
                download_bytes: self.download_bytes,
                disk_bytes,
                dir: self.dir.map(|d| d.display().to_string()),
                sources: hosts(&self.mirrors),
                licence: self.licence.into(),
                licence_url: self.licence_url.into(),
                credit: self.credit.into(),
                home_url: self.home_url.into(),
                restricted: self.restricted,
                download: self.download,
            },
            files: self.files,
        }
    }
}

/// A folder and the files in it: `[(dir, names)]`, or nothing when there is no folder.
fn files_in(dir: Option<&Path>, names: Vec<&'static str>) -> Files {
    dir.map(|d| vec![(d.to_path_buf(), names)]).unwrap_or_default()
}

/// The folders and names of a download made of parts.
#[cfg(feature = "vision")]
fn files_of(parts: &[lightcraft_vision::models::Download]) -> Files {
    parts.iter().map(|(files, _, dir)| (dir.clone(), files.iter().map(|f| f.name).collect())).collect()
}

impl Session {
    fn sam3_entry(&self) -> Entry {
        let g = &self.segmenter;
        #[cfg(feature = "sam")]
        let names: Vec<&'static str> = lightcraft_segment::fetch::SAM3_FILES.iter().map(|f| f.name).collect();
        #[cfg(not(feature = "sam"))]
        let names: Vec<&'static str> = Vec::new();
        Facts {
            id: SAM3,
            label: "SAM 3",
            purpose: "Object and Describe masks (Masking panel)",
            credit: "SAM 3 by Meta",
            home_url: "https://github.com/facebookresearch/sam3",
            licence: crate::segment::LICENSE_NAME,
            licence_url: crate::segment::LICENSE_URL,
            restricted: false,
            download_bytes: crate::segment::MODEL_BYTES,
            available: Segmenter::AVAILABLE,
            unavailable: None,
            installed: g.installed(),
            enabled: !g.disabled,
            can_disable: true,
            dir: g.dir.clone(),
            files: files_in(g.dir.as_deref(), names),
            mirrors: g.mirrors(),
            download: Some(g.download_status()).filter(|d| d.running || d.error.is_some()),
        }
        .entry()
    }

    fn search_entry(&self) -> Entry {
        let v = &self.vision;
        #[cfg(feature = "vision")]
        let names: Vec<&'static str> = lightcraft_vision::models::SIGLIP_FILES.iter().map(|f| f.name).collect();
        #[cfg(not(feature = "vision"))]
        let names: Vec<&'static str> = Vec::new();
        Facts {
            id: SEARCH,
            label: "SigLIP 2",
            purpose: "Search by description (the Describe switch on the search field)",
            credit: "SigLIP 2 by Google",
            home_url: crate::vision::LICENSE_URL,
            licence: crate::vision::LICENSE_NAME,
            licence_url: crate::vision::LICENSE_URL,
            restricted: false,
            download_bytes: crate::vision::MODEL_BYTES,
            available: v.local_available(),
            unavailable: v.unfit().map(str::to_string),
            installed: v.installed(),
            enabled: true,
            can_disable: false,
            dir: v.dir.clone(),
            files: files_in(v.dir.as_deref(), names),
            mirrors: v.mirrors(),
            download: shown(&v.download_status()),
        }
        .entry()
    }

    fn text_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.text_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::ocr_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        Facts {
            id: TEXT,
            label: "PP-OCRv6 small",
            purpose: "Search the words in photos (opt-in, People and search settings)",
            credit: "PP-OCRv6 by Baidu (PaddleOCR)",
            home_url: crate::vision::TEXT_LICENSE_URL,
            licence: crate::vision::TEXT_LICENSE_NAME,
            licence_url: crate::vision::TEXT_LICENSE_URL,
            restricted: false,
            download_bytes: crate::vision::TEXT_BYTES,
            available: v.text_available(),
            unavailable: None,
            installed: v.text_installed(),
            enabled: true,
            can_disable: false,
            dir,
            files,
            mirrors,
            download: shown(&v.text_download_status()),
        }
        .entry()
    }

    fn faces_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.faces_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::face_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        let [(yunet, yunet_url), (sface, _)] = crate::vision::FACE_LICENSES;
        let _ = sface;
        Facts {
            id: FACES,
            label: "YuNet + SFace",
            purpose: "Find faces and group them into people (opt-in, People view)",
            credit: "YuNet and SFace from the OpenCV Zoo",
            home_url: yunet_url,
            licence: yunet,
            licence_url: yunet_url,
            restricted: false,
            download_bytes: crate::vision::FACE_BYTES,
            available: v.faces_available(),
            unavailable: None,
            installed: v.faces_installed(),
            enabled: true,
            can_disable: false,
            dir,
            files,
            mirrors,
            download: shown(&v.faces_download_status()),
        }
        .entry()
    }

    fn sensitive_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.sensitive_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::nsfw_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        Facts {
            id: NSFW,
            label: "NSFW Image Detection (CPU)",
            purpose: "Flag photos that might be sensitive, to review and hide (opt-in): the compact model, which runs on any processor",
            credit: "nsfw_image_detection by Falcons.ai",
            home_url: crate::vision::SENSITIVE_LICENSE_URL,
            licence: crate::vision::SENSITIVE_LICENSE_NAME,
            licence_url: crate::vision::SENSITIVE_LICENSE_URL,
            restricted: false,
            download_bytes: crate::vision::SENSITIVE_BYTES,
            available: v.sensitive_available(),
            unavailable: None,
            installed: v.sensitive_cpu_installed(),
            // (the library's choice, `vision.setSensitive`)
            enabled: v.sensitive,
            can_disable: true,
            dir,
            files,
            mirrors,
            download: shown(&v.sensitive_download_status()),
        }
        .entry()
    }

    /// The same classifier's GPU weights: a model of their own to download, delete and choose (`vision.setSensitiveBackend`).
    fn sensitive_gpu_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.sensitive_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::nsfw_gpu_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        #[cfg(feature = "vision")]
        let bytes = lightcraft_vision::models::NSFW_GPU_BYTES;
        #[cfg(not(feature = "vision"))]
        let bytes = 0;
        Facts {
            id: NSFW_GPU,
            label: "NSFW Image Detection (GPU)",
            purpose: "The same model at full precision, on the graphics processor: several times faster than the CPU model",
            credit: "nsfw_image_detection by Falcons.ai",
            home_url: crate::vision::SENSITIVE_LICENSE_URL,
            licence: crate::vision::SENSITIVE_LICENSE_NAME,
            licence_url: crate::vision::SENSITIVE_LICENSE_URL,
            restricted: false,
            download_bytes: bytes,
            available: v.sensitive_gpu_available(),
            unavailable: None,
            installed: v.sensitive_gpu_installed(),
            // (turned on and off with the CPU model's switch: which of the two runs is `vision.setSensitiveBackend`)
            enabled: v.sensitive,
            can_disable: false,
            dir,
            files,
            mirrors,
            download: shown(&v.sensitive_gpu_download_status()),
        }
        .entry()
    }

    /// The large classifier: a better, slower model that checks photos instead of the compact one once it is installed.
    fn sensitive_large_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.sensitive_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::nsfw_large_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        #[cfg(feature = "vision")]
        let (bytes, (licence, licence_url)) = (lightcraft_vision::models::NSFW_LARGE_BYTES, lightcraft_vision::models::NSFW_LARGE_LICENCE);
        #[cfg(not(feature = "vision"))]
        let (bytes, (licence, licence_url)) = (0, ("", ""));
        Facts {
            id: NSFW_LARGE,
            label: "NSFW Image Detection (Large)",
            purpose: "A larger, more accurate model for flagging sensitive photos, with fewer false alarms: it reads each photo at 384 px, so it takes several times longer, and it replaces the compact model once installed",
            credit: "vit-base-nsfw-detector by AdamCodd",
            home_url: licence_url,
            licence,
            licence_url,
            restricted: false,
            download_bytes: bytes,
            available: v.sensitive_available(),
            unavailable: None,
            installed: v.sensitive_large_installed(),
            // (turned on and off with the compact model's switch)
            enabled: v.sensitive,
            can_disable: false,
            dir,
            files,
            mirrors,
            download: shown(&v.sensitive_large_download_status()),
        }
        .entry()
    }

    /// The large classifier's GPU weights: a model of their own, run instead of the large CPU one where there is a GPU.
    fn sensitive_large_gpu_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.sensitive_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::nsfw_large_gpu_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        #[cfg(feature = "vision")]
        let (bytes, (licence, licence_url)) = (lightcraft_vision::models::NSFW_LARGE_GPU_BYTES, lightcraft_vision::models::NSFW_LARGE_LICENCE);
        #[cfg(not(feature = "vision"))]
        let (bytes, (licence, licence_url)) = (0, ("", ""));
        Facts {
            id: NSFW_LARGE_GPU,
            label: "NSFW Image Detection (Large, GPU)",
            purpose: "The large model at full precision, on the graphics processor: about as fast as the compact model on the CPU",
            credit: "vit-base-nsfw-detector by AdamCodd",
            home_url: licence_url,
            licence,
            licence_url,
            restricted: false,
            download_bytes: bytes,
            available: v.sensitive_gpu_available(),
            unavailable: None,
            installed: v.sensitive_large_gpu_installed(),
            // (turned on and off with the compact model's switch)
            enabled: v.sensitive,
            can_disable: false,
            dir,
            files,
            mirrors,
            download: shown(&v.sensitive_large_gpu_download_status()),
        }
        .entry()
    }

    /// The detector that finds things in photos, for the filter.
    fn objects_entry(&self) -> Entry {
        let v = &self.vision;
        let dir = v.objects_dir();
        #[cfg(feature = "vision")]
        let parts = dir.as_deref().map(|d| {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::object_downloads(d, env.as_deref(), v.mirrors_file.as_deref())
        });
        #[cfg(feature = "vision")]
        let (files, mirrors) = parts.map_or((Vec::new(), Vec::new()), |p| (files_of(&p), p.into_iter().flat_map(|(_, m, _)| m).collect()));
        #[cfg(not(feature = "vision"))]
        let (files, mirrors): (Files, Vec<String>) = (Vec::new(), Vec::new());
        Facts {
            id: OBJECTS,
            label: "YOLOX-S",
            purpose: "Find everyday things in photos and count them (people, animals, vehicles, food: 80 kinds), to filter the library by what photos show (opt-in)",
            credit: "YOLOX by Megvii",
            home_url: crate::vision::OBJECTS_LICENSE_URL,
            licence: crate::vision::OBJECTS_LICENSE_NAME,
            licence_url: crate::vision::OBJECTS_LICENSE_URL,
            restricted: false,
            download_bytes: crate::vision::OBJECTS_BYTES,
            available: v.objects_available(),
            unavailable: None,
            installed: v.objects_installed(),
            // (the library's choice, `vision.setObjects`)
            enabled: v.objects,
            can_disable: true,
            dir,
            files,
            mirrors,
            download: shown(&v.objects_download_status()),
        }
        .entry()
    }

    /// The enhancement models (Super Resolution), when this build has them.
    #[cfg(feature = "enhance")]
    fn enhance_entries(&self) -> Vec<Entry> {
        let e = &self.enhancer;
        Enhancer::models()
            .filter(|m| e.lists(m.id))
            .map(|m| {
                let dir = e.model_dir(m.id);
                Facts {
                    id: m.id,
                    label: m.label,
                    purpose: m.purpose,
                    credit: m.credit,
                    home_url: m.home_url,
                    licence: m.licence,
                    licence_url: m.licence_url,
                    restricted: m.restricted,
                    download_bytes: m.bytes(),
                    // (Generative Expand's models are offered by the device's profile: the engine's own copy where it
                    // runs, so a phone is never offered Stable Diffusion 1.5's that it can't load, card #616)
                    available: Enhancer::AVAILABLE
                        && crate::expand::ExpandModel::from_id(m.id).is_none_or(|x| x.fits(&self.device))
                        && (m.id != crate::depth::GPU_ID || self.depth_gpu_available())
                        // (a model the frontend runs, only where it says so)
                        && (!lightcraft_enhance::models::HOST_RUN.contains(&m.id) || e.host_models.contains_key(m.id)),
                    unavailable: None,
                    installed: e.installed(m.id),
                    enabled: !e.disabled.contains(m.id),
                    // (the depth model's GPU weights are chosen between with `depth.setBackend`, not switched off)
                    can_disable: m.id != crate::depth::GPU_ID,
                    files: dir
                        .as_deref()
                        .map(|d| {
                            m.parts()
                                .iter()
                                .map(|p| (if p.dir.is_empty() { d.to_path_buf() } else { d.join(p.dir) }, p.files.iter().map(|f| f.name).collect()))
                                .collect()
                        })
                        .unwrap_or_default(),
                    dir,
                    mirrors: e.mirrors(m.id),
                    download: Some(e.model_download_status(m.id)).filter(|d| d.running || d.error.is_some()),
                }
                .entry()
            })
            .collect()
    }

    fn model_entries(&self) -> Vec<Entry> {
        #[allow(unused_mut)]
        let mut v =
            vec![self.sam3_entry(), self.search_entry(), self.text_entry(), self.faces_entry(), self.sensitive_entry(), self.sensitive_large_entry()];
        if self.vision.sensitive_gpu_available() {
            v.push(self.sensitive_gpu_entry());
            v.push(self.sensitive_large_gpu_entry());
        }
        v.push(self.objects_entry());
        #[cfg(feature = "enhance")]
        v.extend(self.enhance_entries());
        v
    }

    /// Every model this build knows, and where it stands.
    pub fn models(&self) -> Vec<ModelInfo> {
        self.model_entries().into_iter().map(|e| e.info).collect()
    }

    fn model_entry(&self, id: &str) -> Result<Entry, String> {
        let entries = self.model_entries();
        let known: Vec<String> = entries.iter().map(|e| e.info.id.clone()).collect();
        entries.into_iter().find(|e| e.info.id == id).ok_or_else(|| format!("no model `{id}` (known: {})", known.join(", ")))
    }

    /// Start downloading model `id` in the background (the caller has the user's consent).
    /// `Ok(false)`: it is installed or a download runs already.
    pub fn start_model_download(&self, id: &str) -> Result<bool, String> {
        let entry = self.model_entry(id)?;
        if !entry.info.available {
            return Err(match entry.info.unavailable {
                Some(why) => format!("{} isn't available on this device: {why}", entry.info.label),
                None => format!("{} isn't available on this device", entry.info.label),
            });
        }
        match id {
            SAM3 => self.segmenter.start_download(&self.activity),
            SEARCH => self.vision.start_download(&self.activity),
            TEXT => self.vision.start_text_download(&self.activity),
            FACES => self.vision.start_faces_download(&self.activity),
            NSFW => self.vision.start_sensitive_download(&self.activity),
            NSFW_GPU => self.vision.start_sensitive_gpu_download(&self.activity),
            NSFW_LARGE => self.vision.start_sensitive_large_download(&self.activity),
            NSFW_LARGE_GPU => self.vision.start_sensitive_large_gpu_download(&self.activity),
            OBJECTS => self.vision.start_objects_download(&self.activity),
            other => self.enhancer.start_download(other, &self.activity),
        }
    }

    /// Stop the download of model `id`. Whether one was running for it.
    pub fn cancel_model_download(&self, id: &str) -> bool {
        match id {
            SAM3 => self.segmenter.cancel_download(),
            SEARCH => self.vision.cancel_download(),
            TEXT => self.vision.cancel_text_download(),
            FACES => self.vision.cancel_faces_download(),
            NSFW => self.vision.cancel_sensitive_download(),
            NSFW_GPU => self.vision.cancel_sensitive_gpu_download(),
            NSFW_LARGE => self.vision.cancel_sensitive_large_download(),
            NSFW_LARGE_GPU => self.vision.cancel_sensitive_large_gpu_download(),
            OBJECTS => self.vision.cancel_objects_download(),
            other => self.enhancer.cancel_download(Some(other)),
        }
    }

    /// Delete model `id`'s files from this device: only the files the model is made of (and
    /// their partial downloads), never the folder's other contents. It can be downloaded
    /// again. Refused while it is downloading.
    pub fn delete_model(&self, id: &str) -> Result<Deleted, String> {
        let Entry { info, files } = self.model_entry(id)?;
        if info.download.as_ref().is_some_and(|d| d.running) {
            return Err(format!("{} is downloading: cancel the download first", info.label));
        }
        if files.is_empty() {
            return Err(format!("{} has no folder on this device", info.label));
        }
        let mut out = Deleted::default();
        let mut failed = Vec::new();
        for (dir, names) in &files {
            for name in names {
                for file in [name.to_string(), format!("{name}.part")] {
                    let path = dir.join(&file);
                    let Ok(meta) = std::fs::metadata(&path) else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    match std::fs::remove_file(&path) {
                        Ok(()) => {
                            out.bytes = out.bytes.saturating_add(meta.len());
                            out.files += 1;
                        }
                        Err(e) => failed.push(format!("{file}: {e}")),
                    }
                }
            }
        }
        // the folders themselves only when nothing else is in them (deepest first)
        let mut dirs: Vec<&PathBuf> = files.iter().map(|(d, _)| d).collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs {
            let _ = std::fs::remove_dir(d);
        }
        if failed.is_empty() {
            Ok(out)
        } else {
            Err(format!("couldn't delete everything ({}): is the model in use? Try again after closing the feature that uses it", failed.join("; ")))
        }
    }

    /// Turn model `id` on or off (what Settings → AI Models toggles): while it is off, the
    /// feature that uses it says so and does nothing; its files stay.
    pub fn set_model_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let entry = self.model_entry(id)?;
        if !entry.info.can_disable {
            return Err(format!("{} is turned on or off where it is used (the search field, the People view), not here", entry.info.label));
        }
        if id == NSFW {
            // (saved with the library, like the other search choices)
            self.vision.sensitive = enabled;
            return self.save_prefs().map_err(|e| e.to_string());
        }
        if id == OBJECTS {
            self.vision.objects = enabled;
            return self.save_prefs().map_err(|e| e.to_string());
        }
        if id == SAM3 {
            self.segmenter.disabled = !enabled;
        } else if enabled {
            self.enhancer.disabled.remove(id);
        } else {
            self.enhancer.disabled.insert(id.to_string());
        }
        self.sync_host_models();
        Ok(())
    }

    /// The ids of the models turned off here, sorted.
    pub fn models_disabled(&self) -> Vec<String> {
        let mut v: Vec<String> = self.enhancer.disabled.iter().cloned().collect();
        if self.segmenter.disabled {
            v.push(SAM3.to_string());
        }
        v.sort();
        v
    }

    /// Set exactly these models off (the saved choice, applied at launch). Ids this build
    /// doesn't know (a model a newer version had) are ignored.
    pub fn set_models_disabled(&mut self, ids: &[String]) {
        self.segmenter.disabled = ids.iter().any(|i| i == SAM3);
        #[cfg(feature = "enhance")]
        {
            self.enhancer.disabled = Enhancer::models().filter(|m| ids.iter().any(|i| i == m.id)).map(|m| m.id.to_string()).collect();
        }
        #[cfg(not(feature = "enhance"))]
        self.enhancer.disabled.clear();
        self.sync_host_models();
    }
}
