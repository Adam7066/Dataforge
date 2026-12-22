//! The grid that shows rows from the server, shared by table tabs and query
//! results: values cut to one line, NULL set apart, a menu on every cell to
//! copy it or its row, and a dialog with the whole value.
//!
//! Shift-click, Shift with the arrow keys, or ⌘A pick a block of cells, and
//! ⌘C copies it as tab-separated values.
//!
//! A table tab can make its grid editable: a cell is then typed into in
//! place (or in a dialog, for values on several lines), rows are added and
//! marked for deletion, and every change is held in [`Edits`] until the tab
//! saves or discards it.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use dataforge_driver::{Cell, Change, ResultColumn, SortOrder};
use gpui_kit::base::actions::{
    SelectDown, SelectFirst, SelectLast, SelectNextColumn, SelectPageDown, SelectPageUp,
    SelectPrevColumn, SelectUp,
};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    scroll::ScrollableElement as _,
    table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableSelection, TableState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::table_edit::{Edits, RowState, Shown};

actions!(
    result_grid,
    [
        CancelCellEdit,
        CopySelection,
        SelectAllCells,
        ExtendUp,
        ExtendDown,
        ExtendLeft,
        ExtendRight,
        ExtendFirst,
        ExtendLast,
        ExtendPageUp,
        ExtendPageDown,
    ]
);

/// The table's own key context.
const TABLE_CONTEXT: &str = "DataTable";

/// Wraps the input a cell is typed into.
const EDITOR_CONTEXT: &str = "CellEditor";

pub fn init(cx: &mut App) {
    // Added after the input's own Escape binding, so this one wins.
    cx.bind_keys([KeyBinding::new(
        "escape",
        CancelCellEdit,
        Some("CellEditor > Input"),
    )]);
    // With Shift the table moves its selection as usual (see `render`), and
    // the move stretches the block from where it started.
    cx.bind_keys([
        KeyBinding::new("shift-up", ExtendUp, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-down", ExtendDown, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-left", ExtendLeft, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-right", ExtendRight, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-home", ExtendFirst, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-end", ExtendLast, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-pageup", ExtendPageUp, Some(TABLE_CONTEXT)),
        KeyBinding::new("shift-pagedown", ExtendPageDown, Some(TABLE_CONTEXT)),
        KeyBinding::new(shortcut!("c"), CopySelection, Some(TABLE_CONTEXT)),
        KeyBinding::new(shortcut!("a"), SelectAllCells, Some(TABLE_CONTEXT)),
    ]);
}

/// Characters of a value drawn in a cell; the rest waits for a detail view.
const PREVIEW_CHARS: usize = 200;
/// Bytes of a binary value drawn as hex.
const PREVIEW_BYTES: usize = 16;

/// Stands for a line break in a cell. An arrow rather than ⏎, which fewer
/// fonts have.
const LINE_BREAK: char = '↵';

/// What a cell draws: long text cut short and kept on one line.
pub fn preview(cell: &Cell) -> SharedString {
    preview_marked(cell).0
}

/// [`preview`], with where it put [`LINE_BREAK`]s for line breaks, so they
/// can be drawn apart from the same character in the value itself.
fn preview_marked(cell: &Cell) -> (SharedString, Vec<Range<usize>>) {
    match cell {
        Cell::Text(text) => {
            let mut out = String::new();
            let mut marks = Vec::new();
            for (i, c) in text.chars().enumerate() {
                if i == PREVIEW_CHARS {
                    out.push('…');
                    break;
                }
                match c {
                    '\n' => {
                        let start = out.len();
                        out.push(LINE_BREAK);
                        marks.push(start..out.len());
                    }
                    '\r' => {}
                    '\t' => out.push(' '),
                    c => out.push(c),
                }
            }
            (out.into(), marks)
        }
        other => (preview_other(other), Vec::new()),
    }
}

fn preview_other(cell: &Cell) -> SharedString {
    match cell {
        Cell::Null | Cell::Text(_) => "NULL".into(),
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

pub type SortHandler = Rc<dyn Fn(Option<(String, SortOrder)>, &mut Window, &mut App)>;

/// Told when the edits change. Called while the grid is being updated.
pub type EditHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// The cell being typed into.
struct CellEditor {
    row: usize,
    /// Index into the columns, shown or not.
    col: usize,
    /// What the input started with: confirming it unchanged changes nothing,
    /// so NULL and DEFAULT survive a look.
    initial: String,
    input: Entity<InputState>,
    _events: Subscription,
}

/// How a cell is edited when asked to.
enum EditMode {
    Inline(String),
    /// Values on several lines.
    Dialog,
    /// Not editable here: the grid or row is not, or the value is binary.
    View,
}

/// Where a block of cells starts: the cell, row or column picked without
/// Shift.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Anchor {
    Cell(usize, usize),
    Row(usize),
    Column(usize),
}

/// A block of cells, as inclusive ranges of rows and shown columns; `None`
/// is all of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    rows: Option<(usize, usize)>,
    cols: Option<(usize, usize)>,
}

