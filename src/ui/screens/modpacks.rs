//! modpacks: the curated catalog, install straight into an instance.

use gpui::{
    AnyElement, Context, FontWeight, div, linear_color_stop, linear_gradient, prelude::*, px, rgba,
};

use crate::app::LauncherApp;
use crate::icons;
use crate::service::Modpack;
use crate::theme;
use crate::ui::screens::grid_cols_for_packs;
use crate::ui::widgets;

pub fn render(app: &LauncherApp, cols: usize, cx: &mut Context<LauncherApp>) -> AnyElement {
    let packs = app.modpacks();
    let installed = packs.iter().filter(|p| app.pack_installed(p)).count();
    let mods: u32 = packs.iter().map(|p| p.mods).sum();

    widgets::page("modpacks-scroll")
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(30.))
                .px(px(4.))
                .child(widgets::stat(
                    packs.len().to_string(),
                    "packs in catalog",
                    theme::text(),
                ))
                .child(widgets::stat(
                    installed.to_string(),
                    "installed",
                    if installed > 0 {
                        theme::moss()
                    } else {
                        theme::text_dim()
                    },
                ))
                .child(widgets::stat(
                    mods.to_string(),
                    "mods packaged",
                    theme::text_dim(),
                )),
        )
        .child(widgets::section(
            "CURATED PACKS",
            Some("installs as a new instance, then syncs".into()),
        ))
        .child(
            div()
                .grid()
                .flex_none()
                .grid_cols(grid_cols_for_packs(cols).max(1) as u16)
                .gap(px(14.))
                .children(
                    packs
                        .iter()
                        .map(|pack| pack_card(app, pack, cx))
                        .collect::<Vec<_>>(),
                ),
        )
        .into_any_element()
}

fn pack_card(app: &LauncherApp, pack: &Modpack, cx: &mut Context<LauncherApp>) -> AnyElement {
    let installed = app.pack_installed(pack);
    let voxel = icons::voxel_layers(pack.accent, pack.variant);
    let id = pack.id.clone();
    let repo = pack.repo.clone();

    let wash = rgba((pack.accent << 8) | 0x20);
    let soft = rgba((pack.accent << 8) | 0x08);

    div()
        .id(format!("pack-{}", pack.id))
        .flex()
        .flex_col()
        .h(px(206.))
        .rounded(px(10.))
        .bg(theme::raised())
        .border_1()
        .border_color(if installed {
            theme::moss().opacity(0.55)
        } else {
            theme::line()
        })
        .overflow_hidden()
        .hover(|s| s.bg(theme::raised_hover()))
        .child(
            div()
                .relative()
                .flex_none()
                .h(px(76.))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(linear_gradient(
                    180.,
                    linear_color_stop(wash, 0.),
                    linear_color_stop(soft, 1.),
                ))
                .border_b_1()
                .border_color(theme::line_soft())
                .child(widgets::voxel_icon(&voxel, 46.))
                .when(installed, |el| {
                    el.child(
                        div()
                            .absolute()
                            .top(px(8.))
                            .right(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .h(px(18.))
                            .px(px(6.))
                            .rounded(px(4.))
                            .bg(theme::ink().opacity(0.72))
                            .border_1()
                            .border_color(theme::white_08())
                            .child(widgets::dot(theme::moss(), 5.))
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::moss())
                                    .child("installed"),
                            ),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .gap(px(3.))
                .p(px(11.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .truncate()
                        .child(pack.name.clone()),
                )
                .child(
                    div()
                        .h(px(26.))
                        .overflow_hidden()
                        .text_size(px(10.5))
                        .text_color(theme::text_faint())
                        .child(pack.blurb.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(widgets::chip(
                            format!("MC {}", pack.mc_version),
                            theme::text_dim(),
                            theme::white_04(),
                        ))
                        .child(widgets::chip(
                            format!("{} mods", pack.mods),
                            theme::text_dim(),
                            theme::white_04(),
                        ))
                        .child(widgets::chip(
                            format!("{:.1} GB", pack.size_mb as f32 / 1024.),
                            theme::text_faint(),
                            theme::white_04(),
                        )),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(if installed {
                            widgets::chip("In library", theme::moss(), theme::moss_wash())
                                .into_any_element()
                        } else {
                            widgets::small_action(
                                format!("pack-install-{}", id),
                                "Install",
                                Some(icons::DOWNLOAD),
                                theme::moss(),
                                cx.listener(move |this, _, window, cx| {
                                    this.install_pack(id.clone(), window, cx)
                                }),
                            )
                        })
                        .child(widgets::icon_button(
                            format!("pack-repo-{}", pack.id),
                            icons::EXTERNAL,
                            13.,
                            theme::text_faint(),
                            cx.listener(move |this, _, window, cx| {
                                this.show_toast(
                                    format!("Opening {repo}"),
                                    crate::app::ToastTone::Info,
                                    window,
                                    cx,
                                )
                            }),
                        )),
                ),
        )
        .into_any_element()
}
