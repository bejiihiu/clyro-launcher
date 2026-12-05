//! settings: preferences that actually change launch, storage and maintenance.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{Focus, LauncherApp};
use crate::app_state::format_bytes;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let memory = app.settings.memory_mb;
    let java_major = app.state.default_java;
    let folder = app.data_folder().to_owned();

    widgets::page("settings-scroll")
        .child(widgets::section("GAME", None))
        .child(
            widgets::list_panel()
                .child(memory_row(memory, cx))
                .child(widgets::divider())
                .child(java_row(java_major, app.state.runtimes.len(), cx))
                .children(runtime_rows(app)),
        )
        .child(widgets::section("ACCOUNTS", None))
        .child(
            widgets::list_panel().child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .px(px(16.))
                    .py(px(14.))
                    .child(text_block(
                        "Microsoft client ID",
                        "Azure application for device-code sign-in. Mojang has to approve it (aka.ms/mce-reviewappid). Saved to launcher.json and applied on the next start.",
                    ))
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(px(10.))
                            .child(div().flex_1().child(widgets::text_field(
                                "settings-client-id",
                                "Application (client) ID",
                                &app.client_id_draft,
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
                                theme::accent(),
                                cx.listener(|this, _, window, cx| {
                                    this.save_client_id(window, cx)
                                }),
                            )),
                    )
                    .when(app.has_microsoft(), |el| {
                        el.child(widgets::chip(
                            "configured",
                            theme::success(),
                            theme::moss_wash(),
                        ))
                    })
                    .when(app.state.client_id_pending_restart, |el| {
                        el.child(widgets::chip(
                            "restart to apply",
                            theme::warning(),
                            theme::gold_wash(),
                        ))
                    }),
            ),
        )
        .child(widgets::section("LAUNCH", None))
        .child(
            widgets::list_panel()
                .child(
                    info_row(
                        "Offline mode",
                        "Offline mode keeps installed instances launchable and disables network commands.",
                        if app.state.offline {
                            "on"
                        } else {
                            "off"
                        },
                    )
                    .child(widgets::chip(
                        if app.state.offline { "offline" } else { "online" },
                        if app.state.offline {
                            theme::warning()
                        } else {
                            theme::success()
                        },
                        if app.state.offline {
                            theme::gold_wash()
                        } else {
                            theme::moss_wash()
                        },
                    )),
                )
                .child(widgets::divider())
                .child(info_row(
                    "Download queue",
                    "Configured concurrency and per-host request rate. Saving applies them to the running queue immediately.",
                    &app.state
                        .limits
                        .map(|limits| {
                            format!("{} global · {} per host", limits.global, limits.per_host)
                        })
                        .unwrap_or_else(|| "not reported yet".to_owned()),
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
        .child(widgets::section(
            "NETWORK",
            Some(
                "concurrency and rate apply live; proxy, timeouts and offline mode take effect on the next start"
                    .to_owned(),
            ),
        ))
        .child(widgets::list_panel().child(network_rows(app, cx)))
        .child(widgets::section("LIBRARY", None))
        .child(
            widgets::list_panel()
                .child(
                    info_row(
                        "Data folder",
                        "Database, storage roots, logs and the object store live here.",
                        &folder,
                    ),
                )
                .child(widgets::divider())
                .child(storage_row(app, cx))
                .child(widgets::divider())
                .child(gc_row(app, cx)),
        )
        .child(widgets::section("ABOUT", None))
        .child(
            widgets::list_panel()
                .child(kv_row("Application", "Clyro Launcher (CL)"))
                .child(widgets::divider())
                .child(kv_row("Version", env!("CARGO_PKG_VERSION")))
                .child(widgets::divider())
                .child(kv_row("UI toolkit", "gpui v1.30.2 · native Windows"))
                .child(widgets::divider())
                .child(kv_row("Facade", "launcher-api · real services"))
                .child(widgets::divider())
                .child(kv_row(
                    "Modpacks",
                    if app.modpacks_available() {
                        "desktop screens wired"
                    } else {
                        "facade ready · desktop screens pending"
                    },
                )),
        )
        .into_any_element()
}

fn network_rows(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    use crate::app::NetworkField;

    let proxy_focus = app.focus == Focus::Proxy;
    let mut panel = div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(14.))
                .px(px(16.))
                .py(px(12.))
                .child(text_block(
                    "Concurrency",
                    "Global and per-host transfers. Per-host cannot exceed the global limit.",
                ))
                .child(number_stepper(
                    "net-global-down",
                    "net-global-up",
                    app.network.global,
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Global, -1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Global, 1, cx)),
                ))
                .child(number_stepper(
                    "net-host-down",
                    "net-host-up",
                    app.network.per_host,
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::PerHost, -1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::PerHost, 1, cx)),
                )),
        )
        .child(widgets::divider())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(14.))
                .px(px(16.))
                .py(px(12.))
                .child(text_block(
                    "Timeouts",
                    "Connect and whole-request timeouts, milliseconds.",
                ))
                .child(number_stepper(
                    "net-connect-down",
                    "net-connect-up",
                    app.network.connect_timeout_ms as usize,
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Connect, -1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Connect, 1, cx)),
                ))
                .child(number_stepper(
                    "net-request-down",
                    "net-request-up",
                    app.network.request_timeout_ms as usize,
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Request, -1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Request, 1, cx)),
                ))
                .child(number_stepper(
                    "net-redirect-down",
                    "net-redirect-up",
                    app.network.max_redirects,
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Redirects, -1, cx)),
                    cx.listener(|this, _, _, cx| this.adjust_network(NetworkField::Redirects, 1, cx)),
                )),
        )
        .child(widgets::divider())
        .child(
            div()
                .flex()
                .items_end()
                .gap(px(10.))
                .px(px(16.))
                .py(px(12.))
                .child(div().flex_1().child(widgets::text_field(
                    "settings-proxy",
                    "Proxy URL",
                    &app.proxy_draft,
                    "http://127.0.0.1:8080 (empty uses the system proxy)",
                    proxy_focus,
                    proxy_focus && app.caret_on,
                    true,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::Proxy;
                        cx.notify();
                    }),
                )))
                .child(widgets::ghost_button(
                    "settings-save-network",
                    "Save network",
                    Some(icons::CHECK),
                    theme::accent(),
                    cx.listener(|this, _, _, cx| this.save_network(cx)),
                )),
        )
        .child(widgets::divider())
        .child(widgets::toggle_row(
            "settings-offline",
            "Offline mode",
            "Installed instances still launch. Network commands fail with a typed offline error. Applies on the next start.",
            app.network.offline,
            cx.listener(|this, _, _, cx| this.toggle_offline_setting(cx)),
        ))
        .child(widgets::divider())
        .child(widgets::toggle_row(
            "settings-confirm-maintenance",
            "Confirm maintenance actions",
            "Extra confirmation before relocation and repair. Delete and GC apply always ask.",
            app.confirm_maintenance,
            cx.listener(|this, _, _, cx| this.toggle_confirm_maintenance(cx)),
        ))
        .when(app.network_pending_restart, |el| {
            el.child(
                div()
                    .px(px(16.))
                    .pb(px(12.))
                    .child(widgets::chip(
                        "restart to apply",
                        theme::warning(),
                        theme::gold_wash(),
                    )),
            )
        });
    if let Some(error) = &app.network_error {
        panel = panel.child(
            div()
                .px(px(16.))
                .pb(px(12.))
                .child(widgets::error_note(error)),
        );
    }
    if let Some(error) = &app.config_error {
        panel = panel.child(
            div()
                .px(px(16.))
                .pb(px(12.))
                .child(widgets::error_note(error)),
        );
    }
    panel.into_any_element()
}

