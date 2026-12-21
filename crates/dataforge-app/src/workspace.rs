//! The main window: toolbar on top, three columns below, status bar at the
//! bottom. The navigator (left) and inspector (right) can be hidden; the
//! content column in the middle always stays.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use dataforge_core::{ConnectionId, QueryId};
use dataforge_driver::{TableKind, TableRef, quote};
use dataforge_store::Store;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, Theme, ThemeRegistry, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    notification::Notification,
    resizable::{ResizablePanelEvent, ResizableState, h_resizable, resizable_panel},
    status_bar::StatusBar,
    tab::{Tab, TabBar},
    toolbar::Toolbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use serde::{Deserialize, Serialize};

use crate::{
    catalog::{Catalog, Children, Load, NodeKey},
    connection_dialog,
    connections::Connections,
    history::{History, HistoryEvent, HistoryPanel},
    inspector::Inspector,
    navigator::{Navigator, NavigatorEvent, Selection},
    palette::{Palette, PaletteCommand, PaletteEvent, PaletteTarget},
    query_view::{QuerySeed, QueryView, QueryViewEvent},
    runtime,
    saved_queries::{self, SavedQueries},
    settings,
    table_view::TableView,
};

actions!(
    workspace,
    [
        ToggleNavigator,
        ToggleInspector,
        NewConnection,
        NewFolder,
        NewQuery,
        ShowHistory,
        ShowPalette,
        CloseTab,
        ShowSettings,
        ShowAbout
    ]
);

const CONTEXT: &str = "Workspace";

/// Settings key for the layout the window restores on the next start.
const LAYOUT_KEY: &str = "workspace.layout";
/// Quiet time after the last change before the state is written.
const SAVE_DELAY: Duration = Duration::from_millis(500);

const NAVIGATOR_WIDTH: f32 = 240.;
const INSPECTOR_WIDTH: f32 = 280.;

#[derive(Serialize, Deserialize)]
struct Layout {
    navigator_visible: bool,
    inspector_visible: bool,
    navigator_width: f32,
    inspector_width: f32,
    /// The theme switch of earlier versions, read once to carry it over to
    /// the appearance setting.
    #[serde(default, skip_serializing)]
    dark: bool,
    /// The page size of earlier versions, which the last table tab set;
    /// read once to carry it over to the page size setting.
    #[serde(default, skip_serializing)]
    page_size: Option<u64>,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            navigator_visible: true,
            inspector_visible: true,
            navigator_width: NAVIGATOR_WIDTH,
            inspector_width: INSPECTOR_WIDTH,
            dark: false,
            page_size: None,
        }
    }
}

fn load_value<T: for<'de> Deserialize<'de> + Default>(store: &Mutex<Store>, key: &str) -> T {
    match store.lock().unwrap().get_value(key) {
        Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_else(|err| {
            tracing::warn!("ignoring unreadable {key}: {err}");
            T::default()
        }),
        Ok(None) => T::default(),
        Err(err) => {
            tracing::error!("reading {key}: {err}");
            T::default()
        }
    }
}

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(shortcut!("b"), ToggleNavigator, Some(CONTEXT)),
        KeyBinding::new(shortcut!("alt-b"), ToggleInspector, Some(CONTEXT)),
        KeyBinding::new(shortcut!("n"), NewConnection, Some(CONTEXT)),
        KeyBinding::new(shortcut!("w"), CloseTab, Some(CONTEXT)),
        KeyBinding::new(shortcut!("t"), NewQuery, Some(CONTEXT)),
        KeyBinding::new(shortcut!("y"), ShowHistory, Some(CONTEXT)),
        KeyBinding::new(shortcut!("p"), ShowPalette, Some(CONTEXT)),
        KeyBinding::new(shortcut!(","), ShowSettings, Some(CONTEXT)),
    ]);
    crate::query_view::init(cx);
    crate::result_grid::init(cx);
    crate::table_view::init(cx);
    crate::completion::init(cx);
    install_themes(cx);
}

/// The built-in dark theme is near black; ours lifts it to soft greys. Light
/// stays the default.
fn install_themes(cx: &mut App) {
    let registry = ThemeRegistry::global_mut(cx);
    if let Err(err) = registry.load_themes_from_str(include_str!("themes.json")) {
        tracing::error!("loading themes: {err}");
        return;
    }
    if let Some(dark) = registry.themes().get("Dataforge Dark").cloned() {
        Theme::global_mut(cx).dark_theme = dark;
    }
}

/// A tab in the middle column.
#[derive(Clone)]
pub enum ContentTab {
    Table(Entity<TableView>),
    Query(Entity<QueryView>),
}

impl ContentTab {
    fn entity_id(&self) -> EntityId {
        match self {
            ContentTab::Table(view) => view.entity_id(),
            ContentTab::Query(view) => view.entity_id(),
        }
    }
}

