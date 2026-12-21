//! Query tabs' connections against the databases in `dev/docker-compose.yml`.
//! Like `connect.rs`, they only run when `DATAFORGE_TEST_DB=1` is set.

use std::time::{Duration, Instant};

use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use dataforge_driver::{
    Cell, DriverError, Outcome, QueryConnection, QueryEvent, ResultColumn, Session, TableRef, sql,
};
use tokio::sync::mpsc;

fn enabled() -> bool {
    std::env::var_os("DATAFORGE_TEST_DB").is_some()
}

async fn session(kind: DbKind, port: u16) -> Session {
    let mut config = ConnectionConfig::new(kind);
    config.host = "127.0.0.1".into();
    config.port = port;
    config.username = "dataforge".into();
    config.ssl_mode = SslMode::Prefer;
    if kind.is_mysql_family() {
        config.database = Some("shop".into());
    }
    Session::connect(&config, Some("dataforge"))
        .await
        .expect("connect")
}

/// Everything one statement produced.
struct Run {
    columns: Vec<ResultColumn>,
    rows: Vec<Box<[Cell]>>,
    batches: usize,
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
        batches: 0,
        source: None,
        result,
    };
    while let Some(event) = received.recv().await {
        match event {
            QueryEvent::Columns(columns) => out.columns = columns,
            QueryEvent::Rows(rows) => {
                out.batches += 1;
                out.rows.extend(rows);
            }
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
async fn postgres_streams_rows_and_stops_at_the_limit() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let conn = session.open_query(Some("app_db"), false).await.unwrap();

    let all = run(&conn, "SELECT id, email FROM users ORDER BY id", 2_000).await;
    let outcome = all.result.unwrap();
    assert_eq!(outcome.rows, 2_000);
    assert!(outcome.truncated);
    assert_eq!(all.rows.len(), 2_000);
    assert!(all.batches >= 4, "rows arrive in batches");
    assert_eq!(all.columns[0].name, "id");
    assert!(all.columns[0].numeric);
    assert_eq!(text(&all.rows[1999][0]), "2000");

    // The cut-off statement left the connection ready for the next.
    let next = run(&conn, "SELECT count(*) FROM users", 10).await;
    assert_eq!(text(&next.rows[0][0]), "50001");
    assert!(!next.result.unwrap().truncated);

    let ddl = run(&conn, "CREATE TEMP TABLE scratch (a int)", 10).await;
    assert_eq!(ddl.result.unwrap().affected, Some(0));
    let insert = run(&conn, "INSERT INTO scratch VALUES (1), (2), (3)", 10).await;
    assert_eq!(insert.result.unwrap().affected, Some(3));
    assert!(insert.columns.is_empty());
    let returning = run(&conn, "DELETE FROM scratch WHERE a > 1 RETURNING a", 10).await;
    assert_eq!(returning.rows.len(), 2);
    assert_eq!(returning.result.unwrap().affected, None);
}

#[tokio::test]
async fn postgres_reports_the_table_a_result_comes_from() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let conn = session.open_query(Some("app_db"), false).await.unwrap();
    let source = async |sql: &str| run(&conn, sql, 5).await.source;
    let table = |schema: &str, name: &str| TableRef {
        database: "app_db".into(),
        schema: Some(schema.into()),
        name: name.into(),
    };

    assert_eq!(
        source("SELECT id, email FROM users").await,
        Some(table("public", "users"))
    );
    assert_eq!(
        source("SELECT upper(email), id FROM users WHERE id < 3").await,
        Some(table("public", "users")),
        "computed columns do not count"
    );
    assert_eq!(
        source("SELECT * FROM analytics.daily_signups").await,
        Some(table("analytics", "daily_signups"))
    );
    assert_eq!(source("SELECT count(*) FROM users").await, None);
    assert_eq!(
        source("SELECT u.id, o.id FROM users u, orders o LIMIT 1").await,
        None
    );
    run(&conn, "CREATE TEMP TABLE mine (a int)", 1).await;
    assert_eq!(
        source("SELECT a FROM mine").await,
        None,
        "only this session sees it"
    );
}

#[tokio::test]
async fn postgres_errors_point_into_the_statement() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let conn = session.open_query(Some("app_db"), false).await.unwrap();
    let failed = run(&conn, "SELECT id,\n  nope FROM users", 10).await;
    let message = failed.result.unwrap_err().to_string();
    assert!(message.contains("nope"), "{message}");
    assert!(message.contains("line 2, column 3"), "{message}");
}

