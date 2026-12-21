//! SQL completion: keywords, functions, and the tables and columns of the
//! editor's connection.
//!
//! [`dataforge_driver::sql::completion_site`] reads what the cursor is
//! after; the names come from the [`Catalog`], the same cache the tree and
//! the inspector use. A list or a table structure not loaded yet is loaded
//! first, so the menu shows it on the first keystroke rather than the next.

use std::rc::Rc;
use std::time::Duration;

use dataforge_core::{ConnectionId, DbKind};
use dataforge_driver::sql::{self, CompletionSite, TableMention, Wants};
use dataforge_driver::{TableInfo, TableKind, TableRef, quote};
use gpui_kit::component::input::{
    CompletionProvider, EditorState, ShowCompletions, highlight_contains,
};
use gpui_kit::component::{Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    TextEdit,
};
use rust_i18n::t;

use crate::catalog::{Catalog, Children, Fetch, Load, NodeKey};

/// The widest the menu grows.
const MENU_WIDTH: f32 = 480.;
/// Items shown at most; more than this is not worth scrolling through.
const MAX_ITEMS: usize = 200;
/// How often a load in progress is checked on.
const POLL: Duration = Duration::from_millis(25);
/// How long the menu waits for loads before showing what it has.
const WAIT: Duration = Duration::from_secs(3);

/// What an editor completes against.
#[derive(Debug, Clone)]
pub struct Target {
    pub connection: ConnectionId,
    pub kind: DbKind,
    /// The database unqualified names are in; `None` when the connection
    /// picked none (MySQL).
    pub database: Option<SharedString>,
    /// The Postgres schema unqualified names are looked up in first.
    pub schema: Option<SharedString>,
    /// Tables in scope whatever the text says, e.g. the table a filter is
    /// typed for.
    pub tables: Vec<TableRef>,
    /// The editor holds one expression (a filter, a sort), not statements:
    /// no other tables, no statement keywords.
    pub expression: bool,
}

type TargetFn = dyn Fn(&App) -> Option<Target>;

/// Bind the key that opens the menu without typing, in the editors that
/// complete SQL.
pub fn init(cx: &mut App) {
    cx.bind_keys(
        ["QueryView > Input", "TableConditions > Input"]
            .map(|context| KeyBinding::new("ctrl-space", ShowCompletions, Some(context))),
    );
}

/// Give `editor` SQL completion against whatever `target` says.
pub fn attach(
    editor: &Entity<EditorState>,
    catalog: Entity<Catalog>,
    target: impl Fn(&App) -> Option<Target> + 'static,
    cx: &mut App,
) {
    let provider = Rc::new(SqlCompletion {
        catalog,
        target: Rc::new(target),
    });
    editor.update(cx, |editor, _| {
        let lsp = editor.lsp_mut();
        lsp.completion_provider = Some(provider);
        lsp.set_completion_highlighter(Rc::new(highlight_contains));
        // Room for a column's table and a long type, e.g. `timestamp with
        // time zone`.
        lsp.completion_menu.max_width = px(MENU_WIDTH);
    });
}

struct SqlCompletion {
    catalog: Entity<Catalog>,
    target: Rc<TargetFn>,
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let target = (self.target)(cx);
        let kind = target.as_ref().map_or(DbKind::Postgres, |t| t.kind);
        let sql = text.to_string();
        let Some(site) = sql::completion_site(&sql, kind, offset) else {
            return Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        };
        let typed = sql[site.word.clone()].to_owned();
        let range = lsp_types::Range {
            start: text.offset_to_position(site.word.start),
            end: text.offset_to_position(site.word.end),
        };
        let catalog = self.catalog.clone();
        cx.spawn(async move |cx| {
            let candidates = match target {
                Some(target) => gather(&catalog, &target, &site, cx).await,
                None => words(kind, site.wants, false),
            };
            Ok(CompletionResponse::Array(items(candidates, &typed, range)))
        })
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        !new_text.is_empty()
            && new_text
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
    }
}

/// One thing the menu can offer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    label: String,
    /// The text put in place of the typed word.
    insert: String,
    kind: Category,
    detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    Column,
    Table,
    Namespace,
    Keyword,
    Function,
}

