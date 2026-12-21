//! SQLite, against database files made for each test. Unlike the other
//! suites these need no server, so they always run.

use std::path::PathBuf;
use std::time::Duration;

use dataforge_core::{ConnectionConfig, DbKind};
use dataforge_driver::{
    Cell, DriverError, FetchOptions, Outcome, QueryConnection, QueryEvent, ResultColumn, Session,
    SortOrder, TableKind, TableRef, order_by,
};
use tokio::sync::mpsc;

/// A database file that is removed when the test ends.
struct TempDb(PathBuf);

impl TempDb {
    /// An empty file, which SQLite reads as an empty database.
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("dataforge-test-{}-{name}.db", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        Self(path)
    }

    fn config(&self) -> ConnectionConfig {
        let mut config = ConnectionConfig::new(DbKind::Sqlite);
        config.host = self.0.to_string_lossy().into_owned();
        config
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(path);
        }
    }
}

const SCHEMA: &str = "
CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    email TEXT UNIQUE,
    score REAL DEFAULT 0,
    avatar BLOB
);
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    user_id INTEGER REFERENCES users ON DELETE CASCADE,
    total NUMERIC NOT NULL
);
CREATE INDEX orders_user ON orders (user_id);
CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 10;
INSERT INTO users (email, score, avatar) VALUES
    ('a@example.com', 2, x'cafe'),
    ('b@example.com', 0.5, NULL),
    (NULL, 7, NULL);
INSERT INTO orders (user_id, total) VALUES (1, 5), (1, 20), (2, 30);
";

/// A file holding [`SCHEMA`], and a session on it.
async fn shop(name: &str) -> (TempDb, Session) {
    let db = TempDb::new(name);
    let session = Session::connect(&db.config(), None).await.expect("connect");
    let conn = session.open_query(None, false).await.unwrap();
    for statement in dataforge_driver::sql::split(SCHEMA, DbKind::Sqlite) {
        run(&conn, &SCHEMA[statement], 100).await.result.unwrap();
    }
    (db, session)
}

fn main_table(name: &str) -> TableRef {
    TableRef {
        database: "main".into(),
        schema: None,
        name: name.into(),
    }
}

struct Run {
    columns: Vec<ResultColumn>,
    rows: Vec<Box<[Cell]>>,
    source: Option<TableRef>,
    result: Result<Outcome, DriverError>,
}

async fn run(conn: &QueryConnection, sql: &str, limit: usize) -> Run {
    let (events, mut received) = mpsc::unbounded_channel();
    let result = conn.run(sql, limit, &events).await;
    drop(events);
    let mut out = Run {
        columns: Vec::new(),
        rows: Vec::new(),
        source: None,
        result,
    };
    while let Some(event) = received.recv().await {
        match event {
            QueryEvent::Columns(columns) => out.columns = columns,
            QueryEvent::Rows(rows) => out.rows.extend(rows),
            QueryEvent::Source(table) => out.source = Some(table),
        }
    }
    out
}

fn text(cell: &Cell) -> &str {
    match cell {
        Cell::Text(text) => text,
        other => panic!("expected text, got {other:?}"),
    }
}

#[tokio::test]
async fn a_missing_or_foreign_file_does_not_connect() {
    let mut config = ConnectionConfig::new(DbKind::Sqlite);
    config.host = "/nonexistent/dataforge.db".into();
    let err = Session::connect(&config, None).await.err().unwrap();
    assert!(err.to_string().contains("Database file not found"), "{err}");
    assert!(!std::path::Path::new("/nonexistent/dataforge.db").exists());

    let db = TempDb::new("not-a-db");
    std::fs::write(&db.0, "just some text, long enough to have a header").unwrap();
    let err = Session::connect(&db.config(), None).await.err().unwrap();
    assert!(err.to_string().contains("not a database"), "{err}");
}

#[tokio::test]
async fn sqlite_lists_tables_and_pages_rows() {
    let (_db, session) = shop("pages").await;
    assert!(session.server_version().starts_with('3'));
    assert_eq!(session.list_databases().await.unwrap(), ["main"]);
    assert!(session.list_schemas("main").await.unwrap().is_empty());
    let tables = session.list_tables("main", None).await.unwrap();
    let listed: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
    // `sqlite_sequence`, made for AUTOINCREMENT, is SQLite's own.
    assert_eq!(
        listed,
        [
            ("big_orders", TableKind::View),
            ("orders", TableKind::Table),
            ("users", TableKind::Table),
        ]
    );

    let users = main_table("users");
    let page = session
        .fetch_table(
            &users,
            &FetchOptions {
                limit: 2,
                offset: 0,
                order_by: Some(order_by(DbKind::Sqlite, "score", SortOrder::Descending)),
                filter: Some("score > 1 -- keep the big ones".into()),
            },
        )
        .await
        .unwrap();
    let names: Vec<_> = page.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "email", "score", "avatar"]);
    assert!(page.columns[0].numeric && page.columns[2].numeric);
    assert!(!page.columns[1].numeric);
    assert_eq!(page.columns[2].type_name, "REAL");
    assert_eq!(page.rows.len(), 2);
    assert_eq!(text(&page.rows[0][2]), "7.0");
    assert_eq!(page.rows[0][1], Cell::Null);
    assert_eq!(text(&page.rows[1][2]), "2.0");
    assert_eq!(page.rows[1][3], Cell::Bytes(vec![0xca, 0xfe].into()));
    assert_eq!(
        session.count_rows(&users, Some("score > 1")).await.unwrap(),
        2
    );
    assert_eq!(session.count_rows(&users, None).await.unwrap(), 3);

    let view = session
        .fetch_table(&main_table("big_orders"), &FetchOptions::default())
        .await
        .unwrap();
    assert_eq!(view.rows.len(), 2);
}

