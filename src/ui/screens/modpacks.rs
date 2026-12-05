//! modpacks: discover, import review, install, installed pack actions and the
//! publish/fork wizards.
//!
//! everything on this screen is backed by a real facade call. the catalog is a
//! provider query, the review is `detect_import` + `import_review` +
//! `trust_report`, the install is cancellable and reports through pack events,
//! and the installed rows come from the pack link of each instance manifest.

use gpui::{AnyElement, Context, FontWeight, MouseButton, Rgba, Window, div, prelude::*, px};

use crate::app::{Focus, LauncherApp, PackField, PackOverlay, PackTab};
use crate::app_state::{
    InstalledPack, PackCatalog, PackForkDraft, PackImportState, PackInstallState, PackProjectRow,
    PackPublishDraft, PackSource, PackUpdateRow, format_bytes,
};
use crate::icons;
use crate::theme;
use crate::ui::widgets;

// ---- entry point ---------------------------------------------------------

pub fn render(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    if let Some((code, message)) = app.startup_error() {
        return widgets::empty_state(
            icons::WARNING,
            "The launcher could not start",
            &format!("[{code}] {message}"),
            None,
        );
    }
    if app.loading() {
        return widgets::empty_state(
            icons::CLOCK,
            "Opening the launcher",
            "Loading the pack registry and the installed instances.",
            None,
        );
    }
    if !app.modpacks_available() {
        return widgets::empty_state(
            icons::LAYERS,
            "Pack commands are not wired",
            "This build does not expose the modpack facade.",
            None,
        );
    }

    let body: AnyElement = match app.pack_tab {
        PackTab::Discover => discover(app, cols, cx),
        PackTab::Installed => installed(app, cx),
        PackTab::Publish => publish(app, cx),
    };

    widgets::page("modpacks-scroll")
        .child(header(app, cx))
        .child(body)
        .into_any_element()
}

fn header(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let mut tabs = div().flex().items_center().gap(px(4.));
    for tab in [PackTab::Discover, PackTab::Installed, PackTab::Publish] {
        let active = app.pack_tab == tab;
        tabs = tabs.child(widgets::chip_tab(
            format!("pack-tab-{}", tab.label()),
            tab.label(),
            active,
            cx.listener(move |this, _, _, cx| this.set_pack_tab(tab, cx)),
        ));
    }

    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(tabs)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .when(app.state.offline, |el| {
                    el.child(chip_text("offline", theme::warning(), theme::gold_wash()))
                })
                .when_some(app.state.provider_key, |el, present| {
                    el.child(chip_text(
                        if present {
                            "CurseForge key stored"
                        } else {
                            "no CurseForge key"
                        },
                        if present {
                            theme::success()
                        } else {
                            theme::subtle()
                        },
                        if present {
                            theme::moss_wash()
                        } else {
                            theme::white_08()
                        },
                    ))
                })
                .when(app.pack_tab == PackTab::Installed, |el| {
                    el.child(widgets::small_action(
                        "pack-check-all",
                        "Check all",
                        Some(icons::SYNC),
                        theme::subtle(),
                        cx.listener(|this, _, _, cx| this.pack_check_all(cx)),
                    ))
                    .child(widgets::small_action(
                        "pack-refresh",
                        "Refresh",
                        Some(icons::DOWNLOAD),
                        theme::subtle(),
                        cx.listener(|this, _, _, cx| this.pack_refresh(cx)),
                    ))
                }),
        )
        .into_any_element()
}

// ---- discover ------------------------------------------------------------

fn discover(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let catalog = &app.state.pack_catalog;
    let wide = cols >= 3;
    let list = catalog_panel(app, catalog, cx);
    let detail: AnyElement = match &catalog.open {
        Some(project) => project_detail(catalog, project, cx),
        None => div().into_any_element(),
    };

    let mut content = div().flex().items_start().gap(px(16.)).w_full();
    if wide {
        content = content
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(list),
            )
            .when(catalog.open.is_some(), |el| {
                el.child(div().flex_none().w(px(360.)).child(detail))
            });
    } else {
        content = content
            .flex_col()
            .when(catalog.open.is_some(), |el| el.child(detail))
            .child(list);
    }

    div()
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(import_bar(app, cx))
        .child(source_key_row(app, cx))
        .child(content)
        .into_any_element()
}

fn import_bar(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let path = app
        .state
        .pack_import
        .as_ref()
        .map(|import| import.path.clone())
        .unwrap_or_default();
    let loading = app
        .state
        .pack_import
        .as_ref()
        .is_some_and(|import| import.loading);
    let focused = app.focus == Focus::Pack(PackField::ImportPath);
    let caret = focused && app.caret_on;

    widgets::card()
        .w_full()
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(12.))
                .px(px(16.))
                .pt(px(14.))
                .pb(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY + 1.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child("Install from a file or folder"),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::subtle())
                                .child(
                                    "Accepts .lpack, .mrpack, CurseForge ZIP, Prism/MultiMC archives, \
                                     Packwiz folders and unpacked pack directories. The archive is \
                                     reviewed before anything is installed.",
                                ),
                        ),
                )
                .child(widgets::icon_svg(icons::FOLDER, 16., theme::subtle())),
        )
        .child(
            div()
                .px(px(16.))
                .pb(px(14.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(widgets::text_field(
                                    "pack-import-path",
                                    "Pack archive or folder",
                                    &path,
                                    r"C:\packs\server-pack.mrpack",
                                    focused,
                                    caret,
                                    true,
                                    true,
                                    cx.listener(|this, _, _, cx| {
                                        this.focus = Focus::Pack(PackField::ImportPath);
                                        cx.notify();
                                    }),
                                )),
                        )
                        .child(widgets::primary_button(
                            "pack-detect",
                            "Detect & review",
                            Some(icons::SEARCH),
                            loading,
                            cx.listener(|this, _, _, cx| this.pack_detect(cx)),
                        )),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(
                            "The path is validated by the import registry; a typo comes back as a \
                             typed not-found error instead of a guessed format.",
                        ),
                ),
        )
        .into_any_element()
}

fn source_key_row(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let present = app.state.provider_key;
    let focused = app.focus == Focus::Pack(PackField::ProviderKey);
    let caret = focused && app.caret_on;
    let busy = app.pack_key_busy;

    widgets::card()
        .w_full()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .px(px(16.))
                .py(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child("CurseForge API key"),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .text_color(theme::subtle())
                                .child(match present {
                                    Some(true) => {
                                        "Stored in the OS credential store. The value is never shown again."
                                    }
                                    Some(false) => {
                                        "Not stored. CurseForge catalog searches and files need a key."
                                    }
                                    None => "Checking the credential store…",
                                }),
                        ),
                )
                .child(chip_text(
                    match present {
                        Some(true) => "stored",
                        Some(false) => "missing",
                        None => "unknown",
                    },
                    match present {
                        Some(true) => theme::success(),
                        _ => theme::warning(),
                    },
                    match present {
                        Some(true) => theme::moss_wash(),
                        _ => theme::gold_wash(),
                    },
                )),
        )
        .child(
            div()
                .px(px(16.))
                .pb(px(14.))
                .flex()
                .items_end()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(widgets::text_field(
                            "pack-key",
                            "API key",
                            &app.pack_key_draft,
                            "$2a$10$…",
                            focused,
                            caret,
                            true,
                            false,
                            cx.listener(|this, _, _, cx| {
                                this.focus = Focus::Pack(PackField::ProviderKey);
                                cx.notify();
                            }),
                        )),
                )
                .child(widgets::small_action(
                    "pack-key-save",
                    "Store key",
                    Some(icons::CHECK),
                    theme::success(),
                    cx.listener(|this, _, _, cx| this.pack_save_key(cx)),
                ))
                .when(present == Some(true), |el| {
                    el.child(widgets::small_action(
                        "pack-key-remove",
                        "Remove",
                        Some(icons::TRASH),
                        theme::danger(),
                        cx.listener(|this, _, _, cx| this.pack_remove_key(cx)),
                    ))
                })
                .when(busy, |el| el.child(widgets::loading_strip("saving"))),
        )
        .into_any_element()
}

