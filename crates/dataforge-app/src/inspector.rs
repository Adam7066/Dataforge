//! Right column: details of what is in focus — for a table, either a summary
//! or its DDL, switched at the top; otherwise the connection's settings.

use std::sync::Arc;

use dataforge_core::{ConnectionConfig, ConnectionId, PasswordMode};
use dataforge_driver::{TableKind, TableRef, TableStructure};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    description_list::DescriptionList,
    h_flex,
    input::{Editor, EditorState},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::catalog::{Catalog, Fetch};
use crate::connections::Connections;
use crate::navigator::Selection;
use crate::result_grid::group_digits;

/// The label column's width: room for the longest label, e.g. 預設資料庫 or
/// "Foreign Keys", which English needs more room for. In rems, so it scales
/// with the interface.
fn label_width() -> Rems {
    if rust_i18n::locale().starts_with("zh") {
        rems(5.5)
    } else {
        rems(6.5)
    }
}

/// What the inspector shows for a table; it stays as chosen across tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Info,
    Ddl,
}

pub struct Inspector {
    connections: Entity<Connections>,
    catalog: Entity<Catalog>,
    selection: Option<Selection>,
    mode: Mode,
    ddl_editor: Entity<EditorState>,
    /// The DDL the editor holds, to load it only when it changes.
    ddl_shown: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Inspector {
    pub fn new(
        connections: Entity<Connections>,
        catalog: Entity<Catalog>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ddl_editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .soft_wrap(false)
                .folding(false)
                .line_number(false)
        });
        let saved = cx.observe(&connections, |_, _, cx| cx.notify());
        // A table selected before its connection finished opening is
        // fetched once the session is there.
        let loaded = cx.observe(&catalog, |this, _, cx| {
            this.fetch(cx);
            cx.notify();
        });
        Self {
            connections,
            catalog,
            selection: None,
            mode: Mode::Ddl,
            ddl_editor,
            ddl_shown: None,
            _subscriptions: vec![saved, loaded],
        }
    }

    pub fn show(&mut self, selection: Option<Selection>, cx: &mut Context<Self>) {
        if self.selection != selection {
            self.selection = selection;
            self.fetch(cx);
            cx.notify();
        }
    }

    fn target(&self) -> Option<(ConnectionId, TableRef)> {
        let selection = self.selection.as_ref()?;
        Some((selection.connection, selection.table_ref()?))
    }

    fn fetch(&self, cx: &mut Context<Self>) {
        let Some((connection, table)) = self.target() else {
            return;
        };
        let catalog = self.catalog.read(cx);
        let missing = catalog.structure(connection, &table).is_none()
            || catalog.ddl(connection, &table).is_none();
        if missing && catalog.is_connected(connection) {
            self.catalog.update(cx, |catalog, cx| {
                catalog.ensure_structure(connection, &table, cx);
                catalog.ensure_ddl(connection, &table, cx);
            });
        }
    }

    fn render_connection(&self, config: ConnectionConfig, cx: &App) -> AnyElement {
        let ssl = crate::connection_dialog::ssl_label(config.ssl_mode);
        let password: SharedString = match config.password_mode {
            PasswordMode::Keyring => t!("inspector.keyring").into(),
            PasswordMode::AskEveryTime => t!("inspector.ask_every_time").into(),
        };
        let optional = |value: Option<String>| value.unwrap_or_else(|| "—".into());
        let version = self
            .catalog
            .read(cx)
            .session(config.id)
            .map(|session| session.server_version().to_owned());
        let layout = self.connections.read(cx).layout();
        let folder = layout
            .folder_of(config.id)
            .and_then(|id| layout.folder(id))
            .map(|folder| folder.name.clone());
        v_flex()
            .gap_3()
            .child(heading(config.name.clone(), config.kind.display_name(), cx))
            .child(
                DescriptionList::horizontal()
                    .columns(1)
                    .label_width(label_width())
                    .map(|list| {
                        if config.kind.is_file() {
                            return list.item(
                                SharedString::from(t!("inspector.file")),
                                config.address(),
                                1,
                            );
                        }
                        list.item(
                            SharedString::from(t!("inspector.host")),
                            config.address(),
                            1,
                        )
                        .item(
                            SharedString::from(t!("inspector.user")),
                            optional(Some(config.username.clone()).filter(|u| !u.is_empty())),
                            1,
                        )
                        .item(
                            SharedString::from(t!("inspector.default_database")),
                            optional(config.database.clone()),
                            1,
                        )
                    })
                    .item(
                        SharedString::from(t!("inspector.folder")),
                        optional(folder),
                        1,
                    )
                    .when(!config.kind.is_file(), |list| {
                        list.item("SSL", ssl, 1)
                            .item("SSH", optional(config.tunnel().map(str::to_owned)), 1)
                            .item(SharedString::from(t!("inspector.password")), password, 1)
                    })
                    .item(
                        SharedString::from(t!("inspector.read_only")),
                        if config.read_only {
                            SharedString::from(t!("inspector.answer_yes"))
                        } else {
                            SharedString::from(t!("inspector.answer_no"))
                        },
                        1,
                    )
                    .item(
                        SharedString::from(t!("inspector.status")),
                        match version {
                            Some(version) => {
                                SharedString::from(t!("inspector.connected", version = version))
                            }
                            None => t!("inspector.not_connected").into(),
                        },
                        1,
                    ),
            )
            .into_any_element()
    }

    fn render_table(
        &self,
        connection: ConnectionId,
        table: &TableRef,
        kind: TableKind,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mode = self.mode;
        // Same look as the tabs in the middle column: the chosen one is
        // raised in the background colour.
        let switch = TabBar::new("inspector-mode")
            .segmented()
            .small()
            .w_full()
            .selected_index(match mode {
                Mode::Ddl => 0,
                Mode::Info => 1,
            })
            .child(Tab::new().flex_1().label("DDL"))
            .child(Tab::new().flex_1().label(t!("inspector.info_tab")))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.mode = if *ix == 0 { Mode::Ddl } else { Mode::Info };
                cx.notify();
            }));

        let catalog = self.catalog.read(cx);
        let place = match &table.schema {
            Some(schema) => format!("{} · {schema}", table.database),
            None => table.database.clone(),
        };
        let kind_label = match kind {
            TableKind::Table => t!("inspector.table"),
            TableKind::View => t!("inspector.view"),
        };
        // The DDL names the table itself; the summary needs a heading.
        let body = v_flex()
            .gap_4()
            .child(switch)
            .when(mode == Mode::Info, |this| {
                this.child(heading(
                    table.name.clone(),
                    format!("{kind_label} · {place}"),
                    cx,
                ))
            });

        let content = match mode {
            Mode::Info => match catalog.structure(connection, table) {
                None if !catalog.is_connected(connection) => {
                    note(t!("inspector.shown_when_connected"), cx)
                }
                None | Some(Fetch::Loading(_)) => loading(cx),
                Some(Fetch::Failed(err)) => error(err.clone(), cx),
                Some(Fetch::Ready(structure)) => info_list(structure),
            },
            Mode::Ddl => match catalog.ddl(connection, table) {
                Some(Fetch::Ready(ddl)) => {
                    let copied = ddl.clone();
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex().justify_end().child(
                                Button::new("copy-ddl")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Copy)
                                    .label(t!("inspector.copy"))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copied.to_string(),
                                        ))
                                    }),
                            ),
                        )
                        .size_full()
                        .child(
                            // A read-only editor: highlighted, and long lines
                            // scroll sideways instead of wrapping.
                            div().flex_1().min_h_0().child(
                                Editor::new(&self.ddl_editor).readonly(true).h(relative(1.)),
                            ),
                        )
                        .into_any_element()
                }
                Some(Fetch::Failed(err)) => error(err.clone(), cx),
                None if !catalog.is_connected(connection) => {
                    note(t!("inspector.shown_when_connected"), cx)
                }
                _ => loading(cx),
            },
        };
        body.size_full()
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}