#[tokio::test]
async fn a_sqlite_filter_cannot_smuggle_in_a_statement_or_write() {
    let (_db, session) = shop("smuggle").await;
    let users = main_table("users");
    for filter in [
        "1); DELETE FROM users; --",
        "1) UNION SELECT 1); DELETE FROM users --",
    ] {
        let options = FetchOptions {
            filter: Some(filter.into()),
            ..FetchOptions::default()
        };
        assert!(session.fetch_table(&users, &options).await.is_err());
        assert!(session.count_rows(&users, Some(filter)).await.is_err());
    }
    let options = FetchOptions {
        order_by: Some("id; DELETE FROM users".into()),
        ..FetchOptions::default()
    };
    assert!(session.fetch_table(&users, &options).await.is_err());
    // Closing the filter's parentheses early still makes one statement.
    let unbalanced = FetchOptions {
        filter: Some("id IN (SELECT 1)) OR (1".into()),
        ..FetchOptions::default()
    };
    assert_eq!(
        session
            .fetch_table(&users, &unbalanced)
            .await
            .unwrap()
            .rows
            .len(),
        3
    );
    assert_eq!(session.count_rows(&users, None).await.unwrap(), 3);
}

#[tokio::test]
async fn sqlite_describes_a_table() {
    let (_db, session) = shop("structure").await;
    let users = session.table_structure(&main_table("users")).await.unwrap();
    assert_eq!(users.kind, TableKind::Table);
    let id = &users.columns[0];
    assert!(id.primary_key && !id.nullable);
    assert_eq!(id.extra.as_deref(), Some("AUTOINCREMENT"));
    assert_eq!(users.columns[2].default.as_deref(), Some("0"));
    let indexes: Vec<_> = users
        .indexes
        .iter()
        .map(|i| (i.name.as_str(), i.columns.clone(), i.unique, i.primary))
        .collect();
    assert_eq!(
        indexes,
        [
            ("PRIMARY", vec!["id".to_owned()], true, true),
            (
                "sqlite_autoindex_users_1",
                vec!["email".to_owned()],
                true,
                false
            ),
        ]
    );

    let orders = session
        .table_structure(&main_table("orders"))
        .await
        .unwrap();
    assert_eq!(orders.foreign_keys.len(), 1);
    let fk = &orders.foreign_keys[0];
    assert_eq!(fk.columns, ["user_id"]);
    assert_eq!(fk.referenced_table, "users");
    assert_eq!(fk.referenced_columns, ["id"]);
    assert_eq!(fk.on_delete.as_deref(), Some("CASCADE"));
    assert_eq!(fk.on_update, None);
    assert!(!orders.columns[2].nullable);

    let view = session
        .table_structure(&main_table("big_orders"))
        .await
        .unwrap();
    assert_eq!(view.kind, TableKind::View);

    let ddl = session.table_ddl(&main_table("orders")).await.unwrap();
    assert!(ddl.starts_with("CREATE TABLE orders"), "{ddl}");
    assert!(ddl.contains("CREATE INDEX orders_user"), "{ddl}");
    assert!(ddl.ends_with(';'));

    let missing = session.table_structure(&main_table("nope")).await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn sqlite_query_tabs_stream_write_and_cancel() {
    let (_db, session) = shop("query").await;
    let conn = session.open_query(Some("main"), false).await.unwrap();

    let all = run(
        &conn,
        "SELECT id, email, 1 + 1 AS two FROM users ORDER BY id",
        2,
    )
    .await;
    let outcome = all.result.unwrap();
    assert_eq!((outcome.rows, outcome.truncated), (2, true));
    assert_eq!(all.rows.len(), 2);
    assert_eq!(all.columns[2].type_name, "integer");
    assert!(all.columns[2].numeric);
    // A computed column comes from no table, so it does not count.
    assert_eq!(all.source, Some(main_table("users")));

    let joined = run(
        &conn,
        "SELECT u.email, o.total FROM users u JOIN orders o ON o.user_id = u.id",
        100,
    )
    .await;
    assert_eq!(joined.source, None);

    let update = run(
        &conn,
        "UPDATE users SET score = score + 1 WHERE id < 3",
        100,
    )
    .await;
    assert_eq!(update.result.unwrap().affected, Some(2));
    let create = run(&conn, "CREATE TABLE scratch (x)", 100).await;
    assert_eq!(create.result.unwrap().affected, Some(0));

    // Foreign keys are checked in query tabs.
    let orphan = run(
        &conn,
        "INSERT INTO orders (user_id, total) VALUES (99, 1)",
        100,
    )
    .await;
    let err = orphan.result.unwrap_err().to_string();
    assert!(err.contains("FOREIGN KEY"), "{err}");

    let two = run(&conn, "SELECT 1; SELECT 2", 100).await;
    assert!(two.result.is_err());

    let canceller = conn.canceller();
    let stop = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        canceller.cancel().await
    });
    let endless = run(
        &conn,
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
         SELECT count(*) FROM n",
        100,
    )
    .await;
    stop.await.unwrap().unwrap();
    assert!(matches!(endless.result, Err(DriverError::Cancelled)));
    // The connection still works afterwards, and an idle cancel is harmless.
    conn.canceller().cancel().await.unwrap();
    let after = run(&conn, "SELECT count(*) FROM users", 100).await;
    assert_eq!(text(&after.rows[0][0]), "3");
}

