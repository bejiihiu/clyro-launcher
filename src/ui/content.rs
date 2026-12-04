//! the instances screen: title row, search/filter toolbar, grid or list.

use gpui::{
    AnyElement, Context, FontWeight, MouseButton, TextAlign, Window, div, linear_color_stop,
    linear_gradient, prelude::*, px, rgba,
};

use crate::app::{Focus, LauncherApp, Nav, ViewMode};
use crate::icons;
use crate::service::{Instance, SyncState};
use crate::theme;
use crate::ui::widgets;

pub fn main_area(
    app: &LauncherApp,
    cols: usize,
    content_w: f32,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .bg(theme::ink())
        .child(header(app, content_w, cx))
        .child(content(app, cols, cx))
        .into_any_element()
}

fn header(app: &LauncherApp, content_w: f32, cx: &mut Context<LauncherApp>) -> AnyElement {
    let total = app.instances().len();
    let needs = app.needs_sync();
    let subtitle = if app.nav == Nav::Instances {
        if needs == 0 {
            format!("{total} environments · everything is in sync")
        } else {
            format!(
                "{total} environments · {needs} need{} a sync",
                if needs == 1 { "s" } else { "" }
            )
        }
    } else {
        app.nav.blurb().to_string()
    };

    div()
        .flex_none()
        .px(px(22.))
        .pt(px(20.))
        .pb(px(14.))
        .flex()
        .flex_col()
        .gap(px(16.))
        .border_b_1()
        .border_color(theme::line_soft())
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(16.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(21.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(app.nav.label()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text_dim())
                                .child(subtitle),
                        ),
                )
                .child(header_action(app, cx)),
        )
        .when(app.nav == Nav::Instances, |el| {
            el.child(toolbar(app, content_w, cx))
        })
        .into_any_element()
}

fn header_action(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    match app.nav {
        Nav::Instances => widgets::primary_button(
            "btn-new-instance",
            "New Instance",
            Some(icons::PLUS),
            false,
            cx.listener(|this, _, _, cx| this.open_modal(cx)),
        ),
        Nav::Repositories => widgets::primary_button(
            "btn-fetch-all",
            "Fetch all",
            Some(icons::SYNC),
            false,
            cx.listener(|this, _, window, cx| this.fetch_all(window, cx)),
        ),
        Nav::Downloads => widgets::ghost_button(
            "btn-clear-finished",
            "Clear finished",
            Some(icons::TRASH),
            theme::text_faint(),
            cx.listener(|this, _, window, cx| this.clear_finished(window, cx)),
        ),
        Nav::Modpacks => widgets::ghost_button(
            "btn-refresh-catalog",
            "Refresh catalog",
            Some(icons::SYNC),
            theme::text_faint(),
            cx.listener(|this, _, window, cx| this.refresh_catalog(window, cx)),
        ),
        Nav::Versions => widgets::ghost_button(
            "btn-check-updates",
            "Check for updates",
            Some(icons::DOWNLOAD),
            theme::text_faint(),
            cx.listener(|this, _, window, cx| this.check_updates(window, cx)),
        ),
        Nav::Accounts => div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(widgets::ghost_button(
                "btn-add-profile",
                "Add profile",
                Some(icons::PLUS),
                theme::text_faint(),
                cx.listener(|this, _, _, cx| this.open_account_form(cx)),
            ))
            .child(widgets::primary_button(
                "btn-ms-signin",
                "Microsoft",
                Some(icons::GLOBE),
                false,
                cx.listener(|this, _, window, cx| this.start_microsoft_login(window, cx)),
            ))
            .into_any_element(),
        Nav::Settings => div().into_any_element(),
    }
}