fn catalog_panel(
    app: &LauncherApp,
    catalog: &PackCatalog,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let search_focused = app.focus == Focus::Pack(PackField::Search);
    let version_focused = app.focus == Focus::Pack(PackField::GameVersion);

    let mut filters = div().flex().flex_col().gap(px(8.));
    filters = filters
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(caption("SOURCE"))
                .children(
                    [("modrinth", "Modrinth"), ("curseforge", "CurseForge")]
                        .into_iter()
                        .map(|(id, label)| {
                            let active = catalog.providers.iter().any(|value| value == id);
                            widgets::chip_tab(
                                format!("src-{id}"),
                                label,
                                active,
                                cx.listener(move |this, _, _, cx| {
                                    this.pack_toggle_provider(id, cx)
                                }),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(caption("TYPE"))
                .children([("modpack", "Modpacks"), ("mod", "Mods")].into_iter().map(
                    |(id, label)| {
                        let active = catalog.project_type.as_deref() == Some(id);
                        widgets::chip_tab(
                            format!("type-{id}"),
                            label,
                            active,
                            cx.listener(move |this, _, _, cx| this.pack_set_type(Some(id), cx)),
                        )
                    },
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(caption("LOADER"))
                .children(
                    [
                        (None, "Any"),
                        (Some("fabric"), "Fabric"),
                        (Some("quilt"), "Quilt"),
                        (Some("forge"), "Forge"),
                        (Some("neoforge"), "NeoForge"),
                    ]
                    .into_iter()
                    .map(|(id, label)| {
                        let active = catalog.loader.as_deref() == id;
                        widgets::chip_tab(
                            format!("loader-{label}"),
                            label,
                            active,
                            cx.listener(move |this, _, _, cx| this.pack_set_loader(id, cx)),
                        )
                    }),
                ),
        );

    let mut panel = widgets::card().w_full().child(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(16.))
            .pt(px(14.))
            .pb(px(12.))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(8.))
                    .child(div().flex_1().min_w(px(0.)).child(widgets::text_field(
                        "pack-search",
                        "Search packs",
                        &catalog.query,
                        "Create: Above and Beyond",
                        search_focused,
                        search_focused && app.caret_on,
                        false,
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.focus = Focus::Pack(PackField::Search);
                            cx.notify();
                        }),
                    )))
                    .child(div().w(px(150.)).child(widgets::text_field(
                        "pack-version",
                        "Game version",
                        &catalog.game_version,
                        "1.21.1",
                        version_focused,
                        version_focused && app.caret_on,
                        true,
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.focus = Focus::Pack(PackField::GameVersion);
                            cx.notify();
                        }),
                    )))
                    .child(widgets::primary_button(
                        "pack-search-go",
                        "Search",
                        Some(icons::SEARCH),
                        catalog.loading,
                        cx.listener(|this, _, _, cx| this.pack_search(cx)),
                    )),
            )
            .child(filters),
    );

    if let Some(error) = &catalog.error {
        panel = panel.child(
            div()
                .px(px(16.))
                .pb(px(12.))
                .child(widgets::error_note(error)),
        );
    }

    if !catalog.failures.is_empty() {
        let mut box_ = div()
            .mx(px(16.))
            .mb(px(12.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::gold_wash())
            .border_1()
            .border_color(theme::warning().opacity(0.22));
        for failure in &catalog.failures {
            box_ = box_.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.))
                    .child(widgets::dot(theme::warning(), 5.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(theme::TEXT_MICRO + 0.5))
                            .text_color(theme::warning())
                            .child(format!("{}: {}", failure.provider, failure.message)),
                    ),
            );
        }
        panel = panel.child(box_);
    }

    let body: AnyElement = if catalog.loading && catalog.rows.is_empty() {
        div()
            .p(px(18.))
            .child(widgets::loading_strip("asking the providers"))
            .into_any_element()
    } else if !catalog.searched {
        div()
            .p(px(18.))
            .text_size(px(theme::TEXT_SMALL))
            .text_color(theme::subtle())
            .child("Search Modrinth and CurseForge, or open the filter chips.")
            .into_any_element()
    } else if catalog.rows.is_empty() {
        div()
            .p(px(18.))
            .text_size(px(theme::TEXT_SMALL))
            .text_color(theme::subtle())
            .child("No project matched these filters.")
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .children(catalog.rows.iter().map(|row| catalog_row(app, row, cx)))
            .into_any_element()
    };

    panel
        .child(body)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(16.))
                .py(px(10.))
                .border_t_1()
                .border_color(theme::border_soft())
                .child(
                    div()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(format!(
                            "window {} · up to {} results per source",
                            catalog.page(),
                            catalog.window
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(widgets::small_action(
                            "pack-page-prev",
                            "Fewer",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.pack_narrow(cx)),
                        ))
                        .child(widgets::small_action(
                            "pack-page-next",
                            "More",
                            None,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.pack_widen(cx)),
                        )),
                ),
        )
        .into_any_element()
}

fn catalog_row(
    app: &LauncherApp,
    row: &PackProjectRow,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let selected =
        app.state.pack_catalog.open.as_ref().is_some_and(|open| {
            open.provider == row.provider && open.provider_id == row.provider_id
        });
    let source = row.source();
    let color = source_color(source);
    let wash = source_wash(source);
    let provider = row.provider.clone();
    let id = row.provider_id.clone();

    div()
        .id(format!("pack-row-{}-{}", row.provider, row.provider_id))
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(16.))
        .py(px(10.))
        .cursor_pointer()
        .bg(if selected {
            theme::surface_hover()
        } else {
            theme::surface()
        })
        .border_t_1()
        .border_color(theme::border_soft())
        .hover(|s| s.bg(theme::surface_hover()))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .h(px(34.))
                .w(px(34.))
                .rounded(px(theme::R_MD))
                .bg(wash)
                .border_1()
                .border_color(color.opacity(0.25))
                .child(widgets::icon_svg(icons::LAYERS, 15., color)),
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
                        .child(chip_text(source.label(), color, wash))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::subtle())
                                .child(row.project_type.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme::TEXT_BODY + 0.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child(row.title.clone()),
                        ),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::subtle())
                        .child(format!("{} · {}", row.authors, row.fit_line())),
                ),
        )
        .child(widgets::icon_svg(
            icons::CHEVRON_RIGHT,
            14.,
            if selected {
                theme::accent()
            } else {
                theme::subtle()
            },
        ))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.pack_open_project(provider.clone(), id.clone(), cx)
        }))
        .into_any_element()
}

fn project_detail(
    catalog: &PackCatalog,
    project: &PackProjectRow,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let source = project.source();
    let color = source_color(source);
    let wash = source_wash(source);
    let mut panel = widgets::card()
        .w_full()
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(10.))
                .px(px(14.))
                .pt(px(12.))
                .pb(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(chip_text(source.label(), color, wash))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY + 1.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(project.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(theme::TEXT_MICRO))
                                .text_color(theme::subtle())
                                .child(project.authors.clone()),
                        ),
                )
                .child(widgets::icon_button(
                    "pack-close-project",
                    icons::X,
                    12.,
                    theme::subtle(),
                    cx.listener(|this, _, _, cx| this.pack_close_project(cx)),
                )),
        )
        .child(
            div()
                .px(px(14.))
                .pb(px(10.))
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(kv("Type", project.project_type.clone()))
                .child(kv("Loaders", {
                    if project.loaders.is_empty() {
                        "not declared".to_owned()
                    } else {
                        project.loaders.join(", ")
                    }
                }))
                .child(kv(
                    "License",
                    project
                        .license
                        .clone()
                        .unwrap_or_else(|| "not reported".to_owned()),
                ))
                .when_some(project.project_url.clone(), |el, url| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(caption("PROJECT PAGE"))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(theme::TEXT_MICRO))
                                    .font_family(theme::font_mono())
                                    .text_color(theme::sky())
                                    .child(url),
                            ),
                    )
                }),
        );

    let versions: AnyElement = if catalog.versions_loading {
        div()
            .p(px(12.))
            .child(widgets::loading_strip("loading versions"))
            .into_any_element()
    } else if let Some(error) = &catalog.versions_error {
        div()
            .p(px(12.))
            .child(widgets::error_note(error))
            .into_any_element()
    } else if catalog.versions.is_empty() {
        div()
            .p(px(12.))
            .text_size(px(theme::TEXT_MICRO))
            .text_color(theme::subtle())
            .child("This project published no versions.")
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .children(
                catalog
                    .versions
                    .iter()
                    .enumerate()
                    .map(|(index, version)| version_row(catalog, version, index, cx)),
            )
            .into_any_element()
    };

    panel = panel.child(div().px(px(14.)).pb(px(6.)).child(widgets::section(
        "Versions",
        Some("click to inspect files".into()),
    )));
    panel = panel.child(versions);
    panel = panel.child(
        div()
            .px(px(14.))
            .py(px(10.))
            .border_t_1()
            .border_color(theme::border_soft())
            .text_size(px(theme::TEXT_MICRO))
            .text_color(theme::subtle())
            .child(
                "The catalog is read-only: download the pack archive or clone its repository, \
                 then install it through the import bar above.",
            ),
    );
    panel.into_any_element()
}

