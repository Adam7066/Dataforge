//! Running what the user typed in a query tab.
//!
//! Each tab gets a [`QueryConnection`] of its own, apart from the session's
//! metadata connections, so `USE`, `SET`, and open transactions in one tab
//! never leak into another or into the tree. Rows stream to the caller in
//! batches while the statement runs; past the row limit the server is told
//! to stop. A [`Canceller`] stops a running statement from anywhere.

use std::time::{Duration, Instant};

use rust_i18n::t;
use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Cell, ResultColumn, TableRef};

/// Rows sent together, unless [`BATCH_INTERVAL`] passes first.
pub(crate) const BATCH_ROWS: usize = 500;
/// The longest rows wait before they are sent, so a slow query still shows
/// its first rows early.
pub(crate) const BATCH_INTERVAL: Duration = Duration::from_millis(100);

/// What a running statement reports before it finishes.
#[derive(Debug, Clone)]
pub enum QueryEvent {
    /// The statement returns rows with these columns. Sent once, first.
    Columns(Vec<ResultColumn>),
    /// The next rows, in order.
    Rows(Vec<Box<[Cell]>>),
    /// Every column that comes from a table comes from this one. Sent at
    /// most once, when the server says so; computed columns do not count.
    Source(TableRef),
}

/// How a statement ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Rows received, at most the limit.
    pub rows: u64,
    /// Rows changed, for statements that return none.
    pub affected: Option<u64>,
    /// More rows were there than the limit let through.
    pub truncated: bool,
}

/// Collects rows and sends them in batches.
pub(crate) struct RowSender<'a> {
    events: &'a UnboundedSender<QueryEvent>,
    batch: Vec<Box<[Cell]>>,
    last_sent: Instant,
    pub(crate) rows: u64,
    limit: u64,
}

impl<'a> RowSender<'a> {
    pub(crate) fn new(events: &'a UnboundedSender<QueryEvent>, limit: usize) -> Self {
        Self {
            events,
            batch: Vec::new(),
            last_sent: Instant::now(),
            rows: 0,
            limit: limit as u64,
        }
    }

    pub(crate) fn columns(&self, columns: Vec<ResultColumn>) {
        // A closed receiver means nobody is watching; the statement still
        // runs to its end so the connection stays in step.
        let _ = self.events.send(QueryEvent::Columns(columns));
    }

    pub(crate) fn is_full(&self) -> bool {
        self.rows >= self.limit
    }

    pub(crate) fn push(&mut self, row: Box<[Cell]>) {
        self.batch.push(row);
        self.rows += 1;
        if self.batch.len() >= BATCH_ROWS || self.last_sent.elapsed() >= BATCH_INTERVAL {
            self.flush();
        }
    }

    pub(crate) fn flush(&mut self) {
        if !self.batch.is_empty() {
            let _ = self
                .events
                .send(QueryEvent::Rows(std::mem::take(&mut self.batch)));
        }
        self.last_sent = Instant::now();
    }
}

/// Where in `sql` the 1-based character `position` falls, as
/// "line L, column C".
pub(crate) fn describe_position(sql: &str, position: usize) -> Option<String> {
    let mut line = 1;
    let mut column = 1;
    for (i, c) in sql.chars().enumerate() {
        if i + 1 == position {
            return Some(t!("query.position", line = line, column = column).into_owned());
        }
        if c == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::describe_position;

    #[test]
    fn positions_are_lines_and_columns() {
        let sql = "SELECT\n  nope FROM t";
        assert_eq!(
            describe_position(sql, 1).as_deref(),
            Some("line 1, column 1")
        );
        assert_eq!(
            describe_position(sql, 10).as_deref(),
            Some("line 2, column 3")
        );
        assert_eq!(
            describe_position("é\nx", 3).as_deref(),
            Some("line 2, column 1")
        );
        assert_eq!(describe_position(sql, 99), None);
    }
}
