//! Connection tests against the databases in `dev/docker-compose.yml`.
//!
//! They need the containers running, so they only run when
//! `DATAFORGE_TEST_DB=1` is set:
//!
//! ```sh
//! docker compose -f dev/docker-compose.yml up -d
//! DATAFORGE_TEST_DB=1 cargo test -p dataforge-driver --test connect
//! ```

use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use dataforge_driver::{DriverError, test_connection};

fn enabled() -> bool {
    std::env::var_os("DATAFORGE_TEST_DB").is_some()
}

fn config(kind: DbKind, port: u16, ssl_mode: SslMode) -> ConnectionConfig {
    let mut config = ConnectionConfig::new(kind);
    config.host = "127.0.0.1".into();
    config.port = port;
    config.username = "dataforge".into();
    config.ssl_mode = ssl_mode;
    config
}

#[tokio::test]
async fn postgres_connects_and_prefer_falls_back_when_server_has_no_tls() {
    if !enabled() {
        return;
    }
    // The compose Postgres has TLS off, so Prefer must fall back to plain.
    for ssl in [SslMode::Disable, SslMode::Prefer] {
        let info = test_connection(&config(DbKind::Postgres, 5432, ssl), Some("dataforge"))
            .await
            .unwrap_or_else(|err| panic!("{ssl:?}: {err}"));
        assert!(info.version.starts_with("17"), "{ssl:?}: {}", info.version);
    }
}

#[tokio::test]
async fn postgres_require_refuses_a_server_without_tls() {
    if !enabled() {
        return;
    }
    let err = test_connection(
        &config(DbKind::Postgres, 5432, SslMode::Require),
        Some("dataforge"),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("TLS"), "{err}");
}

#[tokio::test]
async fn postgres_reports_a_wrong_password() {
    if !enabled() {
        return;
    }
    let err = test_connection(
        &config(DbKind::Postgres, 5432, SslMode::Prefer),
        Some("nope"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, DriverError::Postgres(_)), "{err}");
    assert!(err.to_string().contains("password"), "{err}");
}

#[tokio::test]
async fn mysql_connects_with_and_without_tls() {
    if !enabled() {
        return;
    }
    for ssl in [SslMode::Disable, SslMode::Prefer, SslMode::Require] {
        let info = test_connection(&config(DbKind::MySql, 3306, ssl), Some("dataforge"))
            .await
            .unwrap_or_else(|err| panic!("{ssl:?}: {err}"));
        assert!(info.version.starts_with("8.4"), "{ssl:?}: {}", info.version);
    }
}

#[tokio::test]
async fn mysql_verify_full_refuses_its_self_signed_certificate() {
    if !enabled() {
        return;
    }
    // MySQL generates its own CA at first start; nothing trusts it.
    let err = test_connection(
        &config(DbKind::MySql, 3306, SslMode::VerifyFull),
        Some("dataforge"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, DriverError::MySql(_)), "{err}");
}

#[tokio::test]
async fn mariadb_connects_with_prefer() {
    if !enabled() {
        return;
    }
    let info = test_connection(
        &config(DbKind::MariaDb, 3307, SslMode::Prefer),
        Some("dataforge"),
    )
    .await
    .unwrap();
    assert!(info.version.contains("MariaDB"), "{}", info.version);
}

#[tokio::test]
async fn unreachable_host_fails_instead_of_hanging() {
    if !enabled() {
        return;
    }
    // Nothing listens on port 1.
    let err = test_connection(&config(DbKind::Postgres, 1, SslMode::Disable), Some("x"))
        .await
        .unwrap_err();
    assert!(matches!(err, DriverError::Postgres(_)), "{err}");
}
