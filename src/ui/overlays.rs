//! window chrome and everything that floats above the main layout:
//! titlebar, offline notice, filter dropdown, context menu, dialogs, toast.

use gpui::{AnyElement, Context, FontWeight, MouseButton, Window, div, prelude::*, px};

use crate::app::{
    AuxDialog, AuxField, Field, Focus, LauncherApp, MsLogin, NewInstanceForm, ToastTone,
};
use crate::app_state::Loader;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

// ---- titlebar ------------------------------------------------------------

pub fn titlebar(app: &LauncherApp, _cx: &mut Context<LauncherApp>) -> AnyElement {
    let pending = app.attention_count();
    let total = app.instances().len();
    let (status, status_color, status_wash) = if app.loading() {
        ("opening".to_owned(), theme::warning(), theme::gold_wash())
    } else if app.startup_error().is_some() {
        ("failed".to_owned(), theme::danger(), theme::danger_wash())
    } else if pending > 0 {
        (
            format!("{pending} need attention"),
            theme::warning(),
            theme::gold_wash(),
        )
    } else if total == 0 {
        (
            "empty library".to_owned(),
            theme::subtle(),
            theme::white_08(),
        )
    } else {
        ("installed".to_owned(), theme::success(), theme::moss_wash())
    };
    let who = app
        .active_account()
        .map(|account| account.name.clone())
        .unwrap_or_else(|| "no account".into());

    div()
        .flex_none()
        .h(px(theme::TITLEBAR_H))
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .pl(px(16.))
        .pr(px(8.))
        .bg(theme::panel())
        .border_b_1()
        .border_color(theme::border_soft())
        .child(
            // only the left side drags the window; the buttons are siblings so
            // their control areas win the hit test (first registered area wins)
            div()
                .id("titlebar-drag")
                .flex()
                .items_center()
                .gap(px(9.))
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .window_control_area(gpui::WindowControlArea::Drag)
                .child(widgets::icon_svg(icons::LOGO, 18., theme::accent()))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL + 0.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::muted())
                        .child("Clyro Launcher"),
                )
                .child(widgets::v_divider(14.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO + 0.5))
                        .text_color(theme::subtle())
                        .child(who),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .h(px(22.))
                        .px(px(7.))
                        .rounded(px(theme::R_SM))
                        .bg(status_wash)
                        .border_1()
                        .border_color(status_color.opacity(0.2))
                        .child(widgets::dot(status_color, 5.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(status_color)
                                .child(status),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(widgets::window_control(
                    "win-min",
                    widgets::ControlKind::Min,
                ))
                .child(widgets::window_control(
                    "win-max",
                    widgets::ControlKind::Max,
                ))
                .child(widgets::window_control(
                    "win-close",
                    widgets::ControlKind::Close,
                )),
        )
        .into_any_element()
}

// ---- offline notice ------------------------------------------------------

pub fn offline_banner(_cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(8.))
        .h(px(28.))
        .px(px(16.))
        .bg(theme::gold_wash())
        .border_b_1()
        .border_color(theme::warning().opacity(0.22))
        .child(widgets::icon_svg(icons::WARNING, 12., theme::warning()))
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::warning())
                .child(
                    "Offline mode is on: installed instances still launch, but catalogs, \
                     installs and downloads are disabled.",
                ),
        )
        .into_any_element()
}

// ---- filter dropdown -----------------------------------------------------

