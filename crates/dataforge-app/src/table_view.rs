//! A tab in the middle column showing one table's rows, a page at a time.
//!
//! Sorting, filtering, and paging all happen on the server: clicking a
//! header re-queries with `ORDER BY`, the filter box is the `WHERE` clause,
//! and only one page is held in memory.

use std::rc::Rc;
use std::time::{Duration, Instant};

use dataforge_core::ConnectionId;
use dataforge_driver::{FetchOptions, SortOrder, TableKind, TableRef};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    spinner::Spinner,
    table::DataTable,
    v_flex,
};
use gpui_kit::*;

use crate::catalog::{Catalog, Fetch};
use crate::result_grid::{self, Grid, ResultRows, Sorting, group_digits};
use crate::runtime;

/// The page sizes offered in the footer.
pub const PAGE_SIZES: [u64; 6] = [50, 100, 500, 1000, 5000, 10_000];
pub const DEFAULT_PAGE_SIZE: u64 = 50;

/// Rows per page for new table tabs. The workspace restores and saves it.
#[derive(Debug, Clone, Copy)]
pub struct PageSize(pub u64);

impl Global for PageSize {}

pub fn page_size(cx: &App) -> u64 {
    cx.try_global::<PageSize>()
        .map_or(DEFAULT_PAGE_SIZE, |size| size.0)
}

pub enum TableViewEvent {
    /// The user picked another page size; it becomes the default.
    PageSizeChanged(u64),
}

impl EventEmitter<TableViewEvent> for TableView {}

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
    filter: Entity<InputState>,
    applied_filter: Option<String>,
    sort: Option<(String, SortOrder)>,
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
        let on_sort: result_grid::SortHandler = Rc::new(move |sort, cx| {
            view.update(cx, |view, cx| view.set_sort(sort, cx)).ok();
        });
        let mut rows = ResultRows::new(Sorting::Server(on_sort), "沒有符合的資料");
        rows.set_loading(true);
        let grid = result_grid::new_grid(rows, window, cx);
        let cells = result_grid::show_details_on_double_click(&grid, window, cx);
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("篩選條件，例如 id > 100，按 Enter 套用")
        });
        let apply = cx.subscribe(&filter, |this, _, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.apply_filter(cx);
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
            applied_filter: None,
            sort: None,
            page: 0,
            page_size: page_size(cx),
            grid,
            state: PageState::Loading,
            total: Total::Unknown,
            _load: Task::ready(()),
            _count: Task::ready(()),
            _subscriptions: vec![apply, estimates, cells],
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
            self.state = PageState::Failed("連線已中斷，請在左欄重新連線".into());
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
            order_by: self.sort.clone(),
            filter: self.applied_filter.clone(),
        };
        let table = self.table.clone();
        let sort = self.sort.clone();
        let started = Instant::now();
        let job = runtime::spawn(async move { session.fetch_table(&table, &options).await });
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
                    Err(err) => PageState::Failed(format!("查詢工作中斷：{err}").into()),
                };
                cx.notify();
            })
            .ok();
        });
    }

    fn set_sort(&mut self, sort: Option<(String, SortOrder)>, cx: &mut Context<Self>) {
        self.sort = sort;
        self.page = 0;
        self.reload(cx);
    }

    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let text = self.filter.read(cx).value().trim().to_owned();
        self.applied_filter = Some(text).filter(|t| !t.is_empty());
        self.page = 0;
        self.total = Total::Unknown;
        self.reload(cx);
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
        cx.set_global(PageSize(size));
        cx.emit(TableViewEvent::PageSizeChanged(size));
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
        let job =
            runtime::spawn(async move { session.count_rows(&table, filter.as_deref()).await });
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

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("WHERE"),
            )
            .child(
                div()
                    .flex_1()
                    .child(Input::new(&self.filter).id("table-filter").small()),
            )
            .child(
                Button::new("table-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("重新整理")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let size = self.page_size;
        let offset = self.page * size;
        let (range, rows, elapsed): (SharedString, usize, Option<Duration>) = match &self.state {
            PageState::Loaded { rows: 0, elapsed } => ("沒有符合的資料".into(), 0, Some(*elapsed)),
            PageState::Loaded { rows, elapsed } => (
                format!(
                    "第 {}–{} 列",
                    group_digits(offset + 1),
                    group_digits(offset + *rows as u64)
                )
                .into(),
                *rows,
                Some(*elapsed),
            ),
            PageState::Loading => ("載入中…".into(), 0, None),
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
                .child(format!("共 {} 列", group_digits(*n)))
                .into_any_element(),
            Total::Counting => h_flex()
                .gap_1()
                .child(Spinner::new().xsmall())
                .child("計算中…")
                .into_any_element(),
            Total::Failed(err) => div()
                .text_color(cx.theme().danger)
                .truncate()
                .child(format!("無法計算總數：{err}"))
                .into_any_element(),
            Total::Unknown => h_flex()
                .gap_1()
                .children(
                    self.estimate(cx)
                        .map(|n| format!("約 {} 列", group_digits(n))),
                )
                .child(
                    Button::new("table-count")
                        .ghost()
                        .xsmall()
                        .label("精確計數")
                        .tooltip("執行 COUNT(*) 取得精確列數與總頁數；資料量大時可能較慢")
                        .on_click(cx.listener(|this, _, _, cx| this.count(cx))),
                )
                .into_any_element(),
        };

        let view = cx.entity().downgrade();
        let page_label = match pages {
            Some(pages) => format!(
                "第 {} / {} 頁",
                group_digits(self.page + 1),
                group_digits(pages)
            ),
            None => format!("第 {} 頁", group_digits(self.page + 1)),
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
            .child(div().flex_1())
            .child(
                Button::new("table-page-size")
                    .ghost()
                    .xsmall()
                    .label(format!("每頁 {} 列", group_digits(size)))
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for option in PAGE_SIZES {
                            let view = view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("{} 列", group_digits(option)))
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
                            .tooltip("第一頁")
                            .disabled(self.page == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.go_to_page(0, cx))),
                    )
                    .child(
                        Button::new("table-previous-page")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronLeft)
                            .tooltip("上一頁")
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
                            .tooltip("下一頁")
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
                                "最後一頁"
                            } else {
                                "最後一頁（需先精確計數）"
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
        let body = match &self.state {
            PageState::Failed(err) => v_flex()
                .id("table-error")
                .size_full()
                .p_4()
                .gap_2()
                .text_sm()
                .child(div().text_color(cx.theme().danger).child("無法載入資料"))
                .child(div().child(err.clone()))
                .into_any_element(),
            _ => DataTable::new(&self.grid)
                .stripe(true)
                .bordered(false)
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(self.render_toolbar(cx))
            .child(div().flex_1().min_h_0().child(body))
            .child(self.render_footer(cx))
    }
}
