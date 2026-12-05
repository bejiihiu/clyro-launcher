//! diagnostics: log tail with filters, metric snapshot and support bundle.

use gpui::{AnyElement, Context, div, prelude::*, px};

use crate::app::{Focus, LauncherApp};
use crate::app_state::format_bytes;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let view = &app.state.diagnostics;
    let visible = app.state.filtered_logs();

    let mut sources = div().flex().items_center().gap(px(6.)).flex_wrap();
    sources = sources.child(widgets::chip_tab(
        "diag-source-launcher",
        "Launcher log",
        view.source.is_none(),
        cx.listener(|this, _, _, cx| this.set_log_source(None, cx)),
    ));
    for instance in &app.state.instances {
        let id = instance.id.clone();
        let chosen = view.source.as_deref() == Some(instance.id.as_str());
        sources = sources.child(widgets::chip_tab(
            format!("diag-source-{}", instance.id),
            instance.name.clone(),
            chosen,
            cx.listener(move |this, _, _, cx| this.set_log_source(Some(id.clone()), cx)),
        ));
    }

    let mut levels = div().flex().items_center().gap(px(6.));
    for level in [
        crate::app_state::LogLevelFilter::All,
        crate::app_state::LogLevelFilter::Info,
        crate::app_state::LogLevelFilter::Warn,
        crate::app_state::LogLevelFilter::Error,
    ] {
        let chosen = view.level == level;
        levels = levels.child(widgets::chip_tab(
            format!("diag-level-{}", level.label()),
            level.label(),
            chosen,
            cx.listener(move |this, _, _, cx| this.set_log_level(level, cx)),
        ));
    }

    let log_focus = app.focus == Focus::DiagSearch;
    let log_body: AnyElement = if let Some(error) = &view.error {
        widgets::error_note(error)
    } else if view.loading && view.lines.is_empty() {
        widgets::loading_strip("Reading the log tail…").into_any_element()
    } else if visible.is_empty() {
        widgets::empty_state(
            icons::INFO,
            "No log lines match",
            if view.lines.is_empty() {
                "Tail the log to load the newest lines."
            } else {
                "Loosen the level or text filter."
            },
            None,
        )
    } else {
        div()
            .id("diag-log-lines")
            .flex()
            .flex_col()
            .gap(px(1.))
            .max_h(px(360.))
            .overflow_y_scroll()
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::bg().opacity(0.55))
            .border_1()
            .border_color(theme::border_soft())
            .children(visible.iter().map(|line| {
                div()
                    .text_size(px(9.5))
                    .font_family(theme::font_mono())
                    .text_color(if line.contains(" ERROR ") {
                        theme::danger()
                    } else if line.contains(" WARN ") {
                        theme::warning()
                    } else {
                        theme::muted()
                    })
                    .child(line.to_string())
            }))
            .into_any_element()
    };

    let metrics = view.metrics.as_ref().map(|snapshot| {
        let speed = snapshot
            .gauge("launcher_download_speed_bytes_per_second", &[])
            .unwrap_or(0.0);
        let downloaded = snapshot
            .counter("launcher_download_bytes_total", &[])
            .unwrap_or(0.0);
        let hits = snapshot
            .counter("launcher_cache_hits_total", &[])
            .unwrap_or(0.0);
        let misses = snapshot
            .counter("launcher_cache_misses_total", &[])
            .unwrap_or(0.0);
        let ratio = if hits + misses > 0.0 {
            hits / (hits + misses)
        } else {
            0.0
        };
        let stored: f64 = snapshot
            .gauges
            .iter()
            .filter(|sample| sample.name == "launcher_storage_bytes")
            .map(|sample| sample.value)
            .sum();
        let dedupe = snapshot
            .counter("launcher_dedupe_saved_bytes_total", &[])
            .unwrap_or(0.0);
        let failures: f64 = snapshot
            .counters
            .iter()
            .filter(|sample| sample.name == "launcher_integrity_failures_total")
            .map(|sample| sample.value)
            .sum();

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(14.))
            .rounded(px(theme::R_LG))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(28.))
                    .child(widgets::stat(
                        format!("{}/s", format_bytes(speed as u64)),
                        "download speed",
                        theme::success(),
                    ))
                    .child(widgets::stat(
                        format!("{:.0}%", ratio * 100.0),
                        "cache hit ratio",
                        theme::sky(),
                    ))
                    .child(widgets::stat(
                        format_bytes(stored as u64),
                        "stored",
                        theme::text(),
                    ))
                    .child(widgets::stat(
                        format_bytes(dedupe as u64),
                        "dedupe saved",
                        theme::accent(),
                    ))
                    .child(widgets::stat(
                        format!("{failures:.0}"),
                        "integrity failures",
                        if failures > 0.0 {
                            theme::danger()
                        } else {
                            theme::muted()
                        },
                    ))
                    .child(widgets::stat(
                        format_bytes(downloaded as u64),
                        "downloaded",
                        theme::muted(),
                    )),
            )
            .child(div().flex().flex_col().gap(px(3.)).children(
                snapshot.gauges.iter().take(8).map(|sample| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(format!(
                            "{}{}",
                            sample.name,
                            sample
                                .labels
                                .iter()
                                .map(|(key, value)| format!(" {key}={value}"))
                                .collect::<String>()
                        ))
                        .child(format!("{:.2}", sample.value))
                }),
            ))
            .into_any_element()
    });

    widgets::page("diagnostics-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(2.))
                .child(sources)
                .child(div().flex_1())
                .child(widgets::ghost_button(
                    "diag-tail",
                    "Tail refresh",
                    Some(icons::SYNC),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.load_logs(cx)),
                ))
                .child(widgets::ghost_button(
                    "diag-bundle",
                    "Export bundle",
                    Some(icons::EXTERNAL),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.open_bundle(cx)),
                )),
        )
        .child(widgets::section(
            "LOG",
            Some(format!("{} line(s) visible", visible.len())),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .p(px(14.))
                .rounded(px(theme::R_LG))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(levels)
                        .child(div().flex_1())
                        .child(div().w(px(260.)).child(widgets::text_field(
                            "diag-search",
                            "Filter text",
                            &view.query,
                            "operation id, host, message",
                            log_focus,
                            log_focus && app.caret_on,
                            true,
                            false,
                            cx.listener(|this, _, _, cx| {
                                this.focus = Focus::DiagSearch;
                                cx.notify();
                            }),
                        ))),
                )
                .child(log_body)
                .when_some(view.bundle.clone(), |el, bundle| {
                    el.child(widgets::chip(bundle, theme::success(), theme::moss_wash()))
                }),
        )
        .child(widgets::section(
            "METRICS",
            Some("in-process registry snapshot".to_owned()),
        ))
        .child(metrics.unwrap_or_else(|| {
            widgets::empty_state(
                icons::INFO,
                "No metric snapshot",
                "The launcher has not started its metrics registry yet.",
                Some(widgets::ghost_button(
                    "diag-metrics",
                    "Refresh metrics",
                    Some(icons::SYNC),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.refresh_metrics(cx)),
                )),
            )
        }))
        .into_any_element()
}
