//! How a picture was made, worked out from what its record already says (name, format, size, camera), so every library
//! knows it at once, old photos included, with nothing stored or synced: screenshots and screen recordings, and pictures
//! whose file names no camera (screenshots, saved and downloaded images, graphics, apps' exports). [`crate::Filter::made`]
//! filters by it.

use serde::{Deserialize, Serialize};

use crate::{MediaKind, Photo};

/// What [`crate::Filter::made`] lets through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Made {
    /// Screenshots and screen recordings ([`is_screenshot`]).
    Screenshot,
    /// Pictures whose file names no camera, screenshots included ([`no_camera`]).
    NoCamera,
}

impl Made {
    pub fn matches(self, p: &Photo) -> bool {
        match self {
            Made::Screenshot => is_screenshot(p),
            Made::NoCamera => no_camera(p),
        }
    }

    /// The name the Type list and the filter chip show.
    pub fn label(self) -> &'static str {
        match self {
            Made::Screenshot => "Screenshots",
            Made::NoCamera => "Not from a camera",
        }
    }
}

/// A screenshot or a screen recording: a picture that names no camera, and is named so by the system that made it (in
/// any of the common languages) or is a PNG or HEIC at the exact size of a phone, tablet or computer screen (an iPhone's
/// screenshot is `IMG_1234.PNG`). A raw never is.
pub fn is_screenshot(p: &Photo) -> bool {
    // (the camera first: it is cheap, and rules out most of a library before the name is read)
    p.kind != MediaKind::Raw
        && names_no_camera(p)
        && (screen_name(&p.file_name) || (p.kind == MediaKind::Image && screen_format(&p.format) && screen_size(p.width, p.height)))
}

/// A picture whose file names no camera (no Exif make or model): a screenshot, an image saved from an app or a page,
/// a graphic, an export that dropped the camera. A screen recording counts too; other videos and raws don't (a video
/// rarely names its camera, and a raw always comes from one), nor does a scan of film ([`crate::Meta::film_stock`]).
pub fn no_camera(p: &Photo) -> bool {
    is_screenshot(p) || (p.kind == MediaKind::Image && names_no_camera(p) && p.meta.film_stock().is_empty())
}

fn names_no_camera(p: &Photo) -> bool {
    p.meta.camera.trim().is_empty() && p.meta.details().make.trim().is_empty()
}

fn screen_format(format: &str) -> bool {
    ["PNG", "HEIC", "HEIF"].iter().any(|f| format.eq_ignore_ascii_case(f))
}

/// The words systems name screenshots and screen recordings with (lower case, `_` and `-` read as spaces, the
/// typographic apostrophe as `'`): macOS, iOS's recordings (`RPReplay_Final…`), Windows, Android (`Screenshot_…`),
/// GNOME, KDE and the simulator, in their common languages.
const SCREEN_WORDS: &[&str] = &[
    // English (`Screenshot 2026-…`, `Screen Shot 2019-…`, `Screenshot_2026…`, `Simulator Screenshot - …`)
    "screenshot",
    "screen shot",
    "screen record",
    "screenrecord",
    "rpreplay",
    // German, Dutch, Swedish, Danish, Norwegian, Finnish
    "bildschirmfoto",
    "bildschirmaufnahme",
    "schermafbeelding",
    "schermopname",
    "skärmavbild",
    "skärminspelning",
    "skærmbillede",
    "skærmoptagelse",
    "skjermbilde",
    "skjermopptak",
    "näyttökuva",
    "näytön tallennus",
    // Spanish, Catalan, Portuguese, French, Italian, Romanian
    "captura de pantalla",
    "grabación de pantalla",
    "gravació de pantalla",
    "captura de tela",
    "captura de ecrã",
    "gravação de tela",
    "gravação do ecrã",
    "capture d'écran",
    "enregistrement de l'écran",
    "enregistrement de l'ecran",
    "istantanea schermo",
    "registrazione schermo",
    "captură de ecran",
    // Polish, Czech, Slovak, Hungarian, Croatian, Russian, Ukrainian, Greek, Turkish
    "zrzut ekranu",
    "nagranie ekranu",
    "snímek obrazovky",
    "snímka obrazovky",
    "képernyőfotó",
    "snimka zaslona",
    "снимок экрана",
    "запись экрана",
    "знімок екрана",
    "στιγμιότυπο οθόνης",
    "ekran resmi",
    "ekran görüntüsü",
    "ekran kaydı",
    // Japanese, Chinese, Korean, Vietnamese, Thai, Indonesian, Arabic, Hebrew
    "スクリーンショット",
    "画面収録",
    "截屏",
    "截图",
    "截圖",
    "屏幕录制",
    "螢幕錄影",
    "스크린샷",
    "화면 기록",
    "ảnh màn hình",
    "ภาพหน้าจอ",
    "tangkapan layar",
    "لقطة شاشة",
    "צילום מסך",
];

