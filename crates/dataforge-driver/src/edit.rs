//! Writing a table tab's edits back to the server.
//!
//! Each [`Change`] becomes one `UPDATE`, `INSERT`, or `DELETE`, its values
//! written as literals so the statements shown before they run are the ones
//! that run. They run together in one transaction (see
//! [`Session::apply`](crate::Session::apply)): an `UPDATE` or `DELETE` that
//! does not touch exactly one row rolls everything back, so a row changed or
//! removed by someone else since it was read is never written over blindly.

use dataforge_core::DbKind;

use crate::model::{Cell, TableRef, quote};

/// One column's value in a [`Change`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub column: String,
    pub value: Cell,
    /// The column holds numbers, so a value that reads as one is written
    /// without quotes (SQLite keeps a quoted number in an untyped column as
    /// text, and it then no longer equals the number).
    pub numeric: bool,
}

impl Field {
    pub fn new(column: impl Into<String>, value: Cell, numeric: bool) -> Self {
        Self {
            column: column.into(),
            value,
            numeric,
        }
    }
}

/// One row's worth of change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Set `values` in the row whose key columns hold `key`.
    Update { key: Vec<Field>, values: Vec<Field> },
    /// A new row; columns left out take their defaults.
    Insert { values: Vec<Field> },
    /// Remove the row whose key columns hold `key`.
    Delete { key: Vec<Field> },
}