fn toolbar(app: &LauncherApp, content_w: f32, cx: &mut Context<LauncherApp>) -> AnyElement {
    let filtered = app.filtered().len();
    let total = app.instances().len();
    let count_text = if filtered == total {
        format!("{total} instances")
    } else {
        format!("{filtered} of {total} instances")
    };
    let compact = content_w < 560.;
    let search_w = if compact {
        (content_w - 330.).clamp(130., 276.)
    } else {
        276.
    };

    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(search_field(app, search_w, cx))
        .child(filter_button(app, cx))
        .when_some(app.filter, |el, loader| {
            el.child(
                div()
                    .id("clear-filter")
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .h(px(24.))
                    .pl(px(7.))
                    .pr(px(5.))
                    .rounded(px(4.))
                    .bg(theme::moss_wash())
                    .text_size(px(10.5))
                    .text_color(theme::moss())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::moss().opacity(0.18)))
                    .child(loader.label())
                    .child(widgets::icon_svg(icons::X, 11., theme::moss()))
                    .on_click(cx.listener(|this, _, _, cx| this.set_filter(None, cx))),
            )
        })
        .child(div().flex_1())
        .when(!compact, |el| {
            el.child(
                div()
                    .text_size(px(10.5))
                    .font_family(theme::font_mono())
                    .text_color(theme::text_faint())
                    .child(count_text),
            )
        })
        .child(widgets::v_divider(18.))
        .child(view_switch(app, cx))
        .into_any_element()
}

fn search_field(app: &LauncherApp, width: f32, cx: &mut Context<LauncherApp>) -> AnyElement {
    let focused = app.focus == Focus::Search;
    let empty = app.search.is_empty();
    let show_placeholder = empty && !focused;
    let show_caret = focused && app.caret_on;

    div()
        .id("search")
        .flex()
        .items_center()
        .gap(px(7.))
        .w(px(width))
        .h(px(32.))
        .px(px(9.))
        .rounded(px(6.))
        .bg(theme::raised())
        .border_1()
        .border_color(if focused {
            theme::moss()
        } else {
            theme::line()
        })
        .text_size(px(11.5))
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.focus = Focus::Search;
                this.filter_open = false;
                cx.notify();
            }),
        )
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            if this.focus == Focus::Search {
                this.focus = Focus::None;
                cx.notify();
            }
        }))
        .child(widgets::icon_svg(
            icons::SEARCH,
            14.,
            if focused {
                theme::moss()
            } else {
                theme::text_faint()
            },
        ))
        .when(show_placeholder, |el| {
            el.child(
                div()
                    .flex_1()
                    .text_color(theme::text_faint())
                    .child("Search instances"),
            )
            .when(width >= 230., |el| el.child(widgets::key_hint("Ctrl K")))
        })
        .when(!show_placeholder, |el| {
            el.child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(theme::text())
                    .child(app.search.clone()),
            )
            .when(show_caret, |el| {
                el.child(div().w(px(1.5)).h(px(13.)).bg(theme::moss()).flex_none())
            })
        })
        .into_any_element()
}

fn filter_button(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let open = app.filter_open;
    div()
        .id("filter")
        .flex()
        .items_center()
        .gap(px(6.))
        .h(px(32.))
        .px(px(9.))
        .rounded(px(6.))
        .bg(if open {
            theme::raised_hover()
        } else {
            theme::raised()
        })
        .border_1()
        .border_color(if open {
            theme::white_12()
        } else {
            theme::line()
        })
        .text_size(px(11.5))
        .text_color(theme::text_dim())
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()).text_color(theme::text()))
        .child(widgets::icon_svg(icons::FILTER, 14., theme::text_faint()))
        .child("Filter")
        .child(widgets::icon_svg(
            icons::CHEVRON_DOWN,
            12.,
            theme::text_faint(),
        ))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                this.filter_at = event.position;
                this.filter_open = !this.filter_open;
                this.menu = None;
                cx.notify();
            }),
        )
        .into_any_element()
}