pub fn filter_dropdown(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let options: [(Option<Loader>, &str, &str); 6] = [
        (None, "All loaders", "every instance in the library"),
        (Some(Loader::Vanilla), "Vanilla", "unmodified game"),
        (Some(Loader::Fabric), "Fabric", "lightweight mod loader"),
        (Some(Loader::Quilt), "Quilt", "fabric-compatible loader"),
        (Some(Loader::Forge), "Forge", "classic mod loader"),
        (Some(Loader::NeoForge), "NeoForge", "modern forge fork"),
    ];
    let at = app.filter_at;

    let mut menu = div()
        .id("filter-menu")
        .absolute()
        .left(px(f32::from(at.x) - 120.))
        .top(px(f32::from(at.y) + 6.))
        .w(px(220.))
        .p(px(6.))
        .flex()
        .flex_col()
        .gap(px(1.))
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .shadow(theme::shadow_pop())
        .occlude();

    for (loader, label, hint) in options {
        let active = app.filter == loader;
        let count = app
            .instances()
            .iter()
            .filter(|instance| loader.is_none_or(|value| instance.loader == value))
            .count();
        menu = menu.child(
            div()
                .id(format!("filter-opt-{label}"))
                .flex()
                .items_center()
                .gap(px(9.))
                .h(px(36.))
                .px(px(8.))
                .rounded(px(theme::R_MD))
                .cursor_pointer()
                .when(active, |el| el.bg(theme::surface_hover()))
                .hover(|s| s.bg(theme::surface_hover()))
                .child(div().w(px(13.)).flex_none().when(active, |el| {
                    el.child(widgets::icon_svg(icons::CHECK, 11., theme::accent()))
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .text_color(theme::text())
                                .child(label),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::subtle())
                                .child(hint),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(count.to_string()),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_filter(loader, cx))),
        );
    }

    div()
        .absolute()
        .inset_0()
        .child(div().absolute().inset_0().occlude().on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.filter_open = false;
                cx.notify();
            }),
        ))
        .child(menu)
        .into_any_element()
}

// ---- context menu --------------------------------------------------------

pub fn context_menu(
    app: &LauncherApp,
    window: &Window,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let Some(menu) = &app.menu else {
        return div().into_any_element();
    };
    let Some(inst) = app.instance(&menu.instance) else {
        return div().into_any_element();
    };
    let id = inst.id.clone();
    let name = inst.name.clone();
    let running = inst.is_running();

    let mut items: Vec<AnyElement> = Vec::new();
    items.push(menu_header(&name));
    items.push(menu_item(
        "ctx-launch",
        if running { "Stop" } else { "Launch" },
        if running { icons::PAUSE } else { icons::PLAY },
        theme::accent(),
        Some("Enter"),
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.launch(id.clone(), window, cx)
        }),
    ));
    items.push(menu_sep());
    items.push(menu_item(
        "ctx-edit",
        "Edit instance",
        icons::EDIT,
        theme::subtle(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, _, cx| this.open_edit(id.clone(), cx)
        }),
    ));
    items.push(menu_item(
        "ctx-duplicate",
        "Duplicate",
        icons::COPY,
        theme::subtle(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.duplicate_instance(id.clone(), window, cx)
        }),
    ));
    items.push(menu_sep());
    items.push(menu_item(
        "ctx-folder",
        "Open instance folder",
        icons::FOLDER,
        theme::subtle(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.open_folder(id.clone(), window, cx)
        }),
    ));
    items.push(menu_item(
        "ctx-game",
        "Open game folder",
        icons::FOLDER,
        theme::subtle(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.open_game_folder(id.clone(), window, cx)
        }),
    ));
    items.push(menu_item(
        "ctx-logs",
        "Open logs",
        icons::EXTERNAL,
        theme::subtle(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.open_logs(id.clone(), window, cx)
        }),
    ));
    items.push(menu_sep());
    items.push(menu_item(
        "ctx-delete",
        "Delete…",
        icons::TRASH,
        theme::danger(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, _, cx| this.request_delete(id.clone(), cx)
        }),
    ));

    let vw = f32::from(window.viewport_size().width);
    let vh = f32::from(window.viewport_size().height);
    let x = (f32::from(menu.at.x)).min(vw - 228.);
    let y = (f32::from(menu.at.y)).min(vh - 384.);

    div()
        .absolute()
        .inset_0()
        .child(div().absolute().inset_0().occlude().on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.menu = None;
                cx.notify();
            }),
        ))
        .child(
            div()
                .id("context-menu")
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(220.))
                .p(px(6.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_LG))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .children(items),
        )
        .into_any_element()
}

fn menu_header(name: &str) -> AnyElement {
    div()
        .px(px(8.))
        .pt(px(4.))
        .pb(px(6.))
        .min_w(px(0.))
        .truncate()
        .text_size(px(theme::TEXT_MICRO))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::subtle())
        .child(name.to_uppercase())
        .into_any_element()
}

fn menu_sep() -> AnyElement {
    div()
        .my(px(4.))
        .h(px(1.))
        .w_full()
        .bg(theme::border_soft())
        .into_any_element()
}

