//! A query tab: an SQL editor on top, one result per statement below.
//!
//! The tab runs on a connection of its own ([`QueryConnection`]), opened on
//! the first run and kept while the target stays the same, so session state
//! such as `SET`, `USE`, and open transactions carries from one run to the
//! next. Rows stream into the grid while the statement runs.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dataforge_core::{ConnectionConfig, ConnectionId, DbKind, QueryId, SavedQuery};
use dataforge_driver::{
    Canceller, DriverError, ExplainMode, Outcome, QueryConnection, QueryEvent, ResultColumn,
    Session, TableRef, plan,
    sql::{self, PlanTarget, Risk},
};
use dataforge_store::{HistoryEntry, HistoryStatus};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{Editor, EditorState, InputEvent},
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    resizable::{ResizableState, resizable_panel, v_resizable},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    tab::{Tab, TabBar},
    table::DataTable,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use tokio::sync::mpsc;

use crate::catalog::{Catalog, Children, Load, NodeKey};
use crate::completion;
use crate::connections::Connections;
use crate::export;
use crate::export_dialog;
use crate::history::History;
use crate::plan_view::PlanView;
use crate::result_grid::{self, Grid, ResultRows, Sorting, group_digits};
use crate::runtime;
use crate::saved_queries::{self, SavedQueries};

actions!(
    query,
    [
        RunStatement,
        RunAll,
        CancelQuery,
        SaveQuery,
        ExplainStatement,
        AnalyzeStatement
    ]
);

const CONTEXT: &str = "QueryView";

pub fn init(cx: &mut App) {
    // The editor binds Cmd-Enter and Cmd-. itself; a binding on the editor
    // inside a query tab, added later, takes precedence over those.
    for context in [CONTEXT, "QueryView > Input"] {
        cx.bind_keys([
            KeyBinding::new(shortcut!("enter"), RunStatement, Some(context)),
            KeyBinding::new(shortcut!("shift-enter"), RunAll, Some(context)),
            KeyBinding::new(shortcut!("."), CancelQuery, Some(context)),
            KeyBinding::new(shortcut!("s"), SaveQuery, Some(context)),
            KeyBinding::new(shortcut!("e"), ExplainStatement, Some(context)),
            KeyBinding::new(shortcut!("shift-e"), AnalyzeStatement, Some(context)),
        ]);
    }
}

pub enum QueryViewEvent {
    /// The tab needs this connection open; it was not.
    Connect(ConnectionId),
    /// The connection or database changed.
    TargetChanged,
    /// The text, or whether it is saved, changed.
    Edited,
    /// The result shown, or the table it comes from, changed.
    ResultChanged,
}

/// What runs after a query is saved.
type AfterSave = Box<dyn FnOnce(&mut Window, &mut App)>;

/// What a query tab starts from.
#[derive(Debug, Clone, Default)]
pub struct QuerySeed {
    pub title: String,
    pub connection: Option<ConnectionId>,
    pub database: Option<String>,
    pub sql: String,
    /// The saved query the tab edits, and its text as last saved.
    pub saved: Option<QueryId>,
    pub saved_sql: Option<String>,
}

impl QuerySeed {
    /// A tab opening `query` as saved.
    pub fn of_saved(query: &SavedQuery) -> Self {
        Self {
            title: query.name.clone(),
            connection: query.connection,
            database: query.database.clone(),
            sql: query.sql.clone(),
            saved: Some(query.id),
            saved_sql: Some(query.sql.clone()),
        }
    }
}

impl EventEmitter<QueryViewEvent> for QueryView {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The selection, or else the statement at the cursor.
    Current,
    /// The selection, or else the whole editor.
    All,
}

enum StatementState {
    Waiting,
    Running,
    Done(Outcome),
    Failed(SharedString),
    Cancelled,
    /// Not run because an earlier statement failed or the run was stopped.
    Skipped,
}

struct StatementResult {
    sql: String,
    state: StatementState,
    columns: Option<Vec<ResultColumn>>,
    /// The table the rows come from, when they all come from one.
    source: Option<TableRef>,
    grid: Option<Grid>,
    /// Set when the statement's plan was asked for instead of its rows.
    explain: Option<ExplainMode>,
    plan: Option<Entity<PlanView>>,
    started: Option<Instant>,
    elapsed: Option<Duration>,
    _details: Option<Subscription>,
}

impl StatementResult {
    fn new(sql: String) -> Self {
        Self {
            sql,
            state: StatementState::Waiting,
            columns: None,
            source: None,
            grid: None,
            explain: None,
            plan: None,
            started: None,
            elapsed: None,
            _details: None,
        }
    }

    fn is_problem(&self) -> bool {
        matches!(
            self.state,
            StatementState::Failed(_) | StatementState::Cancelled
        )
    }
}

/// Which open connection a run used, so a changed target opens a new one.
#[derive(Clone, PartialEq, Eq)]
struct Target {
    connection: ConnectionId,
    database: Option<SharedString>,
    read_only: bool,
}

struct Live {
    target: Target,
    conn: Arc<QueryConnection>,
}

struct Running {
    canceller: Option<Canceller>,
    cancelled: bool,
    _task: Task<()>,
}