impl Change {
    /// The statement for this change on `table`.
    pub fn sql(&self, kind: DbKind, table: &TableRef) -> String {
        let table = table.qualified(kind);
        match self {
            Change::Update { key, values } => {
                let set = values
                    .iter()
                    .map(|field| {
                        format!("{} = {}", quote(kind, &field.column), literal(kind, field))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("UPDATE {table} SET {set} WHERE {}", condition(kind, key))
            }
            Change::Insert { values } if values.is_empty() => match kind {
                DbKind::MySql | DbKind::MariaDb => format!("INSERT INTO {table} () VALUES ()"),
                DbKind::Postgres | DbKind::Sqlite => format!("INSERT INTO {table} DEFAULT VALUES"),
            },
            Change::Insert { values } => {
                let columns = values
                    .iter()
                    .map(|field| quote(kind, &field.column))
                    .collect::<Vec<_>>()
                    .join(", ");
                let literals = values
                    .iter()
                    .map(|field| literal(kind, field))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("INSERT INTO {table} ({columns}) VALUES ({literals})")
            }
            Change::Delete { key } => {
                format!("DELETE FROM {table} WHERE {}", condition(kind, key))
            }
        }
    }

    /// Whether the statement has to touch exactly one row.
    pub fn targets_one_row(&self) -> bool {
        !matches!(self, Change::Insert { .. })
    }
}

/// A statement of a batch and whether it must touch exactly one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditStatement {
    pub sql: String,
    pub one_row: bool,
}

/// The statements for `changes`, in order.
pub fn statements(kind: DbKind, table: &TableRef, changes: &[Change]) -> Vec<EditStatement> {
    changes
        .iter()
        .map(|change| EditStatement {
            sql: change.sql(kind, table),
            one_row: change.targets_one_row(),
        })
        .collect()
}

/// `a = 1 AND b IS NULL`, matching the row with `key`.
fn condition(kind: DbKind, key: &[Field]) -> String {
    key.iter()
        .map(|field| {
            let column = quote(kind, &field.column);
            match field.value {
                Cell::Null => format!("{column} IS NULL"),
                _ => format!("{column} = {}", literal(kind, field)),
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// `field`'s value as a SQL literal for `kind`.
fn literal(kind: DbKind, field: &Field) -> String {
    match &field.value {
        Cell::Null => "NULL".into(),
        Cell::Text(text) if field.numeric && is_number(text) => text.to_string(),
        Cell::Text(text) => string(kind, text),
        Cell::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
            match kind {
                // Postgres has no hex literal; decode() reads the same
                // whatever standard_conforming_strings is set to.
                DbKind::Postgres => format!("decode('{hex}', 'hex')"),
                DbKind::MySql | DbKind::MariaDb | DbKind::Sqlite => format!("X'{hex}'"),
            }
        }
    }
}

/// A plain decimal number: digits with an optional sign, point, and
/// exponent. Nothing else is ever written unquoted.
fn is_number(text: &str) -> bool {
    let rest = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = digits(whole)
        && fraction.is_none_or(digits)
        && !(whole.is_empty() && fraction.is_none_or(str::is_empty));
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    mantissa_ok && exponent_ok
}

/// `text` as a quoted string literal.
fn string(kind: DbKind, text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    match kind {
        // Doubling quotes is enough in standard strings; a backslash needs
        // an escape string, which reads backslashes the same either way
        // standard_conforming_strings is set.
        DbKind::Postgres if text.contains('\\') => {
            out.push_str("E'");
            for c in text.chars() {
                match c {
                    '\'' => out.push_str("''"),
                    '\\' => out.push_str("\\\\"),
                    c => out.push(c),
                }
            }
        }
        DbKind::Postgres | DbKind::Sqlite => {
            out.push('\'');
            for c in text.chars() {
                if c == '\'' {
                    out.push('\'');
                }
                out.push(c);
            }
        }
        // MySQL reads backslash escapes unless NO_BACKSLASH_ESCAPES is set;
        // the connection that runs these clears it.
        DbKind::MySql | DbKind::MariaDb => {
            out.push('\'');
            for c in text.chars() {
                match c {
                    '\'' => out.push_str("''"),
                    '\\' => out.push_str("\\\\"),
                    '\0' => out.push_str("\\0"),
                    c => out.push(c),
                }
            }
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> TableRef {
        TableRef {
            database: "shop".into(),
            schema: Some("public".into()),
            name: "products".into(),
        }
    }

    fn text(column: &str, value: &str, numeric: bool) -> Field {
        Field::new(column, Cell::Text(value.into()), numeric)
    }

    #[test]
    fn numbers_are_strict() {
        for yes in ["0", "-1", "3.5", ".5", "5.", "1e10", "-2.5E-3", "007"] {
            assert!(is_number(yes), "{yes}");
        }
        for no in [
            "", "-", ".", "e5", "1e", "1e+", "--1", "+1", "1 ", " 1", "0x10", "1;", "NaN", "1.2.3",
            "１",
        ] {
            assert!(!is_number(no), "{no}");
        }
    }

    #[test]
    fn strings_are_escaped_for_each_server() {
        assert_eq!(string(DbKind::Postgres, "it's"), "'it''s'");
        assert_eq!(string(DbKind::Postgres, r"a\b'"), r"E'a\\b'''");
        assert_eq!(string(DbKind::Sqlite, r"a\b'"), r"'a\b'''");
        assert_eq!(string(DbKind::MySql, "a\\b'\0"), r"'a\\b''\0'");
    }

    #[test]
    fn updates_match_the_key() {
        let change = Change::Update {
            key: vec![text("id", "7", true)],
            values: vec![
                text("name", "Tea's", false),
                Field::new("note", Cell::Null, false),
                text("price", "2.5", true),
                text("code", "12", false),
            ],
        };
        assert_eq!(
            change.sql(DbKind::Postgres, &table()),
            "UPDATE \"public\".\"products\" SET \"name\" = 'Tea''s', \"note\" = NULL, \
             \"price\" = 2.5, \"code\" = '12' WHERE \"id\" = 7"
        );
        // A typed value that is not a number stays quoted, so the server
        // rejects it instead of reading it as SQL.
        let change = Change::Update {
            key: vec![text("id", "7", true), Field::new("tag", Cell::Null, false)],
            values: vec![text("price", "1; DROP TABLE x", true)],
        };
        assert_eq!(
            change.sql(DbKind::MySql, &table()),
            "UPDATE `shop`.`products` SET `price` = '1; DROP TABLE x' \
             WHERE `id` = 7 AND `tag` IS NULL"
        );
        assert!(change.targets_one_row());
    }

    #[test]
    fn inserts_and_deletes() {
        let insert = Change::Insert {
            values: vec![text("name", "Coffee", false), text("price", "3", true)],
        };
        assert_eq!(
            insert.sql(DbKind::Sqlite, &table()),
            "INSERT INTO \"shop\".\"products\" (\"name\", \"price\") VALUES ('Coffee', 3)"
        );
        assert!(!insert.targets_one_row());
        let empty = Change::Insert { values: vec![] };
        assert_eq!(
            empty.sql(DbKind::Postgres, &table()),
            "INSERT INTO \"public\".\"products\" DEFAULT VALUES"
        );
        assert_eq!(
            empty.sql(DbKind::MariaDb, &table()),
            "INSERT INTO `shop`.`products` () VALUES ()"
        );
        let delete = Change::Delete {
            key: vec![Field::new(
                "hash",
                Cell::Bytes(vec![0xab, 0x01].into()),
                false,
            )],
        };
        assert_eq!(
            delete.sql(DbKind::Postgres, &table()),
            "DELETE FROM \"public\".\"products\" WHERE \"hash\" = decode('AB01', 'hex')"
        );
        assert_eq!(
            delete.sql(DbKind::Sqlite, &table()),
            "DELETE FROM \"shop\".\"products\" WHERE \"hash\" = X'AB01'"
        );
    }
}
