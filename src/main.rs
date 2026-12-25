#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use gpui_kit::{App, AppContext as _, Bounds, px, size};
use rustduck::ui::{
    RustduckAssets,
    workspace::{
        RustduckWorkspace, configure_app_lifecycle, preferred_app_quit_mode,
        register_main_window_close_quit, register_workspace_menu_actions,
        workspace_window_options,
    },
};

pub fn configure_native_child_hosting_env() {
    #[cfg(target_os = "windows")]
    {
        // Disable DirectComposition topmost visual so embedded Win32 child HWNDs
        // (SysListView32) render cleanly inside the GPUI SwapChain window.
        // SAFETY: Called once at process startup on the main thread before spawning worker threads.
        unsafe {
            std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1");
        }
    }
}

fn main() {
    // Self-update helper mode (`--apply-update ...`): swap in the staged update, relaunch, exit.
    // Must run before any UI/runtime initialization.
    if let Some(code) = rustduck_updater::apply::try_run_from_env() {
        std::process::exit(code);
    }

    configure_native_child_hosting_env();
    let app = gpui_kit::application()
        .with_assets(RustduckAssets)
        .with_quit_mode(preferred_app_quit_mode());

    app.run(move |cx: &mut App| {
        gpui_kit::init(cx);
        configure_app_lifecycle(cx);
        cx.activate(true);

        let bounds = Bounds::centered(None, size(px(1360.0), px(860.0)), cx);
        let window_options = workspace_window_options(bounds);

        let open_task = gpui_kit::open_window(window_options, cx, |window, cx| {
            register_main_window_close_quit(window.window_handle(), cx);
            window.activate_window();
            let ws_entity = cx.new(|cx| RustduckWorkspace::new(window, cx));
            register_workspace_menu_actions(ws_entity.downgrade(), cx);
            ws_entity
        });
        cx.spawn(async move |_| {
            open_task.await.expect("Failed to open Rustduck window");
        })
        .detach();
    });
}
