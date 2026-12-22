//! Design tokens (colours, sizes, fonts). Values measured from black-box observation of the
//! reference app's dark theme (see plan/lightroom/10-observed-ui.md); everything is our own code.
//!
//! Themes come in two families, picked by the Appearance Mode setting (Settings ▸ Interface):
//! - dark: **Charcoal** (the default, the observed dark look), **Midnight** (near black) and
//!   **Studio Dark**;
//! - light: **Silver** (light grey chrome), **Paper** (near white) and **Studio Light**.
//!
//! The two Studio themes are one design in both appearances, the look of the server's admin page
//! (`apps/lightcraft-server/admin`): its neutral greys and blue accent, panels floating as rounded
//! cards on the window's backdrop, borderless capsule buttons, rounder fields, menus and dialogs,
//! and sliders with a filled track and a solid handle. Shape is part of the tokens
//! ([`Tokens::card_radius`] and the radii after it), so the classic themes keep their flush, square look.
//!
//! The compact (phone / tablet) layout has its own look instead, iOS's light or dark one
//! ([`Tokens::ios_for`], [`apply_compact`]).

use std::sync::Arc;

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, Visuals};

pub const FONT_SEMIBOLD: &str = "semibold";
const WEB_CHINESE_FONT: &str = "web Noto Sans CJK SC";

/// Shared colour-label palette for badges, thumbnail surrounds and feedback.
pub fn label_color(label: lightcraft_catalog::ColorLabel) -> Color32 {
    use lightcraft_catalog::ColorLabel;
    match label {
        ColorLabel::Red => Color32::from_rgb(222, 72, 72),
        ColorLabel::Yellow => Color32::from_rgb(232, 196, 58),
        ColorLabel::Green => Color32::from_rgb(88, 176, 92),
        ColorLabel::Blue => Color32::from_rgb(72, 130, 222),
        ColorLabel::Purple => Color32::from_rgb(158, 100, 210),
    }
}

/// A translucent label colour over thumbnail chrome; selection remains brighter.
pub fn label_background(base: Color32, label: Option<lightcraft_catalog::ColorLabel>, selected: bool) -> Color32 {
    label.map_or(base, |l| base.lerp_to_gamma(label_color(l), if selected { 0.32 } else { 0.22 }))
}

/// Label confirmations use a pale colour and dark text, distinct from neutral/error HUDs.
pub fn label_toast_colors(label: lightcraft_catalog::ColorLabel) -> (Color32, Color32) {
    (Color32::WHITE.lerp_to_gamma(label_color(label), 0.3), Color32::from_rgb(36, 24, 24))
}

#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    /// Top bar, side panels, bottom bar, tool strip.
    pub chrome: Color32,
    /// Photo canvas (detail view) and filmstrip.
    pub canvas: Color32,
    /// Grid background behind the cells.
    pub grid_bg: Color32,
    pub cell: Color32,
    pub cell_selected: Color32,
    /// A thumbnail's place while its picture is still being made: static, apart from the grid, the
    /// cells and the canvas in every theme.
    pub skeleton: Color32,
    /// The ring round the active photo (outer line, 3 pt): 3:1 or more against the grid and the
    /// square grid's cells. The photo itself is parted from it by [`Tokens::ring_inner`].
    pub ring_active: Color32,
    /// The thin line (1 pt) between the active photo and its ring: the ring's opposite, so the ring
    /// reads on a photo of any brightness.
    pub ring_inner: Color32,
    /// The ring round the other selected photos (1.5 pt, against the active one's 3 pt): 3:1 or
    /// more against the grid.
    pub ring_selected: Color32,
    pub divider: Color32,
    pub inset: Color32,
    pub field: Color32,
    pub field_border: Color32,
    pub button: Color32,
    pub button_border: Color32,
    pub hover: Color32,
    pub pressed: Color32,
    pub tool_active: Color32,
    pub text: Color32,
    pub text_label: Color32,
    pub text_dim: Color32,
    pub text_disabled: Color32,
    /// Icon glyphs in the chrome.
    pub icon: Color32,
    pub track: Color32,
    pub thumb: Color32,
    pub thumb_hover: Color32,
    pub accent: Color32,
    pub star: Color32,
    pub pick: Color32,
    pub reject: Color32,
    /// Ratings and flags drawn over a photo (a thumbnail's badges): light in both appearances, as
    /// the photo under them isn't the page's colour.
    pub photo_star: Color32,
    pub photo_pick: Color32,
    /// Cautionary notices (e.g. a raw shown from its embedded preview): a muted amber.
    pub caution: Color32,
    pub mask_overlay: Color32,
    /// An on / off switch's track when off, and when on (iOS's green).
    pub switch_off: Color32,
    pub switch_on: Color32,
    /// The chosen segment of a segmented control (raised on its track).
    pub segment_pill: Color32,
    /// How dark the scrim behind a page or an action sheet gets (alpha of black, 0–255).
    pub scrim: u8,
    /// What the panels sit on: the top bar and the tool strip (`chrome` in the classic themes).
    pub backdrop: Color32,
    // shape
    /// Docked panels' corner radius. 0 (the classic themes): panels meet edge to edge, `dock_gap`
    /// apart. More: each is a card with rounded corners floating on `backdrop`, `dock_gap` from its
    /// neighbours and from the window's edges, and the tool strip is a card of its own.
    pub card_radius: f32,
    /// The gap between docked panels (where their resize handles are).
    pub dock_gap: f32,
    /// Corner radius of egui's controls (buttons, fields, combo boxes) and the tool strip's squares.
    pub control_radius: u8,
    /// Corner radius of our own push buttons (Auto, B&W…) and segmented controls; 255 for capsules.
    pub button_radius: u8,
    /// Corner radius of windows, dialogs, menus and popups.
    pub window_radius: u8,
    /// Desktop sliders drawn the Studio way: a thicker rounded track filled with `thumb` from the
    /// control's default to the handle, and a solid handle (rather than a hollow ring on a hairline).
    pub filled_sliders: bool,
    // metrics (points)
    pub top_bar_h: f32,
    pub bottom_bar_h: f32,
    pub panel_w: f32,
    pub strip_w: f32,
    pub slider_row_h: f32,
    pub section_h: f32,
    pub film_h: f32,
}

/// An interface theme. Each belongs to the dark or the light family.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeKind {
    #[default]
    Charcoal,
    Midnight,
    Silver,
    Paper,
    /// The Studio design in the dark appearance (the server admin page's dark look).
    StudioDark,
    /// The Studio design in the light appearance (the server admin page's light look).
    StudioLight,
}

impl ThemeKind {
    pub const ALL: [ThemeKind; 6] =
        [ThemeKind::Charcoal, ThemeKind::Midnight, ThemeKind::StudioDark, ThemeKind::Silver, ThemeKind::Paper, ThemeKind::StudioLight];

    pub fn is_dark(self) -> bool {
        matches!(self, ThemeKind::Charcoal | ThemeKind::Midnight | ThemeKind::StudioDark)
    }

    /// The Studio design (floating panel cards, capsule buttons), in either appearance.
    pub fn is_studio(self) -> bool {
        matches!(self, ThemeKind::StudioDark | ThemeKind::StudioLight)
    }

