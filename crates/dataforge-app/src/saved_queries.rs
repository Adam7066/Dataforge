//! Named queries: the one owner of the saved-query list. Store calls run on
//! the background executor, like [`crate::connections::Connections`].

use std::sync::{Arc, Mutex};

use dataforge_core::{ConnectionId, QueryId, SavedQuery};
use dataforge_store::Store;
use gpui_kit::component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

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
        self.save_all(vec![query], cx)
    }

    /// Insert or update each of `queries`, stopping at the first failure.
    pub fn save_all(
        &mut self,
        queries: Vec<SavedQuery>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let store = self.store.clone();
        let saved = queries.clone();
        let write = cx.background_spawn(async move {
            let store = store.lock().unwrap();
            queries
                .iter()
                .try_for_each(|query| store.save_query(query))
                .map_err(|err| err.to_string())
        });
        cx.spawn(async move |this, cx| {
            write.await?;
            this.update(cx, |this, cx| {
                for saved in saved {
                    match this.items.iter_mut().find(|item| item.id == saved.id) {
                        Some(existing) => *existing = saved,
                        None => this.items.push(saved),
                    }
                }
                this.items.sort_by_key(|item| item.name.to_lowercase());
                cx.notify();
            })
            .map_err(|err| err.to_string())
        })
    }

    /// Folder names used by queries of `connection`, by name.
    pub fn folders(&self, connection: Option<ConnectionId>) -> Vec<String> {
        let mut names: Vec<String> = self
            .for_connection(connection)
            .filter_map(|query| query.folder.clone())
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup();
        names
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
    let prompt = TextPrompt {
        title: title.into(),
        placeholder: t!("saved_queries.query_name").into(),
        hint: None,
        initial: initial.into(),
        allow_empty: false,
    };
    ask_text(prompt, window, cx, done);
}

/// Ask for the name of a folder of connections. `done` gets the trimmed
/// name; an empty name keeps the dialog open.
pub fn ask_folder_name(
    title: impl Into<SharedString>,
    initial: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
    done: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let prompt = TextPrompt {
        title: title.into(),
        placeholder: t!("saved_queries.folder_name").into(),
        hint: None,
        initial: initial.into(),
        allow_empty: false,
    };
    ask_text(prompt, window, cx, done);
}

/// Ask which folder to file a query in. `done` gets the trimmed name, empty
/// for no folder.
pub fn ask_folder(
    title: impl Into<SharedString>,
    initial: impl Into<SharedString>,
    existing: &[String],
    window: &mut Window,
    cx: &mut App,
    done: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let hint = if existing.is_empty() {
        t!("saved_queries.folder_hint").into_owned()
    } else {
        t!(
            "saved_queries.folder_hint_existing",
            folders = existing.join(&*t!("saved_queries.folder_separator"))
        )
        .into_owned()
    };
    let prompt = TextPrompt {
        title: title.into(),
        placeholder: t!("saved_queries.folder_name").into(),
        hint: Some(hint.into()),
        initial: initial.into(),
        allow_empty: true,
    };
    ask_text(prompt, window, cx, done);
}

struct TextPrompt {
    title: SharedString,
    placeholder: SharedString,
    /// A line under the field.
    hint: Option<SharedString>,
    initial: SharedString,
    /// Whether an empty answer is accepted rather than keeping the dialog.
    allow_empty: bool,
}

/// One line of text in a dialog; `done` gets it trimmed.
fn ask_text(
    prompt: TextPrompt,
    window: &mut Window,
    cx: &mut App,
    done: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let TextPrompt {
        title,
        placeholder,
        hint,
        initial,
        allow_empty,
    } = prompt;
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(initial)
    });
    let done = std::rc::Rc::new(done);
    let submit = {
        let input = input.clone();
        let done = done.clone();
        move |window: &mut Window, cx: &mut App| -> bool {
            let text = input.read(cx).value().trim().to_owned();
            if text.is_empty() && !allow_empty {
                return false;
            }
            done(text, window, cx);
            true
        }
    };
    let focus = input.read(cx).focus_handle(cx);
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_ok = submit.clone();
        let on_click = submit.clone();
        let muted = cx.theme().muted_foreground;
        dialog
            .title(title.clone())
            .w(px(420.))
            .child(
                v_flex()
                    .gap_2()
                    .child(Input::new(&input).id("query-name"))
                    .when_some(hint.clone(), |this, hint| {
                        this.child(div().text_xs().text_color(muted).child(hint))
                    }),
            )
            // Enter in the field confirms the dialog; an empty name keeps it.
            .on_ok(move |_, window, cx| on_ok(window, cx))
            .footer(
                DialogFooter::new()
                    .child(div().flex_1())
                    .child(
                        Button::new("query-name-cancel")
                            .outline()
                            .label(t!("saved_queries.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("query-name-save")
                            .primary()
                            .label(t!("saved_queries.save"))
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
