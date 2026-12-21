//! Left column: saved connections and, below each open one, its databases,
//! schemas (Postgres), tables, and views.
//!
//! The tree is rebuilt from [`Connections`] and [`Catalog`] whenever either
//! changes. Expanding a node is what loads it: a connection connects (asking
//! for the password when none is stored), a database or schema lists its
//! children. Expansion state lives here, keyed by item id, so it survives the
//! rebuilds.
//!
//! Connections and their folders are arranged by dragging rows: next to
//! another row, into a folder, or below the last row.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use dataforge_core::layout::{Entry, Item, Target};
use dataforge_core::{
    ConnectionColor, ConnectionConfig, ConnectionId, DbKind, FolderId, Layout, PasswordMode,
    QueryId, SavedQuery,
};
use dataforge_driver::{TableInfo, TableKind, TableRef, is_system_namespace};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::Button,
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    notification::Notification,
    spinner::Spinner,
    tree::{Tree, TreeEvent, TreeItem, TreeState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::catalog::{Catalog, Children, Load, NodeKey};
use crate::connections::Connections;
use crate::password_prompt;
use crate::saved_queries::{self, SavedQueries};

/// Indent per tree level. Matches the `lg` spacing token (16 px).
const TREE_INDENT: f32 = 16.;
/// The chevron column, so rows with and without one line up.
const CHEVRON_WIDTH: f32 = 12.;
const COLOR_DOT: f32 = 8.;
/// The line showing where a dragged row will land.
const DROP_LINE: f32 = 2.;
/// The share of a folder row's height, at its top and bottom, that drops
/// next to the folder rather than into it.
const FOLDER_EDGE: f32 = 0.25;
/// While dragging, how close to the tree's top or bottom edge the pointer
/// must be to scroll it: about one row.
const EDGE_SCROLL_ZONE: f32 = 32.;
/// The fastest the tree scrolls while dragging, per step, at the very edge.
const EDGE_SCROLL_STEP: f32 = 12.;
/// How often the tree scrolls while the pointer rests near an edge.
const EDGE_SCROLL_EVERY: Duration = Duration::from_millis(16);

/// How far to scroll per step with the pointer at `y` in a tree spanning
/// `top..bottom`: negative to scroll up, faster the nearer the edge, zero
/// away from both.
fn edge_scroll_step(top: Pixels, bottom: Pixels, y: Pixels) -> f32 {
    let zone = px(EDGE_SCROLL_ZONE);
    let speed = |distance: Pixels| EDGE_SCROLL_STEP * (1. - (distance / zone).clamp(0., 1.));
    if y - top < zone {
        -speed(y - top)
    } else if bottom - y < zone {
        speed(bottom - y)
    } else {
        0.
    }
}

/// How far below and right of the pointer the drag preview sits.
const DRAG_PREVIEW_GAP: f32 = 12.;

/// Where in a connection a tree node sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub connection: ConnectionId,
    pub database: Option<SharedString>,
    pub schema: Option<SharedString>,
    pub table: Option<TableInfo>,
}

impl Selection {
    fn connection(connection: ConnectionId) -> Self {
        Self {
            connection,
            database: None,
            schema: None,
            table: None,
        }
    }

    /// Where a table sits, for a table opened outside the tree.
    pub fn of_table(connection: ConnectionId, table: &TableRef, kind: TableKind) -> Self {
        Self {
            connection,
            database: Some(table.database.clone().into()),
            schema: table.schema.clone().map(Into::into),
            table: Some(TableInfo {
                name: table.name.clone(),
                kind,
            }),
        }
    }

    /// The selected table, if a table is selected.
    pub fn table_ref(&self) -> Option<TableRef> {
        Some(TableRef {
            database: self.database.as_ref()?.to_string(),
            schema: self.schema.as_ref().map(ToString::to_string),
            name: self.table.as_ref()?.name.clone(),
        })
    }
}

#[derive(Clone)]
pub enum NavigatorEvent {
    Selected(Option<Selection>),
    /// Show the table's rows; the selection names a table.
    OpenTable(Selection),
    /// Open a query tab on the selected connection and database; with a
    /// table selected, starting from a `SELECT` of it.
    NewQuery(Selection),
    /// Open a saved query in a tab.
    OpenQuery(QueryId),
    RenameQuery(QueryId),
    /// File a saved query in a folder, or take it out of one.
    MoveQuery(QueryId),
    DeleteQuery(QueryId),
    /// Rename a folder of saved queries under `connection` (`None` for the
    /// queries whose connection was deleted).
    RenameQueryFolder {
        connection: Option<ConnectionId>,
        name: String,
    },
    /// Add a connection, in a folder or at the top level.
    NewConnection(Option<FolderId>),
    Edit(ConnectionId),
    Duplicate(ConnectionId),
    Delete(ConnectionId),
}

#[derive(Debug, Clone, PartialEq)]
enum Status {
    Loading,
    Failed(SharedString),
    Empty,
    /// Tables are loaded but none matches the search.
    NoMatch,
}

#[derive(Debug, Clone, PartialEq)]
enum Row {
    /// A folder of connections.
    ConnectionFolder(FolderId),
    Connection(ConnectionId),
    Database {
        key: NodeKey,
        system: bool,
    },
    Schema {
        key: NodeKey,
        system: bool,
    },
    Folder,
    /// A folder of saved queries, named by the user.
    QueryFolder {
        connection: Option<ConnectionId>,
        name: String,
    },
    Table(TableInfo),
    SavedQuery(QueryId),
    Status(Status),
}

#[derive(Debug, Clone)]
struct Node {
    row: Row,
    /// None for group folders, which belong to no connection.
    scope: Option<Selection>,
}

/// Tree item id for a connection row.
fn connection_item_id(id: ConnectionId) -> SharedString {
    format!("conn/{id}").into()
}

fn folder_item_id(id: FolderId) -> SharedString {
    format!("folder/{id}").into()
}

/// Ids below a connection extend their parent's, so they are unique and
/// stable across rebuilds. The separator cannot appear in a name.
fn child_id(parent: &str, tag: char, name: &str) -> SharedString {
    format!("{parent}\u{1f}{tag}{name}").into()
}

/// The result of turning the connection list and catalog into tree items.
#[derive(Default)]
struct Built {
    items: Vec<TreeItem>,
    nodes: HashMap<SharedString, Node>,
    /// Expanded nodes nothing has been loaded for yet.
    to_load: Vec<NodeKey>,
    /// Expanded connections that are not open (anymore), shown collapsed.
    collapsed: Vec<SharedString>,
}

impl Built {
    /// The bottom row of the tree as shown.
    fn last_row(&self) -> Option<SharedString> {
        let mut item = self.items.last()?;
        while item.is_expanded()
            && let Some(child) = item.children.last()
        {
            item = child;
        }
        Some(item.id.clone())
    }
}

struct Builder<'a> {
    loads: &'a HashMap<NodeKey, Load>,
    queries: &'a [SavedQuery],
    connected: &'a dyn Fn(ConnectionId) -> bool,
    expanded: &'a HashMap<SharedString, bool>,
    /// Lowercase text table names must contain; empty shows them all.
    filter: &'a str,
    out: Built,
}

