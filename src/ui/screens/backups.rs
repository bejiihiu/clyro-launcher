//! backups: archives, export/import and integrity repair for one instance.

use gpui::{AnyElement, Context, FontWeight, div, prelude::*, px};

use crate::app::LauncherApp;
use crate::app_state::format_bytes;
use crate::icons;
use crate::theme;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    if app.state.instances.is_empty() {
        return widgets::empty_state(
            icons::CLOCK,
            "Nothing to back up yet",
            "Create or import an instance first; backups are written from a real instance directory.",
            Some(widgets::primary_button(
                "backup-new-instance",
                "New instance",
                Some(icons::PLUS),
                false,
                cx.listener(|this, _, _, cx| this.open_modal(cx)),
            )),
        );
    }

    let selected = app.backup_instance.clone();
    let mut selectors = div().flex().items_center().gap(px(6.)).flex_wrap();
    for instance in &app.state.instances {
        let id = instance.id.clone();
        let chosen = selected.as_deref() == Some(instance.id.as_str());
        selectors = selectors.child(widgets::chip_tab(
            format!("backup-instance-{}", instance.id),
            instance.name.clone(),
            chosen,
            cx.listener(move |this, _, _, cx| this.set_backup_instance(id.clone(), cx)),
        ));
    }

    let mut scopes = div().flex().items_center().gap(px(6.));
    for (scope, label) in [
        (launcher_api::BackupScope::Full, "Full"),
        (launcher_api::BackupScope::GameData, "Game data"),
        (launcher_api::BackupScope::Worlds, "Worlds"),
        (launcher_api::BackupScope::Configs, "Configs"),
        (launcher_api::BackupScope::Mods, "Mods"),
    ] {
        let value = scope.clone();
        let chosen = app.backup_scope == scope;
        scopes = scopes.child(widgets::chip_tab(
            format!("backup-scope-{label}"),
            label,
            chosen,
            cx.listener(move |this, _, _, cx| this.set_backup_scope(value.clone(), cx)),
        ));
    }

    widgets::page("backups-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(32.))
                .px(px(2.))
                .child(widgets::stat(
                    app.state.backups.rows.len().to_string(),
                    "archives",
                    theme::text(),
                ))
                .child(widgets::stat(
                    app.state
                        .backups
                        .rows
                        .iter()
                        .filter_map(|row| row.size_bytes)
                        .map(format_bytes)
                        .next()
                        .unwrap_or_else(|| "—".to_owned()),
                    "latest size",
                    theme::muted(),
                ))
                .child(div().flex_1())
                .child(widgets::ghost_button(
                    "backup-refresh",
                    "Refresh",
                    Some(icons::SYNC),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.refresh_backups(cx)),
                )),
        )
        .children(crate::ui::screens::maintenance_strip(app))
        .child(widgets::section("INSTANCE", Some("backups and repair target".to_owned())))
        .child(
            div()
                .p(px(12.))
                .rounded(px(theme::R_LG))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .child(selectors),
        )
        .child(widgets::section("NEW BACKUP", None))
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
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child("The archive is written into the backups root, verified as it streams, and announced with progress."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(scopes)
                        .child(div().flex_1())
                        .when(app.backup_cancel.is_some(), |el| {
                            el.child(widgets::small_action(
                                "backup-cancel",
                                "Cancel",
                                Some(icons::X),
                                theme::warning(),
                                cx.listener(|this, _, _, cx| this.cancel_backup(cx)),
                            ))
                        })
                        .child(widgets::primary_button(
                            "backup-create",
                            "Create backup",
                            Some(icons::CLOCK),
                            app.state.backups.busy,
                            cx.listener(|this, _, _, cx| this.create_backup(cx)),
                        )),
                ),
        )
        .child(widgets::section(
            "ARCHIVES",
            Some(format!("{} entries", app.state.backups.rows.len())),
        ))
        .child(backup_list(app, cx))
        .child(widgets::section("RETENTION", None))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .p(px(14.))
                .rounded(px(theme::R_LG))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child("Keep the newest N archives for this instance. Nothing older is protected automatically."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(widgets::icon_button(
                            "backup-keep-down",
                            icons::MINUS,
                            13.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.adjust_backup_keep(-1, cx)),
                        ))
                        .child(
                            div()
                                .w(px(40.))
                                .flex()
                                .justify_center()
                                .text_size(px(theme::TEXT_BODY))
                                .font_family(theme::font_mono())
                                .text_color(theme::accent())
                                .child(app.backup_keep.to_string()),
                        )
                        .child(widgets::icon_button(
                            "backup-keep-up",
                            icons::PLUS,
                            13.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.adjust_backup_keep(1, cx)),
                        )),
                )
                .child(widgets::ghost_button(
                    "backup-retention",
                    "Apply retention",
                    Some(icons::TRASH),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.apply_retention(cx)),
                ))
                .when_some(app.state.backups.retention.clone(), |el, report| {
                    el.child(
                        div()
                            .text_size(px(theme::TEXT_MICRO))
                            .text_color(theme::success())
                            .child(report),
                    )
                }),
        )
        .child(widgets::section("EXPORT / IMPORT", None))
        .child(transfer(app, cx))
        .child(widgets::section("INTEGRITY", None))
        .child(integrity(app, cx))
        .into_any_element()
}

