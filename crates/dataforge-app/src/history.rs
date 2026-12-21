//! Every statement run from a query tab, kept in the local store, and the
//! panel that lists and searches them.

use std::sync::{Arc, Mutex};

use dataforge_store::{HistoryEntry, HistoryStatus, Store};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::*;
use rust_i18n::t;

use crate::connections::Connections;
use crate::result_grid::group_digits;

/// Entries the panel shows at once.
const SHOWN: usize = 200;

/// The query history. Writes go to the store off the UI thread; observers
/// are notified once an entry is saved.
pub struct History {
    store: Arc<Mutex<Store>>,
}

impl History {
    pub fn new(store: Arc<Mutex<Store>>) -> Self {
        Self { store }
    }

    pub fn record(&self, entry: HistoryEntry, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let keep = crate::settings::get(cx).history_limit;
        let write =
            cx.background_spawn(async move { store.lock().unwrap().add_history(&entry, keep) });
        cx.spawn(async move |this, cx| {
            match write.await {
                Ok(()) => this.update(cx, |_, cx| cx.notify()).ok(),
                Err(err) => {
                    tracing::warn!("saving query history: {err}");
                    None
                }
            };
        })
        .detach();
    }

    pub fn search(&self, text: String, cx: &App) -> Task<Result<Vec<HistoryEntry>, String>> {
        let store = self.store.clone();
        cx.background_spawn(async move {
            store
                .lock()
                .unwrap()
                .history(&text, SHOWN)
                .map_err(|err| err.to_string())
        })
    }
}

pub enum HistoryEvent {
    /// Open this entry's SQL in a new query tab.
    Open(HistoryEntry),
}

impl EventEmitter<HistoryEvent> for HistoryPanel {}

/// The list shown in the history sheet.
pub struct HistoryPanel {
    history: Entity<History>,
    connections: Entity<Connections>,
    search: Entity<InputState>,
    entries: Vec<HistoryEntry>,
    error: Option<SharedString>,
    _load: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl HistoryPanel {
    pub fn new(
        history: Entity<History>,
        connections: Entity<Connections>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("history.search_placeholder")));
        let typed = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.reload(cx);
            }
        });
        let recorded = cx.observe(&history, |this, _, cx| this.reload(cx));
        let mut this = Self {
            history,
            connections,
            search,
            entries: Vec::new(),
            error: None,
            _load: Task::ready(()),
            _subscriptions: vec![typed, recorded],
        };
        this.reload(cx);
        this
    }

    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let text = self.search.read(cx).value().trim().to_owned();
        let load = self.history.read(cx).search(text, cx);
        self._load = cx.spawn(async move |this, cx| {
            let result = load.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(entries) => {
                        this.entries = entries;
                        this.error = None;
                    }
                    Err(err) => this.error = Some(err.into()),
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn render_entry(
        &self,
        entry: &HistoryEntry,
        now: i64,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (icon, color) = match entry.status {
            HistoryStatus::Ok => (IconName::Check, cx.theme().success),
            HistoryStatus::Error => (IconName::CircleAlert, cx.theme().danger),
            HistoryStatus::Cancelled => (IconName::Close, cx.theme().muted_foreground),
        };
        let mut meta: Vec<String> = Vec::new();
        if let Some(name) = entry
            .connection
            .and_then(|id| self.connections.read(cx).get(id))
            .map(|config| config.name.clone())
        {
            meta.push(name);
        }
        meta.extend(entry.database.clone());
        meta.push(ago(now - entry.executed_at));
        meta.push(format!("{} ms", group_digits(entry.elapsed_ms)));
        if let Some(rows) = entry.rows {
            meta.push(if rows == 1 {
                t!("history.rows_one").into_owned()
            } else {
                t!("history.rows", count = group_digits(rows)).into_owned()
            });
        }
        let sql: String = entry
            .sql
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let open = entry.clone();
        h_flex()
            .id(("history-entry", entry.id as u64))
            .items_start()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .cursor_pointer()
            .hover(|this| this.bg(cx.theme().list_hover))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(HistoryEvent::Open(open.clone()));
            }))
            .child(Icon::new(icon).small().text_color(color).mt_0p5())
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_family(cx.theme().mono_font_family.clone())
                            .line_clamp(2)
                            .child(sql),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .truncate()
                            .child(meta.join(" · ")),
                    ),
            )
    }
}

/// "Just now", "5 minutes ago", "3 hours ago", "2 days ago".
fn ago(seconds: i64) -> String {
    let text = match seconds {
        ..60 => t!("history.just_now"),
        60..120 => t!("history.minute_ago"),
        120..3600 => t!("history.minutes_ago", count = seconds / 60),
        3600..7200 => t!("history.hour_ago"),
        7200..86400 => t!("history.hours_ago", count = seconds / 3600),
        86400..172_800 => t!("history.day_ago"),
        _ => t!("history.days_ago", count = seconds / 86400),
    };
    text.into_owned()
}

impl Render for HistoryPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let body = if let Some(err) = &self.error {
            div()
                .p_3()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(err.clone())
                .into_any_element()
        } else if self.entries.is_empty() {
            div()
                .p_3()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(t!("history.empty")))
                .into_any_element()
        } else {
            let rows: Vec<_> = self
                .entries
                .iter()
                .map(|entry| self.render_entry(entry, now, cx))
                .collect();
            v_flex().children(rows).into_any_element()
        };
        v_flex()
            .size_full()
            .gap_2()
            .child(Input::new(&self.search).id("history-search").small())
            .child(
                div()
                    .id("history-list")
                    .flex_1()
                    .min_h_0()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .child(body)
                    .overflow_y_scrollbar(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::ago;

    #[test]
    fn ages_read_naturally() {
        assert_eq!(ago(5), "Just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(300), "5 minutes ago");
        assert_eq!(ago(3600), "1 hour ago");
        assert_eq!(ago(7200), "2 hours ago");
        assert_eq!(ago(90_000), "1 day ago");
        assert_eq!(ago(200_000), "2 days ago");
    }
}