fn menu_item(
    id: &'static str,
    label: &'static str,
    icon_data: &'static [u8],
    icon_color: gpui::Rgba,
    hint: Option<&'static str>,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(9.))
        .h(px(32.))
        .px(px(8.))
        .rounded(px(theme::R_MD))
        .cursor_pointer()
        .text_size(px(theme::TEXT_BODY))
        .text_color(theme::muted())
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .child(widgets::icon_svg(icon_data, 13., icon_color))
        .child(div().flex_1().child(label))
        .when_some(hint, |el, hint| el.child(widgets::key_hint(hint)))
        .on_click(on_click)
        .into_any_element()
}

// ---- new instance dialog -------------------------------------------------

pub fn modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(form) = &app.modal else {
        return div().into_any_element();
    };

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_modal(cx)),
        )
        .child(
            div()
                .id("new-instance-modal")
                .w(px(480.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(modal_head())
                .child(modal_body(app, form, cx))
                .child(modal_foot(app, form, cx)),
        )
        .into_any_element()
}

fn modal_head() -> AnyElement {
    div()
        .flex_none()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(14.))
        .px(px(20.))
        .pt(px(18.))
        .pb(px(16.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_TITLE))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("New instance"),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY))
                        .text_color(theme::muted())
                        .child("Create an environment, then install its files."),
                ),
        )
        .into_any_element()
}

fn modal_body(
    app: &LauncherApp,
    form: &NewInstanceForm,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let mut body = div()
        .px(px(20.))
        .pb(px(18.))
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(loader_tabs(app, cx));

    for field in [Field::Name, Field::Version] {
        body = body.child(input_field(app, form, field, cx));
    }
    if form.loader != Loader::Vanilla {
        body = body.child(input_field(app, form, Field::LoaderVersion, cx));
    }

    if app.state.offline {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(7.))
                .p(px(13.))
                .rounded(px(theme::R_MD))
                .bg(theme::gold_wash())
                .border_1()
                .border_color(theme::warning().opacity(0.22))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(widgets::icon_svg(icons::WARNING, 13., theme::warning()))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::warning())
                                .child("Offline mode is on"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child(
                            "The instance will be created, but the install step needs the network \
                             and will fail with a typed offline error.",
                        ),
                ),
        );
    }

    if let Some(err) = &form.error {
        body = body.child(widgets::error_note(err));
    }

    body.into_any_element()
}

/// device-code dialog for the microsoft login.
pub fn microsoft_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(state) = &app.ms_login else {
        return div().into_any_element();
    };

    let body: AnyElement = match state {
        MsLogin::Starting => div()
            .flex()
            .items_center()
            .gap(px(9.))
            .child(widgets::dot(theme::warning(), 6.))
            .child(
                div()
                    .text_size(px(theme::TEXT_BODY))
                    .text_color(theme::muted())
                    .child("Contacting Microsoft…"),
            )
            .into_any_element(),
        MsLogin::Prompt(prompt) => {
            let code = prompt.user_code.clone();
            let uri = prompt.verification_uri.clone();
            let minutes = prompt.expires_in.as_secs() / 60;

            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child(prompt.message.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(62.))
                        .w_full()
                        .rounded(px(theme::R_MD))
                        .bg(theme::bg())
                        .border_1()
                        .border_color(theme::accent().opacity(0.35))
                        .child(
                            div()
                                .text_size(px(28.))
                                .font_family(theme::font_mono())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::accent())
                                .child(code.clone()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme::TEXT_MICRO + 0.5))
                                .font_family(theme::font_mono())
                                .text_color(theme::subtle())
                                .truncate()
                                .child(uri.clone()),
                        )
                        .child(widgets::small_action(
                            "ms-copy-link",
                            "Copy link",
                            Some(icons::COPY),
                            theme::subtle(),
                            cx.listener({
                                let uri = uri.clone();
                                move |this, _, window, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        uri.clone(),
                                    ));
                                    this.show_toast(
                                        "Link copied",
                                        ToastTone::Info,
                                        window,
                                        cx,
                                    );
                                }
                            }),
                        ))
                        .child(widgets::small_action(
                            "ms-copy-code",
                            "Copy code",
                            Some(icons::COPY),
                            theme::accent(),
                            cx.listener({
                                let code = code.clone();
                                move |this, _, window, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        code.clone(),
                                    ));
                                    this.show_toast(
                                        "Code copied",
                                        ToastTone::Info,
                                        window,
                                        cx,
                                    );
                                }
                            }),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(widgets::dot(theme::warning(), 5.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::subtle())
                                .child(format!(
                                    "Waiting for you to finish in the browser · code valid for about {minutes} min"
                                )),
                        ),
                )
                .into_any_element()
        }
    };

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .child(
            div()
                .id("microsoft-login-modal")
                .w(px(480.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(14.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(16.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_TITLE))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .child("Sign in with Microsoft"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_BODY))
                                        .text_color(theme::muted())
                                        .child("This account will own the Minecraft licence."),
                                ),
                        )
                        .child(widgets::icon_svg(icons::GLOBE, 16., theme::accent())),
                )
                .child(
                    div()
                        .px(px(20.))
                        .pb(px(20.))
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(body),
                ),
        )
        .into_any_element()
}

