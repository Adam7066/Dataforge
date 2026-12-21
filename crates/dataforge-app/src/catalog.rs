//! What is known about each server: the open [`Session`] per connection and
//! the children loaded under each node of the navigator's tree.
//!
//! Loading is lazy: nothing is fetched until a node is expanded. Every load
//! carries a ticket; a result whose ticket is no longer current (the node was
//! refreshed, or the connection closed, while it ran) is dropped.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use dataforge_core::{ConnectionConfig, ConnectionId, DbKind};
use dataforge_driver::{DriverError, Session, TableInfo, TableRef, TableStructure};
use gpui_kit::*;
use rust_i18n::t;

use crate::connections::Connections;
use crate::runtime;

/// A node of the tree whose children come from the server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeKey {
    /// Its children are the databases.
    Connection(ConnectionId),
    /// Its children are schemas (Postgres) or tables (MySQL).
    Database(ConnectionId, SharedString),
    /// Its children are tables (Postgres only).
    Schema(ConnectionId, SharedString, SharedString),
}

impl NodeKey {
    pub fn connection(&self) -> ConnectionId {
        match self {
            NodeKey::Connection(id) | NodeKey::Database(id, _) | NodeKey::Schema(id, _, _) => *id,
        }
    }

    /// Whether `table` of connection `id` lies at or below `self`.
    fn holds(&self, id: ConnectionId, table: &TableRef) -> bool {
        match self {
            NodeKey::Connection(conn) => *conn == id,
            NodeKey::Database(conn, db) => *conn == id && db.as_ref() == table.database,
            NodeKey::Schema(conn, db, schema) => {
                *conn == id
                    && db.as_ref() == table.database
                    && table.schema.as_deref() == Some(schema.as_ref())
            }
        }
    }