    /// The theme's id (settings value and command suffix).
    pub fn id(self) -> &'static str {
        match self {
            ThemeKind::Charcoal => "charcoal",
            ThemeKind::Midnight => "midnight",
            ThemeKind::Silver => "silver",
            ThemeKind::Paper => "paper",
            ThemeKind::StudioDark => "studioDark",
            ThemeKind::StudioLight => "studioLight",
        }
    }

    /// The English display name.
    pub fn label(self) -> &'static str {
        match self {
            ThemeKind::Charcoal => "Charcoal",
            ThemeKind::Midnight => "Midnight",
            ThemeKind::Silver => "Silver",
            ThemeKind::Paper => "Paper",
            ThemeKind::StudioDark => "Studio Dark",
            ThemeKind::StudioLight => "Studio Light",
        }
    }
}

impl Default for Tokens {
    fn default() -> Self {
        Tokens {
            chrome: Color32::from_rgb(0x2d, 0x2d, 0x2d),
            canvas: Color32::from_rgb(0x1c, 0x1c, 0x1c),
            grid_bg: Color32::from_rgb(0x0f, 0x0f, 0x0f),
            cell: Color32::from_rgb(0x1c, 0x1c, 0x1c),
            cell_selected: Color32::from_rgb(0x2d, 0x2d, 0x2d),
            skeleton: Color32::from_rgb(0x25, 0x25, 0x25),
            ring_active: Color32::from_rgb(0xff, 0xff, 0xff),
            ring_inner: Color32::from_rgb(0x00, 0x00, 0x00),
            ring_selected: Color32::from_rgb(0xc0, 0xc0, 0xc0),
            divider: Color32::from_rgb(0x1c, 0x1c, 0x1c),
            inset: Color32::from_rgb(0x23, 0x23, 0x23),
            field: Color32::from_rgb(0x22, 0x22, 0x22),
            field_border: Color32::from_rgb(0x3c, 0x3c, 0x3c),
            button: Color32::from_rgb(0x24, 0x24, 0x24),
            button_border: Color32::from_rgb(0x4c, 0x4c, 0x4c),
            hover: Color32::from_rgb(0x3a, 0x3a, 0x3a),
            pressed: Color32::from_rgb(0x3f, 0x3f, 0x3f),
            tool_active: Color32::from_rgb(0x3f, 0x3f, 0x3f),
            text: Color32::from_rgb(0xe2, 0xe2, 0xe2),
            text_label: Color32::from_rgb(0xbc, 0xbc, 0xbc),
            text_dim: Color32::from_rgb(0x8e, 0x8e, 0x8e),
            text_disabled: Color32::from_rgb(0x5c, 0x5c, 0x5c),
            icon: Color32::from_rgb(0x9a, 0x9a, 0x9a),
            track: Color32::from_rgb(0x5a, 0x5a, 0x5a),
            thumb: Color32::from_rgb(0xa0, 0xa0, 0xa0),
            thumb_hover: Color32::from_rgb(0xe0, 0xe0, 0xe0),
            accent: Color32::from_rgb(0x01, 0x65, 0xdd),
            star: Color32::from_rgb(0xd8, 0xd8, 0xd8),
            pick: Color32::from_rgb(0xf0, 0xf0, 0xf0),
            photo_star: Color32::from_rgb(0xd8, 0xd8, 0xd8),
            photo_pick: Color32::from_rgb(0xf0, 0xf0, 0xf0),
            reject: Color32::from_rgb(0xe0, 0x4a, 0x4a),
            caution: Color32::from_rgb(0xe3, 0xa8, 0x3c),
            mask_overlay: Color32::from_rgba_unmultiplied(0xe0, 0x20, 0x30, 110),
            switch_off: Color32::from_rgb(0x39, 0x39, 0x3d),
            switch_on: Color32::from_rgb(0x30, 0xd1, 0x58),
            segment_pill: Color32::from_rgb(0x63, 0x63, 0x66),
            scrim: 150,
            backdrop: Color32::from_rgb(0x2d, 0x2d, 0x2d),
            card_radius: 0.0,
            dock_gap: 4.0,
            control_radius: 4,
            button_radius: 4,
            window_radius: 6,
            filled_sliders: false,
            top_bar_h: 42.0,
            bottom_bar_h: 48.0,
            panel_w: 270.0,
            strip_w: 48.0,
            slider_row_h: 45.0,
            section_h: 57.0,
            film_h: 142.0,
        }
    }
}

impl Tokens {
    /// The phone / tablet (compact) look, as close to iOS's own dark appearance as egui allows:
    /// Apple's published dark-mode system colours (system blue, grouped backgrounds, separators,
    /// label greys), black behind photos as in Lightroom's mobile app.
    pub fn ios() -> Tokens {
        Tokens::ios_for(true)
    }

    /// The phone / tablet look in iOS's light or dark appearance.
    pub fn ios_for(dark: bool) -> Tokens {
        if dark { Tokens::ios_dark() } else { Tokens::ios_light() }
    }

    /// iOS's light appearance: its system colours (`systemBackground` white behind photos and bars,
    /// `secondarySystemBackground` for sheets and pages, system blue), the same roles as the dark ones.
    fn ios_light() -> Tokens {
        let rgb = Color32::from_rgb;
        Tokens {
            chrome: rgb(0xf2, 0xf2, 0xf7),
            backdrop: rgb(0xf2, 0xf2, 0xf7),
            canvas: rgb(0xff, 0xff, 0xff),
            grid_bg: rgb(0xff, 0xff, 0xff),
            cell: rgb(0xf2, 0xf2, 0xf7),
            cell_selected: rgb(0xff, 0xff, 0xff),
            divider: rgb(0xc6, 0xc6, 0xc8),
            inset: rgb(0xe5, 0xe5, 0xea),
            field: rgb(0xe5, 0xe5, 0xea),
            field_border: rgb(0xe5, 0xe5, 0xea),
            button: rgb(0xe5, 0xe5, 0xea),
            button_border: rgb(0xe5, 0xe5, 0xea),
            hover: rgb(0xd1, 0xd1, 0xd6),
            pressed: rgb(0xc7, 0xc7, 0xcc),
            tool_active: rgb(0xe5, 0xe5, 0xea),
            text: rgb(0x00, 0x00, 0x00),
            text_label: rgb(0x1c, 0x1c, 0x1e),
            text_dim: rgb(0x8e, 0x8e, 0x93),
            text_disabled: rgb(0xc7, 0xc7, 0xcc),
            icon: rgb(0x3c, 0x3c, 0x43),
            track: rgb(0xd1, 0xd1, 0xd6),
            thumb: rgb(0xff, 0xff, 0xff),
            thumb_hover: rgb(0xff, 0xff, 0xff),
            accent: rgb(0x00, 0x7a, 0xff),
            star: rgb(0x3c, 0x3c, 0x43),
            pick: rgb(0x1c, 0x1c, 0x1e),
            photo_star: rgb(0xe5, 0xe5, 0xea),
            photo_pick: rgb(0xff, 0xff, 0xff),
            reject: rgb(0xff, 0x3b, 0x30),
            caution: rgb(0xff, 0x95, 0x00),
            switch_off: rgb(0xe5, 0xe5, 0xea),
            switch_on: rgb(0x34, 0xc7, 0x59),
            segment_pill: rgb(0xff, 0xff, 0xff),
            scrim: 90,
            ..Tokens::default()
        }
    }