pub fn edit_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(form) = &app.edit else {
        return div().into_any_element();
    };
    let caret = app.caret_on;
    let name_focused = app.focus == Focus::Modal(Field::Name);
    let game_version = app
        .instance(&form.id)
        .map(|instance| instance.loader_line())
        .unwrap_or_default();

    let mut body = div()
        .px(px(20.))
        .pb(px(18.))
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(widgets::text_field(
            "edit-name",
            "Instance name",
            &form.name,
            "Forge Survival",
            name_focused,
            name_focused && caret,
            false,
            true,
            cx.listener(|this, _, _, cx| {
                this.focus = Focus::Modal(Field::Name);
                cx.notify();
            }),
        ))
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .child(format!(
                    "{game_version} · changing the game or loader requires a reinstall"
                )),
        );

    if let Some(err) = &form.error {
        body = body.child(widgets::error_note(err));
    }

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_edit(cx)),
        )
        .child(
            div()
                .id("edit-instance-modal")
                .w(px(440.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(14.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(16.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_TITLE))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .child("Edit instance"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_BODY))
                                        .text_color(theme::muted())
                                        .child("Rename the environment. The id never changes."),
                                ),
                        )
                        .child(widgets::icon_button(
                            "edit-close",
                            icons::X,
                            14.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.close_edit(cx)),
                        )),
                )
                .child(body)
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(14.))
                        .border_t_1()
                        .border_color(theme::border_soft())
                        .bg(theme::panel())
                        .child(widgets::small_action(
                            "edit-cancel",
                            "Cancel",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.close_edit(cx)),
                        ))
                        .child(widgets::primary_button(
                            "edit-save",
                            "Save changes",
                            Some(icons::CHECK),
                            false,
                            cx.listener(|this, _, window, cx| this.submit_edit(window, cx)),
                        )),
                ),
        )
        .into_any_element()
}

pub fn confirm_delete(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(confirm) = &app.confirm_delete else {
        return div().into_any_element();
    };

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.cancel_delete(cx)),
        )
        .child(
            div()
                .id("delete-instance-modal")
                .w(px(420.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::danger().opacity(0.35))
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(16.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_TITLE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(format!("Delete {}?", confirm.name)),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .text_color(theme::muted())
                                .child(
                                    "This removes the instance directory and its index row. \
                                     Shared libraries and assets stay in the object store.",
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(14.))
                        .border_t_1()
                        .border_color(theme::border_soft())
                        .bg(theme::panel())
                        .child(widgets::small_action(
                            "delete-cancel",
                            "Cancel",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.cancel_delete(cx)),
                        ))
                        .child(widgets::primary_button(
                            "delete-confirm",
                            "Delete",
                            Some(icons::TRASH),
                            false,
                            cx.listener(|this, _, _, cx| this.confirm_delete_now(cx)),
                        )),
                ),
        )
        .into_any_element()
}

fn loader_tabs(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(form) = &app.modal else {
        return div().into_any_element();
    };
    let current = form.loader;

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(theme::R_MD))
        .bg(theme::bg())
        .border_1()
        .border_color(theme::border_soft())
        .children(Loader::ALL.into_iter().map(|loader| {
            let active = loader == current;
            div()
                .id(format!("loader-{}", loader.slug()))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .flex_1()
                .h(px(30.))
                .rounded(px(theme::R_SM))
                .cursor_pointer()
                .bg(if active {
                    theme::surface_active()
                } else {
                    theme::bg()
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
                .hover(|s| s.text_color(theme::text()))
                .child(loader.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(modal) = &mut this.modal {
                        modal.loader = loader;
                        modal.error = None;
                    }
                    cx.notify();
                }))
        }))
        .into_any_element()
}

