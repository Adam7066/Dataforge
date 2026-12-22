// Release builds on Windows are GUI apps: no console window behind them.
// Debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use gpui_kit::*;
use rust_i18n::t;

// The same tables as the library's, for the text made here.
rust_i18n::i18n!("locales", fallback = "en");

use std::sync::Arc;

use dataforge_app::{
    app_menu, assets, connections::Connections, runtime, settings, workspace, workspace::Workspace,
};
use dataforge_store::{KeyringSecrets, MemorySecrets, SecretStore, Store};
use gpui_kit::component::{WindowExt as _, notification::Notification};

fn main() {
    dataforge_app::logging::init();
    runtime::init();
    let (store, store_error) = open_store();
    // Before any text is made, the components' own included.
    settings::saved_language(&store).apply();
    let secrets = secret_store();

    gpui_kit::application()
        .with_assets(assets::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            #[cfg(target_os = "macos")]
            set_dock_icon();
            workspace::init(cx);
            app_menu::init(cx);
            settings::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let scale = f32::from(settings::get(cx).interface_scale) / 100.;
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1280.), px(800.)),
                    cx,
                ))),
                // Narrow enough to sit beside another window, wide enough for
                // the table toolbar with unsaved changes, in English, once
                // both side panels are folded away; at the interface scale
                // saved when the app starts.
                window_min_size: Some(size(px(960. * scale), px(600. * scale))),
                // Wayland matches the window to dataforge.desktop by this.
                app_id: Some("dataforge".into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Dataforge".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let connections = cx.new(|cx| Connections::new(store, secrets, cx));
            gpui_kit::open_window(options, cx, move |window, cx| {
                if let Some(err) = store_error {
                    window.push_notification(
                        Notification::error(t!("main.store_error.message", error = err))
                            .title(t!("main.store_error.title"))
                            .autohide(false),
                        cx,
                    );
                }
                cx.new(|cx| Workspace::new(connections, window, cx))
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}

/// The settings store. `DATAFORGE_STORE` points it at another file, e.g. for
/// screenshots or experiments that must not touch real settings. If the file
/// cannot be opened the app still starts, on an in-memory store.
fn open_store() -> (Store, Option<String>) {
    let opened = match std::env::var_os("DATAFORGE_STORE") {
        Some(path) => Store::open(std::path::Path::new(&path)),
        None => Store::open_default(),
    };
    match opened {
        Ok(store) => (store, None),
        Err(err) => {
            tracing::error!("opening settings store: {err}");
            let store = Store::open_in_memory().expect("in-memory SQLite always opens");
            (store, Some(err.to_string()))
        }
    }
}

/// The OS keyring, or memory when `DATAFORGE_SECRETS=memory`.
fn secret_store() -> Arc<dyn SecretStore> {
    match std::env::var("DATAFORGE_SECRETS").as_deref() {
        Ok("memory") => Arc::new(MemorySecrets::default()),
        _ => Arc::new(KeyringSecrets),
    }
}

/// The Dock shows a bundle's icon from Info.plist; a bare binary (cargo run)
/// has none, so set it from the same artwork.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AllocAnyThread as _, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(include_bytes!("../../../packaging/icons/dataforge.png"));
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    let app = NSApplication::sharedApplication(main_thread);
    // SAFETY: called on the main thread with a valid image.
    unsafe { app.setApplicationIconImage(Some(&image)) };
}
