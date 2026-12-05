//! content and worlds surfaces of the instance inspector.
//!
//! both panels read the projected view models and send facade commands; they do
//! not touch the filesystem or parse errors themselves.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::LauncherApp;
use crate::app_state::{ContentRow, WorldRow};
use crate::icons;
use crate::theme;
use crate::ui::widgets;
use launcher_api::ContentUpdateStatus;

/// Mods, packs and datapacks of the selected instance.
pub fn content(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let view = &app.state.content;
    let mut body = div()
        .px(px(18.))
        .pt(px(14.))
        .pb(px(18.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(toolbar(app, view.checking, cx));

    if view.loading && view.rows.is_empty() {
        body = body.child(widgets::loading_strip("Reading the game folder"));
    } else if let Some(error) = &view.error {
        body = body.child(widgets::error_note(error));
    } else if view.rows.is_empty() {
        body = body.child(
            div()
                .rounded(px(theme::R_MD))
                .border_1()
                .border_color(theme::border_soft())
                .bg(theme::surface())
                .px(px(14.))
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child("No content installed"),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("Add a mod jar, a resource or shader pack, or a datapack folder."),
                ),
        );
    } else {
        let mut list = div()
            .flex()
            .flex_col()
            .rounded(px(theme::R_MD))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .overflow_hidden();
        for (index, row) in view.rows.iter().enumerate() {
            list = list.child(content_row(row, index, cx));
        }
        body = body.child(list);
    }

    if let Some(check) = &view.last_check {
        body = body.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(check.clone()),
        );
    }

    body.into_any_element()
}

fn toolbar(_app: &LauncherApp, checking: bool, cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(widgets::small_action(
            "content-add-file",
            "Add file",
            Some(icons::PLUS),
            theme::accent(),
            cx.listener(|this, _, _, cx| this.open_add_content(launcher_api::ContentKind::Mod, cx)),
        ))
        .child(widgets::small_action(
            "content-add-url",
            "Add URL",
            Some(icons::GLOBE),
            theme::subtle(),
            cx.listener(|this, _, _, cx| {
                this.open_add_content_url(launcher_api::ContentKind::Mod, cx)
            }),
        ))
        .child(div().flex_1())
        .child(widgets::small_action(
            "content-check",
            if checking {
                "Checking…"
            } else {
                "Check updates"
            },
            Some(icons::SYNC),
            if checking {
                theme::subtle()
            } else {
                theme::accent()
            },
            cx.listener(|this, _, _, cx| this.check_content_updates(cx)),
        ))
        .into_any_element()
}

fn content_row(row: &ContentRow, index: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let (icon, color) = kind_icon(row.kind);
    let toggle_path = row.relative_path.clone();
    let delete_path = row.relative_path.clone();
    let delete_name = row.display_name.clone();
    let directory = row.directory;
    let update_line = row.update_line();
    let update_color = row.update.as_ref().map(|update| match update.status {
        ContentUpdateStatus::UpdateAvailable => theme::accent(),
        ContentUpdateStatus::UpToDate => theme::success(),
        ContentUpdateStatus::Unknown => theme::subtle(),
        ContentUpdateStatus::Failed => theme::danger(),
    });

    div()
        .id(format!("content-{}", row.relative_path))
        .flex()
        .items_center()
        .gap(px(9.))
        .px(px(10.))
        .py(px(8.))
        .when(index > 0, |el| {
            el.border_t_1().border_color(theme::border_soft())
        })
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(26.))
                .rounded(px(theme::R_SM))
                .bg(theme::bg().opacity(0.5))
                .border_1()
                .border_color(theme::border_soft())
                .child(widgets::icon_svg(icon, 13., color)),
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
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if row.enabled {
                            theme::text()
                        } else {
                            theme::muted()
                        })
                        .truncate()
                        .child(row.display_name.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(format!("{} · {}", row.kind.label(), row.size_line()))
                        .when_some(update_line, |el, line| {
                            el.child(
                                div()
                                    .text_color(update_color.unwrap_or(theme::subtle()))
                                    .child(format!("· {line}")),
                            )
                        }),
                ),
        )
        .child(
            div()
                .id(format!("toggle-{}", row.relative_path))
                .cursor_pointer()
                .rounded_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_content(toggle_path.clone(), cx);
                }))
                .child(widgets::toggle_switch(row.enabled)),
        )
        .child(widgets::icon_button(
            format!("delete-content-{}", row.relative_path),
            icons::TRASH,
            12.,
            theme::subtle(),
            cx.listener(move |this, _, _, cx| {
                this.request_delete_content(
                    delete_path.clone(),
                    delete_name.clone(),
                    directory,
                    cx,
                );
            }),
        ))
        .into_any_element()
}