fn input_field(
    app: &LauncherApp,
    form: &NewInstanceForm,
    field: Field,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let focused = app.focus == Focus::Modal(field);
    let caret = focused && app.caret_on;

    widgets::text_field(
        format!("field-{}", NewInstanceForm::label(field)),
        NewInstanceForm::label(field),
        form.text(field),
        NewInstanceForm::placeholder(field),
        focused,
        caret,
        field == Field::Version,
        field == Field::Name || field == Field::Version,
        cx.listener(move |this, _, _, cx| {
            this.focus = Focus::Modal(field);
            if let Some(modal) = &mut this.modal {
                modal.field = field;
            }
            cx.notify();
        }),
    )
}

fn modal_foot(
    _app: &LauncherApp,
    form: &NewInstanceForm,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let can_submit = form.can_submit();
    let mut submit = div()
        .id("modal-submit")
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .h(px(theme::CONTROL_H))
        .px(px(14.))
        .rounded(px(theme::R_MD))
        .bg(theme::accent())
        .text_color(theme::bg())
        .text_size(px(theme::TEXT_SMALL + 0.5))
        .font_weight(FontWeight::SEMIBOLD)
        .child(widgets::icon_svg(icons::PLUS, 13., theme::bg()))
        .child("Create instance");

    if can_submit {
        submit = submit
            .cursor_pointer()
            .hover(|s| s.bg(theme::moss_bright()))
            .active(|s| s.bg(theme::moss_pressed()))
            .on_click(cx.listener(|this, _, window, cx| this.submit_modal(window, cx)));
    } else {
        submit = submit.opacity(0.45);
    }

    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .px(px(20.))
        .py(px(14.))
        .border_t_1()
        .border_color(theme::border_soft())
        .bg(theme::panel())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(widgets::key_hint("Tab"))
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("next field"),
                )
                .child(widgets::key_hint("Esc"))
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("cancel"),
                ),
        )
        .child(submit)
        .into_any_element()
}

// ---- maintenance dialogs -------------------------------------------------

