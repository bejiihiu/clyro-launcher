//! versions: game releases, snapshots and loaders on disk.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::LauncherApp;
use crate::icons;
use crate::service::{GameVersion, VersionChannel};
use crate::theme;
use crate::ui::screens::channel_color;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let all = app.versions();
    let installed = all.iter().filter(|v| v.installed).count();
    let snapshots = all
        .iter()
        .filter(|v| v.channel == VersionChannel::Snapshot)
        .count();
    let disk: u32 = all.iter().filter(|v| v.installed).map(|v| v.size_mb).sum();

    let visible: Vec<&GameVersion> = all
        .iter()
        .filter(|v| app.version_filter.is_none_or(|c| v.channel == c))
        .collect();

    let mut filters = div().flex().items_center().gap(px(6.));
    for (value, label) in [
        (None, "All"),
        (Some(VersionChannel::Release), "Releases"),
        (Some(VersionChannel::Snapshot), "Snapshots"),
        (Some(VersionChannel::Loader), "Loaders"),
    ] {
        let chosen = app.version_filter == value;
        filters = filters.child(widgets::chip_tab(
            format!("ver-filter-{label}"),
            label,
            chosen,
            cx.listener(move |this, _, _, cx| this.set_version_filter(value, cx)),
        ));
    }

    let head = div()
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(26.))
        .px(px(12.))
        .border_b_1()
        .border_color(theme::line_soft())
        .bg(theme::ink().opacity(0.25))
        .text_size(px(9.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(div().w(px(18.)).flex_none())
        .child(div().flex_1().child("VERSION"))
        .child(div().w(px(96.)).child("CHANNEL"))
        .child(div().w(px(96.)).child("USED BY"))
        .child(div().w(px(70.)).child("SIZE"))
        .child(div().w(px(96.)).child("ACTION"));

    let body: AnyElement = if visible.is_empty() {
        widgets::empty_state(
            icons::CUBE,
            "No versions match",
            "Switch the channel filter to see the rest of the catalog.",
            None,
        )
    } else {
        widgets::list_panel()
            .child(head)
            .children(
                visible
                    .iter()
                    .enumerate()
                    .map(|(ix, version)| version_row(app, version, ix, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    };

    widgets::page("versions-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(30.))
                .px(px(4.))
                .child(widgets::stat(
                    installed.to_string(),
                    "installed",
                    theme::moss(),
                ))
                .child(widgets::stat(
                    snapshots.to_string(),
                    "snapshots",
                    theme::gold(),
                ))
                .child(widgets::stat(
                    format!("{:.1} GB", disk as f32 / 1024.),
                    "on disk",
                    theme::text_dim(),
                ))
                .child(div().flex_1())
                .child(filters),
        )
        .child(widgets::section(
            "INSTALLED VERSIONS",
            Some(format!("{} entries", visible.len())),
        ))
        .child(body)
        .into_any_element()
}

fn version_row(
    app: &LauncherApp,
    version: &GameVersion,
    index: usize,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let users = app.version_users(version);
    let channel = channel_color(version.channel);
    let id = version.id.clone();
    let installed = version.installed;

    let used_by = match (version.channel, users) {
        (_, 0) => "—".to_string(),
        (_, 1) => "1 instance".into(),
        (_, n) => format!("{n} instances"),
    };

    widgets::row(index)
        .id(format!("ver-{}", version.id))
        .child(
            div()
                .w(px(18.))
                .flex()
                .items_center()
                .justify_center()
                .child(if installed {
                    widgets::dot(theme::moss(), 6.).into_any_element()
                } else {
                    div()
                        .size(px(6.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme::line())
                        .into_any_element()
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_family(theme::font_mono())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .truncate()
                        .child(version.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme::text_faint())
                        .child(if installed {
                            format!("installed · {}", version.released)
                        } else {
                            format!("not installed · {}", version.released)
                        }),
                ),
        )
        .child(div().flex().w(px(96.)).child(widgets::chip(
            version.channel.label(),
            channel,
            theme::white_04(),
        )))
        .child(
            div()
                .w(px(96.))
                .text_size(px(10.5))
                .text_color(if users > 0 {
                    theme::text_dim()
                } else {
                    theme::text_faint()
                })
                .child(used_by),
        )
        .child(
            div()
                .w(px(70.))
                .text_size(px(10.))
                .font_family(theme::font_mono())
                .text_color(theme::text_faint())
                .child(format!("{} MB", version.size_mb)),
        )
        .child(div().w(px(96.)).child(if installed {
            widgets::small_action(
                format!("ver-remove-{}", id),
                "Remove",
                Some(icons::TRASH),
                if users > 0 {
                    theme::text_faint()
                } else {
                    theme::danger()
                },
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_version(id.clone(), window, cx);
                }),
            )
        } else {
            widgets::small_action(
                format!("ver-install-{}", id),
                "Install",
                Some(icons::DOWNLOAD),
                theme::moss(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_version(id.clone(), window, cx);
                }),
            )
        }))
        .into_any_element()
}
