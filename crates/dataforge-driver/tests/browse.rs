//! Browsing tests against the databases in `dev/docker-compose.yml`. Like
//! `connect.rs`, they only run when `DATAFORGE_TEST_DB=1` is set.

use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use dataforge_driver::{Session, TableInfo, TableKind, is_system_namespace};

fn enabled() -> bool {
    std::env::var_os("DATAFORGE_TEST_DB").is_some()
}

async fn session(kind: DbKind, port: u16) -> Session {
    let mut config = ConnectionConfig::new(kind);
    config.host = "127.0.0.1".into();
    config.port = port;
    config.username = "dataforge".into();
    config.ssl_mode = SslMode::Prefer;
    Session::connect(&config, Some("dataforge"))
        .await
        .expect("connect")
}

fn table(name: &str) -> TableInfo {
    TableInfo {
        name: name.into(),
        kind: TableKind::Table,
    }
}

fn view(name: &str) -> TableInfo {
    TableInfo {
        name: name.into(),
        kind: TableKind::View,
    }
}

#[tokio::test]
async fn postgres_lists_databases_schemas_and_tables() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    assert!(session.server_version().starts_with("17"));
    session.ping().await.unwrap();

    let databases = session.list_databases().await.unwrap();
    assert!(databases.contains(&"app_db".to_owned()), "{databases:?}");
    assert!(!databases.iter().any(|db| db.starts_with("template")));

    // A database other than the one the session started on.
    let schemas = session.list_schemas("app_db").await.unwrap();
    assert_eq!(
        schemas,
        ["analytics", "public", "information_schema", "pg_catalog"]
    );

    let tables = session.list_tables("app_db", Some("public")).await.unwrap();
    assert_eq!(
        tables,
        [table("orders"), view("paid_orders"), table("users")]
    );
    let tables = session
        .list_tables("app_db", Some("analytics"))
        .await
        .unwrap();
    assert_eq!(tables, [table("daily_signups"), view("signups_by_month")]);
    session.close().await;
}

#[tokio::test]
async fn postgres_reports_a_missing_database() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let err = session.list_schemas("no_such_db").await.unwrap_err();
    assert!(err.to_string().contains("no_such_db"), "{err}");
}

#[tokio::test]
async fn mysql_lists_databases_and_tables() {
    if !enabled() {
        return;
    }
    lists_databases_and_tables(DbKind::MySql, 3306).await;
}

#[tokio::test]
async fn mariadb_lists_databases_and_tables() {
    if !enabled() {
        return;
    }
    lists_databases_and_tables(DbKind::MariaDb, 3307).await;
}

async fn lists_databases_and_tables(kind: DbKind, port: u16) {
    let session = session(kind, port).await;
    session.ping().await.unwrap();

    let databases = session.list_databases().await.unwrap();
    assert_eq!(
        databases.first().map(String::as_str),
        Some("shop"),
        "{port}"
    );
    // The user can see `information_schema` at least; it sorts after `shop`.
    let system = |db: &String| is_system_namespace(DbKind::MySql, db);
    assert!(databases.iter().any(system), "{port}: {databases:?}");
    assert!(
        databases.iter().skip_while(|db| !system(db)).all(system),
        "{port}: {databases:?}"
    );
    assert!(session.list_schemas("shop").await.unwrap().is_empty());

    let tables = session.list_tables("shop", None).await.unwrap();
    assert_eq!(
        tables,
        [
            view("active_products"),
            table("order_items"),
            table("products")
        ],
        "{port}"
    );
    session.close().await;
}
