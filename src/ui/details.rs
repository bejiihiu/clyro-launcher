//! right-hand inspector for the selected instance.

use gpui::{
    AnyElement, Context, FontWeight, div, linear_color_stop, linear_gradient, prelude::*, px, rgba,
};

use crate::app::{BusyKind, DetailsTab, LauncherApp};
use crate::app_state::Instance;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn details(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(inst) = app.selected_instance() else {
        return empty_panel(cx);
    };
    let detail = app
        .state
        .detail
        .as_ref()
        .filter(|detail| detail.id == inst.id);

    div()
        .flex_none()
        .w(px(theme::DETAILS_W))
        .h_full()
        .flex()
        .flex_col()
        .bg(theme::panel())
        .border_l_1()
        .border_color(theme::border_soft())
        .child(header(cx))
        .child(tabs(app, cx))
        .child(match app.details_tab {
            DetailsTab::Overview => div()
                .id("details-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .child(identity(inst, detail))
                .child(meta(inst, detail))
                .child(memory_controls(inst, detail, cx))
                .child(active_job(app, inst, cx))
                .child(installation(inst, detail))
                .into_any_element(),
            DetailsTab::Content => div()
                .id("content-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .child(super::instance_panels::content(app, cx))
                .into_any_element(),
            DetailsTab::Worlds => div()
                .id("worlds-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .child(super::instance_panels::worlds(app, cx))
                .into_any_element(),
        })
        .child(footer(app, inst, detail, cx))
        .into_any_element()
}

fn tabs(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .px(px(14.))
        .pb(px(10.))
        .flex()
        .items_center()
        .gap(px(4.))
        .children(
            [
                DetailsTab::Overview,
                DetailsTab::Content,
                DetailsTab::Worlds,
            ]
            .map(|tab| {
                widgets::chip_tab(
                    format!("details-tab-{}", tab.label()),
                    tab.label(),
                    app.details_tab == tab,
                    cx.listener(move |this, _, _, cx| this.set_details_tab(tab, cx)),
                )
            }),
        )
        .into_any_element()
}

fn header(cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .h(px(48.))
        .px(px(18.))
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(theme::border_soft())
        .child(widgets::section_label("Instance"))
        .child(widgets::icon_button(
            "close-details",
            icons::X,
            14.,
            theme::subtle(),
            cx.listener(|this, _, _, cx| {
                this.details_open = false;
                cx.notify();
            }),
        ))
        .into_any_element()
}

fn identity(inst: &Instance, detail: Option<&crate::app_state::InstanceDetail>) -> AnyElement {
    let voxel = icons::voxel_layers(inst.accent, inst.variant);
    let wash = rgba((inst.accent << 8) | 0x22);
    let soft = rgba((inst.accent << 8) | 0x08);
    let memory = detail
        .map(|detail| format!("{} MB heap", detail.memory_max))
        .unwrap_or_else(|| "— heap".to_owned());

    div()
        .px(px(18.))
        .pt(px(16.))
        .pb(px(12.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(13.))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(56.))
                        .rounded(px(theme::R_LG))
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(wash, 0.),
                            linear_color_stop(soft, 1.),
                        ))
                        .border_1()
                        .border_color(theme::border())
                        .child(widgets::voxel_icon(&voxel, 46.)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w(px(0.))
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_TITLE))
                                .line_height(px(20.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .truncate()
                                .child(inst.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO + 0.5))
                                .font_family(theme::font_mono())
                                .text_color(theme::muted())
                                .truncate()
                                .child(inst.loader_line()),
                        )
                        .child(
                            div()
                                .mt(px(3.))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(widgets::chip(
                                    format!("gen {}", inst.generation),
                                    theme::muted(),
                                    theme::white_04(),
                                ))
                                .child(widgets::chip(memory, theme::muted(), theme::white_04())),
                        ),
                ),
        )
        .child(state_box(inst))
        .into_any_element()
}

