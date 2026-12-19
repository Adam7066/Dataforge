//! App-wide preferences, kept in the local store and held as a global so any
//! view reads them without a handle. Changes apply at once: the next query
//! uses the new row limit, the next history entry trims to the new count.

use std::sync::{Arc, Mutex};

use dataforge_store::Store;
use gpui_kit::component::{
    IndexPath, WindowExt as _,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Rows kept per query result; the server is stopped past this.
    pub row_limit: usize,
    /// History entries kept; older ones go when new ones arrive.
    pub history_limit: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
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
    row_limit: Entity<SelectState<Vec<Count>>>,
    history_limit: Entity<SelectState<Vec<Count>>>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsForm {
    fn new(store: Arc<Mutex<Store>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = get(cx);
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
            row_limit,
            history_limit,
            _subscriptions: vec![rows, history],
        }
    }
}

impl Render for SettingsForm {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Form::new()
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
