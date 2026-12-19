//! App-wide preferences, kept in the local store and held as a global so any
//! view reads them without a handle. Changes apply at once: the theme
//! switches, the next query uses the new row limit, the next history entry
//! trims to the new count.

use std::sync::{Arc, Mutex};

use dataforge_store::Store;
use gpui_kit::component::{
    IndexPath, Theme, ThemeMode, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    form::{Field, Form},
    select::{Select, SelectEvent, SelectItem, SelectState},
};
use gpui_kit::*;
use serde::{Deserialize, Serialize};

use crate::result_grid::group_digits;

/// Store key for the settings.
const KEY: &str = "settings";

/// Row limits a query result can be set to.
pub const ROW_LIMITS: [usize; 4] = [1_000, 10_000, 50_000, 100_000];
/// History entry counts that can be kept.
pub const HISTORY_LIMITS: [usize; 4] = [1_000, 5_000, 10_000, 50_000];

/// Light or dark, or whichever the system uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    fn title(self) -> &'static str {
        match self {
            Appearance::System => "跟隨系統",
            Appearance::Light => "淺色",
            Appearance::Dark => "深色",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `None` until chosen here; earlier versions kept a dark switch in the
    /// window layout, which decides it until then.
    pub appearance: Option<Appearance>,
    /// Rows kept per query result; the server is stopped past this.
    pub row_limit: usize,
    /// History entries kept; older ones go when new ones arrive.
    pub history_limit: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: None,
            row_limit: 10_000,
            history_limit: 5_000,
        }
    }
}

impl Global for Settings {}

/// Read the settings from `store` into the global.
pub fn load(store: &Mutex<Store>, cx: &mut App) {
    let settings = match store.lock().unwrap().get_value(KEY) {
        Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_else(|err| {
            tracing::warn!("ignoring unreadable {KEY}: {err}");
            Settings::default()
        }),
        Ok(None) => Settings::default(),
        Err(err) => {
            tracing::error!("reading {KEY}: {err}");
            Settings::default()
        }
    };
    cx.set_global(settings);
}

pub fn get(cx: &App) -> Settings {
    cx.try_global::<Settings>().copied().unwrap_or_default()
}

/// The appearance in effect: the chosen one, or following the system.
pub fn appearance(cx: &App) -> Appearance {
    get(cx).appearance.unwrap_or_default()
}

/// Decide the appearance for a store that has not chosen one, from an older
/// version's dark switch. Not written until the user picks one.
pub fn migrate_appearance(was_dark: bool, cx: &mut App) {
    let mut settings = get(cx);
    if settings.appearance.is_none() {
        settings.appearance = Some(if was_dark {
            Appearance::Dark
        } else {
            Appearance::System
        });
        cx.set_global(settings);
    }
}

