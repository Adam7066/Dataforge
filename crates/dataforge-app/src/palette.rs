//! The command palette (⌘P): one search over saved queries, tables the tree
//! has loaded, connections and workspace commands. It shows a snapshot taken
//! when it opens; picking an entry emits [`PaletteEvent`] for the workspace.

use std::rc::Rc;

use dataforge_core::{ConnectionId, QueryId};
use dataforge_driver::TableKind;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IndexPath, Sizable as _, WindowExt as _,
    command::{Command, CommandGroup, CommandItem, CommandState},
    h_flex,
};
use gpui_kit::*;
use rust_i18n::t;

use crate::catalog::{Catalog, Children, Load, NodeKey};
use crate::connections::Connections;
use crate::navigator::Selection;
use crate::saved_queries::SavedQueries;

/// A workspace command the palette can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    NewQuery,
    NewConnection,
    ShowHistory,
    ToggleNavigator,
    ToggleInspector,
    ShowSettings,
    ShowAbout,
}

#[derive(Debug, Clone)]
pub enum PaletteTarget {
    Query(QueryId),
    Table(Selection),
    Connection(ConnectionId),
    Command(PaletteCommand),
}

pub struct PaletteEvent(pub PaletteTarget);

struct Entry {
    item: CommandItem,
    target: PaletteTarget,
}

struct Section {
    label: SharedString,
    entries: Vec<Entry>,
}

pub struct Palette {
    state: Entity<CommandState>,
    /// Only non-empty sections, so a confirmed `IndexPath::section` indexes
    /// straight into this list.
    sections: Rc<Vec<Section>>,
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    pub fn new(
        connections: &Entity<Connections>,
        catalog: &Entity<Catalog>,
        saved_queries: &Entity<SavedQueries>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = cx.new(|cx| CommandState::new(window, cx));
        let connections = connections.read(cx);
        let connection_name = |id: Option<ConnectionId>| {
            id.and_then(|id| connections.get(id))
                .map(|config| config.name.clone())
                .unwrap_or_default()
        };

        let queries = saved_queries
            .read(cx)
            .items()
            .iter()
            .map(|query| {
                let context = connection_name(query.connection);
                Entry {
                    item: item(IconName::FileCode, query.name.clone(), context),
                    target: PaletteTarget::Query(query.id),
                }
            })
            .collect();

        let mut tables: Vec<(String, Selection)> = Vec::new();
        for (key, load) in catalog.read(cx).loads() {
            let Load::Loaded(Children::Tables(list)) = load else {
                continue;
            };
            let (connection, database, schema) = match key {
                NodeKey::Database(id, database) => (*id, database.clone(), None),
                NodeKey::Schema(id, database, schema) => {
                    (*id, database.clone(), Some(schema.clone()))
                }
                NodeKey::Connection(_) => continue,
            };
            let place = match &schema {
                Some(schema) => format!(
                    "{} · {database}.{schema}",
                    connection_name(Some(connection))
                ),
                None => format!("{} · {database}", connection_name(Some(connection))),
            };
            for table in list {
                let selection = Selection {
                    connection,
                    database: Some(database.clone()),
                    schema: schema.clone(),
                    table: Some(table.clone()),
                };
                tables.push((place.clone(), selection));
            }
        }
        tables.sort_by(|(a_place, a), (b_place, b)| {
            let name = |s: &Selection| s.table.as_ref().map(|t| t.name.clone());
            (name(a), a_place).cmp(&(name(b), b_place))
        });
        let tables = tables
            .into_iter()
            .map(|(place, selection)| {
                let table = selection.table.as_ref().expect("tables have a table");
                let icon = match table.kind {
                    TableKind::Table => IconName::Table,
                    TableKind::View => IconName::Eye,
                };
                Entry {
                    item: item(icon, table.name.clone(), place),
                    target: PaletteTarget::Table(selection),
                }
            })
            .collect();

        let connection_entries = connections
            .items()
            .iter()
            .map(|config| Entry {
                item: item(
                    IconName::Database,
                    config.name.clone(),
                    config.kind.display_name().to_owned(),
                ),
                target: PaletteTarget::Connection(config.id),
            })
            .collect();

        let commands = [
            (
                IconName::SquarePen,
                t!("palette.command.new_query"),
                PaletteCommand::NewQuery,
            ),
            (
                IconName::Plus,
                t!("palette.command.new_connection"),
                PaletteCommand::NewConnection,
            ),
            (
                IconName::Clock,
                t!("palette.command.history"),
                PaletteCommand::ShowHistory,
            ),
            (
                IconName::PanelLeft,
                t!("palette.command.toggle_navigator"),
                PaletteCommand::ToggleNavigator,
            ),
            (
                IconName::PanelRight,
                t!("palette.command.toggle_inspector"),
                PaletteCommand::ToggleInspector,
            ),
            (
                IconName::Settings,
                t!("palette.command.settings"),
                PaletteCommand::ShowSettings,
            ),
            (
                IconName::Info,
                t!("palette.command.about"),
                PaletteCommand::ShowAbout,
            ),
        ]
        .into_iter()
        .map(|(icon, label, command)| Entry {
            item: CommandItem::new().icon(icon).label(label),
            target: PaletteTarget::Command(command),
        })
        .collect();

        let sections = [
            Section {
                label: t!("palette.section.queries").into(),
                entries: queries,
            },
            Section {
                label: t!("palette.section.tables").into(),
                entries: tables,
            },
            Section {
                label: t!("palette.section.connections").into(),
                entries: connection_entries,
            },
            Section {
                label: t!("palette.section.commands").into(),
                entries: commands,
            },
        ]
        .into_iter()
        .filter(|section| !section.entries.is_empty())
        .collect();

        Self {
            state,
            sections: Rc::new(sections),
        }
    }

    /// The search field and list; focus it once the palette shows.
    pub fn state(&self) -> Entity<CommandState> {
        self.state.clone()
    }
}

/// A row with a muted note after the label, e.g. where a table lives. The
/// note is also searchable.
fn item(
    icon: IconName,
    label: impl Into<SharedString>,
    note: impl Into<SharedString>,
) -> CommandItem {
    let label: SharedString = label.into();
    let note: SharedString = note.into();
    let (row_label, row_note) = (label.clone(), note.clone());
    CommandItem::new()
        .label(label)
        .keywords([note])
        .child(move |_, cx| {
            h_flex()
                .gap_2()
                .min_w_0()
                .child(Icon::new(icon).small())
                .child(row_label.clone())
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .truncate()
                        .child(row_note.clone()),
                )
        })
}

impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.entity().downgrade();
        let sections = self.sections.clone();
        let mut command = Command::new(&self.state)
            .large()
            .bordered(false)
            .max_h(px(420.))
            .placeholder(t!("palette.placeholder"));
        for section in sections.iter() {
            command = command.group(
                CommandGroup::new()
                    .label(section.label.clone())
                    .items(section.entries.iter().map(|entry| entry.item.clone())),
            );
        }
        command.on_confirm(move |IndexPath { section, row, .. }, window, cx| {
            let Some(entry) = sections.get(section).and_then(|s| s.entries.get(row)) else {
                return;
            };
            let target = entry.target.clone();
            window.close_dialog(cx);
            palette
                .update(cx, |_, cx| cx.emit(PaletteEvent(target)))
                .ok();
        })
    }
}