pub struct QueryView {
    focus_handle: FocusHandle,
    connections: Entity<Connections>,
    catalog: Entity<Catalog>,
    history: Entity<History>,
    saved_queries: Entity<SavedQueries>,
    title: SharedString,
    /// The saved query this tab edits, and its text as saved.
    saved: Option<(QueryId, SharedString)>,
    connection: Option<ConnectionId>,
    database: Option<SharedString>,
    editor: Entity<EditorState>,
    split: Entity<ResizableState>,
    live: Option<Live>,
    running: Option<Running>,
    results: Vec<StatementResult>,
    active_result: usize,
    _subscriptions: Vec<Subscription>,
}

impl QueryView {
    pub fn new(
        connections: Entity<Connections>,
        catalog: Entity<Catalog>,
        history: Entity<History>,
        saved_queries: Entity<SavedQueries>,
        seed: QuerySeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .placeholder(t!("query_view.placeholder"))
                .default_value(seed.sql)
        });
        let edits = cx.subscribe(&editor, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.emit(QueryViewEvent::Edited);
                cx.notify();
            }
        });
        let view = cx.entity().downgrade();
        completion::attach(
            &editor,
            catalog.clone(),
            move |cx| view.upgrade()?.read(cx).completion_target(cx),
            cx,
        );
        let split = cx.new(|_| ResizableState::default());
        // A closed or edited connection takes its sessions with it; the
        // tab's own connection goes too.
        let sessions = cx.observe(&catalog, |this, catalog, cx| {
            if let Some(live) = &this.live
                && !catalog.read(cx).is_connected(live.target.connection)
            {
                this.live = None;
            }
            cx.notify();
        });
        let configs = cx.observe(&connections, |_, _, cx| cx.notify());
        // A renamed saved query renames its tab; a deleted one leaves the
        // text as an unsaved query.
        let saved_changes = cx.observe(&saved_queries, |this, saved_queries, cx| {
            let Some((id, _)) = &this.saved else {
                return;
            };
            match saved_queries.read(cx).get(*id) {
                Some(query) => this.title = query.name.clone().into(),
                None => this.saved = None,
            }
            cx.emit(QueryViewEvent::Edited);
            cx.notify();
        });
        // Closing the tab must not leave its statement running on the server.
        let release = cx.on_release(|this, _| {
            if let Some(canceller) = this.running.as_ref().and_then(|r| r.canceller.clone()) {
                runtime::spawn(async move { canceller.cancel().await });
            }
        });
        let editor_focus = editor.read(cx).focus_handle(cx);
        editor_focus.focus(window, cx);
        let saved = seed
            .saved
            .map(|id| (id, seed.saved_sql.unwrap_or_default().into()));
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            connections,
            catalog,
            history,
            saved_queries,
            title: seed.title.into(),
            saved,
            connection: seed.connection,
            database: None,
            editor,
            split,
            live: None,
            running: None,
            results: Vec::new(),
            active_result: 0,
            _subscriptions: vec![edits, sessions, configs, saved_changes, release],
        };
        this.database = seed
            .database
            .map(Into::into)
            .or_else(|| this.default_database(cx));
        this
    }

    pub fn saved_id(&self) -> Option<QueryId> {
        self.saved.as_ref().map(|(id, _)| *id)
    }

    /// Whether the text differs from what is saved. A query never saved is
    /// dirty once it has any text.
    pub fn is_dirty(&self, cx: &App) -> bool {
        let text = self.editor.read(cx).value();
        match &self.saved {
            Some((_, saved)) => text != *saved,
            None => !text.trim().is_empty(),
        }
    }

    fn save(&mut self, _: &SaveQuery, window: &mut Window, cx: &mut Context<Self>) {
        self.save_then(window, cx, |_, _| {});
    }

    /// Save the query, asking for a name if it has none, and run `then`
    /// once it is written. Cancelling the name or a failed write skips it.
    pub fn save_then(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Window, &mut App) + 'static,
    ) {
        let then: AfterSave = Box::new(then);
        let sql = self.editor.read(cx).value().to_string();
        let existing = self
            .saved_id()
            .and_then(|id| self.saved_queries.read(cx).get(id).cloned());
        match existing {
            Some(query) => {
                let query = SavedQuery {
                    sql,
                    connection: self.connection,
                    database: self.database.as_ref().map(ToString::to_string),
                    ..query
                };
                self.write(query, then, window, cx);
            }
            None => {
                let then = std::cell::Cell::new(Some(then));
                let view = cx.entity().downgrade();
                let initial = if self
                    .title
                    .starts_with(t!("query_view.draft_prefix").as_ref())
                {
                    SharedString::default()
                } else {
                    self.title.clone()
                };
                saved_queries::ask_name(
                    t!("query_view.save_title"),
                    initial,
                    window,
                    cx,
                    move |name, window, cx| {
                        view.update(cx, |view, cx| {
                            let query = SavedQuery {
                                id: QueryId::new(),
                                connection: view.connection,
                                database: view.database.as_ref().map(ToString::to_string),
                                folder: None,
                                name,
                                sql: view.editor.read(cx).value().to_string(),
                            };
                            if let Some(then) = then.take() {
                                view.write(query, then, window, cx);
                            }
                        })
                        .ok();
                    },
                );
            }
        }
    }

    fn write(
        &mut self,
        query: SavedQuery,
        then: AfterSave,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = self
            .saved_queries
            .update(cx, |saved, cx| saved.save(query.clone(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.title = query.name.clone().into();
                    this.saved = Some((query.id, query.sql.clone().into()));
                    cx.emit(QueryViewEvent::Edited);
                    cx.notify();
                    then(window, cx);
                }
                Err(err) => this.notify_error(t!("query_view.save_failed"), err, window, cx),
            })
            .ok();
        })
        .detach();
    }

    pub fn title(&self) -> &SharedString {
        &self.title
    }

    pub fn connection(&self) -> Option<ConnectionId> {
        self.connection
    }

    pub fn database(&self) -> Option<&SharedString> {
        self.database.as_ref()
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// The table the result on show comes from, when it comes from one.
    pub fn source(&self) -> Option<&TableRef> {
        self.results.get(self.active_result)?.source.as_ref()
    }

    pub fn editor(&self) -> &Entity<EditorState> {
        &self.editor
    }

    fn config(&self, cx: &App) -> Option<ConnectionConfig> {
        self.connections.read(cx).get(self.connection?).cloned()
    }

    /// What the editor completes names against: the tab's connection and
    /// database.
    fn completion_target(&self, cx: &App) -> Option<completion::Target> {
        let config = self.config(cx)?;
        Some(completion::Target {
            connection: config.id,
            kind: config.kind,
            database: self.database.clone(),
            schema: None,
            tables: Vec::new(),
            expression: false,
        })
    }

    /// The database a connection opens on when none is picked.
    fn default_database(&self, cx: &App) -> Option<SharedString> {
        let config = self.config(cx)?;
        match (&config.database, config.kind) {
            (Some(db), _) => Some(db.clone().into()),
            (None, DbKind::Postgres) => Some("postgres".into()),
            (None, DbKind::Sqlite) => Some("main".into()),
            (None, DbKind::MySql | DbKind::MariaDb) => None,
        }
    }

    fn set_target(
        &mut self,
        connection: ConnectionId,
        database: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.connection == Some(connection) && self.database == database {
            return;
        }
        self.connection = Some(connection);
        self.database = database.or_else(|| self.default_database(cx));
        cx.emit(QueryViewEvent::TargetChanged);
        if !self.catalog.read(cx).is_connected(connection) {
            cx.emit(QueryViewEvent::Connect(connection));
        }
        cx.notify();
    }

    fn notify_error(
        &self,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.push_notification(Notification::error(message.into()).title(title.into()), cx);
    }

    fn run_statement(&mut self, _: &RunStatement, window: &mut Window, cx: &mut Context<Self>) {
        self.run(Scope::Current, window, cx);
    }

    fn run_all(&mut self, _: &RunAll, window: &mut Window, cx: &mut Context<Self>) {
        self.run(Scope::All, window, cx);
    }

    fn cancel(&mut self, _: &CancelQuery, _: &mut Window, cx: &mut Context<Self>) {
        let Some(running) = &mut self.running else {
            return;
        };
        running.cancelled = true;
        if let Some(canceller) = running.canceller.clone() {
            runtime::spawn(async move { canceller.cancel().await });
        }
        cx.notify();
    }

    /// The statements `scope` covers, in order.
    fn statements(&self, scope: Scope, kind: DbKind, cx: &App) -> Vec<String> {
        let editor = self.editor.read(cx);
        let text = editor.value();
        let selection = editor.selected_range();
        let pieces = |source: &str| -> Vec<String> {
            sql::split(source, kind)
                .into_iter()
                .map(|range| source[range].to_owned())
                .collect()
        };
        if !selection.is_empty()
            && let Some(selected) = text.get(selection)
        {
            return pieces(selected);
        }
        match scope {
            Scope::All => pieces(&text),
            Scope::Current => sql::statement_at(&text, kind, editor.cursor())
                .map(|range| vec![text[range].to_owned()])
                .unwrap_or_default(),
        }
    }

    fn run(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(config) = self.config(cx) else {
            self.notify_error(
                t!("query_view.run_failed"),
                t!("query_view.pick_connection"),
                window,
                cx,
            );
            return;
        };
        let Some(session) = self.catalog.read(cx).session(config.id).cloned() else {
            cx.emit(QueryViewEvent::Connect(config.id));
            window.push_notification(
                Notification::info(t!("query_view.connecting_run", name = config.name)),
                cx,
            );
            return;
        };
        let statements = self.statements(scope, config.kind, cx);
        if statements.is_empty() {
            return;
        }
        if config.read_only
            && let Some(refused) = statements
                .iter()
                .find(|statement| !sql::is_read_only(statement, config.kind))
        {
            self.notify_error(
                t!("query_view.read_only_title"),
                t!(
                    "query_view.read_only_refused",
                    name = config.name,
                    statement = one_line(refused, 120)
                ),
                window,
                cx,
            );
            return;
        }

        let risky: Vec<(Risk, &String)> = statements
            .iter()
            .filter_map(|statement| sql::risk(statement, config.kind).map(|r| (r, statement)))
            .collect();
        if risky.is_empty() {
            self.start(statements, None, session, config, window, cx);
            return;
        }
        let lines: Vec<String> = risky
            .iter()
            .map(|(risk, statement)| {
                let why = match risk {
                    Risk::NoWhere => t!("query_view.risk.no_where"),
                    Risk::Drop => t!("query_view.risk.drop"),
                    Risk::Truncate => t!("query_view.risk.truncate"),
                };
                t!(
                    "query_view.risk.line",
                    why = why,
                    statement = one_line(statement, 80)
                )
                .into_owned()
            })
            .collect();
        let description = lines.join("\n");
        let view = cx.entity().downgrade();
        let pending = std::cell::RefCell::new(Some((statements, session, config)));
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            let pending = pending.take();
            let pending = std::cell::RefCell::new(pending);
            alert
                .title(t!("query_view.confirm_title"))
                .description(description.clone())
                .confirm()
                .ok_text(t!("query_view.run"))
                .cancel_text(t!("query_view.cancel"))
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    if let Some((statements, session, config)) = pending.borrow_mut().take() {
                        view.update(cx, |view, cx| {
                            view.start(statements, None, session, config, window, cx)
                        })
                        .ok();
                    }
                    true
                })
        });
    }

    fn explain_statement(
        &mut self,
        _: &ExplainStatement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.explain(ExplainMode::Estimate, window, cx);
    }

    fn analyze_statement(
        &mut self,
        _: &AnalyzeStatement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.explain(ExplainMode::Analyze, window, cx);
    }

    /// Show the plan of the statement at the cursor, or the one selected.
    fn explain(&mut self, mode: ExplainMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(config) = self.config(cx) else {
            self.notify_error(
                t!("query_view.plan_failed"),
                t!("query_view.pick_connection"),
                window,
                cx,
            );
            return;
        };
        let Some(session) = self.catalog.read(cx).session(config.id).cloned() else {
            cx.emit(QueryViewEvent::Connect(config.id));
            window.push_notification(
                Notification::info(t!("query_view.connecting_retry", name = config.name)),
                cx,
            );
            return;
        };
        // What a server can show depends on its version, known once connected.
        if let Some(reason) = explain_unavailable(session.plan_dialect(), mode) {
            self.notify_error(t!("query_view.plan_failed"), reason, window, cx);
            return;
        }
        let statements = self.statements(Scope::Current, config.kind, cx);
        let statement = match statements.as_slice() {
            [] => return,
            [statement] => statement.clone(),
            _ => {
                self.notify_error(
                    t!("query_view.plan_failed"),
                    t!("query_view.plan_one_statement"),
                    window,
                    cx,
                );
                return;
            }
        };
        // A typed `EXPLAIN …` asks for the same thing: plan what it explains,
        // the way the command chosen says.
        let statement = match sql::plan_target(&statement, config.kind) {
            PlanTarget::Statement => statement,
            PlanTarget::Explains(inner) => inner.to_owned(),
            PlanTarget::Nothing => {
                self.notify_error(
                    t!("query_view.plan_failed"),
                    t!(
                        "query_view.plan_nothing",
                        statement = one_line(&statement, 120)
                    ),
                    window,
                    cx,
                );
                return;
            }
        };
        // Measuring a plan runs the statement; only one that reads may run
        // that way without its own confirmation.
        if mode == ExplainMode::Analyze && !sql::is_read_only(&statement, config.kind) {
            self.notify_error(
                t!("query_view.analyze_failed"),
                t!(
                    "query_view.analyze_read_only",
                    statement = one_line(&statement, 120)
                ),
                window,
                cx,
            );
            return;
        }
        self.start(vec![statement], Some(mode), session, config, window, cx);
    }

    fn start(
        &mut self,
        statements: Vec<String>,
        explain: Option<ExplainMode>,
        session: Session,
        config: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() {
            return;
        }
        self.results = statements
            .iter()
            .cloned()
            .map(|sql| StatementResult {
                explain,
                ..StatementResult::new(sql)
            })
            .collect();
        self.active_result = 0;
        let target = Target {
            connection: config.id,
            database: self.database.clone(),
            read_only: config.read_only,
        };
        let existing = self
            .live
            .as_ref()
            .filter(|live| live.target == target)
            .map(|live| live.conn.clone());
        let canceller = existing.as_ref().map(|conn| conn.canceller());
        let row_limit = crate::settings::get(cx).row_limit;
        let time_limit = crate::settings::get(cx).query_timeout();

        let task = cx.spawn_in(window, async move |this, cx| {
            let conn = match existing {
                Some(conn) => conn,
                None => {
                    let database = target.database.clone();
                    let read_only = target.read_only;
                    let job = runtime::spawn(async move {
                        session.open_query(database.as_deref(), read_only).await
                    });
                    let opened = match job.await {
                        Ok(result) => result.map_err(|err| err.to_string()),
                        Err(err) => Err(err.to_string()),
                    };
                    match opened {
                        Ok(conn) => {
                            let conn = Arc::new(conn);
                            this.update(cx, |this, _| {
                                this.live = Some(Live {
                                    target: target.clone(),
                                    conn: conn.clone(),
                                });
                                if let Some(running) = &mut this.running {
                                    running.canceller = Some(conn.canceller());
                                }
                            })
                            .ok();
                            conn
                        }
                        Err(err) => {
                            this.update(cx, |this, cx| {
                                this.finish_with(
                                    0,
                                    StatementState::Failed(
                                        t!("query_view.open_failed", error = err).into(),
                                    ),
                                );
                                this.running = None;
                                cx.notify();
                            })
                            .ok();
                            return;
                        }
                    }
                }
            };

            for (ix, statement) in statements.into_iter().enumerate() {
                let cancelled = this
                    .update(cx, |this, cx| {
                        let cancelled = this.running.as_ref().is_none_or(|r| r.cancelled);
                        if !cancelled {
                            let result = &mut this.results[ix];
                            result.state = StatementState::Running;
                            result.started = Some(Instant::now());
                            this.active_result = ix;
                            cx.notify();
                        }
                        cancelled
                    })
                    .unwrap_or(true);
                if cancelled {
                    this.update(cx, |this, cx| {
                        this.finish_with(ix, StatementState::Skipped);
                        cx.notify();
                    })
                    .ok();
                    break;
                }

                let started = Instant::now();
                let result = match explain {
                    Some(mode) => {
                        let job = runtime::spawn({
                            let conn = conn.clone();
                            let statement = statement.clone();
                            async move {
                                conn.within(time_limit, conn.explain(&statement, mode))
                                    .await
                            }
                        });
                        match job.await {
                            Ok(Ok(plan)) => {
                                let shown = this.update_in(cx, |this, window, cx| {
                                    this.results[ix].plan =
                                        Some(cx.new(|cx| PlanView::new(plan, window, cx)));
                                });
                                if shown.is_err() {
                                    return;
                                }
                                Ok(Outcome {
                                    rows: 0,
                                    affected: None,
                                    truncated: false,
                                })
                            }
                            Ok(Err(err)) => Err(err),
                            Err(err) => Err(DriverError::Postgres(
                                t!("query_view.job_interrupted", error = err).into_owned(),
                            )),
                        }
                    }
                    None => {
                        let (events, mut received) = mpsc::unbounded_channel();
                        let job = runtime::spawn({
                            let conn = conn.clone();
                            let statement = statement.clone();
                            async move {
                                let run = conn.run(&statement, row_limit, &events);
                                conn.within(time_limit, run).await
                            }
                        });
                        while let Some(event) = received.recv().await {
                            let applied = this.update_in(cx, |this, window, cx| {
                                this.apply_event(ix, event, window, cx);
                            });
                            if applied.is_err() {
                                return;
                            }
                        }
                        match job.await {
                            Ok(result) => result,
                            Err(err) => Err(DriverError::Postgres(
                                t!("query_view.job_interrupted", error = err).into_owned(),
                            )),
                        }
                    }
                };
                let elapsed = started.elapsed();
                let stop = this
                    .update(cx, |this, cx| {
                        let cancelled = this.running.as_ref().is_some_and(|r| r.cancelled);
                        let (state, status, rows) = match result {
                            Ok(outcome) => {
                                let rows = outcome.affected.unwrap_or(outcome.rows);
                                (StatementState::Done(outcome), HistoryStatus::Ok, Some(rows))
                            }
                            Err(DriverError::Cancelled) => {
                                (StatementState::Cancelled, HistoryStatus::Cancelled, None)
                            }
                            Err(err) => (
                                StatementState::Failed(err.to_string().into()),
                                HistoryStatus::Error,
                                None,
                            ),
                        };
                        let result = &mut this.results[ix];
                        result.state = state;
                        result.elapsed = Some(elapsed);
                        if let Some(grid) = &result.grid {
                            grid.update(cx, |grid, cx| {
                                grid.delegate_mut().set_loading(false);
                                cx.notify();
                            });
                        }
                        let stop = cancelled || result.is_problem();
                        // A plan is a look at a statement, not a run of it.
                        if explain.is_none() {
                            this.history.update(cx, |history, cx| {
                                history.record(
                                    HistoryEntry {
                                        id: 0,
                                        connection: Some(target.connection),
                                        database: target.database.as_ref().map(ToString::to_string),
                                        sql: statement,
                                        status,
                                        elapsed_ms: elapsed.as_millis() as u64,
                                        rows,
                                        executed_at: 0,
                                    },
                                    cx,
                                )
                            });
                        }
                        if stop {
                            this.finish_with(ix + 1, StatementState::Skipped);
                        }
                        cx.notify();
                        stop
                    })
                    .unwrap_or(true);
                if stop {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                this.running = None;
                // Land on what needs attention, or else the first result.
                this.active_result = this
                    .results
                    .iter()
                    .position(StatementResult::is_problem)
                    .unwrap_or(0);
                cx.emit(QueryViewEvent::ResultChanged);
                cx.notify();
            })
            .ok();
        });
        self.running = Some(Running {
            canceller,
            cancelled: false,
            _task: task,
        });
        cx.notify();
    }

    /// Mark the statements from `from` on that have not run as `state`, the
    /// first one exactly and the rest as skipped.
    fn finish_with(&mut self, from: usize, state: StatementState) {
        let mut state = Some(state);
        for result in self.results.iter_mut().skip(from) {
            if matches!(result.state, StatementState::Waiting) {
                result.state = state.take().unwrap_or(StatementState::Skipped);
            }
        }
    }

    fn apply_event(
        &mut self,
        ix: usize,
        event: QueryEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            QueryEvent::Columns(columns) => {
                let mut rows = ResultRows::new(Sorting::Local, t!("query_view.no_rows"));
                rows.replace(columns.clone(), Vec::new(), None);
                rows.set_loading(true);
                let grid = result_grid::new_grid(rows, window, cx);
                let details = result_grid::show_details_on_double_click(&grid, window, cx);
                let result = &mut self.results[ix];
                result.columns = Some(columns);
                result.grid = Some(grid);
                result._details = Some(details);
            }
            QueryEvent::Source(table) => {
                self.results[ix].source = Some(table);
                if ix == self.active_result {
                    cx.emit(QueryViewEvent::ResultChanged);
                }
            }
            QueryEvent::Rows(rows) => {
                let result = &self.results[ix];
                let (Some(grid), Some(columns)) = (&result.grid, &result.columns) else {
                    return;
                };
                let columns = columns.clone();
                grid.update(cx, |grid, cx| {
                    let delegate = grid.delegate_mut();
                    if delegate.rows().is_empty() {
                        // Size the columns to the first rows.
                        delegate.replace(columns, rows, None);
                        grid.refresh(cx);
                    } else {
                        delegate.append(rows);
                    }
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    fn render_target(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.config(cx);
        let connection_label: SharedString = config
            .as_ref()
            .map_or(t!("query_view.choose_connection").into(), |c| {
                c.name.clone().into()
            });
        let database_label: SharedString = self
            .database
            .clone()
            .unwrap_or_else(|| t!("query_view.default_database").into());
        let connections: Vec<(ConnectionId, String)> = self
            .connections
            .read(cx)
            .items()
            .iter()
            .map(|c| (c.id, c.name.clone()))
            .collect();
        let databases: Vec<SharedString> = self
            .connection
            .and_then(
                |id| match self.catalog.read(cx).load(&NodeKey::Connection(id)) {
                    Some(Load::Loaded(Children::Databases(names))) => Some(names.clone()),
                    _ => None,
                },
            )
            .unwrap_or_default();
        let current = self.connection;
        let current_db = self.database.clone();
        let view = cx.entity().downgrade();
        let view_db = view.clone();

        h_flex()
            .gap_1()
            .child(
                Button::new("query-connection")
                    .ghost()
                    .small()
                    .icon(IconName::Server)
                    .label(connection_label)
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (id, name) in &connections {
                            let id = *id;
                            let view = view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(name.clone())
                                    .checked(current == Some(id))
                                    .on_click(move |_, _, cx| {
                                        view.update(cx, |view, cx| view.set_target(id, None, cx))
                                            .ok();
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new("query-database")
                    .ghost()
                    .small()
                    .icon(IconName::Database)
                    .label(database_label)
                    .dropdown_caret(true)
                    .disabled(current.is_none())
                    .dropdown_menu(move |mut menu, _, _| {
                        let Some(connection) = current else {
                            return menu;
                        };
                        if databases.is_empty() {
                            return menu.label(t!("query_view.connect_to_choose_database"));
                        }
                        for name in &databases {
                            let name = name.clone();
                            let view = view_db.clone();
                            menu = menu.item(
                                PopupMenuItem::new(name.clone())
                                    .checked(current_db.as_ref() == Some(&name))
                                    .on_click(move |_, _, cx| {
                                        let name = name.clone();
                                        view.update(cx, |view, cx| {
                                            view.set_target(connection, Some(name), cx)
                                        })
                                        .ok();
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .when(config.as_ref().is_some_and(|c| c.read_only), |this| {
                this.child(
                    div()
                        .text_xs()
                        .px_1p5()
                        .rounded_sm()
                        .bg(cx.theme().warning.opacity(0.15))
                        .text_color(cx.theme().warning)
                        .child(t!("query_view.read_only_badge")),
                )
            })
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running.is_some();
        let connected = self
            .connection
            .is_some_and(|id| self.catalog.read(cx).is_connected(id));
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            // Where it runs first, then what to run: the run buttons
            // act on the target chosen to their left.
            .child(self.render_target(cx))
            .child(div().w_2())
            .child(
                Button::new("query-run")
                    .primary()
                    .small()
                    .icon(IconName::Play)
                    .label(t!("query_view.run"))
                    .tooltip_with_action(t!("query_view.run_tooltip"), &RunStatement, Some(CONTEXT))
                    .disabled(running || self.connection.is_none())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.run(Scope::Current, window, cx)),
                    ),
            )
            .child(
                Button::new("query-run-all")
                    .ghost()
                    .small()
                    .icon(IconName::ListEnd)
                    .label(t!("query_view.run_all"))
                    .tooltip_with_action(t!("query_view.run_all_tooltip"), &RunAll, Some(CONTEXT))
                    .disabled(running || self.connection.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.run(Scope::All, window, cx))),
            )
            .child(self.render_explain(running, cx))
            .child(
                Button::new("query-cancel")
                    .ghost()
                    .small()
                    .icon(IconName::Square)
                    .label(t!("query_view.stop"))
                    .tooltip_with_action(t!("query_view.stop_tooltip"), &CancelQuery, Some(CONTEXT))
                    .disabled(!running)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.cancel(&CancelQuery, window, cx)),
                    ),
            )
            .child(div().flex_1())
            .when(!connected && self.connection.is_some(), |this| {
                let id = self.connection;
                this.child(
                    Button::new("query-connect")
                        .ghost()
                        .small()
                        .label(t!("query_view.not_connected"))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if let Some(id) = id {
                                cx.emit(QueryViewEvent::Connect(id));
                            }
                        })),
                )
            })
    }

    /// The plan commands: a look at the planner's estimate, or a measured
    /// run. Both act on the statement at the cursor, as Run does.
    fn render_explain(&self, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        // Before connecting, a server's version is unknown; SQLite's never
        // matters. Unknown means available, and running re-checks.
        let dialect = self.connection.and_then(|id| {
            let catalog = self.catalog.read(cx);
            match catalog.session(id) {
                Some(session) => Some(session.plan_dialect()),
                None => self
                    .config(cx)
                    .filter(|config| config.kind == DbKind::Sqlite)
                    .map(|config| plan::Dialect::of(config.kind, "")),
            }
        });
        let analyze =
            dialect.and_then(|dialect| explain_unavailable(dialect, ExplainMode::Analyze));
        let context = self.editor.read(cx).focus_handle(cx);
        Button::new("query-explain")
            .ghost()
            .small()
            .icon(IconName::ListTree)
            .label(t!("query_view.query_plan"))
            .dropdown_caret(true)
            .disabled(running || self.connection.is_none())
            .dropdown_menu(move |menu, _, _| {
                let menu = menu
                    .action_context(context.clone())
                    .menu(t!("query_view.estimated_plan"), Box::new(ExplainStatement));
                match &analyze {
                    None => menu.menu(t!("query_view.run_and_analyze"), Box::new(AnalyzeStatement)),
                    Some(reason) => menu
                        .menu_with_disabled(
                            t!("query_view.run_and_analyze"),
                            Box::new(AnalyzeStatement),
                            true,
                        )
                        .label(reason.clone()),
                }
            })
    }

    fn render_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let Some(result) = self.results.get(self.active_result) else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child(t!("query_view.results_empty"))
                .into_any_element();
        };
        let tabs = (self.results.len() > 1).then(|| {
            TabBar::new("query-results")
                .small()
                .selected_index(self.active_result)
                .on_click(cx.listener(|this, ix: &usize, _, cx| {
                    this.active_result = *ix;
                    cx.emit(QueryViewEvent::ResultChanged);
                    cx.notify();
                }))
                .children(self.results.iter().enumerate().map(|(ix, result)| {
                    let icon = match result.state {
                        StatementState::Failed(_) => Some(
                            Icon::new(IconName::CircleAlert)
                                .xsmall()
                                .text_color(cx.theme().danger),
                        ),
                        StatementState::Running => Some(Icon::new(IconName::Loader).xsmall()),
                        _ => None,
                    };
                    Tab::new()
                        .label(t!("query_view.result_tab", number = ix + 1))
                        .when_some(icon, |tab, icon| tab.prefix(icon))
                }))
        });

        let body = match (&result.state, &result.grid) {
            (StatementState::Done(_), _) if let Some(plan) = &result.plan => {
                plan.clone().into_any_element()
            }
            (StatementState::Failed(err), _) => v_flex()
                .id("query-error")
                .size_full()
                .p_3()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .text_color(cx.theme().danger)
                        .child(t!("query_view.failed")),
                )
                .child(
                    div()
                        .font_family(cx.theme().mono_font_family.clone())
                        .whitespace_normal()
                        .child(err.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(one_line(&result.sql, 200)),
                )
                .overflow_y_scrollbar()
                .into_any_element(),
            (StatementState::Cancelled, Some(grid))
                if grid.read(cx).delegate().rows().is_empty() =>
            {
                centered(t!("query_view.cancelled").into(), muted)
            }
            (_, Some(grid)) => DataTable::new(grid)
                .stripe(true)
                .bordered(false)
                .into_any_element(),
            (StatementState::Done(outcome), None) => {
                let affected = outcome.affected.unwrap_or(0);
                let text = if affected == 1 {
                    t!("query_view.done_affected_one")
                } else {
                    t!("query_view.done_affected", count = group_digits(affected))
                };
                centered(text.into(), muted)
            }
            (StatementState::Running | StatementState::Waiting, None) => h_flex()
                .size_full()
                .justify_center()
                .gap_2()
                .text_sm()
                .text_color(muted)
                .child(Spinner::new().small())
                .child(match result.explain {
                    Some(ExplainMode::Analyze) => t!("query_view.analyzing"),
                    Some(ExplainMode::Estimate) => t!("query_view.estimating"),
                    None => t!("query_view.running"),
                })
                .into_any_element(),
            (StatementState::Cancelled, None) => centered(t!("query_view.cancelled").into(), muted),
            (StatementState::Skipped, None) => centered(t!("query_view.skipped").into(), muted),
        };

        v_flex()
            .size_full()
            .children(tabs)
            .child(div().flex_1().min_h_0().child(body))
            .child(self.render_status(result, cx))
            .into_any_element()
    }

    fn render_status(&self, result: &StatementResult, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = result
            .grid
            .as_ref()
            .map(|grid| grid.read(cx).delegate().rows().len() as u64);
        let summary: SharedString = match (&result.state, rows) {
            (StatementState::Done(outcome), Some(rows)) if outcome.truncated => {
                t!("query_view.rows_truncated", count = group_digits(rows)).into()
            }
            (StatementState::Done(_), Some(1)) => t!("query_view.rows_one").into(),
            (StatementState::Done(_), Some(rows)) => {
                t!("query_view.rows", count = group_digits(rows)).into()
            }
            (StatementState::Running, Some(1)) => t!("query_view.fetched_one").into(),
            (StatementState::Running, Some(rows)) => {
                t!("query_view.fetched", count = group_digits(rows)).into()
            }
            (StatementState::Cancelled, Some(1)) => t!("query_view.cancelled_rows_one").into(),
            (StatementState::Cancelled, Some(rows)) => {
                t!("query_view.cancelled_rows", count = group_digits(rows)).into()
            }
            (StatementState::Done(outcome), None) => match outcome.affected {
                Some(1) => t!("query_view.affected_one").into(),
                Some(n) => t!("query_view.affected", count = group_digits(n)).into(),
                None => "".into(),
            },
            _ => "".into(),
        };
        let elapsed = result
            .elapsed
            .or_else(|| result.started.map(|s| s.elapsed()))
            .filter(|_| {
                !matches!(
                    result.state,
                    StatementState::Waiting | StatementState::Skipped
                )
            });
        let exportable = rows.is_some_and(|rows| rows > 0)
            && matches!(
                result.state,
                StatementState::Done(_) | StatementState::Cancelled
            );
        h_flex()
            .gap_3()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().border)
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(div().id("query-summary").child(summary))
            .child(div().flex_1())
            .children(elapsed.map(|e| format!("{} ms", group_digits(e.as_millis() as u64))))
            .when(exportable, |bar| {
                bar.child(
                    Button::new("query-export")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Download)
                        .label(t!("export.results_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_export(window, cx))),
                )
            })
    }

    /// The export dialog, for the active result's rows as fetched.
    fn open_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(result) = self.results.get(self.active_result) else {
            return;
        };
        let Some(grid) = &result.grid else {
            return;
        };
        let rows = grid.read(cx).delegate();
        let count = rows.rows().len() as u64;
        let truncated = matches!(&result.state, StatementState::Done(outcome) if outcome.truncated);
        let scope = match (truncated, count) {
            (true, n) => t!("export.scope.truncated", count = group_digits(n)),
            (false, 1) => t!("export.scope.fetched_one"),
            (false, n) => t!("export.scope.fetched", count = group_digits(n)),
        };
        let columns = rows
            .columns()
            .iter()
            .map(|column| (column.name.clone(), !rows.is_hidden(&column.name)))
            .collect();
        let file_name = result
            .source
            .as_ref()
            .map(|table| table.name.clone())
            .unwrap_or_else(|| t!("query_view.export_name").into_owned());
        let grid = grid.downgrade();
        export_dialog::open(
            export_dialog::Request {
                title: t!("export.results_title").into(),
                scope: scope.into(),
                columns,
                file_name,
                on_export: Rc::new(move |options, picked, path, window, cx| {
                    let Some(grid) = grid.upgrade() else {
                        return;
                    };
                    let rows = grid.read(cx).delegate();
                    let columns = rows.columns().to_vec();
                    let data = rows.rows().to_vec();
                    window
                        .spawn(cx, async move |cx| {
                            let written = {
                                let path = path.clone();
                                cx.background_spawn(async move {
                                    export::write_file(&path, options, &columns, picked, &data)
                                })
                                .await
                            };
                            cx.update(|window, cx| match written {
                                Ok(rows) => export::notify_done(path, rows, window, cx),
                                Err(err) => export::notify_failed(err, window, cx),
                            })
                            .ok();
                        })
                        .detach();
                }),
            },
            window,
            cx,
        );
    }
}

/// Why a server of `dialect` cannot show a plan in `mode`, if it cannot.
fn explain_unavailable(dialect: plan::Dialect, mode: ExplainMode) -> Option<SharedString> {
    if dialect.supports(mode) {
        return None;
    }
    let reason = match dialect {
        plan::Dialect::Sqlite => t!("query_view.unavailable.sqlite"),
        plan::Dialect::MySqlJson | plan::Dialect::MySqlTree { .. } => {
            t!("query_view.unavailable.mysql")
        }
        plan::Dialect::Postgres | plan::Dialect::MariaDb => t!("query_view.unavailable.other"),
    };
    Some(reason.into())
}

fn centered(text: SharedString, color: Hsla) -> AnyElement {
    h_flex()
        .size_full()
        .justify_center()
        .text_sm()
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// `sql` on one line, cut to `max` characters.
fn one_line(sql: &str, max: usize) -> String {
    let joined = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() > max {
        let cut: String = joined.chars().take(max).collect();
        format!("{cut}…")
    } else {
        joined
    }
}

impl Focusable for QueryView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }
}

impl Render for QueryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::run_statement))
            .on_action(cx.listener(Self::run_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::explain_statement))
            .on_action(cx.listener(Self::analyze_statement))
            .size_full()
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("query-split")
                        .with_state(&self.split)
                        .child(
                            resizable_panel()
                                .size(px(220.))
                                .size_range(px(80.)..Pixels::MAX)
                                .child(
                                    Editor::new(&self.editor)
                                        .bordered(false)
                                        .h_full()
                                        .aria_label("SQL"),
                                ),
                        )
                        .child(resizable_panel().child(self.render_results(cx))),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::one_line;

    #[test]
    fn statements_shorten_to_one_line() {
        assert_eq!(one_line("SELECT *\n  FROM t", 50), "SELECT * FROM t");
        assert_eq!(one_line("DELETE FROM users", 6), "DELETE…");
    }
}