impl Inspector {
    /// Put the selected table's DDL in the editor when it changes.
    fn load_ddl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ddl = self.target().and_then(|(connection, table)| {
            match self.catalog.read(cx).ddl(connection, &table) {
                Some(Fetch::Ready(ddl)) => Some(ddl.clone()),
                _ => None,
            }
        });
        if ddl == self.ddl_shown {
            return;
        }
        self.ddl_shown = ddl.clone();
        let text = ddl.map(|ddl| ddl.to_string()).unwrap_or_default();
        self.ddl_editor
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
    }
}

fn heading(title: impl Into<SharedString>, subtitle: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .gap_1()
        .child(div().text_base().child(title.into()))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(subtitle.into()),
        )
}

fn note(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}

fn loading(cx: &App) -> AnyElement {
    h_flex()
        .gap_1()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(Spinner::new().small())
        .child(t!("inspector.loading"))
        .into_any_element()
}

fn error(message: SharedString, cx: &App) -> AnyElement {
    div()
        .text_sm()
        .text_color(cx.theme().danger)
        .child(message)
        .into_any_element()
}

/// The table at a glance; the columns and indexes themselves are in the DDL.
fn info_list(structure: &Arc<TableStructure>) -> AnyElement {
    let mut info = DescriptionList::horizontal()
        .columns(1)
        .label_width(label_width());
    if let Some(rows) = structure.estimated_rows {
        info = info.item(
            SharedString::from(t!("inspector.estimated_rows")),
            group_digits(rows),
            1,
        );
    }
    info = info.item(
        SharedString::from(t!("inspector.columns")),
        structure.columns.len().to_string(),
        1,
    );
    let primary_key: Vec<_> = structure
        .columns
        .iter()
        .filter(|column| column.primary_key)
        .map(|column| column.name.as_str())
        .collect();
    if !primary_key.is_empty() {
        info = info.item(
            SharedString::from(t!("inspector.primary_key")),
            primary_key.join(", "),
            1,
        );
    }
    info = info
        .item(
            SharedString::from(t!("inspector.indexes")),
            structure.indexes.len().to_string(),
            1,
        )
        .item(
            SharedString::from(t!("inspector.foreign_keys")),
            structure.foreign_keys.len().to_string(),
            1,
        );
    if let Some(engine) = &structure.engine {
        info = info.item(
            SharedString::from(t!("inspector.engine")),
            engine.clone(),
            1,
        );
    }
    if let Some(comment) = &structure.comment {
        info = info.item(
            SharedString::from(t!("inspector.comment")),
            comment.clone(),
            1,
        );
    }
    info.into_any_element()
}

impl Render for Inspector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.load_ddl(window, cx);
        let selection = self.selection.clone();
        let config = selection
            .as_ref()
            .and_then(|s| self.connections.read(cx).get(s.connection).cloned());

        let body = match (selection, config) {
            (Some(selection), Some(config)) => {
                let content =
                    match (selection.table_ref(), &selection.table) {
                        // The DDL editor scrolls itself and fills the column.
                        (Some(table), Some(info)) => {
                            return div().size_full().p_3().bg(cx.theme().sidebar).child(
                                self.render_table(selection.connection, &table, info.kind, cx),
                            );
                        }
                        _ => self.render_connection(config, cx),
                    };
                v_flex()
                    .id("inspector-scroll")
                    .size_full()
                    .p_3()
                    .child(content)
                    .overflow_y_scrollbar()
                    .into_any_element()
            }
            _ => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t!("inspector.select_something"))
                .into_any_element(),
        };

        div().size_full().bg(cx.theme().sidebar).child(body)
    }
}