impl<'a> Builder<'a> {
    /// The tree for `connections`, arranged as `layout` says.
    fn build(mut self, layout: &Layout, connections: &[ConnectionConfig]) -> Built {
        let config = |id: &ConnectionId| connections.iter().find(|config| config.id == *id);
        for entry in &layout.entries {
            let item = match entry {
                Entry::Connection(id) => match config(id) {
                    Some(config) => self.connection(config),
                    None => continue,
                },
                Entry::Folder(folder) => {
                    let id = folder_item_id(folder.id);
                    self.add(&id, Row::ConnectionFolder(folder.id), None);
                    let mut children: Vec<_> = folder
                        .connections
                        .iter()
                        .filter_map(config)
                        .map(|config| self.connection(config))
                        .collect();
                    if children.is_empty() {
                        let empty = child_id(&id, '!', "");
                        self.add(&empty, Row::Status(Status::Empty), None);
                        children.push(TreeItem::new(empty, t!("navigator.empty")).disabled(true));
                    }
                    let expanded = self.is_expanded(&id, true);
                    TreeItem::new(id, folder.name.clone())
                        .folder(true)
                        .expanded(expanded)
                        .children(children)
                }
            };
            self.out.items.push(item);
        }
        // Queries whose connection was deleted.
        let orphans: Vec<&SavedQuery> = self
            .queries
            .iter()
            .filter(|query| query.connection.is_none())
            .collect();
        if !orphans.is_empty() {
            let item = self.queries_folder(
                &"orphans".into(),
                &t!("navigator.orphan_queries"),
                &orphans,
                None,
            );
            self.out.items.push(item);
        }
        self.out
    }

    /// A folder of saved queries, collapsed until opened.
    fn queries_folder(
        &mut self,
        parent: &SharedString,
        label: &str,
        queries: &[&SavedQuery],
        scope: Option<Selection>,
    ) -> TreeItem {
        let id = child_id(parent, 'Q', "");
        self.add(&id, Row::Folder, scope.clone());
        let expanded = self.is_expanded(&id, false);
        let item = TreeItem::new(id.clone(), format!("{label} ({})", queries.len()))
            .folder(true)
            .expanded(expanded);
        if !expanded {
            return item;
        }
        // The user's folders first, by name, then the queries in none.
        let mut folders: BTreeMap<String, Vec<&SavedQuery>> = BTreeMap::new();
        let mut loose = Vec::new();
        for query in queries {
            match query.folder.as_deref().filter(|name| !name.is_empty()) {
                Some(name) => folders.entry(name.to_owned()).or_default().push(*query),
                None => loose.push(*query),
            }
        }
        let mut rows = Vec::new();
        for (name, members) in folders {
            let folder_id = child_id(&id, 'f', &name);
            let row = Row::QueryFolder {
                connection: scope.as_ref().map(|scope| scope.connection),
                name: name.clone(),
            };
            self.add(&folder_id, row, scope.clone());
            let expanded = self.is_expanded(&folder_id, true);
            let mut folder =
                TreeItem::new(folder_id.clone(), format!("{name} ({})", members.len()))
                    .folder(true)
                    .expanded(expanded);
            if expanded {
                for query in members {
                    folder = folder.child(self.saved_query(&folder_id, query, &scope));
                }
            }
            rows.push(folder);
        }
        for query in loose {
            rows.push(self.saved_query(&id, query, &scope));
        }
        item.children(rows)
    }

    fn saved_query(
        &mut self,
        parent: &SharedString,
        query: &SavedQuery,
        scope: &Option<Selection>,
    ) -> TreeItem {
        let query_id = child_id(parent, 'q', &query.id.to_string());
        let query_scope = scope.clone().map(|scope| Selection {
            database: query.database.clone().map(Into::into),
            ..scope
        });
        self.add(&query_id, Row::SavedQuery(query.id), query_scope);
        TreeItem::new(query_id, query.name.clone())
    }

    fn is_expanded(&self, id: &SharedString, default: bool) -> bool {
        self.expanded.get(id).copied().unwrap_or(default)
    }

    fn add(&mut self, id: &SharedString, row: Row, scope: Option<Selection>) {
        self.out.nodes.insert(id.clone(), Node { row, scope });
    }

    fn connection(&mut self, config: &ConnectionConfig) -> TreeItem {
        let id = connection_item_id(config.id);
        let key = NodeKey::Connection(config.id);
        let scope = Selection::connection(config.id);
        self.add(&id, Row::Connection(config.id), Some(scope.clone()));

        let mut expanded = self.is_expanded(&id, false);
        if expanded && !self.loads.contains_key(&key) {
            expanded = false;
            self.out.collapsed.push(id.clone());
        }
        let item = TreeItem::new(id.clone(), config.name.clone())
            .folder(true)
            .expanded(expanded);
        if !expanded {
            return item;
        }
        let mut children = self.lazy_children(&id, &key, &scope, |this, children| {
            let Children::Databases(databases) = children else {
                return Vec::new();
            };
            databases
                .iter()
                .map(|db| this.database(&id, config, db, &scope))
                .collect()
        });
        let queries: Vec<&SavedQuery> = self
            .queries
            .iter()
            .filter(|query| query.connection == Some(config.id))
            .collect();
        if !queries.is_empty() {
            children.push(self.queries_folder(
                &id,
                &t!("navigator.queries"),
                &queries,
                Some(scope.clone()),
            ));
        }
        item.children(children)
    }

    fn database(
        &mut self,
        parent: &SharedString,
        config: &ConnectionConfig,
        name: &SharedString,
        parent_scope: &Selection,
    ) -> TreeItem {
        let id = child_id(parent, 'd', name);
        let key = NodeKey::Database(config.id, name.clone());
        let scope = Selection {
            database: Some(name.clone()),
            ..parent_scope.clone()
        };
        let system = is_system_namespace(config.kind, name);
        self.add(
            &id,
            Row::Database {
                key: key.clone(),
                system,
            },
            Some(scope.clone()),
        );

        // The connection's own database opens with it.
        let is_default = config.database.as_deref() == Some(name.as_ref());
        let expanded = self.is_expanded(&id, is_default);
        let item = TreeItem::new(id.clone(), name.clone())
            .folder(true)
            .expanded(expanded);
        if !expanded {
            return item;
        }
        let kind = config.kind;
        let children = self.lazy_children(&id, &key, &scope, |this, children| match children {
            Children::Schemas(schemas) => schemas
                .iter()
                .map(|schema| this.schema(&id, kind, &key, schema, &scope))
                .collect(),
            Children::Tables(tables) => this.tables(&id, tables, &scope),
            Children::Databases(_) => Vec::new(),
        });
        item.children(children)
    }

    fn schema(
        &mut self,
        parent: &SharedString,
        kind: DbKind,
        database: &NodeKey,
        name: &SharedString,
        parent_scope: &Selection,
    ) -> TreeItem {
        let NodeKey::Database(connection, db) = database else {
            unreachable!("schemas sit under databases");
        };
        let id = child_id(parent, 's', name);
        let key = NodeKey::Schema(*connection, db.clone(), name.clone());
        let scope = Selection {
            schema: Some(name.clone()),
            ..parent_scope.clone()
        };
        let system = is_system_namespace(kind, name);
        self.add(
            &id,
            Row::Schema {
                key: key.clone(),
                system,
            },
            Some(scope.clone()),
        );

        // `public` is where most tables live; open it with its database.
        let expanded = self.is_expanded(&id, name == "public");
        let item = TreeItem::new(id.clone(), name.clone())
            .folder(true)
            .expanded(expanded);
        if !expanded {
            return item;
        }
        let children = self.lazy_children(&id, &key, &scope, |this, children| match children {
            Children::Tables(tables) => this.tables(&id, tables, &scope),
            _ => Vec::new(),
        });
        item.children(children)
    }

    /// A "Tables" folder, and a "Views" folder when there are any views.
    fn tables(
        &mut self,
        parent: &SharedString,
        all: &[TableInfo],
        scope: &Selection,
    ) -> Vec<TreeItem> {
        if all.is_empty() {
            return Vec::new();
        }
        let filter = self.filter;
        let (tables, views): (Vec<_>, Vec<_>) = all
            .iter()
            .filter(|table| filter.is_empty() || table.name.to_lowercase().contains(filter))
            .partition(|table| table.kind == TableKind::Table);
        if filter.is_empty() {
            let mut folders =
                vec![self.folder(parent, 'T', &t!("navigator.tables"), &tables, true, scope)];
            if !views.is_empty() {
                folders.push(self.folder(
                    parent,
                    'V',
                    &t!("navigator.views"),
                    &views,
                    false,
                    scope,
                ));
            }
            return folders;
        }
        // Searching: only folders with matches, open so the matches show.
        let mut folders = Vec::new();
        if !tables.is_empty() {
            folders.push(self.folder(parent, 'T', &t!("navigator.tables"), &tables, true, scope));
        }
        if !views.is_empty() {
            folders.push(self.folder(parent, 'V', &t!("navigator.views"), &views, true, scope));
        }
        if folders.is_empty() {
            folders.push(self.status(parent, Status::NoMatch, scope));
        }
        folders
    }