fn backup_list(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    if let Some(error) = &app.state.backups.error {
        return widgets::empty_state(icons::WARNING, "Backups are unavailable", error, None);
    }
    if app.state.backups.loading && app.state.backups.rows.is_empty() {
        return widgets::empty_state(
            icons::CLOCK,
            "Reading archives",
            "The backup service is listing the backups root.",
            None,
        );
    }
    if app.state.backups.rows.is_empty() {
        return widgets::empty_state(
            icons::CLOCK,
            "No backups yet",
            "Pick a scope above and create the first archive.",
            None,
        );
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
        .child(div().flex_1().child("BACKUP"))
        .child(div().w(px(90.)).child("KIND"))
        .child(div().w(px(90.)).child("SIZE"))
        .child(div().w(px(90.)).child("CREATED"))
        .child(div().w(px(190.)).child("ACTIONS"));

    let rows = app
        .state
        .backups
        .rows
        .iter()
        .filter(|row| {
            app.backup_instance
                .as_deref()
                .is_none_or(|selected| row.instance_id.as_deref() == Some(selected))
        })
        .enumerate()
        .map(|(index, row)| {
            let verify_id = row.id.clone();
            let restore_id = row.id.clone();
            let delete_id = row.id.clone();
            let kind = row.kind.clone();
            let restore_kind = row.kind.clone();
            let delete_kind = row.kind.clone();
            let verified = app
                .state
                .backups
                .verify
                .as_ref()
                .filter(|(id, _, _)| id == &row.id)
                .map(|(_, ok, detail)| (*ok, detail.clone()));

            widgets::row(index)
                .id(format!("backup-{}", row.id))
                .h(px(58.))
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
                                        .font_family(theme::font_mono())
                                        .text_color(theme::text())
                                        .truncate()
                                        .child(row.id.clone()),
                                )
                                .when_some(verified, |el, (ok, _)| {
                                    el.child(widgets::chip(
                                        if ok { "verified" } else { "problems" },
                                        if ok {
                                            theme::success()
                                        } else {
                                            theme::danger()
                                        },
                                        if ok {
                                            theme::moss_wash()
                                        } else {
                                            theme::danger_wash()
                                        },
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .max_w(px(520.))
                                .truncate()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::subtle())
                                .child(row.path.display().to_string()),
                        ),
                )
                .child(div().w(px(90.)).child(widgets::chip(
                    kind,
                    theme::subtle(),
                    theme::white_04(),
                )))
                .child(
                    div()
                        .w(px(90.))
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::muted())
                        .child(
                            row.size_bytes
                                .map(format_bytes)
                                .unwrap_or_else(|| "unknown".to_owned()),
                        ),
                )
                .child(
                    div()
                        .w(px(90.))
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(crate::app_state::relative_unix(row.created_at)),
                )
                .child(
                    div()
                        .w(px(190.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(4.))
                        .child(widgets::small_action(
                            format!("backup-verify-{}", row.id),
                            "Verify",
                            Some(icons::CHECK),
                            theme::subtle(),
                            cx.listener(move |this, _, _, cx| {
                                this.verify_backup(verify_id.clone(), cx)
                            }),
                        ))
                        .child(widgets::small_action(
                            format!("backup-restore-{}", row.id),
                            "Restore",
                            Some(icons::PLAY),
                            theme::accent(),
                            cx.listener(move |this, _, _, cx| {
                                this.request_restore_backup(
                                    restore_id.clone(),
                                    restore_kind.clone(),
                                    cx,
                                )
                            }),
                        ))
                        .child(widgets::icon_button(
                            format!("backup-delete-{}", row.id),
                            icons::TRASH,
                            13.,
                            theme::danger(),
                            cx.listener(move |this, _, _, cx| {
                                this.request_delete_backup(
                                    delete_id.clone(),
                                    delete_kind.clone(),
                                    cx,
                                )
                            }),
                        )),
                )
                .into_any_element()
        })
        .collect::<Vec<_>>();

    widgets::list_panel()
        .child(head)
        .children(rows)
        .into_any_element()
}

fn transfer(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let mut panel = div()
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
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child("Self-contained archives carry every selected file. Portable archives reference jars by hash and report the loss."),
                )
                .child(widgets::ghost_button(
                    "backup-import",
                    "Import",
                    Some(icons::DOWNLOAD),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.open_import_instance(cx)),
                ))
                .child(widgets::ghost_button(
                    "backup-export",
                    "Export instance",
                    Some(icons::EXTERNAL),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.open_export_instance(cx)),
                )),
        );

    if let Some(outcome) = &app.state.transfer.export {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(10.))
                .rounded(px(theme::R_MD))
                .bg(theme::bg().opacity(0.35))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::success())
                        .child(format!(
                            "{} · {} files · {} artifacts omitted · {} loss entr{}",
                            outcome.path.display(),
                            outcome.files,
                            outcome.artifacts,
                            outcome.loss.len(),
                            if outcome.loss.len() == 1 { "y" } else { "ies" }
                        )),
                )
                .children(outcome.loss.iter().take(8).map(|entry| {
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::warning())
                        .child(format!("{} · {}", entry.path, entry.reason))
                })),
        );
    }
    if let Some(outcome) = &app.state.transfer.import {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(10.))
                .rounded(px(theme::R_MD))
                .bg(theme::bg().opacity(0.35))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::success())
                        .child(format!(
                            "Imported {} from {} · {} files · {}",
                            outcome.instance.name,
                            outcome.source_kind,
                            outcome.files_imported,
                            format_bytes(outcome.bytes_imported)
                        )),
                )
                .children(outcome.excluded.iter().take(8).map(|entry| {
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::warning())
                        .child(format!("{} · {}", entry.path, entry.reason))
                })),
        );
    }
    panel.into_any_element()
}