    /// iOS's dark appearance: Apple's dark-mode system colours.
    fn ios_dark() -> Tokens {
        let rgb = Color32::from_rgb;
        Tokens {
            chrome: rgb(0x1c, 0x1c, 0x1e),
            backdrop: rgb(0x1c, 0x1c, 0x1e),
            canvas: rgb(0x00, 0x00, 0x00),
            grid_bg: rgb(0x00, 0x00, 0x00),
            cell: rgb(0x1c, 0x1c, 0x1e),
            cell_selected: rgb(0x2c, 0x2c, 0x2e),
            divider: rgb(0x38, 0x38, 0x3a),
            inset: rgb(0x2c, 0x2c, 0x2e),
            field: rgb(0x2c, 0x2c, 0x2e),
            field_border: rgb(0x2c, 0x2c, 0x2e),
            button: rgb(0x2c, 0x2c, 0x2e),
            button_border: rgb(0x2c, 0x2c, 0x2e),
            hover: rgb(0x3a, 0x3a, 0x3c),
            pressed: rgb(0x48, 0x48, 0x4a),
            tool_active: rgb(0x3a, 0x3a, 0x3c),
            text: rgb(0xff, 0xff, 0xff),
            text_label: rgb(0xe5, 0xe5, 0xea),
            text_dim: rgb(0x8e, 0x8e, 0x93),
            text_disabled: rgb(0x48, 0x48, 0x4a),
            icon: rgb(0xe5, 0xe5, 0xea),
            track: rgb(0x48, 0x48, 0x4a),
            thumb: rgb(0xe5, 0xe5, 0xea),
            thumb_hover: rgb(0xff, 0xff, 0xff),
            accent: rgb(0x0a, 0x84, 0xff),
            star: rgb(0xe5, 0xe5, 0xea),
            pick: rgb(0xff, 0xff, 0xff),
            photo_star: rgb(0xe5, 0xe5, 0xea),
            photo_pick: rgb(0xff, 0xff, 0xff),
            reject: rgb(0xff, 0x45, 0x3a),
            caution: rgb(0xff, 0xd6, 0x0a),
            ..Tokens::default()
        }
    }

    /// Whether the UI is drawn dark now (a light desktop theme or the compact layout's light look: not).
    pub fn is_dark(ctx: &egui::Context) -> bool {
        ctx.data(|d| d.get_temp::<bool>(egui::Id::unique("lc-dark"))).unwrap_or(true)
    }

    /// The tokens of `kind`. Metrics are shared; the classic themes change only colours, the Studio
    /// ones shape too.
    pub fn for_kind(kind: ThemeKind) -> Tokens {
        let rgb = |v: u32| Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
        let base = Tokens::default();
        let tokens = match kind {
            ThemeKind::Charcoal => base,
            ThemeKind::Midnight => Tokens {
                chrome: rgb(0x1e1e1e),
                canvas: rgb(0x121212),
                grid_bg: rgb(0x080808),
                cell: rgb(0x121212),
                cell_selected: rgb(0x262626),
                skeleton: rgb(0x1d1d1d),
                divider: rgb(0x0e0e0e),
                inset: rgb(0x181818),
                field: rgb(0x161616),
                field_border: rgb(0x333333),
                button: rgb(0x191919),
                button_border: rgb(0x404040),
                hover: rgb(0x2e2e2e),
                pressed: rgb(0x343434),
                tool_active: rgb(0x343434),
                ..base
            },
            ThemeKind::Silver => Tokens {
                ring_active: rgb(0x141414),
                ring_inner: rgb(0xffffff),
                ring_selected: rgb(0x4a4a4a),
                chrome: rgb(0xe6e6e6),
                canvas: rgb(0xcfcfcf),
                grid_bg: rgb(0xd9d9d9),
                cell: rgb(0xcbcbcb),
                cell_selected: rgb(0xb4b4b4),
                skeleton: rgb(0xa6a6a6),
                divider: rgb(0xc4c4c4),
                inset: rgb(0xdcdcdc),
                field: rgb(0xf6f6f6),
                field_border: rgb(0xb8b8b8),
                button: rgb(0xf2f2f2),
                button_border: rgb(0xb0b0b0),
                hover: rgb(0xd2d2d2),
                pressed: rgb(0xc4c4c4),
                tool_active: rgb(0xcacaca),
                text: rgb(0x1c1c1c),
                text_label: rgb(0x383838),
                text_dim: rgb(0x6a6a6a),
                text_disabled: rgb(0xa2a2a2),
                icon: rgb(0x555555),
                track: rgb(0xa8a8a8),
                thumb: rgb(0x5e5e5e),
                thumb_hover: rgb(0x262626),
                accent: rgb(0x0a62d0),
                star: rgb(0x3a3a3a),
                pick: rgb(0x2a2a2a),
                reject: rgb(0xc83434),
                caution: rgb(0xb0761a),
                ..base
            },
            ThemeKind::Paper => Tokens {
                ring_active: rgb(0x141414),
                ring_inner: rgb(0xffffff),
                ring_selected: rgb(0x4a4a4a),
                chrome: rgb(0xfafafa),
                canvas: rgb(0xececec),
                grid_bg: rgb(0xf2f2f2),
                cell: rgb(0xe8e8e8),
                cell_selected: rgb(0xd2d2d2),
                skeleton: rgb(0xbcbcbc),
                divider: rgb(0xe0e0e0),
                inset: rgb(0xf0f0f0),
                field: rgb(0xffffff),
                field_border: rgb(0xcccccc),
                button: rgb(0xffffff),
                button_border: rgb(0xc6c6c6),
                hover: rgb(0xebebeb),
                pressed: rgb(0xdedede),
                tool_active: rgb(0xe2e2e2),
                text: rgb(0x161616),
                text_label: rgb(0x343434),
                text_dim: rgb(0x707070),
                text_disabled: rgb(0xababab),
                icon: rgb(0x585858),
                track: rgb(0xbdbdbd),
                thumb: rgb(0x606060),
                thumb_hover: rgb(0x202020),
                accent: rgb(0x0a62d0),
                star: rgb(0x3a3a3a),
                pick: rgb(0x2a2a2a),
                reject: rgb(0xc83434),
                caution: rgb(0xb0761a),
                ..base
            },
            ThemeKind::StudioDark => return Tokens::studio(true),
            ThemeKind::StudioLight => return Tokens::studio(false),
        };
        // the bars are the panels' colour: one surface, flush
        Tokens { backdrop: tokens.chrome, ..tokens }
    }