/// Whether a file name is one a system gives a screenshot or a screen recording.
pub fn screen_name(file_name: &str) -> bool {
    let name: String = file_name
        .chars()
        .map(|c| {
            if c == '_' || c == '-' {
                ' '
            } else if c == '\u{2019}' {
                '\''
            } else {
                c
            }
        })
        .collect::<String>()
        .to_lowercase();
    // (most names are ASCII, and only the ASCII words can be in them)
    let ascii = name.is_ascii();
    SCREEN_WORDS.iter().any(|w| (!ascii || w.is_ascii()) && name.contains(w))
}

/// Screen sizes in pixels, portrait (short side first): every iPhone and iPad, the common Mac, PC and Android ones.
/// ponytail: a fixed list; a new device's size is added here (its screenshots still count by name meanwhile).
const SCREENS: &[(u32, u32)] = &[
    // iPhone
    (320, 480),
    (640, 960),
    (640, 1136),
    (750, 1334),
    (1242, 2208),
    (1125, 2436),
    (828, 1792),
    (1242, 2688),
    (1080, 2340),
    (1170, 2532),
    (1284, 2778),
    (1179, 2556),
    (1290, 2796),
    (1206, 2622),
    (1320, 2868),
    (1260, 2736),
    // iPad
    (768, 1024),
    (1536, 2048),
    (1620, 2160),
    (1668, 2224),
    (1668, 2388),
    (1640, 2360),
    (2048, 2732),
    (1488, 2266),
    (1668, 2420),
    (2064, 2752),
    // Mac (the built-in screens at their default scale, and the 4K/5K/6K displays)
    (1800, 2880),
    (1600, 2560),
    (1912, 2940),
    (1964, 3024),
    (2234, 3456),
    (2214, 3420),
    (1664, 2560),
    (1864, 2880),
    (2520, 4480),
    (2880, 5120),
    (2304, 4096),
    (3384, 6016),
    // PC and external displays
    (768, 1366),
    (720, 1280),
    (800, 1280),
    (900, 1440),
    (900, 1600),
    (1050, 1680),
    (1080, 1920),
    (1200, 1920),
    (1440, 2560),
    (1080, 2560),
    (1440, 3440),
    (2160, 3840),
    (1440, 5120),
    // Android phones (their screenshots are mostly named `Screenshot_…` too)
    (1080, 2400),
    (1440, 3200),
    (1440, 3120),
    (1440, 3088),
    (1080, 2408),
    (1344, 2992),
    (1440, 2960),
    (720, 1600),
];

