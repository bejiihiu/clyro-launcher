//! the non-instance screens. every screen owns its layout and leans on the
//! shared vocabulary in [`crate::ui::widgets`] instead of rebuilding chrome.

pub mod accounts;
pub mod backups;
pub mod diagnostics;
pub mod downloads;
pub mod java;
pub mod modpacks;
pub mod repositories;
pub mod settings;
pub mod storage;
pub mod versions;

use gpui::{AnyElement, Context, Rgba, div, prelude::*, px};

use crate::app::{LauncherApp, Nav};
use crate::app_state::{AccountKind, InstanceHealth, VersionChannel};
use crate::theme;
use crate::ui::widgets;

pub fn screen(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    match app.nav {
        Nav::Installations => repositories::render(app, cx),
        Nav::Downloads => downloads::render(app, cx),
        Nav::Modpacks => modpacks::render(app, cols, cx),
        Nav::Versions => versions::render(app, cx),
        Nav::Java => java::render(app, cx),
        Nav::Accounts => accounts::render(app, cx),
        Nav::Storage => storage::render(app, cx),
        Nav::Backups => backups::render(app, cx),
        Nav::Diagnostics => diagnostics::render(app, cx),
        Nav::Settings => settings::render(app, cx),
        Nav::Instances => repositories::render(app, cx),
    }
}

// ---- shared bits for the screens ----------------------------------------

pub fn download_color(state: crate::app_state::DownloadState) -> Rgba {
    use crate::app_state::DownloadState;
    match state {
        DownloadState::Active | DownloadState::Done => theme::success(),
        DownloadState::Queued => theme::subtle(),
        DownloadState::Verifying => theme::sky(),
        DownloadState::Paused => theme::warning(),
        DownloadState::Failed => theme::danger(),
        DownloadState::Cancelled => theme::muted(),
    }
}

pub fn download_wash(state: crate::app_state::DownloadState) -> Rgba {
    use crate::app_state::DownloadState;
    match state {
        DownloadState::Active | DownloadState::Done => theme::moss_wash(),
        DownloadState::Queued => theme::white_08(),
        DownloadState::Verifying => theme::sky_wash(),
        DownloadState::Paused => theme::gold_wash(),
        DownloadState::Failed => theme::danger_wash(),
        DownloadState::Cancelled => theme::white_04(),
    }
}

pub fn channel_color(channel: VersionChannel) -> Rgba {
    match channel {
        VersionChannel::Release => theme::muted(),
        VersionChannel::Snapshot => theme::warning(),
        VersionChannel::Legacy => theme::subtle(),
        VersionChannel::Loader => theme::sky(),
    }
}

pub fn account_color(kind: AccountKind) -> Rgba {
    match kind {
        AccountKind::Microsoft => theme::accent(),
        AccountKind::Offline => theme::sky(),
    }
}

pub fn health_color(health: InstanceHealth) -> Rgba {
    match health {
        InstanceHealth::Ready => theme::success(),
        InstanceHealth::Working => theme::warning(),
        InstanceHealth::Incomplete => theme::sky(),
        InstanceHealth::Failed => theme::danger(),
        InstanceHealth::New => theme::muted(),
        InstanceHealth::Locked => theme::sky(),
    }
}

/// progress strip for a maintenance operation reported by the facade.
pub fn maintenance_strip(app: &LauncherApp) -> Option<AnyElement> {
    let job = app.state.maintenance.as_ref()?;
    let fraction = job.fraction();
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(12.))
            .rounded(gpui::px(theme::R_LG))
            .bg(theme::surface())
            .border_1()
            .border_color(if job.failed {
                theme::danger().opacity(0.35)
            } else {
                theme::border()
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(gpui::px(theme::TEXT_SMALL))
                            .text_color(theme::muted())
                            .child(format!(
                                "{} · {}{}",
                                job.kind,
                                job.phase,
                                if job.finished { " · done" } else { "" }
                            )),
                    )
                    .when_some(fraction, |el, fraction| {
                        el.child(
                            div()
                                .text_size(gpui::px(theme::TEXT_MICRO))
                                .font_family(theme::font_mono())
                                .text_color(theme::subtle())
                                .child(format!("{}%", (fraction * 100.).round() as u32)),
                        )
                    }),
            )
            .child(widgets::progress(
                fraction.unwrap_or(0.0),
                if job.failed {
                    theme::danger()
                } else if job.finished {
                    theme::success()
                } else {
                    theme::accent()
                },
            ))
            .into_any_element(),
    )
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
        .rounded(gpui::px(theme::R_MD))
        .bg(theme::bg().opacity(0.5))
        .border_1()
        .border_color(theme::border_soft())
        .child(crate::ui::widgets::icon_svg(icon_data, size * 0.55, color))
}