#[tokio::test]
async fn a_sqlite_statement_past_its_time_limit_is_stopped() {
    let (_db, session) = shop("time-limit").await;
    let conn = session.open_query(None, false).await.unwrap();
    let limit = Duration::from_millis(200);
    let (events, _received) = mpsc::unbounded_channel();
    let endless = conn
        .within(
            Some(limit),
            conn.run(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
                 SELECT count(*) FROM n",
                100,
                &events,
            ),
        )
        .await;
    assert!(
        matches!(endless, Err(DriverError::QueryTimeout(d)) if d == limit),
        "{endless:?}"
    );
    // Stopped on the server, so the connection takes the next statement.
    let quick = run(&conn, "SELECT count(*) FROM users", 100).await;
    assert_eq!(text(&quick.rows[0][0]), "3");
}

#[tokio::test]
async fn a_read_only_sqlite_tab_cannot_write() {
    let (_db, session) = shop("read-only").await;
    let conn = session.open_query(None, true).await.unwrap();
    let delete = run(&conn, "DELETE FROM users", 100).await;
    let err = delete.result.unwrap_err().to_string();
    assert!(err.contains("readonly"), "{err}");
    let count = run(&conn, "SELECT count(*) FROM users", 100).await;
    assert_eq!(text(&count.rows[0][0]), "3");
}

#[tokio::test]
async fn edits_apply_together_or_not_at_all() {
    use dataforge_driver::{Change, Field, edit};

    let (_db, session) = shop("edits").await;
    let users = main_table("users");
    let id = |n: &str| vec![Field::new("id", Cell::Text(n.into()), true)];
    let email = |value: &str| Field::new("email", Cell::Text(value.into()), false);
    let changes = [
        Change::Update {
            key: id("1"),
            values: vec![
                email("it's@example.com"),
                Field::new("score", Cell::Null, true),
            ],
        },
        Change::Insert {
            values: vec![email(r"back\slash@example.com")],
        },
        Change::Delete { key: id("3") },
    ];
    let statements = edit::statements(DbKind::Sqlite, &users, &changes);
    session.apply("main", &statements, None).await.unwrap();
    let rows = session
        .fetch_table(&users, &FetchOptions::default())
        .await
        .unwrap()
        .rows;
    let emails: Vec<_> = rows.iter().map(|row| row[1].clone()).collect();
    assert_eq!(
        emails,
        [
            Cell::Text("it's@example.com".into()),
            Cell::Text("b@example.com".into()),
            Cell::Text(r"back\slash@example.com".into()),
        ]
    );
    assert_eq!(rows[0][2], Cell::Null);
    // The new row took the column's default.
    assert_eq!(rows[2][2], Cell::Text("0.0".into()));

    // A row that is gone fails the batch, and the change before it is
    // rolled back with it.
    let changes = [
        Change::Update {
            key: id("2"),
            values: vec![email("changed@example.com")],
        },
        Change::Delete { key: id("3") },
    ];
    let statements = edit::statements(DbKind::Sqlite, &users, &changes);
    let err = session.apply("main", &statements, None).await.unwrap_err();
    assert_eq!(err.statement, Some(1));
    assert!(matches!(err.error, DriverError::RowsChanged(0)));
    // A server error names its statement too: emails are unique.
    let bad = [Change::Insert {
        values: vec![email("b@example.com")],
    }];
    let err = session
        .apply(
            "main",
            &edit::statements(DbKind::Sqlite, &users, &bad),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.statement, Some(0));
    let rows = session
        .fetch_table(&users, &FetchOptions::default())
        .await
        .unwrap()
        .rows;
    assert_eq!(rows[1][1], Cell::Text("b@example.com".into()));
    assert_eq!(rows.len(), 3);

    let mut config = _db.config();
    config.read_only = true;
    let read_only = Session::connect(&config, None).await.unwrap();
    let err = read_only
        .apply("main", &statements, None)
        .await
        .unwrap_err();
    assert!(matches!(err.error, DriverError::ReadOnly));
}