fn screen_size(width: u32, height: u32) -> bool {
    let (short, long) = (width.min(height), width.max(height));
    SCREENS.contains(&(short, long))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PhotoId, Source};

    fn photo(name: &str, format: &str, w: u32, h: u32, camera: &str) -> Photo {
        let mut p = Photo::new(PhotoId(1), Source::File { path: format!("/p/{name}") }, name, format, w, h, "2026-12-19T10:00:00");
        p.meta.camera = camera.into();
        p
    }

    #[test]
    fn systems_names_for_screenshots_and_recordings_are_known() {
        for name in [
            "Screenshot 2026-12-19 at 10.00.00.png",
            "Screen Shot 2019-04-02 at 9.15.22 PM.png",
            "Screenshot_20261219-100000_Chrome.jpg",
            "Screenshot (12).png",
            "Screenshot from 2026-12-19 10-00-00.png",
            "Simulator Screenshot - iPhone 17 Pro - 2026-12-19 at 10.00.00.png",
            "Screen Recording 2026-12-19 at 10.00.00.mov",
            "RPReplay_Final1702981234.MP4",
            "Bildschirmfoto 2026-12-19 um 10.00.00.png",
            "Captura de pantalla 2026-12-19 a las 10.00.00.png",
            "Capture d\u{2019}écran 2026-12-19 à 10.00.00.png",
            "Capture d'écran 2026-12-19.png",
            "Schermafbeelding 2026-12-19 om 10.00.00.png",
            "Skärmavbild 2026-12-19 kl. 10.00.00.png",
            "スクリーンショット 2026-12-19 10.00.00.png",
            "截屏2026-12-19 10.00.00.png",
            "Снимок экрана 2026-12-19 в 10.00.00.png",
            "Zrzut ekranu 2026-12-19 o 10.00.00.png",
        ] {
            assert!(screen_name(name), "{name}");
        }
        for name in ["IMG_1234.PNG", "DSC_0001.JPG", "screen.png", "Holiday capture.jpg", "pantalla.jpg"] {
            assert!(!screen_name(name), "{name}");
        }
    }

    #[test]
    fn a_png_with_no_camera_at_a_screen_size_is_a_screenshot() {
        // an iPhone 16 Pro's screenshot as Photos names it, either way up, as PNG or HEIC
        assert!(is_screenshot(&photo("IMG_1234.PNG", "PNG", 1206, 2622, "")));
        assert!(is_screenshot(&photo("IMG_1234.PNG", "PNG", 2622, 1206, "")));
        assert!(is_screenshot(&photo("IMG_1235.HEIC", "HEIC", 1179, 2556, "")));
        // a Mac's full screen
        assert!(is_screenshot(&photo("bug.png", "PNG", 3024, 1964, "")));
        // a camera named, another size, a JPEG at a screen size: not by size
        assert!(!is_screenshot(&photo("IMG_1236.PNG", "PNG", 1206, 2622, "Apple iPhone 16 Pro")));
        assert!(!is_screenshot(&photo("IMG_1237.PNG", "PNG", 1206, 2620, "")));
        assert!(!is_screenshot(&photo("IMG_1238.JPG", "JPG", 1080, 1920, "")));
        assert!(!is_screenshot(&photo("Screenshot of the beach.jpg", "JPG", 4032, 3024, "Apple iPhone 16 Pro")), "a camera's photo, renamed");
        let mut made = photo("IMG_1239.PNG", "PNG", 1206, 2622, "");
        made.meta.edit_details(|d| d.make = "Apple".into());
        assert!(!is_screenshot(&made), "a maker alone names a camera");
        // a raw never is, whatever its name; a recording is by name
        let mut raw = photo("Screenshot.dng", "DNG", 1206, 2622, "");
        raw.kind = MediaKind::Raw;
        assert!(!is_screenshot(&raw));
        let mut clip = photo("RPReplay_Final1702981234.MP4", "MP4", 1206, 2622, "");
        clip.kind = MediaKind::Video;
        assert!(is_screenshot(&clip) && no_camera(&clip));
    }

    #[test]
    fn pictures_that_name_no_camera_are_not_from_a_camera() {
        assert!(no_camera(&photo("meme.jpg", "JPG", 800, 800, "")));
        assert!(no_camera(&photo("IMG_1234.PNG", "PNG", 1206, 2622, "")), "a screenshot");
        assert!(!no_camera(&photo("IMG_0001.JPG", "JPG", 4032, 3024, "Apple iPhone 15 Pro")));
        let mut scan = photo("roll1-01.tif", "TIF", 4000, 6000, "");
        scan.meta.set_film_stock("Portra 400");
        assert!(!no_camera(&scan), "a scan of film came from a camera");
        let mut clip = photo("clip.mov", "MOV", 1920, 1080, "");
        clip.kind = MediaKind::Video;
        assert!(!no_camera(&clip), "a video rarely names its camera");
        let mut raw = photo("a.dng", "DNG", 100, 100, "");
        raw.kind = MediaKind::Raw;
        assert!(!no_camera(&raw));
    }
}
