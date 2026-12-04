//! window chrome and everything that floats above the main layout:
//! titlebar, filter dropdown, context menu, new-instance dialog, toast.

use gpui::{AnyElement, Context, FontWeight, MouseButton, Window, div, prelude::*, px, rgb};

use crate::app::{Field, Focus, LauncherApp, MsLogin, NewInstanceForm, Source, ToastTone};
use crate::icons;
use crate::service::Loader;
use crate::theme;
use crate::ui::widgets;

// ---- titlebar ------------------------------------------------------------

pub fn titlebar(app: &LauncherApp, _cx: &mut Context<LauncherApp>) -> AnyElement {
    let status = if app.needs_sync() > 0 {
        format!("{} pending", app.needs_sync())
    } else {
        "in sync".to_string()
    };
    let who = app
        .active_account()
        .map(|a| a.name.clone())
        .unwrap_or_else(|| "no account".into());

    div()
        .flex_none()
        .h(px(theme::TITLEBAR_H))
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .pl(px(14.))
        .pr(px(8.))
        .bg(theme::panel())
        .border_b_1()
        .border_color(theme::line_soft())
        .child(
            // only the left side drags the window; the buttons are siblings so
            // their control areas win the hit test (first registered area wins)
            div()
                .id("titlebar-drag")
                .flex()
                .items_center()
                .gap(px(9.))
                .flex_1()
                .h_full()
                .window_control_area(gpui::WindowControlArea::Drag)
                .child(widgets::icon_svg(icons::LOGO, 18., theme::moss()))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_dim())
                        .child("Clyro Launcher"),
                )
                .child(widgets::v_divider(14.))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::text_faint())
                        .child(format!("{who} · {status}")),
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

// ---- filter dropdown -----------------------------------------------------

pub fn filter_dropdown(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let options: [(Option<Loader>, &str, &str); 5] = [
        (None, "All loaders", "every instance in the library"),
        (Some(Loader::Vanilla), "Vanilla", "unmodified game"),
        (Some(Loader::Fabric), "Fabric", "lightweight mod loader"),
        (Some(Loader::Forge), "Forge", "classic mod loader"),
        (Some(Loader::NeoForge), "NeoForge", "modern forge fork"),
    ];
    let at = app.filter_at;

    let mut menu = div()
        .id("filter-menu")
        .absolute()
        .left(px(f32::from(at.x) - 120.))
        .top(px(f32::from(at.y) + 6.))
        .w(px(210.))
        .p(px(5.))
        .flex()
        .flex_col()
        .gap(px(1.))
        .rounded(px(8.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line())
        .shadow(theme::shadow_pop())
        .occlude();

    for (loader, label, hint) in options {
        let active = app.filter == loader;
        let count = app
            .instances()
            .iter()
            .filter(|i| loader.is_none_or(|l| i.loader == l))
            .count();
        menu = menu.child(
            div()
                .id(format!("filter-opt-{label}"))
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(34.))
                .px(px(8.))
                .rounded(px(5.))
                .cursor_pointer()
                .when(active, |el| el.bg(theme::raised_hover()))
                .hover(|s| s.bg(theme::raised_hover()))
                .child(div().w(px(12.)).flex_none().when(active, |el| {
                    el.child(widgets::icon_svg(icons::CHECK, 11., theme::moss()))
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::text())
                                .child(label),
                        )
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(theme::text_faint())
                                .child(hint),
                        ),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .font_family(theme::font_mono())
                        .text_color(theme::text_faint())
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
    let Some(inst) = app.service_instance(&menu.instance) else {
        return div().into_any_element();
    };
    let id = inst.id.clone();
    let name = inst.name.clone();
    let needs_sync = inst.sync.needs_attention();

    let mut items: Vec<AnyElement> = Vec::new();
    items.push(menu_header(&name));
    items.push(menu_item(
        "ctx-launch",
        "Launch",
        icons::PLAY,
        theme::moss(),
        Some("Enter"),
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.launch(id.clone(), window, cx)
        }),
    ));
    items.push(menu_item(
        "ctx-sync",
        "Sync with origin",
        icons::SYNC,
        if needs_sync {
            theme::gold()
        } else {
            theme::text_faint()
        },
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.sync(id.clone(), window, cx)
        }),
    ));
    items.push(menu_sep());
    items.push(menu_item(
        "ctx-edit",
        "Edit instance",
        icons::EDIT,
        theme::text_faint(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, _, cx| this.open_edit(id.clone(), cx)
        }),
    ));
    items.push(menu_item(
        "ctx-folder",
        "Open folder",
        icons::FOLDER,
        theme::text_faint(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.open_folder(id.clone(), window, cx)
        }),
    ));
    items.push(menu_item(
        "ctx-repo",
        "Open repository",
        icons::EXTERNAL,
        theme::text_faint(),
        None,
        cx.listener({
            let id = id.clone();
            move |this, _, window, cx| this.open_repo(id.clone(), window, cx)
        }),
    ));

    let vw = f32::from(window.viewport_size().width);
    let vh = f32::from(window.viewport_size().height);
    let x = (f32::from(menu.at.x)).min(vw - 220.);
    let y = (f32::from(menu.at.y)).min(vh - 250.);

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
                .w(px(212.))
                .p(px(5.))
                .flex()
                .flex_col()
                .rounded(px(8.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::line())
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
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(name.to_uppercase())
        .into_any_element()
}