fn ordered(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}

impl Span {
    fn new(rows: Option<(usize, usize)>, cols: Option<(usize, usize)>) -> Self {
        Self {
            rows: rows.map(|(a, b)| ordered(a, b)),
            cols: cols.map(|(a, b)| ordered(a, b)),
        }
    }

    fn cell(row: usize, col: usize) -> Self {
        Self::new(Some((row, row)), Some((col, col)))
    }

    fn contains(&self, row: usize, col: usize) -> bool {
        let within = |range: Option<(usize, usize)>, ix: usize| {
            range.is_none_or(|(first, last)| (first..=last).contains(&ix))
        };
        within(self.rows, row) && within(self.cols, col)
    }

    /// The rows of `count` it covers.
    fn row_range(&self, count: usize) -> Range<usize> {
        clamp(self.rows, count)
    }

    fn col_range(&self, count: usize) -> Range<usize> {
        clamp(self.cols, count)
    }

    /// Whether it covers whole rows, picked from the row headers (or every
    /// cell).
    pub fn whole_rows(&self) -> bool {
        self.cols.is_none()
    }

    /// Whether it is columns picked from their headers.
    fn whole_columns(&self) -> bool {
        self.rows.is_none() && self.cols.is_some()
    }
}

fn clamp(range: Option<(usize, usize)>, count: usize) -> Range<usize> {
    match range {
        None => 0..count,
        Some((first, last)) => first.min(count)..(last + 1).min(count),
    }
}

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
    /// The columns drawn, as indexes into `columns`, in order.
    shown: Vec<usize>,
    /// Columns left out of `shown`, by name, so they stay hidden when new
    /// rows arrive.
    hidden: HashSet<String>,
    widths: Vec<Pixels>,
    rows: Vec<Box<[Cell]>>,
    /// The rows as they arrived, kept while a local sort reorders `rows`.
    arrival: Option<Vec<Box<[Cell]>>>,
    sort: Option<(String, SortOrder)>,
    sorting: Sorting,
    loading: bool,
    empty_text: SharedString,
    /// Set when the rows can be edited.
    on_edit: Option<EditHandler>,
    edits: Edits,
    editor: Option<CellEditor>,
    anchor: Option<Anchor>,
    /// The block picked with Shift or ⌘A, drawn and copied.
    span: Option<Span>,
    /// ⌘A selected a cell for the table to have a selection; the event that
    /// follows must not reset the block.
    selecting_all: bool,
    /// The next selection stretches the block: Shift was held for the
    /// click or key that makes it.
    shift: bool,
}

impl ResultRows {
    pub fn new(sorting: Sorting, empty_text: impl Into<SharedString>) -> Self {
        Self {
            columns: Vec::new(),
            shown: Vec::new(),
            hidden: HashSet::new(),
            widths: Vec::new(),
            rows: Vec::new(),
            arrival: None,
            sort: None,
            sorting,
            loading: false,
            empty_text: empty_text.into(),
            on_edit: None,
            edits: Edits::default(),
            editor: None,
            anchor: None,
            span: None,
            selecting_all: false,
            shift: false,
        }
    }

    /// Let the rows be edited, calling `on_edit` when the edits change, or
    /// stop with `None`.
    pub fn set_editable(&mut self, on_edit: Option<EditHandler>) {
        if on_edit.is_none() {
            self.editor = None;
        }
        self.on_edit = on_edit;
    }

    /// Whether a cell is being typed into.
    pub fn is_editing(&self) -> bool {
        self.editor.is_some()
    }

    pub fn is_editable(&self) -> bool {
        self.on_edit.is_some()
    }

    pub fn edits(&self) -> &Edits {
        &self.edits
    }

    /// The edits as changes, the rows found by the `key` columns' indexes.
    pub fn changes(&self, key: &[usize]) -> Vec<Change> {
        self.edits.changes(&self.columns, &self.rows, key)
    }

    pub fn clear_edits(&mut self) {
        self.edits.clear();
        self.editor = None;
    }

