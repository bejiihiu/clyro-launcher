//! storage: roots, health, relocation wizard and the garbage collector.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::{AuxField, Focus, LauncherApp};
use crate::app_state::format_bytes;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let roots = &app.state.storage;
    let total_free: u64 = roots.iter().filter_map(|root| root.available_bytes).sum();
    let unhealthy = roots
        .iter()
        .filter(|root| !root.exists || !root.writable)
        .count();

    let body: AnyElement = if let Some(error) = &app.state.errors.storage {
        widgets::empty_state(
            icons::WARNING,
            "Storage roots are unavailable",
            error,
            Some(widgets::ghost_button(
                "storage-retry",
                "Try again",
                Some(icons::SYNC),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.set_nav(crate::app::Nav::Storage, cx)),
            )),
        )
    } else if roots.is_empty() {
        widgets::empty_state(
            icons::LAYERS,
            "No storage roots configured",
            "The storage manager reports no roots. Add one to place objects on another disk.",
            Some(widgets::primary_button(
                "storage-add-empty",
                "Add root",
                Some(icons::PLUS),
                false,
                cx.listener(|this, _, _, cx| this.open_add_root(cx)),
            )),
        )
    } else {
        widgets::list_panel()
            .child(head())
            .children(
                roots
                    .iter()
                    .enumerate()
                    .map(|(index, root)| root_row(app, index, root, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    };

    widgets::page("storage-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(32.))
                .px(px(2.))
                .child(widgets::stat(
                    roots.len().to_string(),
                    "roots",
                    theme::text(),
                ))
                .child(widgets::stat(
                    format_bytes(total_free),
                    "free space",
                    theme::success(),
                ))
                .child(widgets::stat(
                    unhealthy.to_string(),
                    "unhealthy",
                    if unhealthy > 0 {
                        theme::danger()
                    } else {
                        theme::muted()
                    },
                ))
                .child(div().flex_1())
                .child(widgets::primary_button(
                    "storage-add",
                    "Add root",
                    Some(icons::PLUS),
                    false,
                    cx.listener(|this, _, _, cx| this.open_add_root(cx)),
                )),
        )
        .children(crate::ui::screens::maintenance_strip(app))
        .child(widgets::section(
            "STORAGE ROOTS",
            Some("lower priority wins".to_owned()),
        ))
        .child(body)
        .child(widgets::section(
            "RELOCATION",
            Some("copy, verify, switch, clean up".to_owned()),
        ))
        .child(relocation(app, cx))
        .child(widgets::section(
            "GARBAGE COLLECTION",
            Some("dry run first; apply only removes unreferenced objects".to_owned()),
        ))
        .child(gc(app, cx))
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
        .child(div().w(px(16.)).flex_none())
        .child(div().flex_1().child("ROOT"))
        .child(div().w(px(88.)).child("CATEGORY"))
        .child(div().w(px(70.)).child("PRIORITY"))
        .child(div().w(px(90.)).child("FREE"))
        .child(div().w(px(80.)).child("HEALTH"))
        .child(div().w(px(150.)).child("ACTIONS"))
        .into_any_element()
}

fn root_row(
    _app: &LauncherApp,
    index: usize,
    root: &launcher_api::StorageRootInfo,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let enable_id = root.id.clone();
    let enabled = root.enabled;
    let remove_id = root.id.clone();
    let remove_name = root.name.clone();
    let remove_path = root.path.display().to_string();
    let healthy = root.exists && root.writable;

    widgets::row(index)
        .id(format!("root-{}", root.id))
        .h(px(60.))
        .child(div().w(px(16.)).flex().justify_center().child(widgets::dot(
            if healthy {
                theme::success()
            } else {
                theme::danger()
            },
            6.,
        )))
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
                                .child(root.name.clone()),
                        )
                        .when(!root.enabled, |el| {
                            el.child(widgets::chip("disabled", theme::muted(), theme::white_04()))
                        }),
                )
                .child(
                    div()
                        .max_w(px(560.))
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(root.path.display().to_string()),
                )
                .when_some(root.error.clone(), |el, error| {
                    el.child(
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .text_color(theme::danger())
                            .child(error),
                    )
                }),
        )
        .child(div().w(px(88.)).child(widgets::chip(
            root.category.as_str(),
            theme::subtle(),
            theme::white_04(),
        )))
        .child(
            div()
                .w(px(70.))
                .text_size(px(theme::TEXT_MICRO))
                .font_family(theme::font_mono())
                .text_color(theme::muted())
                .child(root.priority.to_string()),
        )
        .child(
            div()
                .w(px(90.))
                .text_size(px(theme::TEXT_MICRO))
                .font_family(theme::font_mono())
                .text_color(theme::muted())
                .child(
                    root.available_bytes
                        .map(format_bytes)
                        .unwrap_or_else(|| "unknown".to_owned()),
                ),
        )
        .child(
            div()
                .w(px(80.))
                .text_size(px(theme::TEXT_MICRO))
                .text_color(if healthy {
                    theme::muted()
                } else {
                    theme::danger()
                })
                .child(if healthy {
                    "ok".to_owned()
                } else {
                    "check".to_owned()
                }),
        )
        .child(
            div()
                .w(px(150.))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .child(widgets::small_action(
                    format!("root-toggle-{}", root.id),
                    if enabled { "Disable" } else { "Enable" },
                    Some(icons::CHECK),
                    if enabled {
                        theme::warning()
                    } else {
                        theme::accent()
                    },
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_root(enable_id.clone(), !enabled, cx)
                    }),
                ))
                .child(widgets::icon_button(
                    format!("root-remove-{}", remove_id),
                    icons::TRASH,
                    13.,
                    theme::danger(),
                    cx.listener(move |this, _, _, cx| {
                        this.request_remove_root(
                            remove_id.clone(),
                            remove_name.clone(),
                            remove_path.clone(),
                            cx,
                        )
                    }),
                )),
        )
        .into_any_element()
}