    fn folder(
        &mut self,
        parent: &SharedString,
        tag: char,
        label: &str,
        tables: &[&TableInfo],
        default_expanded: bool,
        scope: &Selection,
    ) -> TreeItem {
        let id = child_id(parent, tag, "");
        self.add(&id, Row::Folder, Some(scope.clone()));
        let expanded = !self.filter.is_empty() || self.is_expanded(&id, default_expanded);
        let item = TreeItem::new(id.clone(), format!("{label} ({})", tables.len()))
            .folder(true)
            .expanded(expanded);
        if !expanded {
            return item;
        }
        if tables.is_empty() {
            return item.child(self.status(&id, Status::Empty, scope));
        }
        let rows: Vec<_> = tables
            .iter()
            .map(|table| {
                let table_id = child_id(&id, 't', &table.name);
                let table_scope = Selection {
                    table: Some((*table).clone()),
                    ..scope.clone()
                };
                self.add(&table_id, Row::Table((*table).clone()), Some(table_scope));
                TreeItem::new(table_id, table.name.clone())
            })
            .collect();
        item.children(rows)
    }

    fn status(&mut self, parent: &SharedString, status: Status, scope: &Selection) -> TreeItem {
        let id = child_id(parent, '!', "");
        let label = match &status {
            Status::Loading => SharedString::from(t!("navigator.loading")),
            Status::Failed(err) => err.clone(),
            Status::Empty => t!("navigator.empty").into(),
            Status::NoMatch => t!("navigator.no_match").into(),
        };
        self.add(&id, Row::Status(status), Some(scope.clone()));
        TreeItem::new(id, label).disabled(true)
    }

    /// The children of a node loaded from the server: what `build` makes of
    /// them once loaded, or one row saying why there are none.
    fn lazy_children(
        &mut self,
        parent: &SharedString,
        key: &NodeKey,
        scope: &Selection,
        build: impl FnOnce(&mut Self, &'a Children) -> Vec<TreeItem>,
    ) -> Vec<TreeItem> {
        let status = match self.loads.get(key) {
            Some(Load::Loaded(children)) => {
                let items = build(self, children);
                if !items.is_empty() {
                    return items;
                }
                Status::Empty
            }
            Some(Load::Failed(err)) => Status::Failed(err.clone()),
            Some(Load::Loading(_)) => Status::Loading,
            None => {
                if (self.connected)(key.connection()) {
                    self.out.to_load.push(key.clone());
                }
                Status::Loading
            }
        };
        vec![self.status(parent, status, scope)]
    }
}

pub(crate) fn color_of(color: ConnectionColor, cx: &App) -> Option<Hsla> {
    let theme = cx.theme();
    Some(match color {
        ConnectionColor::None => return None,
        ConnectionColor::Red => theme.red,
        ConnectionColor::Yellow => theme.yellow,
        ConnectionColor::Green => theme.green,
        ConnectionColor::Cyan => theme.cyan,
        ConnectionColor::Blue => theme.blue,
        ConnectionColor::Magenta => theme.magenta,
    })
}

/// Where the drop indicator is drawn on a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Above,
    Below,
    /// Over the whole row: into the folder.
    Onto,
    /// Below the bottom row, from the top level's indent: the end of it.
    End,
}

/// Where a dragged row would land, and the row that shows it.
#[derive(Debug, Clone, PartialEq)]
struct DropHint {
    row: SharedString,
    mark: Mark,
    target: Target,
}

/// A connection or folder being dragged; also its drag preview.
#[derive(Clone)]
struct Dragged {
    item: Item,
    label: SharedString,
    icon: IconName,
    /// Where the pointer grabbed the row. The preview is drawn from the
    /// row's corner, so this moves it beside the pointer, off the row the
    /// pointer is over.
    grab: Point<Pixels>,
}

impl Render for Dragged {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let pill = h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .text_sm()
            .shadow_md()
            .child(Icon::new(self.icon).small())
            .child(self.label.clone());
        div()
            .pl(self.grab.x + px(DRAG_PREVIEW_GAP))
            .pt(self.grab.y + px(DRAG_PREVIEW_GAP))
            .child(pill)
    }
}

/// What a row's menu item does to the navigator.
type MenuAction = Box<dyn Fn(&mut Navigator, &mut Window, &mut Context<Navigator>)>;

pub struct Navigator {
    connections: Entity<Connections>,
    catalog: Entity<Catalog>,
    saved_queries: Entity<SavedQueries>,
    tree: Entity<TreeState>,
    search: Entity<InputState>,
    /// The search text, lowercased and trimmed.
    filter: String,
    nodes: Rc<HashMap<SharedString, Node>>,
    /// Expansion the user chose, overriding each node's default.
    expanded: HashMap<SharedString, bool>,
    selected: Option<SharedString>,
    selection: Option<Selection>,
    /// Watches an open password prompt, to collapse its connection when the
    /// prompt is dismissed.
    prompt: Option<Subscription>,
    /// Where a dragged row would land, while one is over the tree.
    drop_hint: Option<DropHint>,
    /// The bottom row, and where it ends once a drag has measured it:
    /// below it, a drop goes to the end of the top level.
    last_row: Option<SharedString>,
    last_row_bottom: Option<Pixels>,
    /// A row to select once the tree has it, such as a new folder.
    pending_select: Option<SharedString>,
    /// Pixels per step to scroll by while a drag rests near an edge, and
    /// whether the task stepping it is running.
    edge_scroll: f32,
    edge_scrolling: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NavigatorEvent> for Navigator {}

impl Navigator {
    pub fn new(
        connections: Entity<Connections>,
        catalog: Entity<Catalog>,
        saved_queries: Entity<SavedQueries>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let selection = cx.observe(&tree, |this, _, cx| this.selection_changed(cx));
        let expansion = cx.subscribe_in(&tree, window, |this, _, event, window, cx| match event {
            TreeEvent::Expanded(id) => this.expanded(id.clone(), window, cx),
            TreeEvent::Collapsed(id) => {
                this.expanded.insert(id.clone(), false);
            }
        });
        let saved = cx.observe(&connections, |this, _, cx| this.rebuild(cx));
        let loaded = cx.observe(&catalog, |this, _, cx| this.rebuild(cx));
        let queries = cx.observe(&saved_queries, |this, _, cx| this.rebuild(cx));
        let search = cx
            .new(|cx| InputState::new(window, cx).placeholder(t!("navigator.search_placeholder")));
        let searched = cx.subscribe(&search, |this, search, event, cx| {
            if matches!(event, InputEvent::Change) {
                let filter = search.read(cx).value().trim().to_lowercase();
                if filter != this.filter {
                    this.filter = filter;
                    this.rebuild(cx);
                }
            }
        });
        let mut this = Self {
            connections,
            catalog,
            saved_queries,
            tree,
            search,
            filter: String::new(),
            nodes: Rc::default(),
            expanded: HashMap::new(),
            selected: None,
            selection: None,
            prompt: None,
            drop_hint: None,
            last_row: None,
            last_row_bottom: None,
            pending_select: None,
            edge_scroll: 0.,
            edge_scrolling: false,
            _subscriptions: vec![selection, expansion, saved, loaded, queries, searched],
        };
        this.rebuild(cx);
        this
    }