/// Load what `site` needs from the catalog, then list what fits there.
async fn gather(
    catalog: &Entity<Catalog>,
    target: &Target,
    site: &CompletionSite,
    cx: &mut AsyncApp,
) -> Vec<Candidate> {
    if !catalog.read_with(cx, |catalog, _| catalog.is_connected(target.connection)) {
        return words(target.kind, site.wants, target.expression);
    }
    // The lists names are looked up in, then the lists the qualifier and
    // the statement's own qualifiers point at (only once their parent list
    // says they exist), then the structures of the tables in play.
    let base = cx.update(|cx| scope(target, catalog.read(cx)).base);
    load_lists(catalog, base, cx).await;
    let more = cx.update(|cx| scope(target, catalog.read(cx)).qualified(site));
    load_lists(catalog, more, cx).await;
    let tables = cx.update(|cx| scope(target, catalog.read(cx)).tables_in_play(site));
    load_structures(catalog, target.connection, &tables, cx).await;
    cx.update(|cx| scope(target, catalog.read(cx)).candidates(site))
}

/// Start loading `keys` that are not loaded, and wait for them.
async fn load_lists(catalog: &Entity<Catalog>, keys: Vec<NodeKey>, cx: &mut AsyncApp) {
    if keys.is_empty() {
        return;
    }
    catalog.update(cx, |catalog, cx| {
        for key in &keys {
            if catalog.load(key).is_none() {
                catalog.load_children(key.clone(), cx);
            }
        }
    });
    settle(cx, |cx| {
        let catalog = catalog.read(cx);
        keys.iter()
            .any(|key| matches!(catalog.load(key), Some(Load::Loading(_))))
    })
    .await;
}

async fn load_structures(
    catalog: &Entity<Catalog>,
    connection: ConnectionId,
    tables: &[TableRef],
    cx: &mut AsyncApp,
) {
    if tables.is_empty() {
        return;
    }
    catalog.update(cx, |catalog, cx| {
        for table in tables {
            catalog.ensure_structure(connection, table, cx);
        }
    });
    settle(cx, |cx| {
        let catalog = catalog.read(cx);
        tables.iter().any(|table| {
            matches!(
                catalog.structure(connection, table),
                Some(Fetch::Loading(_))
            )
        })
    })
    .await;
}

/// Wait while `pending` holds, up to [`WAIT`].
async fn settle(cx: &mut AsyncApp, pending: impl Fn(&App) -> bool) {
    let mut waited = Duration::ZERO;
    while waited < WAIT && cx.update(|cx| pending(cx)) {
        cx.background_executor().timer(POLL).await;
        waited += POLL;
    }
}

/// The names one target can see in the catalog.
struct Scope<'a> {
    target: &'a Target,
    catalog: &'a Catalog,
    /// Lists unqualified names are looked up in.
    base: Vec<NodeKey>,
}

fn scope<'a>(target: &'a Target, catalog: &'a Catalog) -> Scope<'a> {
    let id = target.connection;
    let mut base = Vec::new();
    if let Some(db) = &target.database {
        base.push(NodeKey::Database(id, db.clone()));
        if target.kind == DbKind::Postgres {
            base.push(NodeKey::Schema(id, db.clone(), default_schema(target)));
        }
    }
    Scope {
        target,
        catalog,
        base,
    }
}

fn default_schema(target: &Target) -> SharedString {
    target.schema.clone().unwrap_or_else(|| "public".into())
}

