//! downloads: the transfer queue with live progress.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{DownloadFilter, LauncherApp};
use crate::icons;
use crate::service::{Download, DownloadState};
use crate::theme;
use crate::ui::screens::{download_color, download_icon, download_wash, icon_tile};
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let all = app.downloads();
    let active = all
        .iter()
        .filter(|d| d.state == DownloadState::Active)
        .count();
    let queued = all
        .iter()
        .filter(|d| d.state == DownloadState::Queued)
        .count();
    let done = all
        .iter()
        .filter(|d| d.state == DownloadState::Done)
        .count();
    let failed = all
        .iter()
        .filter(|d| d.state == DownloadState::Failed)
        .count();

    let visible: Vec<&Download> = all
        .iter()
        .filter(|d| app.download_filter.matches(d.state))
        .collect();

    let filtered = visible.len();
    let shown = all.len();

    let mut filters = div().flex().items_center().gap(px(6.));
    for filter in [
        DownloadFilter::All,
        DownloadFilter::Active,
        DownloadFilter::Finished,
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
        .items_center()
        .gap(px(10.))
        .h(px(26.))
        .px(px(12.))
        .border_b_1()
        .border_color(theme::line_soft())
        .bg(theme::ink().opacity(0.25))
        .text_size(px(9.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(div().w(px(30.)).flex_none())
        .child(div().flex_1().child("TRANSFER"))
        .child(div().w(px(104.)).child("STATE"))
        .child(div().w(px(178.)).child("ACTIONS"));

    let list = widgets::list_panel().child(head).children(
        visible
            .iter()
            .enumerate()
            .map(|(ix, dl)| download_row(dl, ix, cx))
            .collect::<Vec<_>>(),
    );

    let body: AnyElement = if visible.is_empty() {
        widgets::empty_state(
            icons::DOWNLOAD,
            "No transfers here",
            "Switch the filter or queue a mod from a repository.",
            None,
        )
    } else {
        list.into_any_element()
    };

    widgets::page("downloads-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(30.))
                .px(px(4.))
                .child(widgets::stat(
                    format!("{active}"),
                    "downloading",
                    if active > 0 {
                        theme::moss()
                    } else {
                        theme::text_dim()
                    },
                ))
                .child(widgets::stat(
                    queued.to_string(),
                    "queued",
                    theme::text_dim(),
                ))
                .child(widgets::stat(
                    done.to_string(),
                    "finished",
                    theme::text_dim(),
                ))
                .child(widgets::stat(
                    failed.to_string(),
                    "failed",
                    if failed > 0 {
                        theme::danger()
                    } else {
                        theme::text_dim()
                    },
                ))
                .child(div().flex_1())
                .child(filters),
        )
        .child(widgets::section(
            "QUEUE",
            Some(format!("{filtered} of {shown} transfers")),
        ))
        .child(body)
        .into_any_element()
}

fn download_row(dl: &Download, index: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let color = download_color(dl.state);
    let wash = download_wash(dl.state);
    let id = dl.id.clone();

    let mut actions = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.))
        .w(px(178.));
    match dl.state {
        DownloadState::Active | DownloadState::Queued => {
            let id = id.clone();
            actions = actions.child(widgets::small_action(
                format!("dl-pause-{}", dl.id),
                "Pause",
                Some(icons::PAUSE),
                theme::gold(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_toggle(id.clone(), window, cx);
                }),
            ));
        }
        DownloadState::Paused => {
            let id = id.clone();
            actions = actions.child(widgets::small_action(
                format!("dl-resume-{}", dl.id),
                "Resume",
                Some(icons::PLAY),
                theme::moss(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_toggle(id.clone(), window, cx);
                }),
            ));
        }
        DownloadState::Failed => {
            let id = id.clone();
            actions = actions.child(widgets::small_action(
                format!("dl-retry-{}", dl.id),
                "Retry",
                Some(icons::SYNC),
                theme::text_faint(),
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_retry(id.clone(), window, cx);
                }),
            ));
        }
        DownloadState::Done => {}
    }
    actions = actions.child(widgets::icon_button(
        format!("dl-remove-{}", dl.id),
        icons::TRASH,
        13.,
        theme::text_faint(),
        cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.download_remove(id.clone(), window, cx);
        }),
    ));

    widgets::row(index)
        .id(format!("dl-{}", dl.id))
        .h(px(62.))
        .child(icon_tile(download_icon(dl.kind), color, 30.))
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
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child(dl.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(9.5))
                                .font_family(theme::font_mono())
                                .text_color(color)
                                .child(format!("{}%", dl.percent())),
                        ),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme::text_faint())
                        .truncate()
                        .child(format!(
                            "{} · {} · {}",
                            dl.source,
                            dl.kind.label(),
                            dl.size_line()
                        )),
                )
                .child(div().mt(px(3.)).child(widgets::progress(
                    dl.progress,
                    if matches!(dl.state, DownloadState::Paused | DownloadState::Failed) {
                        color
                    } else {
                        theme::moss()
                    },
                ))),
        )
        .child(div().flex().items_center().w(px(104.)).child(widgets::chip(
            dl.state.label(),
            color,
            wash,
        )))
        .child(actions)
        .into_any_element()
}