fn version_row(
    catalog: &PackCatalog,
    version: &crate::app_state::PackVersionRow,
    index: usize,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let open = catalog.selected_version == Some(index);
    let mut row = div()
        .id(format!("pack-version-{index}"))
        .flex()
        .flex_col()
        .gap(px(5.))
        .px(px(14.))
        .py(px(8.))
        .cursor_pointer()
        .border_t_1()
        .border_color(theme::border_soft())
        .bg(if open {
            theme::surface_hover()
        } else {
            theme::surface()
        })
        .hover(|s| s.bg(theme::surface_hover()))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_SMALL))
                                .font_family(theme::font_mono())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child(version.number.clone()),
                        )
                        .child(chip_text(
                            version.channel.clone(),
                            if version.channel == "release" {
                                theme::success()
                            } else {
                                theme::warning()
                            },
                            if version.channel == "release" {
                                theme::moss_wash()
                            } else {
                                theme::gold_wash()
                            },
                        )),
                )
                .child(widgets::icon_svg(
                    if open {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    },
                    11.,
                    theme::subtle(),
                )),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(format!(
                    "{} · {} · {}",
                    if version.game_versions.is_empty() {
                        "any game version".to_owned()
                    } else {
                        version.game_versions.join(", ")
                    },
                    if version.loaders.is_empty() {
                        "no loader".to_owned()
                    } else {
                        version.loaders.join(", ")
                    },
                    version.dependency_line(),
                )),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.pack_select_version(index, cx)));

    if open {
        row = row.child(
            div()
                .truncate()
                .text_size(px(9.5))
                .font_family(theme::font_mono())
                .text_color(theme::subtle())
                .child(version.version_id.clone()),
        );
        if version.files.is_empty() {
            row = row.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::subtle())
                    .child("No published files on this version."),
            );
        } else {
            row = row.child(div().flex().flex_col().gap(px(3.)).children(
                version.files.iter().take(6).map(|file| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme::TEXT_MICRO))
                                .font_family(theme::font_mono())
                                .text_color(theme::muted())
                                .child(file.name.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(theme::subtle())
                                        .child(format_bytes(file.size)),
                                )
                                .when(file.has_sha256, |el| {
                                    el.child(chip_text(
                                        "sha256",
                                        theme::success(),
                                        theme::moss_wash(),
                                    ))
                                })
                                .when(!file.distributable, |el| {
                                    el.child(chip_text(
                                        "no third-party distribution",
                                        theme::warning(),
                                        theme::gold_wash(),
                                    ))
                                }),
                        )
                }),
            ));
            if version.files.len() > 6 {
                row = row.child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme::subtle())
                        .child(format!("and {} more file(s)", version.files.len() - 6)),
                );
            }
        }
    }

    row.into_any_element()
}

// ---- installed -----------------------------------------------------------

fn installed(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    if let Some(error) = &app.state.errors.packs {
        return div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(widgets::error_note(error))
            .into_any_element();
    }

    if app.state.packs.is_empty() {
        return widgets::empty_state(
            icons::LAYERS,
            "No pack-owned instances",
            "Nothing is linked to a modpack yet. Import an archive on the Discover tab; the \
             instance then appears here with its release, update and rollback controls.",
            Some(widgets::ghost_button(
                "pack-go-discover",
                "Open Discover",
                Some(icons::SEARCH),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.set_pack_tab(PackTab::Discover, cx)),
            )),
        );
    }

    let mut panel = widgets::list_panel().child(
        div()
            .flex()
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
            .child(div().w(px(34.)).flex_none())
            .child(div().flex_1().child("PACK"))
            .child(div().w(px(140.)).child("RELEASE"))
            .child(div().w(px(150.)).child("RUNTIME"))
            .child(div().w(px(130.)).child("UPDATE"))
            .child(div().w(px(430.)).flex_none()),
    );

    for pack in &app.state.packs {
        panel = panel.child(installed_row(app, pack, cx));
    }

    panel.into_any_element()
}

fn installed_row(
    app: &LauncherApp,
    pack: &InstalledPack,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let update = pack.update.as_ref();
    let (badge, color, wash) = match update {
        Some(update) if update.is_update() && update.conflicts > 0 => {
            (update.status_line(), theme::danger(), theme::danger_wash())
        }
        Some(update) if update.is_update() => {
            (update.status_line(), theme::warning(), theme::gold_wash())
        }
        Some(update) => (update.status_line(), theme::success(), theme::moss_wash()),
        None => ("not checked".to_owned(), theme::subtle(), theme::white_08()),
    };
    let instance = pack.instance_id.clone();
    let name = pack.name.clone();
    let has_diff = update.is_some();

    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .min_h(px(64.))
        .px(px(14.))
        .py(px(8.))
        .border_t_1()
        .border_color(theme::border_soft())
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(34.))
                .rounded(px(theme::R_MD))
                .bg(theme::moss_wash())
                .border_1()
                .border_color(theme::accent().opacity(0.2))
                .child(widgets::icon_svg(icons::LAYERS, 15., theme::accent())),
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
                        .truncate()
                        .text_size(px(theme::TEXT_BODY + 0.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(pack.name.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::subtle())
                        .child(format!("{} · {}", pack.pack_id, pack.instance_id)),
                ),
        )
        .child(
            div()
                .w(px(140.))
                .truncate()
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .text_color(theme::muted())
                .child(pack.version_line()),
        )
        .child(
            div()
                .w(px(150.))
                .truncate()
                .text_size(px(theme::TEXT_MICRO + 0.5))
                .text_color(theme::muted())
                .child(pack.runtime_line()),
        )
        .child(div().w(px(130.)).child(chip_text(badge, color, wash)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.))
                .child(widgets::small_action(
                    "pack-check",
                    "Check",
                    Some(icons::SYNC),
                    theme::subtle(),
                    cx.listener({
                        let instance = instance.clone();
                        move |this, _, _, cx| this.pack_check_update(instance.clone(), cx)
                    }),
                ))
                .child({
                    let instance = instance.clone();
                    div()
                        .when(!has_diff, |el| el.opacity(0.45))
                        .child(widgets::small_action(
                            "pack-diff",
                            "View diff",
                            Some(icons::LIST),
                            theme::subtle(),
                            cx.listener(move |this, _, _, cx| {
                                this.pack_open_update(instance.clone(), cx)
                            }),
                        ))
                })
                .child(widgets::small_action(
                    "pack-sync",
                    "Sync",
                    Some(icons::DOWNLOAD),
                    theme::success(),
                    cx.listener({
                        let instance = instance.clone();
                        move |this, _, _, cx| this.pack_sync(instance.clone(), cx)
                    }),
                ))
                .child(widgets::small_action(
                    "pack-rollback",
                    "Rollback",
                    Some(icons::CLOCK),
                    theme::warning(),
                    cx.listener({
                        let instance = instance.clone();
                        move |this, _, _, cx| this.pack_rollback(instance.clone(), cx)
                    }),
                ))
                .child(widgets::small_action(
                    "pack-export",
                    "Export",
                    Some(icons::DOWNLOAD),
                    theme::sky(),
                    cx.listener({
                        let instance = instance.clone();
                        let name = name.clone();
                        move |this, _, _, cx| {
                            this.pack_open_export(instance.clone(), name.clone(), cx)
                        }
                    }),
                ))
                .child(widgets::small_action(
                    "pack-fork",
                    "Fork",
                    Some(icons::FORK),
                    theme::subtle(),
                    cx.listener({
                        let instance = instance.clone();
                        let name = name.clone();
                        move |this, _, _, cx| {
                            this.pack_open_fork(instance.clone(), name.clone(), cx)
                        }
                    }),
                ))
                .child(widgets::small_action(
                    "pack-detach",
                    "Detach",
                    Some(icons::X),
                    theme::danger(),
                    cx.listener(move |this, _, _, cx| this.pack_detach(instance.clone(), cx)),
                ))
                .when(app.any_busy(&pack.instance_id), |el| {
                    el.child(widgets::loading_strip("working"))
                }),
        )
        .into_any_element()
}

// ---- publish -------------------------------------------------------------

