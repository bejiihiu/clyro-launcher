//! java: discovered, managed and custom runtimes plus per-instance compatibility.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::LauncherApp;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let runtimes = &app.state.runtimes;
    let managed = runtimes
        .iter()
        .filter(|runtime| runtime.source == "managed")
        .count();
    let system = runtimes
        .iter()
        .filter(|runtime| runtime.source == "system")
        .count();
    let default_major = app.state.default_java;

    let install_button = widgets::primary_button(
        "java-install",
        "Install runtime",
        Some(icons::PLUS),
        app.loading(),
        cx.listener(|this, _, _, cx| this.open_java_install(cx)),
    );

    let inventory: AnyElement = if let Some(error) = &app.state.errors.runtimes {
        widgets::empty_state(
            icons::WARNING,
            "Java runtimes are unavailable",
            error,
            Some(widgets::ghost_button(
                "java-retry",
                "Try again",
                Some(icons::SYNC),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.discover_java(cx)),
            )),
        )
    } else if runtimes.is_empty() {
        widgets::empty_state(
            icons::PLAY,
            "No Java runtime registered",
            "Discovery runs at startup. Scan again, or install a managed runtime.",
            Some(widgets::primary_button(
                "java-scan-empty",
                "Scan for runtimes",
                Some(icons::SYNC),
                false,
                cx.listener(|this, _, _, cx| this.discover_java(cx)),
            )),
        )
    } else {
        widgets::list_panel()
            .child(head())
            .children(
                runtimes
                    .iter()
                    .enumerate()
                    .map(|(index, runtime)| row(app, index, runtime, default_major, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    };

    let mut compatibility = div().flex().flex_col().gap(px(1.));
    if app.state.manifests.is_empty() {
        compatibility = compatibility.child(
            div()
                .px(px(16.))
                .py(px(13.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .child("No instance manifests loaded yet. Open this screen again after creating an instance."),
        );
    } else {
        for (index, manifest) in app.state.manifests.iter().enumerate() {
            let required = u32::from(manifest.runtime.java_major);
            let covered = app.state.has_java_major(required);
            let pinned = manifest.runtime.strategy.as_str() != "managed";
            let install_major = required.min(u32::from(u16::MAX)) as u16;
            compatibility = compatibility.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .h(px(46.))
                    .px(px(14.))
                    .when(index > 0, |el| {
                        el.border_t_1().border_color(theme::border_soft())
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(theme::TEXT_BODY))
                            .text_color(theme::text())
                            .child(manifest.name.clone()),
                    )
                    .child(widgets::chip(
                        format!("needs java {required}"),
                        if covered {
                            theme::muted()
                        } else {
                            theme::danger()
                        },
                        if covered {
                            theme::white_04()
                        } else {
                            theme::danger_wash()
                        },
                    ))
                    .when(pinned, |el| {
                        el.child(widgets::chip(
                            format!("pinned {}", manifest.runtime.strategy.as_str()),
                            theme::sky(),
                            theme::sky_wash(),
                        ))
                    })
                    .when(!covered, |el| {
                        el.child(widgets::small_action(
                            format!("java-install-{required}-{index}"),
                            format!("Install Java {required}"),
                            Some(icons::DOWNLOAD),
                            theme::accent(),
                            cx.listener(move |this, _, _, cx| {
                                this.open_java_install_for(install_major, cx)
                            }),
                        ))
                    }),
            );
        }
    }

    let job = app.state.java_install.as_ref().map(|job| {
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_SMALL))
                            .text_color(theme::muted())
                            .child(format!(
                                "Installing Java {} ({}) · {}",
                                job.major, job.vendor, job.phase
                            )),
                    )
                    .when_some(job.error.clone(), |el, error| {
                        el.child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::danger())
                                .child(error),
                        )
                    })
                    .when(job.error.is_none(), |el| {
                        el.child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .font_family(theme::font_mono())
                                .text_color(theme::subtle())
                                .child(format!("{}%", (job.progress * 100.).round() as u32)),
                        )
                    }),
            )
            .child(widgets::progress(
                job.progress,
                if job.error.is_some() {
                    theme::danger()
                } else {
                    theme::success()
                },
            ))
            .into_any_element()
    });

    widgets::page("java-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(32.))
                .px(px(2.))
                .child(widgets::stat(
                    runtimes.len().to_string(),
                    "runtimes",
                    theme::text(),
                ))
                .child(widgets::stat(
                    managed.to_string(),
                    "managed",
                    theme::success(),
                ))
                .child(widgets::stat(system.to_string(), "system", theme::sky()))
                .child(widgets::stat(
                    format!("{default_major}"),
                    "default major",
                    theme::accent(),
                ))
                .child(div().flex_1())
                .child(install_button),
        )
        .when_some(job, |el, job| el.child(widgets::list_panel().child(job)))
        .child(widgets::section(
            "RUNTIME INVENTORY",
            Some(format!("{} entries", runtimes.len())),
        ))
        .child(inventory)
        .child(widgets::section(
            "INSTANCE COMPATIBILITY",
            Some("required major from each manifest".to_owned()),
        ))
        .child(widgets::list_panel().child(compatibility))
        .into_any_element()
}