fn relocation(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    if app.state.storage.is_empty() {
        return widgets::empty_state(
            icons::FOLDER,
            "Relocation needs a root",
            "Add at least one configured root before moving a category to another disk.",
            None,
        );
    }
    let form = &app.aux_form;
    let selected = form.relocate_source.clone();
    let mut sources = div().flex().items_center().gap(px(6.)).flex_wrap();
    for root in &app.state.storage {
        let id = root.id.clone();
        let chosen = selected.as_deref() == Some(root.id.as_str());
        sources = sources.child(widgets::chip_tab(
            format!("reloc-source-{}", root.id),
            format!("{} · {}", root.name, root.category.as_str()),
            chosen,
            cx.listener(move |this, _, _, cx| this.set_relocate_source(id.clone(), cx)),
        ));
    }

    let focused_id = app.focus == Focus::Aux(AuxField::RelocateTargetId);
    let focused_path = app.focus == Focus::Aux(AuxField::RelocatePath);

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
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::muted())
                .child("Pick the source root, then a new root id and an empty absolute path. The estimate never moves anything. Cancellation is honoured only before the atomic copy starts."),
        )
        .child(sources)
        .child(
            div()
                .flex()
                .items_end()
                .gap(px(10.))
                .child(div().flex_1().child(widgets::text_field(
                    "reloc-target-id",
                    "New root id",
                    &form.relocate_target_id,
                    "objects-moved",
                    focused_id,
                    focused_id && app.caret_on,
                    true,
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::Aux(AuxField::RelocateTargetId);
                        cx.notify();
                    }),
                )))
                .child(div().flex_1().child(widgets::text_field(
                    "reloc-path",
                    "New absolute path",
                    &form.relocate_path,
                    "E:\\clyro\\objects",
                    focused_path,
                    focused_path && app.caret_on,
                    true,
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::Aux(AuxField::RelocatePath);
                        cx.notify();
                    }),
                )))
                .child(widgets::ghost_button(
                    "reloc-estimate",
                    "Estimate",
                    Some(icons::SEARCH),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.relocate_estimate(cx)),
                )),
        )
        .when_some(form.error.clone(), |el, error| el.child(widgets::error_note(&error)))
        .when_some(app.relocate_plan.clone(), |el, plan| {
            let ready = plan.is_ready();
            el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(theme::R_MD))
                    .bg(theme::bg().opacity(0.4))
                    .border_1()
                    .border_color(if ready {
                        theme::accent().opacity(0.25)
                    } else {
                        theme::danger().opacity(0.3)
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_SMALL))
                                    .text_color(theme::text())
                                    .child(format!(
                                        "{} files · {} · category {}",
                                        plan.files,
                                        format_bytes(plan.bytes),
                                        plan.category.as_str()
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::TEXT_MICRO))
                                    .font_family(theme::font_mono())
                                    .text_color(if ready { theme::success() } else { theme::danger() })
                                    .child(if ready {
                                        format!(
                                            "target free {}",
                                            plan.available_bytes
                                                .map(format_bytes)
                                                .unwrap_or_else(|| "unknown".to_owned())
                                        )
                                    } else {
                                        "blocked".to_owned()
                                    }),
                            ),
                    )
                    .children(plan.blockers.iter().map(|blocker| {
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .text_color(theme::danger())
                            .child(format!("• {blocker}"))
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.))
                            .when(app.relocate_cancel.is_some(), |el| {
                                el.child(widgets::small_action(
                                    "reloc-cancel",
                                    "Cancel",
                                    Some(icons::X),
                                    theme::warning(),
                                    cx.listener(|this, _, _, cx| this.cancel_relocation(cx)),
                                ))
                            })
                            .child(widgets::primary_button(
                                "reloc-apply",
                                "Apply move",
                                Some(icons::SYNC),
                                !ready,
                                cx.listener(|this, _, _, cx| this.request_relocate_apply(cx)),
                            )),
                    ),
            )
        })
        .into_any_element()
}

