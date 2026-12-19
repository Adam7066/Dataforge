//! The grid that shows rows from the server, shared by table tabs and query
//! results: values cut to one line, NULL set apart, a menu on every cell to
//! copy it or its row, and a dialog with the whole value.

use std::cmp::Ordering;
use std::rc::Rc;

use dataforge_driver::{Cell, ResultColumn, SortOrder};
use gpui_kit::component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    scroll::ScrollableElement as _,
    table::{Column, ColumnSort, TableDelegate, TableEvent, TableState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Characters of a value drawn in a cell; the rest waits for a detail view.
const PREVIEW_CHARS: usize = 200;
/// Bytes of a binary value drawn as hex.
const PREVIEW_BYTES: usize = 16;

/// What a cell draws: long text cut short and kept on one line.
pub fn preview(cell: &Cell) -> SharedString {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Text(text) => {
            let mut out = String::new();
            for (i, c) in text.chars().enumerate() {
                if i == PREVIEW_CHARS {
                    out.push('…');
                    break;
                }
                match c {
                    '\n' => out.push('⏎'),
                    '\r' => {}
                    '\t' => out.push(' '),
                    c => out.push(c),
                }
            }
            out.into()
        }
        Cell::Bytes(bytes) => {
            let hex: String = bytes
                .iter()
                .take(PREVIEW_BYTES)
                .map(|b| format!("{b:02X}"))
                .collect();
            let more = if bytes.len() > PREVIEW_BYTES {
                "…"
            } else {
                ""
            };
            format!("0x{hex}{more} ({} bytes)", group_digits(bytes.len() as u64)).into()
        }
    }
}

/// `1234567` as `1,234,567`.
pub fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A value in full, as copied: NULL as nothing, binary as hex.
pub fn full_text(cell: &Cell) -> String {
    match cell {
        Cell::Null => String::new(),
        Cell::Text(text) => text.to_string(),
        Cell::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
            format!("0x{hex}")
        }
    }
}

/// One row as a line of tab-separated values, quoting fields that hold a
/// tab, newline, or quote the way spreadsheets expect.
pub fn tsv_line(cells: &[Cell]) -> String {
    cells
        .iter()
        .map(|cell| {
            let text = full_text(cell);
            if text.contains(['\t', '\n', '\r', '"']) {
                format!("\"{}\"", text.replace('"', "\"\""))
            } else {
                text
            }
        })
        .collect::<Vec<_>>()
        .join("\t")
}

/// JSON shown indented; anything else as it is.
fn pretty(column: &ResultColumn, text: &str) -> String {
    let json_type = matches!(column.type_name.as_str(), "json" | "jsonb");
    let looks_json = text.starts_with('{') || text.starts_with('[');
    if (json_type || looks_json)
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
        && let Ok(pretty) = serde_json::to_string_pretty(&value)
    {
        return pretty;
    }
    text.to_owned()
}

/// A width that fits the header and the first rows, within limits.
fn column_width(column: &ResultColumn, rows: &[Box<[Cell]>], ix: usize) -> Pixels {
    let measure = |text: &str| -> usize {
        text.chars()
            .take(40)
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum()
    };
    let widest = rows
        .iter()
        .take(100)
        .filter_map(|row| row.get(ix))
        .map(|cell| measure(&preview(cell)))
        .chain([measure(&column.name) + 2])
        .max()
        .unwrap_or(0);
    px((widest as f32 * 8.5 + 32.).clamp(64., 400.))
}

/// Order two values of one column: NULL first, numbers by value.
fn compare(a: &Cell, b: &Cell, numeric: bool) -> Ordering {
    match (a, b) {
        (Cell::Null, Cell::Null) => Ordering::Equal,
        (Cell::Null, _) => Ordering::Less,
        (_, Cell::Null) => Ordering::Greater,
        (Cell::Text(a), Cell::Text(b)) if numeric => match (a.parse::<f64>(), b.parse::<f64>()) {
            (Ok(x), Ok(y)) => x.total_cmp(&y),
            _ => a.cmp(b),
        },
        (Cell::Text(a), Cell::Text(b)) => a.cmp(b),
        (Cell::Bytes(a), Cell::Bytes(b)) => a.cmp(b),
        (Cell::Text(_), Cell::Bytes(_)) => Ordering::Less,
        (Cell::Bytes(_), Cell::Text(_)) => Ordering::Greater,
    }
}

pub type SortHandler = Rc<dyn Fn(Option<(String, SortOrder)>, &mut App)>;

/// Who orders the rows when a header's sort button is pressed.
pub enum Sorting {
    /// The owner fetches the rows again in the new order. Called once the
    /// table's own update is over.
    Server(SortHandler),
    /// The rows in hand are reordered.
    Local,
}

pub struct ResultRows {
    columns: Vec<ResultColumn>,
    widths: Vec<Pixels>,
    rows: Vec<Box<[Cell]>>,
    /// The rows as they arrived, kept while a local sort reorders `rows`.
    arrival: Option<Vec<Box<[Cell]>>>,
    sort: Option<(String, SortOrder)>,
    sorting: Sorting,
    loading: bool,
    empty_text: SharedString,
}