impl Scope<'_> {
    fn id(&self) -> ConnectionId {
        self.target.connection
    }

    fn names(&self, key: &NodeKey) -> Option<&[SharedString]> {
        match self.catalog.load(key)? {
            Load::Loaded(Children::Databases(names) | Children::Schemas(names)) => Some(names),
            _ => None,
        }
    }

    fn tables(&self, key: &NodeKey) -> Option<&[TableInfo]> {
        match self.catalog.load(key)? {
            Load::Loaded(Children::Tables(tables)) => Some(tables),
            _ => None,
        }
    }

    /// The databases (MySQL, SQLite) or schemas (Postgres) of the target.
    fn namespaces(&self) -> &[SharedString] {
        let key = match (self.target.kind, &self.target.database) {
            (DbKind::Postgres, Some(db)) => NodeKey::Database(self.id(), db.clone()),
            (DbKind::Postgres, None) => return &[],
            _ => NodeKey::Connection(self.id()),
        };
        self.names(&key).unwrap_or_default()
    }

    /// The list holding the tables of namespace `name`, if it exists.
    fn namespace(&self, name: &str) -> Option<NodeKey> {
        let found = find(self.namespaces(), |n| n.as_ref(), name)?.clone();
        Some(match (self.target.kind, &self.target.database) {
            (DbKind::Postgres, Some(db)) => NodeKey::Schema(self.id(), db.clone(), found),
            _ => NodeKey::Database(self.id(), found),
        })
    }

    /// The list holding the tables of unqualified names.
    fn home(&self) -> Option<NodeKey> {
        self.base.last().cloned()
    }

    /// Lists for the names the qualifier and the statement's tables start
    /// with.
    fn qualified(&self, site: &CompletionSite) -> Vec<NodeKey> {
        let firsts = site
            .qualifier
            .first()
            .into_iter()
            .chain(site.tables.iter().filter_map(|t| t.qualifier.last()));
        let mut keys: Vec<NodeKey> = firsts.filter_map(|name| self.namespace(name)).collect();
        keys.dedup();
        keys
    }

    /// The table in list `key` called `name`, as the catalog spells it.
    fn table_in(&self, key: &NodeKey, name: &str) -> Option<TableRef> {
        let tables = self.tables(key)?;
        let table = find(tables, |t| &t.name, name)?;
        Some(match key {
            NodeKey::Schema(_, db, schema) => TableRef {
                database: db.to_string(),
                schema: Some(schema.to_string()),
                name: table.name.clone(),
            },
            NodeKey::Database(_, db) => TableRef {
                database: db.to_string(),
                schema: None,
                name: table.name.clone(),
            },
            NodeKey::Connection(_) => return None,
        })
    }

    /// The table a statement names.
    fn resolve(&self, mention: &TableMention) -> Option<TableRef> {
        match mention.qualifier.last() {
            Some(namespace) => self.table_in(&self.namespace(namespace)?, &mention.name),
            None => self.table_in(&self.home()?, &mention.name),
        }
    }

    /// The table `name` stands for in `site`: an alias, a table the
    /// statement names, or a table of the target's own.
    fn by_name(&self, site: &CompletionSite, name: &str) -> Option<TableRef> {
        let same = |a: &str| a.eq_ignore_ascii_case(name);
        if let Some(mention) = site
            .tables
            .iter()
            .find(|m| m.alias.as_deref().is_some_and(same))
            .or_else(|| site.tables.iter().find(|m| same(&m.name)))
        {
            return self.resolve(mention);
        }
        if let Some(table) = self.target.tables.iter().find(|t| same(&t.name)) {
            return Some(table.clone());
        }
        self.table_in(&self.home()?, name)
    }

    /// Tables whose columns the menu offers at `site`.
    fn tables_in_play(&self, site: &CompletionSite) -> Vec<TableRef> {
        let mut tables = match site.qualifier.as_slice() {
            [] if site.wants == Wants::Any => {
                let mut tables: Vec<TableRef> =
                    site.tables.iter().filter_map(|m| self.resolve(m)).collect();
                tables.extend(self.target.tables.iter().cloned());
                tables
            }
            [] => Vec::new(),
            [name] => self.by_name(site, name).into_iter().collect(),
            [.., namespace, table] => self
                .namespace(namespace)
                .and_then(|key| self.table_in(&key, table))
                .into_iter()
                .collect(),
        };
        tables.dedup();
        tables
    }

    fn columns(&self, table: &TableRef, out: &mut Vec<Candidate>) {
        let Some(Fetch::Ready(structure)) = self.catalog.structure(self.id(), table) else {
            return;
        };
        for column in &structure.columns {
            out.push(Candidate {
                label: column.name.clone(),
                insert: name(self.target.kind, &column.name),
                kind: Category::Column,
                detail: Some(format!("{} · {}", table.name, column.data_type)),
            });
        }
    }

    fn table_list(&self, key: &NodeKey, out: &mut Vec<Candidate>) {
        for table in self.tables(key).unwrap_or_default() {
            out.push(Candidate {
                label: table.name.clone(),
                insert: name(self.target.kind, &table.name),
                kind: Category::Table,
                detail: Some(
                    match table.kind {
                        TableKind::Table => t!("completion.table"),
                        TableKind::View => t!("completion.view"),
                    }
                    .into(),
                ),
            });
        }
    }

    fn namespace_list(&self, out: &mut Vec<Candidate>) {
        let detail = match self.target.kind {
            DbKind::Postgres => t!("completion.schema"),
            _ => t!("completion.database"),
        };
        for namespace in self.namespaces() {
            out.push(Candidate {
                label: namespace.to_string(),
                insert: name(self.target.kind, namespace),
                kind: Category::Namespace,
                detail: Some(detail.to_string()),
            });
        }
    }

    fn candidates(&self, site: &CompletionSite) -> Vec<Candidate> {
        let mut out = Vec::new();
        match site.qualifier.as_slice() {
            [] => {
                if site.wants == Wants::Any {
                    for table in self.tables_in_play(site) {
                        self.columns(&table, &mut out);
                    }
                }
                if site.wants != Wants::Keyword && !self.target.expression {
                    if let Some(home) = self.home() {
                        self.table_list(&home, &mut out);
                    }
                    self.namespace_list(&mut out);
                }
                out.extend(words(self.target.kind, site.wants, self.target.expression));
            }
            [first, ..] => {
                for table in self.tables_in_play(site) {
                    self.columns(&table, &mut out);
                }
                // `schema.` or `database.` lists its tables.
                if site.qualifier.len() == 1
                    && let Some(key) = self.namespace(first)
                {
                    self.table_list(&key, &mut out);
                }
            }
        }
        out
    }
}