fn kind_icon(kind: launcher_api::ContentKind) -> (&'static [u8], gpui::Rgba) {
    match kind {
        launcher_api::ContentKind::Mod => (icons::CUBE, theme::accent()),
        launcher_api::ContentKind::ResourcePack => (icons::LAYERS, theme::sky()),
        launcher_api::ContentKind::ShaderPack => (icons::LAYERS, theme::warning()),
        launcher_api::ContentKind::Datapack => (icons::FORK, theme::success()),
        launcher_api::ContentKind::Other => (icons::INFO, theme::subtle()),
    }
}

/// Worlds of the selected instance.
pub fn worlds(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let view = &app.state.worlds;
    let mut body = div()
        .px(px(18.))
        .pt(px(14.))
        .pb(px(18.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("Single-world zips keep restores small."),
                )
                .child(widgets::small_action(
                    "worlds-refresh",
                    "Refresh",
                    Some(icons::SYNC),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.refresh_worlds(cx)),
                )),
        );

    if view.busy {
        body = body.child(widgets::loading_strip("Working on the world"));
    }
    if view.loading && view.rows.is_empty() {
        body = body.child(widgets::loading_strip("Reading saves"));
    } else if let Some(error) = &view.error {
        body = body.child(widgets::error_note(error));
    } else if view.rows.is_empty() {
        body = body.child(
            div()
                .rounded(px(theme::R_MD))
                .border_1()
                .border_color(theme::border_soft())
                .bg(theme::surface())
                .px(px(14.))
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child("No worlds yet"),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("Start a single-player world and it appears here."),
                ),
        );
    } else {
        let mut list = div()
            .flex()
            .flex_col()
            .rounded(px(theme::R_MD))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .overflow_hidden();
        for (index, row) in view.rows.iter().enumerate() {
            list = list.child(world_row(row, index, cx));
        }
        body = body.child(list);
    }

    body.into_any_element()
}

fn world_row(row: &WorldRow, index: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let backup_world = row.name.clone();
    let restore_world = row.name.clone();
    let folder_world = row.name.clone();
    let title = row
        .level_name
        .clone()
        .filter(|name| name != &row.name)
        .unwrap_or_else(|| row.name.clone());

    div()
        .id(format!("world-{}", row.name))
        .flex()
        .items_center()
        .gap(px(9.))
        .px(px(10.))
        .py(px(8.))
        .when(index > 0, |el| {
            el.border_t_1().border_color(theme::border_soft())
        })
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(26.))
                .rounded(px(theme::R_SM))
                .bg(theme::moss_wash())
                .border_1()
                .border_color(theme::accent().opacity(0.2))
                .child(widgets::icon_svg(icons::GRID, 13., theme::accent())),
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
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .truncate()
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .truncate()
                        .child(row.detail_line()),
                ),
        )
        .child(widgets::small_action(
            format!("world-backup-{}", row.name),
            "Backup",
            Some(icons::CLOCK),
            theme::subtle(),
            cx.listener(move |this, _, _, cx| this.backup_world(backup_world.clone(), cx)),
        ))
        .child(widgets::small_action(
            format!("world-restore-{}", row.name),
            if row.backups == 0 {
                "Restore".to_owned()
            } else {
                format!("Restore ({})", row.backups)
            },
            Some(icons::SYNC),
            if row.backups == 0 {
                theme::subtle()
            } else {
                theme::accent()
            },
            cx.listener(move |this, _, _, cx| this.open_world_restore(restore_world.clone(), cx)),
        ))
        .child(widgets::icon_button(
            format!("world-folder-{}", row.name),
            icons::FOLDER,
            12.,
            theme::subtle(),
            cx.listener(move |this, _, _, cx| this.open_world_folder(folder_world.clone(), cx)),
        ))
        .into_any_element()
}