impl ResultRows {
    pub fn new(sorting: Sorting, empty_text: impl Into<SharedString>) -> Self {
        Self {
            columns: Vec::new(),
            widths: Vec::new(),
            rows: Vec::new(),
            arrival: None,
            sort: None,
            sorting,
            loading: false,
            empty_text: empty_text.into(),
        }
    }

    pub fn rows(&self) -> &[Box<[Cell]>] {
        &self.rows
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    /// Show `rows` under `columns`, marked as sorted by `sort`.
    pub fn replace(
        &mut self,
        columns: Vec<ResultColumn>,
        rows: Vec<Box<[Cell]>>,
        sort: Option<(String, SortOrder)>,
    ) {
        self.widths = columns
            .iter()
            .enumerate()
            .map(|(ix, column)| column_width(column, &rows, ix))
            .collect();
        self.columns = columns;
        self.rows = rows;
        self.arrival = None;
        self.sort = sort;
    }

    /// Add rows that arrived after the first ones.
    pub fn append(&mut self, rows: Vec<Box<[Cell]>>) {
        if let Some(arrival) = &mut self.arrival {
            arrival.extend(rows.iter().cloned());
        }
        self.rows.extend(rows);
        self.sort_locally();
    }

    fn sort_locally(&mut self) {
        let Some((name, order)) = self.sort.clone() else {
            if let Some(arrival) = self.arrival.take() {
                self.rows = arrival;
            }
            return;
        };
        let Some(ix) = self.columns.iter().position(|c| c.name == name) else {
            return;
        };
        let numeric = self.columns[ix].numeric;
        if self.arrival.is_none() {
            self.arrival = Some(self.rows.clone());
        }
        self.rows.sort_by(|a, b| {
            let ordering = compare(&a[ix], &b[ix], numeric);
            match order {
                SortOrder::Ascending => ordering,
                SortOrder::Descending => ordering.reverse(),
            }
        });
    }

    fn cell(&self, row: usize, col: usize) -> Option<(ResultColumn, Cell)> {
        Some((
            self.columns.get(col)?.clone(),
            self.rows.get(row)?.get(col)?.clone(),
        ))
    }
}

impl TableDelegate for ResultRows {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let info = &self.columns[ix];
        let mut column = Column::new(info.name.clone(), info.name.clone())
            .width(self.widths[ix])
            .sortable();
        if let Some((name, order)) = &self.sort
            && *name == info.name
        {
            column = match order {
                SortOrder::Ascending => column.ascending(),
                SortOrder::Descending => column.descending(),
            };
        }
        if info.numeric {
            column = column.text_right();
        }
        column
    }

    fn perform_sort(
        &mut self,
        ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(column) = self.columns.get(ix) else {
            return;
        };
        let order = match sort {
            ColumnSort::Ascending => Some(SortOrder::Ascending),
            ColumnSort::Descending => Some(SortOrder::Descending),
            ColumnSort::Default => None,
        };
        let sort = order.map(|order| (column.name.clone(), order));
        match &self.sorting {
            Sorting::Server(handler) => {
                let handler = handler.clone();
                // The table is mid-update here; the owner re-queries and then
                // updates the table, so it has to wait until this is over.
                cx.defer(move |cx| handler(sort, cx));
            }
            Sorting::Local => {
                self.sort = sort;
                self.sort_locally();
                cx.notify();
            }
        }
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let cell = &self.rows[row][col];
        let muted = cx.theme().muted_foreground;
        let grid = cx.entity().downgrade();
        // The table swallows right-clicks on selectable cells, so each cell
        // carries its own menu, which also knows the column.
        div()
            .id(ElementId::NamedInteger(
                "td".into(),
                (row * self.columns.len() + col) as u64,
            ))
            .w_full()
            .truncate()
            .when(!matches!(cell, Cell::Text(_)), |this| {
                this.text_color(muted)
            })
            .when(matches!(cell, Cell::Null), |this| this.italic())
            .child(preview(cell))
            .context_menu(move |menu, _, _| cell_menu(&grid, row, col, menu))
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        self.rows.get(row)?.get(col).map(preview)
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        h_flex()
            .size_full()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .when(!self.columns.is_empty(), |this| {
                this.child(self.empty_text.clone())
            })
    }

    fn loading(&self, _: &App) -> bool {
        self.loading && self.rows.is_empty()
    }
}

pub type Grid = Entity<TableState<ResultRows>>;

/// A grid whose cells can be selected, with columns that stay in place.
pub fn new_grid(rows: ResultRows, window: &mut Window, cx: &mut App) -> Grid {
    cx.new(|cx| {
        TableState::new(rows, window, cx)
            .col_movable(false)
            .cell_selectable(true)
    })
}

