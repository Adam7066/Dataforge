//! A table tab's edits that are not saved yet: changed values, rows marked
//! for deletion, and rows added after the page's own.
//!
//! Rows are counted the way the grid shows them: the page's rows first, then
//! the added ones. Columns are indexes into the page's columns. Nothing here
//! talks to the server; [`Edits::changes`] turns the edits into the
//! [`Change`]s that are shown for review and then run together.

use std::collections::{BTreeMap, BTreeSet};

use dataforge_driver::{Cell, Change, Field, ResultColumn};

/// What a cell shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown<'a> {
    /// The value as it was read.
    Original(&'a Cell),
    /// A value set here and not saved yet.
    Changed(&'a Cell),
    /// A cell of an added row left to the column's default.
    Default,
}

impl<'a> Shown<'a> {
    pub fn cell(self) -> Option<&'a Cell> {
        match self {
            Shown::Original(cell) | Shown::Changed(cell) => Some(cell),
            Shown::Default => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Loaded,
    Deleted,
    Added,
}

#[derive(Debug, Default)]
pub struct Edits {
    /// New values of page rows, by row and then column.
    changed: BTreeMap<usize, BTreeMap<usize, Cell>>,
    /// Page rows to delete. Their changed values are kept, to come back if
    /// the row is restored.
    deleted: BTreeSet<usize>,
    /// Added rows, each value `None` until set, for the column's default.
    added: Vec<Vec<Option<Cell>>>,
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.deleted.is_empty() && self.added.is_empty()
    }

    /// Rows with something to save: each becomes one statement.
    pub fn count(&self) -> usize {
        let updated = self
            .changed
            .keys()
            .filter(|row| !self.deleted.contains(row))
            .count();
        updated + self.deleted.len() + self.added.len()
    }

    pub fn added_rows(&self) -> usize {
        self.added.len()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn row_state(&self, row: usize, loaded: usize) -> RowState {
        if row >= loaded {
            RowState::Added
        } else if self.deleted.contains(&row) {
            RowState::Deleted
        } else {
            RowState::Loaded
        }
    }

    /// What the cell at `row`, `col` shows, or `None` past the last row.
    pub fn shown<'a>(
        &'a self,
        loaded: &'a [Box<[Cell]>],
        row: usize,
        col: usize,
    ) -> Option<Shown<'a>> {
        match loaded.get(row) {
            Some(values) => Some(match self.changed.get(&row).and_then(|row| row.get(&col)) {
                Some(value) => Shown::Changed(value),
                None => Shown::Original(values.get(col)?),
            }),
            None => Some(match self.added.get(row - loaded.len())?.get(col)? {
                Some(value) => Shown::Changed(value),
                None => Shown::Default,
            }),
        }
    }

    /// Set the cell at `row`, `col` to `value`. Setting a page row's value
    /// back to what was read drops the change.
    pub fn set(&mut self, loaded: &[Box<[Cell]>], row: usize, col: usize, value: Cell) {
        match loaded.get(row) {
            Some(values) => {
                if values.get(col) == Some(&value) {
                    self.revert(loaded, row, col);
                } else {
                    self.changed.entry(row).or_default().insert(col, value);
                }
            }
            None => {
                if let Some(slot) = self
                    .added
                    .get_mut(row - loaded.len())
                    .and_then(|added| added.get_mut(col))
                {
                    *slot = Some(value);
                }
            }
        }
    }

    /// Undo the change to one cell: a page row's value goes back to what was
    /// read, an added row's to the column's default.
    pub fn revert(&mut self, loaded: &[Box<[Cell]>], row: usize, col: usize) {
        if row < loaded.len() {
            if let Some(values) = self.changed.get_mut(&row) {
                values.remove(&col);
                if values.is_empty() {
                    self.changed.remove(&row);
                }
            }
        } else if let Some(slot) = self
            .added
            .get_mut(row - loaded.len())
            .and_then(|added| added.get_mut(col))
        {
            *slot = None;
        }
    }

    /// Add an empty row of `width` columns, returning its row.
    pub fn add_row(&mut self, loaded: usize, width: usize) -> usize {
        self.added.push(vec![None; width]);
        loaded + self.added.len() - 1
    }

    /// Mark page rows for deletion, and drop added ones.
    pub fn delete_rows(&mut self, loaded: usize, rows: impl IntoIterator<Item = usize>) {
        let mut added = Vec::new();
        for row in rows {
            if row < loaded {
                self.deleted.insert(row);
            } else {
                added.push(row - loaded);
            }
        }
        // From the last, so the earlier ones keep their places.
        added.sort_unstable();
        added.dedup();
        for ix in added.into_iter().rev() {
            if ix < self.added.len() {
                self.added.remove(ix);
            }
        }
    }

    pub fn restore_row(&mut self, row: usize) {
        self.deleted.remove(&row);
    }

    /// The statements' worth of change: deletions first, so a key they free
    /// can be taken by an update or a new row, then updates, then inserts.
    /// `key` holds the key columns' indexes.
    pub fn changes(
        &self,
        columns: &[ResultColumn],
        loaded: &[Box<[Cell]>],
        key: &[usize],
    ) -> Vec<Change> {
        let field = |col: usize, value: &Cell| {
            Field::new(
                columns[col].name.clone(),
                value.clone(),
                columns[col].numeric,
            )
        };
        let key_of = |row: usize| -> Vec<Field> {
            key.iter()
                .map(|&col| field(col, &loaded[row][col]))
                .collect()
        };
        let deletes = self
            .deleted
            .iter()
            .filter(|&&row| row < loaded.len())
            .map(|&row| Change::Delete { key: key_of(row) });
        let updates = self
            .changed
            .iter()
            .filter(|(row, _)| !self.deleted.contains(row) && **row < loaded.len())
            .map(|(&row, values)| Change::Update {
                key: key_of(row),
                values: values
                    .iter()
                    .map(|(&col, value)| field(col, value))
                    .collect(),
            });
        let inserts = self.added.iter().map(|values| Change::Insert {
            values: values
                .iter()
                .enumerate()
                .filter_map(|(col, value)| Some(field(col, value.as_ref()?)))
                .collect(),
        });
        deletes.chain(updates).chain(inserts).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn page() -> (Vec<ResultColumn>, Vec<Box<[Cell]>>) {
        let column = |name: &str, numeric: bool| ResultColumn {
            name: name.into(),
            type_name: String::new(),
            numeric,
        };
        let columns = vec![column("id", true), column("name", false)];
        let rows = vec![
            vec![text("1"), text("Coffee")].into_boxed_slice(),
            vec![text("2"), text("Tea")].into_boxed_slice(),
        ];
        (columns, rows)
    }

    #[test]
    fn setting_a_value_back_drops_the_change() {
        let (_, rows) = page();
        let mut edits = Edits::default();
        edits.set(&rows, 0, 1, text("Latte"));
        assert_eq!(
            edits.shown(&rows, 0, 1),
            Some(Shown::Changed(&text("Latte")))
        );
        assert_eq!(edits.count(), 1);
        edits.set(&rows, 0, 1, text("Coffee"));
        assert!(edits.is_empty());
        assert_eq!(
            edits.shown(&rows, 0, 1),
            Some(Shown::Original(&text("Coffee")))
        );
    }

    #[test]
    fn added_rows_start_at_their_defaults() {
        let (_, rows) = page();
        let mut edits = Edits::default();
        let row = edits.add_row(rows.len(), 2);
        assert_eq!(row, 2);
        assert_eq!(edits.row_state(row, rows.len()), RowState::Added);
        assert_eq!(edits.shown(&rows, row, 0), Some(Shown::Default));
        edits.set(&rows, row, 1, text("Mocha"));
        assert_eq!(
            edits.shown(&rows, row, 1),
            Some(Shown::Changed(&text("Mocha")))
        );
        edits.revert(&rows, row, 1);
        assert_eq!(edits.shown(&rows, row, 1), Some(Shown::Default));
        assert_eq!(edits.shown(&rows, row + 1, 0), None);
    }

    #[test]
    fn deleting_marks_page_rows_and_drops_added_ones() {
        let (_, rows) = page();
        let mut edits = Edits::default();
        edits.set(&rows, 1, 1, text("Green Tea"));
        edits.add_row(2, 2);
        edits.add_row(2, 2);
        edits.delete_rows(2, [1, 3]);
        assert_eq!(edits.row_state(1, 2), RowState::Deleted);
        assert_eq!(edits.added_rows(), 1);
        // The deleted row's change no longer counts, but comes back.
        assert_eq!(edits.count(), 2);
        edits.restore_row(1);
        assert_eq!(edits.count(), 2);
        assert!(matches!(edits.shown(&rows, 1, 1), Some(Shown::Changed(_))));
    }

    #[test]
    fn changes_delete_then_update_then_insert() {
        let (columns, rows) = page();
        let mut edits = Edits::default();
        let added = edits.add_row(2, 2);
        edits.set(&rows, added, 1, text("Mocha"));
        edits.set(&rows, 0, 0, text("10"));
        edits.delete_rows(2, [1]);
        let changes = edits.changes(&columns, &rows, &[0]);
        let id = |value: &str| Field::new("id", text(value), true);
        assert_eq!(
            changes,
            [
                Change::Delete { key: vec![id("2")] },
                // Matched by the key as it was read.
                Change::Update {
                    key: vec![id("1")],
                    values: vec![id("10")],
                },
                Change::Insert {
                    values: vec![Field::new("name", text("Mocha"), false)],
                },
            ]
        );
    }
}
