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

use crate::catalog::{Catalog, Fetch};
use crate::connections::Connections;
use crate::navigator::Selection;
use crate::result_grid::group_digits;

const LABEL_WIDTH: f32 = 88.;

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
        let password = match config.password_mode {
            PasswordMode::Keyring => "存在系統鑰匙圈",
            PasswordMode::AskEveryTime => "每次連線時詢問",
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
                    .label_width(px(LABEL_WIDTH))
                    .map(|list| {
                        if config.kind.is_file() {
                            return list.item("檔案", config.address(), 1);
                        }
                        list.item("主機", config.address(), 1)
                            .item(
                                "使用者",
                                optional(Some(config.username.clone()).filter(|u| !u.is_empty())),
                                1,
                            )
                            .item("預設資料庫", optional(config.database.clone()), 1)
                    })
                    .item("資料夾", optional(folder), 1)
                    .when(!config.kind.is_file(), |list| {
                        list.item("SSL", ssl, 1)
                            .item("SSH", optional(config.tunnel().map(str::to_owned)), 1)
                            .item("密碼", password, 1)
                    })
                    .item("唯讀", if config.read_only { "是" } else { "否" }, 1)
                    .item(
                        "狀態",
                        match version {
                            Some(version) => format!("已連線 · {version}"),
                            None => "未連線".into(),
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
            .child(Tab::new().flex_1().label("資訊"))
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
            TableKind::Table => "資料表",
            TableKind::View => "檢視",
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
                None if !catalog.is_connected(connection) => note("連線後顯示", cx),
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
                                    .label("複製")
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
                None if !catalog.is_connected(connection) => note("連線後顯示", cx),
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

fn note(text: &'static str, cx: &App) -> AnyElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text)
        .into_any_element()
}

fn loading(cx: &App) -> AnyElement {
    h_flex()
        .gap_1()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(Spinner::new().small())
        .child("載入中…")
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
        .label_width(px(LABEL_WIDTH));
    if let Some(rows) = structure.estimated_rows {
        info = info.item("估計列數", group_digits(rows), 1);
    }
    info = info.item("欄位", structure.columns.len().to_string(), 1);
    let primary_key: Vec<_> = structure
        .columns
        .iter()
        .filter(|column| column.primary_key)
        .map(|column| column.name.as_str())
        .collect();
    if !primary_key.is_empty() {
        info = info.item("主鍵", primary_key.join(", "), 1);
    }
    info = info
        .item("索引", structure.indexes.len().to_string(), 1)
        .item("外鍵", structure.foreign_keys.len().to_string(), 1);
    if let Some(engine) = &structure.engine {
        info = info.item("引擎", engine.clone(), 1);
    }
    if let Some(comment) = &structure.comment {
        info = info.item("註解", comment.clone(), 1);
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
                .child("選取連線或資料表以檢視")
                .into_any_element(),
        };

        div().size_full().bg(cx.theme().sidebar).child(body)
    }
}
