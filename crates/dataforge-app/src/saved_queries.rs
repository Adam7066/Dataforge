//! Named queries: the one owner of the saved-query list. Store calls run on
//! the background executor, like [`crate::connections::Connections`].

use std::sync::{Arc, Mutex};

use dataforge_core::{ConnectionId, QueryId, SavedQuery};
use dataforge_store::Store;
use gpui_kit::component::{
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::*;

pub struct SavedQueries {
    store: Arc<Mutex<Store>>,
    items: Vec<SavedQuery>,
}

impl SavedQueries {
    pub fn new(store: Arc<Mutex<Store>>, cx: &mut Context<Self>) -> Self {
        let load = {
            let store = store.clone();
            cx.background_spawn(async move { store.lock().unwrap().saved_queries() })
        };
        cx.spawn(async move |this, cx| {
            match load.await {
                Ok(items) => this
                    .update(cx, |this, cx| {
                        this.items = items;
                        cx.notify();
                    })
                    .ok(),
                Err(err) => {
                    tracing::error!("loading saved queries: {err}");
                    None
                }
            };
        })
        .detach();
        Self {
            store,
            items: Vec::new(),
        }
    }

    /// All saved queries, by name.
    pub fn items(&self) -> &[SavedQuery] {
        &self.items
    }

    pub fn get(&self, id: QueryId) -> Option<&SavedQuery> {
        self.items.iter().find(|query| query.id == id)
    }

    pub fn for_connection(&self, id: Option<ConnectionId>) -> impl Iterator<Item = &SavedQuery> {
        self.items
            .iter()
            .filter(move |query| query.connection == id)
    }

    /// Insert or update `query`.
    pub fn save(&mut self, query: SavedQuery, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let store = self.store.clone();
        let saved = query.clone();
        let write = cx.background_spawn(async move {
            store
                .lock()
                .unwrap()
                .save_query(&query)
                .map_err(|err| err.to_string())
        });
        cx.spawn(async move |this, cx| {
            write.await?;
            this.update(cx, |this, cx| {
                match this.items.iter_mut().find(|item| item.id == saved.id) {
                    Some(existing) => *existing = saved,
                    None => this.items.push(saved),
                }
                this.items.sort_by_key(|item| item.name.to_lowercase());
                cx.notify();
            })
            .map_err(|err| err.to_string())
        })
    }

    pub fn delete(&mut self, id: QueryId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let store = self.store.clone();
        let remove = cx.background_spawn(async move {
            store
                .lock()
                .unwrap()
                .delete_query(id)
                .map_err(|err| err.to_string())
        });
        cx.spawn(async move |this, cx| {
            remove.await?;
            this.update(cx, |this, cx| {
                this.items.retain(|item| item.id != id);
                cx.notify();
            })
            .map_err(|err| err.to_string())
        })
    }
}

/// Ask for a query's name in a dialog. `done` gets the trimmed name; an
/// empty name keeps the dialog open.
pub fn ask_name(
    title: impl Into<SharedString>,
    initial: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
    done: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let title = title.into();
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("查詢名稱")
            .default_value(initial.into())
    });
    let done = std::rc::Rc::new(done);
    let submit = {
        let input = input.clone();
        let done = done.clone();
        move |window: &mut Window, cx: &mut App| -> bool {
            let name = input.read(cx).value().trim().to_owned();
            if name.is_empty() {
                return false;
            }
            done(name, window, cx);
            true
        }
    };
    let focus = input.read(cx).focus_handle(cx);
    window.open_dialog(cx, move |dialog, _, _| {
        let on_ok = submit.clone();
        let on_click = submit.clone();
        dialog
            .title(title.clone())
            .w(px(420.))
            .child(v_flex().child(Input::new(&input).id("query-name")))
            // Enter in the field confirms the dialog; an empty name keeps it.
            .on_ok(move |_, window, cx| on_ok(window, cx))
            .footer(
                DialogFooter::new()
                    .child(div().flex_1())
                    .child(
                        Button::new("query-name-cancel")
                            .outline()
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("query-name-save")
                            .primary()
                            .label("儲存")
                            .on_click(move |_, window, cx| {
                                if on_click(window, cx) {
                                    window.close_dialog(cx);
                                }
                            }),
                    ),
            )
    });
    focus.focus(window, cx);
}