fn publish(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    if app.state.packs.is_empty() {
        return widgets::empty_state(
            icons::FORK,
            "Nothing to publish yet",
            "Publishing starts from an instance that is linked to a pack. Import a pack first.",
            Some(widgets::ghost_button(
                "publish-go-discover",
                "Open Discover",
                Some(icons::SEARCH),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.set_pack_tab(PackTab::Discover, cx)),
            )),
        );
    }
    let draft = &app.state.pack_publish;
    let focused = |field: PackField| app.focus == Focus::Pack(field);
    let caret = app.caret_on;

    let instance_chips = {
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(caption("INSTANCE"));
        for pack in &app.state.packs {
            let id = pack.instance_id.clone();
            let active = draft.instance_id == pack.instance_id;
            row = row.child(widgets::chip_tab(
                format!("publish-inst-{}", pack.instance_id),
                pack.name.clone(),
                active,
                cx.listener(move |this, _, _, cx| this.pack_publish_instance(&id, cx)),
            ));
        }
        row
    };

    let field_row = |label: &'static str,
                     field: PackField,
                     value: &str,
                     placeholder: &'static str,
                     mono: bool,
                     cx: &mut Context<LauncherApp>|
     -> AnyElement {
        widgets::text_field(
            format!("publish-{label}"),
            label,
            value,
            placeholder,
            focused(field),
            focused(field) && caret,
            mono,
            false,
            cx.listener(move |this, _, _, cx| {
                this.focus = Focus::Pack(field);
                cx.notify();
            }),
        )
    };

    let mut form = widgets::card().w_full().child(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(16.))
            .child(instance_chips)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(caption("GIT HOST"))
                    .children(
                        [
                            ("github", "GitHub"),
                            ("gitlab", "GitLab"),
                            ("git", "Generic Git"),
                        ]
                        .into_iter()
                        .map(|(id, label)| {
                            let active = draft.provider == id;
                            widgets::chip_tab(
                                format!("publish-provider-{id}"),
                                label,
                                active,
                                cx.listener(move |this, _, _, cx| {
                                    this.pack_publish_provider(id, cx)
                                }),
                            )
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(caption("CHANNEL"))
                    .children(["stable", "beta", "alpha", "development"].into_iter().map(
                        |channel| {
                            let active = draft.channel == channel;
                            widgets::chip_tab(
                                format!("publish-channel-{channel}"),
                                channel,
                                active,
                                cx.listener(move |this, _, _, cx| {
                                    this.pack_publish_channel(channel, cx)
                                }),
                            )
                        },
                    )),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap(px(10.))
                    .child(field_row(
                        "Pack id",
                        PackField::PublishPackId,
                        &draft.pack_id,
                        "create-above-and-beyond",
                        true,
                        cx,
                    ))
                    .child(field_row(
                        "Display name",
                        PackField::PublishName,
                        &draft.name,
                        "Above and Beyond",
                        false,
                        cx,
                    ))
                    .child(field_row(
                        "Version",
                        PackField::PublishVersion,
                        &draft.version,
                        "1.4.0 (semver)",
                        true,
                        cx,
                    ))
                    .child(field_row(
                        "Tag",
                        PackField::PublishTag,
                        &draft.tag,
                        "v1.4.0 (optional)",
                        true,
                        cx,
                    ))
                    .when(draft.provider != "git", |el| {
                        el.child(field_row(
                            "Owner",
                            PackField::PublishOwner,
                            &draft.owner,
                            "bejiihiu",
                            false,
                            cx,
                        ))
                        .child(field_row(
                            "Repository",
                            PackField::PublishRepo,
                            &draft.repo,
                            "above-and-beyond",
                            false,
                            cx,
                        ))
                    })
                    .when(draft.provider == "git", |el| {
                        el.child(field_row(
                            "Clone URL",
                            PackField::PublishRepo,
                            &draft.repo,
                            "https://git.example.com/team/pack.git",
                            true,
                            cx,
                        ))
                    })
                    .child(field_row(
                        "Branch",
                        PackField::PublishBranch,
                        &draft.branch,
                        "main (host default)",
                        true,
                        cx,
                    ))
                    .child(field_row(
                        "Summary",
                        PackField::PublishSummary,
                        &draft.summary,
                        "A kitchen-sink Create pack",
                        false,
                        cx,
                    )),
            )
            .child(field_row(
                "Changelog / release notes",
                PackField::PublishChangelog,
                &draft.changelog,
                "What changed in this release",
                false,
                cx,
            )),
    );

    let actions = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(16.))
        .py(px(12.))
        .border_t_1()
        .border_color(theme::border_soft())
        .child(widgets::small_action(
            "publish-preview",
            "Scan preview",
            Some(icons::SEARCH),
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.pack_publish_preview(cx)),
        ))
        .child(widgets::ghost_button(
            "publish-dry-run",
            "Dry run",
            Some(icons::PLAY),
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.pack_publish_run(true, cx)),
        ))
        .child(widgets::primary_button(
            "publish-go",
            "Publish",
            Some(icons::FORK),
            draft.running,
            cx.listener(|this, _, _, cx| this.pack_publish_run(false, cx)),
        ))
        .when(draft.running, |el| {
            el.child(widgets::loading_strip(if draft.phase.is_empty() {
                "working on the repository"
            } else {
                draft.phase.as_str()
            }))
            .child(
                div()
                    .w(px(140.))
                    .child(widgets::progress(draft.progress, theme::accent())),
            )
        });
    form = form.child(actions);

    let mut stack = div().flex().flex_col().gap(px(16.)).w_full().child(form);
    if let Some(error) = &draft.error {
        stack = stack.child(widgets::error_note(error));
    }
    stack = stack.child(publish_preview_panel(draft));
    if let Some(result) = &draft.result {
        stack = stack.child(publish_result_panel(result, cx));
    }
    stack.into_any_element()
}

fn publish_preview_panel(draft: &PackPublishDraft) -> AnyElement {
    let Some(preview) = &draft.preview else {
        return div().into_any_element();
    };
    let unmatched = preview.unmatched.len();
    let warnings = preview.distribution_warnings.len();
    let mut panel = widgets::card()
        .w_full()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .px(px(16.))
                .py(px(12.))
                .child(widgets::section("Publish plan", None))
                .child(chip_text(
                    if preview.ready {
                        "ready"
                    } else {
                        "needs decisions"
                    },
                    if preview.ready {
                        theme::success()
                    } else {
                        theme::warning()
                    },
                    if preview.ready {
                        theme::moss_wash()
                    } else {
                        theme::gold_wash()
                    },
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(18.))
                .px(px(16.))
                .pb(px(12.))
                .child(stat(
                    preview.files.len().to_string(),
                    "files",
                    theme::text(),
                ))
                .child(stat(format_bytes(preview.size), "size", theme::text()))
                .child(stat(
                    unmatched.to_string(),
                    "unmatched",
                    if unmatched > 0 {
                        theme::warning()
                    } else {
                        theme::success()
                    },
                ))
                .child(stat(
                    warnings.to_string(),
                    "warnings",
                    if warnings > 0 {
                        theme::warning()
                    } else {
                        theme::success()
                    },
                ))
                .child(stat(
                    preview.stage.clone().unwrap_or_else(|| "—".to_owned()),
                    "lock stage",
                    theme::subtle(),
                )),
        );

    for file in preview.files.iter().take(12) {
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(16.))
                .py(px(4.))
                .border_t_1()
                .border_color(theme::border_soft())
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::muted())
                        .child(format!("{} → {}", file.path, file.repository_path)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(chip_text(
                            file.kind.clone(),
                            theme::subtle(),
                            theme::white_08(),
                        ))
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(theme::subtle())
                                .child(format_bytes(file.size)),
                        ),
                ),
        );
    }
    if preview.files.len() > 12 {
        panel = panel.child(
            div()
                .px(px(16.))
                .py(px(5.))
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(format!("and {} more file(s)", preview.files.len() - 12)),
        );
    }

    for warning in preview.distribution_warnings.iter().take(8) {
        panel = panel.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.))
                .px(px(16.))
                .py(px(4.))
                .child(widgets::icon_svg(icons::WARNING, 11., theme::warning()))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::warning())
                        .child(format!("{}: {}", warning.path, warning.message)),
                ),
        );
    }

    for file in preview.unmatched.iter().take(8) {
        panel = panel.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.))
                .px(px(16.))
                .py(px(4.))
                .child(widgets::icon_svg(icons::INFO, 11., theme::sky()))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::sky())
                        .child(format!("{}: {}", file.path, file.message)),
                ),
        );
    }

    panel.into_any_element()
}

