//! Writing rows to a CSV or JSON file.
//!
//! A query tab exports the rows it fetched; a table tab exports every row its
//! conditions match, streamed from a read-only connection of its own so the
//! whole table never sits in memory. The export dialog picks the columns and
//! the [`Options`].
//!
//! CSV is RFC 4180 with a choice of separator and line end: fields are quoted
//! when they hold the separator, a quote or a line break, and NULL is an
//! empty field. A UTF-8 byte order mark, on by default, makes Excel read the
//! file as UTF-8. JSON is an array with one object per row, keyed by column
//! name, one row per line.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dataforge_driver::{
    Canceller, Cell, QueryEvent, ResultColumn, Session, TableRef, select_all_sql,
};
use gpui_kit::component::{
    Sizable as _, WindowExt as _, button::Button, notification::Notification,
};
use gpui_kit::*;
use rust_i18n::t;

use crate::result_grid::group_digits;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Separator {
    Comma,
    Tab,
    /// What Excel expects where the comma is the decimal mark.
    Semicolon,
}

impl Separator {
    fn char(self) -> char {
        match self {
            Separator::Comma => ',',
            Separator::Tab => '\t',
            Separator::Semicolon => ';',
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnd {
    /// What line-based tools and MySQL's `LOAD DATA` expect by default.
    Lf,
    /// What RFC 4180 and older Windows programs expect.
    CrLf,
}

impl LineEnd {
    fn as_str(self) -> &'static str {
        match self {
            LineEnd::Lf => "\n",
            LineEnd::CrLf => "\r\n",
        }
    }
}

/// How a file is written. Only the format applies to JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub format: Format,
    pub separator: Separator,
    pub line_end: LineEnd,
    pub header: bool,
    pub bom: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            format: Format::Csv,
            separator: Separator::Comma,
            line_end: LineEnd::Lf,
            header: true,
            bom: true,
        }
    }
}

/// What each column is written as in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Number,
    /// Postgres booleans, which arrive as `t` and `f`.
    Boolean,
    /// JSON columns, nested as they are rather than quoted.
    Json,
    Text,
}

/// Writes rows with [`Options`]: [`Self::new`] writes what comes before the
/// rows, [`Self::finish`] what comes after. Only the columns at `selected`
/// are written, in that order.
pub struct Exporter<W: Write> {
    out: W,
    options: Options,
    selected: Vec<usize>,
    keys: Vec<String>,
    kinds: Vec<Kind>,
    rows: u64,
}

impl<W: Write> Exporter<W> {
    pub fn new(
        mut out: W,
        options: Options,
        columns: &[ResultColumn],
        selected: Vec<usize>,
    ) -> io::Result<Self> {
        let picked: Vec<&ResultColumn> =
            selected.iter().filter_map(|&ix| columns.get(ix)).collect();
        let names: Vec<&str> = picked.iter().map(|c| c.name.as_str()).collect();
        match options.format {
            Format::Csv => {
                if options.bom {
                    out.write_all("\u{feff}".as_bytes())?;
                }
                if options.header {
                    let separator = options.separator.char();
                    let header: Vec<String> = names
                        .iter()
                        .map(|name| csv_field(name, separator))
                        .collect();
                    write!(
                        out,
                        "{}{}",
                        header.join(&separator.to_string()),
                        options.line_end.as_str()
                    )?;
                }
            }
            Format::Json => out.write_all(b"[")?,
        }
        Ok(Self {
            out,
            options,
            selected,
            keys: unique_keys(&names),
            kinds: picked.into_iter().map(kind).collect(),
            rows: 0,
        })
    }

    pub fn write_rows(&mut self, rows: &[Box<[Cell]>]) -> io::Result<()> {
        for row in rows {
            match self.options.format {
                Format::Csv => self.write_csv(row)?,
                Format::Json => self.write_json(row)?,
            }
            self.rows += 1;
        }
        Ok(())
    }

