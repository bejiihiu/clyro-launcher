//! left rail: library nav, manage nav, settings and the active account.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{LauncherApp, Nav};
use crate::app_state::{AccountKind, DownloadState};
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn sidebar(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .w(px(theme::SIDEBAR_W))
        .h_full()
        .flex()
        .flex_col()
        .justify_between()
        .bg(theme::panel())
        .border_r_1()
        .border_color(theme::border_soft())
        .child(
            div()
                .flex()
                .flex_col()
                .px(px(12.))
                .pt(px(16.))
                .gap(px(20.))
                .child(nav_group("LIBRARY", &Nav::LIBRARY, app, cx))
                .child(nav_group("MANAGE", &Nav::MANAGE, app, cx))
                .child(nav_group("SYSTEM", &Nav::SYSTEM, app, cx)),
        )
        .child(
            div()
                .px(px(12.))
                .pb(px(14.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(nav_item(Nav::Settings, app, cx))
                .child(account_card(app, cx)),
        )
        .into_any_element()
}

fn nav_group(
    title: &str,
    items: &[Nav],
    app: &LauncherApp,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .px(px(10.))
                .pb(px(5.))
                .child(widgets::section_label(title)),
        )
        .children(
            items
                .iter()
                .map(|nav| nav_item(*nav, app, cx))
                .collect::<Vec<_>>(),
        )
        .into_any_element()
}

fn badge_for(nav: Nav, app: &LauncherApp) -> Option<String> {
    match nav {
        Nav::Instances => Some(app.instances().len().to_string()),
        Nav::Downloads => {
            let running = app
                .downloads()
                .iter()
                .filter(|d| d.state == DownloadState::Active)
                .count();
            (running > 0).then(|| running.to_string())
        }
        _ => None,
    }
}

fn nav_item(nav: Nav, app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let active = app.nav == nav;
    let icon_color = if active {
        theme::accent()
    } else {
        theme::subtle()
    };
    let text_color = if active {
        theme::text()
    } else {
        theme::muted()
    };
    let badge = badge_for(nav, app);
    let badge_hot = matches!(nav, Nav::Downloads) && badge.is_some();

    div()
        .id(format!("nav-{}", nav.label()))
        .relative()
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(34.))
        .px(px(10.))
        .rounded(px(theme::R_MD))
        .cursor_pointer()
        .bg(if active {
            theme::surface_hover()
        } else {
            theme::panel()
        })
        .text_size(px(theme::TEXT_BODY))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(text_color)
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .when(active, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(9.))
                    .w(px(2.))
                    .h(px(16.))
                    .rounded_full()
                    .bg(theme::accent()),
            )
        })
        .child(widgets::icon_svg(nav.icon(), 16., icon_color))
        .child(div().flex_1().child(nav.label()))
        .when_some(badge, |el, badge| {
            el.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .min_w(px(22.))
                    .h(px(20.))
                    .px(px(6.))
                    .rounded_full()
                    .bg(if badge_hot {
                        theme::gold_wash()
                    } else {
                        theme::bg()
                    })
                    .border_1()
                    .border_color(if badge_hot {
                        theme::warning().opacity(0.25)
                    } else {
                        theme::border()
                    })
                    .text_size(px(theme::TEXT_MICRO))
                    .font_family(theme::font_mono())
                    .text_color(if badge_hot {
                        theme::warning()
                    } else {
                        theme::muted()
                    })
                    .child(badge),
            )
        })
        .on_click(cx.listener(move |this, _, _, cx| this.set_nav(nav, cx)))
        .into_any_element()
}

fn account_card(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let account = app.active_account();
    let name = account
        .map(|a| a.name.clone())
        .unwrap_or_else(|| "No account".into());
    let detail = account
        .map(|a| a.detail.clone())
        .unwrap_or_else(|| "Add a profile to play".into());
    let online = account
        .map(|a| a.kind == AccountKind::Microsoft)
        .unwrap_or(false);

    div()
        .id("account-card")
        .flex()
        .items_center()
        .gap(px(9.))
        .h(px(54.))
        .px(px(9.))
        .rounded(px(theme::R_MD + 2.))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).border_color(theme::white_12()))
        .on_click(cx.listener(|this, _, _, cx| this.set_nav(Nav::Accounts, cx)))
        .child(
            div()
                .flex_none()
                .size(px(32.))
                .rounded(px(theme::R_MD))
                .overflow_hidden()
                .bg(theme::moss_deep())
                .border_1()
                .border_color(theme::border())
                .child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(widgets::icon_svg(icons::USER, 17., theme::accent())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(1.))
                .child(widgets::semibold(name, 12., theme::text()).truncate())
                .child(widgets::label(detail, 10., theme::subtle()).truncate()),
        )
        .child(widgets::dot(
            if online {
                theme::success()
            } else {
                theme::subtle()
            },
            6.,
        ))
        .into_any_element()
}