fn publish_result_panel(
    result: &launcher_api::PackPublished,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let mut panel = widgets::card().w_full().child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .px(px(16.))
            .py(px(12.))
            .child(widgets::section("Result", None))
            .child(chip_text(
                if result.published {
                    "published"
                } else {
                    "dry run"
                },
                if result.published {
                    theme::success()
                } else {
                    theme::sky()
                },
                if result.published {
                    theme::moss_wash()
                } else {
                    theme::sky_wash()
                },
            )),
    );
    panel = panel.child(
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(16.))
            .pb(px(14.))
            .child(kv("Repository", result.repository.clone()))
            .child(kv(
                "Commit",
                result
                    .commit
                    .clone()
                    .unwrap_or_else(|| "not pushed".to_owned()),
            ))
            .child(kv(
                "Tag",
                result.tag.clone().unwrap_or_else(|| "none".to_owned()),
            )),
    );
    if let Some(url) = result.release_url.clone() {
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(16.))
                .pb(px(14.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(theme::TEXT_MICRO))
                        .font_family(theme::font_mono())
                        .text_color(theme::sky())
                        .child(url.clone()),
                )
                .child(widgets::small_action(
                    "publish-copy-url",
                    "Copy link",
                    Some(icons::COPY),
                    theme::subtle(),
                    cx.listener(move |this, _, window, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                        this.show_toast(
                            "Release link copied",
                            crate::app::ToastTone::Info,
                            window,
                            cx,
                        );
                    }),
                )),
        );
    }
    panel.into_any_element()
}

// ---- overlays ------------------------------------------------------------

pub fn overlay(app: &LauncherApp, _window: &Window, cx: &mut Context<LauncherApp>) -> AnyElement {
    match app.pack_overlay {
        Some(PackOverlay::Review) => review_modal(app, cx),
        Some(PackOverlay::Consent) => consent_modal(app, cx),
        Some(PackOverlay::Export) => export_modal(app, cx),
        Some(PackOverlay::Update) => update_modal(app, cx),
        Some(PackOverlay::Fork) => fork_modal(app, cx),
        None => div().into_any_element(),
    }
}

fn modal_shell(
    id: &'static str,
    title: &str,
    subtitle: &str,
    width: f32,
    body: AnyElement,
    footer: Option<AnyElement>,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_pack_overlay(cx)),
        )
        .child(
            div()
                .id(id)
                .w(px(width))
                .max_h(px(720.))
                .flex()
                .flex_col()
                .rounded(px(theme::R_XL))
                .bg(theme::surface())
                .border_1()
                .border_color(theme::border())
                .shadow(theme::shadow_pop())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(14.))
                        .px(px(20.))
                        .pt(px(18.))
                        .pb(px(14.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_TITLE))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme::text())
                                        .child(title.to_owned()),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme::TEXT_BODY))
                                        .text_color(theme::muted())
                                        .child(subtitle.to_owned()),
                                ),
                        )
                        .child(widgets::icon_button(
                            "pack-overlay-close",
                            icons::X,
                            14.,
                            theme::subtle(),
                            cx.listener(|this, _, _, cx| this.close_pack_overlay(cx)),
                        )),
                )
                .child(
                    div()
                        .id("pack-overlay-body")
                        .max_h(px(460.))
                        .overflow_y_scroll()
                        .px(px(20.))
                        .pb(px(16.))
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(body),
                )
                .when_some(footer, |el, footer| {
                    el.child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.))
                            .px(px(20.))
                            .py(px(12.))
                            .border_t_1()
                            .border_color(theme::border_soft())
                            .bg(theme::panel())
                            .child(footer),
                    )
                }),
        )
        .into_any_element()
}

fn review_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(import) = &app.state.pack_import else {
        return div().into_any_element();
    };
    let install = app.state.pack_install.as_ref();
    let running = install.is_some_and(|install| install.running);

    let body: AnyElement = if import.loading {
        div()
            .p(px(8.))
            .child(widgets::loading_strip(
                "detecting, importing and trust-checking the archive",
            ))
            .into_any_element()
    } else if let Some(error) = &import.error {
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(widgets::error_note(error))
            .child(
                div()
                    .text_size(px(theme::TEXT_SMALL))
                    .text_color(theme::muted())
                    .child(
                        "The import registry reports what it actually found; a failed probe does \
                         not fall back to a guessed format.",
                    ),
            )
            .into_any_element()
    } else if let Some(review) = &import.review {
        review_body(import, review, install, cx)
    } else {
        div().into_any_element()
    };

    let footer = review_footer(import, running, cx);

    modal_shell(
        "pack-review-modal",
        "Install review",
        &format!(
            "{} · nothing is written until you press Install",
            import
                .review
                .as_ref()
                .map(|review| review.name.clone())
                .unwrap_or_else(|| "import".to_owned())
        ),
        720.,
        body,
        Some(footer),
        cx,
    )
}

fn review_body(
    import: &PackImportState,
    review: &launcher_api::PackImportReview,
    install: Option<&PackInstallState>,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let mut body = div().flex().flex_col().gap(px(12.));

    let detections = if import.detections.is_empty() {
        "no probe matched".to_owned()
    } else {
        import
            .detections
            .iter()
            .take(4)
            .map(|row| {
                format!(
                    "{} {}%{}",
                    row.format,
                    row.confidence,
                    if row.confident { " ✓" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join(" · ")
    };

    body = body.child(
        div()
            .flex()
            .flex_wrap()
            .gap(px(18.))
            .child(stat(review.format.clone(), "format", theme::text()))
            .child(stat(
                review.pack_version.clone(),
                "pack version",
                theme::text(),
            ))
            .child(stat(
                format!(
                    "{} {}",
                    review.game_version,
                    review.loader.clone().unwrap_or_default()
                ),
                "runtime",
                theme::text(),
            ))
            .child(stat(
                format_bytes(review.download_bytes),
                "download",
                theme::text(),
            ))
            .child(stat(
                review.artifacts.to_string(),
                "artifacts",
                theme::text(),
            ))
            .child(stat(
                review.overrides.to_string(),
                "overrides",
                theme::text(),
            ))
            .child(stat(review.embedded.to_string(), "embedded", theme::text()))
            .child(stat(
                review.lock_stage.clone(),
                "lock stage",
                if review.lock_stage == "final" {
                    theme::success()
                } else {
                    theme::warning()
                },
            )),
    );

    body = body.child(kv("Detections", detections));
    body = body.child(kv(
        "Loader",
        match (&review.loader, &review.loader_version) {
            (Some(loader), Some(version)) => format!("{loader} {version}"),
            (Some(loader), None) => loader.clone(),
            _ => "vanilla (no loader pinned)".to_owned(),
        },
    ));
    body = body.child(kv(
        "Lock digest",
        format!(
            "{}…",
            review.lock_digest.chars().take(24).collect::<String>()
        ),
    ));
    body = body.child(kv(
        "Provider-only files",
        review.loss.provider_only_artifacts.to_string(),
    ));
    body = body.child(kv("Embedded files", review.loss.embedded_files.to_string()));

    // trust panel
    body = body.child(trust_panel(import));

    if !review.unresolved_providers.is_empty() {
        let mut list = div()
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::sky_wash())
            .border_1()
            .border_color(theme::sky().opacity(0.25))
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(caption("FILES ONLY A PROVIDER CAN RESOLVE"));
        for file in review.unresolved_providers.iter().take(8) {
            list = list.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::sky())
                    .child(format!(
                        "{} · {} · {}",
                        file.target, file.provider, file.reason
                    )),
            );
        }
        if review.unresolved_providers.len() > 8 {
            list = list.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::subtle())
                    .child(format!(
                        "and {} more",
                        review.unresolved_providers.len() - 8
                    )),
            );
        }
        body = body.child(list);
    }

    if !review.warnings.is_empty() || !review.loss.warnings.is_empty() {
        let mut warnings = div()
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::gold_wash())
            .border_1()
            .border_color(theme::warning().opacity(0.22))
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(caption("LOSS AND COMPATIBILITY"));
        for warning in review
            .warnings
            .iter()
            .chain(review.loss.warnings.iter())
            .take(10)
        {
            warnings = warnings.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::warning())
                    .child(warning.clone()),
            );
        }
        body = body.child(warnings);
    }

    body = body.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(widgets::small_action(
                "review-validate",
                "Validate archive",
                Some(icons::CHECK),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.pack_validate(cx)),
            ))
            .when_some(import.validation.clone(), |el, validation| {
                el.child(chip_text(
                    if validation.valid {
                        "validation passed"
                    } else {
                        "validation failed"
                    },
                    if validation.valid {
                        theme::success()
                    } else {
                        theme::danger()
                    },
                    if validation.valid {
                        theme::moss_wash()
                    } else {
                        theme::danger_wash()
                    },
                ))
            }),
    );

    body = body.child(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(caption("SIDE"))
            .children(
                [("client", "Client"), ("server", "Server")]
                    .into_iter()
                    .map(|(id, label)| {
                        let active = import.side == id;
                        widgets::chip_tab(
                            format!("review-side-{id}"),
                            label,
                            active,
                            cx.listener(move |this, _, _, cx| this.pack_set_side(id, cx)),
                        )
                    }),
            ),
    );

    body = body
        .child(widgets::toggle_row(
            "review-optional",
            "Include optional content",
            "Optional dependencies of the pack are installed too.",
            import.include_optional,
            cx.listener(|this, _, _, cx| this.pack_toggle_optional(cx)),
        ))
        .child(widgets::toggle_row(
            "review-loss",
            "Fail on loss",
            "Refuse the install when the plan cannot carry something exactly.",
            import.fail_on_loss,
            cx.listener(|this, _, _, cx| this.pack_toggle_loss(cx)),
        ));

    if import
        .trust
        .as_ref()
        .is_some_and(|trust| trust.level != "trusted")
    {
        body = body.child(widgets::toggle_row(
            "review-trust-ack",
            "I understand the trust warnings",
            "Required before installing a pack whose sources are not fully trusted.",
            import.trust_ack,
            cx.listener(|this, _, _, cx| this.pack_toggle_trust_ack(cx)),
        ));
    }

    if let Some(block) = import.install_block() {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::warning())
                .child(widgets::icon_svg(icons::WARNING, 12., theme::warning()))
                .child(block),
        );
    }

    if let Some(install) = install {
        body = body.child(install_block(install, cx));
    }

    body.into_any_element()
}

