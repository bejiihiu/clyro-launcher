//! repositories: every instance's git remote in one table.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{LauncherApp, Nav};
use crate::icons;
use crate::service::Instance;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let total = app.instances().len();
    let behind = app.needs_sync();
    let size: u32 = app.instances().iter().map(|i| i.size_mb).sum();
    let commits: usize = app.instances().iter().map(|i| i.recent.len()).sum();

    let mut rows: Vec<AnyElement> = Vec::with_capacity(total);
    for (ix, inst) in app.instances().iter().enumerate() {
        rows.push(repo_row(inst, ix, cx));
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
        .child(div().w(px(30.)).flex_none())
        .child(div().flex_1().child("REPOSITORY"))
        .child(div().w(px(96.)).child("BRANCH"))
        .child(div().w(px(118.)).child("SYNC"))
        .child(div().w(px(64.)).child("SIZE"))
        .child(div().w(px(168.)).child("ACTIONS"));

    widgets::page("repositories-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(30.))
                .px(px(4.))
                .child(widgets::stat(total.to_string(), "remotes", theme::text()))
                .child(widgets::stat(
                    behind.to_string(),
                    "need a fetch",
                    if behind > 0 {
                        theme::gold()
                    } else {
                        theme::moss()
                    },
                ))
                .child(widgets::stat(
                    commits.to_string(),
                    "commits cached",
                    theme::text_dim(),
                ))
                .child(widgets::stat(
                    format!("{:.1} GB", size as f32 / 1024.),
                    "on disk",
                    theme::text_dim(),
                )),
        )
        .child(widgets::section(
            "REMOTES",
            Some(format!("{total} tracked")),
        ))
        .child(widgets::list_panel().child(head).children(rows))
        .into_any_element()
}

fn repo_row(inst: &Instance, index: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    use crate::ui::screens::icon_tile;

    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let select_id = inst.id.clone();
    let open_id = inst.id.clone();
    let fetch_id = inst.id.clone();
    let needs = inst.sync.needs_attention();

    widgets::row(index)
        .id(format!("repo-{}", inst.id))
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()))
        .child(
            icon_tile(icons::FORK, theme::text_faint(), 30.)
                .child(widgets::voxel_icon(&voxel, 22.)),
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
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .truncate()
                        .child(inst.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .font_family(theme::font_mono())
                        .text_color(theme::text_faint())
                        .truncate()
                        .child(inst.repo_short()),
                ),
        )
        .child(
            div()
                .flex()
                .w(px(96.))
                .child(widgets::branch_chip(&inst.branch)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .w(px(118.))
                .child(widgets::sync_chip(inst.sync)),
        )
        .child(
            div()
                .w(px(64.))
                .text_size(px(10.))
                .font_family(theme::font_mono())
                .text_color(theme::text_faint())
                .child(format!("{} MB", inst.size_mb)),
        )
        .child(
            div()
                .w(px(168.))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .when(needs, |el| {
                    el.child(widgets::small_action(
                        format!("fetch-{}", fetch_id),
                        "Fetch",
                        Some(icons::SYNC),
                        theme::gold(),
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.sync(fetch_id.clone(), window, cx);
                        }),
                    ))
                })
                .when(!needs, |el| {
                    el.child(widgets::chip(
                        "Up to date",
                        theme::moss(),
                        theme::moss_wash(),
                    ))
                })
                .child(widgets::small_action(
                    format!("open-{}", open_id),
                    "Open",
                    Some(icons::EXTERNAL),
                    theme::text_faint(),
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_repo(open_id.clone(), window, cx);
                    }),
                )),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select(&select_id, cx);
            this.set_nav(Nav::Instances, cx);
        }))
        .into_any_element()
}