pub struct Workspace {
    focus_handle: FocusHandle,
    connections: Entity<Connections>,
    catalog: Entity<Catalog>,
    navigator: Entity<Navigator>,
    inspector: Entity<Inspector>,
    columns: Entity<ResizableState>,
    navigator_visible: bool,
    inspector_visible: bool,
    navigator_width: Pixels,
    inspector_width: Pixels,
    selection: Option<Selection>,
    history: Entity<History>,
    saved_queries: Entity<SavedQueries>,
    store: Arc<Mutex<Store>>,
    /// The pending write of the layout; replacing it restarts the delay.
    save_task: Option<Task<()>>,
    /// Open tabs in the middle column, and which one shows.
    tabs: Vec<ContentTab>,
    active_tab: Option<usize>,
    /// Scroll of the tab strip, so the active tab can be brought into view.
    tab_scroll: ScrollHandle,
    /// Set once quitting is settled, so the window may close.
    quitting: bool,
    /// Numbers the next query tab's title.
    next_query: usize,
    io_status: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(
        connections: Entity<Connections>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = connections.read(cx).store();
        let catalog = cx.new(|cx| Catalog::new(connections.clone(), cx));
        let saved_queries = cx.new(|cx| SavedQueries::new(store.clone(), cx));
        let navigator = cx.new(|cx| {
            Navigator::new(
                connections.clone(),
                catalog.clone(),
                saved_queries.clone(),
                window,
                cx,
            )
        });
        let inspector =
            cx.new(|cx| Inspector::new(connections.clone(), catalog.clone(), window, cx));
        let columns = cx.new(|_| ResizableState::default());
        let history = cx.new(|_| History::new(store.clone()));

        let layout: Layout = load_value(&store, LAYOUT_KEY);
        settings::load(&store, cx);
        settings::migrate(&store, layout.dark, layout.page_size, cx);
        settings::apply_theme(Some(window), cx);
        // Follow the system's light and dark when the setting says to.
        let appearance = cx.observe_window_appearance(window, |_, window, cx| {
            if settings::appearance(cx) == settings::Appearance::System {
                settings::apply_theme(Some(window), cx);
            }
        });

        let resized = cx.subscribe(&columns, |this, columns, _: &ResizablePanelEvent, cx| {
            // A hidden column measures zero; keep its last width.
            let sizes = columns.read(cx).sizes().clone();
            if let Some(width) = sizes.first().filter(|width| **width > px(0.)) {
                this.navigator_width = *width;
            }
            if let Some(width) = sizes.get(2).filter(|width| **width > px(0.)) {
                this.inspector_width = *width;
            }
            this.schedule_save(cx);
        });

        let navigation =
            cx.subscribe_in(
                &navigator,
                window,
                |this, _, event, window, cx| match event {
                    NavigatorEvent::Selected(selection) => this.select(selection.clone(), cx),
                    NavigatorEvent::OpenTable(selection) => {
                        this.open_table(selection.clone(), window, cx)
                    }
                    NavigatorEvent::NewQuery(selection) => {
                        this.new_query_for(selection.clone(), window, cx)
                    }
                    NavigatorEvent::OpenQuery(id) => this.open_saved(*id, window, cx),
                    NavigatorEvent::RenameQuery(id) => this.rename_saved(*id, window, cx),
                    NavigatorEvent::DeleteQuery(id) => this.confirm_delete_query(*id, window, cx),
                    NavigatorEvent::MoveQuery(id) => this.move_saved(*id, window, cx),
                    NavigatorEvent::RenameQueryFolder { connection, name } => {
                        this.rename_query_folder(*connection, name.clone(), window, cx)
                    }
                    NavigatorEvent::NewConnection(folder) => {
                        connection_dialog::open(this.connections.clone(), None, *folder, window, cx)
                    }
                    NavigatorEvent::Edit(id) => this.edit_connection(*id, window, cx),
                    NavigatorEvent::Duplicate(id) => this.duplicate_connection(*id, window, cx),
                    NavigatorEvent::Delete(id) => this.confirm_delete(*id, window, cx),
                },
            );

        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let this = Self {
            focus_handle,
            connections,
            catalog,
            navigator,
            inspector,
            columns,
            navigator_visible: layout.navigator_visible,
            inspector_visible: layout.inspector_visible,
            navigator_width: px(layout.navigator_width),
            inspector_width: px(layout.inspector_width),
            selection: None,
            history,
            saved_queries,
            store,
            save_task: None,
            tabs: Vec::new(),
            active_tab: None,
            tab_scroll: ScrollHandle::new(),
            quitting: false,
            next_query: 1,
            io_status: t!("workspace.io_starting").into(),
            _subscriptions: vec![navigation, resized, appearance],
        };
        this.check_io_runtime(cx);
        // Closing the window quits, so it asks about unsaved queries first.
        let workspace = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| this.should_close(window, cx))
                .unwrap_or(true)
        });
        cx.set_global(QuitTarget {
            window: window.window_handle(),
            workspace: cx.entity().downgrade(),
        });
        this
    }

    pub fn navigator_visible(&self) -> bool {
        self.navigator_visible
    }

    pub fn inspector_visible(&self) -> bool {
        self.inspector_visible
    }

    /// Round-trip one task through the tokio runtime so a broken bridge shows
    /// up in the status bar at startup rather than at the first query.
    fn check_io_runtime(&self, cx: &mut Context<Self>) {
        let job = runtime::spawn(async { tokio::task::yield_now().await });
        cx.spawn(async move |this, cx| {
            let status: SharedString = match job.await {
                Ok(()) => t!("workspace.io_ready").into(),
                Err(err) => t!("workspace.io_error", error = err).into(),
            };
            this.update(cx, |this, cx| {
                this.io_status = status;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Put `selection` in the inspector and the status bar. Whatever was
    /// focused last wins: a row in the tree, or the active tab.
    fn select(&mut self, selection: Option<Selection>, cx: &mut Context<Self>) {
        self.selection = selection.clone();
        self.inspector
            .update(cx, |inspector, cx| inspector.show(selection, cx));
        cx.notify();
    }

    pub fn tabs(&self) -> &[ContentTab] {
        &self.tabs
    }

    /// Show the table's rows, in its existing tab if it has one.
    fn open_table(&mut self, selection: Selection, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = selection.table_ref() else {
            return;
        };
        let kind = selection
            .table
            .as_ref()
            .map_or(TableKind::Table, |table| table.kind);
        let existing = self.tabs.iter().position(|tab| match tab {
            ContentTab::Table(view) => {
                let view = view.read(cx);
                view.connection() == selection.connection && *view.table() == table
            }
            ContentTab::Query(_) => false,
        });
        let ix = match existing {
            Some(ix) => ix,
            None => {
                let catalog = self.catalog.clone();
                let connection = selection.connection;
                let view =
                    cx.new(|cx| TableView::new(catalog, connection, table, kind, window, cx));
                self.tabs.push(ContentTab::Table(view));
                self.tabs.len() - 1
            }
        };
        self.activate_tab(ix, window, cx);
    }

    /// A query tab on what the toolbar's selection points at.
    fn new_query(&mut self, _: &NewQuery, window: &mut Window, cx: &mut Context<Self>) {
        let (connection, database) = match &self.selection {
            Some(selection) => (Some(selection.connection), selection.database.clone()),
            None => (
                self.connections.read(cx).items().first().map(|c| c.id),
                None,
            ),
        };
        let seed = self.draft(connection, database, String::new());
        self.open_query(seed, window, cx);
    }

    /// A query tab from the tree's menu: on a table it starts from a
    /// `SELECT` of the table.
    fn new_query_for(&mut self, selection: Selection, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self
            .connections
            .read(cx)
            .get(selection.connection)
            .map(|c| c.kind);
        let sql = match (selection.table_ref(), kind) {
            (Some(table), Some(kind)) => {
                // Postgres has the database in the connection; MySQL needs
                // it named.
                let name = match &table.schema {
                    Some(schema) => format!("{}.{}", quote(kind, schema), quote(kind, &table.name)),
                    None => quote(kind, &table.name),
                };
                format!("SELECT * FROM {name} LIMIT 100;")
            }
            _ => String::new(),
        };
        let seed = self.draft(Some(selection.connection), selection.database.clone(), sql);
        self.open_query(seed, window, cx);
    }

    /// An unsaved query, titled with the next number.
    fn draft(
        &mut self,
        connection: Option<ConnectionId>,
        database: Option<SharedString>,
        sql: String,
    ) -> QuerySeed {
        let title = t!("workspace.query_title", number = self.next_query).into_owned();
        self.next_query += 1;
        QuerySeed {
            title,
            connection,
            database: database.map(|database| database.to_string()),
            sql,
            saved: None,
            saved_sql: None,
        }
    }

    /// Show a saved query, in its existing tab if it has one.
    fn open_saved(&mut self, id: QueryId, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self.tabs.iter().position(|tab| match tab {
            ContentTab::Query(view) => view.read(cx).saved_id() == Some(id),
            ContentTab::Table(_) => false,
        });
        if let Some(ix) = existing {
            self.activate_tab(ix, window, cx);
            return;
        }
        let Some(query) = self.saved_queries.read(cx).get(id) else {
            return;
        };
        let seed = QuerySeed::of_saved(query);
        self.open_query(seed, window, cx);
    }

    fn rename_saved(&mut self, id: QueryId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(query) = self.saved_queries.read(cx).get(id).cloned() else {
            return;
        };
        let saved_queries = self.saved_queries.clone();
        let initial = query.name.clone();
        saved_queries::ask_name(
            t!("workspace.rename_query"),
            initial,
            window,
            cx,
            move |name, window, cx| {
                let renamed = dataforge_core::SavedQuery {
                    name,
                    ..query.clone()
                };
                let task = saved_queries.update(cx, |queries, cx| queries.save(renamed, cx));
                notify_failure(task, t!("workspace.rename_query_failed"), window, cx);
            },
        );
    }

    /// File a saved query in a folder, asked for by name.
    fn move_saved(&mut self, id: QueryId, window: &mut Window, cx: &mut Context<Self>) {
        let saved_queries = self.saved_queries.clone();
        let Some(query) = saved_queries.read(cx).get(id).cloned() else {
            return;
        };
        let existing = saved_queries.read(cx).folders(query.connection);
        let initial = query.folder.clone().unwrap_or_default();
        saved_queries::ask_folder(
            t!("workspace.move_to_folder"),
            initial,
            &existing,
            window,
            cx,
            move |folder, window, cx| {
                let moved = dataforge_core::SavedQuery {
                    folder: (!folder.is_empty()).then_some(folder),
                    ..query.clone()
                };
                let task = saved_queries.update(cx, |queries, cx| queries.save(moved, cx));
                notify_failure(task, t!("workspace.move_query_failed"), window, cx);
            },
        );
    }

    /// Rename a folder by moving every query in it; an existing name merges
    /// the two, an empty one takes the queries out of folders.
    fn rename_query_folder(
        &mut self,
        connection: Option<ConnectionId>,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved_queries = self.saved_queries.clone();
        let queries = saved_queries.read(cx);
        let members: Vec<_> = queries
            .for_connection(connection)
            .filter(|query| query.folder.as_deref() == Some(name.as_str()))
            .cloned()
            .collect();
        let existing: Vec<String> = queries
            .folders(connection)
            .into_iter()
            .filter(|folder| *folder != name)
            .collect();
        saved_queries::ask_folder(
            t!("workspace.rename_folder"),
            name,
            &existing,
            window,
            cx,
            move |folder, window, cx| {
                let folder = (!folder.is_empty()).then_some(folder);
                let moved = members
                    .iter()
                    .map(|query| dataforge_core::SavedQuery {
                        folder: folder.clone(),
                        ..query.clone()
                    })
                    .collect();
                let task = saved_queries.update(cx, |queries, cx| queries.save_all(moved, cx));
                notify_failure(task, t!("workspace.rename_folder_failed"), window, cx);
            },
        );
    }

    fn confirm_delete_query(&mut self, id: QueryId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.saved_queries.read(cx).get(id).map(|q| q.name.clone()) else {
            return;
        };
        let saved_queries = self.saved_queries.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let saved_queries = saved_queries.clone();
            alert
                .title(t!("workspace.delete_query.title", name = name))
                .description(t!("workspace.delete_query.description"))
                .confirm()
                .ok_text(t!("workspace.delete"))
                .cancel_text(t!("workspace.cancel"))
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let task = saved_queries.update(cx, |queries, cx| queries.delete(id, cx));
                    notify_failure(task, t!("workspace.delete_query.failed"), window, cx);
                    true
                })
        });
    }

    /// Open a query tab from `seed`, connecting to its connection.
    fn open_query(&mut self, seed: QuerySeed, window: &mut Window, cx: &mut Context<Self>) {
        let connection = seed.connection;
        let (connections, catalog, history, saved_queries) = (
            self.connections.clone(),
            self.catalog.clone(),
            self.history.clone(),
            self.saved_queries.clone(),
        );
        let view = cx.new(|cx| {
            QueryView::new(
                connections,
                catalog,
                history,
                saved_queries,
                seed,
                window,
                cx,
            )
        });
        let events = cx.subscribe_in(&view, window, |this, view, event, window, cx| match event {
            QueryViewEvent::Connect(id) => {
                let id = *id;
                this.navigator.update(cx, |navigator, cx| {
                    navigator.ensure_connected(id, window, cx)
                });
            }
            QueryViewEvent::TargetChanged => {
                let active = this.active_tab.and_then(|ix| this.tabs.get(ix)).cloned();
                if let Some(ContentTab::Query(active)) = active
                    && active == *view
                {
                    this.select_query(view, cx);
                }
                this.schedule_save(cx);
            }
            QueryViewEvent::Edited => {
                this.schedule_save(cx);
                cx.notify();
            }
            QueryViewEvent::ResultChanged => {
                let active = this.active_tab.and_then(|ix| this.tabs.get(ix)).cloned();
                if let Some(ContentTab::Query(active)) = active
                    && active == *view
                {
                    this.select_query(view, cx);
                }
            }
        });
        self._subscriptions.push(events);
        if let Some(id) = connection
            && !self.catalog.read(cx).is_connected(id)
        {
            self.navigator.update(cx, |navigator, cx| {
                navigator.ensure_connected(id, window, cx)
            });
        }
        self.tabs.push(ContentTab::Query(view));
        self.activate_tab(self.tabs.len() - 1, window, cx);
    }

    /// Write the layout once changes settle.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let Ok(write) = this.update(cx, |this, cx| this.write_state(cx)) else {
                return;
            };
            write.await;
        }));
    }

    fn write_state(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let layout = Layout {
            navigator_visible: self.navigator_visible,
            inspector_visible: self.inspector_visible,
            navigator_width: f32::from(self.navigator_width),
            inspector_width: f32::from(self.inspector_width),
            dark: false,
            page_size: None,
        };
        let json = serde_json::to_string(&layout);
        let store = self.store.clone();
        cx.background_spawn(async move {
            let written = json.map_err(|err| err.to_string()).and_then(|json| {
                store
                    .lock()
                    .unwrap()
                    .set_value(LAYOUT_KEY, &json)
                    .map_err(|err| err.to_string())
            });
            if let Err(err) = written {
                tracing::error!("saving {LAYOUT_KEY}: {err}");
            }
        })
    }

    /// Query tabs whose text is not saved.
    fn unsaved_queries(&self, cx: &App) -> Vec<Entity<QueryView>> {
        self.tabs
            .iter()
            .filter_map(|tab| match tab {
                ContentTab::Query(view) if view.read(cx).is_dirty(cx) => Some(view.clone()),
                _ => None,
            })
            .collect()
    }

    /// The window's close button. It closes once quitting is settled.
    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.quitting {
            return true;
        }
        self.request_quit(window, cx);
        false
    }

    /// Quit, after asking about unsaved table edits and then unsaved
    /// queries, if there are any.
    fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tab_with_unsaved_edits(cx) {
            self.activate_tab(ix, window, cx);
            let workspace = cx.entity().downgrade();
            self.confirm_discard_edits(ix, window, cx, move |window, cx| {
                workspace
                    .update(cx, |this, cx| this.request_quit(window, cx))
                    .ok();
            });
            return;
        }
        let unsaved = self.unsaved_queries(cx);
        if unsaved.is_empty() {
            self.quit(cx);
        } else {
            self.ask_unsaved(unsaved, AfterUnsaved::Quit, window, cx);
        }
    }

    /// Ask whether to save `unsaved` before `then`: save them all and go on,
    /// go on without saving, or cancel.
    fn ask_unsaved(
        &mut self,
        unsaved: Vec<Entity<QueryView>>,
        then: AfterUnsaved,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A second ⌘Q or close while the question is up leaves it as it is.
        if window.has_active_dialog(cx) {
            return;
        }
        let names: Vec<SharedString> = unsaved
            .iter()
            .map(|view| view.read(cx).title().clone())
            .collect();
        let workspace = cx.entity().downgrade();
        // Enter saves; losing work takes a deliberate click.
        let save_focus = cx.focus_handle();
        let focus = save_focus.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            // Closes this dialog, then saves; drafts open a name dialog.
            let save = {
                let workspace = workspace.clone();
                let unsaved = unsaved.clone();
                let then = then.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| -> bool {
                    let (workspace, unsaved, then) =
                        (workspace.clone(), unsaved.clone(), then.clone());
                    window.defer(cx, move |window, cx| {
                        save_then(workspace, unsaved, then, window, cx)
                    });
                    true
                }
            };
            let save_click = save.clone();
            let discard = {
                let workspace = workspace.clone();
                let then = then.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    workspace
                        .update(cx, |this, cx| this.finish(&then, window, cx))
                        .ok();
                }
            };
            let (title, body) = match names.as_slice() {
                [name] => (
                    t!("workspace.unsaved.title_one", name = name),
                    t!("workspace.unsaved.body_one"),
                ),
                _ => (
                    t!("workspace.unsaved.title_many"),
                    t!("workspace.unsaved.body_many"),
                ),
            };
            dialog
                .title(title)
                .on_ok(save)
                .w(px(440.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_color(muted).child(body))
                        .when(names.len() > 1, |list| {
                            list.children(names.iter().map(|name| {
                                h_flex()
                                    .gap_2()
                                    .child(Icon::new(IconName::FileCode).small())
                                    .child(name.clone())
                            }))
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("unsaved-discard")
                                .ghost()
                                .label(t!("workspace.unsaved.discard"))
                                .on_click(discard),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("unsaved-cancel")
                                .outline()
                                .label(t!("workspace.cancel"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("unsaved-save")
                                .primary()
                                .label(t!("workspace.save"))
                                .track_focus(&focus)
                                .on_click(move |event, window, cx| {
                                    if save_click(event, window, cx) {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
        save_focus.focus(window, cx);
    }

    /// Go on with what waited on unsaved queries.
    fn finish(&mut self, then: &AfterUnsaved, window: &mut Window, cx: &mut Context<Self>) {
        match then {
            AfterUnsaved::Quit => self.quit(cx),
            AfterUnsaved::Close(view) => {
                let ix = self.tabs.iter().position(|tab| match tab {
                    ContentTab::Query(tab) => tab == view,
                    ContentTab::Table(_) => false,
                });
                if let Some(ix) = ix {
                    self.remove_tab(ix, window, cx);
                }
            }
        }
    }

    /// Write the layout, then quit.
    fn quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        self.save_task = None;
        let write = self.write_state(cx);
        cx.spawn(async move |_, cx| {
            write.await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    }

    /// Bring the tab showing `view` to the front.
    fn show_query(
        &mut self,
        view: &Entity<QueryView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ix = self.tabs.iter().position(|tab| match tab {
            ContentTab::Query(tab) => tab == view,
            ContentTab::Table(_) => false,
        });
        if let Some(ix) = ix {
            self.activate_tab(ix, window, cx);
            cx.notify();
        }
    }

    /// Whether the inspector has something for the middle column: always
    /// for a table tab, and for a query tab only while its result comes
    /// from one table.
    fn inspector_applies(&self) -> bool {
        match self.active_tab.and_then(|ix| self.tabs.get(ix)) {
            Some(ContentTab::Query(_)) => self
                .selection
                .as_ref()
                .is_some_and(|selection| selection.table.is_some()),
            _ => true,
        }
    }

    /// Select what the query tab works on: the table its result comes
    /// from, or else its connection and database.
    fn select_query(&mut self, view: &Entity<QueryView>, cx: &mut Context<Self>) {
        let view = view.read(cx);
        let selection = view.connection().map(|connection| match view.source() {
            Some(table) => {
                let kind = self.table_kind(connection, table, cx);
                Selection::of_table(connection, table, kind)
            }
            None => Selection {
                connection,
                database: view.database().cloned(),
                schema: None,
                table: None,
            },
        });
        self.select(selection, cx);
    }

    /// Whether `table` is a table or a view, as far as the tree has loaded;
    /// a table when it has not.
    fn table_kind(&self, connection: ConnectionId, table: &TableRef, cx: &App) -> TableKind {
        let database = SharedString::from(table.database.clone());
        let key = match &table.schema {
            Some(schema) => NodeKey::Schema(connection, database, schema.clone().into()),
            None => NodeKey::Database(connection, database),
        };
        match self.catalog.read(cx).load(&key) {
            Some(Load::Loaded(Children::Tables(tables))) => tables
                .iter()
                .find(|info| info.name == table.name)
                .map_or(TableKind::Table, |info| info.kind),
            _ => TableKind::Table,
        }
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix).cloned() else {
            return;
        };
        if self.active_tab != Some(ix) {
            self.active_tab = Some(ix);
            self.schedule_save(cx);
        }
        // A new or far-off tab may sit outside the strip; bring it in.
        self.tab_scroll.scroll_to_item(ix);
        match tab {
            ContentTab::Table(view) => {
                let view = view.read(cx);
                let selection = Selection::of_table(view.connection(), view.table(), view.kind());
                self.select(Some(selection), cx);
            }
            ContentTab::Query(view) => {
                self.select_query(&view, cx);
                let focus = view.read(cx).editor().read(cx).focus_handle(cx);
                focus.focus(window, cx);
            }
        }
    }

    fn show_history(&mut self, _: &ShowHistory, window: &mut Window, cx: &mut Context<Self>) {
        let panel = cx.new(|cx| {
            HistoryPanel::new(self.history.clone(), self.connections.clone(), window, cx)
        });
        let open = cx.subscribe_in(&panel, window, |this, _, event, window, cx| {
            let HistoryEvent::Open(entry) = event;
            window.close_sheet(cx);
            let seed = this.draft(
                entry.connection,
                entry.database.clone().map(Into::into),
                entry.sql.clone(),
            );
            this.open_query(seed, window, cx);
        });
        self._subscriptions.push(open);
        let search = panel.read(cx).search_input().read(cx).focus_handle(cx);
        window.open_sheet(cx, move |sheet, _, _| {
            sheet
                .title(t!("workspace.history_title"))
                .size(px(440.))
                .child(panel.clone())
        });
        search.focus(window, cx);
    }

    fn show_palette(&mut self, _: &ShowPalette, window: &mut Window, cx: &mut Context<Self>) {
        let palette = cx.new(|cx| {
            Palette::new(
                &self.connections,
                &self.catalog,
                &self.saved_queries,
                window,
                cx,
            )
        });
        let picked = cx.subscribe_in(&palette, window, |this, _, event, window, cx| {
            let PaletteEvent(target) = event;
            this.run_palette(target.clone(), window, cx);
        });
        self._subscriptions.push(picked);
        let shown = palette.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .w(px(560.))
                .p_0()
                .close_button(false)
                .margin_top(px(96.))
                .child(shown.clone())
        });
        let search = palette.read(cx).state();
        search.update(cx, |state, cx| state.focus(window, cx));
    }

    fn run_palette(&mut self, target: PaletteTarget, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            PaletteTarget::Query(id) => self.open_saved(id, window, cx),
            PaletteTarget::Table(selection) => self.open_table(selection, window, cx),
            PaletteTarget::Connection(id) => {
                self.select(
                    Some(Selection {
                        connection: id,
                        database: None,
                        schema: None,
                        table: None,
                    }),
                    cx,
                );
                self.navigator.update(cx, |navigator, cx| {
                    navigator.ensure_connected(id, window, cx)
                });
            }
            PaletteTarget::Command(command) => match command {
                PaletteCommand::NewQuery => self.new_query(&NewQuery, window, cx),
                PaletteCommand::NewConnection => self.new_connection(&NewConnection, window, cx),
                PaletteCommand::ShowHistory => self.show_history(&ShowHistory, window, cx),
                PaletteCommand::ToggleNavigator => {
                    self.toggle_navigator(&ToggleNavigator, window, cx)
                }
                PaletteCommand::ToggleInspector => {
                    self.toggle_inspector(&ToggleInspector, window, cx)
                }
                PaletteCommand::ShowSettings => self.show_settings(&ShowSettings, window, cx),
                PaletteCommand::ShowAbout => crate::about::open(window, cx),
            },
        }
    }

    fn show_settings(&mut self, _: &ShowSettings, window: &mut Window, cx: &mut Context<Self>) {
        settings::open(self.store.clone(), window, cx);
    }

    fn show_about(&mut self, _: &ShowAbout, window: &mut Window, cx: &mut Context<Self>) {
        crate::about::open(window, cx);
    }

    /// The first table tab with edits not saved yet.
    fn tab_with_unsaved_edits(&self, cx: &App) -> Option<usize> {
        self.tabs.iter().position(|tab| match tab {
            ContentTab::Table(view) => view.read(cx).has_changes(cx),
            ContentTab::Query(_) => false,
        })
    }

    /// Ask whether to discard the edits in the table tab at `ix`, calling
    /// `discarded` once they are.
    fn confirm_discard_edits(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        discarded: impl Fn(&mut Window, &mut App) + 'static,
    ) {
        if let Some(ContentTab::Table(view)) = self.tabs.get(ix) {
            view.update(cx, |view, cx| view.confirm_discard(discarded, window, cx));
        }
    }

    /// Close a tab, asking first if it holds an unsaved query or edits.
    fn close_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.get(ix) {
            Some(ContentTab::Query(view)) if view.read(cx).is_dirty(cx) => {
                let view = view.clone();
                self.ask_unsaved(vec![view.clone()], AfterUnsaved::Close(view), window, cx);
            }
            Some(ContentTab::Table(view)) if view.read(cx).has_changes(cx) => {
                let id = view.entity_id();
                let workspace = cx.entity().downgrade();
                self.confirm_discard_edits(ix, window, cx, move |window, cx| {
                    workspace
                        .update(cx, |this, cx| {
                            // Tabs may have moved while the question was up.
                            let ix = this.tabs.iter().position(|tab| tab.entity_id() == id);
                            if let Some(ix) = ix {
                                this.remove_tab(ix, window, cx);
                            }
                        })
                        .ok();
                });
            }
            Some(_) => self.remove_tab(ix, window, cx),
            None => {}
        }
    }

    /// Move the tab at `from` to `to`, shifting the ones between; the same
    /// tab stays active.
    fn move_tab(&mut self, from: usize, to: usize, window: &mut Window, cx: &mut Context<Self>) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let active = self
            .active_tab
            .and_then(|ix| self.tabs.get(ix))
            .map(ContentTab::entity_id);
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active_tab = active.and_then(|id| self.tabs.iter().position(|t| t.entity_id() == id));
        if let Some(ix) = self.active_tab {
            self.activate_tab(ix, window, cx);
        }
        cx.notify();
    }

    fn remove_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        self.schedule_save(cx);
        match self.active_tab {
            Some(active) if active > ix => self.active_tab = Some(active - 1),
            Some(active) if active == ix => {
                if self.tabs.is_empty() {
                    self.active_tab = None;
                } else {
                    self.activate_tab(ix.min(self.tabs.len() - 1), window, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.active_tab {
            self.close_tab_at(ix, window, cx);
        }
    }

    fn new_connection(&mut self, _: &NewConnection, window: &mut Window, cx: &mut Context<Self>) {
        connection_dialog::open(self.connections.clone(), None, None, window, cx);
    }

    fn new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        if !self.navigator_visible {
            self.navigator_visible = true;
            self.schedule_save(cx);
            cx.notify();
        }
        self.navigator
            .update(cx, |navigator, cx| navigator.new_folder(window, cx));
    }

    fn edit_connection(&mut self, id: ConnectionId, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self.connections.read(cx).get(id).cloned();
        if let Some(existing) = existing {
            connection_dialog::open(self.connections.clone(), Some(existing), None, window, cx);
        }
    }

    fn duplicate_connection(
        &mut self,
        id: ConnectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(original) = self.connections.read(cx).get(id).cloned() else {
            return;
        };
        let copy =
            original.duplicate(t!("workspace.connection_copy", name = original.name).into_owned());
        connection_dialog::open_copy(self.connections.clone(), copy, id, window, cx);
    }

    fn confirm_delete(&mut self, id: ConnectionId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.connections.read(cx).get(id).map(|c| c.name.clone()) else {
            return;
        };
        let connections = self.connections.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let connections = connections.clone();
            alert
                .title(t!("workspace.delete_connection.title", name = name))
                .description(t!("workspace.delete_connection.description"))
                .confirm()
                .ok_text(t!("workspace.delete"))
                .cancel_text(t!("workspace.cancel"))
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let task = connections.update(cx, |connections, cx| connections.delete(id, cx));
                    let window_handle = window.window_handle();
                    cx.spawn(async move |cx| {
                        if let Err(err) = task.await {
                            window_handle
                                .update(cx, |_, window, cx| {
                                    window.push_notification(
                                        Notification::error(err)
                                            .title(t!("workspace.delete_connection.failed")),
                                        cx,
                                    )
                                })
                                .ok();
                        }
                    })
                    .detach();
                    true
                })
        });
    }

    fn toggle_navigator(
        &mut self,
        _: &ToggleNavigator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigator_visible = !self.navigator_visible;
        self.keep_focus(window, cx);
        self.schedule_save(cx);
        cx.notify();
    }

    fn toggle_inspector(
        &mut self,
        _: &ToggleInspector,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inspector_visible = !self.inspector_visible;
        self.keep_focus(window, cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Hiding a column removes whatever inside it had focus; without a
    /// focused element the workspace's key bindings stop dispatching. The
    /// column is still mounted when the action runs, so check-then-focus
    /// would miss it: always hand focus back to the workspace.
    fn keep_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().title_bar)
            .child(
                Toolbar::new("main-toolbar")
                    .small()
                    .w_full()
                    .child(
                        Button::new("new-connection")
                            .ghost()
                            .icon(IconName::Plus)
                            .label(t!("workspace.toolbar.new_connection"))
                            .tooltip_with_action(
                                t!("workspace.toolbar.new_connection"),
                                &NewConnection,
                                Some(CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_connection(&NewConnection, window, cx)
                            })),
                    )
                    .child(
                        Button::new("new-query")
                            .ghost()
                            .icon(IconName::SquarePen)
                            .label(t!("workspace.toolbar.new_query"))
                            .tooltip_with_action(
                                t!("workspace.toolbar.new_query"),
                                &NewQuery,
                                Some(CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_query(&NewQuery, window, cx)
                            })),
                    )
                    .child(
                        Button::new("show-history")
                            .ghost()
                            .icon(IconName::Clock)
                            .label(t!("workspace.toolbar.history"))
                            .tooltip_with_action(
                                t!("workspace.history_title"),
                                &ShowHistory,
                                Some(CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_history(&ShowHistory, window, cx)
                            })),
                    )
                    .content(div().flex_1())
                    .child(
                        Button::new("toggle-navigator")
                            .ghost()
                            .icon(IconName::PanelLeft)
                            .selected(self.navigator_visible)
                            .tooltip_with_action(
                                t!("workspace.toolbar.toggle_navigator"),
                                &ToggleNavigator,
                                Some(CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_navigator(&ToggleNavigator, window, cx)
                            })),
                    )
                    .child(
                        Button::new("toggle-inspector")
                            .ghost()
                            .icon(IconName::PanelRight)
                            .selected(self.inspector_visible)
                            .tooltip_with_action(
                                t!("workspace.toolbar.toggle_inspector"),
                                &ToggleInspector,
                                Some(CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_inspector(&ToggleInspector, window, cx)
                            })),
                    )
                    .child(
                        Button::new("show-settings")
                            .ghost()
                            .icon(IconName::Settings)
                            .tooltip_with_action(
                                t!("workspace.toolbar.settings"),
                                &ShowSettings,
                                Some(CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_settings(&ShowSettings, window, cx)
                            })),
                    ),
            )
    }

    /// "connection · database · schema.table" for the status bar.
    fn location(&self, cx: &App) -> SharedString {
        let Some(selection) = &self.selection else {
            return t!("workspace.no_connection").into();
        };
        let Some(config) = self.connections.read(cx).get(selection.connection) else {
            return t!("workspace.no_connection").into();
        };
        let mut parts = vec![config.name.clone()];
        parts.extend(selection.database.as_ref().map(ToString::to_string));
        let object = match (&selection.schema, &selection.table) {
            (Some(schema), Some(table)) => Some(format!("{schema}.{}", table.name)),
            (Some(schema), None) => Some(schema.to_string()),
            (None, Some(table)) => Some(table.name.clone()),
            (None, None) => None,
        };
        parts.extend(object);
        parts.join(" · ").into()
    }

    fn render_content(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(active) = self.active_tab.and_then(|ix| self.tabs.get(ix)) else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(t!("workspace.empty_hint")))
                .into_any_element();
        };
        let tabs = self.tabs.iter().enumerate().map(|(ix, tab)| {
            let (label, icon, busy): (SharedString, IconName, bool) = match tab {
                ContentTab::Table(view) => {
                    let view = view.read(cx);
                    let icon = match view.kind() {
                        TableKind::Table => IconName::Table,
                        TableKind::View => IconName::Eye,
                    };
                    (view.table().name.clone().into(), icon, false)
                }
                ContentTab::Query(view) => {
                    let view = view.read(cx);
                    let title = if view.is_dirty(cx) {
                        format!("{} ●", view.title()).into()
                    } else {
                        view.title().clone()
                    };
                    (title, IconName::FileCode, view.is_running())
                }
            };
            let dragged = DraggedTab {
                ix,
                label: label.clone(),
                icon,
            };
            Tab::new()
                // Room between the tab's edges and its icon and close button.
                .px_2()
                .label(label)
                // Drag onto another tab to take its place; middle-click closes.
                .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                .drag_over::<DraggedTab>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                    this.move_tab(dragged.ix, ix, window, cx)
                }))
                .on_aux_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.is_middle_click() {
                        cx.stop_propagation();
                        this.close_tab_at(ix, window, cx);
                    }
                }))
                .prefix(if busy {
                    Icon::new(IconName::Loader).small()
                } else {
                    Icon::new(icon).small()
                })
                .suffix(
                    Button::new(("close-tab", tab.entity_id().as_u64()))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip(t!("workspace.close_tab"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab_at(ix, window, cx);
                        })),
                )
        });
        let active = match active {
            ContentTab::Table(view) => view.clone().into_any_element(),
            ContentTab::Query(view) => view.clone().into_any_element(),
        };
        v_flex()
            .size_full()
            .child(
                TabBar::new("table-tabs")
                    .small()
                    .track_scroll(&self.tab_scroll)
                    .selected_index(self.active_tab.unwrap_or(0))
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.activate_tab(*ix, window, cx)
                    }))
                    .children(tabs),
            )
            .child(div().flex_1().min_h_0().child(active))
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let location = self.location(cx);
        let server = self
            .selection
            .as_ref()
            .and_then(|selection| {
                let config = self.connections.read(cx).get(selection.connection)?;
                let session = self.catalog.read(cx).session(selection.connection)?;
                let version = session.server_version();
                // MariaDB speaks the MySQL protocol but is its own product.
                let product = if version.contains("MariaDB") {
                    "MariaDB"
                } else {
                    config.kind.display_name()
                };
                let version = version.split("-MariaDB").next().unwrap_or(version);
                Some(SharedString::from(format!("{product} {version}")))
            })
            .unwrap_or_else(|| self.io_status.clone());

        v_flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::toggle_navigator))
            .on_action(cx.listener(Self::toggle_inspector))
            .on_action(cx.listener(Self::new_connection))
            .on_action(cx.listener(Self::new_folder))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::new_query))
            .on_action(cx.listener(Self::show_history))
            .on_action(cx.listener(Self::show_palette))
            .on_action(cx.listener(Self::show_settings))
            .on_action(cx.listener(Self::show_about))
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("workspace-columns")
                        .with_state(&self.columns)
                        .child(
                            resizable_panel()
                                .size(self.navigator_width)
                                .size_range(px(160.)..px(480.))
                                .fixed()
                                .visible(self.navigator_visible)
                                .child(self.navigator.clone()),
                        )
                        .child(resizable_panel().child(self.render_content(cx)))
                        .child(
                            resizable_panel()
                                .size(self.inspector_width)
                                .size_range(px(200.)..px(520.))
                                .fixed()
                                .visible(self.inspector_visible && self.inspector_applies())
                                .child(self.inspector.clone()),
                        ),
                ),
            )
            .child(StatusBar::new().left(location).right(server))
    }
}

