//! Query plans from real servers. The Postgres ones need the databases in
//! `dev/docker-compose.yml` and only run when `DATAFORGE_TEST_DB=1` is set;
//! the SQLite ones always run.

use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use dataforge_driver::{DriverError, ExplainMode, PlanWarning, QueryEvent, Session};
use tokio::sync::mpsc;

fn enabled() -> bool {
    std::env::var_os("DATAFORGE_TEST_DB").is_some()
}

async fn postgres() -> Session {
    let mut config = ConnectionConfig::new(DbKind::Postgres);
    config.host = "127.0.0.1".into();
    config.port = 5432;
    config.username = "dataforge".into();
    config.ssl_mode = SslMode::Prefer;
    Session::connect(&config, Some("dataforge"))
        .await
        .expect("connect")
}

#[tokio::test]
async fn postgres_estimates_without_running() {
    if !enabled() {
        return;
    }
    let session = postgres().await;
    let conn = session.open_query(Some("app_db"), false).await.unwrap();
    let plan = conn
        .explain(
            "SELECT u.name, count(*) FROM users u JOIN orders o ON o.user_id = u.id \
             GROUP BY u.name",
            ExplainMode::Estimate,
        )
        .await
        .unwrap();
    assert!(!plan.analyzed);
    assert_eq!(plan.execution_ms, None);
    assert!(plan.raw.contains("\"Node Type\""));
    let mut relations = Vec::new();
    plan.walk(&mut |_, node| {
        assert_eq!(node.actual_ms, None);
        relations.extend(node.relation.clone());
    });
    assert!(relations.contains(&"users u".to_owned()), "{relations:?}");
    assert!(relations.contains(&"orders o".to_owned()), "{relations:?}");
    assert!(plan.total_weight() > 0.);
    assert!(plan.heaviest().is_some());

    // An estimate of a write leaves the table alone.
    conn.explain("DELETE FROM orders", ExplainMode::Estimate)
        .await
        .unwrap();
    let (events, mut rows) = mpsc::unbounded_channel();
    conn.run("SELECT count(*) FROM orders", 10, &events)
        .await
        .unwrap();
    drop(events);
    let mut count = None;
    while let Some(event) = rows.recv().await {
        if let QueryEvent::Rows(batch) = event {
            count = Some(format!("{:?}", batch[0][0]));
        }
    }
    assert!(count.unwrap().contains("200000"));
}

#[tokio::test]
async fn postgres_measures_and_flags() {
    if !enabled() {
        return;
    }
    let session = postgres().await;
    let conn = session.open_query(Some("app_db"), false).await.unwrap();
    // The session's own settings shape the plan.
    let (events, _rows) = mpsc::unbounded_channel();
    conn.run("SET enable_indexscan = off", 10, &events)
        .await
        .unwrap();
    conn.run("SET enable_bitmapscan = off", 10, &events)
        .await
        .unwrap();
    let plan = conn
        .explain(
            "SELECT * FROM orders WHERE user_id = 42",
            ExplainMode::Analyze,
        )
        .await
        .unwrap();
    assert!(plan.analyzed);
    assert!(plan.execution_ms.is_some());
    assert!(plan.planning_ms.is_some());
    let mut scans = Vec::new();
    plan.walk(&mut |_, node| {
        assert!(node.actual_ms.is_some(), "{node:?}");
        if node.operation.contains("Seq Scan") {
            scans.push(node.clone());
        }
    });
    let scan = scans.first().expect("a sequential scan");
    assert!(scan.warnings.contains(&PlanWarning::FullScan), "{scan:?}");
    assert!(scan.details.iter().any(|(k, _)| k == "Filter"));

    let failed = conn
        .explain("SELECT * FROM nowhere", ExplainMode::Estimate)
        .await;
    assert!(matches!(failed, Err(DriverError::Postgres(_))));
    // The failure left the connection usable.
    conn.explain("SELECT 1", ExplainMode::Estimate)
        .await
        .unwrap();
}

#[tokio::test]
async fn sqlite_plans() {
    let path = std::env::temp_dir().join(format!("dataforge-plan-{}.db", std::process::id()));
    std::fs::write(&path, b"").unwrap();
    let mut config = ConnectionConfig::new(DbKind::Sqlite);
    config.host = path.to_string_lossy().into_owned();
    let session = Session::connect(&config, None).await.unwrap();
    let conn = session.open_query(None, false).await.unwrap();
    let (events, _rows) = mpsc::unbounded_channel();
    for sql in [
        "CREATE TABLE t (a INTEGER, b INTEGER)",
        "CREATE INDEX t_b ON t (b)",
    ] {
        conn.run(sql, 10, &events).await.unwrap();
    }

    let plan = conn
        .explain(
            "SELECT * FROM t AS x WHERE b = 1 UNION ALL SELECT * FROM t ORDER BY 1",
            ExplainMode::Estimate,
        )
        .await
        .unwrap();
    let mut seen = Vec::new();
    plan.walk(&mut |_, node| {
        seen.push((
            node.operation.clone(),
            node.relation.clone(),
            node.warnings.clone(),
        ))
    });
    assert!(
        seen.iter().any(|(op, rel, warnings)| op == "SEARCH"
            && rel.as_deref() == Some("x")
            && warnings.is_empty()),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|(op, rel, warnings)| op == "SCAN"
            && rel.as_deref() == Some("t")
            && warnings == &[PlanWarning::FullScan]),
        "{seen:?}"
    );
    assert!(plan.raw.starts_with("QUERY PLAN\n"));

    let analyzed = conn.explain("SELECT 1", ExplainMode::Analyze).await;
    assert!(matches!(analyzed, Err(DriverError::Sqlite(_))));
    drop(conn);
    session.close().await;
    let _ = std::fs::remove_file(path);
}