pub fn aux_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(dialog) = app.aux_dialog else {
        return div().into_any_element();
    };
    let form = &app.aux_form;
    let (title, subtitle) = match dialog {
        AuxDialog::AddDownload => (
            "Add a download",
            "Enqueue one real transfer. The expected size and hashes are optional; a mismatch fails the task.",
        ),
        AuxDialog::AddRoot => (
            "Add a storage root",
            "A root serves exactly one category. Lower priority wins when several roots are enabled.",
        ),
        AuxDialog::AddContentFile => (
            "Add content",
            "Copy a mod jar, a pack zip or a datapack folder into the game directory.",
        ),
        AuxDialog::AddContentUrl => (
            "Add content from a URL",
            "The download goes through the queue and the source host is checked against the trust policy.",
        ),
        AuxDialog::JavaInstall => (
            "Install a Java runtime",
            "Progress is reported by the runtime installer and the registry is refreshed when it finishes.",
        ),
        AuxDialog::ExportInstance => (
            "Export an instance",
            "Self-contained carries every file; portable references jars by hash and lists the loss.",
        ),
        AuxDialog::ImportInstance => (
            "Import an instance",
            "Accepts a backup archive, an export archive, an instance directory or a plain game directory.",
        ),
        AuxDialog::Bundle => (
            "Export a support bundle",
            "The bundle is redacted and bounded. It never contains tokens or private absolute paths.",
        ),
    };

    let mut body = div().flex().flex_col().gap(px(14.));
    match dialog {
        AuxDialog::AddDownload => {
            body = body
                .child(aux_field(app, AuxField::DownloadUrl, cx))
                .child(aux_field(app, AuxField::DownloadTarget, cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_1()
                                .child(aux_field(app, AuxField::DownloadSize, cx)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(aux_field(app, AuxField::DownloadSha1, cx)),
                        ),
                )
                .child(aux_field(app, AuxField::DownloadSha256, cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child("Priority"),
                        )
                        .children(
                            [
                                (launcher_api::DownloadPriorityView::Critical, "Critical"),
                                (launcher_api::DownloadPriorityView::Normal, "Normal"),
                                (launcher_api::DownloadPriorityView::Background, "Background"),
                            ]
                            .into_iter()
                            .map(|(value, label)| {
                                widgets::chip_tab(
                                    format!("dl-priority-{label}"),
                                    label,
                                    form.priority == value,
                                    cx.listener(move |this, _, _, cx| {
                                        this.set_download_priority(value, cx)
                                    }),
                                )
                            }),
                        ),
                );
        }
        AuxDialog::AddRoot => {
            body = body
                .child(aux_field(app, AuxField::RootName, cx))
                .child(aux_field(app, AuxField::RootPath, cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child("Category"),
                        )
                        .children(launcher_api::StorageCategory::ALL.iter().map(|category| {
                            let value = *category;
                            widgets::chip_tab(
                                format!("root-category-{}", category.as_str()),
                                category.as_str(),
                                form.root_category == value,
                                cx.listener(move |this, _, _, cx| {
                                    this.aux_form.root_category = value;
                                    cx.notify();
                                }),
                            )
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child("Priority"),
                        )
                        .child(widgets::icon_button(
                            "root-priority-down",
                            icons::MINUS,
                            12.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.root_priority =
                                    this.aux_form.root_priority.saturating_sub(1);
                                cx.notify();
                            }),
                        ))
                        .child(
                            div()
                                .w(px(40.))
                                .flex()
                                .justify_center()
                                .text_size(px(theme::TEXT_BODY))
                                .font_family(theme::font_mono())
                                .text_color(theme::accent())
                                .child(form.root_priority.to_string()),
                        )
                        .child(widgets::icon_button(
                            "root-priority-up",
                            icons::PLUS,
                            12.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.root_priority += 1;
                                cx.notify();
                            }),
                        )),
                );
        }
        AuxDialog::AddContentFile => {
            body = body.child(content_kind_chips(app, cx)).child(aux_field(
                app,
                AuxField::ContentSource,
                cx,
            ));
        }
        AuxDialog::AddContentUrl => {
            body = body
                .child(content_kind_chips(app, cx))
                .child(aux_field(app, AuxField::ContentUrl, cx))
                .child(aux_field(app, AuxField::ContentFileName, cx))
                .child(aux_field(app, AuxField::DownloadSha256, cx));
        }
        AuxDialog::JavaInstall => {
            body = body
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child("Java major"),
                        )
                        .child(widgets::icon_button(
                            "java-major-down",
                            icons::MINUS,
                            12.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.java_major =
                                    this.aux_form.java_major.saturating_sub(1).max(8);
                                cx.notify();
                            }),
                        ))
                        .child(
                            div()
                                .w(px(44.))
                                .flex()
                                .justify_center()
                                .text_size(px(theme::TEXT_TITLE))
                                .font_family(theme::font_mono())
                                .text_color(theme::accent())
                                .child(form.java_major.to_string()),
                        )
                        .child(widgets::icon_button(
                            "java-major-up",
                            icons::PLUS,
                            12.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.java_major =
                                    this.aux_form.java_major.saturating_add(1);
                                cx.notify();
                            }),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child("Vendor"),
                        )
                        .child(widgets::chip_tab(
                            "java-vendor-managed",
                            "Mojang managed",
                            form.java_vendor == launcher_api::JavaVendor::Managed,
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.java_vendor = launcher_api::JavaVendor::Managed;
                                cx.notify();
                            }),
                        ))
                        .child(widgets::chip_tab(
                            "java-vendor-adoptium",
                            "Adoptium Temurin",
                            form.java_vendor == launcher_api::JavaVendor::Adoptium,
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.java_vendor = launcher_api::JavaVendor::Adoptium;
                                cx.notify();
                            }),
                        )),
                );
        }
        AuxDialog::ExportInstance => {
            body = body
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child(match &app.backup_instance {
                            Some(id) => format!("Exporting instance {id}"),
                            None => "Pick an instance on the backups screen first.".to_owned(),
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(widgets::chip_tab(
                            "export-self-contained",
                            "Self-contained",
                            form.export_mode == launcher_api::ExportMode::SelfContained,
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.export_mode = launcher_api::ExportMode::SelfContained;
                                cx.notify();
                            }),
                        ))
                        .child(widgets::chip_tab(
                            "export-portable",
                            "Portable",
                            form.export_mode == launcher_api::ExportMode::Portable,
                            cx.listener(|this, _, _, cx| {
                                this.aux_form.export_mode = launcher_api::ExportMode::Portable;
                                cx.notify();
                            }),
                        )),
                )
                .child(aux_field(app, AuxField::ExportDestination, cx));
        }
        AuxDialog::ImportInstance => {
            body = body.child(aux_field(app, AuxField::ImportSource, cx));
        }
        AuxDialog::Bundle => {
            body = body.child(aux_field(app, AuxField::BundleDestination, cx));
        }
    }

    if let Some(error) = &form.error {
        body = body.child(widgets::error_note(error));
    }

    let submit_label = match dialog {
        AuxDialog::AddDownload => "Enqueue",
        AuxDialog::AddRoot => "Add root",
        AuxDialog::AddContentFile => "Add content",
        AuxDialog::AddContentUrl => "Download and add",
        AuxDialog::JavaInstall => "Install",
        AuxDialog::ExportInstance => "Export",
        AuxDialog::ImportInstance => "Import",
        AuxDialog::Bundle => "Export bundle",
    };

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_aux(cx)),
        )
        .child(
            div()
                .id("aux-modal")
                .w(px(520.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(16.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_TITLE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .text_color(theme::muted())
                                .child(subtitle),
                        ),
                )
                .child(div().px(px(20.)).pb(px(18.)).child(body))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(14.))
                        .border_t_1()
                        .border_color(theme::border_soft())
                        .bg(theme::panel())
                        .child(widgets::small_action(
                            "aux-cancel",
                            "Cancel",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.close_aux(cx)),
                        ))
                        .child(widgets::primary_button(
                            "aux-submit",
                            submit_label,
                            Some(icons::CHECK),
                            form.busy,
                            cx.listener(|this, _, _, cx| this.submit_aux(cx)),
                        )),
                ),
        )
        .into_any_element()
}