fn head() -> AnyElement {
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
        .child(div().w(px(20.)).flex_none())
        .child(div().flex_1().child("RUNTIME"))
        .child(div().w(px(96.)).child("SOURCE"))
        .child(div().w(px(80.)).child("VERSION"))
        .child(div().w(px(110.)).child("USED BY"))
        .child(div().w(px(178.)).child("ACTIONS"))
        .into_any_element()
}

fn row(
    app: &LauncherApp,
    index: usize,
    runtime: &launcher_api::JavaRuntimeInfo,
    default_major: u16,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let used = app.state.java_used_by(runtime.major);
    let pinned = app.state.java_pinned_by(runtime.major);
    let is_default = u16::try_from(runtime.major).ok() == Some(default_major);
    let id = runtime.id.clone();
    let path = runtime.home.display().to_string();
    let label = format!("Java {}", runtime.major);

    let remove: AnyElement = match id.clone() {
        Some(id) => widgets::small_action(
            format!("java-remove-{}", runtime.path.display()),
            "Remove",
            Some(icons::TRASH),
            theme::danger(),
            cx.listener(move |this, _, _, cx| {
                this.request_remove_java(id.clone(), label.clone(), path.clone(), cx)
            }),
        ),
        None => widgets::chip("system", theme::subtle(), theme::white_04()).into_any_element(),
    };

    let verify: AnyElement = match id {
        Some(id) => widgets::small_action(
            format!("java-verify-{}", runtime.path.display()),
            "Verify",
            Some(icons::CHECK),
            theme::subtle(),
            cx.listener(move |this, _, _, cx| this.verify_java(id.clone(), cx)),
        ),
        None => div().into_any_element(),
    };

    let set_default: AnyElement = if is_default {
        widgets::chip("default", theme::success(), theme::moss_wash()).into_any_element()
    } else {
        let major = runtime.major.min(u32::from(u16::MAX)) as u16;
        widgets::small_action(
            format!("java-default-{}", runtime.path.display()),
            "Set default",
            Some(icons::CHECK),
            theme::accent(),
            cx.listener(move |this, _, _, cx| this.set_default_java_major(major, cx)),
        )
    };

    widgets::row(index)
        .id(format!("java-{}", runtime.path.display()))
        .h(px(66.))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded(px(theme::R_MD))
                .bg(if is_default {
                    theme::moss_deep()
                } else {
                    theme::bg().opacity(0.5)
                })
                .child(widgets::icon_svg(
                    icons::PLAY,
                    15.,
                    if is_default {
                        theme::accent()
                    } else {
                        theme::subtle()
                    },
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
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child(format!("Java {} · {}", runtime.major, runtime.vendor)),
                        )
                        .child(widgets::chip(
                            runtime.arch.clone(),
                            theme::subtle(),
                            theme::white_04(),
                        )),
                )
                .child(
                    div()
                        .max_w(px(520.))
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(runtime.home.display().to_string()),
                ),
        )
        .child(div().w(px(96.)).child(widgets::chip(
            runtime.source.clone(),
            theme::muted(),
            theme::white_04(),
        )))
        .child(
            div()
                .w(px(80.))
                .text_size(px(theme::TEXT_MICRO))
                .font_family(theme::font_mono())
                .text_color(theme::muted())
                .truncate()
                .child(runtime.full_version.clone()),
        )
        .child(
            div()
                .w(px(110.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::muted())
                        .child(if used == 0 {
                            "—".to_owned()
                        } else {
                            format!("{used} instance(s)")
                        }),
                )
                .when(pinned > 0, |el| {
                    el.child(
                        div()
                            .text_size(px(9.5))
                            .text_color(theme::sky())
                            .child(format!("{pinned} pinned")),
                    )
                }),
        )
        .child(
            div()
                .w(px(178.))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(5.))
                .child(set_default)
                .child(verify)
                .child(remove),
        )
        .into_any_element()
}
