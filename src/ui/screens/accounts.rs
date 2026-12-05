//! accounts: the active profile plus local offline profiles.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{Focus, LauncherApp};
use crate::app_state::{Account, AccountKind};
use crate::icons;
use crate::theme;
use crate::ui::screens::account_color;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    if app.loading() {
        return widgets::empty_state(
            icons::CLOCK,
            "Opening the launcher",
            "Accounts load from the credential store after startup.",
            None,
        );
    }
    if let Some((code, message)) = app.startup_error() {
        return widgets::empty_state(
            icons::WARNING,
            "The launcher could not start",
            &format!("[{code}] {message}"),
            None,
        );
    }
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
            .gap(px(32.))
            .px(px(2.))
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
                    theme::muted()
                },
            ))
            .child(widgets::stat(
                app.active_account()
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| "none".into()),
                "playing as",
                theme::success(),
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
    .when(accounts.is_empty(), |el| el.child(empty_accounts(cx)))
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
        .gap(px(12.))
        .p(px(16.))
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::accent().opacity(0.45))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_BODY + 0.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("New offline profile"),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("3–16 characters · no password · LAN only"),
                ),
        )
        .child(widgets::text_field(
            "account-name",
            "Profile name",
            &app.account_draft,
            "e.g. Steve",
            focused,
            caret,
            false,
            false,
            cx.listener(|this, _, _, cx| {
                this.focus = Focus::Account;
                cx.notify();
            }),
        ))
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
                    theme::subtle(),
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

    widgets::card()
        .id(format!("account-{}", account.id))
        .gap(px(12.))
        .p(px(14.))
        .border_color(if active {
            theme::accent().opacity(0.55)
        } else {
            theme::border()
        })
        .when(active, |el| {
            el.shadow(theme::shadow_glow(theme::moss_wash()))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(11.))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(38.))
                        .rounded(px(theme::R_MD))
                        .bg(theme::moss_deep())
                        .border_1()
                        .border_color(theme::border())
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
                                        .text_size(px(theme::TEXT_BODY + 0.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .truncate()
                                        .child(account.name.clone()),
                                )
                                .when(active, |el| {
                                    el.child(widgets::chip(
                                        "active",
                                        theme::success(),
                                        theme::moss_wash(),
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::subtle())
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
                        .text_color(theme::subtle())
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
                                theme::accent(),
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
                            theme::subtle(),
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.remove_account(remove_id.clone(), window, cx);
                            }),
                        )),
                ),
        )
        .into_any_element()
}

fn empty_accounts(cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(14.))
        .p(px(18.))
        .rounded(px(theme::R_LG))
        .bg(theme::surface().opacity(0.55))
        .border_1()
        .border_color(theme::border_soft())
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(44.))
                .rounded_full()
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .child(widgets::icon_svg(icons::USER, 20., theme::subtle())),
        )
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
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("No profiles yet"),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child("Add an offline profile now, or sign in with Microsoft once a client ID is configured."),
                ),
        )
        .child(widgets::ghost_button(
            "empty-add-profile",
            "Add offline profile",
            Some(icons::PLUS),
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.open_account_form(cx)),
        ))
        .into_any_element()
}

fn about_note(microsoft_ready: bool) -> AnyElement {
    let text = if microsoft_ready {
        "Microsoft sign-in uses the device-code flow: Clyro shows a short code, you finish in the browser, and the Minecraft licence is checked before the account is stored."
    } else {
        "Microsoft sign-in needs an Azure application client ID, approved by Mojang (aka.ms/mce-reviewappid). Add it in Settings; offline profiles work right now."
    };
    let color = if microsoft_ready {
        theme::success()
    } else {
        theme::warning()
    };

    div()
        .flex_none()
        .flex()
        .items_start()
        .gap(px(9.))
        .p(px(13.))
        .rounded(px(theme::R_MD))
        .bg(theme::bg().opacity(0.45))
        .border_1()
        .border_color(theme::border_soft())
        .child(
            div()
                .flex_none()
                .mt(px(1.))
                .child(widgets::icon_svg(icons::INFO, 13., color)),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::muted())
                .child(text),
        )
        .into_any_element()
}