fn content_kind_chips(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let current = app.aux_form.content_kind;
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::muted())
                .child("Folder"),
        )
        .children(launcher_api::ContentKind::ALL.into_iter().map(|kind| {
            widgets::chip_tab(
                format!("content-kind-{}", kind.as_str()),
                kind.label(),
                current == kind,
                cx.listener(move |this, _, _, cx| this.set_content_kind(kind, cx)),
            )
        }))
        .into_any_element()
}

fn aux_field(app: &LauncherApp, field: AuxField, cx: &mut Context<LauncherApp>) -> AnyElement {
    let focused = app.focus == Focus::Aux(field);
    widgets::text_field(
        format!("aux-{}", field.label()),
        field.label(),
        app.aux_form.text(field),
        field.placeholder(),
        focused,
        focused && app.caret_on,
        field.mono(),
        matches!(
            field,
            AuxField::DownloadUrl
                | AuxField::DownloadTarget
                | AuxField::ContentSource
                | AuxField::ContentUrl
                | AuxField::ContentFileName
                | AuxField::RootName
                | AuxField::RootPath
                | AuxField::RelocateTargetId
                | AuxField::RelocatePath
                | AuxField::ExportDestination
                | AuxField::ImportSource
                | AuxField::BundleDestination
        ),
        cx.listener(move |this, _, _, cx| {
            this.focus = Focus::Aux(field);
            cx.notify();
        }),
    )
}

pub fn confirm_action_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(action) = &app.confirm_action else {
        return div().into_any_element();
    };

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.cancel_confirm_action(cx)),
        )
        .child(
            div()
                .id("confirm-action-modal")
                .w(px(460.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::danger().opacity(0.35))
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(16.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_TITLE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(action.title()),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .text_color(theme::muted())
                                .child(action.body()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(14.))
                        .border_t_1()
                        .border_color(theme::border_soft())
                        .bg(theme::panel())
                        .child(widgets::small_action(
                            "confirm-action-cancel",
                            "Cancel",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.cancel_confirm_action(cx)),
                        ))
                        .child(widgets::primary_button(
                            "confirm-action-run",
                            "Confirm",
                            Some(icons::WARNING),
                            false,
                            cx.listener(|this, _, _, cx| this.confirm_action_now(cx)),
                        )),
                ),
        )
        .into_any_element()
}

