//! versions: the real Minecraft and loader catalogs.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{Focus, LauncherApp};
use crate::app_state::{GameVersion, Loader, VersionChannel};
use crate::icons;
use crate::theme;
use crate::ui::screens::channel_color;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let all = app.version_rows();
    let installed = all.iter().filter(|row| row.installed).count();
    let snapshots = all
        .iter()
        .filter(|row| row.channel == VersionChannel::Snapshot)
        .count();
    let loaders = all
        .iter()
        .filter(|row| row.channel == VersionChannel::Loader)
        .count();
    let needle = app.version_search.trim().to_lowercase();

    let visible: Vec<&GameVersion> = all
        .iter()
        .copied()
        .filter(|row| {
            app.version_filter
                .is_none_or(|channel| row.channel == channel)
        })
        .filter(|row| needle.is_empty() || row.name.to_lowercase().contains(&needle))
        .collect();

    let mut filters = div().flex().items_center().gap(px(6.));
    for (value, label) in [
        (None, "All"),
        (Some(VersionChannel::Release), "Releases"),
        (Some(VersionChannel::Snapshot), "Snapshots"),
        (Some(VersionChannel::Legacy), "Legacy"),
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

    let search_focus = app.focus == Focus::VersionSearch;
    let head = div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(12.))
        .h(px(30.))
        .px(px(14.))
        .border_b_1()
        .border_color(theme::border_soft())
        .bg(theme::bg().opacity(0.25))
        .text_size(px(theme::TEXT_MICRO))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::subtle())
        .child(div().w(px(18.)).flex_none())
        .child(div().flex_1().child("VERSION"))
        .child(div().w(px(90.)).child("CHANNEL"))
        .child(div().w(px(90.)).child("USED BY"))
        .child(div().w(px(90.)).child("RELEASED"))
        .child(div().w(px(228.)).child("ACTION"));

    let body: AnyElement = if app.startup_error().is_some() {
        widgets::empty_state(
            icons::WARNING,
            "The catalog is unavailable",
            "The launcher could not start. Read the error from the instances screen.",
            None,
        )
    } else if visible.is_empty() {
        let action = (app.version_filter.is_some() || !app.version_search.is_empty()).then(|| {
            widgets::ghost_button(
                "ver-show-all",
                "Clear filters",
                None,
                theme::subtle(),
                cx.listener(|this, _, _, cx| {
                    this.version_search.clear();
                    this.set_version_filter(None, cx);
                }),
            )
        });
        let body = if let Some(error) = &app.state.errors.versions {
            error.to_string()
        } else if app.loading() {
            "Loading the Mojang version manifest.".to_owned()
        } else {
            "Switch the channel filter, clear the search or refresh the catalog.".to_owned()
        };
        widgets::empty_state(icons::CUBE, "No versions match", &body, action)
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
                .gap(px(32.))
                .px(px(2.))
                .child(widgets::stat(
                    installed.to_string(),
                    "in use",
                    theme::success(),
                ))
                .child(widgets::stat(
                    snapshots.to_string(),
                    "snapshots",
                    theme::warning(),
                ))
                .child(widgets::stat(
                    loaders.to_string(),
                    "loader rows",
                    theme::sky(),
                ))
                .child(div().flex_1())
                .child(filters),
        )
        .child(
            div()
                .flex()
                .items_end()
                .gap(px(10.))
                .child(div().w(px(280.)).child(widgets::text_field(
                    "version-search",
                    "Search versions",
                    &app.version_search,
                    "1.21, 24w14a, old beta…",
                    search_focus,
                    search_focus && app.caret_on,
                    true,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::VersionSearch;
                        cx.notify();
                    }),
                ))),
        )
        .child(widgets::section(
            "VERSION CATALOG",
            Some(format!("{} entries", visible.len())),
        ))
        .child(body)
        .child(widgets::section(
            "LOADER CATALOG",
            Some("releases published for the selected game version".to_owned()),
        ))
        .child(loader_catalog(app, cx))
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
    let use_id = version.id.clone();
    let install_id = version.id.clone();
    let remove_id = version.id.clone();
    let game = version
        .prefill
        .as_ref()
        .map(|prefill| prefill.game_version.clone())
        .unwrap_or_default();
    let in_use = version.installed || users > 0;

    let used_by = match users {
        0 => "—".to_string(),
        1 => "1 instance".into(),
        n => format!("{n} instances"),
    };

    let mut actions = div()
        .w(px(228.))
        .flex()
        .items_center()
        .justify_end()
        .gap(px(4.))
        .child(widgets::small_action(
            format!("ver-install-{}", id),
            "Install",
            Some(icons::DOWNLOAD),
            theme::accent(),
            cx.listener(move |this, _, _, cx| this.install_version(install_id.clone(), cx)),
        ))
        .child(widgets::small_action(
            format!("ver-use-{}", use_id),
            "Use",
            Some(icons::PLUS),
            theme::subtle(),
            cx.listener(move |this, _, _, cx| this.use_version(use_id.clone(), cx)),
        ));
    if version.channel != VersionChannel::Loader && !game.is_empty() {
        let game = game.clone();
        actions = actions.child(widgets::small_action(
            format!("ver-loaders-{}", id),
            "Loaders",
            Some(icons::LAYERS),
            theme::sky(),
            cx.listener(move |this, _, _, cx| this.set_loader_game(game.clone(), cx)),
        ));
    }
    if in_use {
        actions = actions.child(widgets::icon_button(
            format!("ver-remove-{}", id),
            icons::TRASH,
            12.,
            theme::danger(),
            cx.listener(move |this, _, _, cx| this.request_remove_version(remove_id.clone(), cx)),
        ));
    }

    widgets::row(index)
        .id(format!("ver-{}", version.id))
        .child(
            div()
                .w(px(18.))
                .flex()
                .items_center()
                .justify_center()
                .child(if in_use {
                    widgets::dot(theme::success(), 6.).into_any_element()
                } else {
                    div()
                        .size(px(6.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme::border())
                        .into_any_element()
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY))
                        .font_family(theme::font_mono())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .truncate()
                        .child(version.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .truncate()
                        .child(if version.channel == VersionChannel::Loader {
                            format!("loader release · {}", version.released)
                        } else if in_use {
                            format!("catalog entry · in use · {}", version.released)
                        } else {
                            format!("catalog entry · {}", version.released)
                        }),
                ),
        )
        .child(div().flex().w(px(90.)).child(widgets::chip(
            version.channel.label(),
            channel,
            theme::white_04(),
        )))
        .child(
            div()
                .w(px(90.))
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .text_color(if users > 0 {
                    theme::muted()
                } else {
                    theme::subtle()
                })
                .truncate()
                .child(used_by),
        )
        .child(
            div()
                .w(px(90.))
                .text_size(px(theme::TEXT_MICRO))
                .font_family(theme::font_mono())
                .text_color(theme::subtle())
                .truncate()
                .child(version.released.clone()),
        )
        .child(actions)
        .into_any_element()
}

