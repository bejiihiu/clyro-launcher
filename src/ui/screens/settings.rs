//! settings: preferences that actually change launch and sync behaviour.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{Focus, LauncherApp};
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let memory = app.settings.memory_mb;
    let java = app.settings.java_path.clone();
    let folder = app.data_folder().display().to_string();

    widgets::page("settings-scroll")
        .child(widgets::section("GAME", None))
        .child(
            widgets::list_panel()
                .child(memory_row(memory, cx))
                .child(widgets::divider())
                .child(java_row(&java, cx)),
        )
        .child(widgets::section("ACCOUNTS", None))
        .child(
            widgets::list_panel().child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .px(px(14.))
                    .py(px(12.))
                    .child(text_block(
                        "Microsoft client ID",
                        "Azure application for device-code sign-in. Mojang has to approve it (aka.ms/mce-reviewappid).",
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().child(widgets::text_field(
                                "settings-client-id",
                                "Application (client) ID",
                                &app.settings.microsoft_client_id,
                                "00000000-0000-0000-0000-000000000000",
                                app.focus == Focus::ClientId,
                                app.focus == Focus::ClientId && app.caret_on,
                                true,
                                false,
                                cx.listener(|this, _, _, cx| {
                                    this.focus = Focus::ClientId;
                                    cx.notify();
                                }),
                            )))
                            .child(widgets::small_action(
                                "settings-save-client-id",
                                "Save",
                                Some(icons::CHECK),
                                theme::moss(),
                                cx.listener(|this, _, window, cx| {
                                    this.save_client_id(window, cx)
                                }),
                            )),
                    )
                    .when(app.has_microsoft(), |el| {
                        el.child(widgets::chip(
                            "configured",
                            theme::moss(),
                            theme::moss_wash(),
                        ))
                    }),
            ),
        )
        .child(widgets::section("LAUNCH", None))        .child(
            widgets::list_panel()
                .child(widgets::toggle_row(
                    "set-sync-before-launch",
                    "Sync before launch",
                    "Pull the repository and rebuild when an instance is behind.",
                    app.settings.sync_before_launch,
                    cx.listener(|this, _, _, cx| this.toggle_sync_before_launch(cx)),
                ))
                .child(widgets::divider())
                .child(widgets::toggle_row(
                    "set-compact-cards",
                    "Compact instance cards",
                    "Shorter cards fit one more row in the grid.",
                    app.settings.compact_cards,
                    cx.listener(|this, _, _, cx| this.toggle_compact_cards(cx)),
                )),
        )
        .child(widgets::section("LIBRARY", None))
        .child(
            widgets::list_panel()
                .child(
                    info_row(
                        "Data folder",
                        "Instances, downloads and the local object store live here.",
                        &folder,
                    )
                    .child(widgets::small_action(
                        "settings-open-folder",
                        "Open",
                        Some(icons::FOLDER),
                        theme::text_dim(),
                        cx.listener(|this, _, window, cx| this.open_data_folder(window, cx)),
                    )),
                )
                .child(widgets::divider())
                .child(
                    info_row(
                        "Reset library",
                        "Restore the sample instances, transfers and profiles.",
                        "cannot be undone",
                    )
                    .child(widgets::small_action(
                        "settings-reset",
                        "Reset",
                        Some(icons::TRASH),
                        theme::danger(),
                        cx.listener(|this, _, window, cx| this.reset_library(window, cx)),
                    )),
                ),
        )
        .child(widgets::section("ABOUT", None))
        .child(
            widgets::list_panel()
                .child(kv_row("Application", "Clyro Launcher (CL)"))
                .child(widgets::divider())
                .child(kv_row("Version", "0.1.0"))
                .child(widgets::divider())
                .child(kv_row("UI toolkit", "gpui v1.30.2 · native Windows"))
                .child(widgets::divider())
                .child(kv_row("Service layer", "MockService — git and process calls are mocked")),
        )
        .into_any_element()
}

fn text_block(title: &str, desc: &str) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .gap(px(2.))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::text())
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme::text_faint())
                .child(desc.to_string()),
        )
        .into_any_element()
}

fn memory_row(memory: u32, cx: &mut Context<LauncherApp>) -> AnyElement {
    let label = if memory % 1024 == 0 {
        format!("{} GB", memory / 1024)
    } else {
        format!("{memory} MB")
    };
    let down = memory.saturating_sub(1024);
    let up = memory + 1024;

    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(14.))
        .py(px(11.))
        .child(text_block(
            "Memory",
            "Heap passed to the JVM on the next launch.",
        ))
        .child(widgets::icon_button(
            "mem-down",
            icons::MINUS,
            13.,
            theme::text_faint(),
            cx.listener(move |this, _, _, cx| this.set_memory(down, cx)),
        ))
        .child(
            div()
                .w(px(56.))
                .flex()
                .justify_center()
                .text_size(px(12.))
                .font_family(theme::font_mono())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::moss())
                .child(label),
        )
        .child(widgets::icon_button(
            "mem-up",
            icons::PLUS,
            13.,
            theme::text_faint(),
            cx.listener(move |this, _, _, cx| this.set_memory(up, cx)),
        ))
        .into_any_element()
}

fn java_row(java: &str, cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(14.))
        .py(px(11.))
        .child(text_block(
            "Java runtime",
            "The JDK 21 build Clyro uses for every instance.",
        ))
        .child(
            div()
                .w(px(320.))
                .truncate()
                .text_size(px(9.5))
                .font_family(theme::font_mono())
                .text_color(theme::text_faint())
                .child(java.to_string()),
        )
        .child(widgets::small_action(
            "java-reset",
            "Use default",
            None,
            theme::text_faint(),
            cx.listener(|this, _, _, cx| {
                this.settings.java_path =
                    "C:\\Program Files\\Eclipse Adoptium\\jdk-21\\bin\\javaw.exe".into();
                cx.notify();
            }),
        ))
        .into_any_element()
}

fn info_row(title: &str, desc: &str, trailing: &str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(14.))
        .py(px(11.))
        .child(text_block(title, desc))
        .child(
            div()
                .max_w(px(300.))
                .truncate()
                .text_size(px(9.5))
                .font_family(theme::font_mono())
                .text_color(theme::text_faint())
                .child(trailing.to_string()),
        )
}

fn kv_row(key: &str, value: &str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.))
        .px(px(14.))
        .h(px(42.))
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme::text_faint())
                .child(key.to_string()),
        )
        .child(
            div()
                .text_size(px(11.))
                .font_family(theme::font_mono())
                .text_color(theme::text_dim())
                .child(value.to_string()),
        )
        .into_any_element()
}
