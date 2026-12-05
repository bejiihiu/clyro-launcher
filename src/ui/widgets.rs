//! tiny building blocks shared by the screens.

use gpui::{
    AnyElement, ClickEvent, Div, ElementId, FontWeight, Rgba, Svg, Window, div, prelude::*, px, svg,
};

use crate::theme;

pub fn icon_svg(data: &'static [u8], size: f32, color: Rgba) -> Svg {
    svg().data(data).size(px(size)).text_color(color)
}

/// stack the single-colour svg layers of a generated voxel icon.
pub fn voxel_icon(layers: &[crate::icons::VoxelLayer], size: f32) -> Div {
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .children(layers.iter().map(|layer| {
            div().absolute().left(px(0.)).top(px(0.)).child(
                svg()
                    .data(&layer.svg)
                    .size(px(size))
                    .text_color(layer.color),
            )
        }))
}

pub fn label(text: impl Into<gpui::SharedString>, size: f32, color: Rgba) -> Div {
    div()
        .text_size(px(size))
        .line_height(px(size * 1.35))
        .text_color(color)
        .child(text.into())
}

pub fn semibold(text: impl Into<gpui::SharedString>, size: f32, color: Rgba) -> Div {
    label(text, size, color).font_weight(FontWeight::SEMIBOLD)
}

pub fn section_label(text: &str) -> Div {
    div()
        .flex_none()
        .text_size(px(theme::TEXT_MICRO))
        .line_height(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::subtle())
        .child(text.to_uppercase())
}

pub fn key_hint(text: &str) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .h(px(19.))
        .px(px(6.))
        .rounded(px(theme::R_SM))
        .border_1()
        .border_color(theme::border())
        .bg(theme::bg().opacity(0.55))
        .text_size(px(theme::TEXT_MICRO))
        .font_family(theme::font_mono())
        .text_color(theme::subtle())
        .child(text.to_string())
}

/// filled moss button.
pub fn primary_button(
    id: impl Into<ElementId>,
    text: impl Into<gpui::SharedString>,
    icon_data: Option<&'static [u8]>,
    loading: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(7.))
        .h(px(theme::CONTROL_H))
        .px(px(13.))
        .rounded(px(theme::R_MD))
        .bg(theme::accent())
        .text_color(theme::bg())
        .text_size(px(theme::TEXT_SMALL + 1.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .when(loading, |el| el.opacity(0.66))
        .hover(|s| s.bg(theme::moss_bright()))
        .active(|s| s.bg(theme::moss_pressed()))
        .when_some(icon_data, |el, data| {
            el.child(icon_svg(data, 15., theme::bg()))
        })
        .child(text.into())
        .on_click(on_click)
        .into_any_element()
}

/// outlined surface button, used for sync/edit/folder/repo and the toolbar.
pub fn ghost_button(
    id: impl Into<ElementId>,
    text: impl Into<gpui::SharedString>,
    icon_data: Option<&'static [u8]>,
    icon_color: Rgba,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .h(px(theme::CONTROL_H))
        .px(px(11.))
        .rounded(px(theme::R_MD))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .text_size(px(theme::TEXT_SMALL))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::text())
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).border_color(theme::white_12()))
        .active(|s| s.bg(theme::surface_active()))
        .when_some(icon_data, |el, data| {
            el.child(icon_svg(data, 14., icon_color))
        })
        .child(text.into())
        .on_click(on_click)
        .into_any_element()
}

pub fn icon_button(
    id: impl Into<ElementId>,
    icon_data: &'static [u8],
    size: f32,
    color: Rgba,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(px(theme::R_MD))
        .text_color(color)
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .active(|s| s.bg(theme::surface_active()))
        .child(icon_svg(icon_data, size, color))
        .on_click(on_click)
        .into_any_element()
}

pub fn dot(color: Rgba, size: f32) -> Div {
    div().size(px(size)).rounded_full().bg(color).flex_none()
}

pub fn chip(text: impl Into<gpui::SharedString>, color: Rgba, wash: Rgba) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(4.))
        .h(px(20.))
        .px(px(7.))
        .rounded(px(theme::R_SM))
        .bg(wash)
        .text_size(px(theme::TEXT_MICRO))
        .line_height(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(text.into())
}

pub fn divider() -> Div {
    div().h(px(1.)).w_full().bg(theme::border_soft())
}

pub fn v_divider(height: f32) -> Div {
    div()
        .w(px(1.))
        .h(px(height))
        .bg(theme::border())
        .flex_none()
}