    /// The Studio design, after the server's admin page (`apps/lightcraft-server/admin/admin.css`):
    /// its neutral greys (a backdrop, white or near-black cards on it, a lighter fill for buttons
    /// and fields), its blue accent, capsule buttons, rounded fields, cards, menus and dialogs, and
    /// filled sliders. The photo's own canvas stays a quiet neutral so colours are judged fairly.
    fn studio(dark: bool) -> Tokens {
        let rgb = |v: u32| Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
        let shape = Tokens {
            card_radius: 12.0,
            dock_gap: 8.0,
            control_radius: 6,
            button_radius: 255,
            window_radius: 14,
            filled_sliders: true,
            strip_w: 52.0,
            ..Tokens::default()
        };
        if dark {
            Tokens {
                backdrop: rgb(0x111111),
                chrome: rgb(0x1e1e1e),
                canvas: rgb(0x1b1b1b),
                grid_bg: rgb(0x1e1e1e),
                cell: rgb(0x262626),
                cell_selected: rgb(0x283766),
                skeleton: rgb(0x303030),
                divider: rgb(0x111111),
                inset: rgb(0x262626),
                field: rgb(0x161616),
                field_border: rgb(0x444444),
                button: rgb(0x2c2c2c),
                button_border: rgb(0x2c2c2c),
                hover: rgb(0x393939),
                pressed: rgb(0x444444),
                tool_active: rgb(0x323232),
                text: rgb(0xf2f2f2),
                text_label: rgb(0xdbdbdb),
                text_dim: rgb(0x8f8f8f),
                text_disabled: rgb(0x575757),
                icon: rgb(0xafafaf),
                track: rgb(0x444444),
                thumb: rgb(0xdbdbdb),
                thumb_hover: rgb(0xffffff),
                accent: rgb(0x4f74fc),
                star: rgb(0xdbdbdb),
                pick: rgb(0xf2f2f2),
                reject: rgb(0xe0412d),
                caution: rgb(0xf68511),
                switch_off: rgb(0x444444),
                switch_on: rgb(0x4f74fc),
                segment_pill: rgb(0x444444),
                scrim: 153,
                ..shape
            }
        } else {
            Tokens {
                backdrop: rgb(0xebebeb),
                chrome: rgb(0xffffff),
                canvas: rgb(0xf7f7f7),
                grid_bg: rgb(0xffffff),
                cell: rgb(0xf3f3f3),
                cell_selected: rgb(0xdfe7ff),
                skeleton: rgb(0xd8d8d8),
                // (a light grid: the rings are dark, as Silver's and Paper's)
                ring_active: rgb(0x141414),
                ring_inner: rgb(0xffffff),
                ring_selected: rgb(0x4a4a4a),
                divider: rgb(0xebebeb),
                inset: rgb(0xf3f3f3),
                field: rgb(0xffffff),
                field_border: rgb(0xd5d5d5),
                button: rgb(0xebebeb),
                button_border: rgb(0xebebeb),
                hover: rgb(0xe1e1e1),
                pressed: rgb(0xd5d5d5),
                tool_active: rgb(0xe9e9e9),
                text: rgb(0x131313),
                text_label: rgb(0x292929),
                text_dim: rgb(0x6e6e6e),
                text_disabled: rgb(0xb1b1b1),
                icon: rgb(0x505050),
                track: rgb(0xdadada),
                thumb: rgb(0x3d3d3d),
                thumb_hover: rgb(0x131313),
                accent: rgb(0x3b63fb),
                star: rgb(0x2c2c2c),
                pick: rgb(0x131313),
                reject: rgb(0xd73220),
                caution: rgb(0xc95f00),
                switch_off: rgb(0xd5d5d5),
                switch_on: rgb(0x3b63fb),
                segment_pill: rgb(0xffffff),
                scrim: 102,
                ..shape
            }
        }
    }

    /// Whether docked panels are cards floating on the backdrop (the Studio themes).
    pub fn cards(&self) -> bool {
        self.card_radius > 0.0
    }

    pub fn get(ctx: &egui::Context) -> Tokens {
        ctx.data(|d| d.get_temp::<Tokens>(egui::Id::NULL)).unwrap_or_default()
    }
    pub fn font(&self, size: f32) -> FontId {
        FontId::proportional(size)
    }
    pub fn semibold(&self, size: f32) -> FontId {
        FontId::new(size, FontFamily::Name(FONT_SEMIBOLD.into()))
    }
}

pub fn install_fonts(ctx: &egui::Context) {
    install_fonts_with_chinese(ctx, None);
}

/// Install the browser's separately downloaded Chinese face alongside the embedded faces.
pub fn install_fonts_with_chinese(ctx: &egui::Context, chinese: Option<&Arc<FontData>>) {
    ctx.set_fonts(font_definitions_with_chinese(lightcraft_engine::CRAFT_FONTS, chinese));
}

/// Inter remains the default UI face. Egui's default faces and craft-fonts cover other scripts;
/// the browser's separate Chinese face precedes Japanese faces within the CJK fallback list.
/// Without craft-fonts or that separate face, CJK text shows boxes.
pub fn font_definitions(craft: &'static [lightcraft_engine::CraftFont]) -> FontDefinitions {
    font_definitions_with_chinese(craft, None)
}

