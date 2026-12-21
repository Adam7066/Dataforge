//! A tab in the middle column showing one table's rows, a page at a time.
//!
//! Filtering, sorting, and paging happen on the server: the conditions
//! panel holds the `WHERE` and `ORDER BY` clauses (a header click writes the
//! latter), and only one page is held in memory. The columns panel hides
//! columns of the page already fetched.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use dataforge_core::ConnectionId;
use dataforge_driver::{
    FetchOptions, SortOrder, TableKind, TableRef, order_by, select_sql, time_limited,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{ResizableState, h_resizable, resizable_panel, v_resizable},
    spinner::Spinner,
    table::DataTable,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::catalog::{Catalog, Fetch};
use crate::completion;
use crate::result_grid::{self, Grid, ResultRows, Sorting, group_digits};
use crate::runtime;

actions!(table_view, [ApplyConditions]);

const CONDITIONS_CONTEXT: &str = "TableConditions";

pub fn init(cx: &mut App) {
    // The editors bind Cmd-Enter themselves; a binding inside the
    // conditions panel takes precedence.
    cx.bind_keys([KeyBinding::new(
        shortcut!("enter"),
        ApplyConditions,
        Some("TableConditions > Input"),
    )]);
}

/// The page sizes offered in the footer.
pub const PAGE_SIZES: [u64; 6] = [50, 100, 500, 1000, 5000, 10_000];
pub const DEFAULT_PAGE_SIZE: u64 = 50;

enum PageState {
    Loading,
    Loaded { rows: usize, elapsed: Duration },
    Failed(SharedString),
}

enum Total {
    Unknown,
    Counting,
    Exact(u64),
    Failed(SharedString),
}

pub struct TableView {
    catalog: Entity<Catalog>,
    connection: ConnectionId,
    table: TableRef,
    kind: TableKind,
    filter: Entity<EditorState>,
    order: Entity<EditorState>,
    applied_filter: Option<String>,
    applied_order: Option<String>,
    /// The header sort the applied `ORDER BY` came from, if it did.
    sort: Option<(String, SortOrder)>,
    show_conditions: bool,
    show_columns: bool,
    /// Narrows the columns panel to names containing it.
    column_search: Entity<InputState>,
    /// The statement the page on screen was fetched with.
    sql: Option<SharedString>,
    /// Heights of the filter and sort editors.
    /// Created when the panel is first shown, so the panels start at their
    /// own sizes; a group that starts hidden sizes them as small as it can.
    conditions_split: Option<Entity<ResizableState>>,
    /// Width of the columns panel.
    columns_split: Option<Entity<ResizableState>>,
    page: u64,
    page_size: u64,
    grid: Grid,
    state: PageState,
    total: Total,
    _load: Task<()>,
    _count: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl TableView {
    pub fn new(
        catalog: Entity<Catalog>,
        connection: ConnectionId,
        table: TableRef,
        kind: TableKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let view = cx.entity().downgrade();
        let on_sort: result_grid::SortHandler = Rc::new(move |sort, window, cx| {
            view.update(cx, |view, cx| view.set_sort(sort, window, cx))
                .ok();
        });
        let mut rows = ResultRows::new(Sorting::Server(on_sort), t!("table_view.no_matching_rows"));
        rows.set_loading(true);
        let grid = result_grid::new_grid(rows, window, cx);
        let cells = result_grid::show_details_on_double_click(&grid, window, cx);
        let editor = |placeholder: SharedString, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("sql")
                    .line_number(false)
                    .placeholder(placeholder)
            })
        };
        let filter = editor(t!("table_view.filter_placeholder").into(), window, cx);
        let order = editor(t!("table_view.order_placeholder").into(), window, cx);
        // Both complete this table's columns, with no FROM to name it.
        for editor in [&filter, &order] {
            let catalog_for_target = catalog.clone();
            let table = table.clone();
            completion::attach(
                editor,
                catalog.clone(),
                move |cx| {
                    let kind = catalog_for_target.read(cx).session(connection)?.kind();
                    Some(completion::Target {
                        connection,
                        kind,
                        database: Some(table.database.clone().into()),
                        schema: table.schema.clone().map(Into::into),
                        tables: vec![table.clone()],
                        expression: true,
                    })
                },
                cx,
            );
        }
        let column_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("table_view.search_columns"))
                .clean_on_escape()
        });
        let searched = cx.subscribe(&column_search, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let estimates = cx.observe(&catalog, |_, _, cx| cx.notify());
        catalog.update(cx, |catalog, cx| {
            catalog.ensure_structure(connection, &table, cx)
        });

        let mut this = Self {
            catalog,
            connection,
            table,
            kind,
            filter,
            order,
            applied_filter: None,
            applied_order: None,
            sort: None,
            show_conditions: false,
            show_columns: false,
            column_search,
            sql: None,
            conditions_split: None,
            columns_split: None,
            page: 0,
            page_size: crate::settings::get(cx).page_size(),
            grid,
            state: PageState::Loading,
            total: Total::Unknown,
            _load: Task::ready(()),
            _count: Task::ready(()),
            _subscriptions: vec![estimates, cells, searched],
        };
        this.reload(cx);
        this
    }

    pub fn connection(&self) -> ConnectionId {
        self.connection
    }

    pub fn table(&self) -> &TableRef {
        &self.table
    }

    pub fn kind(&self) -> TableKind {
        self.kind
    }

    /// Fetch the current page again.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.catalog.read(cx).session(self.connection).cloned() else {
            self.state = PageState::Failed(t!("table_view.disconnected").into());
            cx.notify();
            return;
        };
        self.state = PageState::Loading;
        self.grid.update(cx, |grid, cx| {
            grid.delegate_mut().set_loading(true);
            cx.notify();
        });
        cx.notify();

        let options = FetchOptions {
            limit: self.page_size,
            offset: self.page * self.page_size,
            order_by: self.applied_order.clone(),
            filter: self.applied_filter.clone(),
        };
        self.sql = Some(select_sql(session.kind(), &self.table, &options).into());
        let table = self.table.clone();
        let sort = self.sort.clone();
        let started = Instant::now();
        let limit = crate::settings::get(cx).table_timeout();
        let job = runtime::spawn(async move {
            time_limited(limit, session.fetch_table(&table, &options)).await
        });
        self._load = cx.spawn(async move |this, cx| {
            let result = job.await;
            let elapsed = started.elapsed();
            this.update(cx, |this, cx| {
                this.grid.update(cx, |grid, cx| {
                    grid.delegate_mut().set_loading(false);
                    cx.notify();
                });
                this.state = match result {
                    Ok(Ok(set)) => {
                        let rows = set.rows.len();
                        this.grid.update(cx, |grid, cx| {
                            grid.delegate_mut().replace(set.columns, set.rows, sort);
                            grid.refresh(cx);
                            grid.scroll_to_row(0, cx);
                        });
                        PageState::Loaded { rows, elapsed }
                    }
                    Ok(Err(err)) => PageState::Failed(err.to_string().into()),
                    Err(err) => PageState::Failed(t!("table_view.job_failed", error = err).into()),
                };
                cx.notify();
            })
            .ok();
        });
    }

    /// A header's sort button: write its `ORDER BY` and apply it.
    fn set_sort(
        &mut self,
        sort: Option<(String, SortOrder)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = match (&sort, self.catalog.read(cx).session(self.connection)) {
            (Some((column, direction)), Some(session)) => {
                order_by(session.kind(), column, *direction)
            }
            _ => String::new(),
        };
        self.order
            .update(cx, |order, cx| order.set_value(text.clone(), window, cx));
        self.applied_order = typed(&text);
        self.sort = sort;
        self.page = 0;
        self.reload(cx);
    }

    fn on_apply_conditions(&mut self, _: &ApplyConditions, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_conditions(cx);
    }

    /// Apply what the `WHERE` and `ORDER BY` editors hold.
    fn apply_conditions(&mut self, cx: &mut Context<Self>) {
        let filter = typed(&self.filter.read(cx).value());
        let order = typed(&self.order.read(cx).value());
        if filter != self.applied_filter {
            self.applied_filter = filter;
            self.total = Total::Unknown;
        }
        if order != self.applied_order {
            // A typed order no longer matches the header that wrote it.
            self.applied_order = order;
            self.sort = None;
        }
        self.page = 0;
        self.reload(cx);
    }

    fn clear_conditions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for editor in [&self.filter, &self.order] {
            editor.update(cx, |editor, cx| editor.set_value("", window, cx));
        }
        self.apply_conditions(cx);
    }

    fn conditions_applied(&self) -> bool {
        self.applied_filter.is_some() || self.applied_order.is_some()
    }

    /// Re-read the page, the row count, and the table's structure.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.total = Total::Unknown;
        let (connection, table) = (self.connection, self.table.clone());
        self.catalog.update(cx, |catalog, cx| {
            catalog.forget_table(connection, &table, cx);
            catalog.ensure_structure(connection, &table, cx);
        });
        self.reload(cx);
    }

    fn go_to_page(&mut self, page: u64, cx: &mut Context<Self>) {
        self.page = page;
        self.reload(cx);
    }

    /// Change the page size, staying on the page that holds the first row
    /// shown now.
    fn set_page_size(&mut self, size: u64, cx: &mut Context<Self>) {
        if size == self.page_size {
            return;
        }
        let first_row = self.page * self.page_size;
        self.page_size = size;
        self.page = first_row / size;
        self.reload(cx);
    }

    /// Pages in the table, when the exact row count is known.
    fn page_count(&self) -> Option<u64> {
        match self.total {
            Total::Exact(n) => Some(n.div_ceil(self.page_size).max(1)),
            _ => None,
        }
    }

    fn count(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.catalog.read(cx).session(self.connection).cloned() else {
            return;
        };
        self.total = Total::Counting;
        cx.notify();
        let table = self.table.clone();
        let filter = self.applied_filter.clone();
        let limit = crate::settings::get(cx).table_timeout();
        let job = runtime::spawn(async move {
            time_limited(limit, session.count_rows(&table, filter.as_deref())).await
        });
        self._count = cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                this.total = match result {
                    Ok(Ok(count)) => Total::Exact(count),
                    Ok(Err(err)) => Total::Failed(err.to_string().into()),
                    Err(err) => Total::Failed(err.to_string().into()),
                };
                cx.notify();
            })
            .ok();
        });
    }

    /// The server's row estimate, which only describes the unfiltered table.
    fn estimate(&self, cx: &App) -> Option<u64> {
        if self.applied_filter.is_some() {
            return None;
        }
        match self
            .catalog
            .read(cx)
            .structure(self.connection, &self.table)?
        {
            Fetch::Ready(structure) => structure.estimated_rows,
            _ => None,
        }
    }

    fn toggle_conditions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_conditions = !self.show_conditions;
        if self.show_conditions {
            self.conditions_split
                .get_or_insert_with(|| cx.new(|_| ResizableState::default()));
            self.filter
                .update(cx, |filter, cx| filter.focus(window, cx));
        }
        cx.notify();
    }

    fn toggle_columns(&mut self, cx: &mut Context<Self>) {
        self.show_columns = !self.show_columns;
        if self.show_columns {
            self.columns_split
                .get_or_insert_with(|| cx.new(|_| ResizableState::default()));
        }
        cx.notify();
    }

    /// Show or hide columns of the rows already fetched.
    fn update_hidden(
        &mut self,
        change: impl FnOnce(&mut HashSet<String>, &ResultRows),
        cx: &mut Context<Self>,
    ) {
        self.grid.update(cx, |grid, cx| {
            let rows = grid.delegate();
            let mut hidden: HashSet<String> = rows
                .columns()
                .iter()
                .filter(|c| rows.is_hidden(&c.name))
                .map(|c| c.name.clone())
                .collect();
            change(&mut hidden, rows);
            grid.delegate_mut().set_hidden(hidden);
            grid.refresh(cx);
        });
        cx.notify();
    }

    fn set_column_shown(&mut self, column: String, shown: bool, cx: &mut Context<Self>) {
        self.update_hidden(
            |hidden, _| {
                if shown {
                    hidden.remove(&column);
                } else {
                    hidden.insert(column);
                }
            },
            cx,
        );
    }

    fn set_all_columns_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.update_hidden(
            |hidden, rows| {
                hidden.clear();
                if !shown {
                    hidden.extend(rows.columns().iter().map(|c| c.name.clone()));
                }
            },
            cx,
        );
    }

    /// Columns shown and in all, once a page has arrived.
    fn column_counts(&self, cx: &App) -> (usize, usize) {
        let rows = self.grid.read(cx).delegate();
        let all = rows.columns().len();
        let hidden = rows
            .columns()
            .iter()
            .filter(|c| rows.is_hidden(&c.name))
            .count();
        (all - hidden, all)
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let conditions = if self.conditions_applied() {
            t!("table_view.conditions_applied")
        } else {
            t!("table_view.conditions")
        };
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("table-conditions")
                    .ghost()
                    .small()
                    .icon(IconName::Funnel)
                    .label(conditions)
                    .selected(self.show_conditions)
                    .tooltip(t!("table_view.conditions_tooltip"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_conditions(window, cx)),
                    ),
            )
            .child(
                Button::new("table-columns")
                    .ghost()
                    .small()
                    .icon(IconName::Columns3)
                    .label(t!("table_view.columns"))
                    .selected(self.show_columns)
                    .tooltip(t!("table_view.columns_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_columns(cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("table-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip(t!("table_view.refresh"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    /// One condition editor under a header naming its clause.
    fn render_condition(
        &self,
        title: SharedString,
        editor: &Entity<EditorState>,
        actions: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        v_flex()
            .size_full()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .h(px(28.))
                    .flex_none()
                    .bg(cx.theme().muted)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(title.clone())
                    .child(div().flex_1())
                    .children(actions),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .key_context(CONDITIONS_CONTEXT)
                    .on_action(cx.listener(Self::on_apply_conditions))
                    .child(
                        Editor::new(editor)
                            .bordered(false)
                            .h_full()
                            .aria_label(title),
                    ),
            )
            .into_any_element()
    }

    fn render_condition_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .gap_1()
            .child(
                Button::new("table-clear-conditions")
                    .ghost()
                    .xsmall()
                    .label(t!("table_view.clear"))
                    .disabled(!self.conditions_applied())
                    .on_click(cx.listener(|this, _, window, cx| this.clear_conditions(window, cx))),
            )
            .child(
                Button::new("table-apply-conditions")
                    .primary()
                    .xsmall()
                    .label(t!("table_view.apply"))
                    .tooltip(t!("table_view.apply_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.apply_conditions(cx))),
            )
            .into_any_element()
    }

    /// The fetched columns by name, each with a checkbox, under one that
    /// checks or unchecks them all.
    fn render_columns(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let (shown, all) = self.column_counts(cx);
        let panel = v_flex().size_full();
        if all == 0 {
            let status = match &self.state {
                PageState::Loading => h_flex()
                    .gap_1()
                    .child(Spinner::new().xsmall())
                    .child(t!("table_view.loading_columns"))
                    .into_any_element(),
                _ => div().child(t!("table_view.no_columns")).into_any_element(),
            };
            return panel
                .child(div().p_2().text_xs().text_color(muted).child(status))
                .into_any_element();
        }
        let view = cx.entity().downgrade();
        let header = h_flex()
            .gap_2()
            .px_2()
            .h(px(28.))
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Checkbox::new("table-columns-all")
                    .small()
                    .label(SharedString::from(t!("table_view.all_columns")))
                    .checked(shown == all)
                    .indeterminate(shown > 0 && shown < all)
                    .on_click({
                        let view = view.clone();
                        move |checked, _, cx| {
                            view.update(cx, |view, cx| view.set_all_columns_shown(*checked, cx))
                                .ok();
                        }
                    }),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(format!("{shown}/{all}")),
            );
        let search = self.column_search.read(cx).value().trim().to_lowercase();
        let rows = self.grid.read(cx).delegate();
        let items: Vec<_> = rows
            .columns()
            .iter()
            .filter(|column| search.is_empty() || column.name.to_lowercase().contains(&search))
            .map(|column| {
                let name = column.name.clone();
                let shown = !rows.is_hidden(&name);
                let view = view.clone();
                // The name sits beside the checkbox rather than in its label,
                // which would be cut to the panel's width instead of letting
                // the list scroll; a click anywhere on the row toggles it.
                h_flex()
                    .id(SharedString::from(format!("table-column-{name}")))
                    .flex_none()
                    .gap_2()
                    .px_2()
                    .py_0p5()
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .text_sm()
                    .child(
                        Checkbox::new(SharedString::from(format!("table-column-check-{name}")))
                            .small()
                            .checked(shown)
                            .accessibility_label(name.clone()),
                    )
                    .child(name.clone())
                    .on_click(move |_, _, cx| {
                        let name = name.clone();
                        view.update(cx, |view, cx| view.set_column_shown(name, !shown, cx))
                            .ok();
                    })
            })
            .collect();
        let empty = items.is_empty();
        panel
            .child(header)
            .child(
                // A row so the list takes its widest name's width and
                // scrolls sideways when the panel is narrower.
                h_flex()
                    .id("table-column-list")
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .overflow_scroll()
                    .child(
                        v_flex()
                            .flex_none()
                            .min_w_full()
                            .py_1()
                            .children(items)
                            .when(empty, |this| {
                                this.child(
                                    div()
                                        .px_2()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(t!("table_view.no_matching_columns")),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .p_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Input::new(&self.column_search)
                            .id("table-column-search")
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small()),
                    ),
            )
            .into_any_element()
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let size = self.page_size;
        let offset = self.page * size;
        let (range, rows, elapsed): (SharedString, usize, Option<Duration>) = match &self.state {
            PageState::Loaded { rows: 0, elapsed } => {
                (t!("table_view.no_matching_rows").into(), 0, Some(*elapsed))
            }
            PageState::Loaded { rows, elapsed } => (
                t!(
                    "table_view.row_range",
                    first = group_digits(offset + 1),
                    last = group_digits(offset + *rows as u64)
                )
                .into(),
                *rows,
                Some(*elapsed),
            ),
            PageState::Loading => (t!("table_view.loading").into(), 0, None),
            PageState::Failed(_) => ("".into(), 0, None),
        };
        let pages = self.page_count();
        let has_next = match pages {
            Some(pages) => self.page + 1 < pages,
            None => rows as u64 == size,
        };

        // The estimate comes from the server's statistics: instant, but it
        // can be off. Counting exactly runs COUNT(*), which scans the table.
        let total = match &self.total {
            Total::Exact(n) => div()
                .child(if *n == 1 {
                    t!("table_view.total_one")
                } else {
                    t!("table_view.total", count = group_digits(*n))
                })
                .into_any_element(),
            Total::Counting => h_flex()
                .gap_1()
                .child(Spinner::new().xsmall())
                .child(t!("table_view.counting"))
                .into_any_element(),
            Total::Failed(err) => div()
                .text_color(cx.theme().danger)
                .truncate()
                .child(t!("table_view.count_failed", error = err))
                .into_any_element(),
            Total::Unknown => h_flex()
                .gap_1()
                .children(self.estimate(cx).map(|n| {
                    if n == 1 {
                        t!("table_view.estimate_one")
                    } else {
                        t!("table_view.estimate", count = group_digits(n))
                    }
                }))
                .child(
                    Button::new("table-count")
                        .ghost()
                        .xsmall()
                        .label(t!("table_view.exact_count"))
                        .tooltip(t!("table_view.exact_count_tooltip"))
                        .on_click(cx.listener(|this, _, _, cx| this.count(cx))),
                )
                .into_any_element(),
        };

        let view = cx.entity().downgrade();
        let page_label = match pages {
            Some(pages) => t!(
                "table_view.page_of",
                page = group_digits(self.page + 1),
                pages = group_digits(pages)
            ),
            None => t!("table_view.page", page = group_digits(self.page + 1)),
        };

        h_flex()
            .gap_3()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().border)
            .text_xs()
            .text_color(muted)
            .child(div().id("table-range").child(range))
            .child(div().min_w_0().child(total))
            .children(elapsed.map(|elapsed| format!("{} ms", elapsed.as_millis())))
            .child(
                div()
                    .id("table-sql")
                    .flex_1()
                    .min_w_0()
                    .mx_4()
                    .truncate()
                    .font_family(cx.theme().mono_font_family.clone())
                    .children(self.sql.as_deref().map(one_line))
                    .when_some(self.sql.clone(), |this, sql| {
                        this.tooltip(move |window, cx| Tooltip::new(sql.clone()).build(window, cx))
                    }),
            )
            .child(
                Button::new("table-page-size")
                    .ghost()
                    .xsmall()
                    .label(t!("table_view.page_size", count = group_digits(size)))
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for option in PAGE_SIZES {
                            let view = view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(t!(
                                    "table_view.page_size_option",
                                    count = group_digits(option)
                                ))
                                .checked(option == size)
                                .on_click(move |_, _, cx| {
                                    view.update(cx, |view, cx| view.set_page_size(option, cx))
                                        .ok();
                                }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("table-first-page")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronFirst)
                            .tooltip(t!("table_view.first_page"))
                            .disabled(self.page == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.go_to_page(0, cx))),
                    )
                    .child(
                        Button::new("table-previous-page")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronLeft)
                            .tooltip(t!("table_view.previous_page"))
                            .disabled(self.page == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let page = this.page.saturating_sub(1);
                                this.go_to_page(page, cx)
                            })),
                    )
                    .child(div().id("table-page").px_1().child(page_label))
                    .child(
                        Button::new("table-next-page")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronRight)
                            .tooltip(t!("table_view.next_page"))
                            .disabled(!has_next)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let page = this.page + 1;
                                this.go_to_page(page, cx)
                            })),
                    )
                    .child(
                        Button::new("table-last-page")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronLast)
                            .tooltip(if pages.is_some() {
                                t!("table_view.last_page")
                            } else {
                                t!("table_view.last_page_uncounted")
                            })
                            .disabled(pages.is_none_or(|pages| self.page + 1 >= pages))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(pages) = this.page_count() {
                                    this.go_to_page(pages - 1, cx)
                                }
                            })),
                    ),
            )
    }
}

