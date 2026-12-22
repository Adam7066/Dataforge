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

// The interface text, English and Traditional Chinese; see `language`.
rust_i18n::i18n!("locales", fallback = "en");

pub mod about;
pub mod app_menu;
pub mod assets;
mod catalog;
mod completion;
mod connection_dialog;
pub mod connections;
mod export;
mod export_dialog;
mod history;
mod inspector;
pub mod language;
pub mod logging;
mod navigator;
mod palette;
mod password_prompt;
mod plan_view;
pub mod query_view;
mod result_grid;
pub mod runtime;
mod saved_queries;
pub mod settings;
mod table_edit;
mod table_view;
pub mod workspace;

#[cfg(test)]
mod i18n_tests {
    #[test]
    fn every_text_is_translated() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let problems = dataforge_core::i18n_check::problems(&src, |locale| {
            crate::_rust_i18n_backend()
                .messages_for_locale(locale)
                .unwrap_or_default()
                .into_iter()
                .map(|(key, text)| (key.into_owned(), text.into_owned()))
                .collect()
        });
        assert!(problems.is_empty(), "{problems:#?}");
    }
}
