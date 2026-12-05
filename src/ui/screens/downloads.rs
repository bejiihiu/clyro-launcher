//! downloads: the real transfer queue with live progress.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{DownloadFilter, LauncherApp};
use crate::app_state::{Download, DownloadState};
use crate::icons;
use crate::theme;
use crate::ui::screens::{download_color, download_wash, icon_tile};
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let all = app.downloads();
    let active = all
        .iter()
        .filter(|row| matches!(row.state, DownloadState::Active | DownloadState::Verifying))
        .count();
    let queued = all
        .iter()
        .filter(|row| row.state == DownloadState::Queued)
        .count();
    let done = all
        .iter()
        .filter(|row| row.state == DownloadState::Done)
        .count();
    let failed = all
        .iter()
        .filter(|row| matches!(row.state, DownloadState::Failed | DownloadState::Cancelled))
        .count();

    let visible: Vec<&Download> = all
        .iter()
        .filter(|row| app.download_filter.matches(row.state))
        .collect();

    let filtered = visible.len();
    let shown = all.len();

    let mut filters = div().flex().items_center().gap(px(6.));
    for filter in [
        DownloadFilter::All,
        DownloadFilter::Active,
        DownloadFilter::Finished,
        DownloadFilter::Failed,
    ] {
        let chosen = app.download_filter == filter;
        filters = filters.child(widgets::chip_tab(
            format!("dl-filter-{}", filter.label()),
            filter.label(),
            chosen,
            cx.listener(move |this, _, _, cx| this.set_download_filter(filter, cx)),
        ));
    }

    let head = div()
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
        .child(div().w(px(32.)).flex_none())
        .child(div().flex_1().child("TRANSFER"))
        .child(div().w(px(108.)).child("STATE"))
        .child(div().w(px(178.)).child("ACTIONS"));

    let body: AnyElement = if app.loading() {
        widgets::empty_state(
            icons::CLOCK,
            "Opening the launcher",
            "The download queue is read from the database after startup.",
            None,
        )
    } else if visible.is_empty() {
        let action = (app.download_filter != DownloadFilter::All).then(|| {
            widgets::ghost_button(
                "dl-show-all",
                "Show all transfers",
                None,
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.set_download_filter(DownloadFilter::All, cx)),
            )
        });
        widgets::empty_state(
            icons::DOWNLOAD,
            "No transfers here",
            if shown == 0 {
                "The launcher queue is empty. Installing an instance fills it with real files."
            } else {
                "Switch the filter to see the rest of the queue."
            },
            action,
        )
    } else {
        widgets::list_panel()
            .child(head)
            .children(
                visible
                    .iter()
                    .enumerate()
                    .map(|(ix, row)| download_row(row, ix, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    };

    widgets::page("downloads-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(32.))
                .px(px(2.))
                .child(widgets::stat(
                    format!("{active}"),
                    "downloading",
                    if active > 0 {
                        theme::success()
                    } else {
                        theme::muted()
                    },
                ))
                .child(widgets::stat(queued.to_string(), "queued", theme::muted()))
                .child(widgets::stat(done.to_string(), "finished", theme::muted()))
                .child(widgets::stat(
                    failed.to_string(),
                    "failed",
                    if failed > 0 {
                        theme::danger()
                    } else {
                        theme::muted()
                    },
                ))
                .child(div().flex_1())
                .child(filters),
        )
        .child(limits(app, cx))
        .child(widgets::section(
            "QUEUE",
            Some(format!("{filtered} of {shown} transfers")),
        ))
        .child(body)
        .into_any_element()
}

fn limits(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .p(px(14.))
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child("Concurrency for the transfer queue. Saving applies it to the running scheduler immediately; queued transfers start under the new cap and active transfers keep their slot."),
                )
                .child(stepper(
                    "limit-global-down",
                    "limit-global-up",
                    app.limits_global,
                    cx.listener(|this, _, _, cx| this.adjust_limit_global(-1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_limit_global(1, cx)),
                ))
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("global"),
                )
                .child(stepper(
                    "limit-host-down",
                    "limit-host-up",
                    app.limits_per_host,
                    cx.listener(|this, _, _, cx| this.adjust_limit_per_host(-1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_limit_per_host(1, cx)),
                ))
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("per host"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(widgets::icon_button(
                            "limit-rps-down",
                            icons::MINUS,
                            12.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.adjust_limit_rps(-1, cx)),
                        ))
                        .child(
                            div()
                                .w(px(38.))
                                .flex()
                                .justify_center()
                                .text_size(px(theme::TEXT_MICRO))
                                .font_family(theme::font_mono())
                                .text_color(theme::accent())
                                .child(
                                    app.limits_rps
                                        .map(|rate| rate.to_string())
                                        .unwrap_or_else(|| "off".to_owned()),
                                ),
                        )
                        .child(widgets::icon_button(
                            "limit-rps-up",
                            icons::PLUS,
                            12.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.adjust_limit_rps(1, cx)),
                        )),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("req/s"),
                )
                .child(widgets::ghost_button(
                    "limit-save",
                    "Save limits",
                    Some(icons::CHECK),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.save_download_limits(cx)),
                )),
        );
    if let Some(error) = &app.download_error {
        panel = panel.child(widgets::error_note(error));
    }
    panel.into_any_element()
}

