//! right-hand inspector for the selected instance.

use gpui::{
    AnyElement, Context, FontWeight, div, linear_color_stop, linear_gradient, prelude::*, px, rgba,
};

use crate::app::{BusyKind, LauncherApp};
use crate::icons;
use crate::service::{Instance, SyncState};
use crate::theme;
use crate::ui::widgets;

pub fn details(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(inst) = app.selected_instance() else {
        return empty_panel(cx);
    };

    div()
        .flex_none()
        .w(px(theme::DETAILS_W))
        .h_full()
        .flex()
        .flex_col()
        .bg(theme::panel())
        .border_l_1()
        .border_color(theme::line_soft())
        .child(header(cx))
        .child(
            div()
                .id("details-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .child(identity(inst))
                .child(meta(inst))
                .child(activity(inst)),
        )
        .child(footer(app, inst, cx))
        .into_any_element()
}

fn header(cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .h(px(46.))
        .px(px(16.))
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(theme::line_soft())
        .child(widgets::section_label("Instance"))
        .child(widgets::icon_button(
            "close-details",
            icons::X,
            14.,
            theme::text_faint(),
            cx.listener(|this, _, _, cx| {
                this.details_open = false;
                cx.notify();
            }),
        ))
        .into_any_element()
}

fn identity(inst: &Instance) -> AnyElement {
    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let wash = rgba((inst.accent << 8) | 0x22);
    let soft = rgba((inst.accent << 8) | 0x08);

    div()
        .px(px(16.))
        .pt(px(14.))
        .pb(px(10.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(52.))
                        .rounded(px(11.))
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(wash, 0.),
                            linear_color_stop(soft, 1.),
                        ))
                        .border_1()
                        .border_color(theme::line())
                        .child(widgets::voxel_icon(&voxel, 42.)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w(px(0.))
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .truncate()
                                .child(inst.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_family(theme::font_mono())
                                .text_color(theme::text_dim())
                                .truncate()
                                .child(inst.loader_line()),
                        )
                        .child(
                            div()
                                .mt(px(3.))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(widgets::chip(
                                    format!("{} mods", inst.mods),
                                    theme::text_dim(),
                                    theme::white_04(),
                                ))
                                .child(widgets::chip(
                                    format!("{} MB", inst.size_mb),
                                    theme::text_dim(),
                                    theme::white_04(),
                                )),
                        ),
                ),
        )
        .child(sync_box(inst))
        .into_any_element()
}

fn sync_box(inst: &Instance) -> AnyElement {
    let (color, wash, icon) = match inst.sync {
        SyncState::Synced => (theme::moss(), theme::moss_wash(), icons::CHECK),
        SyncState::Behind(_) => (theme::gold(), theme::gold_wash(), icons::WARNING),
        SyncState::LocalChanges => (theme::sky(), rgba(0x86b7d81f), icons::EDIT),
    };

    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(9.))
        .py(px(7.))
        .rounded(px(6.))
        .bg(wash)
        .border_1()
        .border_color(color.opacity(0.25))
        .child(widgets::icon_svg(icon, 14., color))
        .child(
            div()
                .flex_1()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(inst.sync.label()),
        )
        .into_any_element()
}

