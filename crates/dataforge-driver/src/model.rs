//! What the drivers hand back: table data and table structure, the same
//! shape for every database.

use std::sync::Arc;

use dataforge_core::DbKind;

use crate::TableKind;

/// A table or view, located by database and (Postgres) schema.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableRef {
    pub database: String,
    /// `None` on MySQL and SQLite, which have no schema level. On SQLite the
    /// database is the attached name, `main` for the connection's file.
    pub schema: Option<String>,
    pub name: String,
}

impl TableRef {
    /// The name to use in SQL, every part quoted for `kind`.
    pub fn qualified(&self, kind: DbKind) -> String {
        match (kind, &self.schema) {
            (DbKind::Postgres, Some(schema)) => {
                format!("{}.{}", quote(kind, schema), quote(kind, &self.name))
            }
            (DbKind::Postgres, None) => quote(kind, &self.name),
            (DbKind::MySql | DbKind::MariaDb | DbKind::Sqlite, _) => {
                format!(
                    "{}.{}",
                    quote(kind, &self.database),
                    quote(kind, &self.name)
                )
            }
        }
    }
}

/// `name` as a quoted identifier: double quotes for Postgres and SQLite,
/// backticks for MySQL, with the quote character itself doubled.
pub fn quote(kind: DbKind, name: &str) -> String {
    let q = match kind {
        DbKind::Postgres | DbKind::Sqlite => '"',
        DbKind::MySql | DbKind::MariaDb => '`',
    };
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push(q);
    for c in name.chars() {
        if c == q {
            quoted.push(q);
        }
        quoted.push(c);
    }
    quoted.push(q);
    quoted
}

/// One value of a result. Everything a server sends is shown as text except
/// binary columns, kept as bytes so they can be shown as hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cell {
    Null,
    Text(Arc<str>),
    Bytes(Arc<[u8]>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultColumn {
    pub name: String,
    /// The server's name for the type, e.g. `int8` or `VARCHAR`.
    pub type_name: String,
    /// Numbers are right-aligned when shown.
    pub numeric: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResultSet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Box<[Cell]>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Ascending,
    Descending,
}

/// Which page of a table to fetch, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOptions {
    pub limit: u64,
    pub offset: u64,
    /// The `ORDER BY` list, used as typed, e.g. `created_at DESC, id`.
    /// [`order_by`] builds one for a single column.
    pub order_by: Option<String>,
    /// A boolean SQL expression, used as typed as the `WHERE` clause.
    pub filter: Option<String>,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            limit: 1000,
            offset: 0,
            order_by: None,
            filter: None,
        }
    }
}

/// An `ORDER BY` list sorting by the one column `column`.
pub fn order_by(kind: DbKind, column: &str, order: SortOrder) -> String {
    let direction = match order {
        SortOrder::Ascending => "ASC",
        SortOrder::Descending => "DESC",
    };
    format!("{} {direction}", quote(kind, column))
}

/// `SELECT * FROM table [WHERE …] [ORDER BY …] LIMIT … OFFSET …`, the
/// statement a table page is fetched with.
pub fn select_sql(kind: DbKind, table: &TableRef, options: &FetchOptions) -> String {
    let mut sql = select_all_sql(
        kind,
        table,
        &[],
        options.filter.as_deref(),
        options.order_by.as_deref(),
    );
    sql.push_str(&format!(
        " LIMIT {} OFFSET {}",
        options.limit, options.offset
    ));
    sql
}