/// The item of `items` whose name is `wanted`: spelled the same, else the
/// same but for case.
fn find<'a, T>(items: &'a [T], name: impl Fn(&T) -> &str, wanted: &str) -> Option<&'a T> {
    items.iter().find(|item| name(item) == wanted).or_else(|| {
        items
            .iter()
            .find(|item| name(item).eq_ignore_ascii_case(wanted))
    })
}

/// `name` as it can be typed: bare when it is a plain word, quoted
/// otherwise. Postgres folds bare names to lower case, so a name with
/// capitals needs quotes there.
fn name(kind: DbKind, name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !(kind == DbKind::Postgres && name.chars().any(|c| c.is_ascii_uppercase()))
        && !sql::is_reserved(name);
    if plain {
        name.to_owned()
    } else {
        quote(kind, name)
    }
}

/// Keywords, and where a value goes, functions. In an `expression` only
/// the keywords that go inside one.
fn words(kind: DbKind, wants: Wants, expression: bool) -> Vec<Candidate> {
    if wants == Wants::Table {
        return Vec::new();
    }
    let keywords: Box<dyn Iterator<Item = &&str>> = if expression {
        Box::new(EXPRESSION_KEYWORDS.iter().chain(match kind {
            DbKind::Postgres => &["ILIKE"][..],
            _ => &[],
        }))
    } else {
        Box::new(KEYWORDS.iter().chain(match kind {
            DbKind::Postgres => PG_KEYWORDS,
            DbKind::MySql | DbKind::MariaDb => MYSQL_KEYWORDS,
            DbKind::Sqlite => SQLITE_KEYWORDS,
        }))
    };
    let mut out: Vec<Candidate> = keywords
        .map(|k| Candidate {
            label: (*k).into(),
            insert: (*k).into(),
            kind: Category::Keyword,
            detail: None,
        })
        .collect();
    if wants == Wants::Any {
        let functions = FUNCTIONS.iter().chain(match kind {
            DbKind::Postgres => PG_FUNCTIONS,
            DbKind::MySql | DbKind::MariaDb => MYSQL_FUNCTIONS,
            DbKind::Sqlite => SQLITE_FUNCTIONS,
        });
        out.extend(functions.map(|f| Candidate {
            label: (*f).into(),
            insert: (*f).into(),
            kind: Category::Function,
            detail: Some(t!("completion.function").into()),
        }));
    }
    out
}