// ---- world restore chooser ----------------------------------------------

pub fn world_restore_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(world) = &app.world_restore_for else {
        return div().into_any_element();
    };
    let backups = app.state.worlds.backups_for(world);
    let world_for_list = world.clone();

    let mut list = div().flex().flex_col().gap(px(6.));
    if backups.is_empty() {
        list = list.child(
            div()
                .rounded(px(theme::R_SM))
                .border_1()
                .border_color(theme::border_soft())
                .bg(theme::bg())
                .px(px(12.))
                .py(px(12.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .child("No backups of this world yet."),
        );
    } else {
        for backup in backups {
            let row = crate::app_state::WorldBackupRow::from_backup(backup);
            let id = row.id.clone();
            let world = world_for_list.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(theme::R_SM))
                    .border_1()
                    .border_color(theme::border_soft())
                    .bg(theme::bg())
                    .px(px(10.))
                    .py(px(8.))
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
                                    .font_family(theme::font_mono())
                                    .text_color(theme::text())
                                    .truncate()
                                    .child(id.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_MICRO))
                                    .text_color(theme::subtle())
                                    .child(row.detail_line()),
                            ),
                    )
                    .child(widgets::small_action(
                        format!("restore-{id}"),
                        "Restore",
                        Some(icons::SYNC),
                        theme::accent(),
                        cx.listener(move |this, _, _, cx| {
                            this.restore_world(world.clone(), id.clone(), cx)
                        }),
                    )),
            );
        }
    }

    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_world_restore(cx)),
        )
        .child(
            div()
                .id("world-restore-modal")
                .w(px(440.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(14.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_TITLE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(format!("Restore {world}")),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child(
                                    "The archive is verified first. A broken restore puts the current world back.",
                                ),
                        ),
                )
                .child(div().px(px(20.)).pb(px(16.)).child(list))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(12.))
                        .border_t_1()
                        .border_color(theme::border_soft())
                        .bg(theme::panel())
                        .child(widgets::small_action(
                            "world-restore-cancel",
                            "Cancel",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.close_world_restore(cx)),
                        )),
                ),
        )
        .into_any_element()
}

// ---- toast ---------------------------------------------------------------

pub fn toast(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(toast) = &app.toast else {
        return div().into_any_element();
    };
    let color = tone_color(toast.tone);
    let icon_data = match toast.tone {
        ToastTone::Success => icons::CHECK,
        ToastTone::Error => icons::WARNING,
        ToastTone::Warn => icons::WARNING,
        ToastTone::Info => icons::INFO,
    };

    div()
        .absolute()
        .left(px(0.))
        .right(px(0.))
        .bottom(px(24.))
        .flex()
        .justify_center()
        .child(
            div()
                .id("toast")
                .flex()
                .items_center()
                .gap(px(10.))
                .max_w(px(540.))
                .px(px(11.))
                .py(px(10.))
                .rounded(px(theme::R_LG))
                .bg(theme::surface())
                .border_1()
                .border_color(color.opacity(0.3))
                .shadow(theme::shadow_pop())
                .occlude()
                .child(
                    div()
                        .flex_none()
                        .w(px(3.))
                        .h(px(22.))
                        .rounded_full()
                        .bg(color),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(24.))
                        .rounded_full()
                        .bg(color.opacity(0.14))
                        .child(widgets::icon_svg(icon_data, 13., color)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme::TEXT_BODY))
                        .text_color(theme::text())
                        .child(toast.text.clone()),
                )
                .child(
                    div()
                        .id("toast-close")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.))
                        .rounded(px(theme::R_SM))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::surface_hover()))
                        .child(widgets::icon_svg(icons::X, 11., theme::subtle()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toast = None;
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}

fn tone_color(tone: ToastTone) -> gpui::Rgba {
    match tone {
        ToastTone::Info => theme::sky(),
        ToastTone::Success => theme::success(),
        ToastTone::Warn => theme::warning(),
        ToastTone::Error => theme::danger(),
    }
}
