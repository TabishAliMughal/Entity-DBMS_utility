#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod admin_tab;
mod badge;
mod change;
mod charts;
mod complete;
mod config_file;
mod connection;
mod data;
mod data_tab;
mod designer;
mod diagram_view;
mod export_wizard;
mod finder;
mod grid;
mod import_wizard;
mod instance;
mod menus;
mod object_editor;
mod objects;
mod plan;
mod query;
mod shell;
mod structure;
mod system;
mod theme;
mod tool;
mod tx;
mod watchdog;
mod workbench;

use std::sync::OnceLock;

use gpui_kit::component::{Icon, TitleBar};
use gpui_kit::*;

/// The drivers need tokio; GPUI runs its own executor and awaits their tasks.
pub fn rt() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    // Failing to start threads leaves nothing to run the app with.
    #[allow(clippy::expect_used)]
    RUNTIME.get_or_init(|| tokio::runtime::Runtime::new().expect("cannot start the async runtime"))
}

/// The window title, the title bar's and About's.
pub const NAME: &str = "Entity DBMS";

pub fn icon(name: &str) -> Icon {
    Icon::empty().path(format!("icons/{name}.svg"))
}

fn main() {
    data::migrate();
    // Held until the app ends.
    let Some(_lock) = instance::claim(&data::dir()) else {
        instance::raise(&data::dir());
        return;
    };
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        data::log(&info.to_string());
        report(info);
    }));
    data::log(concat!("started ", env!("CARGO_PKG_VERSION")));
    // Pools spawn their cleanup when they are dropped, which can happen on the UI thread.
    let _runtime = rt().enter();
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(|cx| {
        gpui_kit::init(cx);
        shell::bind_keys(cx);
        watchdog::start(cx);
        menus::load(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1360.), px(860.)), cx)),
            window_min_size: Some(size(px(900.), px(560.))),
            ..TitleBar::window_options()
        };
        gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| shell::Shell::new(window, cx)))
            .detach_and_log_err(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}