fn state_box(inst: &Instance) -> AnyElement {
    let (color, wash, icon, hint) = if inst.is_running() {
        (
            theme::accent(),
            theme::moss_wash(),
            icons::PLAY,
            "The game process is running",
        )
    } else {
        use crate::app_state::InstanceHealth;
        match inst.health {
            InstanceHealth::Ready => (
                theme::success(),
                theme::moss_wash(),
                icons::CHECK,
                "Installed files match the plan",
            ),
            InstanceHealth::Working => (
                theme::warning(),
                theme::gold_wash(),
                icons::CLOCK,
                "The installation engine is working",
            ),
            InstanceHealth::Incomplete => (
                theme::sky(),
                theme::sky_wash(),
                icons::WARNING,
                "Resume the installation to finish it",
            ),
            InstanceHealth::Failed => (
                theme::danger(),
                theme::danger_wash(),
                icons::WARNING,
                "Read the toast for the typed reason",
            ),
            InstanceHealth::New => (
                theme::subtle(),
                theme::white_08(),
                icons::DOWNLOAD,
                "Install the game before launching",
            ),
            InstanceHealth::Locked => (
                theme::sky(),
                theme::sky_wash(),
                icons::CLOCK,
                "Another operation owns the instance",
            ),
        }
    };

    div()
        .flex()
        .items_center()
        .gap(px(9.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(theme::R_MD))
        .bg(wash)
        .border_1()
        .border_color(color.opacity(0.24))
        .child(widgets::icon_svg(icon, 14., color))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color)
                        .child(inst.health.label()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::muted())
                        .child(hint),
                ),
        )
        .into_any_element()
}

fn meta(inst: &Instance, detail: Option<&crate::app_state::InstanceDetail>) -> AnyElement {
    let memory = detail
        .map(|detail| format!("{}–{} MB", detail.memory_min, detail.memory_max))
        .unwrap_or_else(|| "—".to_owned());
    let game_directory = detail
        .map(|detail| detail.game_directory.clone())
        .unwrap_or_else(|| "game".to_owned());
    let minecraft = detail
        .map(|detail| detail.game_version.clone())
        .unwrap_or_else(|| inst.mc_version.clone());
    let channel = detail
        .map(|detail| detail.game_channel.clone())
        .unwrap_or_else(|| "release".to_owned());
    let loader = detail
        .map(|detail| match &detail.loader_version {
            Some(version) => format!("{} {}", detail.loader.label(), version),
            None => detail.loader.label().to_owned(),
        })
        .unwrap_or_else(|| inst.loader.label().to_owned());
    let runtime = detail
        .map(|detail| format!("{} · Java {}", detail.runtime_strategy, detail.java_major))
        .unwrap_or_else(|| "—".to_owned());

    div()
        .px(px(18.))
        .pb(px(14.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_col()
                .rounded(px(theme::R_MD))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .px(px(12.))
                .child(kv("Minecraft", minecraft, false))
                .child(kv("Channel", channel, false))
                .child(kv("Loader", loader, false))
                .child(kv("Runtime", runtime, true))
                .child(kv("Memory", memory, true))
                .child(kv("Game directory", game_directory, true)),
        )
        .into_any_element()
}

fn kv(label: &str, value: String, mono: bool) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .h(px(34.))
        .border_b_1()
        .border_color(theme::border_soft())
        .child(
            div()
                .flex_none()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::muted())
                .text_align(gpui::TextAlign::Right)
                .truncate()
                .when(mono, |el| el.font_family(theme::font_mono()))
                .child(value),
        )
        .into_any_element()
}