    /// Whether `self` is `other` or lies below it.
    fn within(&self, other: &NodeKey) -> bool {
        match (self, other) {
            (key, NodeKey::Connection(id)) => key.connection() == *id,
            (NodeKey::Database(a, db), NodeKey::Database(b, other_db))
            | (NodeKey::Schema(a, db, _), NodeKey::Database(b, other_db)) => {
                a == b && db == other_db
            }
            (key, other @ NodeKey::Schema(..)) => key == other,
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Children {
    Databases(Vec<SharedString>),
    Schemas(Vec<SharedString>),
    Tables(Vec<TableInfo>),
}

#[derive(Debug, Clone)]
pub enum Load {
    Loading(u64),
    Loaded(Children),
    Failed(SharedString),
}

/// Something fetched about one table, shared by every view showing it.
#[derive(Debug, Clone)]
pub enum Fetch<T> {
    Loading(u64),
    Ready(T),
    Failed(SharedString),
}

type TableKey = (ConnectionId, TableRef);

struct Live {
    session: Session,
    /// The settings the session was opened with; editing them closes it.
    config: ConnectionConfig,
}

pub struct Catalog {
    connections: Entity<Connections>,
    live: HashMap<ConnectionId, Live>,
    loads: HashMap<NodeKey, Load>,
    structures: HashMap<TableKey, Fetch<Arc<TableStructure>>>,
    ddls: HashMap<TableKey, Fetch<SharedString>>,
    next_ticket: u64,
    _subscriptions: Vec<Subscription>,
}

fn message(err: DriverError) -> SharedString {
    err.to_string().into()
}

impl Catalog {
    pub fn new(connections: Entity<Connections>, cx: &mut Context<Self>) -> Self {
        let changes = cx.observe(&connections, |this, _, cx| this.drop_stale_sessions(cx));
        Self {
            connections,
            live: HashMap::new(),
            loads: HashMap::new(),
            structures: HashMap::new(),
            ddls: HashMap::new(),
            next_ticket: 0,
            _subscriptions: vec![changes],
        }
    }

    pub fn loads(&self) -> &HashMap<NodeKey, Load> {
        &self.loads
    }

    pub fn load(&self, key: &NodeKey) -> Option<&Load> {
        self.loads.get(key)
    }

    pub fn session(&self, id: ConnectionId) -> Option<&Session> {
        self.live.get(&id).map(|live| &live.session)
    }

    /// The settings the open session for `id` was made with.
    pub fn live_config(&self, id: ConnectionId) -> Option<&ConnectionConfig> {
        self.live.get(&id).map(|live| &live.config)
    }

    pub fn is_connected(&self, id: ConnectionId) -> bool {
        self.live.contains_key(&id)
    }

    /// Whether a connection attempt for `id` is under way.
    pub fn is_connecting(&self, id: ConnectionId) -> bool {
        !self.is_connected(id)
            && matches!(
                self.loads.get(&NodeKey::Connection(id)),
                Some(Load::Loading(_))
            )
    }

    fn ticket(&mut self) -> u64 {
        self.next_ticket += 1;
        self.next_ticket
    }

    fn is_current(&self, key: &NodeKey, ticket: u64) -> bool {
        matches!(self.loads.get(key), Some(Load::Loading(t)) if *t == ticket)
    }

    /// Show `id` as connecting while its password is fetched or asked for.
    pub fn begin_connect(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if !self.is_connected(id) {
            let ticket = self.ticket();
            self.loads
                .insert(NodeKey::Connection(id), Load::Loading(ticket));
            cx.notify();
        }
    }

    /// Give up on a connection attempt that never started, e.g. a password
    /// prompt that was dismissed.
    pub fn cancel_connect(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if self.is_connecting(id) {
            self.loads.remove(&NodeKey::Connection(id));
            cx.notify();
        }
    }

    /// Connect `id` and list its databases. The returned task resolves once
    /// the attempt is over, to the error if there was one.
    pub fn connect(
        &mut self,
        id: ConnectionId,
        password: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), SharedString>> {
        let Some(config) = self.connections.read(cx).get(id).cloned() else {
            return Task::ready(Err(t!("catalog.connection_not_found").into()));
        };
        let key = NodeKey::Connection(id);
        let ticket = self.ticket();
        self.loads.insert(key.clone(), Load::Loading(ticket));
        cx.notify();

        let job = runtime::spawn({
            let config = config.clone();
            async move {
                let session = Session::connect(&config, password.as_deref()).await?;
                match session.list_databases().await {
                    Ok(databases) => Ok((session, databases)),
                    Err(err) => {
                        session.close().await;
                        Err(err)
                    }
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = match job.await {
                Ok(result) => result.map_err(message),
                Err(err) => Err(t!("catalog.connect_task_failed", error = err).into()),
            };
            this.update(cx, |this, cx| {
                if !this.is_current(&key, ticket) {
                    if let Ok((session, _)) = result {
                        runtime::spawn(session.close());
                    }
                    return Err(SharedString::from(t!("catalog.canceled")));
                }
                let outcome = match result {
                    Ok((session, databases)) => {
                        this.live.insert(id, Live { session, config });
                        let names = databases.into_iter().map(Into::into).collect();
                        this.loads
                            .insert(key, Load::Loaded(Children::Databases(names)));
                        Ok(())
                    }
                    Err(err) => {
                        this.loads.insert(key, Load::Failed(err.clone()));
                        Err(err)
                    }
                };
                cx.notify();
                outcome
            })
            .unwrap_or_else(|_| Err(t!("catalog.window_closed").into()))
        })
    }

    /// Fetch the children of `key` over its connection's open session. Does
    /// nothing when the connection is closed: connecting needs a password,
    /// which only [`Self::connect`] takes.
    pub fn load_children(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        let Some(live) = self.live.get(&key.connection()) else {
            return;
        };
        let session = live.session.clone();
        let ticket = self.ticket();
        self.loads.insert(key.clone(), Load::Loading(ticket));
        cx.notify();

        let job = runtime::spawn({
            let key = key.clone();
            async move {
                Ok::<_, DriverError>(match &key {
                    NodeKey::Connection(_) => Children::Databases(
                        session
                            .list_databases()
                            .await?
                            .into_iter()
                            .map(Into::into)
                            .collect(),
                    ),
                    NodeKey::Database(_, db) => match session.kind() {
                        DbKind::Postgres => Children::Schemas(
                            session
                                .list_schemas(db)
                                .await?
                                .into_iter()
                                .map(Into::into)
                                .collect(),
                        ),
                        DbKind::MySql | DbKind::MariaDb | DbKind::Sqlite => {
                            Children::Tables(session.list_tables(db, None).await?)
                        }
                    },
                    NodeKey::Schema(_, db, schema) => {
                        Children::Tables(session.list_tables(db, Some(schema)).await?)
                    }
                })
            }
        });
        cx.spawn(async move |this, cx| {
            let load = match job.await {
                Ok(Ok(children)) => Load::Loaded(children),
                Ok(Err(err)) => Load::Failed(message(err)),
                Err(err) => Load::Failed(t!("catalog.load_task_failed", error = err).into()),
            };
            this.update(cx, |this, cx| {
                if this.is_current(&key, ticket) {
                    this.loads.insert(key, load);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn structure(
        &self,
        id: ConnectionId,
        table: &TableRef,
    ) -> Option<&Fetch<Arc<TableStructure>>> {
        self.structures.get(&(id, table.clone()))
    }

    pub fn ddl(&self, id: ConnectionId, table: &TableRef) -> Option<&Fetch<SharedString>> {
        self.ddls.get(&(id, table.clone()))
    }

    /// Start fetching `table`'s structure unless it is fetched or fetching.
    pub fn ensure_structure(&mut self, id: ConnectionId, table: &TableRef, cx: &mut Context<Self>) {
        let table = table.clone();
        self.ensure(
            |this| &mut this.structures,
            id,
            table.clone(),
            move |session| async move { session.table_structure(&table).await.map(Arc::new) },
            cx,
        );
    }

    /// Start fetching `table`'s DDL unless it is fetched or fetching.
    pub fn ensure_ddl(&mut self, id: ConnectionId, table: &TableRef, cx: &mut Context<Self>) {
        let table = table.clone();
        self.ensure(
            |this| &mut this.ddls,
            id,
            table.clone(),
            move |session| async move { session.table_ddl(&table).await.map(Into::into) },
            cx,
        );
    }

    /// Drop what is known about `table`, so the next `ensure_*` refetches it.
    pub fn forget_table(&mut self, id: ConnectionId, table: &TableRef, cx: &mut Context<Self>) {
        let key = (id, table.clone());
        self.structures.remove(&key);
        self.ddls.remove(&key);
        cx.notify();
    }

    fn ensure<T, Fut>(
        &mut self,
        cache: fn(&mut Self) -> &mut HashMap<TableKey, Fetch<T>>,
        id: ConnectionId,
        table: TableRef,
        job: impl FnOnce(Session) -> Fut,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        Fut: Future<Output = Result<T, DriverError>> + Send + 'static,
    {
        let key = (id, table);
        if cache(self).contains_key(&key) {
            return;
        }
        let Some(session) = self.session(id).cloned() else {
            return;
        };
        let ticket = self.ticket();
        cache(self).insert(key.clone(), Fetch::Loading(ticket));
        cx.notify();

        let job = runtime::spawn(job(session));
        cx.spawn(async move |this, cx| {
            let fetched = match job.await {
                Ok(Ok(value)) => Fetch::Ready(value),
                Ok(Err(err)) => Fetch::Failed(message(err)),
                Err(err) => Fetch::Failed(t!("catalog.load_task_failed", error = err).into()),
            };
            this.update(cx, |this, cx| {
                let entry = cache(this).get_mut(&key);
                if let Some(entry) = entry
                    && matches!(entry, Fetch::Loading(t) if *t == ticket)
                {
                    *entry = fetched;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Forget what was loaded at and below `key`, and load `key` again.
    pub fn refresh(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        self.loads.retain(|loaded, _| !loaded.within(&key));
        self.structures
            .retain(|(id, table), _| !key.holds(*id, table));
        self.ddls.retain(|(id, table), _| !key.holds(*id, table));
        self.load_children(key, cx);
    }

    /// Close `id`'s session and forget everything loaded through it.
    pub fn disconnect(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        let key = NodeKey::Connection(id);
        self.loads.retain(|loaded, _| !loaded.within(&key));
        self.structures.retain(|(conn, _), _| *conn != id);
        self.ddls.retain(|(conn, _), _| *conn != id);
        if let Some(live) = self.live.remove(&id) {
            runtime::spawn(live.session.close());
        }
        cx.notify();
    }

    /// Close sessions whose connection was deleted or edited since they
    /// opened, so nothing keeps running against old settings.
    fn drop_stale_sessions(&mut self, cx: &mut Context<Self>) {
        let connections = self.connections.read(cx);
        let stale: Vec<_> = self
            .live
            .iter()
            .filter(|(id, live)| connections.get(**id) != Some(&live.config))
            .map(|(id, _)| *id)
            .collect();
        let gone: Vec<_> = self
            .loads
            .keys()
            .map(NodeKey::connection)
            .filter(|id| connections.get(*id).is_none())
            .collect();
        for id in stale.into_iter().chain(gone) {
            self.disconnect(id, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use dataforge_core::ConnectionId;

    use super::NodeKey;

    #[test]
    fn keys_know_what_lies_below_them() {
        let id = ConnectionId::new();
        let other = ConnectionId::new();
        let conn = NodeKey::Connection(id);
        let db = NodeKey::Database(id, "app".into());
        let schema = NodeKey::Schema(id, "app".into(), "public".into());
        let elsewhere = NodeKey::Database(id, "shop".into());

        assert!(schema.within(&conn) && schema.within(&db) && schema.within(&schema));
        assert!(db.within(&conn) && db.within(&db) && !db.within(&schema));
        assert!(!elsewhere.within(&db));
        assert!(!NodeKey::Connection(other).within(&conn));
    }
}