fn menu_sep() -> AnyElement {
    div()
        .my(px(4.))
        .h(px(1.))
        .w_full()
        .bg(theme::line_soft())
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
        .gap(px(8.))
        .h(px(30.))
        .px(px(8.))
        .rounded(px(5.))
        .cursor_pointer()
        .text_size(px(11.5))
        .text_color(theme::text_dim())
        .hover(|s| s.bg(theme::raised_hover()).text_color(theme::text()))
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
                .w(px(472.))
                .flex()
                .flex_col()
                .rounded(px(12.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::line())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(modal_head(app, cx))
                .child(modal_body(app, form, cx))
                .child(modal_foot(app, form, cx)),
        )
        .into_any_element()
}

fn modal_head(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let _ = app;
    div()
        .flex_none()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(12.))
        .px(px(18.))
        .pt(px(16.))
        .pb(px(14.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("New instance"),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_dim())
                        .child("Clone a Minecraft setup from a git repository."),
                ),
        )
        .child(widgets::icon_button(
            "modal-close",
            icons::X,
            14.,
            theme::text_faint(),
            cx.listener(|this, _, _, cx| this.close_modal(cx)),
        ))
        .into_any_element()
}

fn modal_body(
    app: &LauncherApp,
    form: &NewInstanceForm,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let mut body = div()
        .px(px(18.))
        .pb(px(16.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(source_tabs(app, cx));

    if form.source != Source::Github {
        return body
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(theme::gold_wash())
                    .border_1()
                    .border_color(theme::gold().opacity(0.22))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(widgets::icon_svg(icons::WARNING, 13., theme::gold()))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::gold())
                                    .child(format!(
                                        "{} import lands with the backend",
                                        form.source.label()
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::text_dim())
                            .child(
                                "The dialog, validation and progress states are wired. \
                                 Only GitHub cloning is implemented today.",
                            ),
                    ),
            )
            .into_any_element();
    }

    for field in [Field::Repo, Field::Name, Field::Branch] {
        body = body.child(input_field(app, form, field, cx));
    }

    if let Some(err) = &form.error {
        body = body.child(error_note(err));
    }

    body.into_any_element()
}

