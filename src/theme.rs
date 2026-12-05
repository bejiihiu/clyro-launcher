//! design tokens for the launcher shell.
//!
//! keep colours in one place: the whole point is that swapping the theme
//! later (or wiring a user setting) touches this file only.
//!
//! the palette is deep forest neutral with a single warm accent (gold) and a
//! single cool accent (sky). moss is the brand/action colour, not a fourth
//! decoration family. the semantic aliases at the bottom are the names new
//! code should reach for; the older names stay because half the shell already
//! speaks them.

use gpui::{BoxShadow, Rgba, px, rgb, rgba};

// ---- neutrals ------------------------------------------------------------

/// window chrome / app background
pub fn ink() -> Rgba {
    rgb(0x0a0c0b)
}

/// sidebar and titlebar
pub fn panel() -> Rgba {
    rgb(0x0f1310)
}

/// cards, menus, panels that sit on top of the background
pub fn raised() -> Rgba {
    rgb(0x151a16)
}

/// hover state for raised surfaces
pub fn raised_hover() -> Rgba {
    rgb(0x1b211c)
}

/// pressed / selected surface
pub fn raised_active() -> Rgba {
    rgb(0x222a23)
}

pub fn line() -> Rgba {
    rgb(0x2b342c)
}

pub fn line_soft() -> Rgba {
    rgb(0x1e251f)
}

/// primary reading colour. warm off-white instead of pure white so the dark
/// theme does not glare.
pub fn text() -> Rgba {
    rgb(0xedf1e7)
}

/// secondary text, still comfortable at 11px
pub fn text_dim() -> Rgba {
    rgb(0xb0b9aa)
}

/// metadata and captions. kept above 4.5:1 on raised surfaces.
pub fn text_faint() -> Rgba {
    rgb(0x8a9384)
}

// ---- accents -------------------------------------------------------------

/// primary action, active nav, focus rings
pub fn moss() -> Rgba {
    rgb(0x8ed897)
}

/// hover lift for the primary action
pub fn moss_bright() -> Rgba {
    rgb(0xa2e5aa)
}

/// pressed primary action
pub fn moss_pressed() -> Rgba {
    rgb(0x78c681)
}

pub fn moss_deep() -> Rgba {
    rgb(0x223b26)
}

pub fn moss_wash() -> Rgba {
    rgba(0x8ed8971f)
}

/// pending work: commits behind, dirty tree
pub fn gold() -> Rgba {
    rgb(0xddb968)
}

pub fn gold_wash() -> Rgba {
    rgba(0xddb9681f)
}

pub fn sky() -> Rgba {
    rgb(0x85b8da)
}

pub fn sky_wash() -> Rgba {
    rgba(0x85b8da1f)
}

pub fn danger() -> Rgba {
    rgb(0xe0877a)
}

pub fn danger_wash() -> Rgba {
    rgba(0xe0877a1f)
}

pub fn white_04() -> Rgba {
    rgba(0xffffff0a)
}

pub fn white_08() -> Rgba {
    rgba(0xffffff14)
}

pub fn white_12() -> Rgba {
    rgba(0xffffff1f)
}

/// overlay behind dialogs
pub fn scrim() -> Rgba {
    rgba(0x050706d9)
}

// ---- semantic aliases ----------------------------------------------------
//
// these are the vocab the rest of the shell should use. they map onto the
// palette above so a future light theme only has to swap the mapping.

pub fn bg() -> Rgba {
    ink()
}

pub fn surface() -> Rgba {
    raised()
}

pub fn surface_hover() -> Rgba {
    raised_hover()
}

pub fn surface_active() -> Rgba {
    raised_active()
}

pub fn border() -> Rgba {
    line()
}

pub fn border_soft() -> Rgba {
    line_soft()
}

pub fn muted() -> Rgba {
    text_dim()
}

pub fn subtle() -> Rgba {
    text_faint()
}

pub fn accent() -> Rgba {
    moss()
}

pub fn success() -> Rgba {
    moss()
}

pub fn warning() -> Rgba {
    gold()
}

// ---- type + shape --------------------------------------------------------

pub fn font_ui() -> &'static str {
    "Segoe UI"
}

pub fn font_mono() -> &'static str {
    "Consolas"
}

pub const TEXT_DISPLAY: f32 = 22.;
pub const TEXT_TITLE: f32 = 16.;
pub const TEXT_BODY: f32 = 12.;
pub const TEXT_SMALL: f32 = 11.;
pub const TEXT_MICRO: f32 = 10.;

pub const R_SM: f32 = 5.;
pub const R_MD: f32 = 7.;
pub const R_LG: f32 = 11.;
pub const R_XL: f32 = 14.;

pub const CONTROL_H: f32 = 32.;
pub const CONTROL_H_SM: f32 = 28.;
pub const ROW_H: f32 = 56.;

// ---- elevation -----------------------------------------------------------

/// floating menus and dialogs. two layers: a tight contact shadow plus a wide
/// ambient one, never a coloured glow.
pub fn shadow_pop() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(2.), rgba(0x00000066).into()).blur_radius(px(6.)),
        BoxShadow::new(px(0.), px(18.), rgba(0x000000a6).into()).blur_radius(px(44.)),
    ]
}

/// selection halo. a crisp one-pixel ring, not a bloom.
pub fn shadow_glow(color: Rgba) -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(0.), color.into())
            .blur_radius(px(0.))
            .spread_radius(px(1.)),
    ]
}

/// keyboard focus ring for inputs and other focusable surfaces.
pub fn shadow_focus() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(0.), rgba(0x8ed8974d).into())
            .blur_radius(px(0.))
            .spread_radius(px(3.)),
    ]
}

// layout constants used by more than one component

pub const TITLEBAR_H: f32 = 44.;
pub const SIDEBAR_W: f32 = 232.;
pub const DETAILS_W: f32 = 324.;