    fn selection_changed(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .tree
            .read(cx)
            .selected_item()
            .map(|item| item.id.clone());
        if selected == self.selected {
            return;
        }
        self.selected = selected;
        let selection = self
            .selected
            .as_ref()
            .and_then(|id| self.nodes.get(id))
            .and_then(|node| node.scope.clone());
        if selection != self.selection {
            self.selection = selection.clone();
            cx.emit(NavigatorEvent::Selected(selection));
        }
    }

    fn select_item(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        self.tree.update(cx, |tree, cx| {
            let index = tree.index_of(id);
            tree.set_selected_index(index, cx);
        });
        self.selection_changed(cx);
    }

    /// Rebuild the tree, keeping the selection on the same item when it is
    /// still there, and start loading whatever is expanded but not loaded.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let catalog = self.catalog.read(cx);
        let connected = |id| catalog.is_connected(id);
        let built = Builder {
            loads: catalog.loads(),
            queries: self.saved_queries.read(cx).items(),
            connected: &connected,
            expanded: &self.expanded,
            filter: &self.filter,
            out: Built::default(),
        }
        .build(
            self.connections.read(cx).layout(),
            self.connections.read(cx).items(),
        );

        self.last_row = built.last_row();
        self.last_row_bottom = None;
        for id in built.collapsed {
            self.expanded.insert(id, false);
        }
        self.nodes = Rc::new(built.nodes);
        let selected = self.selected.clone();
        self.tree.update(cx, |tree, cx| {
            tree.set_items(built.items, cx);
            let index = selected.and_then(|id| tree.index_of(&id));
            tree.set_selected_index(index, cx);
        });
        if self
            .selected
            .as_ref()
            .is_some_and(|id| !self.nodes.contains_key(id))
        {
            self.selected = None;
            self.selection = None;
            cx.emit(NavigatorEvent::Selected(None));
        }
        if let Some(id) = self
            .pending_select
            .take_if(|id| self.nodes.contains_key(id))
        {
            self.select_item(&id, cx);
        }
        if !built.to_load.is_empty() {
            self.catalog.update(cx, |catalog, cx| {
                for key in built.to_load {
                    catalog.load_children(key, cx);
                }
            });
        }
        cx.notify();
    }

    fn expanded(&mut self, id: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded.insert(id.clone(), true);
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        match &node.row {
            Row::Connection(connection) => {
                let connection = *connection;
                self.ensure_connected(connection, window, cx);
                // Its rows may have been built while it was collapsed, so
                // build them now; a connection still being opened shows as
                // loading until the catalog changes.
                self.rebuild(cx);
            }
            Row::Database { key, .. } | Row::Schema { key, .. } => {
                let key = key.clone();
                let stale = matches!(
                    self.catalog.read(cx).load(&key),
                    None | Some(Load::Failed(_))
                );
                if stale {
                    self.catalog
                        .update(cx, |catalog, cx| catalog.load_children(key, cx));
                } else {
                    self.rebuild(cx);
                }
            }
            // Folders hold what is already known; build their rows now.
            _ => self.rebuild(cx),
        }
    }

    /// Open `id`, using its stored password or asking for one.
    pub(crate) fn ensure_connected(
        &mut self,
        id: ConnectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let catalog = self.catalog.read(cx);
        if catalog.is_connected(id) {
            let key = NodeKey::Connection(id);
            if matches!(catalog.load(&key), None | Some(Load::Failed(_))) {
                self.catalog
                    .update(cx, |catalog, cx| catalog.load_children(key, cx));
            }
            return;
        }
        if catalog.is_connecting(id) {
            return;
        }
        let Some(config) = self.connections.read(cx).get(id).cloned() else {
            return;
        };
        self.catalog
            .update(cx, |catalog, cx| catalog.begin_connect(id, cx));

        if config.kind.is_file() {
            self.connect(config, None, window, cx);
            return;
        }
        match config.password_mode {
            PasswordMode::AskEveryTime => self.ask_password(config, false, window, cx),
            PasswordMode::Keyring => {
                let stored = self.connections.read(cx).password(id, cx);
                cx.spawn_in(window, async move |this, cx| {
                    let stored = stored.await;
                    this.update_in(cx, |this, window, cx| match stored {
                        Ok(Some(password)) => this.connect(config, Some(password), window, cx),
                        Ok(None) => this.ask_password(config, true, window, cx),
                        Err(err) => {
                            tracing::warn!("reading password for {id}: {err}");
                            this.ask_password(config, false, window, cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    /// Connect with a stored password (none for a SQLite file), reporting a
    /// failure in a notification as well as in the tree, where the row has
    /// too little room for it.
    fn connect(
        &mut self,
        config: ConnectionConfig,
        password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let attempt = self
            .catalog
            .update(cx, |catalog, cx| catalog.connect(config.id, password, cx));
        cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = attempt.await {
                cx.update(|window, cx| {
                    window.push_notification(
                        Notification::error(err)
                            .title(t!("navigator.connect_failed", name = config.name)),
                        cx,
                    )
                })
                .ok();
            }
        })
        .detach();
    }

    fn ask_password(
        &mut self,
        config: ConnectionConfig,
        offer_remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = config.id;
        let prompt = password_prompt::ask(
            self.catalog.clone(),
            self.connections.clone(),
            config,
            offer_remember,
            window,
            cx,
        );
        // Only the dialog holds the prompt, so it is released on close.
        self.prompt = Some(cx.observe_release(&prompt, move |this, prompt, cx| {
            if !prompt.connected() {
                this.catalog
                    .update(cx, |catalog, cx| catalog.cancel_connect(id, cx));
                this.expanded.insert(connection_item_id(id), false);
                this.rebuild(cx);
            }
        }));
    }

    fn open_connection(&mut self, id: ConnectionId, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded.insert(connection_item_id(id), true);
        self.ensure_connected(id, window, cx);
        self.rebuild(cx);
    }

    fn close_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        self.expanded.insert(connection_item_id(id), false);
        self.catalog
            .update(cx, |catalog, cx| catalog.disconnect(id, cx));
    }

    fn refresh(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        self.catalog
            .update(cx, |catalog, cx| catalog.refresh(key, cx));
    }

    /// Change where connections and folders sit, reporting a failure.
    fn arrange(
        &mut self,
        change: impl FnOnce(&mut Layout) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = self
            .connections
            .update(cx, |connections, cx| connections.arrange(change, cx));
        cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = task.await {
                cx.update(|window, cx| {
                    window.push_notification(
                        Notification::error(err).title(t!("navigator.arrange_failed")),
                        cx,
                    )
                })
                .ok();
            }
        })
        .detach();
    }

    /// Ask for a name and add an empty folder at the end of the top level.
    pub fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        saved_queries::ask_folder_name(
            t!("navigator.new_folder_title"),
            "",
            window,
            cx,
            move |name, window, cx| {
                this.update(cx, |this, cx| {
                    let mut created = None;
                    this.arrange(
                        |layout| {
                            created = Some(layout.add_folder(name));
                            true
                        },
                        window,
                        cx,
                    );
                    if let Some(folder) = created {
                        let id = folder_item_id(folder);
                        this.expanded.insert(id.clone(), true);
                        this.pending_select = Some(id);
                    }
                })
                .ok();
            },
        );
    }

    fn rename_folder(&mut self, id: FolderId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self
            .connections
            .read(cx)
            .layout()
            .folder(id)
            .map(|folder| folder.name.clone())
        else {
            return;
        };
        let this = cx.entity().downgrade();
        saved_queries::ask_folder_name(
            t!("navigator.rename_folder_title"),
            current,
            window,
            cx,
            move |name, window, cx| {
                this.update(cx, |this, cx| {
                    this.arrange(|layout| layout.rename_folder(id, name), window, cx)
                })
                .ok();
            },
        );
    }

    /// The connection or folder a row shows.
    fn item_of(&self, row: &SharedString) -> Option<Item> {
        match self.nodes.get(row)?.row {
            Row::Connection(id) => Some(Item::Connection(id)),
            Row::ConnectionFolder(id) => Some(Item::Folder(id)),
            _ => None,
        }
    }

    /// Follow a drag across a row: `bounds` are the row's, `position` the
    /// pointer's. Every row hears every move; only the one under the
    /// pointer sets the hint.
    fn drag_over_row(
        &mut self,
        row: SharedString,
        expanded: bool,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        dragged: Item,
        cx: &mut Context<Self>,
    ) {
        if self.last_row.as_ref() == Some(&row) {
            self.last_row_bottom = Some(bounds.bottom());
        }
        if !bounds.contains(&position) {
            return;
        }
        let fraction = (position.y - bounds.top()) / bounds.size.height;
        let hint = self.item_of(&row).and_then(|over| {
            let before = (Mark::Above, Target::Before(over));
            let after = (Mark::Below, Target::After(over));
            let (mark, target) = match over {
                // An open folder's lower edge is its first child's place.
                Item::Folder(_) if fraction < FOLDER_EDGE => before,
                Item::Folder(_) if fraction > 1. - FOLDER_EDGE && !expanded => after,
                Item::Folder(folder) => match dragged {
                    Item::Connection(_) => (Mark::Onto, Target::Into(folder)),
                    Item::Folder(_) if fraction < 0.5 => before,
                    Item::Folder(_) if !expanded => after,
                    Item::Folder(_) => return None,
                },
                Item::Connection(_) if fraction < 0.5 => before,
                Item::Connection(_) => after,
            };
            Some(DropHint {
                row: row.clone(),
                mark,
                target,
            })
        });
        self.set_drop_hint(hint, dragged, cx);
    }

    /// Follow a drag across the tree as a whole, which hears each move
    /// before its rows: outside, nothing is hinted; below the bottom row, a
    /// drop goes to the end of the top level.
    fn drag_over_tree(
        &mut self,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        dragged: Item,
        cx: &mut Context<Self>,
    ) {
        let inside = bounds.contains(&position);
        self.edge_scroll = if inside {
            edge_scroll_step(bounds.top(), bounds.bottom(), position.y)
        } else {
            0.
        };
        if self.edge_scroll != 0. && !self.edge_scrolling {
            self.edge_scrolling = true;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(EDGE_SCROLL_EVERY).await;
                    let more = this.update(cx, |this, cx| this.edge_scroll_tick(cx));
                    if !more.unwrap_or(false) {
                        break;
                    }
                }
            })
            .detach();
        }
        if !inside {
            self.set_drop_hint(None, dragged, cx);
        } else if self
            .last_row_bottom
            .is_some_and(|bottom| position.y > bottom)
        {
            let hint = self.last_row.clone().map(|row| DropHint {
                row,
                mark: Mark::End,
                target: Target::End,
            });
            self.set_drop_hint(hint, dragged, cx);
        }
    }