fn view_switch(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let segment = |mode: ViewMode, data: &'static [u8], id: &'static str| {
        let active = app.view == mode;
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(28.))
            .h(px(24.))
            .rounded(px(4.))
            .cursor_pointer()
            .bg(if active {
                theme::raised_active()
            } else {
                theme::raised()
            })
            .text_color(if active {
                theme::text()
            } else {
                theme::text_faint()
            })
            .hover(|s| s.text_color(theme::text()))
            .child(widgets::icon_svg(
                data,
                14.,
                if active {
                    theme::text()
                } else {
                    theme::text_faint()
                },
            ))
            .on_click(cx.listener(move |this, _, _, cx| this.set_view(mode, cx)))
    };

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(6.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line())
        .child(segment(ViewMode::Grid, icons::GRID, "view-grid"))
        .child(segment(ViewMode::List, icons::LIST, "view-list"))
        .into_any_element()
}

fn content(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    if app.nav != Nav::Instances {
        return super::screens::screen(app, cols, cx);
    }

    instances_screen(app, cols, cx)
}

fn instances_screen(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let instances = app.filtered();
    if instances.is_empty() {
        return empty_search(app, cx);
    }

    match app.view {
        ViewMode::Grid => div()
            .id("instances-scroll")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .p(px(20.))
            .child(
                div()
                    .grid()
                    .grid_cols(cols.max(1) as u16)
                    .gap(px(14.))
                    .children(
                        instances
                            .iter()
                            .map(|inst| card(app, inst, cx))
                            .collect::<Vec<_>>(),
                    ),
            )
            .into_any_element(),
        ViewMode::List => div()
            .id("instances-list-scroll")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .p(px(20.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .rounded(px(10.))
                    .bg(theme::raised())
                    .border_1()
                    .border_color(theme::line())
                    .overflow_hidden()
                    .children(
                        instances
                            .iter()
                            .enumerate()
                            .map(|(ix, inst)| list_row(app, inst, ix, cx))
                            .collect::<Vec<_>>(),
                    ),
            )
            .into_any_element(),
    }
}

fn card(app: &LauncherApp, inst: &Instance, cx: &mut Context<LauncherApp>) -> AnyElement {
    let selected = app.selected.as_deref() == Some(inst.id.as_str());
    let busy = app.any_busy(&inst.id);
    let compact = app.settings.compact_cards;
    let accent_wash = rgba((inst.accent << 8) | 0x24);
    let accent_soft = rgba((inst.accent << 8) | 0x0a);
    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let id = inst.id.clone();

    div()
        .id(format!("card-{}", inst.id))
        .relative()
        .flex()
        .flex_col()
        .h(px(if compact { 148. } else { 170. }))
        .rounded(px(10.))
        .bg(theme::raised())
        .border_1()
        .border_color(if selected {
            theme::moss()
        } else {
            theme::line()
        })
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| {
            s.bg(theme::raised_hover()).border_color(if selected {
                theme::moss()
            } else {
                theme::white_12()
            })
        })
        .when(selected, |el| {
            el.shadow(theme::shadow_glow(theme::moss_wash()))
        })
        .child(
            div()
                .relative()
                .flex_none()
                .h(px(if compact { 72. } else { 88. }))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(linear_gradient(
                    180.,
                    linear_color_stop(accent_wash, 0.),
                    linear_color_stop(accent_soft, 1.),
                ))
                .border_b_1()
                .border_color(theme::line_soft())
                .child(widgets::voxel_icon(&voxel, 48.))
                .when(inst.sync.needs_attention(), |el| {
                    el.child(sync_badge(inst.sync))
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .p(px(10.))
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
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
                        .child(inst.loader_line()),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(widgets::branch_chip(&inst.branch))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .when(busy, |el| el.child(widgets::dot(theme::gold(), 5.)))
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(theme::text_faint())
                                        .child(if busy {
                                            "working…".to_string()
                                        } else {
                                            inst.last_played.clone()
                                        }),
                                ),
                        ),
                ),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx)))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener({
                let id = inst.id.clone();
                move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.open_context_menu(id.clone(), event.position, cx)
                }
            }),
        )
        .into_any_element()
}

