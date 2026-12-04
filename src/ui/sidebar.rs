//! left rail: library nav, manage nav, settings and the active account.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{LauncherApp, Nav};
use crate::icons;
use crate::service::{AccountKind, DownloadState};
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
        .border_color(theme::line_soft())
        .child(
            div()
                .flex()
                .flex_col()
                .px(px(10.))
                .pt(px(14.))
                .gap(px(18.))
                .child(nav_group("LIBRARY", &Nav::LIBRARY, app, cx))
                .child(nav_group("MANAGE", &Nav::MANAGE, app, cx)),
        )
        .child(
            div()
                .px(px(10.))
                .pb(px(12.))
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
        .gap(px(4.))
        .child(
            div()
                .px(px(8.))
                .pb(px(4.))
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
        theme::moss()
    } else {
        theme::text_faint()
    };
    let text_color = if active {
        theme::text()
    } else {
        theme::text_dim()
    };
    let badge = badge_for(nav, app);
    let badge_hot = matches!(nav, Nav::Downloads) && badge.is_some();

    div()
        .id(format!("nav-{}", nav.label()))
        .relative()
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(32.))
        .px(px(9.))
        .rounded(px(6.))
        .cursor_pointer()
        .bg(if active {
            theme::raised_hover()
        } else {
            theme::panel()
        })
        .text_size(px(12.))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(text_color)
        .hover(|s| s.bg(theme::raised_hover()).text_color(theme::text()))
        .when(active, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(8.))
                    .w(px(2.))
                    .h(px(16.))
                    .rounded_full()
                    .bg(theme::moss()),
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
                    .min_w(px(20.))
                    .h(px(18.))
                    .px(px(5.))
                    .rounded_full()
                    .bg(if badge_hot {
                        theme::gold_wash()
                    } else {
                        theme::ink()
                    })
                    .border_1()
                    .border_color(if badge_hot {
                        theme::gold().opacity(0.25)
                    } else {
                        theme::line()
                    })
                    .text_size(px(9.5))
                    .font_family(theme::font_mono())
                    .text_color(if badge_hot {
                        theme::gold()
                    } else {
                        theme::text_dim()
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
        .gap(px(8.))
        .h(px(50.))
        .px(px(8.))
        .rounded(px(8.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line())
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised_hover()).border_color(theme::white_12()))
        .on_click(cx.listener(|this, _, _, cx| this.set_nav(Nav::Accounts, cx)))
        .child(
            div()
                .flex_none()
                .size(px(30.))
                .rounded(px(7.))
                .overflow_hidden()
                .bg(theme::moss_deep())
                .border_1()
                .border_color(theme::line())
                .child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(widgets::icon_svg(icons::USER, 17., theme::moss())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(widgets::semibold(name, 12., theme::text()).truncate())
                .child(widgets::label(detail, 10., theme::text_faint()).truncate()),
        )
        .child(widgets::dot(
            if online {
                theme::moss()
            } else {
                theme::text_faint()
            },
            6.,
        ))
        .into_any_element()
}