fn memory_controls(
    inst: &Instance,
    detail: Option<&crate::app_state::InstanceDetail>,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let Some(detail) = detail else {
        return div().into_any_element();
    };
    let id = inst.id.clone();
    let min = detail.memory_min;
    let max = detail.memory_max;
    let override_note = if detail.memory_override {
        "saved in instance settings"
    } else {
        "from the instance manifest"
    };

    div()
        .px(px(18.))
        .pb(px(12.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(widgets::section_label("Memory"))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(34.))
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("min"),
                )
                .child(memory_stepper(
                    "mem-min-down",
                    "mem-min-up",
                    min,
                    {
                        let id = id.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.adjust_instance_memory(&id, -512, 0, cx)
                        })
                    },
                    {
                        let id = id.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.adjust_instance_memory(&id, 512, 0, cx)
                        })
                    },
                ))
                .child(div().flex_1())
                .child(
                    div()
                        .w(px(34.))
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child("max"),
                )
                .child(memory_stepper(
                    "mem-max-down",
                    "mem-max-up",
                    max,
                    {
                        let id = id.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.adjust_instance_memory(&id, 0, -1024, cx)
                        })
                    },
                    {
                        let id = id.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.adjust_instance_memory(&id, 0, 1024, cx)
                        })
                    },
                )),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(format!(
                    "{override_note}; launches use this heap unless overridden"
                )),
        )
        .into_any_element()
}

fn memory_stepper(
    down: &'static str,
    up: &'static str,
    value: u32,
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
            11.,
            theme::subtle(),
            on_down,
        ))
        .child(
            div()
                .w(px(66.))
                .flex()
                .justify_center()
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .font_family(theme::font_mono())
                .text_color(theme::accent())
                .child(format!("{value} MB")),
        )
        .child(widgets::icon_button(
            up,
            icons::PLUS,
            11.,
            theme::subtle(),
            on_up,
        ))
        .into_any_element()
}

fn active_job(app: &LauncherApp, inst: &Instance, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(job) = app
        .state
        .installation_job
        .as_ref()
        .filter(|job| job.instance == inst.id)
    else {
        return div().into_any_element();
    };
    let repair = job.kind == crate::app_state::InstallationJobKind::Repair;
    let fraction = job.fraction();
    let detail = if job.detail.is_empty() {
        job.phase.clone()
    } else {
        format!("{} · {}", job.phase, job.detail)
    };

    div()
        .px(px(18.))
        .pb(px(14.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(widgets::section_label(job.kind.label()))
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
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::muted())
                        .child(detail),
                )
                .when_some(fraction, |el, fraction| {
                    el.child(
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .font_family(theme::font_mono())
                            .text_color(theme::subtle())
                            .child(format!("{}%", (fraction * 100.).round() as u32)),
                    )
                }),
        )
        .child(widgets::progress(
            fraction.unwrap_or(0.0),
            if job.failed {
                theme::danger()
            } else if !job.running {
                theme::success()
            } else {
                theme::accent()
            },
        ))
        .when(job.running, |el| {
            el.child(widgets::small_action(
                "job-cancel",
                "Cancel",
                Some(icons::X),
                theme::warning(),
                cx.listener(move |this, _, _, cx| {
                    if repair {
                        this.cancel_repair(cx);
                    } else {
                        this.cancel_installation(cx);
                    }
                }),
            ))
        })
        .when_some(job.error.clone(), |el, error| {
            el.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::danger())
                    .child(error),
            )
        })
        .into_any_element()
}