    /// Scroll one step while a drag rests near an edge; false once it has
    /// moved away or ended. Rows move under a still pointer as the tree
    /// scrolls, so the hint is dropped until the pointer moves again.
    fn edge_scroll_tick(&mut self, cx: &mut Context<Self>) -> bool {
        if self.edge_scroll == 0. || !cx.has_active_drag() {
            self.edge_scroll = 0.;
            self.edge_scrolling = false;
            return false;
        }
        let handle = self
            .tree
            .read(cx)
            .scroll_handle()
            .0
            .borrow()
            .base_handle
            .clone();
        let offset = handle.offset();
        // Offsets run from 0 at the top to -max at the bottom.
        let y = (offset.y - px(self.edge_scroll))
            .round()
            .clamp(-handle.max_offset().y, px(0.));
        if y != offset.y {
            handle.set_offset(point(offset.x, y));
            self.drop_hint = None;
            self.last_row_bottom = None;
            cx.notify();
        }
        true
    }

    fn set_drop_hint(&mut self, hint: Option<DropHint>, dragged: Item, cx: &mut Context<Self>) {
        let layout = self.connections.read(cx).layout();
        let hint = hint.filter(|hint| layout.can_move(dragged, hint.target));
        if hint != self.drop_hint {
            self.drop_hint = hint;
            cx.notify();
        }
    }