impl Render for TableView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (shown, all) = self.column_counts(cx);
        let body = match &self.state {
            PageState::Failed(err) => v_flex()
                .id("table-error")
                .size_full()
                .p_4()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .text_color(cx.theme().danger)
                        .child(t!("table_view.load_failed")),
                )
                .child(div().child(err.clone()))
                .into_any_element(),
            _ if all > 0 && shown == 0 => div()
                .id("table-no-columns")
                .size_full()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t!("table_view.no_columns_checked"))
                .into_any_element(),
            _ => DataTable::new(&self.grid)
                .stripe(true)
                .bordered(false)
                .into_any_element(),
        };
        let actions = self.render_condition_actions(cx);
        let filter = self.render_condition(
            t!("table_view.filter_title").into(),
            &self.filter,
            Some(actions),
            cx,
        );
        let order =
            self.render_condition(t!("table_view.order_title").into(), &self.order, None, cx);
        let columns = self.render_columns(cx);
        let data = match &self.columns_split {
            Some(split) => h_resizable("table-columns-split")
                .with_state(split)
                .child(
                    resizable_panel()
                        .visible(self.show_columns)
                        .size(px(200.))
                        .size_range(px(120.)..px(480.))
                        .child(columns),
                )
                .child(resizable_panel().child(body))
                .into_any_element(),
            None => body,
        };
        let main = match &self.conditions_split {
            Some(split) => v_resizable("table-conditions-split")
                .with_state(split)
                .child(
                    resizable_panel()
                        .visible(self.show_conditions)
                        .size(px(140.))
                        .size_range(px(56.)..Pixels::MAX)
                        .child(filter),
                )
                .child(
                    resizable_panel()
                        .visible(self.show_conditions)
                        .size(px(72.))
                        .size_range(px(56.)..Pixels::MAX)
                        .child(order),
                )
                .child(resizable_panel().child(data))
                .into_any_element(),
            None => data,
        };
        v_flex()
            .size_full()
            .child(self.render_toolbar(cx))
            .child(div().flex_1().min_h_0().child(main))
            .child(self.render_footer(cx))
    }
}

/// `sql` on one line, its runs of whitespace as single spaces.
fn one_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A typed clause, unless it is blank.
fn typed(text: &str) -> Option<String> {
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}