pub fn sync_chip(state: crate::app_state::InstanceHealth) -> AnyElement {
    use crate::app_state::InstanceHealth;
    let (color, wash) = match state {
        InstanceHealth::Working | InstanceHealth::Incomplete => {
            (theme::warning(), theme::gold_wash())
        }
        InstanceHealth::Failed => (theme::danger(), theme::danger_wash()),
        InstanceHealth::Locked => (theme::sky(), theme::sky_wash()),
        InstanceHealth::New => (theme::subtle(), theme::white_08()),
        InstanceHealth::Ready => (theme::success(), theme::moss_wash()),
    };
    chip(state.short(), color, wash).into_any_element()
}

// ---- screen scaffolding -------------------------------------------------
//
// the screens share one vocabulary: a scrollable page, a list panel with
// hairline rows, small row actions, toggle switches and progress bars. keep
// new screens on top of these instead of rebuilding the same divs.

pub fn page(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .overflow_y_scroll()
        .p(px(24.))
        .flex()
        .flex_col()
        .gap(px(16.))
}

pub fn list_panel() -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .overflow_hidden()
}

/// base card surface. screens add their own size and padding.
pub fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .overflow_hidden()
}

pub fn row(index: usize) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .h(px(theme::ROW_H))
        .px(px(14.))
        .when(index > 0, |el| {
            el.border_t_1().border_color(theme::border_soft())
        })
}

pub fn section(title: &str, hint: Option<String>) -> AnyElement {
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(section_label(title))
        .when_some(hint, |el, hint| {
            el.child(
                div()
                    .text_size(px(theme::TEXT_MICRO + 0.5))
                    .font_family(theme::font_mono())
                    .text_color(theme::subtle())
                    .child(hint),
            )
        })
        .into_any_element()
}

/// small bordered action used inside list rows and toolbars.
pub fn small_action(
    id: impl Into<ElementId>,
    label: impl Into<gpui::SharedString>,
    icon_data: Option<&'static [u8]>,
    color: Rgba,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .h(px(theme::CONTROL_H_SM))
        .px(px(9.))
        .rounded(px(theme::R_SM))
        .bg(theme::bg().opacity(0.35))
        .border_1()
        .border_color(theme::border())
        .text_size(px(theme::TEXT_SMALL))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::muted())
        .cursor_pointer()
        .hover(|s| {
            s.bg(theme::surface_hover())
                .border_color(theme::white_12())
                .text_color(theme::text())
        })
        .active(|s| s.bg(theme::surface_active()))
        .when_some(icon_data, |el, data| el.child(icon_svg(data, 11., color)))
        .child(label.into())
        .on_click(on_click)
        .into_any_element()
}

/// labelled text input used by the new-instance and edit dialogs.
pub fn text_field(
    id: impl Into<ElementId>,
    label: &str,
    value: &str,
    placeholder: &str,
    focused: bool,
    caret: bool,
    mono: bool,
    required: bool,
    on_focus: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if focused {
                            theme::text()
                        } else {
                            theme::muted()
                        })
                        .child(label.to_string()),
                )
                .when(required, |el| {
                    el.child(
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .text_color(theme::subtle())
                            .child("required"),
                    )
                }),
        )
        .child(
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(2.))
                .h(px(36.))
                .px(px(10.))
                .rounded(px(theme::R_MD))
                .bg(theme::bg())
                .border_1()
                .border_color(if focused {
                    theme::accent()
                } else {
                    theme::border()
                })
                .when(focused, |el| el.shadow(theme::shadow_focus()))
                .cursor_text()
                .text_size(px(theme::TEXT_BODY))
                .when(mono, |el| el.font_family(theme::font_mono()))
                .on_mouse_down(gpui::MouseButton::Left, on_focus)
                .when(value.is_empty(), |el| {
                    el.child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme::subtle())
                            .child(placeholder.to_string()),
                    )
                })
                .when(!value.is_empty(), |el| {
                    el.child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(theme::text())
                            .child(value.to_string()),
                    )
                })
                .when(caret, |el| {
                    el.child(div().w(px(1.5)).h(px(15.)).bg(theme::accent()).flex_none())
                }),
        )
        .into_any_element()
}

pub fn chip_tab(
    id: impl Into<ElementId>,
    label: impl Into<gpui::SharedString>,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(5.))
        .h(px(28.))
        .px(px(10.))
        .rounded(px(theme::R_MD))
        .cursor_pointer()
        .bg(if active {
            theme::surface_active()
        } else {
            theme::bg()
        })
        .border_1()
        .border_color(if active {
            theme::white_12()
        } else {
            theme::border_soft()
        })
        .text_size(px(theme::TEXT_SMALL))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme::text()
        } else {
            theme::subtle()
        })
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .child(label.into())
        .on_click(on_click)
        .into_any_element()
}