async fn mysql_family(kind: DbKind, port: u16) -> Session {
    let mut config = ConnectionConfig::new(kind);
    config.host = "127.0.0.1".into();
    config.port = port;
    config.username = "dataforge".into();
    config.database = Some("shop".into());
    config.ssl_mode = SslMode::Prefer;
    Session::connect(&config, Some("dataforge"))
        .await
        .expect("connect")
}

/// A session-only table of 20,000 rows on `conn`: large enough to flag a
/// full scan, gone when the connection closes.
async fn big_table(conn: &dataforge_driver::QueryConnection) {
    let (events, _rows) = mpsc::unbounded_channel();
    for sql in [
        "SET SESSION cte_max_recursion_depth = 30000",
        "SET SESSION max_recursive_iterations = 30000",
        "CREATE TEMPORARY TABLE big (n INT PRIMARY KEY, v INT) \
         SELECT n, n % 97 AS v FROM (WITH RECURSIVE s (n) AS \
         (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 20000) SELECT n FROM s) AS t",
    ] {
        // Each server knows only its own recursion limit.
        let _ = conn.run(sql, 10, &events).await;
    }
}

const BIG_QUERY: &str = "SELECT v, count(*) FROM big WHERE n % 7 = 0 GROUP BY v ORDER BY 2 DESC";

fn flat(plan: &dataforge_driver::Plan) -> Vec<dataforge_driver::PlanNode> {
    let mut nodes = Vec::new();
    plan.walk(&mut |_, node| nodes.push(node.clone()));
    nodes
}

#[tokio::test]
async fn mysql_trees_estimate_and_measure() {
    if !enabled() {
        return;
    }
    let session = mysql_family(DbKind::MySql, 3306).await;
    assert!(matches!(
        session.plan_dialect(),
        dataforge_driver::plan::Dialect::MySqlTree { analyze: true, .. }
    ));
    let conn = session.open_query(Some("shop"), false).await.unwrap();
    big_table(&conn).await;

    let estimate = conn
        .explain(BIG_QUERY, ExplainMode::Estimate)
        .await
        .unwrap();
    assert!(!estimate.analyzed);
    assert!(estimate.raw.starts_with("-> "), "{}", estimate.raw);
    let nodes = flat(&estimate);
    let scan = nodes
        .iter()
        .find(|n| n.operation == "Table scan" && n.relation.as_deref() == Some("big"))
        .unwrap_or_else(|| panic!("{}", estimate.raw));
    assert!(
        scan.est_rows.is_some() && scan.est_cost.is_some(),
        "{scan:?}"
    );
    assert!(scan.warnings.contains(&PlanWarning::FullScan), "{scan:?}");
    assert!(
        nodes
            .iter()
            .any(|n| n.warnings.contains(&PlanWarning::Filesort))
    );
    assert!(nodes.iter().all(|n| n.actual_ms.is_none()));

    // A session that prefers JSON still gets a tree.
    let (events, _rows) = mpsc::unbounded_channel();
    conn.run("SET SESSION explain_format = JSON", 10, &events)
        .await
        .unwrap();
    let measured = conn.explain(BIG_QUERY, ExplainMode::Analyze).await.unwrap();
    assert!(measured.analyzed);
    assert!(measured.execution_ms.is_some_and(|ms| ms > 0.));
    let scan = flat(&measured)
        .into_iter()
        .find(|n| n.operation == "Table scan" && n.relation.as_deref() == Some("big"))
        .unwrap();
    assert_eq!(scan.actual_rows, Some(20000.));
    assert_eq!(scan.loops, Some(1));
    assert!(measured.total_weight() > 0.);

    let failed = conn
        .explain("SELECT * FROM nowhere", ExplainMode::Estimate)
        .await;
    assert!(matches!(failed, Err(DriverError::MySql(_))));
    conn.explain("SELECT 1", ExplainMode::Estimate)
        .await
        .unwrap();
}

#[tokio::test]
async fn mariadb_json_estimate_and_measure() {
    if !enabled() {
        return;
    }
    // Saved as MySQL, recognised by its version.
    let session = mysql_family(DbKind::MySql, 3307).await;
    assert_eq!(
        session.plan_dialect(),
        dataforge_driver::plan::Dialect::MariaDb
    );
    let conn = session.open_query(Some("shop"), false).await.unwrap();
    big_table(&conn).await;

    let estimate = conn
        .explain(BIG_QUERY, ExplainMode::Estimate)
        .await
        .unwrap();
    assert!(!estimate.analyzed);
    assert!(estimate.raw.contains("query_block"));
    let nodes = flat(&estimate);
    let scan = nodes
        .iter()
        .find(|n| n.relation.as_deref() == Some("big"))
        .unwrap_or_else(|| panic!("{}", estimate.raw));
    assert_eq!(scan.operation, "Table scan");
    assert!(scan.warnings.contains(&PlanWarning::FullScan), "{scan:?}");
    assert!(
        nodes
            .iter()
            .any(|n| n.warnings.contains(&PlanWarning::Filesort))
    );

    let measured = conn
        .explain(
            "SELECT p.name, i.quantity FROM products p JOIN order_items i ON i.product_id = p.id \
             WHERE p.id IN (SELECT product_id FROM order_items WHERE quantity > 1)",
            ExplainMode::Analyze,
        )
        .await
        .unwrap();
    assert!(measured.analyzed);
    assert!(measured.execution_ms.is_some());
    assert!(measured.planning_ms.is_some());
    let tables: Vec<_> = flat(&measured)
        .into_iter()
        .filter(|n| n.relation.is_some())
        .collect();
    assert!(tables.len() >= 2, "{}", measured.raw);
    assert!(tables.iter().all(|t| t.loops.is_some()), "{tables:?}");
}