fn number_stepper(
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
        .p(px(2.))
        .rounded(px(theme::R_MD))
        .bg(theme::bg().opacity(0.5))
        .border_1()
        .border_color(theme::border_soft())
        .child(widgets::icon_button(
            down,
            icons::MINUS,
            12.,
            theme::subtle(),
            on_down,
        ))
        .child(
            div()
                .w(px(58.))
                .flex()
                .justify_center()
                .text_size(px(theme::TEXT_MICRO + 0.5))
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

fn text_block(title: &str, desc: &str) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .gap(px(3.))
        .child(
            div()
                .text_size(px(theme::TEXT_BODY))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::text())
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .child(desc.to_string()),
        )
        .into_any_element()
}

fn memory_row(memory: u32, cx: &mut Context<LauncherApp>) -> AnyElement {
    let label = if memory.is_multiple_of(1024) {
        format!("{} GB", memory / 1024)
    } else {
        format!("{memory} MB")
    };
    let down = memory.saturating_sub(1024);
    let up = memory + 1024;

    div()
        .flex()
        .items_center()
        .gap(px(14.))
        .px(px(16.))
        .py(px(13.))
        .child(text_block(
            "Default memory",
            "Heap for new instances. Each instance keeps its own heap in the inspector.",
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .p(px(2.))
                .rounded(px(theme::R_MD))
                .bg(theme::bg().opacity(0.5))
                .border_1()
                .border_color(theme::border_soft())
                .child(widgets::icon_button(
                    "mem-down",
                    icons::MINUS,
                    13.,
                    theme::subtle(),
                    cx.listener(move |this, _, _, cx| this.set_memory(down, cx)),
                ))
                .child(
                    div()
                        .w(px(62.))
                        .flex()
                        .justify_center()
                        .text_size(px(theme::TEXT_BODY))
                        .font_family(theme::font_mono())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::accent())
                        .child(label),
                )
                .child(widgets::icon_button(
                    "mem-up",
                    icons::PLUS,
                    13.,
                    theme::subtle(),
                    cx.listener(move |this, _, _, cx| this.set_memory(up, cx)),
                )),
        )
        .into_any_element()
}

