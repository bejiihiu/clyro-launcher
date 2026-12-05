//! the instances screen: title row, search/filter toolbar, grid or list.

use gpui::{
    AnyElement, Context, FontWeight, MouseButton, Window, div, linear_color_stop, linear_gradient,
    prelude::*, px, rgba,
};

use crate::app::{Focus, LauncherApp, Nav, ViewMode};
use crate::app_state::Instance;
use crate::icons;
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
        .bg(theme::bg())
        .child(header(app, content_w, cx))
        .child(content(app, cols, cx))
        .into_any_element()
}

fn header(app: &LauncherApp, content_w: f32, cx: &mut Context<LauncherApp>) -> AnyElement {
    let total = app.instances().len();
    let needs = app.attention_count();
    let subtitle = if app.nav == Nav::Instances {
        if app.loading() {
            "Opening the launcher…".to_string()
        } else if app.startup_error().is_some() {
            "The launcher could not start".to_string()
        } else if total == 0 {
            "Nothing installed yet".to_string()
        } else if needs == 0 {
            format!("{total} environments · everything is installed")
        } else {
            format!(
                "{total} environments · {needs} need{} an install or repair",
                if needs == 1 { "s" } else { "" }
            )
        }
    } else {
        app.nav.blurb().to_string()
    };

    div()
        .flex_none()
        .px(px(24.))
        .pt(px(22.))
        .pb(px(16.))
        .flex()
        .flex_col()
        .gap(px(18.))
        .border_b_1()
        .border_color(theme::border_soft())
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
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_DISPLAY))
                                .line_height(px(27.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(app.nav.label()),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .text_color(theme::muted())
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
            app.loading() || app.startup_error().is_some(),
            cx.listener(|this, _, _, cx| this.open_modal(cx)),
        ),
        Nav::Installations => widgets::ghost_button(
            "btn-refresh-library",
            "Refresh",
            Some(icons::SYNC),
            theme::subtle(),
            cx.listener(|this, _, window, cx| this.refresh_instances(window, cx)),
        ),
        Nav::Downloads => div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(widgets::ghost_button(
                "btn-clear-finished",
                "Clear finished",
                Some(icons::TRASH),
                theme::subtle(),
                cx.listener(|this, _, window, cx| this.clear_finished(window, cx)),
            ))
            .child(widgets::primary_button(
                "btn-add-url",
                "Add URL",
                Some(icons::PLUS),
                false,
                cx.listener(|this, _, _, cx| this.open_add_download(cx)),
            ))
            .into_any_element(),
        Nav::Modpacks => div().into_any_element(),
        Nav::Versions => widgets::ghost_button(
            "btn-refresh-catalog",
            "Refresh catalog",
            Some(icons::SYNC),
            theme::subtle(),
            cx.listener(|this, _, window, cx| this.refresh_catalog(window, cx)),
        ),
        Nav::Java => widgets::ghost_button(
            "btn-java-scan",
            "Scan runtimes",
            Some(icons::SYNC),
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.discover_java(cx)),
        ),
        Nav::Storage => widgets::primary_button(
            "btn-add-root",
            "Add root",
            Some(icons::PLUS),
            false,
            cx.listener(|this, _, _, cx| this.open_add_root(cx)),
        ),
        Nav::Backups => widgets::primary_button(
            "btn-create-backup",
            "Create backup",
            Some(icons::CLOCK),
            false,
            cx.listener(|this, _, _, cx| this.create_backup(cx)),
        ),
        Nav::Diagnostics => widgets::ghost_button(
            "btn-diag-bundle",
            "Export bundle",
            Some(icons::EXTERNAL),
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.open_bundle(cx)),
        ),
        Nav::Accounts => div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(widgets::ghost_button(
                "btn-add-profile",
                "Add profile",
                Some(icons::PLUS),
                theme::subtle(),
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
    let compact = content_w < 600.;
    let search_w = if compact {
        (content_w - 336.).clamp(140., 280.)
    } else {
        280.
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
                    .h(px(26.))
                    .pl(px(8.))
                    .pr(px(6.))
                    .rounded(px(theme::R_SM))
                    .bg(theme::moss_wash())
                    .border_1()
                    .border_color(theme::accent().opacity(0.22))
                    .text_size(px(theme::TEXT_SMALL))
                    .text_color(theme::accent())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::accent().opacity(0.18)))
                    .child(loader.label())
                    .child(widgets::icon_svg(icons::X, 11., theme::accent()))
                    .on_click(cx.listener(|this, _, _, cx| this.set_filter(None, cx))),
            )
        })
        .child(div().flex_1())
        .when(!compact, |el| {
            el.child(
                div()
                    .text_size(px(theme::TEXT_MICRO + 0.5))
                    .font_family(theme::font_mono())
                    .text_color(theme::subtle())
                    .child(count_text),
            )
        })
        .child(widgets::v_divider(20.))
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
        .h(px(theme::CONTROL_H))
        .px(px(10.))
        .rounded(px(theme::R_MD))
        .bg(theme::surface())
        .border_1()
        .border_color(if focused {
            theme::accent()
        } else {
            theme::border()
        })
        .when(focused, |el| el.shadow(theme::shadow_focus()))
        .text_size(px(theme::TEXT_BODY))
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
                theme::accent()
            } else {
                theme::subtle()
            },
        ))
        .when(show_placeholder, |el| {
            el.child(
                div()
                    .flex_1()
                    .text_color(theme::subtle())
                    .child("Search instances"),
            )
            .when(width >= 240., |el| el.child(widgets::key_hint("Ctrl K")))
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
                el.child(div().w(px(1.5)).h(px(14.)).bg(theme::accent()).flex_none())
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
        .h(px(theme::CONTROL_H))
        .px(px(10.))
        .rounded(px(theme::R_MD))
        .bg(if open {
            theme::surface_hover()
        } else {
            theme::surface()
        })
        .border_1()
        .border_color(if open {
            theme::white_12()
        } else {
            theme::border()
        })
        .text_size(px(theme::TEXT_SMALL))
        .text_color(theme::muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .child(widgets::icon_svg(icons::FILTER, 14., theme::subtle()))
        .child("Filter")
        .child(widgets::icon_svg(icons::CHEVRON_DOWN, 12., theme::subtle()))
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
            .w(px(30.))
            .h(px(26.))
            .rounded(px(theme::R_SM))
            .cursor_pointer()
            .bg(if active {
                theme::surface_active()
            } else {
                theme::surface()
            })
            .text_color(if active {
                theme::text()
            } else {
                theme::subtle()
            })
            .hover(|s| s.text_color(theme::text()))
            .child(widgets::icon_svg(
                data,
                14.,
                if active {
                    theme::text()
                } else {
                    theme::subtle()
                },
            ))
            .on_click(cx.listener(move |this, _, _, cx| this.set_view(mode, cx)))
    };

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(theme::R_MD))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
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
    if let Some((code, message)) = app.startup_error() {
        return widgets::empty_state(
            icons::WARNING,
            "The launcher could not start",
            &format!("[{code}] {message}"),
            None,
        );
    }
    if app.loading() {
        return widgets::empty_state(
            icons::CLOCK,
            "Opening the launcher",
            "Loading the database, storage roots and account session.",
            None,
        );
    }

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
            .p(px(24.))
            .child(
                div()
                    .grid()
                    .grid_cols(cols.max(1) as u16)
                    .gap(px(16.))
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
            .p(px(24.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .rounded(px(theme::R_LG))
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::border())
                    .overflow_hidden()
                    .child(list_head())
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

fn list_head() -> AnyElement {
    div()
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
        .child(div().w(px(34.)).flex_none())
        .child(div().flex_1().child("INSTANCE"))
        .child(div().w(px(120.)).child("LOADER"))
        .child(div().w(px(110.)).child("STATE"))
        .child(div().w(px(82.)).child("LAST PLAYED"))
        .child(div().w(px(14.)).flex_none())
        .into_any_element()
}

fn card(app: &LauncherApp, inst: &Instance, cx: &mut Context<LauncherApp>) -> AnyElement {
    let selected = app.selected.as_deref() == Some(inst.id.as_str());
    let busy = app.any_busy(&inst.id);
    let compact = app.settings.compact_cards;
    let accent_wash = rgba((inst.accent << 8) | 0x1c);
    let accent_soft = rgba((inst.accent << 8) | 0x06);
    let accent_edge = rgba((inst.accent << 8) | 0x80);
    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let id = inst.id.clone();

    div()
        .id(format!("card-{}", inst.id))
        .relative()
        .flex()
        .flex_col()
        .h(px(if compact { 154. } else { 178. }))
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(if selected {
            theme::accent()
        } else {
            theme::border()
        })
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| {
            s.bg(theme::surface_hover()).border_color(if selected {
                theme::accent()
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
                .h(px(if compact { 76. } else { 92. }))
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
                .border_color(theme::border_soft())
                .child(widgets::voxel_icon(&voxel, if compact { 44. } else { 50. }))
                // the instance accent reads as a material spine, not a glow
                .child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .right(px(0.))
                        .bottom(px(0.))
                        .h(px(2.))
                        .bg(accent_edge),
                )
                .when(inst.health.needs_attention() || inst.is_running(), |el| {
                    el.child(state_badge(inst))
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .p(px(12.))
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY + 1.))
                        .line_height(px(17.))
                        .font_weight(FontWeight::SEMIBOLD)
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
                        .child(inst.loader_line()),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(widgets::sync_chip(inst.health))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .when(busy, |el| el.child(widgets::dot(theme::warning(), 5.)))
                                .child(div().text_size(px(9.5)).text_color(theme::subtle()).child(
                                    if busy {
                                        "working…".to_string()
                                    } else {
                                        inst.last_played.clone()
                                    },
                                )),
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

fn state_badge(inst: &Instance) -> AnyElement {
    let color = if inst.is_running() {
        theme::accent()
    } else {
        super::screens::health_color(inst.health)
    };
    div()
        .absolute()
        .top(px(8.))
        .right(px(8.))
        .flex()
        .items_center()
        .gap(px(4.))
        .h(px(20.))
        .px(px(7.))
        .rounded(px(theme::R_SM))
        .bg(theme::bg().opacity(0.78))
        .border_1()
        .border_color(theme::white_08())
        .child(widgets::dot(color, 5.))
        .child(
            div()
                .text_size(px(9.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(inst.state_line()),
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
        .relative()
        .flex()
        .items_center()
        .gap(px(12.))
        .h(px(theme::ROW_H))
        .px(px(14.))
        .cursor_pointer()
        .bg(if selected {
            theme::surface_hover()
        } else {
            theme::surface()
        })
        .when(index > 0, |el| {
            el.border_t_1().border_color(theme::border_soft())
        })
        .hover(|s| s.bg(theme::surface_hover()))
        .when(selected, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(10.))
                    .bottom(px(10.))
                    .w(px(2.))
                    .rounded_full()
                    .bg(theme::accent()),
            )
        })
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
                .rounded(px(theme::R_MD))
                .bg(theme::bg().opacity(0.5))
                .border_1()
                .border_color(theme::border_soft())
                .child(widgets::voxel_icon(&voxel, 28.)),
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
                        .text_size(px(theme::TEXT_BODY + 0.5))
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
                .w(px(120.))
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .font_family(theme::font_mono())
                .text_color(theme::muted())
                .truncate()
                .child(inst.loader_line()),
        )
        .child(
            div()
                .flex()
                .w(px(110.))
                .child(widgets::sync_chip(inst.health)),
        )
        .child(
            div()
                .w(px(82.))
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .truncate()
                .child(inst.last_played.clone()),
        )
        .child(widgets::icon_svg(
            icons::CHEVRON_RIGHT,
            14.,
            theme::subtle(),
        ))
        .into_any_element()
}

fn empty_search(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let query = app.search.trim().to_string();
    let filtered = app.filter.is_some();
    let title = if !query.is_empty() {
        format!("No instances match “{query}”")
    } else if filtered {
        "Nothing uses this loader".to_string()
    } else {
        "No instances yet".to_string()
    };
    let body = if !query.is_empty() || filtered {
        "Try a different name, loader or version."
    } else {
        "Create an instance with a Minecraft version and an optional loader to get a game folder."
    };

    let action = widgets::ghost_button(
        "reset-search",
        if !query.is_empty() {
            "Clear search"
        } else if filtered {
            "Clear filters"
        } else {
            "New Instance"
        },
        None,
        theme::subtle(),
        cx.listener(|this, _, _, cx| {
            if this.search.is_empty() && this.filter.is_none() {
                this.open_modal(cx);
            } else {
                this.clear_search(cx);
                this.set_filter(None, cx);
            }
            this.focus = Focus::None;
            cx.notify();
        }),
    );

    widgets::empty_state(icons::GRID, &title, body, Some(action))
}

/// count of columns that fit into `width` for the card grid.
pub fn grid_cols(width: f32) -> usize {
    const MIN_CARD: f32 = 176.;
    const GAP: f32 = 16.;
    (((width + GAP) / (MIN_CARD + GAP)).floor() as usize).clamp(1, 6)
}

pub fn content_width(window: &Window, details_open: bool) -> f32 {
    let total = f32::from(window.viewport_size().width);
    let details = if details_open { theme::DETAILS_W } else { 0. };
    (total - theme::SIDEBAR_W - details - 48.).max(320.)
}