    fn drop_dragged(&mut self, dragged: Item, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hint) = self.drop_hint.take() else {
            return;
        };
        cx.notify();
        if let Target::Into(folder) = hint.target {
            self.expanded.insert(folder_item_id(folder), true);
        }
        self.arrange(|layout| layout.move_item(dragged, hint.target), window, cx);
    }

    /// The menu for the navigator's blank area, below or without rows.
    fn blank_menu(
        &self,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let target = cx.entity().downgrade();
        move |menu, _, _| {
            let (new_connection, new_folder) = (target.clone(), target.clone());
            menu.item(
                PopupMenuItem::new(t!("navigator.menu.new_connection")).on_click(
                    move |_, _, cx| {
                        new_connection
                            .update(cx, |_, cx| cx.emit(NavigatorEvent::NewConnection(None)))
                            .ok();
                    },
                ),
            )
            .item(
                PopupMenuItem::new(t!("navigator.menu.new_folder")).on_click(
                    move |_, window, cx| {
                        new_folder
                            .update(cx, |this, cx| this.new_folder(window, cx))
                            .ok();
                    },
                ),
            )
        }
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let connections = self.connections.read(cx);
        let message: SharedString = match (connections.is_loaded(), connections.load_error()) {
            (false, _) => t!("navigator.loading").into(),
            (true, Some(err)) => t!("navigator.load_connections_failed", error = err).into(),
            (true, None) => t!("navigator.no_connections").into(),
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .px_3()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(message)
            .child(
                Button::new("navigator-new-connection")
                    .small()
                    .outline()
                    .icon(IconName::Plus)
                    .label(t!("navigator.new_connection"))
                    .on_click(
                        cx.listener(|_, _, _, cx| cx.emit(NavigatorEvent::NewConnection(None))),
                    ),
            )
            .context_menu(self.blank_menu(cx))
            .into_any_element()
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let nodes = self.nodes.clone();
        let menu_nodes = self.nodes.clone();
        let connections = self.connections.downgrade();
        let catalog = self.catalog.downgrade();
        let menu_catalog = self.catalog.downgrade();
        let menu_target = cx.entity().downgrade();
        let open_target = cx.entity().downgrade();
        let drag_target = cx.entity().downgrade();
        let tree_target = cx.entity().downgrade();
        let drop_target = cx.entity().downgrade();
        let drop_hint = self.drop_hint.clone();

        let tree = Tree::new(&self.tree, move |_, entry, _, _, cx| {
            let item_id = entry.item().id.clone();
            let node = nodes.get(&item_id);
            let row = node.map(|node| &node.row);
            let theme = cx.theme();
            let (muted, danger) = (theme.muted_foreground, theme.danger);

            let chevron = match (entry.is_folder(), entry.is_expanded()) {
                (false, _) => div().w(px(CHEVRON_WIDTH)).into_any_element(),
                (true, true) => Icon::new(IconName::ChevronDown).xsmall().into_any_element(),
                (true, false) => Icon::new(IconName::ChevronRight)
                    .xsmall()
                    .into_any_element(),
            };
            let mut label_color = None;
            let mut dot = None;
            let icon = match row {
                Some(Row::Connection(id)) => {
                    let config = connections
                        .upgrade()
                        .and_then(|c| c.read(cx).get(*id).cloned());
                    dot = config
                        .and_then(|config| color_of(config.color, cx))
                        .map(|color| div().size(px(COLOR_DOT)).rounded_full().bg(color));
                    let connected = catalog
                        .upgrade()
                        .is_some_and(|catalog| catalog.read(cx).is_connected(*id));
                    let icon = Icon::new(IconName::Server).small();
                    Some(if connected {
                        icon.into_any_element()
                    } else {
                        icon.text_color(muted).into_any_element()
                    })
                }
                Some(Row::Database { system, .. }) => {
                    label_color = system.then_some(muted);
                    Some(Icon::new(IconName::Database).small().into_any_element())
                }
                Some(Row::Schema { system, .. }) => {
                    label_color = system.then_some(muted);
                    Some(Icon::new(IconName::Layers).small().into_any_element())
                }
                Some(Row::Table(table)) => Some(
                    Icon::new(match table.kind {
                        TableKind::Table => IconName::Table,
                        TableKind::View => IconName::Eye,
                    })
                    .small()
                    .into_any_element(),
                ),
                Some(Row::SavedQuery(_)) => {
                    Some(Icon::new(IconName::FileCode).small().into_any_element())
                }
                Some(Row::Status(Status::Loading)) => {
                    label_color = Some(muted);
                    Some(Spinner::new().small().into_any_element())
                }
                Some(Row::Status(Status::Failed(_))) => {
                    label_color = Some(danger);
                    Some(
                        Icon::new(IconName::CircleAlert)
                            .small()
                            .text_color(danger)
                            .into_any_element(),
                    )
                }
                Some(Row::Status(Status::Empty | Status::NoMatch)) => {
                    label_color = Some(muted);
                    None
                }
                Some(Row::ConnectionFolder(_) | Row::Folder | Row::QueryFolder { .. }) | None => {
                    Some(Icon::new(IconName::Folder).small().into_any_element())
                }
            };

            // Double-clicking a table opens its rows; a saved query, a tab.
            let open = node.and_then(|node| match &node.row {
                Row::Table(_) => node.scope.clone().map(NavigatorEvent::OpenTable),
                Row::SavedQuery(id) => Some(NavigatorEvent::OpenQuery(*id)),
                _ => None,
            });
            let open_target = open_target.clone();
            let indent = px(TREE_INDENT * entry.depth() as f32) + px(8.);

            // Connections and folders can be dragged; every row follows a
            // drag, to say where it would land.
            let dragged = node.and_then(|node| {
                let (item, icon) = match node.row {
                    Row::Connection(id) => (Item::Connection(id), IconName::Server),
                    Row::ConnectionFolder(id) => (Item::Folder(id), IconName::Folder),
                    _ => return None,
                };
                Some(Dragged {
                    item,
                    label: entry.item().label.clone(),
                    icon,
                    grab: Point::default(),
                })
            });
            let drag_move = {
                let target = drag_target.clone();
                let row = item_id.clone();
                let expanded = entry.is_expanded();
                move |event: &DragMoveEvent<Dragged>, _: &mut Window, cx: &mut App| {
                    let dragged = event.drag(cx).item;
                    target
                        .update(cx, |this, cx| {
                            this.drag_over_row(
                                row.clone(),
                                expanded,
                                event.bounds,
                                event.event.position,
                                dragged,
                                cx,
                            )
                        })
                        .ok();
                }
            };
            let theme = cx.theme();
            let mark = drop_hint
                .as_ref()
                .filter(|hint| cx.has_active_drag() && hint.row == item_id)
                .map(|hint| {
                    let line = || {
                        div()
                            .absolute()
                            .right_3()
                            .h(px(DROP_LINE))
                            .rounded_full()
                            .bg(theme.drag_border)
                    };
                    match hint.mark {
                        Mark::Above => line().left(indent).top_0(),
                        Mark::Below => line().left(indent).bottom_0(),
                        Mark::End => line().left(px(8.)).bottom_0(),
                        Mark::Onto => div()
                            .absolute()
                            .inset_0()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.drag_border)
                            .bg(theme.drop_target),
                    }
                });

            ListItem::new(item_id)
                .when_some(dragged, |item, dragged| {
                    item.on_drag(dragged, |dragged, grab, _, cx| {
                        cx.new(|_| Dragged {
                            grab,
                            ..dragged.clone()
                        })
                    })
                })
                .on_drag_move(drag_move)
                .when_some(open, |item, event| {
                    let event = Rc::new(event);
                    item.on_click(move |click, _, cx| {
                        if click.click_count() == 2 {
                            let event = event.clone();
                            open_target
                                .update(cx, |_, cx| cx.emit((*event).clone()))
                                .ok();
                        }
                    })
                })
                // The indent is the content's, not the row's: a row's
                // absolute children are placed from inside its padding, and
                // the drop marks measure from the row's edge.
                .px_0()
                .child(
                    h_flex()
                        .pl(indent)
                        .pr_3()
                        .gap_1()
                        .child(chevron)
                        .children(icon)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .when_some(label_color, |this, color| this.text_color(color))
                                .child(entry.item().label.clone()),
                        )
                        .children(dot),
                )
                .children(mark)
        })
        .context_menu(move |_, entry, menu, _, cx| {
            let Some(node) = menu_nodes.get(&entry.item().id) else {
                return menu;
            };
            let target = menu_target.clone();
            let item_id = entry.item().id.clone();
            // Acting on a row from its menu selects it first, as a click
            // would, so the highlight and the inspector follow.
            let action = move |label: SharedString, run: MenuAction| {
                let target = target.clone();
                let item_id = item_id.clone();
                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    target
                        .update(cx, |this, cx| {
                            this.select_item(&item_id, cx);
                            run(this, window, cx)
                        })
                        .ok();
                })
            };
            let connected = |id| {
                menu_catalog
                    .upgrade()
                    .is_some_and(|catalog| catalog.read(cx).is_connected(id))
            };
            let new_query = node.scope.clone().map(|scope| {
                action(
                    t!("navigator.menu.new_query").into(),
                    Box::new(move |_, _, cx| cx.emit(NavigatorEvent::NewQuery(scope.clone()))),
                )
            });
            let menu = match new_query {
                Some(item) => menu.item(item),
                None => menu,
            };
            match &node.row {
                Row::Connection(id) => {
                    let id = *id;
                    let menu = menu.separator();
                    let menu = if connected(id) {
                        menu.item(action(
                            t!("navigator.menu.refresh").into(),
                            Box::new(move |this, _, cx| this.refresh(NodeKey::Connection(id), cx)),
                        ))
                        .item(action(
                            t!("navigator.menu.disconnect").into(),
                            Box::new(move |this, _, cx| this.close_connection(id, cx)),
                        ))
                    } else {
                        menu.item(action(
                            t!("navigator.menu.connect").into(),
                            Box::new(move |this, window, cx| this.open_connection(id, window, cx)),
                        ))
                    };
                    let emit = |event: fn(ConnectionId) -> NavigatorEvent| {
                        Box::new(
                            move |_: &mut Navigator,
                                  _: &mut Window,
                                  cx: &mut Context<Navigator>| {
                                cx.emit(event(id))
                            },
                        )
                    };
                    menu.separator()
                        .item(action(
                            t!("navigator.menu.edit").into(),
                            emit(NavigatorEvent::Edit),
                        ))
                        .item(action(
                            t!("navigator.menu.duplicate").into(),
                            emit(NavigatorEvent::Duplicate),
                        ))
                        .separator()
                        .item(
                            action(
                                t!("navigator.menu.delete").into(),
                                emit(NavigatorEvent::Delete),
                            )
                            .danger(),
                        )
                }
                Row::ConnectionFolder(folder) => {
                    let folder = *folder;
                    menu.item(action(
                        t!("navigator.menu.new_connection").into(),
                        Box::new(move |_, _, cx| {
                            cx.emit(NavigatorEvent::NewConnection(Some(folder)))
                        }),
                    ))
                    .separator()
                    .item(action(
                        t!("navigator.menu.rename").into(),
                        Box::new(move |this, window, cx| this.rename_folder(folder, window, cx)),
                    ))
                    .separator()
                    .item(action(
                        t!("navigator.menu.delete_folder").into(),
                        Box::new(move |this, window, cx| {
                            this.arrange(|layout| layout.delete_folder(folder), window, cx)
                        }),
                    ))
                }
                Row::Database { key, .. } | Row::Schema { key, .. }
                    if connected(key.connection()) =>
                {
                    let key = key.clone();
                    menu.separator().item(action(
                        t!("navigator.menu.refresh").into(),
                        Box::new(move |this, _, cx| this.refresh(key.clone(), cx)),
                    ))
                }
                Row::Table(table) => {
                    let name = table.name.clone();
                    let scope = node.scope.clone();
                    menu.separator()
                        .item(action(
                            t!("navigator.menu.open_data").into(),
                            Box::new(move |_, _, cx| {
                                if let Some(scope) = scope.clone() {
                                    cx.emit(NavigatorEvent::OpenTable(scope))
                                }
                            }),
                        ))
                        .item(PopupMenuItem::new(t!("navigator.menu.copy_name")).on_click(
                            move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                            },
                        ))
                }
                Row::SavedQuery(id) => {
                    let id = *id;
                    let emit = |event: fn(QueryId) -> NavigatorEvent| {
                        Box::new(
                            move |_: &mut Navigator,
                                  _: &mut Window,
                                  cx: &mut Context<Navigator>| {
                                cx.emit(event(id))
                            },
                        )
                    };
                    menu.separator()
                        .item(action(
                            t!("navigator.menu.open").into(),
                            emit(NavigatorEvent::OpenQuery),
                        ))
                        .item(action(
                            t!("navigator.menu.rename").into(),
                            emit(NavigatorEvent::RenameQuery),
                        ))
                        .item(action(
                            t!("navigator.menu.move_to_folder").into(),
                            emit(NavigatorEvent::MoveQuery),
                        ))
                        .separator()
                        .item(
                            action(
                                t!("navigator.menu.delete").into(),
                                emit(NavigatorEvent::DeleteQuery),
                            )
                            .danger(),
                        )
                }
                Row::QueryFolder { connection, name } => {
                    let (connection, name) = (*connection, name.clone());
                    menu.item(action(
                        t!("navigator.menu.rename_folder").into(),
                        Box::new(move |_, _, cx| {
                            cx.emit(NavigatorEvent::RenameQueryFolder {
                                connection,
                                name: name.clone(),
                            })
                        }),
                    ))
                }
                _ => menu,
            }
        });

        // The tree as a whole hears a drag before its rows do, and takes
        // the drop wherever the rows pointed.
        div()
            .id("navigator-tree")
            .size_full()
            .on_drag_move(move |event: &DragMoveEvent<Dragged>, _, cx| {
                let dragged = event.drag(cx).item;
                let position = event.event.position;
                tree_target
                    .update(cx, |this, cx| {
                        this.drag_over_tree(event.bounds, position, dragged, cx)
                    })
                    .ok();
            })
            .on_drop(move |dragged: &Dragged, window, cx| {
                drop_target
                    .update(cx, |this, cx| this.drop_dragged(dragged.item, window, cx))
                    .ok();
            })
            .child(tree)
            // Rows have their own menus; this one is for the space below.
            .context_menu(self.blank_menu(cx))
            .into_any_element()
    }
}