fn trust_panel(import: &PackImportState) -> AnyElement {
    let Some(trust) = &import.trust else {
        return div().into_any_element();
    };
    let (color, wash) = match trust.level.as_str() {
        "trusted" => (theme::success(), theme::moss_wash()),
        "warning" => (theme::warning(), theme::gold_wash()),
        _ => (theme::danger(), theme::danger_wash()),
    };
    let mut panel = div()
        .p(px(11.))
        .rounded(px(theme::R_MD))
        .bg(wash)
        .border_1()
        .border_color(color.opacity(0.28))
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(caption("TRUST"))
                .child(chip_text(trust.level.clone(), color, wash)),
        )
        .child(kv("Signature", trust.signature.clone()))
        .child(kv(
            "Archive gate",
            match &trust.archive {
                Some(archive) if archive.safe => {
                    format!("{} entries inspected · safe", archive.entries)
                }
                Some(archive) => format!(
                    "{} entries · {} violation(s)",
                    archive.entries,
                    archive.violations.len()
                ),
                None => "not an archive (directory input)".to_owned(),
            },
        ))
        .child(kv(
            "Sources",
            format!(
                "{} blocked · {} unknown · {} trusted/provider",
                trust
                    .sources
                    .iter()
                    .filter(|source| source.decision == "blocked")
                    .count(),
                trust
                    .sources
                    .iter()
                    .filter(|source| source.decision == "unknown")
                    .count(),
                trust
                    .sources
                    .iter()
                    .filter(|source| {
                        source.decision == "trusted" || source.decision == "provider"
                    })
                    .count()
            ),
        ));

    for source in trust
        .sources
        .iter()
        .filter(|source| source.decision != "provider")
        .take(10)
    {
        panel = panel.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.))
                .child(widgets::dot(
                    if source.decision == "blocked" {
                        theme::danger()
                    } else if source.decision == "unknown" {
                        theme::warning()
                    } else {
                        theme::success()
                    },
                    5.,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme::TEXT_MICRO))
                        .text_color(theme::muted())
                        .child(format!(
                            "{} · {} · {}",
                            source.path,
                            source.host.clone().unwrap_or_else(|| source.kind.clone()),
                            source.decision
                        )),
                ),
        );
    }

    for warning in trust.distribution_warnings.iter().take(6) {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::warning())
                .child(warning.clone()),
        );
    }

    if !trust.loss.is_empty() {
        let line = trust
            .loss
            .iter()
            .take(4)
            .map(|format| format!("{}={}", format.format, format.level))
            .collect::<Vec<_>>()
            .join(" · ");
        panel = panel.child(kv("Export loss", line));
    }

    panel.into_any_element()
}

fn install_block(install: &PackInstallState, cx: &mut Context<LauncherApp>) -> AnyElement {
    let mut panel = div()
        .p(px(11.))
        .rounded(px(theme::R_MD))
        .bg(theme::bg().opacity(0.4))
        .border_1()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(format!("Installing {}", install.name)),
                )
                .child(chip_text(
                    install.phase.clone(),
                    if install.running {
                        theme::warning()
                    } else if install.error.is_some() {
                        theme::danger()
                    } else {
                        theme::success()
                    },
                    if install.running {
                        theme::gold_wash()
                    } else if install.error.is_some() {
                        theme::danger_wash()
                    } else {
                        theme::moss_wash()
                    },
                )),
        )
        .child(widgets::progress(
            install.progress,
            if install.error.is_some() {
                theme::danger()
            } else {
                theme::accent()
            },
        ))
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(format!("{} · {}", install.detail, install.instance_id)),
        );

    if let Some(error) = &install.error {
        panel = panel.child(widgets::error_note(error));
    }
    if let Some(result) = &install.result {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::success())
                .child(format!(
                    "{} artifacts · {} overrides · {} · generation {}",
                    result.artifacts,
                    result.overrides,
                    format_bytes(result.bytes),
                    result.generation
                )),
        );
    }
    if install.running {
        panel = panel.child(div().flex().justify_end().child(widgets::small_action(
            "pack-install-cancel",
            "Cancel install",
            Some(icons::X),
            theme::danger(),
            cx.listener(|this, _, _, cx| this.pack_cancel_install(cx)),
        )));
    }
    panel.into_any_element()
}

fn review_footer(
    import: &PackImportState,
    running: bool,
    cx: &mut Context<LauncherApp>,
) -> AnyElement {
    let blocked = import.install_block();
    let install =
        div()
            .when(blocked.is_some(), |el| el.opacity(0.55))
            .child(widgets::primary_button(
                "review-install",
                if running { "Installing…" } else { "Install" },
                Some(icons::DOWNLOAD),
                running,
                cx.listener(|this, _, _, cx| this.pack_install(cx)),
            ));

    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(
                    import
                        .review
                        .as_ref()
                        .map(|review| {
                            if review.self_contained {
                                "self-contained: no provider credentials needed"
                            } else {
                                "some files need provider credentials"
                            }
                        })
                        .unwrap_or("nothing reviewed yet"),
                ),
        )
        .child(div().flex_1())
        .child(widgets::small_action(
            "review-close",
            "Close",
            None,
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.pack_close_review(cx)),
        ))
        .child(install)
        .into_any_element()
}

