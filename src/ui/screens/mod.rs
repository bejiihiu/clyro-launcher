//! the non-instance screens. every screen owns its layout and leans on the
//! shared vocabulary in [`crate::ui::widgets`] instead of rebuilding chrome.

pub mod accounts;
pub mod downloads;
pub mod modpacks;
pub mod repositories;
pub mod settings;
pub mod versions;

use gpui::{AnyElement, Context, Rgba};

use crate::app::{LauncherApp, Nav};
use crate::icons;
use crate::service::{AccountKind, DownloadKind, DownloadState, VersionChannel};
use crate::theme;

pub fn screen(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    match app.nav {
        Nav::Repositories => repositories::render(app, cx),
        Nav::Downloads => downloads::render(app, cx),
        Nav::Modpacks => modpacks::render(app, cols, cx),
        Nav::Versions => versions::render(app, cx),
        Nav::Accounts => accounts::render(app, cx),
        Nav::Settings => settings::render(app, cx),
        Nav::Instances => repositories::render(app, cx),
    }
}

// ---- shared bits for the screens ----------------------------------------

pub fn download_icon(kind: DownloadKind) -> &'static [u8] {
    match kind {
        DownloadKind::Mod => icons::CHIP,
        DownloadKind::ResourcePack => icons::LAYERS,
        DownloadKind::Shader => icons::STAR,
        DownloadKind::World => icons::GLOBE,
        DownloadKind::Update => icons::SYNC,
    }
}

pub fn download_color(state: DownloadState) -> Rgba {
    match state {
        DownloadState::Active | DownloadState::Done => theme::moss(),
        DownloadState::Queued => theme::text_faint(),
        DownloadState::Paused => theme::gold(),
        DownloadState::Failed => theme::danger(),
    }
}

pub fn download_wash(state: DownloadState) -> Rgba {
    match state {
        DownloadState::Active | DownloadState::Done => theme::moss_wash(),
        DownloadState::Queued => theme::white_08(),
        DownloadState::Paused => theme::gold_wash(),
        DownloadState::Failed => theme::danger_wash(),
    }
}

pub fn channel_color(channel: VersionChannel) -> Rgba {
    match channel {
        VersionChannel::Release => theme::text_dim(),
        VersionChannel::Snapshot => theme::gold(),
        VersionChannel::Loader => theme::sky(),
    }
}

pub fn account_color(kind: AccountKind) -> Rgba {
    match kind {
        AccountKind::Microsoft => theme::moss(),
        AccountKind::Offline => theme::sky(),
    }
}

/// a tinted square for icons in list rows.
pub fn icon_tile(icon_data: &'static [u8], color: Rgba, size: f32) -> gpui::Div {
    use gpui::prelude::*;
    gpui::div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(gpui::px(size))
        .rounded(gpui::px(7.))
        .bg(theme::ink().opacity(0.5))
        .border_1()
        .border_color(theme::line_soft())
        .child(crate::ui::widgets::icon_svg(icon_data, size * 0.55, color))
}

pub fn grid_cols_for_packs(cols: usize) -> usize {
    cols.saturating_sub(1).clamp(1, 3)
}