/// Open the detail dialog when a cell of `grid` is double-clicked.
pub fn show_details_on_double_click<T: 'static>(
    grid: &Grid,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Subscription {
    cx.subscribe_in(grid, window, |_, grid, event, window, cx| {
        if let TableEvent::DoubleClickedCell(row, col) = event {
            show_cell(grid, *row, *col, window, cx);
        }
    })
}

fn cell_menu(
    grid: &WeakEntity<TableState<ResultRows>>,
    row: usize,
    col: usize,
    menu: PopupMenu,
) -> PopupMenu {
    let item = |label: &'static str, run: fn(&Grid, usize, usize, &mut Window, &mut App)| {
        let grid = grid.clone();
        PopupMenuItem::new(label).on_click(move |_, window, cx| {
            if let Some(grid) = grid.upgrade() {
                run(&grid, row, col, window, cx);
            }
        })
    };
    menu.item(item("檢視完整內容", show_cell))
        .separator()
        .item(item("複製儲存格", |grid, row, col, _, cx| {
            let cell = grid.read(cx).delegate().cell(row, col);
            if let Some((_, cell)) = cell {
                cx.write_to_clipboard(ClipboardItem::new_string(full_text(&cell)));
            }
        }))
        .item(item("複製整列（TSV）", |grid, row, _, _, cx| {
            let line = grid.read(cx).delegate().rows.get(row).map(|r| tsv_line(r));
            if let Some(line) = line {
                cx.write_to_clipboard(ClipboardItem::new_string(line));
            }
        }))
}

/// A cell's whole value in a dialog, JSON indented.
pub fn show_cell(grid: &Grid, row: usize, col: usize, window: &mut Window, cx: &mut App) {
    let Some((column, cell)) = grid.read(cx).delegate().cell(row, col) else {
        return;
    };
    let (body, copy): (SharedString, String) = match &cell {
        Cell::Null => ("NULL".into(), String::new()),
        Cell::Text(text) => (pretty(&column, text).into(), text.to_string()),
        Cell::Bytes(bytes) => {
            let hex = full_text(&cell);
            (
                format!("{} bytes\n\n{hex}", group_digits(bytes.len() as u64)).into(),
                hex,
            )
        }
    };
    let title = format!("{} · {}", column.name, column.type_name);
    let muted = matches!(cell, Cell::Null);
    window.open_dialog(cx, move |dialog, _, cx| {
        let copy = copy.clone();
        dialog
            .title(title.clone())
            .w(px(640.))
            .child(
                div()
                    .id("cell-detail")
                    .max_h(px(420.))
                    .p_2()
                    .rounded_md()
                    .bg(cx.theme().muted)
                    .text_sm()
                    .font_family(cx.theme().mono_font_family.clone())
                    .when(muted, |this| this.text_color(cx.theme().muted_foreground))
                    .child(body.clone())
                    .overflow_y_scrollbar(),
            )
            .footer(
                DialogFooter::new()
                    .child(div().flex_1())
                    .child(Button::new("copy-cell").outline().label("複製").on_click(
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        },
                    ))
                    .child(
                        Button::new("close-cell")
                            .primary()
                            .label("關閉")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use dataforge_driver::Cell;

    use super::{compare, group_digits, preview, tsv_line};

    #[test]
    fn previews_fit_one_line() {
        assert_eq!(preview(&Cell::Null).as_ref(), "NULL");
        assert_eq!(preview(&Cell::Text("a\r\nb\tc".into())).as_ref(), "a⏎b c");
        let long = "x".repeat(300);
        let shown = preview(&Cell::Text(long.into()));
        assert_eq!(shown.chars().count(), 201);
        assert!(shown.ends_with('…'));
        assert_eq!(
            preview(&Cell::Bytes(vec![0xde, 0xad].into())).as_ref(),
            "0xDEAD (2 bytes)"
        );
        let blob: Vec<u8> = (0..20).collect();
        assert_eq!(
            preview(&Cell::Bytes(blob.into())).as_ref(),
            "0x000102030405060708090A0B0C0D0E0F… (20 bytes)"
        );
    }

    #[test]
    fn rows_copy_as_tab_separated_values() {
        let row = [
            Cell::Text("plain".into()),
            Cell::Null,
            Cell::Text("two\nlines".into()),
            Cell::Text("say \"hi\"".into()),
            Cell::Bytes(vec![0xab].into()),
        ];
        assert_eq!(
            tsv_line(&row),
            "plain\t\t\"two\nlines\"\t\"say \"\"hi\"\"\"\t0xAB"
        );
    }

    #[test]
    fn digits_are_grouped_by_thousands() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(50_001), "50,001");
        assert_eq!(group_digits(1_234_567), "1,234,567");
    }

    #[test]
    fn numbers_sort_by_value_and_null_first() {
        let text = |s: &str| Cell::Text(s.into());
        assert_eq!(compare(&text("9"), &text("10"), true), Ordering::Less);
        assert_eq!(compare(&text("9"), &text("10"), false), Ordering::Greater);
        assert_eq!(compare(&Cell::Null, &text("1"), true), Ordering::Less);
    }
}