    /// What the cell at `row` and `col` (counting every column) shows.
    fn shown(&self, row: usize, col: usize) -> Option<Shown<'_>> {
        self.edits.shown(&self.rows, row, col)
    }

    fn row_state(&self, row: usize) -> RowState {
        if row >= self.rows.len() + self.edits.added_rows() {
            // The filler rows below the last.
            return RowState::Loaded;
        }
        self.edits.row_state(row, self.rows.len())
    }

    /// Rows shown, the added ones included.
    fn len(&self) -> usize {
        self.rows.len() + self.edits.added_rows()
    }

    fn edit_mode(&self, row: usize, col: usize) -> EditMode {
        let Some(source) = self.source(col) else {
            return EditMode::View;
        };
        if !self.is_editable() || self.row_state(row) == RowState::Deleted {
            return EditMode::View;
        }
        match self.shown(row, source) {
            Some(Shown::Original(Cell::Bytes(_)) | Shown::Changed(Cell::Bytes(_))) | None => {
                EditMode::View
            }
            Some(Shown::Original(Cell::Text(text)) | Shown::Changed(Cell::Text(text))) => {
                if text.contains('\n') {
                    EditMode::Dialog
                } else {
                    EditMode::Inline(text.to_string())
                }
            }
            Some(Shown::Original(Cell::Null) | Shown::Changed(Cell::Null) | Shown::Default) => {
                EditMode::Inline(String::new())
            }
        }
    }

    /// Tell the owner the edits changed.
    fn edited(&self, window: &mut Window, cx: &mut App) {
        if let Some(on_edit) = self.on_edit.clone() {
            on_edit(window, cx);
        }
    }

    pub fn rows(&self) -> &[Box<[Cell]>] {
        &self.rows
    }

    /// Every column of the result, shown or not.
    pub fn columns(&self) -> &[ResultColumn] {
        &self.columns
    }

    pub fn is_hidden(&self, column: &str) -> bool {
        self.hidden.contains(column)
    }

    /// Hide the columns named in `hidden` and show the rest, without asking
    /// the server again.
    pub fn set_hidden(&mut self, hidden: HashSet<String>) {
        self.hidden = hidden;
        self.update_shown();
        self.clear_span();
    }

    fn clear_span(&mut self) {
        self.anchor = None;
        self.span = None;
    }

    /// The block of cells picked, if more than the selection itself.
    pub fn span(&self) -> Option<Span> {
        self.span
    }

    /// Follow the table's selection: a pick with Shift held stretches the
    /// block from the last pick without it. Returns whether it changed.
    fn selected(&mut self, event: &TableEvent, shift: bool) -> bool {
        let before = self.span;
        let anchor = self.anchor.filter(|_| shift);
        match *event {
            TableEvent::SelectCell(row, col) => {
                if std::mem::take(&mut self.selecting_all) {
                    return false;
                }
                self.span = match anchor {
                    Some(Anchor::Cell(r, c)) => Some(Span::new(Some((r, row)), Some((c, col)))),
                    Some(Anchor::Row(r)) => Some(Span::new(Some((r, row)), None)),
                    Some(Anchor::Column(c)) => Some(Span::new(None, Some((c, col)))),
                    None => {
                        self.anchor = Some(Anchor::Cell(row, col));
                        None
                    }
                };
            }
            TableEvent::SelectRow(row) => {
                self.span = match anchor {
                    Some(Anchor::Cell(r, _) | Anchor::Row(r)) => {
                        Some(Span::new(Some((r, row)), None))
                    }
                    _ => {
                        self.anchor = Some(Anchor::Row(row));
                        None
                    }
                };
            }
            TableEvent::SelectColumn(col) => {
                self.span = match anchor {
                    Some(Anchor::Cell(_, c) | Anchor::Column(c)) => {
                        Some(Span::new(None, Some((c, col))))
                    }
                    _ => {
                        self.anchor = Some(Anchor::Column(col));
                        None
                    }
                };
            }
            TableEvent::ClearSelection => self.clear_span(),
            _ => {}
        }
        self.span != before
    }

    /// The cells of `span` as tab-separated lines, as edited, with the
    /// column names first when `names` is set. A single value goes as it
    /// is, unquoted.
    fn span_text(&self, span: Span, names: bool) -> String {
        let rows = span.row_range(self.len());
        let cols = span.col_range(self.shown.len());
        let value = |row: usize, col: usize| {
            self.shown(row, self.shown[col])
                .and_then(Shown::cell)
                .cloned()
                .unwrap_or(Cell::Null)
        };
        if !names && rows.len() == 1 && cols.len() == 1 {
            return full_text(&value(rows.start, cols.start));
        }
        let mut lines = Vec::with_capacity(rows.len() + 1);
        if names {
            let names: Vec<Cell> = cols
                .clone()
                .map(|col| Cell::Text(self.columns[self.shown[col]].name.as_str().into()))
                .collect();
            lines.push(tsv_line(&names));
        }
        for row in rows {
            let cells: Vec<Cell> = cols.clone().map(|col| value(row, col)).collect();
            lines.push(tsv_line(&cells));
        }
        lines.join("\n")
    }

    fn update_shown(&mut self) {
        self.shown = (0..self.columns.len())
            .filter(|&ix| !self.hidden.contains(&self.columns[ix].name))
            .collect();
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
        self.update_shown();
        self.rows = rows;
        self.arrival = None;
        self.sort = sort;
        self.clear_edits();
        self.clear_span();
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

    /// `col` counts shown columns; this is its index in `columns`.
    fn source(&self, col: usize) -> Option<usize> {
        self.shown.get(col).copied()
    }

    /// The row's values in the shown columns, as edited; a default as NULL.
    fn shown_cells(&self, row: usize) -> Option<Vec<Cell>> {
        self.shown
            .iter()
            .map(|&ix| {
                let shown = self.shown(row, ix)?;
                Some(shown.cell().cloned().unwrap_or(Cell::Null))
            })
            .collect()
    }

    /// The cell's column and value as edited; `None` for a default.
    fn cell(&self, row: usize, col: usize) -> Option<(ResultColumn, Cell)> {
        let col = self.source(col)?;
        Some((
            self.columns.get(col)?.clone(),
            self.shown(row, col)?.cell()?.clone(),
        ))
    }
}