pub fn toggle_switch(active: bool) -> Div {
    div()
        .flex_none()
        .w(px(34.))
        .h(px(19.))
        .rounded_full()
        .bg(if active {
            theme::accent()
        } else {
            theme::surface_active()
        })
        .border_1()
        .border_color(if active {
            theme::accent()
        } else {
            theme::border()
        })
        .flex()
        .items_center()
        .p(px(2.))
        .when(active, |el| el.justify_end())
        .when(!active, |el| el.justify_start())
        .child(div().size(px(13.)).rounded_full().bg(if active {
            theme::bg()
        } else {
            theme::subtle()
        }))
}

pub fn toggle_row(
    id: impl Into<ElementId>,
    title: &str,
    desc: &str,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(16.))
        .px(px(16.))
        .py(px(12.))
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY + 0.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::subtle())
                        .child(desc.to_string()),
                ),
        )
        .child(toggle_switch(active))
        .on_click(on_click)
        .into_any_element()
}

pub fn progress(value: f32, color: Rgba) -> Div {
    let pct = value.clamp(0., 1.);
    div()
        .w_full()
        .h(px(6.))
        .rounded_full()
        .bg(theme::bg().opacity(0.7))
        .overflow_hidden()
        .child(
            div()
                .size_full()
                .flex()
                .child(div().h_full().flex_grow(pct.max(0.0001)).bg(color))
                .child(div().h_full().flex_grow((1. - pct).max(0.0001))),
        )
}

pub fn stat(value: impl Into<gpui::SharedString>, label: &str, color: Rgba) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .text_size(px(theme::TEXT_TITLE))
                .line_height(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(value.into()),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .text_color(theme::subtle())
                .child(label.to_string()),
        )
        .into_any_element()
}

pub fn empty_state(
    icon_data: &'static [u8],
    title: &str,
    body: &str,
    action: Option<AnyElement>,
) -> AnyElement {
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
                .gap(px(12.))
                .w(px(400.))
                .p(px(28.))
                .rounded(px(theme::R_LG))
                .bg(theme::surface().opacity(0.55))
                .border_1()
                .border_color(theme::border_soft())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(54.))
                        .rounded_full()
                        .bg(theme::surface())
                        .border_1()
                        .border_color(theme::border())
                        .child(icon_svg(icon_data, 22., theme::subtle())),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_TITLE - 2.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY))
                        .text_color(theme::muted())
                        .text_align(gpui::TextAlign::Center)
                        .child(body.to_string()),
                )
                .when_some(action, |el, action| el.child(action)),
        )
        .into_any_element()
}

/// inline error box used by dialogs and screens.
pub fn error_note(text: &str) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(7.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(theme::R_MD))
        .bg(theme::danger_wash())
        .border_1()
        .border_color(theme::danger().opacity(0.28))
        .child(div().flex_none().mt(px(1.)).child(icon_svg(
            crate::icons::WARNING,
            12.,
            theme::danger(),
        )))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::danger())
                .child(text.to_string()),
        )
        .into_any_element()
}

/// small activity indicator with a text label, for work that has no measurable
/// progress yet (starting, syncing, contacting a remote).
pub fn loading_strip(label: &str) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .children((0..3).map(|i| {
                    let alpha = match i {
                        0 => 0.9,
                        1 => 0.5,
                        _ => 0.22,
                    };
                    div()
                        .w(px(12.))
                        .h(px(2.))
                        .rounded_full()
                        .bg(theme::accent().opacity(alpha))
                })),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .text_color(theme::subtle())
                .child(label.to_string()),
        )
}

#[derive(Clone, Copy)]
pub enum ControlKind {
    Min,
    Max,
    Close,
}

pub fn window_control(id: &'static str, kind: ControlKind) -> AnyElement {
    let hover_bg = match kind {
        ControlKind::Close => theme::danger_wash(),
        _ => theme::surface_hover(),
    };

    let glyph: AnyElement = match kind {
        ControlKind::Min => div()
            .w(px(10.))
            .h(px(1.))
            .bg(theme::muted())
            .into_any_element(),
        ControlKind::Max => div()
            .w(px(9.))
            .h(px(9.))
            .border_1()
            .rounded(px(1.5))
            .border_color(theme::muted())
            .into_any_element(),
        ControlKind::Close => svg()
            .data(crate::icons::X)
            .size(px(12.))
            .text_color(theme::muted())
            .into_any_element(),
    };

    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(46.))
        .h(px(30.))
        .rounded(px(theme::R_SM))
        .hover(move |s| s.bg(hover_bg))
        .window_control_area(match kind {
            ControlKind::Min => gpui::WindowControlArea::Min,
            ControlKind::Max => gpui::WindowControlArea::Max,
            ControlKind::Close => gpui::WindowControlArea::Close,
        })
        .child(glyph)
        .into_any_element()
}