fn runtime_rows(app: &LauncherApp) -> Vec<AnyElement> {
    if app.state.runtimes.is_empty() {
        return vec![
            widgets::divider().into_any_element(),
            info_row(
                "Java runtimes",
                "No runtime is registered yet. Discovery runs at startup.",
                "none",
            )
            .into_any_element(),
        ];
    }
    app.state
        .runtimes
        .iter()
        .take(8)
        .map(|runtime| {
            div()
                .child(widgets::divider())
                .child(info_row(
                    &format!("Java {}", runtime.major),
                    &format!("{} · {} {}", runtime.vendor, runtime.arch, runtime.os),
                    &format!("{} · {}", runtime.source, runtime.full_version),
                ))
                .into_any_element()
        })
        .collect()
}

fn java_row(major: u16, runtimes: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(14.))
        .px(px(16.))
        .py(px(13.))
        .child(text_block(
            "Default Java major",
            &format!(
                "Used when an instance does not pin a runtime. {runtimes} runtime{} registered.",
                if runtimes == 1 { "" } else { "s" }
            ),
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .p(px(2.))
                .rounded(px(theme::R_MD))
                .bg(theme::bg().opacity(0.5))
                .border_1()
                .border_color(theme::border_soft())
                .child(widgets::icon_button(
                    "java-down",
                    icons::MINUS,
                    13.,
                    theme::subtle(),
                    cx.listener(move |this, _, _, cx| this.adjust_java(-1, cx)),
                ))
                .child(
                    div()
                        .w(px(50.))
                        .flex()
                        .justify_center()
                        .text_size(px(theme::TEXT_BODY))
                        .font_family(theme::font_mono())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::accent())
                        .child(format!("{major}")),
                )
                .child(widgets::icon_button(
                    "java-up",
                    icons::PLUS,
                    13.,
                    theme::subtle(),
                    cx.listener(move |this, _, _, cx| this.adjust_java(1, cx)),
                )),
        )
        .into_any_element()
}

fn storage_row(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let _ = cx;
    if let Some(error) = &app.state.errors.storage {
        return info_row("Storage roots", error, "unavailable").into_any_element();
    }
    if app.state.storage.is_empty() {
        return info_row(
            "Storage roots",
            "No roots reported by the storage manager yet.",
            "—",
        )
        .into_any_element();
    }

    let total: u64 = app
        .state
        .storage
        .iter()
        .filter_map(|root| root.available_bytes)
        .sum();
    let disabled = app
        .state
        .storage
        .iter()
        .filter(|root| !root.enabled)
        .count();
    let summary = format!(
        "{} root{} · {} free{}",
        app.state.storage.len(),
        if app.state.storage.len() == 1 {
            ""
        } else {
            "s"
        },
        format_bytes(total),
        if disabled > 0 {
            format!(" · {disabled} disabled")
        } else {
            String::new()
        }
    );

    div()
        .flex()
        .flex_col()
        .gap(px(0.))
        .child(info_row(
            "Storage roots",
            "Read from the storage manager with live health probes.",
            &summary,
        ))
        .children(app.state.storage.iter().map(|root| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .px(px(16.))
                .py(px(8.))
                .border_t_1()
                .border_color(theme::border_soft())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(widgets::dot(
                            if root.exists && root.writable {
                                theme::success()
                            } else {
                                theme::danger()
                            },
                            5.,
                        ))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::muted())
                                .child(root.name.clone()),
                        )
                        .child(widgets::chip(
                            root.category.as_str(),
                            theme::subtle(),
                            theme::white_04(),
                        )),
                )
                .child(
                    div()
                        .max_w(px(320.))
                        .truncate()
                        .text_size(px(9.5))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(root.path.display().to_string()),
                )
        }))
        .into_any_element()
}

fn gc_row(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let detail = match &app.state.gc {
        Some(gc) => format!(
            "{} reclaimable · {} of {} objects eligible",
            format_bytes(gc.reclaimable_bytes),
            gc.candidates,
            gc.considered
        ),
        None => "Not run yet. The dry run never deletes anything.".to_owned(),
    };

    div()
        .flex()
        .items_center()
        .gap(px(14.))
        .px(px(16.))
        .py(px(13.))
        .child(text_block("Garbage collector", &detail))
        .child(widgets::small_action(
            "settings-gc-dry-run",
            "Dry run",
            Some(icons::SYNC),
            theme::accent(),
            cx.listener(|this, _, _, cx| this.run_gc_dry_run(cx)),
        ))
        .into_any_element()
}

fn info_row(title: &str, desc: &str, trailing: &str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(14.))
        .px(px(16.))
        .py(px(13.))
        .child(text_block(title, desc))
        .child(
            div()
                .max_w(px(300.))
                .truncate()
                .text_size(px(9.5))
                .font_family(theme::font_mono())
                .text_color(theme::subtle())
                .child(trailing.to_string()),
        )
}

fn kv_row(key: &str, value: &str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.))
        .px(px(16.))
        .h(px(44.))
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .child(key.to_string()),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .font_family(theme::font_mono())
                .text_color(theme::muted())
                .child(value.to_string()),
        )
        .into_any_element()
}