fn consent_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let loader = app
        .state
        .pack_import
        .as_ref()
        .and_then(|import| import.loader())
        .map(|loader| loader.label())
        .unwrap_or("Forge");
    let pack = app
        .state
        .pack_import
        .as_ref()
        .and_then(|import| import.review.as_ref())
        .map(|review| review.name.clone())
        .unwrap_or_else(|| "this pack".to_owned());

    let body = div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .p(px(12.))
                .rounded(px(theme::R_MD))
                .bg(theme::gold_wash())
                .border_1()
                .border_color(theme::warning().opacity(0.25))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(widgets::icon_svg(icons::WARNING, 13., theme::warning()))
                        .child(
                            div()
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::warning())
                                .child(format!("{loader} installer processors")),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme::TEXT_SMALL))
                        .text_color(theme::muted())
                        .child(format!(
                            "{pack} pins a {loader} version whose installer describes third-party \
                             Java programs. They patch the game jar and generate loader files, and \
                             they only run after you allow them."
                        )),
                ),
        )
        .child(caption("POLICY THE ENGINE APPLIES"))
        .child(kv("Consent", "one install run only, not remembered"))
        .child(kv(
            "Main classes",
            "derived from each processor jar's META-INF/MANIFEST.MF and allowlisted",
        ))
        .child(kv(
            "Network",
            "blocked (JVM proxies point at a closed loopback port)",
        ))
        .child(kv(
            "Working directory",
            "staging only; the instance is untouched until commit",
        ))
        .child(kv("Limits", "wall-clock cap and heap cap per processor"))
        .child(kv(
            "Outputs",
            "verified against the declared SHA-1 before commit",
        ))
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child("A JVM is not an OS sandbox. Denying leaves the instance untouched."),
        );

    let footer = div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(widgets::small_action(
            "consent-deny",
            "Deny",
            Some(icons::X),
            theme::danger(),
            cx.listener(|this, _, _, cx| this.pack_deny_processors(cx)),
        ))
        .child(widgets::primary_button(
            "consent-allow",
            "Allow once",
            Some(icons::CHECK),
            false,
            cx.listener(|this, _, _, cx| this.pack_allow_processors(cx)),
        ))
        .into_any_element();

    modal_shell(
        "pack-consent-modal",
        "Allow installer processors?",
        "Forge and NeoForge installers run Java programs described by the pack.",
        560.,
        body.into_any_element(),
        Some(footer),
        cx,
    )
}

fn export_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(export) = &app.state.pack_export else {
        return div().into_any_element();
    };
    let focused = app.focus == Focus::Pack(PackField::ExportDestination);
    let caret = focused && app.caret_on;
    let mut body = div().flex().flex_col().gap(px(12.));

    let mut formats = div()
        .flex()
        .items_center()
        .gap(px(5.))
        .child(caption("FORMAT"));
    for (id, label) in [
        ("native", "native"),
        ("mrpack", "Modrinth"),
        ("curseforge", "CurseForge"),
        ("prism", "Prism"),
        ("packwiz", "Packwiz"),
    ] {
        let active = export.format == id;
        formats = formats.child(widgets::chip_tab(
            format!("export-{id}"),
            label,
            active,
            cx.listener(move |this, _, _, cx| this.pack_set_export_format(id, cx)),
        ));
    }
    body = body.child(formats);
    body = body.child(widgets::text_field(
        "export-destination",
        "Destination folder",
        &export.destination,
        r"C:\Users\you\Desktop\pack-export",
        focused,
        caret,
        true,
        true,
        cx.listener(|this, _, _, cx| {
            this.focus = Focus::Pack(PackField::ExportDestination);
            cx.notify();
        }),
    ));
    body = body.child(widgets::toggle_row(
        "export-fail-on-loss",
        "Fail on loss",
        "Reject the export instead of writing an approximation.",
        export.fail_on_loss,
        cx.listener(|this, _, _, cx| {
            if let Some(export) = this.state.pack_export.as_mut() {
                export.fail_on_loss = !export.fail_on_loss;
                export.preview = None;
            }
            cx.notify();
        }),
    ));

    body = body.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(widgets::small_action(
                "export-preview",
                "Preview loss",
                Some(icons::SEARCH),
                theme::subtle(),
                cx.listener(|this, _, _, cx| this.pack_export_preview(cx)),
            ))
            .when(export.running, |el| {
                el.child(widgets::loading_strip("building"))
            }),
    );

    if let Some(error) = &export.error {
        body = body.child(widgets::error_note(error));
    }
    if let Some(preview) = &export.preview {
        body = body.child(export_preview_panel(preview));
    }
    if let Some(saved) = &export.saved {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::success())
                .child(widgets::icon_svg(icons::CHECK, 12., theme::success()))
                .child(format!("Written to {saved}")),
        );
    }

    let footer = div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(widgets::small_action(
            "export-close",
            "Close",
            None,
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.pack_close_export(cx)),
        ))
        .child(widgets::primary_button(
            "export-save",
            "Export",
            Some(icons::DOWNLOAD),
            export.running,
            cx.listener(|this, _, _, cx| this.pack_export_save(cx)),
        ))
        .into_any_element();

    modal_shell(
        "pack-export-modal",
        "Export pack",
        &format!("{} · {}", export.instance_name, export.instance_id),
        640.,
        body.into_any_element(),
        Some(footer),
        cx,
    )
}

fn export_preview_panel(preview: &crate::app_state::PackExportPreview) -> AnyElement {
    let color = match preview.loss_level.as_str() {
        "exact" => theme::success(),
        "approximate" => theme::warning(),
        _ => theme::danger(),
    };
    let mut panel = div()
        .p(px(11.))
        .rounded(px(theme::R_MD))
        .bg(theme::bg().opacity(0.4))
        .border_1()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(caption("LOSS REPORT"))
                .child(chip_text(
                    preview.loss_level.clone(),
                    color,
                    if preview.lossless {
                        theme::moss_wash()
                    } else {
                        theme::gold_wash()
                    },
                )),
        )
        .child(kv("Format", preview.format.clone()))
        .child(kv(
            "Size",
            if preview.size > 0 {
                format_bytes(preview.size)
            } else {
                "written to the destination".to_owned()
            },
        ));
    for entry in preview.entries.iter().take(10) {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(if entry.level == "exact" {
                    theme::muted()
                } else {
                    theme::warning()
                })
                .child(format!(
                    "{}: {}",
                    entry
                        .path
                        .clone()
                        .or(entry.field.clone())
                        .unwrap_or_default(),
                    entry.reason
                )),
        );
    }
    if preview.entries.len() > 10 {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(format!("and {} more entry(s)", preview.entries.len() - 10)),
        );
    }
    for warning in preview.warnings.iter().take(5) {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::warning())
                .child(warning.clone()),
        );
    }
    panel.into_any_element()
}

fn update_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(instance_id) = &app.pack_update_instance else {
        return div().into_any_element();
    };
    let Some(pack) = app
        .state
        .packs
        .iter()
        .find(|pack| &pack.instance_id == instance_id)
    else {
        return div().into_any_element();
    };
    let Some(update) = pack.update.as_ref() else {
        return div().into_any_element();
    };

    let body = div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(update_body(update));

    let footer = div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(widgets::small_action(
            "update-close",
            "Close",
            None,
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.close_pack_overlay(cx)),
        ))
        .child(widgets::primary_button(
            "update-apply",
            "Apply update",
            Some(icons::SYNC),
            false,
            cx.listener(|this, _, _, cx| this.pack_apply_update(cx)),
        ))
        .into_any_element();

    modal_shell(
        "pack-update-modal",
        "Update review",
        &format!("{} · {}", pack.name, pack.instance_id),
        640.,
        body.into_any_element(),
        Some(footer),
        cx,
    )
}