impl Render for Navigator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connections = self.connections.read(cx);
        let body = if connections.items().is_empty() && connections.layout().entries.is_empty() {
            self.render_empty(cx)
        } else {
            self.render_tree(cx)
        };
        v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .child(
                h_flex().px_2().py_2().child(
                    Input::new(&self.search)
                        .small()
                        .cleanable(true)
                        .prefix(
                            Icon::new(IconName::Search)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .id("navigator-search"),
                ),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: that would import GPUI's `test` macro over Rust's.
    use std::collections::HashMap;

    use dataforge_core::layout::{Item, Target};
    use dataforge_core::{ConnectionConfig, DbKind, Layout, QueryId, SavedQuery};
    use dataforge_driver::{TableInfo, TableKind};
    use gpui_kit::SharedString;

    use gpui_kit::px;

    use super::{
        Builder, Built, EDGE_SCROLL_STEP, EDGE_SCROLL_ZONE, Row, Status, child_id,
        connection_item_id, edge_scroll_step,
    };
    use crate::catalog::{Children, Load, NodeKey};

    fn named(name: &str) -> ConnectionConfig {
        let mut config = ConnectionConfig::new(DbKind::Postgres);
        config.name = name.into();
        config
    }

    /// Every connection at the top level, in order.
    fn flat(connections: &[ConnectionConfig]) -> Layout {
        let mut layout = Layout::default();
        let ids: Vec<_> = connections.iter().map(|config| config.id).collect();
        layout.sync(&ids);
        layout
    }

    fn build(
        connections: &[ConnectionConfig],
        loads: &HashMap<NodeKey, Load>,
        expanded: &HashMap<SharedString, bool>,
    ) -> Built {
        build_with(connections, &[], loads, expanded)
    }

    fn build_with(
        connections: &[ConnectionConfig],
        queries: &[SavedQuery],
        loads: &HashMap<NodeKey, Load>,
        expanded: &HashMap<SharedString, bool>,
    ) -> Built {
        build_in(&flat(connections), connections, queries, loads, expanded)
    }

    fn build_in(
        layout: &Layout,
        connections: &[ConnectionConfig],
        queries: &[SavedQuery],
        loads: &HashMap<NodeKey, Load>,
        expanded: &HashMap<SharedString, bool>,
    ) -> Built {
        let connected = |id| loads.contains_key(&NodeKey::Connection(id));
        Builder {
            loads,
            queries,
            connected: &connected,
            expanded,
            filter: "",
            out: Built::default(),
        }
        .build(layout, connections)
    }

    fn labels(items: &[gpui_kit::component::tree::TreeItem]) -> Vec<String> {
        items.iter().map(|item| item.label.to_string()).collect()
    }

    #[test]
    fn dragging_near_an_edge_scrolls_faster_the_nearer_it_is() {
        let (top, bottom) = (px(100.), px(500.));
        let step = |y: f32| edge_scroll_step(top, bottom, px(y));
        assert_eq!(step(300.), 0.);
        assert_eq!(step(100. + EDGE_SCROLL_ZONE), 0.);
        assert!(
            step(120.) < 0. && step(101.) < step(120.),
            "up, faster at the edge"
        );
        assert!(
            step(480.) > 0. && step(499.) > step(480.),
            "down, faster at the edge"
        );
        assert_eq!(step(100.), -EDGE_SCROLL_STEP);
    }

    #[test]
    fn connections_and_folders_keep_the_layout_order() {
        let [a, b, c, d] = ["a", "b", "c", "d"].map(named);
        let configs = [a.clone(), b.clone(), c.clone(), d.clone()];
        let mut layout = flat(&[a.clone(), b.clone()]);
        let prod = layout.add_folder("prod".into());
        layout.place(d.id, Some(prod));
        layout.place(c.id, Some(prod));
        let empty = layout.add_folder("empty".into());
        layout.move_item(Item::Folder(empty), Target::Before(Item::Connection(b.id)));

        let built = build_in(&layout, &configs, &[], &HashMap::new(), &HashMap::new());
        assert_eq!(labels(&built.items), ["a", "empty", "b", "prod"]);
        assert_eq!(labels(&built.items[3].children), ["d", "c"]);
        assert_eq!(labels(&built.items[1].children), ["(Empty)"]);
        assert!(matches!(
            built.nodes[&built.items[3].id].row,
            Row::ConnectionFolder(id) if id == prod
        ));
        assert_eq!(
            built.last_row(),
            Some(connection_item_id(c.id)),
            "the bottom row is inside the open folder"
        );
    }

    #[test]
    fn an_expanded_connection_that_is_not_open_shows_collapsed() {
        let config = named("pg");
        let id = connection_item_id(config.id);
        let built = build(
            &[config],
            &HashMap::new(),
            &HashMap::from([(id.clone(), true)]),
        );
        assert!(!built.items[0].is_expanded());
        assert!(built.items[0].is_folder());
        assert_eq!(built.collapsed, [id]);
    }

    #[test]
    fn loaded_children_nest_and_unloaded_expanded_nodes_are_queued() {
        let mut config = named("pg");
        config.database = Some("app".into());
        let conn = connection_item_id(config.id);
        let db_key = NodeKey::Database(config.id, "app".into());
        let public_key = NodeKey::Schema(config.id, "app".into(), "public".into());
        let mut loads = HashMap::from([
            (
                NodeKey::Connection(config.id),
                Load::Loaded(Children::Databases(vec!["app".into(), "postgres".into()])),
            ),
            (
                db_key.clone(),
                Load::Loaded(Children::Schemas(vec!["analytics".into(), "public".into()])),
            ),
        ]);
        let expanded = HashMap::from([(conn.clone(), true)]);

        // The default database and its `public` schema open by themselves;
        // `public` has not been loaded, so it is queued and shows loading.
        let built = build(&[config.clone()], &loads, &expanded);
        let databases = &built.items[0].children;
        assert_eq!(labels(databases), ["app", "postgres"]);
        assert!(databases[0].is_expanded() && !databases[1].is_expanded());
        assert_eq!(labels(&databases[0].children), ["analytics", "public"]);
        let public = &databases[0].children[1];
        assert_eq!(labels(&public.children), ["Loading…"]);
        assert_eq!(built.to_load, std::slice::from_ref(&public_key));

        loads.insert(
            public_key,
            Load::Loaded(Children::Tables(vec![
                TableInfo {
                    name: "users".into(),
                    kind: TableKind::Table,
                },
                TableInfo {
                    name: "paid".into(),
                    kind: TableKind::View,
                },
            ])),
        );
        let built = build(&[config], &loads, &expanded);
        let public = &built.items[0].children[0].children[1];
        assert_eq!(labels(&public.children), ["Tables (1)", "Views (1)"]);
        assert_eq!(labels(&public.children[0].children), ["users"]);
        assert!(built.to_load.is_empty());

        let users = child_id(&public.children[0].id, 't', "users");
        let node = &built.nodes[&users];
        assert!(matches!(&node.row, Row::Table(table) if table.name == "users"));
        let scope = node.scope.as_ref().unwrap();
        assert_eq!(scope.database.as_deref(), Some("app"));
        assert_eq!(scope.schema.as_deref(), Some("public"));
    }

    #[test]
    fn a_failed_load_shows_its_error() {
        let config = named("pg");
        let conn = connection_item_id(config.id);
        let loads = HashMap::from([(
            NodeKey::Connection(config.id),
            Load::Failed("password authentication failed".into()),
        )]);
        let built = build(&[config], &loads, &HashMap::from([(conn, true)]));
        let status = &built.items[0].children[0];
        assert_eq!(status.label.as_ref(), "password authentication failed");
        assert!(matches!(
            built.nodes[&status.id].row,
            Row::Status(Status::Failed(_))
        ));
    }

    #[test]
    fn saved_queries_sit_under_their_connection_and_orphans_at_the_root() {
        let config = named("pg");
        let conn = connection_item_id(config.id);
        let query = |name: &str, connection| SavedQuery {
            id: QueryId::new(),
            connection,
            database: Some("app".into()),
            folder: None,
            name: name.into(),
            sql: "SELECT 1".into(),
        };
        let mine = query("daily", Some(config.id));
        let orphan = query("old", None);
        let loads = HashMap::from([(
            NodeKey::Connection(config.id),
            Load::Loaded(Children::Databases(vec!["app".into()])),
        )]);
        let folder = child_id(&conn, 'Q', "");
        let expanded = HashMap::from([(conn.clone(), true), (folder.clone(), true)]);
        let built = build_with(&[config], &[mine.clone(), orphan], &loads, &expanded);

        assert_eq!(
            labels(&built.items),
            ["pg", "Queries Without a Connection (1)"]
        );
        let children = &built.items[0].children;
        assert_eq!(labels(children), ["app", "Queries (1)"]);
        let saved = &children[1].children[0];
        assert_eq!(saved.label.as_ref(), "daily");
        let node = &built.nodes[&saved.id];
        assert!(matches!(node.row, Row::SavedQuery(id) if id == mine.id));
        assert_eq!(
            node.scope.as_ref().unwrap().database.as_deref(),
            Some("app")
        );
    }

    #[test]
    fn searching_keeps_matching_tables_and_opens_their_folders() {
        let mut config = ConnectionConfig::new(DbKind::MySql);
        config.name = "my".into();
        config.database = Some("shop".into());
        let conn = connection_item_id(config.id);
        let table = |name: &str, kind| TableInfo {
            name: name.into(),
            kind,
        };
        let loads = HashMap::from([
            (
                NodeKey::Connection(config.id),
                Load::Loaded(Children::Databases(vec!["shop".into()])),
            ),
            (
                NodeKey::Database(config.id, "shop".into()),
                Load::Loaded(Children::Tables(vec![
                    table("Orders", TableKind::Table),
                    table("users", TableKind::Table),
                    table("order_totals", TableKind::View),
                ])),
            ),
        ]);
        let expanded = HashMap::from([(conn, true)]);
        let search = |filter: &str| {
            let connected = |_| true;
            Builder {
                loads: &loads,
                queries: &[],
                connected: &connected,
                expanded: &expanded,
                filter,
                out: Built::default(),
            }
            .build(
                &flat(std::slice::from_ref(&config)),
                std::slice::from_ref(&config),
            )
        };

        let built = search("order");
        let shop = &built.items[0].children[0];
        assert_eq!(labels(&shop.children), ["Tables (1)", "Views (1)"]);
        assert!(shop.children.iter().all(|folder| folder.is_expanded()));
        assert_eq!(labels(&shop.children[0].children), ["Orders"]);
        assert_eq!(labels(&shop.children[1].children), ["order_totals"]);

        let built = search("nothing");
        assert_eq!(
            labels(&built.items[0].children[0].children),
            ["No matching tables"]
        );

        let built = search("");
        let shop = &built.items[0].children[0];
        assert_eq!(labels(&shop.children), ["Tables (2)", "Views (1)"]);
        assert!(!shop.children[1].is_expanded(), "views start closed");
    }

    #[test]
    fn saved_queries_in_folders_come_before_the_rest() {
        let config = named("pg");
        let conn = connection_item_id(config.id);
        let query = |name: &str, folder: Option<&str>| SavedQuery {
            id: QueryId::new(),
            connection: Some(config.id),
            database: None,
            folder: folder.map(Into::into),
            name: name.into(),
            sql: "SELECT 1".into(),
        };
        let queries = [
            query("loose", None),
            query("daily", Some("reports")),
            query("cleanup", Some("admin")),
            query("weekly", Some("reports")),
        ];
        let loads = HashMap::from([(
            NodeKey::Connection(config.id),
            Load::Loaded(Children::Databases(vec![])),
        )]);
        let folder = child_id(&conn, 'Q', "");
        let expanded = HashMap::from([(conn.clone(), true), (folder.clone(), true)]);
        let built = build_with(std::slice::from_ref(&config), &queries, &loads, &expanded);

        let all = &built.items[0].children.last().unwrap();
        assert_eq!(all.label.as_ref(), "Queries (4)");
        assert_eq!(labels(&all.children), ["admin (1)", "reports (2)", "loose"]);
        assert_eq!(labels(&all.children[1].children), ["daily", "weekly"]);
        assert!(matches!(
            &built.nodes[&all.children[1].id].row,
            Row::QueryFolder { connection, name } if *connection == Some(config.id) && name == "reports"
        ));
    }
}