/// Switch the theme to match the appearance setting and, when it follows
/// the system, the window's current appearance.
pub fn apply_appearance(window: &mut Window, cx: &mut App) {
    match appearance(cx) {
        Appearance::System => Theme::sync_system_appearance(Some(window), cx),
        Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
}

/// Make `settings` current and write them off the UI thread.
fn set(settings: Settings, store: Arc<Mutex<Store>>, cx: &mut App) {
    cx.set_global(settings);
    cx.background_spawn(async move {
        let written = serde_json::to_string(&settings)
            .map_err(|err| err.to_string())
            .and_then(|json| {
                store
                    .lock()
                    .unwrap()
                    .set_value(KEY, &json)
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = written {
            tracing::error!("saving {KEY}: {err}");
        }
    })
    .detach();
}

/// One choice of a count, shown with digit grouping.
#[derive(Clone)]
struct Count {
    value: usize,
    title: SharedString,
}

impl Count {
    fn new(value: usize, unit: &str) -> Self {
        Self {
            value,
            title: format!("{} {unit}", group_digits(value as u64)).into(),
        }
    }
}

/// One appearance choice.
#[derive(Clone)]
struct AppearanceItem(Appearance);

impl SelectItem for AppearanceItem {
    type Value = Appearance;

    fn title(&self) -> SharedString {
        self.0.title().into()
    }

    fn value(&self) -> &Appearance {
        &self.0
    }
}

impl SelectItem for Count {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &usize {
        &self.value
    }
}

/// A select over `choices` with `current` picked; a value saved by an older
/// or newer version that is not a choice is offered as well.
fn count_select(
    choices: &[usize],
    current: usize,
    unit: &str,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SelectState<Vec<Count>>> {
    let mut values = choices.to_vec();
    if !values.contains(&current) {
        values.push(current);
        values.sort_unstable();
    }
    let index = values.iter().position(|value| *value == current);
    let items: Vec<Count> = values.into_iter().map(|v| Count::new(v, unit)).collect();
    cx.new(|cx| SelectState::new(items, index.map(IndexPath::new), window, cx))
}

/// The settings dialog.
pub struct SettingsForm {
    appearance: Entity<SelectState<Vec<AppearanceItem>>>,
    row_limit: Entity<SelectState<Vec<Count>>>,
    history_limit: Entity<SelectState<Vec<Count>>>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsForm {
    fn new(store: Arc<Mutex<Store>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = get(cx);
        let chosen = current.appearance.unwrap_or_default();
        let appearance = cx.new(|cx| {
            SelectState::new(
                Appearance::ALL.map(AppearanceItem).to_vec(),
                Appearance::ALL
                    .iter()
                    .position(|a| *a == chosen)
                    .map(IndexPath::new),
                window,
                cx,
            )
        });
        let appearance_store = store.clone();
        let theme = cx.subscribe_in(
            &appearance,
            window,
            move |_, _, event: &SelectEvent<_>, window, cx| {
                if let SelectEvent::Confirm(Some(appearance)) = event {
                    let settings = Settings {
                        appearance: Some(*appearance),
                        ..get(cx)
                    };
                    set(settings, appearance_store.clone(), cx);
                    apply_appearance(window, cx);
                }
            },
        );
        let row_limit = count_select(&ROW_LIMITS, current.row_limit, "列", window, cx);
        let history_limit = count_select(&HISTORY_LIMITS, current.history_limit, "筆", window, cx);
        let rows_store = store.clone();
        let rows = cx.subscribe(&row_limit, move |_, _, event: &SelectEvent<_>, cx| {
            if let SelectEvent::Confirm(Some(limit)) = event {
                let settings = Settings {
                    row_limit: *limit,
                    ..get(cx)
                };
                set(settings, rows_store.clone(), cx);
            }
        });
        let history = cx.subscribe(&history_limit, move |_, _, event: &SelectEvent<_>, cx| {
            if let SelectEvent::Confirm(Some(limit)) = event {
                let settings = Settings {
                    history_limit: *limit,
                    ..get(cx)
                };
                set(settings, store.clone(), cx);
            }
        });
        Self {
            appearance,
            row_limit,
            history_limit,
            _subscriptions: vec![theme, rows, history],
        }
    }
}

impl Render for SettingsForm {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Form::new()
            .child(
                Field::new()
                    .label("外觀")
                    .description("跟隨系統時，會隨作業系統的淺色／深色設定切換。")
                    .child(Select::new(&self.appearance)),
            )
            .child(
                Field::new()
                    .label("查詢結果列數上限")
                    .description("每個結果最多取回的列數，超過時會請伺服器停止。")
                    .child(Select::new(&self.row_limit)),
            )
            .child(
                Field::new()
                    .label("查詢歷史保留筆數")
                    .description("超過的舊紀錄會在下次執行查詢時刪除。")
                    .child(Select::new(&self.history_limit)),
            )
    }
}

/// Open the settings dialog.
pub fn open(store: Arc<Mutex<Store>>, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| SettingsForm::new(store, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("設定").w(px(420.)).child(form.clone()).footer(
            DialogFooter::new().child(div().flex_1()).child(
                Button::new("settings-done")
                    .primary()
                    .label("完成")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            ),
        )
    });
}