fn error_note(text: &str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(9.))
        .py(px(7.))
        .rounded(px(6.))
        .bg(theme::danger_wash())
        .border_1()
        .border_color(theme::danger().opacity(0.25))
        .child(widgets::icon_svg(icons::WARNING, 12., theme::danger()))
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme::danger())
                .child(text.to_string()),
        )
        .into_any_element()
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
            .child(widgets::dot(theme::gold(), 6.))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::text_dim())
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
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_dim())
                        .child(prompt.message.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(56.))
                        .w_full()
                        .rounded(px(8.))
                        .bg(theme::ink())
                        .border_1()
                        .border_color(theme::moss().opacity(0.35))
                        .child(
                            div()
                                .text_size(px(26.))
                                .font_family(theme::font_mono())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::moss())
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
                                .text_size(px(10.5))
                                .font_family(theme::font_mono())
                                .text_color(theme::text_faint())
                                .truncate()
                                .child(uri.clone()),
                        )
                        .child(widgets::small_action(
                            "ms-copy-link",
                            "Copy link",
                            None,
                            theme::text_faint(),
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
                            Some(icons::CHECK),
                            theme::moss(),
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
                        .child(widgets::dot(theme::gold(), 5.))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme::text_faint())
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
                .w(px(460.))
                .flex()
                .flex_col()
                .rounded(px(12.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::line())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(12.))
                        .px(px(18.))
                        .pt(px(16.))
                        .pb(px(14.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(14.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .child("Sign in with Microsoft"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::text_dim())
                                        .child("This account will own the Minecraft licence."),
                                ),
                        )
                        .child(widgets::icon_svg(icons::GLOBE, 16., theme::moss())),
                )
                .child(
                    div()
                        .px(px(18.))
                        .pb(px(18.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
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
    let branch_focused = app.focus == Focus::Modal(Field::Branch);

    let mut body = div()
        .px(px(18.))
        .pb(px(16.))
        .flex()
        .flex_col()
        .gap(px(12.))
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
        .child(widgets::text_field(
            "edit-branch",
            "Branch",
            &form.branch,
            "main",
            branch_focused,
            branch_focused && caret,
            true,
            false,
            cx.listener(|this, _, _, cx| {
                this.focus = Focus::Modal(Field::Branch);
                cx.notify();
            }),
        ));

    if let Some(err) = &form.error {
        body = body.child(error_note(err));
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
                .w(px(430.))
                .flex()
                .flex_col()
                .rounded(px(12.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::line())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(12.))
                        .px(px(18.))
                        .pt(px(16.))
                        .pb(px(14.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(14.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .child("Edit instance"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::text_dim())
                                        .child(
                                            "Rename the environment or point it at another branch.",
                                        ),
                                ),
                        )
                        .child(widgets::icon_button(
                            "edit-close",
                            icons::X,
                            14.,
                            theme::text_faint(),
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
                        .px(px(18.))
                        .py(px(13.))
                        .border_t_1()
                        .border_color(theme::line_soft())
                        .bg(theme::panel())
                        .child(widgets::small_action(
                            "edit-cancel",
                            "Cancel",
                            None,
                            theme::text_faint(),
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

fn source_tabs(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(form) = &app.modal else {
        return div().into_any_element();
    };
    let current = form.source;
    let sources = [
        Source::Github,
        Source::Import,
        Source::Vanilla,
        Source::Modrinth,
    ];

    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(7.))
        .bg(theme::ink())
        .border_1()
        .border_color(theme::line_soft())
        .children(sources.into_iter().map(|source| {
            let active = source == current;
            let ready = source == Source::Github;
            div()
                .id(format!("source-{}", source.label()))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .flex_1()
                .h(px(28.))
                .rounded(px(5.))
                .cursor_pointer()
                .bg(if active {
                    theme::raised_active()
                } else {
                    theme::ink()
                })
                .text_size(px(11.))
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
                .child(source.label())
                .when(!ready, |el| el.child(widgets::dot(theme::text_faint(), 4.)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(modal) = &mut this.modal {
                        modal.source = source;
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
        field == Field::Repo,
        field == Field::Repo,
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
    app: &LauncherApp,
    form: &NewInstanceForm,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let _ = app;
    let can_submit = form.can_submit();
    let mut submit = div()
        .id("modal-submit")
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .h(px(32.))
        .px(px(14.))
        .rounded(px(6.))
        .bg(theme::moss())
        .text_color(theme::ink())
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .child(widgets::icon_svg(icons::FORK, 13., theme::ink()))
        .child("Clone repository");

    if can_submit {
        submit = submit
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x9ce6a1)))
            .active(|s| s.bg(rgb(0x74c97c)))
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
        .px(px(18.))
        .py(px(13.))
        .border_t_1()
        .border_color(theme::line_soft())
        .bg(theme::panel())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(widgets::key_hint("Tab"))
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme::text_faint())
                        .child("next field"),
                )
                .child(widgets::key_hint("Esc"))
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme::text_faint())
                        .child("cancel"),
                ),
        )
        .child(submit)
        .into_any_element()
}

// ---- toast ---------------------------------------------------------------

pub fn toast(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(toast) = &app.toast else {
        return div().into_any_element();
    };
    let color = toast.tone.color();
    let icon_data = match toast.tone {
        ToastTone::Success => icons::CHECK,
        ToastTone::Error => icons::WARNING,
        ToastTone::Warn => icons::WARNING,
        ToastTone::Info => icons::CLOCK,
    };

    div()
        .absolute()
        .left(px(0.))
        .right(px(0.))
        .bottom(px(20.))
        .flex()
        .justify_center()
        .child(
            div()
                .id("toast")
                .flex()
                .items_center()
                .gap(px(9.))
                .max_w(px(520.))
                .px(px(12.))
                .py(px(9.))
                .rounded(px(8.))
                .bg(theme::raised())
                .border_1()
                .border_color(color.opacity(0.3))
                .shadow(theme::shadow_pop())
                .occlude()
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.))
                        .rounded_full()
                        .bg(color.opacity(0.14))
                        .child(widgets::icon_svg(icon_data, 13., color)),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::text())
                        .child(toast.text.clone()),
                )
                .child(
                    div()
                        .id("toast-close")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::raised_hover()))
                        .child(widgets::icon_svg(icons::X, 11., theme::text_faint()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toast = None;
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}