    /// Ends the file, returning how many rows it holds.
    pub fn finish(mut self) -> io::Result<u64> {
        if self.options.format == Format::Json {
            self.out
                .write_all(if self.rows == 0 { b"]\n" } else { b"\n]\n" })?;
        }
        self.out.flush()?;
        Ok(self.rows)
    }

    fn cells<'r>(&self, row: &'r [Cell]) -> impl Iterator<Item = &'r Cell> + use<'r, '_, W> {
        self.selected
            .iter()
            .map(|&ix| row.get(ix).unwrap_or(&Cell::Null))
    }

    fn write_csv(&mut self, row: &[Cell]) -> io::Result<()> {
        let separator = self.options.separator.char();
        let fields: Vec<String> = self
            .cells(row)
            .map(|cell| match cell {
                Cell::Null => String::new(),
                Cell::Text(text) => csv_field(text, separator),
                Cell::Bytes(bytes) => hex(bytes),
            })
            .collect();
        let line = fields.join(&separator.to_string());
        write!(self.out, "{line}{}", self.options.line_end.as_str())
    }

    fn write_json(&mut self, row: &[Cell]) -> io::Result<()> {
        let mut line = Vec::new();
        line.extend_from_slice(if self.rows == 0 { b"\n{" } else { b",\n{" });
        for (ix, cell) in self.cells(row).enumerate() {
            if ix > 0 {
                line.push(b',');
            }
            let key = self.keys.get(ix).map(String::as_str).unwrap_or("");
            serde_json::to_writer(&mut line, key)?;
            line.push(b':');
            let kind = self.kinds.get(ix).copied().unwrap_or(Kind::Text);
            match cell {
                Cell::Null => line.extend_from_slice(b"null"),
                Cell::Text(text) if kind == Kind::Number && is_json_number(text) => {
                    line.extend_from_slice(text.as_bytes())
                }
                Cell::Text(text) if kind == Kind::Boolean && matches!(&**text, "t" | "f") => {
                    line.extend_from_slice(if &**text == "t" { b"true" } else { b"false" })
                }
                Cell::Text(text) if kind == Kind::Json && is_json(text) => {
                    line.extend_from_slice(text.as_bytes())
                }
                Cell::Text(text) => serde_json::to_writer(&mut line, &**text)?,
                Cell::Bytes(bytes) => serde_json::to_writer(&mut line, &hex(bytes))?,
            }
        }
        line.push(b'}');
        self.out.write_all(&line)
    }
}

fn kind(column: &ResultColumn) -> Kind {
    if column.numeric {
        Kind::Number
    } else if matches!(column.type_name.as_str(), "bool" | "boolean") {
        Kind::Boolean
    } else if column.type_name.eq_ignore_ascii_case("json")
        || column.type_name.eq_ignore_ascii_case("jsonb")
    {
        Kind::Json
    } else {
        Kind::Text
    }
}