fn sync_badge(state: SyncState) -> AnyElement {
    let color = match state {
        SyncState::Behind(_) => theme::gold(),
        SyncState::LocalChanges => theme::sky(),
        SyncState::Synced => theme::moss(),
    };
    div()
        .absolute()
        .top(px(8.))
        .right(px(8.))
        .flex()
        .items_center()
        .gap(px(4.))
        .h(px(18.))
        .px(px(6.))
        .rounded(px(4.))
        .bg(theme::ink().opacity(0.72))
        .border_1()
        .border_color(theme::white_08())
        .child(widgets::dot(color, 5.))
        .child(
            div()
                .text_size(px(9.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(state.short()),
        )
        .into_any_element()
}

fn list_row(
    app: &LauncherApp,
    inst: &Instance,
    index: usize,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let selected = app.selected.as_deref() == Some(inst.id.as_str());
    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let id = inst.id.clone();

    div()
        .id(format!("row-{}", inst.id))
        .flex()
        .items_center()
        .gap(px(12.))
        .h(px(58.))
        .px(px(12.))
        .cursor_pointer()
        .bg(if selected {
            theme::raised_hover()
        } else {
            theme::raised()
        })
        .when(index > 0, |el| {
            el.border_t_1().border_color(theme::line_soft())
        })
        .hover(|s| s.bg(theme::raised_hover()))
        .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx)))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener({
                let id = inst.id.clone();
                move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.open_context_menu(id.clone(), event.position, cx)
                }
            }),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(34.))
                .rounded(px(8.))
                .bg(theme::ink().opacity(0.5))
                .border_1()
                .border_color(theme::line_soft())
                .child(widgets::voxel_icon(&voxel, 28.)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(
                    div()
                        .text_size(px(12.5))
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
                .w(px(110.))
                .text_size(px(10.5))
                .font_family(theme::font_mono())
                .text_color(theme::text_dim())
                .truncate()
                .child(inst.loader_line()),
        )
        .child(
            div()
                .w(px(78.))
                .text_size(px(10.5))
                .text_color(theme::text_faint())
                .truncate()
                .child(format!("{} mods", inst.mods)),
        )
        .child(div().flex().w(px(96.)).child(widgets::sync_chip(inst.sync)))
        .child(
            div()
                .w(px(72.))
                .text_size(px(10.))
                .text_color(theme::text_faint())
                .child(inst.last_played.clone()),
        )
        .child(widgets::icon_svg(
            icons::CHEVRON_DOWN,
            14.,
            theme::text_faint(),
        ))
        .into_any_element()
}

fn empty_search(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let query = app.search.trim().to_string();
    let title = if query.is_empty() {
        "Nothing matches this filter".to_string()
    } else {
        format!("No instances match “{query}”")
    };

    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .w(px(340.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(46.))
                        .rounded_full()
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::line())
                        .child(widgets::icon_svg(icons::SEARCH, 20., theme::text_faint())),
                )
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text_dim())
                        .text_align(TextAlign::Center)
                        .child("Try a different name, loader or branch."),
                )
                .child(
                    div()
                        .id("reset-search")
                        .mt(px(4.))
                        .h(px(30.))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::line())
                        .text_size(px(11.5))
                        .text_color(theme::text())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::raised_hover()))
                        .child("Clear search")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.clear_search(cx);
                            this.set_filter(None, cx);
                            this.focus = Focus::None;
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}

/// count of columns that fit into `width` for the card grid.
pub fn grid_cols(width: f32) -> usize {
    const MIN_CARD: f32 = 172.;
    const GAP: f32 = 14.;
    (((width + GAP) / (MIN_CARD + GAP)).floor() as usize).clamp(1, 6)
}

pub fn content_width(window: &Window, details_open: bool) -> f32 {
    let total = f32::from(window.viewport_size().width);
    let details = if details_open { theme::DETAILS_W } else { 0. };
    (total - theme::SIDEBAR_W - details - 40.).max(320.)
}
