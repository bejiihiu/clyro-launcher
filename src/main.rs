// clyro launcher (CL) — native gpui port of the stitch mockup.
//
// дизайн не 1-в-1 с макетом: фиолетовый AI-слоп заменён на тёмный лес + мох,
// зато структура, данные и сценарии те же. вся логика ходит через
// `service::LauncherService`, так что мок меняется на настоящий git/процесс
// без переписывания ui.
//
// mingw-линкер ругается «multiple non-default manifests» — это он мержит
// манифест gpui со своим, на работу не влияет
#![allow(linker_messages)]

mod app;
mod auth;
mod icons;
mod service;
mod theme;
mod ui;

use app::LauncherApp;
use gpui::{
    App, Bounds, Context, Window, WindowBounds, WindowOptions, div, point, prelude::*, px, size,
};
use gpui_platform::application;

impl Render for LauncherApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content_w = ui::content::content_width(window, self.details_open);
        let cols = ui::content::grid_cols(content_w);

        // gpui hands us the viewport in logical pixels and scales the scene when
        // painting, so lay the shell out in that same logical space.
        let viewport = window.viewport_size();
        let root_w = f32::from(viewport.width);
        let root_h = f32::from(viewport.height);

        div()
            .flex()
            .flex_col()
            .w(px(root_w))
            .h(px(root_h))
            .bg(theme::ink())
            .text_color(theme::text())
            .font_family(theme::font_ui())
            .child(ui::overlays::titlebar(self, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .child(ui::sidebar::sidebar(self, cx))
                    .child(ui::content::main_area(self, cols, content_w, cx))
                    .when(self.details_open && self.nav == app::Nav::Instances, |el| {
                        el.child(ui::details::details(self, cx))
                    }),
            )
            .when(self.filter_open, |el| {
                el.child(ui::overlays::filter_dropdown(self, cx))
            })
            .when(self.menu.is_some(), |el| {
                el.child(ui::overlays::context_menu(self, window, cx))
            })
            .when(self.modal.is_some(), |el| {
                el.child(ui::overlays::modal(self, cx))
            })
            .when(self.edit.is_some(), |el| {
                el.child(ui::overlays::edit_modal(self, cx))
            })
            .when(self.ms_login.is_some(), |el| {
                el.child(ui::overlays::microsoft_modal(self, cx))
            })
            .child(ui::overlays::toast(self, cx))
    }
}

fn main() {
    // the embedded manifest leaves the process dpi-unaware on this toolchain, so
    // windows get virtualized and the renderer/input end up in different spaces.
    // the per-thread override still works and is honored by windows created on
    // this thread, which is exactly what we need.
    #[cfg(target_os = "windows")]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetThreadDpiAwarenessContext(ctx: isize) -> isize;
        }
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        unsafe {
            let _ = SetThreadDpiAwarenessContext(-4);
        }
    }

    application().run(|cx: &mut App| {
        // gpui already reports display bounds in the same space it wants for
        // window bounds on windows, so don't second-guess it with the dpi.
        let visible = cx
            .primary_display()
            .map(|d| d.visible_bounds())
            .unwrap_or_else(|| Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.))));

        let width = f32::from(visible.size.width) * 0.95;
        let height = f32::from(visible.size.height) * 0.95;
        let origin = point(
            visible.center().x - px(width) / 2.,
            visible.center().y - px(height) / 2.,
        );
        let min = size(px(880.), px(560.));

        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        origin,
                        size(px(width), px(height)),
                    ))),
                    window_min_size: Some(min),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("Clyro Launcher".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| LauncherApp::new(window, cx)),
            )
            .unwrap();

        let view = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        cx.observe_keystrokes(move |event, window, cx| {
            view.update(cx, |this, cx| this.handle_key(&event.keystroke, window, cx));
        })
        .detach();

        cx.activate(true);
    });
}