/// Turn `candidates` into menu items for the `typed` word at `range`: the
/// ones starting with it first, then the ones containing it.
fn items(candidates: Vec<Candidate>, typed: &str, range: lsp_types::Range) -> Vec<CompletionItem> {
    let typed_lower = typed.to_lowercase();
    // Keywords follow the case the word is typed in.
    let lower_keywords = !typed.is_empty() && typed == typed_lower;
    let mut ranked: Vec<(u8, Candidate)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let label = candidate.label.to_lowercase();
            // One letter is in too many names to match anywhere but the start.
            let tier = if label.starts_with(&typed_lower) {
                0
            } else if typed.chars().count() > 1 && label.contains(&typed_lower) {
                1
            } else {
                return None;
            };
            Some((tier, candidate))
        })
        .collect();
    ranked.sort_by(|(a_tier, a), (b_tier, b)| {
        (a_tier, a.kind, a.label.to_lowercase()).cmp(&(b_tier, b.kind, b.label.to_lowercase()))
    });
    ranked.dedup_by(|(_, a), (_, b)| a.label == b.label && a.kind == b.kind);
    ranked
        .into_iter()
        .take(MAX_ITEMS)
        .map(|(_, candidate)| {
            let keyword = matches!(candidate.kind, Category::Keyword | Category::Function);
            let insert = if keyword && lower_keywords {
                candidate.insert.to_lowercase()
            } else {
                candidate.insert
            };
            CompletionItem {
                label: candidate.label,
                kind: Some(match candidate.kind {
                    Category::Column => CompletionItemKind::FIELD,
                    Category::Table => CompletionItemKind::STRUCT,
                    Category::Namespace => CompletionItemKind::MODULE,
                    Category::Keyword => CompletionItemKind::KEYWORD,
                    Category::Function => CompletionItemKind::FUNCTION,
                }),
                detail: candidate.detail,
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range,
                    new_text: insert,
                })),
                ..Default::default()
            }
        })
        .collect()
}

const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "NULL",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "AS",
    "ON",
    "JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "INNER JOIN",
    "CROSS JOIN",
    "USING",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "DISTINCT",
    "UNION",
    "UNION ALL",
    "INTERSECT",
    "EXCEPT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "ASC",
    "DESC",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "CREATE TABLE",
    "CREATE INDEX",
    "CREATE VIEW",
    "ALTER TABLE",
    "DROP TABLE",
    "ADD COLUMN",
    "DROP COLUMN",
    "PRIMARY KEY",
    "FOREIGN KEY",
    "REFERENCES",
    "DEFAULT",
    "UNIQUE",
    "CHECK",
    "CONSTRAINT",
    "WITH",
    "RECURSIVE",
    "EXPLAIN",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "TRUE",
    "FALSE",
];

/// What goes inside a filter or a sort.
const EXPRESSION_KEYWORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "NULL",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "ASC",
    "DESC",
    "NULLS FIRST",
    "NULLS LAST",
    "TRUE",
    "FALSE",
];

const PG_KEYWORDS: &[&str] = &[
    "ILIKE",
    "RETURNING",
    "FULL JOIN",
    "LATERAL",
    "ON CONFLICT",
    "DO NOTHING",
    "TRUNCATE",
    "ANALYZE",
    "SHOW",
];

const MYSQL_KEYWORDS: &[&str] = &[
    "SHOW TABLES",
    "SHOW DATABASES",
    "SHOW CREATE TABLE",
    "DESCRIBE",
    "USE",
    "REPLACE INTO",
    "ON DUPLICATE KEY UPDATE",
    "TRUNCATE",
    "AUTO_INCREMENT",
];

const SQLITE_KEYWORDS: &[&str] = &[
    "RETURNING",
    "PRAGMA",
    "INSERT OR REPLACE INTO",
    "INSERT OR IGNORE INTO",
    "ON CONFLICT",
    "DO NOTHING",
    "AUTOINCREMENT",
    "ATTACH DATABASE",
    "VACUUM",
];

const FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "NULLIF",
    "CAST",
    "LOWER",
    "UPPER",
    "LENGTH",
    "SUBSTR",
    "TRIM",
    "REPLACE",
    "ROUND",
    "ABS",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
];

const PG_FUNCTIONS: &[&str] = &[
    "NOW",
    "CONCAT",
    "EXTRACT",
    "DATE_TRUNC",
    "TO_CHAR",
    "STRING_AGG",
    "ARRAY_AGG",
    "JSON_AGG",
    "JSONB_BUILD_OBJECT",
    "GREATEST",
    "LEAST",
    "GEN_RANDOM_UUID",
    "RANDOM",
];

const MYSQL_FUNCTIONS: &[&str] = &[
    "NOW",
    "CONCAT",
    "IFNULL",
    "IF",
    "DATE_FORMAT",
    "DATE",
    "GROUP_CONCAT",
    "JSON_EXTRACT",
    "GREATEST",
    "LEAST",
    "UUID",
    "RAND",
];

const SQLITE_FUNCTIONS: &[&str] = &[
    "IFNULL",
    "IIF",
    "DATE",
    "DATETIME",
    "STRFTIME",
    "GROUP_CONCAT",
    "JSON_EXTRACT",
    "TYPEOF",
    "RANDOM",
];

#[cfg(test)]
mod tests {
    use dataforge_core::DbKind;
    use dataforge_driver::sql::Wants;
    use lsp_types::{CompletionItem, CompletionTextEdit};

    use super::{Candidate, Category, items, name, words};

    fn labels(items: &[CompletionItem]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    fn candidate(label: &str, kind: Category) -> Candidate {
        Candidate {
            label: label.into(),
            insert: label.into(),
            kind,
            detail: None,
        }
    }

    #[test]
    fn names_are_quoted_only_when_they_must_be() {
        assert_eq!(name(DbKind::Postgres, "users"), "users");
        assert_eq!(name(DbKind::Postgres, "Users"), "\"Users\"");
        assert_eq!(name(DbKind::MySql, "Users"), "Users");
        assert_eq!(name(DbKind::MySql, "order items"), "`order items`");
        assert_eq!(name(DbKind::Sqlite, "order"), "\"order\"");
        assert_eq!(name(DbKind::Postgres, "2fa"), "\"2fa\"");
    }

    #[test]
    fn prefix_matches_come_before_the_rest() {
        let range = lsp_types::Range::default();
        let candidates = vec![
            candidate("SELECT", Category::Keyword),
            candidate("user_id", Category::Column),
            candidate("users", Category::Table),
            candidate("created_by_user", Category::Column),
            candidate("orders", Category::Table),
        ];
        let found = items(candidates.clone(), "user", range);
        assert_eq!(labels(&found), ["user_id", "users", "created_by_user"]);
        // One letter matches only at the start.
        assert_eq!(
            labels(&items(candidates.clone(), "r", range)),
            Vec::<&str>::new()
        );
        let all = items(candidates.clone(), "", range);
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].label, "created_by_user");
        // Keywords follow the typed case; names keep their own.
        let typed = items(candidates, "sel", range);
        let Some(CompletionTextEdit::Edit(edit)) = &typed[0].text_edit else {
            panic!("an edit");
        };
        assert_eq!(edit.new_text, "select");
    }

    #[test]
    fn tables_are_not_offered_keywords() {
        assert!(words(DbKind::Postgres, Wants::Table, false).is_empty());
        let keywords = words(DbKind::Sqlite, Wants::Keyword, false);
        assert!(keywords.iter().all(|c| c.kind == Category::Keyword));
        assert!(keywords.iter().any(|c| c.label == "PRAGMA"));
        let any = words(DbKind::MySql, Wants::Any, false);
        assert!(any.iter().any(|c| c.label == "GROUP_CONCAT"));
        // A filter takes no statements.
        let filter = words(DbKind::Postgres, Wants::Any, true);
        assert!(filter.iter().any(|c| c.label == "ILIKE"));
        assert!(filter.iter().any(|c| c.label == "COUNT"));
        assert!(!filter.iter().any(|c| c.label == "DELETE FROM"));
    }
}
