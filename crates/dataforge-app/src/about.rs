//! The About dialog: the version, and what a problem report needs.

use std::sync::{Arc, OnceLock};

use gpui_kit::component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    notification::Notification,
    v_flex,
};
use gpui_kit::*;
use rust_i18n::t;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The platform as people name it, then the CPU architecture.
fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    };
    format!("{os} · {}", std::env::consts::ARCH)
}

/// One line to paste into a problem report.
pub fn version_info() -> String {
    format!("Dataforge {VERSION} ({})", platform())
}

fn icon() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../../packaging/icons/dataforge.png").to_vec(),
        ))
    })
    .clone()
}

pub fn open(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog, window, cx| {
        let rem = window.rem_size();
        dialog
            .w(rem * 24.)
            .child(
                v_flex()
                    .items_center()
                    .gap_1()
                    .pt_2()
                    .child(img(icon()).size(rem * 4.).mb_2())
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Dataforge"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .child(t!("about.version", version = VERSION).to_string()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(platform()),
                    ),
            )
            .footer(
                DialogFooter::new().child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            Button::new("about-copy")
                                .ghost()
                                .label(t!("about.copy"))
                                .on_click(|_, window, cx| {
                                    cx.write_to_clipboard(
                                        ClipboardItem::new_string(version_info()),
                                    );
                                    window.push_notification(
                                        Notification::success(t!("about.copied")),
                                        cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("about-logs")
                                .ghost()
                                .label(t!("about.logs"))
                                .on_click(|_, _, cx| show_logs(cx)),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("about-done")
                                .primary()
                                .label(t!("about.done"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                ),
            )
    });
}

/// Opens the log folder in the file manager, making it first if nothing has
/// been logged yet.
fn show_logs(cx: &mut App) {
    let Some(dir) = crate::logging::log_dir() else {
        return;
    };
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!("making the log folder: {err}");
        return;
    }
    cx.open_with_system(&dir);
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_info_names_the_version_and_platform() {
        let info = super::version_info();
        assert!(
            info.starts_with(&format!("Dataforge {} (", super::VERSION)),
            "{info}"
        );
        assert!(info.contains(std::env::consts::ARCH), "{info}");
    }
}
