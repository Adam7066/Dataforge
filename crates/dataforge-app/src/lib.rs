//! The Dataforge desktop app. `main.rs` opens the window; everything it shows
//! lives here so UI integration tests can drive the production views.

/// The platform's primary shortcut modifier followed by `keys`: `cmd-…` on
/// macOS, `ctrl-…` elsewhere. GPUI's `secondary-` prefix needs the target OS
/// passed in, which `KeyBinding::new` does not do.
#[macro_export]
macro_rules! shortcut {
    ($keys:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $keys)
        } else {
            concat!("ctrl-", $keys)
        }
    };
}

pub mod app_menu;
pub mod assets;
mod catalog;
mod completion;
mod connection_dialog;
pub mod connections;
mod history;
mod inspector;
mod navigator;
mod palette;
mod password_prompt;
mod plan_view;
pub mod query_view;
mod result_grid;
pub mod runtime;
mod saved_queries;
pub mod settings;
mod table_view;
pub mod workspace;
