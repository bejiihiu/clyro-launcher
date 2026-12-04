//! tiny building blocks shared by the screens.

use gpui::{
    AnyElement, ClickEvent, Div, ElementId, FontWeight, Rgba, Svg, Window, div, prelude::*, px,
    rgb, svg,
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
        .text_color(color)
        .child(text.into())
}

pub fn semibold(text: impl Into<gpui::SharedString>, size: f32, color: Rgba) -> Div {
    label(text, size, color).font_weight(FontWeight::SEMIBOLD)
}

pub fn section_label(text: &str) -> Div {
    div()
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(text.to_uppercase())
}

pub fn key_hint(text: &str) -> Div {
    div()
        .flex()
        .items_center()
        .h(px(18.))
        .px(px(5.))
        .rounded(px(4.))
        .border_1()
        .border_color(theme::line())
        .bg(theme::ink().opacity(0.5))
        .text_size(px(9.5))
        .font_family(theme::font_mono())
        .text_color(theme::text_faint())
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
        .h(px(34.))
        .px(px(14.))
        .rounded(px(6.))
        .bg(theme::moss())
        .text_color(theme::ink())
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .when(loading, |el| el.opacity(0.7))
        .hover(|s| s.bg(rgb(0x9ce6a1)))
        .active(|s| s.bg(rgb(0x74c97c)))
        .when_some(icon_data, |el, data| {
            el.child(icon_svg(data, 15., theme::ink()))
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
        .h(px(32.))
        .px(px(10.))
        .rounded(px(6.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line())
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::text())
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()).border_color(theme::white_12()))
        .active(|s| s.bg(theme::raised_active()))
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
        .rounded(px(6.))
        .text_color(color)
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()).text_color(theme::text()))
        .active(|s| s.bg(theme::raised_active()))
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
        .h(px(18.))
        .px(px(6.))
        .rounded(px(4.))
        .bg(wash)
        .text_size(px(9.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(text.into())
}

pub fn divider() -> Div {
    div().h(px(1.)).w_full().bg(theme::line_soft())
}

pub fn v_divider(height: f32) -> Div {
    div().w(px(1.)).h(px(height)).bg(theme::line()).flex_none()
}

pub fn branch_chip(branch: &str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(3.))
        .h(px(16.))
        .px(px(5.))
        .rounded(px(3.))
        .bg(theme::ink().opacity(0.55))
        .border_1()
        .border_color(theme::line_soft())
        .text_size(px(9.))
        .font_family(theme::font_mono())
        .text_color(theme::text_faint())
        .child(icon_svg(crate::icons::FORK, 9., theme::text_faint()))
        .child(branch.to_string())
        .into_any_element()
}