fn stepper(
    down: &'static str,
    up: &'static str,
    value: usize,
    on_down: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    on_up: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .child(widgets::icon_button(
            down,
            icons::MINUS,
            12.,
            theme::subtle(),
            on_down,
        ))
        .child(
            div()
                .w(px(34.))
                .flex()
                .justify_center()
                .text_size(px(theme::TEXT_BODY))
                .font_family(theme::font_mono())
                .text_color(theme::accent())
                .child(value.to_string()),
        )
        .child(widgets::icon_button(
            up,
            icons::PLUS,
            12.,
            theme::subtle(),
            on_up,
        ))
        .into_any_element()
}

fn download_row(row: &Download, index: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let color = download_color(row.state);
    let wash = download_wash(row.state);
    let id = row.id.clone();

    let mut actions = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.))
        .w(px(178.));
    match row.state {
        DownloadState::Active | DownloadState::Queued | DownloadState::Verifying => {
            let id = id.clone();
            actions = actions.child(widgets::small_action(
                format!("dl-pause-{}", row.id),
                "Pause",
                Some(icons::PAUSE),
                theme::warning(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_toggle(id.clone(), window, cx);
                }),
            ));
        }
        DownloadState::Paused => {
            let id = id.clone();
            actions = actions.child(widgets::small_action(
                format!("dl-resume-{}", row.id),
                "Resume",
                Some(icons::PLAY),
                theme::accent(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_toggle(id.clone(), window, cx);
                }),
            ));
        }
        DownloadState::Failed | DownloadState::Cancelled => {
            let id = id.clone();
            actions = actions.child(widgets::small_action(
                format!("dl-retry-{}", row.id),
                "Retry",
                Some(icons::SYNC),
                theme::subtle(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_retry(id.clone(), window, cx);
                }),
            ));
        }
        DownloadState::Done => {}
    }
    actions = actions.child(widgets::icon_button(
        format!("dl-remove-{}", row.id),
        icons::TRASH,
        13.,
        theme::subtle(),
        cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.download_remove(id.clone(), window, cx);
        }),
    ));

    let detail = match row.error.as_deref() {
        Some(error) => format!("{} · {} · {error}", row.source, row.size_line()),
        None if row.state == DownloadState::Active => {
            format!(
                "{} · {} · {}",
                row.source,
                row.size_line(),
                row.speed_line()
            )
        }
        None => format!("{} · {}", row.source, row.size_line()),
    };

    widgets::row(index)
        .id(format!("dl-{}", row.id))
        .h(px(64.))
        .child(icon_tile(icons::DOWNLOAD, color, 32.))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme::TEXT_BODY + 0.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child(row.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(theme::TEXT_MICRO))
                                .font_family(theme::font_mono())
                                .text_color(color)
                                .child(format!("{}%", row.percent())),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .truncate()
                        .child(detail),
                )
                .child(div().mt(px(4.)).child(widgets::progress(
                    row.progress,
                    if matches!(row.state, DownloadState::Paused | DownloadState::Failed) {
                        color
                    } else {
                        theme::success()
                    },
                ))),
        )
        .child(div().flex().items_center().w(px(108.)).child(widgets::chip(
            row.state.label(),
            color,
            wash,
        )))
        .child(actions)
        .into_any_element()
}
