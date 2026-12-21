//! The interface language. The locale is set once at startup, before any
//! text is made: a change in the settings applies on the next launch, as
//! text already on screen (field hints, menus, open tabs) would otherwise
//! stay in the old language.
//!
//! One locale covers this app's text, the driver's and store's messages,
//! and the components' own: they all use the same `rust-i18n`.

use gpui_kit::SharedString;
use rust_i18n::t;
use serde::{Deserialize, Serialize};

/// The language chosen in the settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    /// The first language in the system's preferences that the app has.
    #[default]
    System,
    TraditionalChinese,
    English,
}

impl Language {
    pub const ALL: [Language; 3] = [
        Language::System,
        Language::TraditionalChinese,
        Language::English,
    ];

    /// Each language is named in itself, so it can be found from any.
    pub fn title(self) -> SharedString {
        match self {
            Language::System => t!("language.system").into(),
            Language::TraditionalChinese => "繁體中文".into(),
            Language::English => "English".into(),
        }
    }

    /// The locale the interface shows.
    pub fn locale(self) -> &'static str {
        match self {
            Language::System => system_locale(sys_locale::get_locales()),
            Language::TraditionalChinese => "zh-TW",
            Language::English => "en",
        }
    }

    /// Show the interface in this language from now on.
    pub fn apply(self) {
        rust_i18n::set_locale(self.locale());
    }
}

/// The locale for the system's preferred languages, most preferred first:
/// the first one the app has, or English.
fn system_locale(preferred: impl IntoIterator<Item = String>) -> &'static str {
    preferred
        .into_iter()
        .find_map(|tag| supported(&tag))
        .unwrap_or("en")
}

/// The app's locale for a BCP 47 tag such as `zh-Hant-TW`, `zh_TW` or
/// `en-US`. Chinese counts as traditional when its script is Hant, or, with
/// no script, when its region is Taiwan, Hong Kong or Macau. Simplified
/// Chinese is not offered: a later preference, or English, is used.
fn supported(tag: &str) -> Option<&'static str> {
    let tag = tag.replace('_', "-").to_ascii_lowercase();
    let mut parts = tag.split(['-', '.', '@']);
    match parts.next()? {
        "en" => Some("en"),
        "zh" => {
            let rest: Vec<&str> = parts.collect();
            let traditional = if rest.contains(&"hant") {
                true
            } else if rest.contains(&"hans") {
                false
            } else {
                rest.iter().any(|part| matches!(*part, "tw" | "hk" | "mo"))
            };
            traditional.then_some("zh-TW")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locale_for(tags: &[&str]) -> &'static str {
        system_locale(tags.iter().map(|tag| tag.to_string()))
    }

    #[test]
    fn traditional_chinese_is_recognised_by_script_or_region() {
        for tag in [
            "zh-Hant-TW",
            "zh-TW",
            "zh_TW.UTF-8",
            "zh-Hant",
            "zh-HK",
            "zh-Hant-US",
        ] {
            assert_eq!(locale_for(&[tag]), "zh-TW", "{tag}");
        }
    }

    #[test]
    fn other_languages_fall_through_to_a_later_preference_or_english() {
        assert_eq!(locale_for(&["zh-Hans-CN", "zh-Hant-TW"]), "zh-TW");
        assert_eq!(locale_for(&["ja-JP", "en-GB"]), "en");
        assert_eq!(locale_for(&["zh-CN"]), "en");
        assert_eq!(locale_for(&["fr-FR"]), "en");
        assert_eq!(locale_for(&[]), "en");
    }

    #[test]
    fn languages_are_saved_by_name() {
        assert_eq!(
            serde_json::to_string(&Language::TraditionalChinese).unwrap(),
            "\"traditional_chinese\""
        );
    }
}