fn loader_catalog(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let state = &app.state.loader_catalog;
    let mut families = div().flex().items_center().gap(px(6.));
    for loader in [
        Loader::Fabric,
        Loader::Quilt,
        Loader::Forge,
        Loader::NeoForge,
    ] {
        let chosen = state.loader == Some(loader);
        families = families.child(widgets::chip_tab(
            format!("loader-family-{}", loader.slug()),
            loader.label(),
            chosen,
            cx.listener(move |this, _, _, cx| this.set_loader_family(loader, cx)),
        ));
    }

    let body: AnyElement = if state.loading {
        widgets::loading_strip("Reading the loader metadata…").into_any_element()
    } else if let Some(error) = &state.error {
        widgets::empty_state(
            icons::WARNING,
            "The loader catalog is unavailable",
            error,
            Some(widgets::ghost_button(
                "loader-retry",
                "Try again",
                Some(icons::SYNC),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.load_loader_catalog(None, None, cx)),
            )),
        )
    } else if state.versions.is_empty() {
        widgets::empty_state(
            icons::LAYERS,
            "No loader releases",
            "Pick a game version in the Minecraft catalog, then choose a loader family.",
            None,
        )
    } else {
        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(12.))
            .h(px(30.))
            .px(px(14.))
            .border_b_1()
            .border_color(theme::border_soft())
            .bg(theme::bg().opacity(0.25))
            .text_size(px(theme::TEXT_MICRO))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::subtle())
            .child(div().flex_1().child("RELEASE"))
            .child(div().w(px(90.)).child("CHANNEL"))
            .child(div().w(px(100.)).child("SIZE"))
            .child(div().w(px(180.)).child("ACTION"));

        widgets::list_panel()
            .child(head)
            .children(
                state
                    .versions
                    .iter()
                    .take(40)
                    .enumerate()
                    .map(|(index, release)| {
                        let use_version = release.version.clone();
                        let install_version = release.version.clone();
                        widgets::row(index)
                            .id(format!("loader-release-{}", release.version))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_BODY))
                                            .font_family(theme::font_mono())
                                            .text_color(theme::text())
                                            .truncate()
                                            .child(release.version.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_MICRO))
                                            .text_color(theme::subtle())
                                            .truncate()
                                            .child(format!(
                                                "{}{}{}",
                                                release.maven,
                                                if let Some(build) = release.build {
                                                    format!(" · build {build}")
                                                } else {
                                                    String::new()
                                                },
                                                if let Some(java) = state.java_major {
                                                    format!(" · Java {java}")
                                                } else {
                                                    String::new()
                                                }
                                            )),
                                    ),
                            )
                            .child(div().w(px(90.)).child(widgets::chip(
                                release.channel.clone(),
                                theme::sky(),
                                theme::sky_wash(),
                            )))
                            .child(
                                div()
                                    .w(px(100.))
                                    .text_size(px(theme::TEXT_MICRO))
                                    .font_family(theme::font_mono())
                                    .text_color(theme::muted())
                                    .child(
                                        release
                                            .size
                                            .map(crate::app_state::format_bytes)
                                            .unwrap_or_else(|| "unknown".to_owned()),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(180.))
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(4.))
                                    .child(widgets::small_action(
                                        format!("loader-install-{}", release.version),
                                        "Install",
                                        Some(icons::DOWNLOAD),
                                        theme::accent(),
                                        cx.listener(move |this, _, _, cx| {
                                            this.install_loader_release(install_version.clone(), cx)
                                        }),
                                    ))
                                    .child(widgets::small_action(
                                        format!("loader-use-{}", release.version),
                                        "Use",
                                        Some(icons::PLUS),
                                        theme::subtle(),
                                        cx.listener(move |this, _, _, cx| {
                                            this.use_loader_release(use_version.clone(), cx)
                                        }),
                                    )),
                            )
                            .into_any_element()
                    }),
            )
            .into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(14.))
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(families)
                .child(div().flex_1())
                .child(widgets::chip(
                    if state.game.is_empty() {
                        "pick a game version".to_owned()
                    } else {
                        format!("Minecraft {}", state.game)
                    },
                    theme::muted(),
                    theme::white_04(),
                ))
                .when_some(state.java_major, |el, java| {
                    el.child(widgets::chip(
                        format!("Java {java}"),
                        theme::accent(),
                        theme::moss_wash(),
                    ))
                }),
        )
        .child(body)
        .into_any_element()
}
