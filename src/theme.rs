//! design tokens for the launcher shell.
//!
//! keep colours in one place: the whole point is that swapping the theme
//! later (or wiring a user setting) touches this file only.

use gpui::{BoxShadow, Rgba, px, rgb, rgba};

/// window chrome / app background
pub fn ink() -> Rgba {
    rgb(0x0b0d0c)
}

/// sidebar and titlebar
pub fn panel() -> Rgba {
    rgb(0x111412)
}

/// cards, menus, panels that sit on top of the background
pub fn raised() -> Rgba {
    rgb(0x171b18)
}

/// hover state for raised surfaces
pub fn raised_hover() -> Rgba {
    rgb(0x1d221e)
}

/// pressed / selected surface
pub fn raised_active() -> Rgba {
    rgb(0x232924)
}

pub fn line() -> Rgba {
    rgb(0x262c27)
}

pub fn line_soft() -> Rgba {
    rgb(0x1e231f)
}

pub fn text() -> Rgba {
    rgb(0xe9ede4)
}

pub fn text_dim() -> Rgba {
    rgb(0xa3ac9f)
}

pub fn text_faint() -> Rgba {
    rgb(0x707a6f)
}

/// primary action, active nav, focus rings
pub fn moss() -> Rgba {
    rgb(0x8ada90)
}

pub fn moss_deep() -> Rgba {
    rgb(0x2a4a30)
}

pub fn moss_wash() -> Rgba {
    rgba(0x8ada901f)
}

/// pending work: commits behind, dirty tree
pub fn gold() -> Rgba {
    rgb(0xdcb862)
}

pub fn gold_wash() -> Rgba {
    rgba(0xdcb8621f)
}

pub fn sky() -> Rgba {
    rgb(0x86b7d8)
}

pub fn danger() -> Rgba {
    rgb(0xdd7467)
}

pub fn danger_wash() -> Rgba {
    rgba(0xdd74671f)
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
    rgba(0x050706cc)
}

pub fn font_ui() -> &'static str {
    "Segoe UI"
}

pub fn font_mono() -> &'static str {
    "Consolas"
}

pub fn shadow_pop() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(16.), rgba(0x000000a6).into()).blur_radius(px(48.)),
        BoxShadow::new(px(0.), px(0.), rgba(0xffffff0d).into()).blur_radius(px(0.)),
    ]
}

pub fn shadow_glow(color: Rgba) -> Vec<BoxShadow> {
    vec![BoxShadow::new(px(0.), px(0.), color.into()).blur_radius(px(18.))]
}

// layout constants used by more than one component

pub const TITLEBAR_H: f32 = 42.;
pub const SIDEBAR_W: f32 = 224.;
pub const DETAILS_W: f32 = 316.;
