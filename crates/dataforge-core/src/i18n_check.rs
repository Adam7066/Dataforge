//! Checks of the translation tables, for the tests of each crate with
//! interface text. Every `t!("key")` in a crate's source must have the key
//! in every locale, with the same `%{placeholders}`, and a table holds no
//! key the source does not use.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The locales every key is translated into.
pub const LOCALES: [&str; 2] = ["en", "zh-TW"];

/// What is wrong with the translations of the source under `src`, given
/// each locale's `(key, text)` pairs; empty when nothing is.
pub fn problems(src: &Path, messages: impl Fn(&str) -> Vec<(String, String)>) -> Vec<String> {
    let used = keys_used(src);
    let tables: BTreeMap<&str, BTreeMap<String, String>> = LOCALES
        .iter()
        .map(|locale| (*locale, messages(locale).into_iter().collect()))
        .collect();
    let mut problems = Vec::new();
    for (locale, table) in &tables {
        for key in &used {
            if !table.contains_key(key) {
                problems.push(format!("{locale}: missing {key}"));
            }
        }
        for key in table.keys() {
            if !used.contains(key) {
                problems.push(format!("{locale}: {key} is not used"));
            }
        }
    }
    let (first, rest) = LOCALES.split_first().expect("locales");
    for (key, text) in &tables[first] {
        for locale in rest {
            if let Some(other) = tables[locale].get(key)
                && placeholders(text) != placeholders(other)
            {
                problems.push(format!(
                    "{key}: {first} and {locale} have different placeholders"
                ));
            }
        }
    }
    problems
}

/// The keys of the `t!("…")` calls in the `.rs` files under `dir`.
pub fn keys_used(dir: &Path) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                keys.extend(keys_in(&text));
            }
        }
    }
    keys
}

fn keys_in(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("t!(") {
        let before = rest[..at].chars().next_back();
        rest = &rest[at + 3..];
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let args = rest.trim_start();
        if let Some(quoted) = args.strip_prefix('"')
            && let Some(end) = quoted.find('"')
        {
            keys.push(quoted[..end].to_owned());
        }
    }
    keys
}

fn placeholders(text: &str) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    let mut rest = text;
    while let Some(at) = rest.find("%{") {
        rest = &rest[at + 2..];
        if let Some(end) = rest.find('}') {
            names.insert(&rest[..end]);
            rest = &rest[end + 1..];
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_found_in_calls_only() {
        let text = r#"
            let a = t!("app.save");
            let b = t!(
                "app.rows",
                count = n
            );
            let c = rust_i18n::t!("app.full");
            let d = not_t!("app.other");
        "#;
        assert_eq!(keys_in(text), ["app.save", "app.rows", "app.full"]);
    }

    #[test]
    fn placeholders_are_named_in_percent_braces() {
        let names = placeholders("已刪除 %{count} 列，%{table}");
        assert_eq!(names, BTreeSet::from(["count", "table"]));
    }
}