fn meta(inst: &Instance) -> AnyElement {
    let loader = if inst.loader_version.is_empty() {
        inst.loader.label().to_string()
    } else {
        format!("{} {}", inst.loader.label(), inst.loader_version)
    };

    div()
        .px(px(16.))
        .pb(px(12.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_col()
                .rounded(px(8.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::line())
                .px(px(11.))
                .child(kv("Minecraft", inst.mc_version.clone(), false))
                .child(kv("Loader", loader, false))
                .child(kv("Branch", inst.branch.clone(), true))
                .child(kv("Repository", inst.repo_short(), true)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(widgets::section_label("Latest commit"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::line())
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text())
                                .line_clamp(2)
                                .child(commit_message(&inst.commit)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .font_family(theme::font_mono())
                                        .text_color(theme::moss())
                                        .child(commit_hash(&inst.commit)),
                                )
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(theme::text_faint())
                                        .child("HEAD → origin"),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

fn kv(label: &str, value: String, mono: bool) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .py(px(6.))
        .border_b_1()
        .border_color(theme::line_soft())
        .child(
            div()
                .flex_none()
                .text_size(px(10.5))
                .text_color(theme::text_faint())
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .text_size(px(10.5))
                .text_color(theme::text_dim())
                .text_align(gpui::TextAlign::Right)
                .truncate()
                .when(mono, |el| el.font_family(theme::font_mono()))
                .child(value),
        )
        .into_any_element()
}

fn activity(inst: &Instance) -> AnyElement {
    div()
        .px(px(16.))
        .pb(px(14.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(widgets::section_label("Recent commits"))
        .child(
            div().flex().flex_col().children(
                inst.recent
                    .iter()
                    .enumerate()
                    .map(|(ix, commit)| {
                        let last = ix + 1 == inst.recent.len();
                        div()
                            .relative()
                            .flex()
                            .gap(px(9.))
                            .pb(if last { px(0.) } else { px(10.) })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .w(px(7.))
                                    .child(
                                        div()
                                            .size(px(6.))
                                            .rounded_full()
                                            .bg(if ix == 0 {
                                                theme::moss()
                                            } else {
                                                theme::line()
                                            })
                                            .flex_none(),
                                    )
                                    .when(!last, |el| {
                                        el.child(
                                            div()
                                                .w(px(1.))
                                                .flex_1()
                                                .bg(theme::line_soft())
                                                .mt(px(3.)),
                                        )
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
                                            .text_size(px(10.5))
                                            .text_color(theme::text_dim())
                                            .truncate()
                                            .child(commit.message.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .text_size(px(9.))
                                                    .font_family(theme::font_mono())
                                                    .text_color(theme::text_faint())
                                                    .child(commit.hash.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(9.))
                                                    .text_color(theme::text_faint())
                                                    .child(commit.when.clone()),
                                            ),
                                    ),
                            )
                    })
                    .collect::<Vec<_>>(),
            ),
        )
        .into_any_element()
}

fn footer(app: &LauncherApp, inst: &Instance, cx: &mut Context<LauncherApp>) -> AnyElement {
    let id = inst.id.clone();
    let launch_busy = app.is_busy(&inst.id, BusyKind::Launch);
    let sync_busy = app.is_busy(&inst.id, BusyKind::Sync);
    let sync_color = if inst.sync.needs_attention() {
        theme::gold()
    } else {
        theme::text_faint()
    };

    let launch = {
        let id = id.clone();
        div()
            .id("btn-launch")
            .flex()
            .items_center()
            .justify_center()
            .gap(px(7.))
            .h(px(34.))
            .w_full()
            .rounded(px(7.))
            .bg(theme::moss())
            .text_color(theme::ink())
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .when(launch_busy, |el| el.opacity(0.7))
            .hover(|s| s.bg(gpui::rgb(0x9ce6a1)))
            .active(|s| s.bg(gpui::rgb(0x74c97c)))
            .child(widgets::icon_svg(
                if launch_busy {
                    icons::CLOCK
                } else {
                    icons::PLAY
                },
                15.,
                theme::ink(),
            ))
            .child(if launch_busy { "Starting…" } else { "Launch" })
            .on_click(cx.listener(move |this, _, window, cx| this.launch(id.clone(), window, cx)))
    };

    let action = |id: &'static str,
                  label: &'static str,
                  data: &'static [u8],
                  color: gpui::Rgba,
                  handler: Box<
        dyn Fn(&mut LauncherApp, &mut gpui::Window, &mut Context<LauncherApp>),
    >| {
        let mut el = div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.))
            .h(px(28.))
            .w_full()
            .rounded(px(6.))
            .bg(theme::raised())
            .border_1()
            .border_color(theme::line())
            .text_size(px(10.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::text_dim())
            .cursor_pointer()
            .hover(|s| s.bg(theme::raised_hover()).text_color(theme::text()))
            .child(widgets::icon_svg(data, 13., color))
            .child(label);

        // a bit of type erasure so the closure signature stays readable
        el = el.on_click(cx.listener(move |this, _, window, cx| handler(this, window, cx)));
        el
    };

    div()
        .flex_none()
        .p(px(14.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .border_t_1()
        .border_color(theme::line_soft())
        .child(launch)
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(8.))
                .child(action(
                    "btn-sync",
                    if sync_busy { "Syncing…" } else { "Sync" },
                    icons::SYNC,
                    sync_color,
                    Box::new({
                        let id = id.clone();
                        move |this, window, cx| this.sync(id.clone(), window, cx)
                    }),
                ))
                .child(action(
                    "btn-edit",
                    "Edit",
                    icons::EDIT,
                    theme::text_faint(),
                    Box::new({
                        let id = id.clone();
                        move |this, _window, cx| this.open_edit(id.clone(), cx)
                    }),
                ))
                .child(action(
                    "btn-folder",
                    "Folder",
                    icons::FOLDER,
                    theme::text_faint(),
                    Box::new({
                        let id = id.clone();
                        move |this, window, cx| this.open_folder(id.clone(), window, cx)
                    }),
                ))
                .child(action(
                    "btn-repo",
                    "Repository",
                    icons::EXTERNAL,
                    theme::text_faint(),
                    Box::new(move |this, window, cx| this.open_repo(id.clone(), window, cx)),
                )),
        )
        .into_any_element()
}

fn empty_panel(cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .w(px(theme::DETAILS_W))
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .bg(theme::panel())
        .border_l_1()
        .border_color(theme::line_soft())
        .child(widgets::icon_svg(icons::CUBE, 24., theme::text_faint()))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(theme::text_faint())
                .child("Select an instance"),
        )
        .child(widgets::ghost_button(
            "open-details",
            "Back to grid",
            None,
            theme::text_faint(),
            cx.listener(|this, _, _, cx| {
                this.details_open = false;
                cx.notify();
            }),
        ))
        .into_any_element()
}

fn commit_hash(commit: &str) -> String {
    commit
        .split_whitespace()
        .next()
        .unwrap_or(commit)
        .trim_end_matches('·')
        .to_string()
}

fn commit_message(commit: &str) -> String {
    let mut parts = commit.splitn(2, '·');
    parts.next();
    parts
        .next()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| commit.to_string())
}