fn installation(inst: &Instance, detail: Option<&crate::app_state::InstanceDetail>) -> AnyElement {
    let rows: Vec<(&'static str, String)> = vec![
        (
            "State",
            detail
                .map(|detail| detail.state.clone())
                .unwrap_or_else(|| inst.health.short().to_owned()),
        ),
        (
            "Generation",
            format!(
                "{}",
                detail
                    .map(|detail| detail.generation)
                    .unwrap_or(inst.generation)
            ),
        ),
        (
            "Created",
            detail
                .map(|detail| detail.created.clone())
                .unwrap_or_else(|| "—".to_owned()),
        ),
        (
            "Last change",
            detail
                .map(|detail| detail.updated.clone())
                .unwrap_or_else(|| inst.updated.clone()),
        ),
        (
            "Last played",
            if inst.last_played == "never" {
                "never".to_owned()
            } else {
                inst.last_played.clone()
            },
        ),
    ];

    div()
        .px(px(18.))
        .pb(px(16.))
        .flex()
        .flex_col()
        .gap(px(9.))
        .child(widgets::section_label("Installation"))
        .child(
            div().flex().flex_col().children(
                rows.into_iter()
                    .enumerate()
                    .map(|(ix, (label, value))| {
                        let last = ix + 1 == 5;
                        div()
                            .relative()
                            .flex()
                            .gap(px(9.))
                            .pb(if last { px(0.) } else { px(9.) })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .w(px(7.))
                                    .child(
                                        div()
                                            .size(px(6.))
                                            .rounded_full()
                                            .bg(if ix == 0 {
                                                theme::accent()
                                            } else {
                                                theme::border()
                                            })
                                            .flex_none(),
                                    )
                                    .when(!last, |el| {
                                        el.child(
                                            div()
                                                .w(px(1.))
                                                .flex_1()
                                                .bg(theme::border_soft())
                                                .mt(px(3.)),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .text_size(px(theme::TEXT_SMALL))
                                            .text_color(theme::muted())
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .font_family(theme::font_mono())
                                            .text_color(theme::subtle())
                                            .truncate()
                                            .child(value),
                                    ),
                            )
                    })
                    .collect::<Vec<_>>(),
            ),
        )
        .into_any_element()
}

/// one footer action: label, icon, colour and what it does.
type ActionHandler = Box<dyn Fn(&mut LauncherApp, &mut gpui::Window, &mut Context<LauncherApp>)>;

fn footer(
    app: &LauncherApp,
    inst: &Instance,
    detail: Option<&crate::app_state::InstanceDetail>,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let id = inst.id.clone();
    let running = inst.is_running();
    let launch_busy = app.is_busy(&inst.id, BusyKind::Launch);
    let stop_busy = app.is_busy(&inst.id, BusyKind::Stop);
    let install_busy = app.is_busy(&inst.id, BusyKind::Install);
    let job_running = app
        .state
        .installation_job
        .as_ref()
        .is_some_and(|job| job.instance == inst.id && job.running);
    let resumable = detail
        .and_then(|detail| detail.installation.as_ref())
        .filter(|installation| installation.is_resumable())
        .map(|installation| installation.id.clone());
    let ready = inst.health == crate::app_state::InstanceHealth::Ready;

    let primary = {
        let id = id.clone();
        let label = if running {
            if stop_busy { "Stopping…" } else { "Stop" }
        } else if launch_busy {
            "Starting…"
        } else {
            "Launch"
        };
        div()
            .id("btn-launch")
            .flex()
            .items_center()
            .justify_center()
            .gap(px(7.))
            .h(px(36.))
            .w_full()
            .rounded(px(theme::R_MD))
            .bg(if running {
                theme::danger()
            } else {
                theme::accent()
            })
            .text_color(theme::bg())
            .text_size(px(theme::TEXT_BODY + 0.5))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .when(launch_busy || stop_busy, |el| el.opacity(0.66))
            .hover(|s| s.bg(theme::moss_bright()))
            .active(|s| s.bg(theme::moss_pressed()))
            .child(widgets::icon_svg(
                if launch_busy || stop_busy {
                    icons::CLOCK
                } else if running {
                    icons::PAUSE
                } else {
                    icons::PLAY
                },
                15.,
                theme::bg(),
            ))
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| this.launch(id.clone(), window, cx)))
    };

    let action = |id: &'static str,
                  label: &'static str,
                  data: &'static [u8],
                  color: gpui::Rgba,
                  handler: ActionHandler| {
        let mut el = div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.))
            .h(px(30.))
            .w_full()
            .rounded(px(theme::R_SM))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .text_size(px(theme::TEXT_SMALL))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::muted())
            .cursor_pointer()
            .hover(|s| {
                s.bg(theme::surface_hover())
                    .border_color(theme::white_12())
                    .text_color(theme::text())
            })
            .active(|s| s.bg(theme::surface_active()))
            .child(widgets::icon_svg(data, 13., color))
            .child(label);

        // a bit of type erasure so the closure signature stays readable
        el = el.on_click(cx.listener(move |this, _, window, cx| handler(this, window, cx)));
        el
    };

    div()
        .flex_none()
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .border_t_1()
        .border_color(theme::border_soft())
        .when(launch_busy || stop_busy || install_busy, |el| {
            el.child(widgets::loading_strip(if launch_busy {
                "Starting the game"
            } else if stop_busy {
                "Stopping the game"
            } else {
                "Installing files"
            }))
        })
        .child(primary)
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(8.))
                .child(action(
                    "btn-edit",
                    "Edit",
                    icons::EDIT,
                    theme::subtle(),
                    Box::new({
                        let id = id.clone();
                        move |this, _, cx| this.open_edit(id.clone(), cx)
                    }),
                ))
                .child(action(
                    "btn-folder",
                    "Instance",
                    icons::FOLDER,
                    theme::subtle(),
                    Box::new({
                        let id = id.clone();
                        move |this, window, cx| this.open_folder(id.clone(), window, cx)
                    }),
                ))
                .child(action(
                    "btn-game",
                    "Game",
                    icons::FOLDER,
                    theme::subtle(),
                    Box::new({
                        let id = id.clone();
                        move |this, window, cx| this.open_game_folder(id.clone(), window, cx)
                    }),
                ))
                .child(action(
                    "btn-logs",
                    "Logs",
                    icons::EXTERNAL,
                    theme::subtle(),
                    Box::new({
                        let logs_id = id.clone();
                        move |this, window, cx| this.open_logs(logs_id.clone(), window, cx)
                    }),
                )),
        )
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(8.))
                .when_some(resumable.filter(|_| !job_running), |el, attempt| {
                    let instance = id.clone();
                    el.child(action(
                        "btn-resume",
                        "Resume",
                        icons::PLAY,
                        theme::warning(),
                        Box::new(move |this, _, cx| {
                            this.resume_installation(instance.clone(), attempt.clone(), cx)
                        }),
                    ))
                })
                .when(ready && !job_running, |el| {
                    let instance = id.clone();
                    el.child(action(
                        "btn-update",
                        "Update",
                        icons::SYNC,
                        theme::accent(),
                        Box::new(move |this, _, cx| {
                            this.request_update_installation(instance.clone(), cx)
                        }),
                    ))
                })
                .when(!job_running, |el| {
                    let instance = id.clone();
                    el.child(action(
                        "btn-repair-install",
                        "Repair",
                        icons::CHECK,
                        theme::subtle(),
                        Box::new(move |this, _, cx| {
                            this.repair_installation(instance.clone(), cx)
                        }),
                    ))
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .id("btn-rollback-disabled")
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(28.))
                        .w_full()
                        .rounded(px(theme::R_SM))
                        .bg(theme::surface())
                        .border_1()
                        .border_color(theme::border_soft())
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::subtle())
                        .opacity(0.55)
                        .child("Rollback unavailable"),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(
                            "Previous-generation rollback is not exposed by the launcher API yet, so the action stays disabled.",
                        ),
                ),
        )
        .into_any_element()
}

fn empty_panel(cx: &mut Context<LauncherApp>) -> AnyElement {
    div()
        .flex_none()
        .w(px(theme::DETAILS_W))
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(10.))
        .px(px(24.))
        .bg(theme::panel())
        .border_l_1()
        .border_color(theme::border_soft())
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(48.))
                .rounded_full()
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .child(widgets::icon_svg(icons::CUBE, 22., theme::subtle())),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_BODY))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::text())
                .child("Select an instance"),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::subtle())
                .text_align(gpui::TextAlign::Center)
                .child("Pick a card to inspect its version, loader and installation state."),
        )
        .child(widgets::ghost_button(
            "open-details",
            "Back to grid",
            None,
            theme::subtle(),
            cx.listener(|this, _, _, cx| {
                this.details_open = false;
                cx.notify();
            }),
        ))
        .into_any_element()
}