/// The field quoted when it has to be, with its quotes doubled.
fn csv_field(text: &str, separator: char) -> String {
    if text.contains([separator, '"', '\r', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

/// Binary values as the grid shows them.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(2 + bytes.len() * 2);
    text.push_str("0x");
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Whether `text` is a number as JSON spells one. Servers write some numbers
/// JSON has no spelling for (`NaN`, `Infinity`, `.5`); those stay strings.
fn is_json_number(text: &str) -> bool {
    let rest = text.strip_prefix('-').unwrap_or(text);
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let int = digits(rest);
    if int == 0 || (int > 1 && rest.starts_with('0')) {
        return false;
    }
    let mut rest = &rest[int..];
    if let Some(after) = rest.strip_prefix('.') {
        let frac = digits(after);
        if frac == 0 {
            return false;
        }
        rest = &after[frac..];
    }
    if let Some(after) = rest.strip_prefix(['e', 'E']) {
        let after = after.strip_prefix(['+', '-']).unwrap_or(after);
        let exp = digits(after);
        if exp == 0 {
            return false;
        }
        rest = &after[exp..];
    }
    rest.is_empty()
}

/// Whether `text` is one JSON value, as a JSON column's should be.
fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// Column names as JSON keys: a name seen before gets `_2`, `_3`, … so no
/// value is lost when a join returns two columns of the same name.
fn unique_keys(names: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let mut key = (*name).to_owned();
        let mut n = 2;
        while keys.contains(&key) {
            key = format!("{name}_{n}");
            n += 1;
        }
        keys.push(key);
    }
    keys
}

/// The file name a save dialog suggests: `name` without characters file
/// systems refuse, and the format's extension.
pub fn suggested_name(name: &str, format: Format) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim();
    let stem = if clean.is_empty() { "export" } else { clean };
    format!("{stem}.{}", format.extension())
}

/// Writes the columns at `selected` of rows already in memory to `path`.
pub fn write_file(
    path: &Path,
    options: Options,
    columns: &[ResultColumn],
    selected: Vec<usize>,
    rows: &[Box<[Cell]>],
) -> Result<u64, String> {
    let result = File::create(path).and_then(|file| {
        let mut exporter = Exporter::new(BufWriter::new(file), options, columns, selected)?;
        exporter.write_rows(rows)?;
        exporter.finish()
    });
    result.map_err(|err| {
        let _ = std::fs::remove_file(path);
        err.to_string()
    })
}

/// How a table export ended.
pub enum TableExport {
    Done(u64),
    Failed(String),
    Cancelled,
}

/// Lets the UI stop a table export that is running.
#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    canceller: Mutex<Option<Canceller>>,
}

impl Control {
    /// Stops the export: the statement on the server, and the file.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let canceller = self.canceller.lock().ok().and_then(|c| c.clone());
        if let Some(canceller) = canceller {
            crate::runtime::spawn(async move {
                if let Err(err) = canceller.cancel().await {
                    tracing::warn!("stopping an export: {err}");
                }
            });
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// What a table export writes: `columns` (every one when empty) of the rows
/// matching `filter`, in `order_by`.
pub struct TableQuery {
    pub table: TableRef,
    pub columns: Vec<String>,
    pub filter: Option<String>,
    pub order_by: Option<String>,
}

/// Writes the rows `query` names to `path`, fetched on a read-only connection
/// of its own and written as they arrive. A failed or stopped export leaves
/// no file behind.
pub async fn export_table(
    session: Session,
    query: TableQuery,
    path: PathBuf,
    options: Options,
    control: Arc<Control>,
) -> TableExport {
    let TableQuery {
        table,
        columns,
        filter,
        order_by,
    } = query;
    let conn = match session.open_query(Some(&table.database), true).await {
        Ok(conn) => conn,
        Err(err) => return TableExport::Failed(err.to_string()),
    };
    if let Ok(mut canceller) = control.canceller.lock() {
        *canceller = Some(conn.canceller());
    }
    if control.is_cancelled() {
        return TableExport::Cancelled;
    }
    let sql = select_all_sql(
        session.kind(),
        &table,
        &columns,
        filter.as_deref(),
        order_by.as_deref(),
    );
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let writer = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || -> io::Result<u64> {
            let out = BufWriter::new(File::create(&path)?);
            let mut out = Some(out);
            let mut exporter: Option<Exporter<BufWriter<File>>> = None;
            while let Some(event) = received.blocking_recv() {
                match event {
                    QueryEvent::Columns(columns) => {
                        if let Some(out) = out.take() {
                            let all = (0..columns.len()).collect();
                            exporter = Some(Exporter::new(out, options, &columns, all)?);
                        }
                    }
                    QueryEvent::Rows(rows) => {
                        if let Some(exporter) = exporter.as_mut() {
                            exporter.write_rows(&rows)?;
                        }
                    }
                    QueryEvent::Source(_) => {}
                }
            }
            match (exporter, out) {
                (Some(exporter), _) => exporter.finish(),
                (None, Some(out)) => Exporter::new(out, options, &[], Vec::new())?.finish(),
                (None, None) => Ok(0),
            }
        })
    };
    let outcome = conn.run(&sql, usize::MAX, &events).await;
    drop(events);
    let written = writer.await;
    let failed = |message: String| {
        let _ = std::fs::remove_file(&path);
        TableExport::Failed(message)
    };
    if control.is_cancelled() {
        let _ = std::fs::remove_file(&path);
        return TableExport::Cancelled;
    }
    match (outcome, written) {
        (Err(err), _) => failed(err.to_string()),
        (_, Err(err)) => failed(err.to_string()),
        (_, Ok(Err(err))) => failed(t!("export.write_failed", error = err.to_string()).into()),
        (Ok(_), Ok(Ok(rows))) => TableExport::Done(rows),
    }
}