#[tokio::test]
async fn postgres_tabs_keep_their_own_session_state() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let first = session.open_query(Some("app_db"), false).await.unwrap();
    let second = session.open_query(Some("app_db"), false).await.unwrap();
    run(&first, "SET search_path TO analytics", 1)
        .await
        .result
        .unwrap();
    let shown = |r: Run| text(&r.rows[0][0]).to_owned();
    assert_eq!(shown(run(&first, "SHOW search_path", 1).await), "analytics");
    assert_ne!(
        shown(run(&second, "SHOW search_path", 1).await),
        "analytics"
    );
}

#[tokio::test]
async fn postgres_cancel_stops_a_running_statement() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let conn = session.open_query(None, false).await.unwrap();
    let canceller = conn.canceller();
    let started = Instant::now();
    let stop = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        canceller.cancel().await
    });
    let slept = run(&conn, "SELECT pg_sleep(10)", 1).await;
    assert!(matches!(slept.result, Err(DriverError::Cancelled)));
    assert!(started.elapsed() < Duration::from_secs(5));
    stop.await.unwrap().unwrap();
    assert!(run(&conn, "SELECT 1", 1).await.result.is_ok());
}

#[tokio::test]
async fn postgres_read_only_connections_refuse_writes() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let conn = session.open_query(Some("app_db"), true).await.unwrap();
    let insert = run(&conn, "CREATE TABLE should_not_exist (a int)", 1).await;
    let message = insert.result.unwrap_err().to_string();
    assert!(message.contains("read-only"), "{message}");
    assert!(run(&conn, "SELECT 1", 1).await.result.is_ok());
}

async fn mysql_round_trip(kind: DbKind, port: u16) {
    let session = session(kind, port).await;
    let conn = session.open_query(Some("shop"), false).await.unwrap();

    let products = run(
        &conn,
        "SELECT id, name, price, thumbnail FROM products ORDER BY id",
        10,
    )
    .await;
    let outcome = products.result.unwrap();
    assert_eq!((outcome.rows, outcome.truncated), (3, false));
    assert_eq!(text(&products.rows[0][1]), "咖啡豆");
    assert_eq!(text(&products.rows[0][2]), "450.00");
    assert!(products.columns[2].numeric);
    assert_eq!(products.rows[0][3], Cell::Null);
    assert_eq!(
        products.source,
        Some(TableRef {
            database: "shop".into(),
            schema: None,
            name: "products".into(),
        })
    );
    let source = async |sql: &str| run(&conn, sql, 5).await.source;
    assert_eq!(source("SELECT count(*) FROM products").await, None);
    assert_eq!(
        source("SELECT p.id, i.id FROM products p, order_items i").await,
        None
    );

    // A script with `DELIMITER`, split as a query tab splits it.
    let script = "DROP PROCEDURE IF EXISTS df_two;\n\
                  DELIMITER //\n\
                  CREATE PROCEDURE df_two()\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND //\n\
                  DELIMITER ;\n\
                  DROP PROCEDURE df_two;";
    let statements = sql::split(script, kind);
    assert_eq!(statements.len(), 3);
    for range in statements {
        let done = run(&conn, &script[range.clone()], 5).await;
        assert!(done.result.is_ok(), "{}: {:?}", &script[range], done.result);
    }

    let many = run(
        &conn,
        "SELECT a.ID FROM information_schema.COLLATIONS a, information_schema.COLLATIONS b",
        1_000,
    )
    .await;
    let outcome = many.result.unwrap();
    assert_eq!((outcome.rows, outcome.truncated), (1_000, true));
    assert_eq!(many.rows.len(), 1_000);
    assert!(
        run(&conn, "SELECT 1", 1).await.result.is_ok(),
        "usable after the cut"
    );

    run(&conn, "CREATE TEMPORARY TABLE scratch (a int)", 1)
        .await
        .result
        .unwrap();
    let insert = run(&conn, "INSERT INTO scratch VALUES (1), (2)", 1).await;
    assert_eq!(insert.result.unwrap().affected, Some(2));

    let error = run(&conn, "SELECT nope FROM products", 1).await;
    assert!(error.result.unwrap_err().to_string().contains("nope"));

    let canceller = conn.canceller();
    let started = Instant::now();
    let stop = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        canceller.cancel().await
    });
    // SLEEP() returns 1 when killed instead of failing; either way it ends.
    run(&conn, "SELECT SLEEP(10)", 1).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    stop.await.unwrap().unwrap();

    let read_only = session.open_query(Some("shop"), true).await.unwrap();
    let refused = run(
        &read_only,
        "UPDATE products SET price = price WHERE id = 1",
        1,
    )
    .await;
    let message = refused.result.unwrap_err().to_string();
    assert!(message.to_lowercase().contains("read only"), "{message}");
}

