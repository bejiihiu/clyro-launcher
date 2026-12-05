//! installations: every instance's install state in one table.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px, rgba};

use crate::app::{LauncherApp, Nav};
use crate::app_state::Instance;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let total = app.instances().len();
    let attention = app.attention_count();
    let running = app
        .instances()
        .iter()
        .filter(|instance| instance.is_running())
        .count();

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
        .child(div().w(px(32.)).flex_none())
        .child(div().flex_1().child("INSTANCE"))
        .child(div().w(px(110.)).child("VERSION"))
        .child(div().w(px(118.)).child("STATE"))
        .child(div().w(px(90.)).child("LAST PLAYED"))
        .child(div().w(px(168.)).child("ACTIONS"));

    let body: AnyElement = if total == 0 {
        widgets::empty_state(
            icons::FORK,
            "Nothing installed yet",
            "Every environment shows its Minecraft version, loader and install state here.",
            Some(widgets::primary_button(
                "repo-new-instance",
                "New Instance",
                Some(icons::PLUS),
                app.loading(),
                cx.listener(|this, _, _, cx| this.open_modal(cx)),
            )),
        )
    } else {
        widgets::list_panel()
            .child(head)
            .children(
                app.instances()
                    .iter()
                    .enumerate()
                    .map(|(ix, inst)| row(inst, ix, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    };

    widgets::page("installations-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(32.))
                .px(px(2.))
                .child(widgets::stat(total.to_string(), "instances", theme::text()))
                .child(widgets::stat(
                    attention.to_string(),
                    "need attention",
                    if attention > 0 {
                        theme::warning()
                    } else {
                        theme::success()
                    },
                ))
                .child(widgets::stat(
                    running.to_string(),
                    "running",
                    if running > 0 {
                        theme::accent()
                    } else {
                        theme::muted()
                    },
                )),
        )
        .child(widgets::section(
            "INSTALLATIONS",
            Some(format!("{total} tracked")),
        ))
        .child(body)
        .into_any_element()
}

fn row(inst: &Instance, index: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let select_id = inst.id.clone();
    let open_id = inst.id.clone();
    let launch_id = inst.id.clone();
    let needs = inst.health.needs_attention();
    let tile_wash = rgba((inst.accent << 8) | 0x1e);
    let running = inst.is_running();

    widgets::row(index)
        .id(format!("installation-{}", inst.id))
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded(px(theme::R_MD))
                .bg(tile_wash)
                .border_1()
                .border_color(theme::border_soft())
                .child(widgets::voxel_icon(&voxel, 26.)),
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
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .truncate()
                        .child(inst.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .truncate()
                        .child(inst.id.clone()),
                ),
        )
        .child(
            div()
                .flex()
                .w(px(110.))
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .font_family(theme::font_mono())
                .text_color(theme::muted())
                .truncate()
                .child(inst.loader_line()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .w(px(118.))
                .child(widgets::sync_chip(inst.health)),
        )
        .child(
            div()
                .w(px(90.))
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .truncate()
                .child(inst.last_played.clone()),
        )
        .child(
            div()
                .w(px(168.))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .when(needs || running, |el| {
                    el.child(widgets::small_action(
                        format!("launch-{}", launch_id),
                        if running { "Stop" } else { "Launch" },
                        Some(if running { icons::PAUSE } else { icons::PLAY }),
                        if running {
                            theme::danger()
                        } else {
                            theme::accent()
                        },
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.launch(launch_id.clone(), window, cx);
                        }),
                    ))
                })
                .when(!needs && !running, |el| {
                    el.child(widgets::chip(
                        "installed",
                        theme::success(),
                        theme::moss_wash(),
                    ))
                })
                .child(widgets::small_action(
                    format!("open-{}", open_id),
                    "Folder",
                    Some(icons::FOLDER),
                    theme::subtle(),
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_folder(open_id.clone(), window, cx);
                    }),
                )),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select(&select_id, cx);
            this.set_nav(Nav::Instances, cx);
        }))
        .into_any_element()
}