/// `SELECT columns FROM table [WHERE …] [ORDER BY …]`: every row a table
/// tab's conditions match, as an export takes them. No `columns` means `*`.
pub fn select_all_sql(
    kind: DbKind,
    table: &TableRef,
    columns: &[String],
    filter: Option<&str>,
    order_by: Option<&str>,
) -> String {
    let list = if columns.is_empty() {
        "*".to_owned()
    } else {
        columns
            .iter()
            .map(|column| quote(kind, column))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut sql = format!("SELECT {list} FROM {}", table.qualified(kind));
    push_filter(&mut sql, filter);
    if let Some(order) = typed(order_by) {
        // On its own line so a trailing `--` comment cannot swallow LIMIT.
        sql.push_str(&format!(" ORDER BY {order}\n"));
    }
    sql
}

/// `SELECT COUNT(*) FROM table [WHERE …]`.
pub(crate) fn count_sql(kind: DbKind, table: &TableRef, filter: Option<&str>) -> String {
    let mut sql = format!("SELECT COUNT(*) FROM {}", table.qualified(kind));
    push_filter(&mut sql, filter);
    sql
}

/// A typed clause, unless it is blank.
fn typed(clause: Option<&str>) -> Option<&str> {
    clause.map(str::trim).filter(|c| !c.is_empty())
}

fn push_filter(sql: &mut String, filter: Option<&str>) {
    if let Some(filter) = typed(filter) {
        // On its own line so a trailing `--` comment cannot swallow the rest.
        sql.push_str(&format!(" WHERE ({filter}\n)"));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    /// The full declared type, e.g. `varchar(255)` or `numeric(10,2)`.
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
    /// `auto_increment`, `identity`, `generated`, …
    pub extra: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    pub name: String,
    /// Column names, or expressions for expression indexes.
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyInfo {
    pub name: String,
    pub columns: Vec<String>,
    /// The referenced table as it reads in SQL, e.g. `public.users`.
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStructure {
    pub kind: TableKind,
    /// The server's estimate, which may be stale or missing.
    pub estimated_rows: Option<u64>,
    pub comment: Option<String>,
    /// MySQL storage engine.
    pub engine: Option<String>,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKeyInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn users() -> TableRef {
        TableRef {
            database: "app".into(),
            schema: Some("public".into()),
            name: "users".into(),
        }
    }

    #[test]
    fn identifiers_are_quoted_and_escaped() {
        assert_eq!(quote(DbKind::Postgres, r#"we"ird"#), r#""we""ird""#);
        assert_eq!(quote(DbKind::MySql, "we`ird"), "`we``ird`");
        assert_eq!(users().qualified(DbKind::Postgres), r#""public"."users""#);
        let shop = TableRef {
            database: "shop".into(),
            schema: None,
            name: "products".into(),
        };
        assert_eq!(shop.qualified(DbKind::MySql), "`shop`.`products`");
        let main = TableRef {
            database: "main".into(),
            schema: None,
            name: "we\"ird".into(),
        };
        assert_eq!(main.qualified(DbKind::Sqlite), r#""main"."we""ird""#);
    }

    #[test]
    fn select_has_filter_order_and_page() {
        let options = FetchOptions {
            limit: 100,
            offset: 200,
            order_by: Some(order_by(
                DbKind::Postgres,
                "created_at",
                SortOrder::Descending,
            )),
            filter: Some(" id > 5 -- recent ".into()),
        };
        assert_eq!(
            select_sql(DbKind::Postgres, &users(), &options),
            "SELECT * FROM \"public\".\"users\" WHERE (id > 5 -- recent\n) \
             ORDER BY \"created_at\" DESC\n LIMIT 100 OFFSET 200"
        );
        let typed = FetchOptions {
            order_by: Some(" name, id DESC -- typed ".into()),
            ..FetchOptions::default()
        };
        assert_eq!(
            select_sql(DbKind::MySql, &users(), &typed),
            "SELECT * FROM `app`.`users` \
             ORDER BY name, id DESC -- typed\n LIMIT 1000 OFFSET 0"
        );
        let blank = FetchOptions {
            order_by: Some(" ".into()),
            filter: Some("  ".into()),
            ..FetchOptions::default()
        };
        assert_eq!(
            select_sql(DbKind::Postgres, &users(), &blank),
            "SELECT * FROM \"public\".\"users\" LIMIT 1000 OFFSET 0"
        );
        assert_eq!(
            count_sql(DbKind::Postgres, &users(), Some("x")),
            "SELECT COUNT(*) FROM \"public\".\"users\" WHERE (x\n)"
        );
    }

    #[test]
    fn select_all_names_the_columns_asked_for() {
        assert_eq!(
            select_all_sql(DbKind::MySql, &users(), &[], Some("id > 5"), Some("id")),
            "SELECT * FROM `app`.`users` WHERE (id > 5\n) ORDER BY id\n"
        );
        assert_eq!(
            select_all_sql(
                DbKind::Postgres,
                &users(),
                &["id".into(), "we\"ird".into()],
                None,
                None
            ),
            "SELECT \"id\", \"we\"\"ird\" FROM \"public\".\"users\""
        );
    }
}