#[tokio::test]
async fn mysql_runs_statements() {
    if !enabled() {
        return;
    }
    mysql_round_trip(DbKind::MySql, 3306).await;
}

#[tokio::test]
async fn mariadb_runs_statements() {
    if !enabled() {
        return;
    }
    mysql_round_trip(DbKind::MariaDb, 3307).await;
}

/// Edits on a table of their own: quoting round-trips, an update that sets a
/// value to what it already is still counts its row, and a missing row
/// rolls the batch back.
async fn edits_round_trip(kind: DbKind, port: u16, database: &str, table: TableRef) {
    use dataforge_driver::{Change, FetchOptions, Field, edit};

    let session = session(kind, port).await;
    let conn = session.open_query(Some(database), false).await.unwrap();
    let name = table.qualified(kind);
    run(&conn, &format!("DROP TABLE IF EXISTS {name}"), 10)
        .await
        .result
        .unwrap();
    run(
        &conn,
        &format!(
            "CREATE TABLE {name} (id INT PRIMARY KEY, label VARCHAR(50), \
             qty INT NOT NULL DEFAULT 5)"
        ),
        10,
    )
    .await
    .result
    .unwrap();
    run(
        &conn,
        &format!("INSERT INTO {name} (id, label) VALUES (1, 'one'), (2, 'two')"),
        10,
    )
    .await
    .result
    .unwrap();

    let id = |n: &str| vec![Field::new("id", Cell::Text(n.into()), true)];
    let label = |value: &str| Field::new("label", Cell::Text(value.into()), false);
    let tricky = r"it's a \back\slash";
    let changes = [
        Change::Update {
            key: id("1"),
            values: vec![label(tricky)],
        },
        // Unchanged, but the row is there.
        Change::Update {
            key: id("2"),
            values: vec![label("two")],
        },
        Change::Insert {
            values: vec![Field::new("id", Cell::Text("3".into()), true)],
        },
    ];
    let statements = edit::statements(kind, &table, &changes);
    session.apply(database, &statements, None).await.unwrap();
    let options = FetchOptions {
        order_by: Some("id".into()),
        ..FetchOptions::default()
    };
    let rows = session.fetch_table(&table, &options).await.unwrap().rows;
    assert_eq!(text(&rows[0][1]), tricky);
    assert_eq!(text(&rows[2][2]), "5");

    let changes = [
        Change::Delete { key: id("3") },
        Change::Delete { key: id("99") },
    ];
    let err = session
        .apply(database, &edit::statements(kind, &table, &changes), None)
        .await
        .unwrap_err();
    assert_eq!(err.statement, Some(1));
    assert!(matches!(err.error, DriverError::RowsChanged(0)));
    let rows = session.fetch_table(&table, &options).await.unwrap().rows;
    assert_eq!(rows.len(), 3, "the first delete was rolled back");

    run(&conn, &format!("DROP TABLE {name}"), 10)
        .await
        .result
        .unwrap();
}

#[tokio::test]
async fn postgres_edits_round_trip() {
    if !enabled() {
        return;
    }
    let table = TableRef {
        database: "app_db".into(),
        schema: Some("public".into()),
        name: "dataforge_edit_test".into(),
    };
    edits_round_trip(DbKind::Postgres, 5432, "app_db", table).await;
}

#[tokio::test]
async fn mysql_edits_round_trip() {
    if !enabled() {
        return;
    }
    for (kind, port) in [(DbKind::MySql, 3306), (DbKind::MariaDb, 3307)] {
        let table = TableRef {
            database: "shop".into(),
            schema: None,
            name: "dataforge_edit_test".into(),
        };
        edits_round_trip(kind, port, "shop", table).await;
    }
}