fn integrity(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let view = &app.state.integrity;
    let mut panel = div()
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
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child("The scan only reads. Repair re-fetches missing or invalid game files and never rewrites worlds or options."),
                )
                .child(widgets::ghost_button(
                    "integrity-scan",
                    "Scan",
                    Some(icons::SEARCH),
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.scan_integrity(cx)),
                ))
                .when(app.repair_cancel.is_some(), |el| {
                    el.child(widgets::small_action(
                        "integrity-cancel",
                        "Cancel",
                        Some(icons::X),
                        theme::warning(),
                        cx.listener(|this, _, _, cx| this.cancel_repair(cx)),
                    ))
                })
                .child(widgets::primary_button(
                    "integrity-repair",
                    "Repair",
                    Some(icons::SYNC),
                    view.report.is_none(),
                    cx.listener(|this, _, _, cx| this.request_repair(cx)),
                )),
        );

    if view.scanning {
        panel = panel.child(widgets::loading_strip(
            "Scanning references and object hashes…",
        ));
    }
    if view.repairing {
        panel = panel.child(widgets::loading_strip("Repairing missing files…"));
    }
    if let Some(error) = &view.error {
        panel = panel.child(widgets::error_note(error));
    }
    if let Some(report) = &view.report {
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap(px(18.))
                .child(widgets::stat(
                    report.findings.len().to_string(),
                    "findings",
                    if report.has_errors() {
                        theme::danger()
                    } else {
                        theme::success()
                    },
                ))
                .child(widgets::stat(
                    report.counts.objects_verified.to_string(),
                    "objects hashed",
                    theme::muted(),
                ))
                .child(widgets::stat(
                    report.counts.references.to_string(),
                    "references",
                    theme::muted(),
                )),
        );
        panel = panel.children(report.findings.iter().take(12).map(|finding| {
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
                        .w(px(150.))
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::muted())
                        .child(finding.code.as_str().to_owned()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(finding.detail.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::warning())
                        .child(format!("{:?}", finding.severity).to_lowercase()),
                )
        }));
    }
    if let Some(repair) = &view.repair {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(10.))
                .rounded(px(theme::R_MD))
                .bg(if repair.healthy_after {
                    theme::moss_wash()
                } else {
                    theme::gold_wash()
                })
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(if repair.healthy_after {
                            theme::success()
                        } else {
                            theme::warning()
                        })
                        .child(format!(
                            "Planned {} · repaired {} · skipped {} · unrepaired {} · failed {} · {} downloaded",
                            repair.planned,
                            repair.repaired,
                            repair.skipped,
                            repair.unrepaired,
                            repair.failed,
                            format_bytes(repair.bytes_downloaded)
                        )),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(format!(
                            "Before: {} finding(s) · after: {} finding(s) · {} ms{}",
                            repair.findings_before,
                            repair.findings_after,
                            repair.duration_ms,
                            if repair.cancelled { " · cancelled" } else { "" }
                        )),
                )
                .children(repair.outcomes.iter().take(6).map(|outcome| {
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(outcome.clone())
                })),
        );
    }
    panel.into_any_element()
}