fn update_body(update: &PackUpdateRow) -> AnyElement {
    let mut body = div().flex().flex_col().gap(px(10.)).child(
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(theme::TEXT_BODY))
                    .font_family(theme::font_mono())
                    .text_color(theme::muted())
                    .child(update.current_version.clone()),
            )
            .child(widgets::icon_svg(
                icons::CHEVRON_RIGHT,
                12.,
                theme::subtle(),
            ))
            .child(
                div()
                    .text_size(px(theme::TEXT_BODY))
                    .font_family(theme::font_mono())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(update.target_version.clone()),
            )
            .child(chip_text(
                update
                    .channel
                    .clone()
                    .unwrap_or_else(|| "channel unchanged".to_owned()),
                theme::sky(),
                theme::sky_wash(),
            ))
            .child(chip_text(
                update.status_line(),
                if update.conflicts > 0 {
                    theme::danger()
                } else if update.noop {
                    theme::success()
                } else {
                    theme::warning()
                },
                if update.conflicts > 0 {
                    theme::danger_wash()
                } else if update.noop {
                    theme::moss_wash()
                } else {
                    theme::gold_wash()
                },
            )),
    );

    body = body.child(
        div()
            .flex()
            .flex_wrap()
            .gap(px(18.))
            .child(stat(update.added.to_string(), "added", theme::success()))
            .child(stat(update.removed.to_string(), "removed", theme::danger()))
            .child(stat(
                update.updated.to_string(),
                "updated",
                theme::warning(),
            ))
            .child(stat(
                update.overrides_changed.to_string(),
                "overrides",
                theme::sky(),
            ))
            .child(stat(
                update.runtime_changes.to_string(),
                "runtime",
                theme::text(),
            ))
            .child(stat(
                format_bytes(update.download_bytes),
                "download",
                theme::text(),
            ))
            .child(stat(
                update.actions.to_string(),
                "file actions",
                theme::text(),
            )),
    );
    body = body.child(kv("Reference", update.reference.clone()));
    body = body.child(kv(
        "Conflicts",
        if update.conflicts == 0 {
            "none".to_owned()
        } else {
            format!(
                "{} path(s) need a decision before syncing",
                update.conflicts
            )
        },
    ));
    body = body.child(kv(
        "Text merges",
        if update.merges.is_empty() {
            "none".to_owned()
        } else {
            format!("{} file(s) will be three-way merged", update.merges.len())
        },
    ));

    if !update.conflict_paths.is_empty() {
        let mut list = div()
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::danger_wash())
            .border_1()
            .border_color(theme::danger().opacity(0.25))
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(caption("CONFLICTS"));
        for line in update.conflict_paths.iter().take(10) {
            list = list.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::danger())
                    .child(line.clone()),
            );
        }
        body = body.child(list);
    }

    if !update.merges.is_empty() {
        let mut list = div()
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::sky_wash())
            .border_1()
            .border_color(theme::sky().opacity(0.22))
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(caption("THREE-WAY MERGES"));
        for line in update.merges.iter().take(10) {
            list = list.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::sky())
                    .child(line.clone()),
            );
        }
        body = body.child(list);
    }

    if !update.breaking.is_empty() {
        let mut list = div()
            .p(px(10.))
            .rounded(px(theme::R_MD))
            .bg(theme::danger_wash())
            .border_1()
            .border_color(theme::danger().opacity(0.25))
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(caption("BREAKING"));
        for line in update.breaking.iter().take(10) {
            list = list.child(
                div()
                    .text_size(px(theme::TEXT_MICRO))
                    .text_color(theme::danger())
                    .child(line.clone()),
            );
        }
        body = body.child(list);
    }

    if update.conflicts > 0 {
        body = body.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(
                    "Sync refuses to start while any conflict is unresolved; resolve them in the \
                     instance files first.",
                ),
        );
    }

    body.into_any_element()
}

fn fork_modal(app: &LauncherApp, cx: &mut Context<LauncherApp>) -> AnyElement {
    let Some(fork) = &app.state.pack_fork else {
        return div().into_any_element();
    };
    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(fork_form(app, fork, cx));

    if let Some(error) = &fork.error {
        body = body.child(widgets::error_note(error));
    }
    if let Some(comparison) = &fork.comparison {
        body = body.child(fork_comparison(comparison));
    }
    if fork.running {
        body = body.child(widgets::loading_strip("talking to the upstream repository"));
    }

    let footer = div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(widgets::small_action(
            "fork-close",
            "Close",
            None,
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.pack_close_fork(cx)),
        ))
        .child(widgets::small_action(
            "fork-follow",
            "Follow upstream",
            Some(icons::GLOBE),
            theme::sky(),
            cx.listener(|this, _, _, cx| this.pack_attach_upstream(cx)),
        ))
        .child(widgets::primary_button(
            "fork-clone",
            "Fork instance",
            Some(icons::FORK),
            fork.running,
            cx.listener(|this, _, _, cx| this.pack_fork_clone(cx)),
        ))
        .into_any_element();

    modal_shell(
        "pack-fork-modal",
        "Fork and compare",
        &format!("{} · {}", fork.instance_name, fork.instance_id),
        640.,
        body.into_any_element(),
        Some(footer),
        cx,
    )
}

fn fork_form(app: &LauncherApp, fork: &PackForkDraft, cx: &mut Context<LauncherApp>) -> AnyElement {
    let focused = |field: PackField| app.focus == Focus::Pack(field);
    let caret = app.caret_on;
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(widgets::text_field(
            "fork-upstream",
            "Upstream Git URL",
            &fork.upstream,
            "https://github.com/team/pack.git",
            focused(PackField::ForkUpstream),
            focused(PackField::ForkUpstream) && caret,
            true,
            true,
            cx.listener(|this, _, _, cx| {
                this.focus = Focus::Pack(PackField::ForkUpstream);
                cx.notify();
            }),
        ))
        .child(
            div()
                .flex()
                .gap(px(10.))
                .child(div().flex_1().child(widgets::text_field(
                    "fork-branch",
                    "Branch",
                    &fork.branch,
                    "main (remote HEAD)",
                    focused(PackField::ForkBranch),
                    focused(PackField::ForkBranch) && caret,
                    true,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::Pack(PackField::ForkBranch);
                        cx.notify();
                    }),
                )))
                .child(div().flex_1().child(widgets::text_field(
                    "fork-name",
                    "Fork name",
                    &fork.new_name,
                    "My fork",
                    focused(PackField::ForkName),
                    focused(PackField::ForkName) && caret,
                    false,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.focus = Focus::Pack(PackField::ForkName);
                        cx.notify();
                    }),
                ))),
        )
        .child(widgets::small_action(
            "fork-compare",
            "Compare only",
            Some(icons::SEARCH),
            theme::subtle(),
            cx.listener(|this, _, _, cx| this.pack_fork_compare(cx)),
        ))
        .into_any_element()
}

fn fork_comparison(comparison: &launcher_api::PackForkComparison) -> AnyElement {
    let mut panel = div()
        .p(px(11.))
        .rounded(px(theme::R_MD))
        .bg(theme::bg().opacity(0.4))
        .border_1()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(caption("UPSTREAM COMPARISON"))
                .child(chip_text(
                    if comparison.equivalent {
                        "identical locks"
                    } else {
                        "different content"
                    },
                    if comparison.equivalent {
                        theme::success()
                    } else {
                        theme::warning()
                    },
                    if comparison.equivalent {
                        theme::moss_wash()
                    } else {
                        theme::gold_wash()
                    },
                )),
        )
        .child(kv("Commit", comparison.commit.clone()))
        .child(kv(
            "Local digest",
            format!(
                "{}…",
                comparison.local_digest.chars().take(20).collect::<String>()
            ),
        ))
        .child(kv(
            "Upstream digest",
            format!(
                "{}…",
                comparison
                    .upstream_digest
                    .chars()
                    .take(20)
                    .collect::<String>()
            ),
        ))
        .child(
            div()
                .flex()
                .gap(px(18.))
                .child(stat(
                    comparison.added_artifacts.to_string(),
                    "only here",
                    theme::success(),
                ))
                .child(stat(
                    comparison.removed_artifacts.to_string(),
                    "only upstream",
                    theme::warning(),
                ))
                .child(stat(
                    comparison.changed_artifacts.to_string(),
                    "changed",
                    theme::sky(),
                ))
                .child(stat(
                    comparison.changed_overrides.to_string(),
                    "overrides",
                    theme::text(),
                )),
        );

    for line in comparison.changelog.iter().take(12) {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::muted())
                .child(format!("· {line}")),
        );
    }
    if comparison.changelog.len() > 12 {
        panel = panel.child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(format!("and {} more", comparison.changelog.len() - 12)),
        );
    }
    panel.into_any_element()
}

// ---- shared bits ---------------------------------------------------------

fn caption(text: &str) -> AnyElement {
    div()
        .flex_none()
        .text_size(px(theme::TEXT_MICRO))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::subtle())
        .child(text.to_uppercase())
        .into_any_element()
}

fn chip_text(text: impl Into<gpui::SharedString>, color: Rgba, wash: Rgba) -> AnyElement {
    widgets::chip(text, color, wash).into_any_element()
}

fn kv(label: &str, value: impl Into<gpui::SharedString>) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .child(
            div()
                .flex_none()
                .w(px(96.))
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme::TEXT_SMALL))
                .text_color(theme::muted())
                .child(value.into()),
        )
        .into_any_element()
}

fn stat(value: impl Into<gpui::SharedString>, label: &str, color: Rgba) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .text_size(px(theme::TEXT_BODY + 1.))
                .line_height(px(17.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(value.into()),
        )
        .child(
            div()
                .text_size(px(theme::TEXT_MICRO))
                .text_color(theme::subtle())
                .child(label.to_string()),
        )
        .into_any_element()
}

fn source_color(source: PackSource) -> Rgba {
    match source {
        PackSource::Modrinth => theme::success(),
        PackSource::CurseForge => theme::warning(),
        PackSource::Other => theme::sky(),
    }
}

fn source_wash(source: PackSource) -> Rgba {
    match source {
        PackSource::Modrinth => theme::moss_wash(),
        PackSource::CurseForge => theme::gold_wash(),
        PackSource::Other => theme::sky_wash(),
    }
}