impl TableDelegate for ResultRows {
    fn columns_count(&self, _: &App) -> usize {
        self.shown.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let ix = self.shown[ix];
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
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(column) = self.source(ix).and_then(|ix| self.columns.get(ix)) else {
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
                window.defer(cx, move |window, cx| handler(sort, window, cx));
            }
            Sorting::Local => {
                self.sort = sort;
                self.sort_locally();
                self.clear_span();
                cx.notify();
            }
        }
    }

    fn render_tr(
        &mut self,
        row: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let tr = div().id(("row", row));
        match self.row_state(row) {
            RowState::Loaded => tr,
            RowState::Added => tr.bg(cx.theme().success.opacity(0.12)),
            RowState::Deleted => tr.bg(cx.theme().danger.opacity(0.12)),
        }
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let source = self.shown[col];
        let id = ElementId::NamedInteger("td".into(), (row * self.columns.len() + source) as u64);
        if let Some(editor) = &self.editor
            && editor.row == row
            && editor.col == source
        {
            // Clicks inside stay with the input instead of selecting the
            // cell, which would take the focus away.
            return div()
                .id(id)
                .w_full()
                .key_context(EDITOR_CONTEXT)
                .on_action(cx.listener(|table, _: &CancelCellEdit, window, cx| {
                    cancel_edit(table, window, cx)
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(Input::new(&editor.input).small().appearance(false))
                .into_any_element();
        }
        let muted = cx.theme().muted_foreground;
        let numeric = self.columns[source].numeric;
        let deleted = self.row_state(row) == RowState::Deleted;
        let shown = self.shown(row, source);
        let ((text, marks), changed) = match shown {
            Some(Shown::Original(cell)) => (preview_marked(cell), false),
            Some(Shown::Changed(cell)) => (preview_marked(cell), true),
            Some(Shown::Default) => (("DEFAULT".into(), Vec::new()), false),
            None => ((SharedString::default(), Vec::new()), false),
        };
        // Line breaks muted, apart from the text around them.
        let marked = HighlightStyle {
            color: Some(muted),
            ..HighlightStyle::default()
        };
        let text = StyledText::new(text).with_highlights(marks.into_iter().map(|r| (r, marked)));
        let plain = matches!(shown.and_then(Shown::cell), Some(Cell::Text(_)));
        let italic = !matches!(
            shown,
            Some(Shown::Original(Cell::Text(_) | Cell::Bytes(_)))
                | Some(Shown::Changed(Cell::Text(_) | Cell::Bytes(_)))
        );
        let grid = cx.entity().downgrade();
        let padding = gpui_kit::component::Size::default().table_cell_padding();
        let picked = self.span.is_some_and(|span| span.contains(row, col));
        // The table swallows right-clicks on selectable cells, so each cell
        // carries its own menu, which also knows the column. The cell's
        // padding moves inside, so a picked cell is tinted edge to edge.
        div()
            .id(id)
            .mx(-padding.left)
            .my(-padding.top)
            .px(padding.left)
            .py(padding.top)
            .when(picked, |this| this.bg(cx.theme().tokens.table_active))
            .flex()
            .when(numeric, |this| this.justify_end())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(changed && !deleted, |this| {
                        this.rounded_sm().bg(cx.theme().warning.opacity(0.25))
                    })
                    .when(!plain || deleted, |this| this.text_color(muted))
                    .when(italic, |this| this.italic())
                    .when(deleted, |this| this.line_through())
                    .child(text),
            )
            .context_menu(move |menu, _, cx| cell_menu(&grid, row, col, menu, cx))
            .into_any_element()
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        Some(match self.shown(row, self.source(col)?)? {
            Shown::Original(cell) | Shown::Changed(cell) => preview(cell),
            Shown::Default => "DEFAULT".into(),
        })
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
        self.loading && self.len() == 0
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

/// Follow what happens in `grid`: a double-clicked cell is edited, or
/// shown in a dialog when it cannot be; a pick with Shift held stretches a
/// block of cells.
pub fn subscribe<T: 'static>(
    grid: &Grid,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Subscription {
    cx.subscribe_in(grid, window, |_, grid, event, window, cx| {
        if let TableEvent::DoubleClickedCell(row, col) = event {
            edit_cell(grid, *row, *col, window, cx);
            return;
        }
        grid.update(cx, |table, cx| {
            let rows = table.delegate_mut();
            let shift = std::mem::take(&mut rows.shift);
            if rows.selected(event, shift) {
                cx.notify();
            }
        });
    })
}

/// The table for `grid`, with ⌘C and ⌘A.
pub fn render(grid: &Grid) -> impl IntoElement {
    let copy = grid.clone();
    let all = grid.clone();
    let clicked = grid.clone();
    div()
        .size_full()
        // Seen before the table acts on the click.
        .capture_any_mouse_down(move |event, _, cx| {
            let shift = event.modifiers.shift;
            clicked.update(cx, |table, _| table.delegate_mut().shift = shift)
        })
        .on_action(extend::<ExtendUp>(grid, || Box::new(SelectUp)))
        .on_action(extend::<ExtendDown>(grid, || Box::new(SelectDown)))
        .on_action(extend::<ExtendLeft>(grid, || Box::new(SelectPrevColumn)))
        .on_action(extend::<ExtendRight>(grid, || Box::new(SelectNextColumn)))
        .on_action(extend::<ExtendFirst>(grid, || Box::new(SelectFirst)))
        .on_action(extend::<ExtendLast>(grid, || Box::new(SelectLast)))
        .on_action(extend::<ExtendPageUp>(grid, || Box::new(SelectPageUp)))
        .on_action(extend::<ExtendPageDown>(grid, || Box::new(SelectPageDown)))
        .on_action(move |_: &CopySelection, _, cx| copy_selection(&copy, false, cx))
        .on_action(move |_: &SelectAllCells, _, cx| select_all(&all, cx))
        .child(DataTable::new(grid).stripe(true).bordered(false))
}

/// A key with Shift: ask the table for the move it stands for, marked to
/// stretch the block.
fn extend<A: Action>(
    grid: &Grid,
    action: fn() -> Box<dyn Action>,
) -> impl Fn(&A, &mut Window, &mut App) + 'static {
    let grid = grid.clone();
    move |_, window, cx| {
        grid.update(cx, |table, _| table.delegate_mut().shift = true);
        window.dispatch_action(action(), cx);
    }
}

/// What is selected as a block: the picked one, or the selected cell, row
/// or column.
fn selection_span(table: &TableState<ResultRows>) -> Option<Span> {
    if let Some(span) = table.delegate().span() {
        return Some(span);
    }
    match table.selection() {
        TableSelection::None => None,
        TableSelection::Cell(row, col) => Some(Span::cell(row, col)),
        TableSelection::Row(row) => Some(Span::new(Some((row, row)), None)),
        TableSelection::Column(col) => Some(Span::new(None, Some((col, col)))),
    }
}

/// Put the selection on the clipboard, with the column names first when
/// `names` is set.
pub fn copy_selection(grid: &Grid, names: bool, cx: &mut App) {
    let table = grid.read(cx);
    let Some(span) = selection_span(table) else {
        return;
    };
    let text = table.delegate().span_text(span, names);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
}

/// Pick every cell.
fn select_all(grid: &Grid, cx: &mut App) {
    grid.update(cx, |table, cx| {
        if table.delegate().len() == 0 || table.delegate().shown.is_empty() {
            return;
        }
        if table.selection() == TableSelection::None {
            table.delegate_mut().selecting_all = true;
            table.set_selected_cell(0, 0, cx);
        }
        let rows = table.delegate_mut();
        rows.anchor.get_or_insert(Anchor::Cell(0, 0));
        rows.span = Some(Span::new(None, None));
        cx.notify();
    });
}

/// Start editing the cell at `row`, `col` (counting shown columns): in
/// place, in a dialog for a value on several lines, or only shown when it
/// cannot be edited.
pub fn edit_cell(grid: &Grid, row: usize, col: usize, window: &mut Window, cx: &mut App) {
    let mode = grid.read(cx).delegate().edit_mode(row, col);
    match mode {
        EditMode::View => show_cell(grid, row, col, window, cx),
        EditMode::Dialog => edit_in_dialog(grid, row, col, window, cx),
        EditMode::Inline(text) => grid.update(cx, |table, cx| {
            let Some(source) = table.delegate().source(col) else {
                return;
            };
            let input = cx.new(|cx| InputState::new(window, cx));
            input.update(cx, |input, cx| {
                input.set_value(text.clone(), window, cx);
                input.select_all(window, cx);
            });
            // After the click that got here is over: the table focuses
            // itself on a cell click, which would take the focus back.
            let focus = input.clone();
            window.defer(cx, move |window, cx| {
                focus.update(cx, |input, cx| input.focus(window, cx));
            });
            let events =
                cx.subscribe_in(&input, window, |table, _, event, window, cx| match event {
                    InputEvent::PressEnter { .. } => commit_edit(table, true, window, cx),
                    InputEvent::Blur => commit_edit(table, false, window, cx),
                    _ => {}
                });
            table.delegate_mut().editor = Some(CellEditor {
                row,
                col: source,
                initial: text,
                input,
                _events: events,
            });
            cx.notify();
        }),
    }
}

/// Keep what was typed into the cell. With `refocus`, the grid takes the
/// focus back, so the arrow keys move on from the cell.
fn commit_edit(
    table: &mut TableState<ResultRows>,
    refocus: bool,
    window: &mut Window,
    cx: &mut Context<TableState<ResultRows>>,
) {
    let Some(editor) = table.delegate_mut().editor.take() else {
        return;
    };
    let value = editor.input.read(cx).value();
    let rows = table.delegate_mut();
    if value.as_ref() != editor.initial {
        rows.edits.set(
            &rows.rows,
            editor.row,
            editor.col,
            Cell::Text(value.as_ref().into()),
        );
        rows.edited(window, cx);
    }
    cx.notify();
    if refocus {
        cx.focus_self(window);
    }
}

fn cancel_edit(
    table: &mut TableState<ResultRows>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultRows>>,
) {
    if table.delegate_mut().editor.take().is_some() {
        cx.notify();
        cx.focus_self(window);
    }
}

/// Change the edits of `grid` and tell its owner.
pub fn update_edits(
    grid: &Grid,
    window: &mut Window,
    cx: &mut App,
    change: impl FnOnce(&mut ResultRows),
) {
    grid.update(cx, |table, cx| {
        let rows = table.delegate_mut();
        rows.editor = None;
        change(rows);
        rows.edited(window, cx);
        cx.notify();
    });
}

/// Set the cell at `row`, `col` (counting shown columns) to `value`, or
/// back to what it was with `None`.
fn set_cell(
    grid: &Grid,
    row: usize,
    col: usize,
    value: Option<Cell>,
    window: &mut Window,
    cx: &mut App,
) {
    update_edits(grid, window, cx, |rows| {
        let Some(source) = rows.source(col) else {
            return;
        };
        match value {
            Some(value) => rows.edits.set(&rows.rows, row, source, value),
            None => rows.edits.revert(&rows.rows, row, source),
        }
    });
}

/// Add an empty row after the last, select its first cell, and scroll to
/// it. Returns `false` when the grid cannot be edited.
pub fn add_row(grid: &Grid, window: &mut Window, cx: &mut App) -> bool {
    if !grid.read(cx).delegate().is_editable() {
        return false;
    }
    let mut added = 0;
    update_edits(grid, window, cx, |rows| {
        added = rows.edits.add_row(rows.rows.len(), rows.columns.len());
    });
    grid.update(cx, |table, cx| {
        table.scroll_to_row(added, cx);
        table.set_selected_cell(added, 0, cx);
        // So the arrow keys and Enter go on from the new row.
        cx.focus_self(window);
    });
    true
}

/// The rows the selection is on: the picked block's, a selected row, or a
/// selected cell's.
pub fn selected_rows(grid: &Grid, cx: &App) -> Range<usize> {
    let table = grid.read(cx);
    if let Some(span) = table.delegate().span() {
        // Columns picked from their headers are on no row in particular.
        if span.whole_columns() {
            return 0..0;
        }
        return span.row_range(table.delegate().len());
    }
    match table
        .selected_row()
        .or_else(|| table.selected_cell().map(|(row, _)| row))
    {
        Some(row) => row..row + 1,
        None => 0..0,
    }
}

/// Whether every one of `rows` is marked for deletion; false for none.
pub fn all_deleted(grid: &Grid, rows: Range<usize>, cx: &App) -> bool {
    let grid_rows = grid.read(cx).delegate();
    let rows = rows.start..rows.end.min(grid_rows.len());
    !rows.is_empty()
        && rows
            .clone()
            .all(|row| grid_rows.row_state(row) == RowState::Deleted)
}

/// Mark `rows` for deletion (added ones go at once), or bring them back
/// when every one is marked already.
pub fn toggle_delete_rows(grid: &Grid, rows: Range<usize>, window: &mut Window, cx: &mut App) {
    update_edits(grid, window, cx, |grid_rows| {
        let rows = rows.start..rows.end.min(grid_rows.len());
        if rows
            .clone()
            .all(|row| grid_rows.row_state(row) == RowState::Deleted)
        {
            for row in rows {
                grid_rows.edits.restore_row(row);
            }
        } else {
            let loaded = grid_rows.rows.len();
            let marked: Vec<usize> = rows
                .filter(|&row| grid_rows.row_state(row) != RowState::Deleted)
                .collect();
            let added = grid_rows.edits.added_rows();
            grid_rows.edits.delete_rows(loaded, marked);
            // Added rows that went away move the ones below up.
            if grid_rows.edits.added_rows() != added {
                grid_rows.clear_span();
            }
        }
    });
}

/// Mark `row` for deletion (an added row goes at once), or bring a marked
/// one back.
pub fn toggle_delete(grid: &Grid, row: usize, window: &mut Window, cx: &mut App) {
    update_edits(grid, window, cx, |rows| {
        if rows.row_state(row) == RowState::Deleted {
            rows.edits.restore_row(row);
        } else if row < rows.len() {
            rows.edits.delete_rows(rows.rows.len(), [row]);
        }
    });
}

/// The whole value of a cell in a dialog to edit, for values on several
/// lines or too long to type into a cell.
pub fn edit_in_dialog(grid: &Grid, row: usize, col: usize, window: &mut Window, cx: &mut App) {
    let (column, text) = {
        let rows = grid.read(cx).delegate();
        let Some(source) = rows.source(col) else {
            return;
        };
        let text = match rows.shown(row, source) {
            Some(Shown::Original(Cell::Text(text)) | Shown::Changed(Cell::Text(text))) => {
                text.to_string()
            }
            Some(Shown::Original(Cell::Bytes(_)) | Shown::Changed(Cell::Bytes(_))) | None => {
                return;
            }
            _ => String::new(),
        };
        (rows.columns[source].clone(), text)
    };
    let area = cx.new(|cx| TextareaState::new(window, cx));
    area.update(cx, |area, cx| {
        area.set_value(text, window, cx);
        area.focus(window, cx);
    });
    let grid = grid.clone();
    let title = format!("{} · {}", column.name, column.type_name);
    window.open_dialog(cx, move |dialog, _, _| {
        let save = {
            let (grid, area) = (grid.clone(), area.clone());
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let value = area.read(cx).value();
                set_cell(
                    &grid,
                    row,
                    col,
                    Some(Cell::Text(value.as_ref().into())),
                    window,
                    cx,
                );
                window.close_dialog(cx);
            }
        };
        dialog
            .title(title.clone())
            .w(px(640.))
            .child(
                Textarea::new(&area)
                    .h(px(320.))
                    .aria_label(SharedString::from(title.clone())),
            )
            .footer(
                DialogFooter::new()
                    .child(div().flex_1())
                    .child(
                        Button::new("edit-cell-cancel")
                            .outline()
                            .label(t!("result_grid.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("edit-cell-done")
                            .primary()
                            .label(t!("result_grid.done"))
                            .on_click(save),
                    ),
            )
    });
}

fn cell_menu(
    grid: &WeakEntity<TableState<ResultRows>>,
    row: usize,
    col: usize,
    menu: PopupMenu,
    cx: &App,
) -> PopupMenu {
    let item = |label: SharedString, run: fn(&Grid, usize, usize, &mut Window, &mut App)| {
        let grid = grid.clone();
        PopupMenuItem::new(label).on_click(move |_, window, cx| {
            if let Some(grid) = grid.upgrade() {
                run(&grid, row, col, window, cx);
            }
        })
    };
    let Some(strong) = grid.upgrade() else {
        return menu;
    };
    let rows = strong.read(cx).delegate();
    let editable = rows.is_editable();
    let state = rows.row_state(row);
    let shown = rows.source(col).and_then(|source| rows.shown(row, source));
    let binary = matches!(
        shown,
        Some(Shown::Original(Cell::Bytes(_)) | Shown::Changed(Cell::Bytes(_)))
    );
    let changed = matches!(shown, Some(Shown::Changed(_)));
    let mut menu = menu.item(item(t!("result_grid.view_cell").into(), show_cell));
    if editable && state != RowState::Deleted {
        menu = menu
            .item(item(t!("result_grid.edit_value").into(), edit_in_dialog).disabled(binary))
            .item(item(
                t!("result_grid.set_null").into(),
                |grid, row, col, window, cx| set_cell(grid, row, col, Some(Cell::Null), window, cx),
            ))
            .when(state == RowState::Added, |menu| {
                menu.item(item(
                    t!("result_grid.set_default").into(),
                    |grid, row, col, window, cx| set_cell(grid, row, col, None, window, cx),
                ))
            })
            .when(changed && state == RowState::Loaded, |menu| {
                menu.item(item(
                    t!("result_grid.revert_value").into(),
                    |grid, row, col, window, cx| set_cell(grid, row, col, None, window, cx),
                ))
            });
    }
    let span = rows
        .span()
        .filter(|span| span.contains(row, col) && *span != Span::cell(row, col));
    menu.separator()
        .when(span.is_some(), |menu| {
            menu.item(item(
                t!("result_grid.copy_selection").into(),
                |grid, _, _, _, cx| copy_selection(grid, false, cx),
            ))
            .item(item(
                t!("result_grid.copy_selection_with_names").into(),
                |grid, _, _, _, cx| copy_selection(grid, true, cx),
            ))
        })
        .item(item(
            t!("result_grid.copy_cell").into(),
            |grid, row, col, _, cx| {
                let cell = grid.read(cx).delegate().cell(row, col);
                if let Some((_, cell)) = cell {
                    cx.write_to_clipboard(ClipboardItem::new_string(full_text(&cell)));
                }
            },
        ))
        .item(item(
            t!("result_grid.copy_row").into(),
            |grid, row, _, _, cx| {
                let line = grid
                    .read(cx)
                    .delegate()
                    .shown_cells(row)
                    .map(|cells| tsv_line(&cells));
                if let Some(line) = line {
                    cx.write_to_clipboard(ClipboardItem::new_string(line));
                }
            },
        ))
        .when(editable, |menu| {
            let label = if state == RowState::Deleted {
                t!("result_grid.restore_row")
            } else {
                t!("result_grid.delete_row")
            };
            menu.separator()
                .item(item(label.into(), |grid, row, _, window, cx| {
                    toggle_delete(grid, row, window, cx)
                }))
        })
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
                    .child(
                        Button::new("copy-cell")
                            .outline()
                            .label(t!("result_grid.copy"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                            }),
                    )
                    .child(
                        Button::new("close-cell")
                            .primary()
                            .label(t!("result_grid.close"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use dataforge_driver::{Cell, ResultColumn};

    use gpui_kit::component::table::TableEvent;

    use super::{ResultRows, Sorting, Span, compare, group_digits, preview, tsv_line};

    #[test]
    fn previews_fit_one_line() {
        assert_eq!(preview(&Cell::Null).as_ref(), "NULL");
        assert_eq!(preview(&Cell::Text("a\r\nb\tc".into())).as_ref(), "a↵b c");
        let (text, marks) = super::preview_marked(&Cell::Text("↵\nx".into()));
        // Only the break is marked, not the arrow that was in the value.
        assert_eq!(text.as_ref(), "↵↵x");
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0], 3..6);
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

    #[test]
    fn hidden_columns_stay_hidden_across_pages() {
        let column = |name: &str| ResultColumn {
            name: name.into(),
            type_name: "text".into(),
            numeric: false,
        };
        let row = |cells: &[&str]| -> Box<[Cell]> {
            cells.iter().map(|c| Cell::Text((*c).into())).collect()
        };
        let mut rows = ResultRows::new(Sorting::Local, "");
        rows.set_hidden(["b".to_owned()].into());
        rows.replace(
            vec![column("a"), column("b"), column("c")],
            vec![row(&["1", "2", "3"])],
            None,
        );
        assert_eq!(rows.shown, [0, 2]);
        assert_eq!(rows.cell(0, 1).unwrap().0.name, "c");
        assert_eq!(
            rows.shown_cells(0).unwrap(),
            [Cell::Text("1".into()), Cell::Text("3".into())]
        );

        rows.set_hidden(Default::default());
        assert_eq!(rows.shown, [0, 1, 2]);
    }

    fn sample() -> ResultRows {
        let column = |name: &str| ResultColumn {
            name: name.into(),
            type_name: "text".into(),
            numeric: false,
        };
        let mut rows = ResultRows::new(Sorting::Local, "");
        rows.replace(
            vec![column("a"), column("b"), column("c")],
            (0..4)
                .map(|r| {
                    (0..3)
                        .map(|c| {
                            if r == 1 && c == 1 {
                                Cell::Null
                            } else {
                                Cell::Text(format!("{r}{c}").into())
                            }
                        })
                        .collect()
                })
                .collect(),
            None,
        );
        rows
    }

    #[test]
    fn shift_stretches_a_block_from_the_last_plain_pick() {
        let mut rows = sample();
        assert!(!rows.selected(&TableEvent::SelectCell(2, 2), false));
        assert_eq!(rows.span(), None);
        assert!(rows.selected(&TableEvent::SelectCell(1, 0), true));
        assert_eq!(rows.span(), Some(Span::new(Some((1, 2)), Some((0, 2)))));
        // Stretching again starts from the same corner.
        rows.selected(&TableEvent::SelectCell(3, 2), true);
        assert_eq!(rows.span(), Some(Span::new(Some((2, 3)), Some((2, 2)))));
        // A pick without Shift starts over.
        assert!(rows.selected(&TableEvent::SelectCell(0, 0), false));
        assert_eq!(rows.span(), None);

        rows.selected(&TableEvent::SelectRow(3), false);
        rows.selected(&TableEvent::SelectRow(1), true);
        let span = rows.span().unwrap();
        assert!(span.whole_rows());
        assert!(span.contains(2, 2) && !span.contains(0, 0));

        rows.selected(&TableEvent::SelectColumn(2), false);
        rows.selected(&TableEvent::SelectColumn(1), true);
        assert_eq!(rows.span(), Some(Span::new(None, Some((1, 2)))));
        assert!(rows.span().unwrap().whole_columns());
        assert!(!Span::new(None, None).whole_columns());

        rows.selected(&TableEvent::ClearSelection, false);
        assert_eq!(rows.span(), None);
        // Shift with nothing to start from is a plain pick.
        rows.selected(&TableEvent::SelectCell(1, 1), true);
        assert_eq!(rows.span(), None);
    }

    #[test]
    fn blocks_copy_as_tab_separated_lines() {
        let mut rows = sample();
        let block = Span::new(Some((0, 1)), Some((1, 2)));
        assert_eq!(rows.span_text(block, false), "01\t02\n\t12");
        assert_eq!(rows.span_text(block, true), "b\tc\n01\t02\n\t12");
        // One value goes as it is.
        assert_eq!(rows.span_text(Span::cell(3, 0), false), "30");
        assert_eq!(rows.span_text(Span::cell(3, 0), true), "a\n30");
        // Rows past the end are left out.
        assert_eq!(
            rows.span_text(Span::new(Some((3, 9)), None), false),
            "30\t31\t32"
        );
        // Hidden columns are skipped.
        rows.set_hidden(["b".to_owned()].into());
        assert_eq!(
            rows.span_text(Span::new(Some((0, 0)), None), false),
            "00\t02"
        );
    }
}