fn gc(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let view = &app.state.gc_view;
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(14.))
        .rounded(px(theme::R_LG))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border());

    panel = panel.child(
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .text_size(px(theme::TEXT_SMALL))
                    .text_color(theme::muted())
                    .child(
                        "The dry run lists candidates and reasons. Apply deletes only objects with no references; the object store keeps every live library and asset.",
                    ),
            )
            .child(widgets::ghost_button(
                "gc-plan",
                "Dry run",
                Some(icons::SEARCH),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.gc_plan_full(cx)),
            ))
            .child(widgets::primary_button(
                "gc-apply",
                "Apply plan",
                Some(icons::TRASH),
                view.plan.is_none(),
                cx.listener(|this, _, _, cx| this.request_gc_apply(cx)),
            ))
            .when(app.gc_cancel.is_some(), |el| {
                el.child(widgets::small_action(
                    "gc-cancel",
                    "Cancel",
                    Some(icons::X),
                    theme::warning(),
                    cx.listener(|this, _, _, cx| this.cancel_gc(cx)),
                ))
            }),
    );

    if let Some(error) = &view.error {
        panel = panel.child(widgets::error_note(error));
    }

    if let Some(plan) = &view.plan {
        panel = panel
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(18.))
                    .child(widgets::stat(
                        format_bytes(plan.reclaimable_bytes),
                        "reclaimable",
                        theme::success(),
                    ))
                    .child(widgets::stat(
                        plan.candidates.len().to_string(),
                        "candidates",
                        theme::text(),
                    ))
                    .child(widgets::stat(
                        plan.considered.to_string(),
                        "considered",
                        theme::muted(),
                    ))
                    .child(widgets::stat(
                        plan.skipped.len().to_string(),
                        "kept",
                        theme::muted(),
                    )),
            )
            .children(plan.candidates.iter().take(10).map(|candidate| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(theme::R_SM))
                    .bg(theme::bg().opacity(0.35))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(theme::TEXT_MICRO))
                            .font_family(theme::font_mono())
                            .text_color(theme::muted())
                            .child(candidate.path.display().to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .text_color(theme::subtle())
                            .child(format!(
                                "{} · idle {}s",
                                candidate.reason, candidate.idle_seconds
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .font_family(theme::font_mono())
                            .text_color(theme::muted())
                            .child(format_bytes(candidate.size)),
                    )
            }))
            .when(plan.candidates.len() > 10, |el| {
                el.child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(format!("… and {} more", plan.candidates.len() - 10)),
                )
            });
    }

    if let Some(report) = &view.report {
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::success())
                .child(format!(
                    "Last apply: {} deleted · {} reclaimed{}",
                    report.deleted.len(),
                    format_bytes(report.reclaimed_bytes),
                    if report.cancelled {
                        " · cancelled"
                    } else {
                        ""
                    }
                )),
        );
    }

    panel.into_any_element()
}
