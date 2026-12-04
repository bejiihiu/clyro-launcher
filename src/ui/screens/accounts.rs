//! accounts: the active profile plus local offline profiles.

use gpui::{AnyElement, Context, FontWeight, MouseButton, div, prelude::*, px};

use crate::app::{Focus, LauncherApp};
use crate::icons;
use crate::service::{Account, AccountKind};
use crate::theme;
use crate::ui::screens::account_color;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let accounts = app.accounts();
    let offline = accounts
        .iter()
        .filter(|a| a.kind == AccountKind::Offline)
        .count();

    let mut page = widgets::page("accounts-scroll").child(
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(30.))
            .px(px(4.))
            .child(widgets::stat(
                accounts.len().to_string(),
                "profiles",
                theme::text(),
            ))
            .child(widgets::stat(
                offline.to_string(),
                "offline",
                if offline > 0 {
                    theme::sky()
                } else {
                    theme::text_dim()
                },
            ))
            .child(widgets::stat(
                app.active_account()
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| "none".into()),
                "playing as",
                theme::moss(),
            )),
    );

    if app.account_form {
        page = page.child(add_form(app, cx));
    }

    page.child(widgets::section(
        "PROFILES",
        Some("one account is active at a time".into()),
    ))
    .child(
        div().grid().flex_none().grid_cols(2).gap(px(12.)).children(
            accounts
                .iter()
                .map(|account| account_card(app, account, cx))
                .collect::<Vec<_>>(),
        ),
    )
    .when(accounts.is_empty(), |el| {
        el.child(
            div()
                .flex_none()
                .p(px(16.))
                .rounded(px(10.))
                .bg(theme::ink().opacity(0.45))
                .border_1()
                .border_color(theme::line_soft())
                .text_size(px(11.))
                .text_color(theme::text_dim())
                .child("No profiles yet — add an offline profile or sign in with Microsoft."),
        )
    })
    .child(about_note(app.has_microsoft()))
    .into_any_element()
}

fn add_form(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let focused = app.focus == Focus::Account;
    let caret = focused && app.caret_on;

    div()
        .id("account-form")
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(14.))
        .rounded(px(10.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::moss().opacity(0.45))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("New offline profile"),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(theme::text_faint())
                        .child("3–16 characters · no password · LAN only"),
                ),
        )
        .child(
            div()
                .id("account-name")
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
                .text_size(px(12.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::Account;
                        cx.notify();
                    }),
                )
                .when(app.account_draft.is_empty(), |el| {
                    el.child(div().text_color(theme::text_faint()).child("Profile name"))
                })
                .when(!app.account_draft.is_empty(), |el| {
                    el.child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(theme::text())
                            .child(app.account_draft.clone()),
                    )
                })
                .when(caret, |el| {
                    el.child(div().w(px(1.5)).h(px(14.)).bg(theme::moss()).flex_none())
                }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .child(widgets::small_action(
                    "account-cancel",
                    "Cancel",
                    None,
                    theme::text_faint(),
                    cx.listener(|this, _, _, cx| this.close_account_form(cx)),
                ))
                .child(widgets::primary_button(
                    "account-add",
                    "Add profile",
                    Some(icons::PLUS),
                    app.account_draft.trim().len() < 3,
                    cx.listener(|this, _, window, cx| this.submit_account(window, cx)),
                )),
        )
        .into_any_element()
}

fn account_card(
    _app: &LauncherApp,
    account: &Account,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let color = account_color(account.kind);
    let active = account.active;
    let id = account.id.clone();
    let remove_id = account.id.clone();

    div()
        .id(format!("account-{}", account.id))
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(12.))
        .rounded(px(10.))
        .bg(theme::raised())
        .border_1()
        .border_color(if active {
            theme::moss().opacity(0.55)
        } else {
            theme::line()
        })
        .when(active, |el| {
            el.shadow(theme::shadow_glow(theme::moss_wash()))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(36.))
                        .rounded(px(8.))
                        .bg(theme::moss_deep())
                        .border_1()
                        .border_color(theme::line())
                        .child(widgets::icon_svg(
                            if account.kind == AccountKind::Microsoft {
                                icons::USER
                            } else {
                                icons::GLOBE
                            },
                            18.,
                            color,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .truncate()
                                        .child(account.name.clone()),
                                )
                                .when(active, |el| {
                                    el.child(widgets::chip(
                                        "active",
                                        theme::moss(),
                                        theme::moss_wash(),
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme::text_faint())
                                .truncate()
                                .child(account.detail.clone()),
                        ),
                )
                .child(widgets::chip(
                    account.kind.label(),
                    color,
                    theme::white_04(),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(9.5))
                        .font_family(theme::font_mono())
                        .text_color(theme::text_faint())
                        .child(format!("uuid · {}", account.short_uuid())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when(!active, |el| {
                            el.child(widgets::small_action(
                                format!("acc-use-{}", id),
                                "Use",
                                Some(icons::CHECK),
                                theme::moss(),
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.use_account(id.clone(), window, cx);
                                }),
                            ))
                        })
                        .child(widgets::icon_button(
                            format!("acc-remove-{}", remove_id),
                            icons::TRASH,
                            13.,
                            theme::text_faint(),
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.remove_account(remove_id.clone(), window, cx);
                            }),
                        )),
                ),
        )
        .into_any_element()
}

fn about_note(microsoft_ready: bool) -> AnyElement {
    let text = if microsoft_ready {
        "Microsoft sign-in uses the device-code flow: Clyro shows a short code, you finish in the browser, and the Minecraft licence is checked before the account is stored."
    } else {
        "Microsoft sign-in needs an Azure application client ID, approved by Mojang (aka.ms/mce-reviewappid). Add it in Settings; offline profiles work right now."
    };

    div()
        .flex_none()
        .flex()
        .items_start()
        .gap(px(8.))
        .p(px(12.))
        .rounded(px(8.))
        .bg(theme::ink().opacity(0.45))
        .border_1()
        .border_color(theme::line_soft())
        .child(div().flex_none().mt(px(1.)).child(widgets::icon_svg(
            icons::WARNING,
            13.,
            if microsoft_ready {
                theme::moss()
            } else {
                theme::gold()
            },
        )))
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme::text_dim())
                .child(text),
        )
        .into_any_element()
}