/// The web build keeps the large Simplified Chinese face outside the size-limited WASM module.
/// Prefer it for Chinese UI text, including Traditional Chinese until it has its own face.
pub fn font_definitions_with_chinese(craft: &'static [lightcraft_engine::CraftFont], chinese: Option<&Arc<FontData>>) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert("Inter".into(), Arc::new(FontData::from_static(include_bytes!("../../../assets/fonts/Inter-Regular.ttf"))));
    fonts.font_data.insert("Inter-SemiBold".into(), Arc::new(FontData::from_static(include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf"))));
    // Craft-fonts faces in preference order for a family drawn in `style`.
    let fallback = |style: &str| {
        lightcraft_engine::fonts::ui_fallback(craft, crate::i18n::language().script(), style)
            .into_iter()
            .map(craft_font_name)
            .collect::<Vec<String>>()
    };
    let (mut regular, mut bold) = (fallback("Regular"), fallback("Bold"));
    for name in regular.iter().chain(bold.iter()) {
        if let Some(font) = craft.iter().find(|font| &craft_font_name(font) == name) {
            fonts.font_data.insert(name.clone(), Arc::new(FontData::from_static(font.bytes)));
        }
    }
    // A variable face holds every weight in its one file: strong text draws it heavier, from the
    // same bytes. A face with one fixed weight stays as it is.
    for name in &mut bold {
        let Some(font) = craft.iter().find(|font| &craft_font_name(font) == name) else { continue };
        let Some(heavier) = strong_weight(font.bytes) else { continue };
        *name = format!("{name} strong");
        fonts.font_data.insert(name.clone(), Arc::new(heavier));
    }
    let script = crate::i18n::language().script();
    let prefer_chinese = chinese.is_some() && matches!(script, "Hans" | "Hant");
    if let Some(font) = chinese {
        fonts.font_data.insert(WEB_CHINESE_FONT.into(), font.clone());
        if prefer_chinese {
            regular.insert(0, WEB_CHINESE_FONT.into());
            bold.insert(0, WEB_CHINESE_FONT.into());
        } else {
            regular.push(WEB_CHINESE_FONT.into());
            bold.push(WEB_CHINESE_FONT.into());
        }
    }
    let defaults: Vec<String> = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut prop = vec!["Inter".to_string()];
    prop.extend(defaults.iter().cloned());
    prop.extend(regular);
    fonts.families.insert(FontFamily::Proportional, prop);
    let mut semi = vec!["Inter-SemiBold".to_string()];
    semi.extend(defaults);
    semi.extend(bold);
    fonts.families.insert(FontFamily::Name(FONT_SEMIBOLD.into()), semi);
    let mono = fonts.families.entry(FontFamily::Monospace).or_default();
    let mut mono_fallback = fallback("Regular");
    if prefer_chinese {
        mono_fallback.insert(0, WEB_CHINESE_FONT.into());
    }
    if chinese.is_some() && !prefer_chinese {
        mono_fallback.push(WEB_CHINESE_FONT.into());
    }
    mono.extend(mono_fallback);
    fonts
}

/// The font families used by this app instance, including the browser's separately loaded face.
pub fn font_credits(chinese_loaded: bool) -> String {
    let mut families = vec!["Inter"];
    for f in lightcraft_engine::CRAFT_FONTS {
        if !families.contains(&f.family) {
            families.push(f.family);
        }
    }
    if chinese_loaded && !families.contains(&"Noto Sans CJK SC") {
        families.push("Noto Sans CJK SC");
    }
    families.join(" / ")
}

/// The weight of strong text in a variable face, to go with Inter SemiBold.
const STRONG_WEIGHT: f32 = 600.0;

/// `bytes` as a face drawn at [`STRONG_WEIGHT`], when it is a variable font whose weight axis goes
/// heavier than the weight it draws at by default. The bytes are borrowed, not copied.
fn strong_weight(bytes: &'static [u8]) -> Option<FontData> {
    let face = FontData::from_static(bytes);
    let axis = face.variation_axes().into_iter().find(|axis| axis.tag.to_be_bytes() == *b"wght")?;
    let weight = STRONG_WEIGHT.min(axis.range.max);
    if weight.partial_cmp(&axis.default) != Some(std::cmp::Ordering::Greater) {
        return None;
    }
    let tweak = egui::FontTweak { coords: egui::epaint::text::VariationCoords::new([(axis.tag, weight)]), ..Default::default() };
    Some(face.tweak(tweak))
}

fn craft_font_name(f: &lightcraft_engine::CraftFont) -> String {
    format!("craft-fonts {} {}", f.family, f.style)
}

/// Points one mouse-wheel notch (a line) scrolls.
pub const WHEEL_LINE_POINTS: f32 = 100.0;

/// Share of its visible size one mouse-wheel notch scrolls the photo grid and the filmstrip (Lightroom
/// Classic: three notches move a photo from one edge to the other, at any window size).
pub const WHEEL_STRIP_SHARE: f32 = 1.0 / 3.0;

/// Zoom per wheel point (`exp(speed × points)`): egui's 1/200 at its stock 40-point notch, rescaled so
/// one notch still zooms the same amount now that it scrolls [`WHEEL_LINE_POINTS`].
pub const WHEEL_ZOOM_PER_POINT: f32 = 40.0 / 200.0 / WHEEL_LINE_POINTS;

fn theme_id() -> egui::Id {
    egui::Id::unique("lightcraft-theme")
}

/// Whether the compact look is applied, and in which appearance (dark).
fn compact_id() -> egui::Id {
    egui::Id::unique("lc-styled")
}

/// The theme `ctx` is styled with (none before the first [`apply_kind`]).
pub fn current(ctx: &egui::Context) -> Option<ThemeKind> {
    ctx.data(|d| d.get_temp::<ThemeKind>(theme_id()))
}

/// Windows only: tell the window its theme again, the first time it has focus. A first theme that
/// reaches a focused window as it comes up changes the title's colour but not the caption's, so
/// with LightCraft dark on a light system the title is white on a light caption (it looks blank),
/// and light on dark is dark on dark, until focus next moves (#3381). The same command repaints
/// the caption once the window is up. A window that opens without focus shows the right colours
/// from the start.
pub fn refresh_window_on_first_focus(ctx: &egui::Context) {
    let done = egui::Id::unique("lightcraft-window-theme-refreshed");
    if !cfg!(target_os = "windows") || !ctx.input(|i| i.focused) || ctx.data(|d| d.get_temp::<bool>(done)).is_some() {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(done, true));
    let theme = match ctx.theme() {
        egui::Theme::Dark => egui::SystemTheme::Dark,
        egui::Theme::Light => egui::SystemTheme::Light,
    };
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(theme));
}

/// Style `ctx` with the default theme.
pub fn apply(ctx: &egui::Context) {
    apply_kind(ctx, ThemeKind::default());
}

/// Style `ctx` with `kind` (the desktop layout). The visuals go to both of egui's styles, so egui
/// following the system's dark/light setting on its own never swaps in its stock look.
pub fn apply_kind(ctx: &egui::Context, kind: ThemeKind) {
    let t = Tokens::for_kind(kind);
    let dark = kind.is_dark();
    ctx.data_mut(|d| {
        d.insert_temp(theme_id(), kind);
        d.remove::<bool>(compact_id());
    });
    apply_tokens(ctx, t, dark);
}

/// The compact layout's look: iOS's (`Tokens::ios_for`, larger type, borderless rounded controls,
/// 44 pt rows) in its light or dark appearance. Cheap to call every frame: it only restyles when
/// the appearance changes or the desktop theme was applied in between.
pub fn apply_compact(ctx: &egui::Context, dark: bool) {
    if ctx.data(|d| d.get_temp::<bool>(compact_id())) == Some(dark) {
        return;
    }
    ctx.data_mut(|d| {
        // none of the desktop themes is shown: the next `apply_kind` restyles
        d.remove::<ThemeKind>(theme_id());
        d.insert_temp(compact_id(), dark);
    });
    let t = Tokens::ios_for(dark);
    apply_tokens(ctx, t, dark);
    ctx.all_styles_mut(|s| {
        let v = &mut s.visuals;
        v.window_corner_radius = CornerRadius::same(13);
        v.menu_corner_radius = CornerRadius::same(13);
        v.window_stroke = Stroke::NONE;
        v.override_text_color = Some(t.text);
        let w = &mut v.widgets;
        for wv in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            wv.corner_radius = CornerRadius::same(9);
            wv.fg_stroke = Stroke::new(1.0, t.text);
        }
        w.inactive.bg_stroke = Stroke::NONE;
        w.hovered.bg_stroke = Stroke::NONE;
        w.active.bg_stroke = Stroke::NONE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, t.divider);
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(14.0, 8.0);
        s.spacing.interact_size.y = crate::TOUCH_ROW_H;
        s.text_styles.insert(egui::TextStyle::Body, FontId::proportional(16.0));
        s.text_styles.insert(egui::TextStyle::Button, FontId::proportional(16.0));
        s.text_styles.insert(egui::TextStyle::Small, FontId::proportional(13.0));
        s.text_styles.insert(egui::TextStyle::Heading, FontId::new(17.0, FontFamily::Name(FONT_SEMIBOLD.into())));
        // (panels slide, switches and tiles fade over this: iOS's quick-but-visible quarter second)
        s.animation_time = 0.25;
    });
}