/// A tab being dragged along the tab strip, drawn under the pointer.
#[derive(Clone)]
struct DraggedTab {
    ix: usize,
    label: SharedString,
    icon: IconName,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .text_color(cx.theme().popover_foreground)
            .text_sm()
            .shadow_md()
            .child(Icon::new(self.icon).small())
            .child(self.label.clone())
    }
}

/// The window and workspace that ⌘Q asks before quitting.
struct QuitTarget {
    window: AnyWindowHandle,
    workspace: WeakEntity<Workspace>,
}

impl Global for QuitTarget {}

/// Quit the app, asking first about unsaved queries.
pub fn request_quit(cx: &mut App) {
    // ⌘Q is handled while its window dispatches the key and cannot be
    // updated, so ask once that is over.
    cx.defer(ask_before_quit);
}

fn ask_before_quit(cx: &mut App) {
    let Some((window, workspace)) = cx
        .try_global::<QuitTarget>()
        .map(|target| (target.window, target.workspace.clone()))
    else {
        cx.quit();
        return;
    };
    let asked = window.update(cx, |_, window, cx| {
        workspace.update(cx, |this, cx| this.request_quit(window, cx))
    });
    if !matches!(asked, Ok(Ok(()))) {
        cx.quit();
    }
}

/// What waits on unsaved queries being saved or let go.
#[derive(Clone)]
enum AfterUnsaved {
    Quit,
    Close(Entity<QueryView>),
}

/// Save each of `pending` in turn, naming drafts on the way, then go on
/// with `then`. Cancelling a name, or a failed save, stops before it.
fn save_then(
    workspace: WeakEntity<Workspace>,
    mut pending: Vec<Entity<QueryView>>,
    then: AfterUnsaved,
    window: &mut Window,
    cx: &mut App,
) {
    if pending.is_empty() {
        workspace
            .update(cx, |this, cx| this.finish(&then, window, cx))
            .ok();
        return;
    }
    let view = pending.remove(0);
    // Show the tab, so a name prompt has its query behind it.
    workspace
        .update(cx, |this, cx| this.show_query(&view, window, cx))
        .ok();
    view.update(cx, |view, cx| {
        view.save_then(window, cx, move |window, cx| {
            save_then(workspace, pending, then, window, cx)
        })
    });
}

/// Report a failed store write as a notification on `window`.
fn notify_failure(
    task: Task<Result<(), String>>,
    title: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = title.into();
    let window_handle = window.window_handle();
    cx.spawn(async move |cx| {
        if let Err(err) = task.await {
            window_handle
                .update(cx, |_, window, cx| {
                    window.push_notification(Notification::error(err).title(title), cx)
                })
                .ok();
        }
    })
    .detach();
}