pub fn sync_chip(state: crate::service::SyncState) -> AnyElement {
    use crate::service::SyncState;
    let (color, wash) = match state {
        SyncState::Behind(_) => (theme::gold(), theme::gold_wash()),
        SyncState::LocalChanges => (theme::sky(), gpui::rgba(0x86b7d81f)),
        SyncState::Synced => (theme::moss(), theme::moss_wash()),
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
        .p(px(20.))
        .flex()
        .flex_col()
        .gap(px(14.))
}

pub fn list_panel() -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .rounded(px(10.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line())
        .overflow_hidden()
}

pub fn row(index: usize) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(52.))
        .px(px(12.))
        .when(index > 0, |el| {
            el.border_t_1().border_color(theme::line_soft())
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
                    .text_size(px(10.))
                    .font_family(theme::font_mono())
                    .text_color(theme::text_faint())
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
        .h(px(26.))
        .px(px(8.))
        .rounded(px(5.))
        .bg(theme::ink().opacity(0.45))
        .border_1()
        .border_color(theme::line())
        .text_size(px(10.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::text_dim())
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()).text_color(theme::text()))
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
        .gap(px(5.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text_dim())
                        .child(label.to_string()),
                )
                .when(required, |el| {
                    el.child(
                        div()
                            .text_size(px(9.5))
                            .text_color(theme::text_faint())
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
                .rounded(px(6.))
                .bg(theme::ink())
                .border_1()
                .border_color(if focused {
                    theme::moss()
                } else {
                    theme::line()
                })
                .cursor_text()
                .text_size(px(11.5))
                .when(mono, |el| el.font_family(theme::font_mono()))
                .on_mouse_down(gpui::MouseButton::Left, on_focus)
                .when(value.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(theme::text_faint())
                            .child(placeholder.to_string()),
                    )
                })
                .when(!value.is_empty(), |el| {
                    el.child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(theme::text())
                            .child(value.to_string()),
                    )
                })
                .when(caret, |el| {
                    el.child(div().w(px(1.5)).h(px(14.)).bg(theme::moss()).flex_none())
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
        .h(px(26.))
        .px(px(9.))
        .rounded(px(5.))
        .cursor_pointer()
        .bg(if active {
            theme::raised_active()
        } else {
            theme::ink()
        })
        .border_1()
        .border_color(if active {
            theme::white_12()
        } else {
            theme::line_soft()
        })
        .text_size(px(10.5))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme::text()
        } else {
            theme::text_faint()
        })
        .hover(|s| s.text_color(theme::text()))
        .child(label.into())
        .on_click(on_click)
        .into_any_element()
}

pub fn toggle_switch(active: bool) -> Div {
    div()
        .flex_none()
        .w(px(30.))
        .h(px(17.))
        .rounded_full()
        .bg(if active {
            theme::moss()
        } else {
            theme::raised_active()
        })
        .border_1()
        .border_color(if active { theme::moss() } else { theme::line() })
        .flex()
        .items_center()
        .p(px(2.))
        .when(active, |el| el.justify_end())
        .when(!active, |el| el.justify_start())
        .child(div().size(px(11.)).rounded_full().bg(if active {
            theme::ink()
        } else {
            theme::text_faint()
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
        .gap(px(14.))
        .px(px(14.))
        .py(px(11.))
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::text_faint())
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
        .h(px(5.))
        .rounded_full()
        .bg(theme::ink().opacity(0.7))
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
        .gap(px(1.))
        .child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(value.into()),
        )
        .child(
            div()
                .text_size(px(9.5))
                .text_color(theme::text_faint())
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
                .gap(px(10.))
                .w(px(360.))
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
                        .child(icon_svg(icon_data, 20., theme::text_faint())),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_dim())
                        .text_align(gpui::TextAlign::Center)
                        .child(body.to_string()),
                )
                .when_some(action, |el, action| el.child(action)),
        )
        .into_any_element()
}

#[derive(Clone, Copy)]
pub enum ControlKind {
    Min,
    Max,
    Close,
}

pub fn window_control(id: &'static str, kind: ControlKind) -> AnyElement {
    let hover_bg = match kind {
        ControlKind::Close => theme::danger(),
        _ => theme::raised_hover(),
    };

    let glyph: AnyElement = match kind {
        ControlKind::Min => div()
            .w(px(10.))
            .h(px(1.))
            .bg(theme::text_dim())
            .into_any_element(),
        ControlKind::Max => div()
            .w(px(9.))
            .h(px(9.))
            .border_1()
            .rounded(px(1.5))
            .border_color(theme::text_dim())
            .into_any_element(),
        ControlKind::Close => svg()
            .data(crate::icons::X)
            .size(px(12.))
            .text_color(theme::text_dim())
            .into_any_element(),
    };

    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(44.))
        .h(px(28.))
        .rounded(px(5.))
        .hover(move |s| s.bg(hover_bg))
        .window_control_area(match kind {
            ControlKind::Min => gpui::WindowControlArea::Min,
            ControlKind::Max => gpui::WindowControlArea::Max,
            ControlKind::Close => gpui::WindowControlArea::Close,
        })
        .child(glyph)
        .into_any_element()
}