/// The look both layouts share: `t`'s colours on egui's dark or light visuals, the desktop's metrics.
fn apply_tokens(ctx: &egui::Context, t: Tokens, dark: bool) {
    // Keep photo zoom shortcuts from resizing egui itself.
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    // A mouse wheel notch scrolls 100 points (egui's default 40 took 50+ notches through an open
    // Edit panel; Lightroom moves about this much per notch). Trackpads report points and are
    // unaffected.
    // A modifier-wheel (and the loupe's plain-wheel) zoom notch stays about 1.22x, as it was at 40 points.
    ctx.options_mut(|o| {
        o.input_options.line_scroll_speed = WHEEL_LINE_POINTS;
        o.input_options.scroll_zoom_speed = WHEEL_ZOOM_PER_POINT;
    });
    ctx.data_mut(|d| {
        d.insert_temp(egui::Id::NULL, t);
        d.insert_temp(egui::Id::unique("lc-dark"), dark);
    });
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    v.panel_fill = t.chrome;
    v.window_fill = t.chrome;
    v.extreme_bg_color = t.field;
    v.faint_bg_color = t.inset;
    v.window_stroke = Stroke::new(1.0, t.button_border);
    v.window_corner_radius = CornerRadius::same(t.window_radius);
    // (a menu is smaller than a dialog: a little less round)
    v.menu_corner_radius = CornerRadius::same(t.window_radius.min(10));
    v.selection.bg_fill = t.accent.gamma_multiply(0.6);
    v.selection.stroke = Stroke::new(1.0, t.accent);
    v.override_text_color = Some(t.text_label);
    let (popup, window) = if dark { (140, 160) } else { (50, 60) };
    v.popup_shadow = egui::epaint::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(popup) };
    v.window_shadow = egui::epaint::Shadow { offset: [0, 8], blur: 30, spread: 0, color: Color32::from_black_alpha(window) };
    let w = &mut v.widgets;
    craft_ui::theme::WidgetPalette { noninteractive: t.chrome, inactive: t.button, hovered: t.hover, active: t.pressed, open: t.hover }.apply_to(
        w,
        CornerRadius::same(t.control_radius),
        Stroke::new(1.0, t.text_label),
    );
    w.noninteractive.bg_stroke = Stroke::new(1.0, t.divider);
    w.inactive.bg_stroke = Stroke::new(1.0, t.button_border);
    if t.cards() {
        // (egui fills a focused window's title bar with this: Studio's dialogs are one surface,
        // their title on it as on the admin page's)
        w.open.weak_bg_fill = t.chrome;
    }
    ctx.set_visuals_of(egui::Theme::Dark, v.clone());
    ctx.set_visuals_of(egui::Theme::Light, v);
    ctx.set_theme(if dark { egui::Theme::Dark } else { egui::Theme::Light });
    let animation_time = crate::motion::animation_time(crate::motion::reduced(ctx));
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(6.0, 4.0);
        // (capsule buttons need a little more room at their ends)
        s.spacing.button_padding = egui::vec2(if t.button_radius > 12 { 12.0 } else { 8.0 }, 3.0);
        s.spacing.interact_size.y = 22.0;
        s.text_styles.insert(egui::TextStyle::Body, FontId::proportional(13.0));
        s.text_styles.insert(egui::TextStyle::Button, FontId::proportional(13.0));
        s.text_styles.insert(egui::TextStyle::Small, FontId::proportional(11.0));
        s.text_styles.insert(egui::TextStyle::Heading, FontId::new(16.0, FontFamily::Name(FONT_SEMIBOLD.into())));
        s.animation_time = animation_time;
        // Captions and headings are not text to select (#1885); text meant for copying opts in
        // with `Label::selectable(true)`.
        s.interaction.selectable_labels = false;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::button::contrast;
    use crate::i18n::{Locale, set_language};

    /// The selection ring is a mark on the grid: 3:1 or more against what it is drawn over, in
    /// every theme. The active photo's ring reads on the grid and on a selected or unselected
    /// square-grid cell; the other selected photos' ring on the grid.
    #[test]
    fn selection_rings_stand_out_from_the_grid_in_every_theme() {
        for kind in ThemeKind::ALL {
            let t = Tokens::for_kind(kind);
            for (what, surface) in [("grid", t.grid_bg), ("cell", t.cell), ("selected cell", t.cell_selected)] {
                assert!(contrast(t.ring_active, surface) >= 3.0, "{kind:?}: active ring on the {what}: {:.2}", contrast(t.ring_active, surface));
            }
            // the selected ring also sits on a selected cell (square grid, filmstrip), label-tinted or not
            let mut selected_cells = vec![("grid", t.grid_bg), ("selected cell", t.cell_selected)];
            for label in lightcraft_catalog::ColorLabel::ALL {
                selected_cells.push(("labelled selected cell", label_background(t.cell_selected, Some(label), true)));
            }
            for (what, surface) in selected_cells {
                assert!(
                    contrast(t.ring_selected, surface) >= 3.0,
                    "{kind:?}: selected ring on the {what}: {:.2}",
                    contrast(t.ring_selected, surface)
                );
            }
            // the thin inner line of the active ring is the ring's opposite: it parts the ring from the photo's edge
            assert!(contrast(t.ring_inner, t.ring_active) >= 3.0, "{kind:?}: inner line against the active ring");
        }
    }

    /// The `SetTheme(Light)` commands one frame of `ctx` sends the window, with or without
    /// [`refresh_window_on_first_focus`] in it.
    #[cfg(target_os = "windows")]
    fn light_theme_commands(ctx: &egui::Context, focused: bool, refresh: bool) -> usize {
        let raw = egui::RawInput { focused, ..Default::default() };
        let mut out = ctx.run_ui(raw, |ui| {
            if refresh {
                refresh_window_on_first_focus(ui.ctx());
            }
        });
        out.textures_delta.clear();
        let commands = out.viewport_output.remove(&egui::ViewportId::ROOT).map(|v| v.commands).unwrap_or_default();
        commands.iter().filter(|c| matches!(c, egui::ViewportCommand::SetTheme(egui::SystemTheme::Light))).count()
    }

    /// #3381: egui sends the theme with the first frame, and the window hears it once more the
    /// first time it has focus, not on every later focus.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_window_hears_its_theme_again_the_first_time_it_has_focus() {
        let ctx = egui::Context::default();
        apply_kind(&ctx, ThemeKind::Silver);
        let sent = |focused: bool| light_theme_commands(&ctx, focused, true);
        assert_eq!(sent(false), 1, "egui's own, with the first frame");
        assert_eq!(sent(false), 0, "no focus yet");
        assert_eq!(sent(true), 1, "the first frame with focus");
        assert_eq!(sent(true), 0, "still focused");
        assert_eq!(sent(false), 0, "focus lost");
        assert_eq!(sent(true), 0, "focus back: Windows repaints this by itself");
    }

    /// #3381: a window that has focus from its very first frame hears the theme once more in that
    /// frame, on top of egui's own command. (In the app the first frame never gets here: `ui`
    /// returns before the fonts are ready, so egui's command always goes a frame earlier.)
    #[cfg(target_os = "windows")]
    #[test]
    fn a_window_focused_from_its_first_frame_hears_its_theme_again_in_that_frame() {
        let first_frame = |refresh: bool| {
            let ctx = egui::Context::default();
            apply_kind(&ctx, ThemeKind::Silver);
            light_theme_commands(&ctx, true, refresh)
        };
        assert_eq!(first_frame(true), first_frame(false) + 1);
    }

    /// Every theme scrolls 100 points a wheel notch, and a zoom notch stays egui's stock ~1.22x
    /// (`exp(40 / 200)`) instead of growing with the longer scroll.
    #[test]
    fn a_wheel_notch_scrolls_further_but_zooms_as_before_in_every_theme() {
        for kind in [ThemeKind::Charcoal, ThemeKind::Midnight, ThemeKind::Silver, ThemeKind::Paper] {
            let ctx = egui::Context::default();
            apply_kind(&ctx, kind);
            let (line, zoom) = ctx.options(|o| (o.input_options.line_scroll_speed, o.input_options.scroll_zoom_speed));
            assert_eq!(line, WHEEL_LINE_POINTS, "{kind:?}");
            assert!(((zoom * line).exp() - (40.0_f32 / 200.0).exp()).abs() < 1e-4, "{kind:?}: a notch zooms {}", (zoom * line).exp());
        }
    }

    /// Drag the pointer across `label` from end to end, press Copy, and return what egui copied.
    fn drag_and_copy(label: impl Fn() -> egui::Label) -> Option<String> {
        let ctx = egui::Context::default();
        apply_kind(&ctx, ThemeKind::default());
        let frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0))),
                events,
                ..Default::default()
            };
            let mut rect = egui::Rect::NOTHING;
            let mut out = ctx.run_ui(input, |ui| rect = ui.add(label()).rect);
            out.textures_delta.clear();
            (out.platform_output.commands, rect)
        };
        let (_, rect) = frame(vec![]);
        let (from, to) = (rect.left_center() + egui::vec2(1.0, 0.0), rect.right_center() - egui::vec2(1.0, 0.0));
        let button =
            |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        let mut commands = Vec::new();
        for events in [
            vec![egui::Event::PointerMoved(from)],
            vec![button(from, true)],
            vec![egui::Event::PointerMoved(to)],
            vec![button(to, false)],
            vec![egui::Event::Copy],
        ] {
            commands.extend(frame(events).0);
        }
        commands.into_iter().find_map(|c| if let egui::OutputCommand::CopyText(text) = c { Some(text) } else { None })
    }

    /// #1885: a panel caption is not text to select, as in Lightroom; text a dialog offers for
    /// copying (a path) opts in and still copies.
    #[test]
    fn static_labels_cannot_be_drag_selected_but_opted_in_text_can() {
        assert_eq!(drag_and_copy(|| egui::Label::new("Exposure")), None, "a plain label was selected and copied");
        assert_eq!(drag_and_copy(|| egui::Label::new("/Users/me/Pictures").selectable(true)).as_deref(), Some("/Users/me/Pictures"));
    }

    /// #736: the release input must carry Thai, not silently skip the check with an older pin.
    /// Exercise the Thai characters of the reported folder name through every egui family.
    #[test]
    fn thai_folder_name_has_glyphs_in_every_ui_family() {
        folder_name_has_glyphs_in_every_ui_family("Thai", "Studio34 ถ่ายภาพงานแต่งงาน");
    }

    /// #1915: Hebrew folder names drew as boxes. The release input carries Noto Sans Hebrew, and
    /// every egui family reaches it (letters, final forms, maqaf, geresh and gershayim, niqqud).
    /// No ₪ here: Inter and Hack draw it before the Hebrew face, and Hack also holds monospace's
    /// replacement glyph, where `has_glyph` answers false (the engine test checks ₪ in the face).
    #[test]
    fn hebrew_folder_name_has_glyphs_in_every_ui_family() {
        folder_name_has_glyphs_in_every_ui_family("Hebr", "תמונות טנזניה 2024 ךםןףץ ־ ׳ ״ שָׁלוֹם");
    }

    /// The craft-fonts face for `script` is in every UI family and draws the non-ASCII
    /// characters of `name` in each of them.
    fn folder_name_has_glyphs_in_every_ui_family(script: &str, name: &str) {
        if lightcraft_engine::CRAFT_FONTS.is_empty() {
            lightcraft_testkit::skip!(Fonts, "built without CRAFT_FONTS_DIR: no craft-fonts to check");
            return;
        }
        let face = lightcraft_engine::CRAFT_FONTS.iter().find(|f| f.covers(script)).unwrap_or_else(|| panic!("font input includes {script}"));
        set_language(Locale::En);
        let definitions = font_definitions(lightcraft_engine::CRAFT_FONTS);
        let face_name = craft_font_name(face);
        assert!(definitions.font_data.contains_key(&face_name));
        // (The strong family has the face's heavier twin instead when it is a variable font.)
        let strong = format!("{face_name} strong");
        for family in [FontFamily::Proportional, FontFamily::Name(FONT_SEMIBOLD.into()), FontFamily::Monospace] {
            let names = definitions.families.get(&family).expect("UI font family");
            assert!(names.contains(&face_name) || (family == semibold_family() && names.contains(&strong)), "{family:?} falls back on {face_name}");
        }
        let ctx = egui::Context::default();
        ctx.set_fonts(definitions);
        let mut frame = ctx.run_ui(egui::RawInput::default(), |_| {});
        frame.textures_delta.clear();
        ctx.fonts_mut(|fonts| {
            for family in [FontFamily::Proportional, FontFamily::Name(FONT_SEMIBOLD.into()), FontFamily::Monospace] {
                let id = FontId::new(13.0, family);
                // Check the non-ASCII portion; egui 0.36's has_glyph reports false for characters
                // in the replacement glyph's own face (including normal monospace Latin).
                for ch in name.chars().filter(|ch| !ch.is_ascii()) {
                    assert!(fonts.has_glyph(&id, ch), "{id:?} has {ch} (U+{:04X})", ch as u32);
                }
            }
        });
    }

    #[test]
    fn native_chinese_face_falls_back_after_default_faces() {
        static FACES: &[lightcraft_engine::CraftFont] = &[
            lightcraft_engine::CraftFont {
                family: "BIZ UDPGothic",
                style: "Regular",
                scripts: &["Jpan", "Latn"],
                bytes: include_bytes!("../../../assets/fonts/Inter-Regular.ttf"),
            },
            lightcraft_engine::CraftFont {
                family: "Noto Sans CJK SC",
                style: "Regular",
                scripts: &["Hans", "Latn"],
                bytes: include_bytes!("../../../assets/fonts/Inter-Regular.ttf"),
            },
        ];
        set_language(Locale::ZhHans);
        let definitions = font_definitions(FACES);
        let defaults = FontDefinitions::default();
        let default_prop = defaults.families.get(&FontFamily::Proportional).expect("default proportional fonts");
        let chinese = "craft-fonts Noto Sans CJK SC Regular";
        for (family, primary) in [(FontFamily::Proportional, "Inter"), (FontFamily::Name(FONT_SEMIBOLD.into()), "Inter-SemiBold")] {
            let names = definitions.families.get(&family).expect("UI font family");
            assert_eq!(names.first().map(String::as_str), Some(primary));
            assert_eq!(names.get(1), default_prop.first());
            assert!(names.iter().position(|name| name == chinese).is_some_and(|position| position > default_prop.len()));
        }
        let mono = definitions.families.get(&FontFamily::Monospace).expect("monospace font family");
        let default_mono = defaults.families.get(&FontFamily::Monospace).expect("default monospace fonts");
        assert_eq!(mono.first(), default_mono.first());
        assert!(mono.iter().position(|name| name == chinese).is_some_and(|position| position >= default_mono.len()));
        set_language(Locale::En);
    }

    #[test]
    fn separate_web_chinese_face_is_available_in_every_ui_family() {
        // Simulate the WASM build, which embeds only the Japanese face. The Chinese face arrives
        // as a separate file and must precede that face when the UI uses Chinese.
        static JAPANESE: &[lightcraft_engine::CraftFont] = &[lightcraft_engine::CraftFont {
            family: "BIZ UDPGothic",
            style: "Regular",
            scripts: &["Jpan", "Latn"],
            bytes: include_bytes!("../../../assets/fonts/Inter-Regular.ttf"),
        }];
        let embedded = lightcraft_engine::CRAFT_FONTS.iter().find(|font| font.family == "Noto Sans CJK SC" && font.style == "Regular");
        let fallback: &'static [u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
        let source = embedded.map_or(fallback, |font| font.bytes);
        let chinese = Arc::new(FontData::from_static(source));
        set_language(Locale::ZhHans);
        let definitions = font_definitions_with_chinese(JAPANESE, Some(&chinese));
        let default_count = FontDefinitions::default().families.get(&FontFamily::Proportional).map_or(0, Vec::len);
        for (family, primary) in [(FontFamily::Proportional, "Inter"), (FontFamily::Name(FONT_SEMIBOLD.into()), "Inter-SemiBold")] {
            let names = definitions.families.get(&family).expect("UI font family");
            assert_eq!(names.first().map(String::as_str), Some(primary));
            assert_eq!(names.get(1 + default_count).map(String::as_str), Some(WEB_CHINESE_FONT));
        }
        assert!(definitions.families.get(&FontFamily::Monospace).is_some_and(|names| names.contains(&WEB_CHINESE_FONT.to_string())));

        if embedded.is_some() {
            let ctx = egui::Context::default();
            ctx.set_fonts(definitions);
            let mut frame = ctx.run_ui(egui::RawInput::default(), |_| {});
            frame.textures_delta.clear();
            ctx.fonts_mut(|fonts| {
                for family in [FontFamily::Proportional, FontFamily::Name(FONT_SEMIBOLD.into()), FontFamily::Monospace] {
                    let id = FontId::new(13.0, family);
                    assert!("简体中文字".chars().all(|ch| fonts.has_glyph(&id, ch)), "{id:?}");
                }
            });
        }

        set_language(Locale::Ja);
        let japanese = font_definitions_with_chinese(JAPANESE, Some(&chinese));
        let names = japanese.families.get(&FontFamily::Proportional).expect("proportional fonts");
        assert_eq!(names.get(1 + default_count).map(String::as_str), Some("craft-fonts BIZ UDPGothic Regular"));
        assert_eq!(names.get(2 + default_count).map(String::as_str), Some(WEB_CHINESE_FONT));
        set_language(Locale::En);
    }

    const ARABIC_WORD: &str = "الصور";

    fn semibold_family() -> FontFamily {
        FontFamily::Name(FONT_SEMIBOLD.into())
    }

    /// The width of `text` in `family` at the body size, and the ink its glyphs put in the font
    /// atlas (summed coverage), with `definitions` installed.
    fn width_and_ink(definitions: FontDefinitions, text: &str, family: FontFamily) -> (f32, u64) {
        let ctx = egui::Context::default();
        ctx.set_fonts(definitions);
        let mut frame = ctx.run_ui(egui::RawInput::default(), |_| {});
        frame.textures_delta.clear();
        ctx.fonts_mut(|fonts| {
            let galley = fonts.layout_no_wrap(text.into(), FontId::new(13.0, family), Color32::WHITE);
            let atlas = fonts.image();
            let mut ink = 0_u64;
            for glyph in galley.rows.iter().flat_map(|row| row.glyphs.iter()) {
                let (min, max) = (glyph.uv_rect.min, glyph.uv_rect.max);
                for y in min[1]..max[1] {
                    for x in min[0]..max[0] {
                        ink += u64::from(atlas[(usize::from(x), usize::from(y))].a());
                    }
                }
            }
            (galley.size().x, ink)
        })
    }

    /// The craft-fonts face for Arabic, when it is a variable font with a weight axis.
    fn variable_arabic_face() -> Option<&'static lightcraft_engine::CraftFont> {
        let face = lightcraft_engine::CRAFT_FONTS.iter().find(|font| font.covers("Arab"))?;
        FontData::from_static(face.bytes).variation_axes().iter().any(|axis| axis.tag.to_be_bytes() == *b"wght").then_some(face)
    }

    /// Strong text in a script whose fallback face is a variable font is really heavier: an Arabic
    /// tab name used to be drawn at regular weight beside a bold Latin one.
    #[test]
    fn strong_arabic_text_is_heavier_than_regular_with_a_variable_face() {
        // Given a build with craft-fonts whose Arabic face has a weight axis
        if variable_arabic_face().is_none() {
            eprintln!("skipped: built without a variable-weight craft-fonts face for Arabic");
            return;
        }
        set_language(Locale::En);
        // When an Arabic word is laid out regular and strong at the same size
        let (regular_width, regular_ink) = width_and_ink(font_definitions(lightcraft_engine::CRAFT_FONTS), ARABIC_WORD, FontFamily::Proportional);
        let (strong_width, strong_ink) = width_and_ink(font_definitions(lightcraft_engine::CRAFT_FONTS), ARABIC_WORD, semibold_family());
        eprintln!("{ARABIC_WORD}: regular {regular_width} px, ink {regular_ink}; strong {strong_width} px, ink {strong_ink}");
        // Then the strong one is wider and puts down more ink
        assert!(strong_width > regular_width, "strong Arabic is wider than regular: strong {strong_width} px, regular {regular_width} px");
        assert!(strong_ink as f64 > regular_ink as f64 * 1.05, "strong Arabic has more ink than regular: strong {strong_ink}, regular {regular_ink}");
    }

    /// The heavier face is for strong text only: regular and monospace text keep the face as the
    /// font file has it, and Latin text keeps Inter in both weights.
    #[test]
    fn regular_text_and_latin_are_unchanged_by_the_strong_variable_face() {
        // Given a build with craft-fonts whose Arabic face has a weight axis
        let Some(arabic) = variable_arabic_face() else {
            eprintln!("skipped: built without a variable-weight craft-fonts face for Arabic");
            return;
        };
        set_language(Locale::En);
        // When the UI builds its fonts
        let definitions = font_definitions(lightcraft_engine::CRAFT_FONTS);
        // Then the regular Arabic face is the font file untouched, and the only Arabic face of
        // the regular and monospace families
        let name = craft_font_name(arabic);
        assert_eq!(definitions.font_data.get(&name).map(|data| &data.tweak), Some(&egui::FontTweak::default()));
        let plain_weight = egui::epaint::text::VariationCoords::default();
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let names = definitions.families.get(&family).expect("UI font family");
            assert!(names.contains(&name), "{family:?} falls back on {name}");
            for other in names.iter().filter(|other| **other != name) {
                let coords = definitions.font_data.get(other).map(|data| data.tweak.coords.clone()).unwrap_or_default();
                assert_eq!(coords, plain_weight, "{family:?}: {other} is drawn at the weight its file has");
            }
        }
        // And regular Arabic text is as wide as with that face alone after Inter
        let mut plain = FontDefinitions::default();
        plain.font_data.insert("Inter".into(), Arc::new(FontData::from_static(include_bytes!("../../../assets/fonts/Inter-Regular.ttf"))));
        plain.font_data.insert("Arabic".into(), Arc::new(FontData::from_static(arabic.bytes)));
        plain.families.insert(FontFamily::Proportional, vec!["Inter".into(), "Arabic".into()]);
        let (width, ink) = width_and_ink(definitions.clone(), ARABIC_WORD, FontFamily::Proportional);
        assert_eq!((width, ink), width_and_ink(plain, ARABIC_WORD, FontFamily::Proportional));
        // And Latin text, strong and regular, is as it is without craft-fonts
        for family in [FontFamily::Proportional, semibold_family()] {
            assert_eq!(
                width_and_ink(definitions.clone(), "Library", family.clone()),
                width_and_ink(font_definitions(&[]), "Library", family.clone()),
                "{family:?}"
            );
        }
        let (regular, _) = width_and_ink(definitions.clone(), "Library", FontFamily::Proportional);
        let (strong, _) = width_and_ink(definitions, "Library", semibold_family());
        assert!(strong > regular, "strong Latin stays wider than regular: {strong} px, {regular} px");
    }

    /// A face with one fixed weight is registered once: nothing heavier can be asked of it. Without
    /// craft-fonts there is nothing to register at all.
    #[test]
    fn a_static_face_has_no_strong_twin() {
        // Given a face without a weight axis for another script
        static FACES: &[lightcraft_engine::CraftFont] = &[lightcraft_engine::CraftFont {
            family: "Static Sans",
            style: "Regular",
            scripts: &["Thai"],
            bytes: include_bytes!("../../../assets/fonts/Inter-Regular.ttf"),
        }];
        set_language(Locale::En);
        for craft in [FACES, &[]] {
            // When the UI builds its fonts
            let definitions = font_definitions(craft);
            // Then no face is drawn at another weight than its file has, and the strong family
            // holds what the regular one does after Inter
            assert!(definitions.font_data.values().all(|data| data.tweak.coords == egui::epaint::text::VariationCoords::default()));
            let regular = definitions.families.get(&FontFamily::Proportional).expect("regular family");
            let strong = definitions.families.get(&semibold_family()).expect("strong family");
            assert_eq!(regular.get(1..), strong.get(1..));
            assert_eq!(definitions.font_data.len(), FontDefinitions::default().font_data.len() + 2 + craft.len());
        }
    }
}