/// Asks where to save the export, starting in Downloads. `None` when the
/// dialog is dismissed or cannot be shown.
pub async fn ask_path(name: &str, format: Format, cx: &mut AsyncWindowContext) -> Option<PathBuf> {
    let directory = directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(Path::to_path_buf))
        .or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()))
        .unwrap_or_default();
    let suggested = suggested_name(name, format);
    let picked = cx
        .update(|_, cx| cx.prompt_for_new_path(&directory, Some(&suggested)))
        .ok()?;
    match picked.await {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            tracing::warn!("opening the save dialog: {err}");
            None
        }
        Err(_) => None,
    }
}

/// Says the export is done, with a button to show the file.
pub fn notify_done(path: PathBuf, rows: u64, window: &mut Window, cx: &mut App) {
    let file = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let message = if rows == 1 {
        t!("export.done_one", file = file)
    } else {
        t!("export.done", count = group_digits(rows), file = file)
    };
    let notification = Notification::success(message).action(move |_, _, _| {
        let path = path.clone();
        Button::new("export-reveal")
            .small()
            .label(t!("export.reveal"))
            .on_click(move |_, _, cx| cx.reveal_path(&path))
    });
    window.push_notification(notification, cx);
}

pub fn notify_failed(error: String, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::error(error).title(t!("export.failed")), cx);
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's own `test` attribute would come along with it.
    use super::{
        Cell, Exporter, Format, LineEnd, Options, ResultColumn, Separator, is_json_number,
        suggested_name,
    };

    fn json() -> Options {
        Options {
            format: Format::Json,
            ..Options::default()
        }
    }

    fn column(name: &str, type_name: &str, numeric: bool) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            type_name: type_name.into(),
            numeric,
        }
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn export(options: Options, columns: &[ResultColumn], rows: Vec<Vec<Cell>>) -> String {
        export_some(options, columns, (0..columns.len()).collect(), rows)
    }

    fn export_some(
        options: Options,
        columns: &[ResultColumn],
        selected: Vec<usize>,
        rows: Vec<Vec<Cell>>,
    ) -> String {
        let rows: Vec<Box<[Cell]>> = rows.into_iter().map(Vec::into_boxed_slice).collect();
        let mut out = Vec::new();
        let mut exporter = Exporter::new(&mut out, options, columns, selected).unwrap();
        exporter.write_rows(&rows).unwrap();
        assert_eq!(exporter.finish().unwrap(), rows.len() as u64);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn csv_quotes_only_what_needs_it() {
        let columns = [
            column("id", "int4", true),
            column("note, etc", "text", false),
        ];
        let csv = export(
            Options::default(),
            &columns,
            vec![
                vec![text("1"), text("plain")],
                vec![text("2"), text("say \"hi\", then\nleave")],
                vec![text("3"), Cell::Null],
                vec![text("4"), Cell::Bytes(vec![0xde, 0xad].into())],
            ],
        );
        assert_eq!(
            csv,
            "\u{feff}id,\"note, etc\"\n\
             1,plain\n\
             2,\"say \"\"hi\"\", then\nleave\"\n\
             3,\n\
             4,0xdead\n"
        );
    }

    #[test]
    fn json_keeps_types_it_can_and_strings_otherwise() {
        let columns = [
            column("n", "numeric", true),
            column("ok", "bool", false),
            column("name", "text", false),
            column("name", "text", false),
            column("doc", "jsonb", false),
        ];
        let json = export(
            json(),
            &columns,
            vec![
                vec![
                    text("1.50"),
                    text("t"),
                    text("a \"b\"\n"),
                    Cell::Null,
                    text(r#"{"k": [1]}"#),
                ],
                vec![
                    text("NaN"),
                    text("f"),
                    text("9"),
                    Cell::Bytes(vec![1].into()),
                    text("{oops"),
                ],
            ],
        );
        let expected = concat!(
            "[\n",
            r#"{"n":1.50,"ok":true,"name":"a \"b\"\n","name_2":null,"doc":{"k": [1]}},"#,
            "\n",
            r#"{"n":"NaN","ok":false,"name":"9","name_2":"0x01","doc":"{oops"}"#,
            "\n]\n",
        );
        assert_eq!(json, expected);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 2);
    }

    #[test]
    fn csv_options_and_picked_columns() {
        let columns = [
            column("id", "int4", true),
            column("note", "text", false),
            column("skip", "text", false),
        ];
        let options = Options {
            separator: Separator::Tab,
            line_end: LineEnd::CrLf,
            header: true,
            bom: false,
            ..Options::default()
        };
        let csv = export_some(
            options,
            &columns,
            vec![1, 0],
            vec![vec![text("1"), text("a\tb, c"), text("x")]],
        );
        assert_eq!(csv, "note\tid\r\n\"a\tb, c\"\t1\r\n");
        let json = export_some(
            json(),
            &columns,
            vec![1],
            vec![vec![text("1"), text("a"), text("x")]],
        );
        assert_eq!(json, "[\n{\"note\":\"a\"}\n]\n");
    }

    #[test]
    fn json_with_no_rows_is_an_empty_array() {
        assert_eq!(
            export(json(), &[column("a", "text", false)], vec![]),
            "[]\n"
        );
    }

    #[test]
    fn json_numbers_follow_the_json_grammar() {
        for good in ["0", "-1", "12.5", "1e10", "-0.5E-3"] {
            assert!(is_json_number(good), "{good}");
        }
        for bad in [
            "", "-", "01", ".5", "5.", "1e", "+1", "NaN", "Infinity", "1 ",
        ] {
            assert!(!is_json_number(bad), "{bad}");
        }
    }

    #[test]
    fn suggested_names_drop_characters_file_systems_refuse() {
        assert_eq!(suggested_name("users", Format::Csv), "users.csv");
        assert_eq!(suggested_name("a/b:c", Format::Json), "a_b_c.json");
        assert_eq!(suggested_name("  ", Format::Csv), "export.csv");
    }

    /// A whole table, filtered and ordered, through a real SQLite file.
    #[tokio::test]
    async fn exports_every_matching_row_of_a_table() {
        use super::{Control, TableExport, TableQuery, export_table};
        use dataforge_core::{ConnectionConfig, DbKind};
        use dataforge_driver::{Session, TableRef};

        let dir = std::env::temp_dir().join(format!("dataforge-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("shop.db");
        std::fs::write(&db, b"").unwrap();
        let mut config = ConnectionConfig::new(DbKind::Sqlite);
        config.host = db.to_string_lossy().into_owned();
        let session = Session::connect(&config, None).await.unwrap();
        {
            let conn = session.open_query(None, false).await.unwrap();
            let (events, _received) = tokio::sync::mpsc::unbounded_channel();
            conn.run(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)",
                0,
                &events,
            )
            .await
            .unwrap();
            // More rows than one batch, so the file is written in pieces.
            conn.run(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1200) \
                 INSERT INTO t SELECT i, 'row ' || i FROM n",
                0,
                &events,
            )
            .await
            .unwrap();
        }
        let table = TableRef {
            database: "main".into(),
            schema: None,
            name: "t".into(),
        };
        let out = dir.join("t.csv");
        let query = |columns: &[&str], filter: Option<&str>, order_by: Option<&str>| TableQuery {
            table: table.clone(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            filter: filter.map(Into::into),
            order_by: order_by.map(Into::into),
        };
        let result = export_table(
            session.clone(),
            query(&[], Some("id % 2 = 0"), Some("id DESC")),
            out.clone(),
            Options::default(),
            Default::default(),
        )
        .await;
        assert!(matches!(result, TableExport::Done(600)));
        let csv = std::fs::read_to_string(&out).unwrap();
        let lines: Vec<&str> = csv.split('\n').collect();
        assert_eq!(lines[0], "\u{feff}id,name");
        assert_eq!(lines[1], "1200,row 1200");
        assert_eq!(lines[600], "2,row 2");
        assert_eq!(lines.len(), 602, "600 rows, the header and the end");

        // Some columns, Windows line ends, no header or byte order mark.
        let some = dir.join("some.csv");
        let options = Options {
            separator: Separator::Semicolon,
            line_end: LineEnd::CrLf,
            header: false,
            bom: false,
            ..Options::default()
        };
        let result = export_table(
            session.clone(),
            query(&["name"], Some("id <= 2"), Some("id")),
            some.clone(),
            options,
            Default::default(),
        )
        .await;
        assert!(matches!(result, TableExport::Done(2)));
        assert_eq!(
            std::fs::read_to_string(&some).unwrap(),
            "row 1\r\nrow 2\r\n"
        );

        // A filter the server refuses leaves no file behind.
        let bad = dir.join("bad.json");
        let result = export_table(
            session.clone(),
            query(&[], Some("no_such_column = 1"), None),
            bad.clone(),
            json(),
            Default::default(),
        )
        .await;
        assert!(matches!(result, TableExport::Failed(_)));
        assert!(!bad.exists());

        // Stopped before it starts: nothing is written.
        let control = std::sync::Arc::new(Control::default());
        control.cancel();
        let stopped = dir.join("stopped.csv");
        let result = export_table(
            session,
            query(&[], None, None),
            stopped.clone(),
            Options::default(),
            control,
        )
        .await;
        assert!(matches!(result, TableExport::Cancelled));
        assert!(!stopped.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Postgres, MySQL and MariaDB tables to valid JSON, against the servers
    /// in `dev/docker-compose.yml`; only with `DATAFORGE_TEST_DB=1`.
    #[tokio::test]
    async fn exports_tables_from_servers() {
        use super::{TableExport, TableQuery, export_table};
        use dataforge_core::{ConnectionConfig, DbKind, SslMode};
        use dataforge_driver::{Session, TableRef};

        if std::env::var_os("DATAFORGE_TEST_DB").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dataforge-export-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases = [
            (DbKind::Postgres, 5432, "app_db", Some("public"), "users"),
            (DbKind::MySql, 3306, "shop", None, "products"),
            (DbKind::MariaDb, 3307, "shop", None, "products"),
        ];
        for (kind, port, database, schema, name) in cases {
            let mut config = ConnectionConfig::new(kind);
            config.host = "127.0.0.1".into();
            config.port = port;
            config.username = "dataforge".into();
            config.ssl_mode = SslMode::Prefer;
            config.database = Some(database.into());
            let session = Session::connect(&config, Some("dataforge")).await.unwrap();
            let table = TableRef {
                database: database.into(),
                schema: schema.map(Into::into),
                name: name.into(),
            };
            let out = dir.join(format!("{kind:?}.json"));
            let query = TableQuery {
                table,
                columns: Vec::new(),
                filter: None,
                order_by: Some("id".into()),
            };
            let result =
                export_table(session, query, out.clone(), json(), Default::default()).await;
            let TableExport::Done(rows) = result else {
                panic!("{kind:?} export failed");
            };
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
            let items = json.as_array().unwrap();
            assert_eq!(items.len() as u64, rows, "{kind:?}");
            assert!(rows > 0, "{kind:?}");
            assert!(items[0]["id"].is_number(), "{kind:?}: {}", items[0]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
