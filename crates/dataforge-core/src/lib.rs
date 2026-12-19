//! Types shared by every Dataforge crate: database kinds and connection
//! settings. Nothing here talks to a database, touches disk, or draws UI.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The database engine a connection talks to.
///
/// MariaDB speaks the MySQL protocol and SQL dialect, so it shares MySQL's
/// driver; it is its own kind so the user can pick it by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DbKind {
    MySql,
    MariaDb,
    Postgres,
}

impl DbKind {
    pub const ALL: [DbKind; 3] = [DbKind::MySql, DbKind::MariaDb, DbKind::Postgres];

    /// The port the engine listens on unless the connection says otherwise.
    pub fn default_port(self) -> u16 {
        match self {
            DbKind::MySql | DbKind::MariaDb => 3306,
            DbKind::Postgres => 5432,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            DbKind::MySql => "MySQL",
            DbKind::MariaDb => "MariaDB",
            DbKind::Postgres => "PostgreSQL",
        }
    }

    /// Whether the engine speaks the MySQL protocol and dialect.
    pub fn is_mysql_family(self) -> bool {
        matches!(self, DbKind::MySql | DbKind::MariaDb)
    }
}

/// Stable identity of a saved connection; also the keyring account name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectionId(pub Uuid);

impl ConnectionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ConnectionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Stable identity of a saved query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueryId(pub Uuid);

impl QueryId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for QueryId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for QueryId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A query the user named and kept, listed under its connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub id: QueryId,
    /// `None` once its connection is deleted.
    pub connection: Option<ConnectionId>,
    pub database: Option<String>,
    /// The folder it is filed in under its connection; `None` for none.
    pub folder: Option<String>,
    pub name: String,
    pub sql: String,
}

/// Where the password lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PasswordMode {
    /// In the OS keyring (macOS Keychain, Secret Service on Linux).
    #[default]
    Keyring,
    /// Never stored; asked for on every connect.
    AskEveryTime,
}

/// Transport encryption. `Prefer` and `Require` encrypt without verifying the
/// server certificate, as libpq does; certificate verification needs a CA
/// file and arrives with the SSL settings in Phase 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
}

impl SslMode {
    pub const ALL: [SslMode; 3] = [SslMode::Disable, SslMode::Prefer, SslMode::Require];
}

/// A label colour that marks a connection in the navigator, e.g. red for
/// production. Rendered through theme tokens, never as a literal colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConnectionColor {
    #[default]
    None,
    Red,
    Yellow,
    Green,
    Cyan,
    Blue,
    Magenta,
}

impl ConnectionColor {
    pub const ALL: [ConnectionColor; 7] = [
        ConnectionColor::None,
        ConnectionColor::Red,
        ConnectionColor::Yellow,
        ConnectionColor::Green,
        ConnectionColor::Cyan,
        ConnectionColor::Blue,
        ConnectionColor::Magenta,
    ];
}

/// One saved connection. The password is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: ConnectionId,
    pub name: String,
    pub kind: DbKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password_mode: PasswordMode,
    /// Database to open first; `None` uses the server default.
    pub database: Option<String>,
    pub ssl_mode: SslMode,
    /// Navigator folder; `None` lists the connection at the top level.
    pub group: Option<String>,
    pub color: ConnectionColor,
    /// Refuse statements that change data or schema.
    pub read_only: bool,
}

impl ConnectionConfig {
    /// A fresh connection for `kind` on localhost.
    pub fn new(kind: DbKind) -> Self {
        Self {
            id: ConnectionId::new(),
            name: String::new(),
            kind,
            host: "localhost".into(),
            port: kind.default_port(),
            username: String::new(),
            password_mode: PasswordMode::default(),
            database: None,
            ssl_mode: SslMode::default(),
            group: None,
            color: ConnectionColor::default(),
            read_only: false,
        }
    }

    /// A copy with a new identity, for "Duplicate".
    pub fn duplicate(&self, name: String) -> Self {
        Self {
            id: ConnectionId::new(),
            name,
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ports() {
        assert_eq!(DbKind::MySql.default_port(), 3306);
        assert_eq!(DbKind::MariaDb.default_port(), 3306);
        assert_eq!(DbKind::Postgres.default_port(), 5432);
    }

    #[test]
    fn duplicate_gets_new_identity_and_keeps_settings() {
        let mut original = ConnectionConfig::new(DbKind::Postgres);
        original.host = "db.internal".into();
        let copy = original.duplicate("copy".into());
        assert_ne!(copy.id, original.id);
        assert_eq!(copy.host, "db.internal");
        assert_eq!(copy.name, "copy");
    }
}
