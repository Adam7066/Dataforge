//! Query plans: how the server runs a statement, as one tree whatever the
//! server.
//!
//! A plan is either estimated (the planner's guess; the statement does not
//! run) or measured (`EXPLAIN ANALYZE`; the statement runs and the server
//! reports real times and row counts). Each node carries what the server
//! said about it plus [`PlanWarning`]s for the patterns worth a second look.

use dataforge_core::DbKind;
use rust_i18n::t;
use serde_json::{Map, Value};

/// How a plan is obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainMode {
    /// The planner's estimate. The statement does not run.
    Estimate,
    /// The statement runs, and the plan carries real times and row counts.
    Analyze,
}

/// How a server shows plans, which depends on its version as well as its
/// kind: MySQL prints a tree with costs and times from 8.0, older MySQL and
/// MariaDB only JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    Sqlite,
    /// MySQL 8.0.16 and later: `EXPLAIN FORMAT=TREE`, and from 8.0.18
    /// `EXPLAIN ANALYZE`.
    MySqlTree {
        analyze: bool,
        /// `EXPLAIN ANALYZE FORMAT=TREE` is accepted (8.0.21 and later).
        /// Without it a session's `explain_format = JSON` breaks the plan.
        analyze_format: bool,
    },
    /// MySQL before 8.0.16: estimates as JSON only.
    MySqlJson,
    /// `EXPLAIN FORMAT=JSON`, and `ANALYZE FORMAT=JSON` to measure.
    MariaDb,
}

impl Dialect {
    /// The dialect of a server of `kind` that reported `server_version`. A
    /// MariaDB server saved as MySQL is still MariaDB.
    pub fn of(kind: DbKind, server_version: &str) -> Self {
        match kind {
            DbKind::Postgres => Dialect::Postgres,
            DbKind::Sqlite => Dialect::Sqlite,
            DbKind::MySql | DbKind::MariaDb => {
                if kind == DbKind::MariaDb
                    || server_version.to_ascii_lowercase().contains("mariadb")
                {
                    return Dialect::MariaDb;
                }
                let version = version_numbers(server_version);
                if version >= (8, 0, 16) {
                    Dialect::MySqlTree {
                        analyze: version >= (8, 0, 18),
                        analyze_format: version >= (8, 0, 21),
                    }
                } else {
                    Dialect::MySqlJson
                }
            }
        }
    }

    /// Whether the server can show plans in `mode`.
    pub fn supports(self, mode: ExplainMode) -> bool {
        match self {
            Dialect::Postgres | Dialect::MariaDb => true,
            Dialect::MySqlTree { analyze, .. } => mode == ExplainMode::Estimate || analyze,
            Dialect::Sqlite | Dialect::MySqlJson => mode == ExplainMode::Estimate,
        }
    }

    /// The statement that asks for `sql`'s plan, or `None` when the server
    /// cannot give one that way.
    pub(crate) fn explain_sql(self, mode: ExplainMode, sql: &str) -> Option<String> {
        if !self.supports(mode) {
            return None;
        }
        Some(match (self, mode) {
            (Dialect::Postgres, ExplainMode::Estimate) => format!("EXPLAIN (FORMAT JSON) {sql}"),
            (Dialect::Postgres, ExplainMode::Analyze) => {
                format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}")
            }
            (Dialect::Sqlite, _) => format!("EXPLAIN QUERY PLAN {sql}"),
            (Dialect::MySqlTree { .. }, ExplainMode::Estimate) => {
                format!("EXPLAIN FORMAT=TREE {sql}")
            }
            (
                Dialect::MySqlTree {
                    analyze_format: true,
                    ..
                },
                ExplainMode::Analyze,
            ) => format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"),
            (Dialect::MySqlTree { .. }, ExplainMode::Analyze) => format!("EXPLAIN ANALYZE {sql}"),
            (Dialect::MySqlJson | Dialect::MariaDb, ExplainMode::Estimate) => {
                format!("EXPLAIN FORMAT=JSON {sql}")
            }
            (Dialect::MariaDb, ExplainMode::Analyze) => format!("ANALYZE FORMAT=JSON {sql}"),
            (Dialect::MySqlJson, ExplainMode::Analyze) => return None,
        })
    }
}

/// The leading `major.minor.patch` of a version string. MariaDB once
/// reported itself as `5.5.5-10.6.12-MariaDB` to old clients; the real
/// version follows that prefix.
fn version_numbers(version: &str) -> (u32, u32, u32) {
    let version = version.strip_prefix("5.5.5-").unwrap_or(version);
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// A full table scan reading at least this many rows is flagged.
const FULL_SCAN_ROWS: f64 = 10_000.;
/// Estimated and actual rows this many times apart are flagged…
const MISESTIMATE_FACTOR: f64 = 10.;
/// …when they are also at least this many rows apart.
const MISESTIMATE_ROWS: f64 = 100.;

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Top-level steps, in order. Postgres has one; SQLite may have several.
    pub roots: Vec<PlanNode>,
    /// The statement ran: nodes carry actual times and rows.
    pub analyzed: bool,
    pub planning_ms: Option<f64>,
    pub execution_ms: Option<f64>,
    /// What the server printed, to copy elsewhere.
    pub raw: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlanNode {
    /// What the step does, e.g. `Hash Left Join` or `SCAN`.
    pub operation: String,
    /// The table (and alias), CTE, or function it reads.
    pub relation: Option<String>,
    pub index: Option<String>,
    /// Rows the planner expects per loop.
    pub est_rows: Option<f64>,
    /// The planner's cost of this step and everything under it.
    pub est_cost: Option<f64>,
    /// Rows produced per loop.
    pub actual_rows: Option<f64>,
    /// Time spent in this step and everything under it, over all loops.
    pub actual_ms: Option<f64>,
    pub loops: Option<u64>,
    /// Everything else the server said, most useful first.
    pub details: Vec<(String, String)>,
    pub warnings: Vec<PlanWarning>,
    pub children: Vec<PlanNode>,
}

/// A pattern in a plan that often explains a slow statement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlanWarning {
    /// Reads a whole table instead of using an index.
    FullScan,
    /// The planner's row estimate was far off, so it may have picked the
    /// wrong plan.
    RowMisestimate { estimated: f64, actual: f64 },
    /// Sorting did not fit in memory and spilled to disk.
    SortOnDisk,
    /// SQLite sorts or groups with a temporary B-tree: no index gives the
    /// order.
    TempBTree,
    /// MySQL sorts rows itself (filesort): no index gives the order.
    Filesort,
    /// MySQL builds a temporary table to group, deduplicate, or sort.
    TempTable,
}

impl PlanNode {
    /// Time spent in this step alone, over all loops. Parallel workers and
    /// shared subplans can make the children add up to more than their
    /// parent; that leaves the parent zero.
    pub fn self_ms(&self) -> Option<f64> {
        let total = self.actual_ms?;
        let children: f64 = self.children.iter().filter_map(|c| c.actual_ms).sum();
        Some((total - children).max(0.))
    }

    /// The planner's cost of this step alone.
    pub fn self_cost(&self) -> Option<f64> {
        let total = self.est_cost?;
        let children: f64 = self.children.iter().filter_map(|c| c.est_cost).sum();
        Some((total - children).max(0.))
    }
}

impl Plan {
    /// What `node` costs on its own: time when the plan was measured, else
    /// the planner's cost.
    pub fn weight(&self, node: &PlanNode) -> Option<f64> {
        if self.analyzed {
            node.self_ms()
        } else {
            node.self_cost()
        }
    }

    /// The weight of every node together.
    pub fn total_weight(&self) -> f64 {
        let mut total = 0.;
        self.walk(&mut |_, node| total += self.weight(node).unwrap_or(0.));
        total
    }

    /// Visit every node, parents before children, with its path of child
    /// indexes from the roots.
    pub fn walk(&self, f: &mut dyn FnMut(&[usize], &PlanNode)) {
        fn visit(path: &mut Vec<usize>, node: &PlanNode, f: &mut dyn FnMut(&[usize], &PlanNode)) {
            f(path, node);
            for (ix, child) in node.children.iter().enumerate() {
                path.push(ix);
                visit(path, child, f);
                path.pop();
            }
        }
        let mut path = Vec::new();
        for (ix, root) in self.roots.iter().enumerate() {
            path.push(ix);
            visit(&mut path, root, f);
            path.pop();
        }
    }

    pub fn node(&self, path: &[usize]) -> Option<&PlanNode> {
        let (first, rest) = path.split_first()?;
        rest.iter()
            .try_fold(self.roots.get(*first)?, |node, ix| node.children.get(*ix))
    }

    /// The path of the node with the largest weight, or of the first
    /// warning when no node has one, or of the first root.
    pub fn heaviest(&self) -> Option<Vec<usize>> {
        let mut best: Option<(f64, Vec<usize>)> = None;
        let mut warned: Option<Vec<usize>> = None;
        self.walk(&mut |path, node| {
            if let Some(weight) = self.weight(node)
                && best.as_ref().is_none_or(|(w, _)| weight > *w)
            {
                best = Some((weight, path.to_vec()));
            }
            if warned.is_none() && !node.warnings.is_empty() {
                warned = Some(path.to_vec());
            }
        });
        best.filter(|(weight, _)| *weight > 0.)
            .map(|(_, path)| path)
            .or(warned)
            .or_else(|| (!self.roots.is_empty()).then(|| vec![0]))
    }

    pub fn warning_count(&self) -> usize {
        let mut count = 0;
        self.walk(&mut |_, node| count += node.warnings.len());
        count
    }
}

// ---------------------------------------------------------------- Postgres

/// Keys shown first, in this order; the rest follow by name.
const PG_DETAILS: &[&str] = &[
    "Parent Relationship",
    "Subplan Name",
    "Index Cond",
    "Recheck Cond",
    "Filter",
    "Join Filter",
    "Hash Cond",
    "Merge Cond",
    "Rows Removed by Filter",
    "Rows Removed by Join Filter",
    "Rows Removed by Index Recheck",
    "Sort Key",
    "Presorted Key",
    "Group Key",
    "Sort Method",
    "Sort Space Used",
    "Sort Space Type",
    "Hash Buckets",
    "Hash Batches",
    "Peak Memory Usage",
    "Heap Fetches",
    "Workers Planned",
    "Workers Launched",
    "Startup Cost",
    "Actual Startup Time",
    "Plan Width",
];

/// Keys a node holds in its own fields, or that only shape the tree.
const PG_HIDDEN: &[&str] = &[
    "Node Type",
    "Plans",
    "Relation Name",
    "Alias",
    "Index Name",
    "Total Cost",
    "Plan Rows",
    "Actual Total Time",
    "Actual Rows",
    "Actual Loops",
];

/// Read the output of `EXPLAIN (FORMAT JSON)`.
pub(crate) fn parse_postgres(raw: &str, analyzed: bool) -> Result<Plan, String> {
    let value: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    let top = value
        .as_array()
        .and_then(|plans| plans.first())
        .and_then(Value::as_object)
        .ok_or_else(|| t!("plan.unexpected_json").into_owned())?;
    let root = top
        .get("Plan")
        .and_then(Value::as_object)
        .ok_or_else(|| t!("plan.missing", name = "Plan").into_owned())?;
    Ok(Plan {
        roots: vec![pg_node(root, analyzed, false)],
        analyzed,
        planning_ms: top.get("Planning Time").and_then(Value::as_f64),
        execution_ms: top.get("Execution Time").and_then(Value::as_f64),
        raw: raw.to_owned(),
    })
}

fn pg_node(fields: &Map<String, Value>, analyzed: bool, under_limit: bool) -> PlanNode {
    let text = |key: &str| fields.get(key).and_then(Value::as_str);
    let number = |key: &str| fields.get(key).and_then(Value::as_f64);

    let node_type = text("Node Type").unwrap_or("?");
    let operation = pg_operation(
        node_type,
        text("Join Type"),
        text("Strategy"),
        text("Scan Direction"),
    );
    let named = text("Relation Name")
        .or(text("CTE Name"))
        .or(text("Function Name"));
    let relation = match (named, text("Alias")) {
        (Some(name), Some(alias)) if alias != name => Some(format!("{name} {alias}")),
        (Some(name), _) => Some(name.to_owned()),
        (None, alias) => alias.map(str::to_owned),
    };

    let loops = number("Actual Loops").map(|n| n as u64);
    let actual_rows = number("Actual Rows").filter(|_| analyzed);
    let actual_ms = number("Actual Total Time")
        .filter(|_| analyzed)
        .map(|ms| ms * loops.unwrap_or(1) as f64);
    let est_rows = number("Plan Rows");

    let mut warnings = Vec::new();
    if node_type == "Seq Scan" {
        let read = match (actual_rows, loops) {
            (Some(rows), Some(loops)) => {
                (rows + number("Rows Removed by Filter").unwrap_or(0.)) * loops as f64
            }
            _ => est_rows.unwrap_or(0.),
        };
        if read >= FULL_SCAN_ROWS {
            warnings.push(PlanWarning::FullScan);
        }
    }
    if let (Some(estimated), Some(actual)) = (est_rows, actual_rows)
        && loops.is_some_and(|n| n > 0)
        && misestimated(estimated, actual)
        // A Limit stops its input early, so fewer rows than planned is
        // expected below one.
        && !(under_limit && actual < estimated)
    {
        warnings.push(PlanWarning::RowMisestimate { estimated, actual });
    }
    if text("Sort Space Type") == Some("Disk") {
        warnings.push(PlanWarning::SortOnDisk);
    }

    let under_limit = under_limit || node_type == "Limit";
    let children = fields
        .get("Plans")
        .and_then(Value::as_array)
        .map(|plans| {
            plans
                .iter()
                .filter_map(Value::as_object)
                .map(|child| pg_node(child, analyzed, under_limit))
                .collect()
        })
        .unwrap_or_default();

    PlanNode {
        operation,
        relation,
        index: text("Index Name").map(str::to_owned),
        est_rows,
        est_cost: number("Total Cost"),
        actual_rows,
        actual_ms,
        loops: loops.filter(|_| analyzed),
        details: pg_details(fields),
        warnings,
        children,
    }
}

/// The name Postgres' text format gives a node.
fn pg_operation(
    node_type: &str,
    join_type: Option<&str>,
    strategy: Option<&str>,
    direction: Option<&str>,
) -> String {
    let mut name = match (node_type, strategy) {
        ("Aggregate", Some("Sorted")) => "GroupAggregate".to_owned(),
        ("Aggregate", Some("Hashed")) => "HashAggregate".to_owned(),
        ("Aggregate", Some("Mixed")) => "MixedAggregate".to_owned(),
        ("SetOp", Some("Hashed")) => "HashSetOp".to_owned(),
        _ => node_type.to_owned(),
    };
    if let Some(join) = join_type.filter(|join| *join != "Inner") {
        name = match name.strip_suffix(" Join") {
            Some(stem) => format!("{stem} {join} Join"),
            None => format!("{name} {join} Join"),
        };
    }
    if direction == Some("Backward") {
        name.push_str(" Backward");
    }
    name
}

fn pg_details(fields: &Map<String, Value>) -> Vec<(String, String)> {
    let shown = |key: &str, value: &Value| {
        !PG_HIDDEN.contains(&key)
            && !matches!(value, Value::Null | Value::Bool(false))
            && !(key.ends_with(" Blocks") && value.as_f64() == Some(0.))
            && !(value.as_array().is_some_and(Vec::is_empty))
    };
    let mut details: Vec<(String, String)> = PG_DETAILS
        .iter()
        .filter_map(|key| {
            let value = fields.get(*key)?;
            shown(key, value).then(|| ((*key).to_owned(), json_text(value)))
        })
        .collect();
    // `Map` keeps keys sorted, so the rest come by name.
    for (key, value) in fields {
        if !PG_DETAILS.contains(&key.as_str()) && shown(key, value) {
            details.push((key.clone(), json_text(value)));
        }
    }
    details
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(json_text).collect::<Vec<_>>().join(", "),
        // Whole numbers print without the `.0` JSON floats carry.
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0. && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

fn misestimated(estimated: f64, actual: f64) -> bool {
    let (low, high) = if estimated < actual {
        (estimated, actual)
    } else {
        (actual, estimated)
    };
    high - low >= MISESTIMATE_ROWS && high / low.max(1.) >= MISESTIMATE_FACTOR
}

// ------------------------------------------------------------------ SQLite

/// One row of `EXPLAIN QUERY PLAN`: its id, its parent's id (0 at the top),
/// and what it says.
pub(crate) struct SqliteStep {
    pub id: i64,
    pub parent: i64,
    pub detail: String,
}

/// Build the tree `EXPLAIN QUERY PLAN` describes row by row.
pub(crate) fn parse_sqlite(steps: &[SqliteStep]) -> Plan {
    // Names that stand for subqueries, not tables, when scanned.
    let subqueries: Vec<&str> = steps
        .iter()
        .filter_map(|step| {
            step.detail
                .strip_prefix("CO-ROUTINE ")
                .or_else(|| step.detail.strip_prefix("MATERIALIZE "))
        })
        .collect();

    fn build(steps: &[SqliteStep], parent: i64, subqueries: &[&str]) -> Vec<PlanNode> {
        steps
            .iter()
            // A row naming itself as its parent would loop forever.
            .filter(|step| step.parent == parent && step.id != parent)
            .map(|step| {
                let mut node = sqlite_node(&step.detail, subqueries);
                node.children = build(steps, step.id, subqueries);
                node
            })
            .collect()
    }
    let roots = build(steps, 0, &subqueries);
    let mut raw = String::from("QUERY PLAN\n");
    sqlite_text(&roots, "", &mut raw);
    Plan {
        roots,
        analyzed: false,
        planning_ms: None,
        execution_ms: None,
        raw,
    }
}

fn sqlite_node(detail: &str, subqueries: &[&str]) -> PlanNode {
    let mut node = PlanNode {
        operation: detail.to_owned(),
        details: vec![("Detail".into(), detail.to_owned())],
        ..PlanNode::default()
    };
    if detail.starts_with("USE TEMP B-TREE") {
        node.warnings.push(PlanWarning::TempBTree);
        return node;
    }
    let mut words = detail.split(' ');
    let verb = words.next().unwrap_or_default();
    if !matches!(verb, "SCAN" | "SEARCH") || detail == "SCAN CONSTANT ROW" {
        return node;
    }
    let Some(relation) = words.next() else {
        return node;
    };
    node.operation = verb.to_owned();
    node.relation = Some(relation.to_owned());
    let rest: Vec<&str> = words.collect();
    if let Some(at) = rest.iter().position(|w| *w == "INDEX") {
        node.index = rest.get(at + 1).map(|name| (*name).to_owned());
    } else if detail.contains("USING INTEGER PRIMARY KEY") {
        node.index = Some("INTEGER PRIMARY KEY".into());
    }
    if verb == "SCAN"
        && node.index.is_none()
        && !detail.contains("VIRTUAL TABLE")
        && !subqueries.contains(&relation)
    {
        node.warnings.push(PlanWarning::FullScan);
    }
    node
}

/// The tree as the `sqlite3` shell draws it.
fn sqlite_text(nodes: &[PlanNode], indent: &str, out: &mut String) {
    for (ix, node) in nodes.iter().enumerate() {
        let last = ix + 1 == nodes.len();
        let detail = node
            .details
            .first()
            .map_or(node.operation.as_str(), |(_, d)| d.as_str());
        out.push_str(indent);
        out.push_str(if last { "`--" } else { "|--" });
        out.push_str(detail);
        out.push('\n');
        let deeper = format!("{indent}{}", if last { "   " } else { "|  " });
        sqlite_text(&node.children, &deeper, out);
    }
}

// ------------------------------------------------------------ MySQL tree

/// Read MySQL's `EXPLAIN FORMAT=TREE` or `EXPLAIN ANALYZE`: one step per
/// line, `-> ` after four spaces per level, measures in parentheses after.
pub(crate) fn parse_mysql_tree(raw: &str, analyzed: bool) -> Result<Plan, String> {
    // Steps with their depth, in order.
    let mut steps: Vec<(usize, PlanNode)> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let Some(step) = trimmed.strip_prefix("-> ") else {
            // A long condition can wrap onto lines of its own.
            if let Some((_, node)) = steps.last_mut()
                && !trimmed.is_empty()
                && let Some((_, detail)) = node.details.first_mut()
            {
                detail.push(' ');
                detail.push_str(trimmed);
            }
            continue;
        };
        let depth = (line.len() - trimmed.len()) / 4;
        steps.push((depth, mysql_tree_node(step, analyzed)));
    }
    if steps.is_empty() {
        return Err(t!("plan.no_steps").into_owned());
    }

    fn build(
        steps: &mut std::iter::Peekable<std::vec::IntoIter<(usize, PlanNode)>>,
        depth: usize,
    ) -> Vec<PlanNode> {
        let mut nodes = Vec::new();
        while let Some((next, _)) = steps.peek() {
            if *next < depth {
                break;
            }
            let (here, mut node) = steps.next().unwrap();
            node.children = build(steps, here + 1);
            nodes.push(node);
        }
        nodes
    }
    let mut steps = steps.into_iter().peekable();
    let mut roots = build(&mut steps, 0);
    for root in &mut roots {
        mysql_tree_warnings(root, false);
    }
    let execution_ms = if analyzed {
        roots
            .iter()
            .filter_map(|root| root.actual_ms)
            .reduce(f64::max)
    } else {
        None
    };
    Ok(Plan {
        roots,
        analyzed,
        planning_ms: None,
        execution_ms,
        raw: raw.to_owned(),
    })
}

fn mysql_tree_node(step: &str, analyzed: bool) -> PlanNode {
    let mut node = PlanNode::default();
    // Measures come last, each in its own parentheses.
    let mut text = step.trim_end();
    while text.ends_with(')') {
        let Some(open) = text.rfind('(') else { break };
        let inside = &text[open + 1..text.len() - 1];
        if inside == "never executed" {
            if analyzed {
                node.actual_rows = Some(0.);
                node.actual_ms = Some(0.);
                node.loops = Some(0);
            }
        } else if let Some(actual) = inside.strip_prefix("actual time=") {
            let fields = measures(actual);
            let loops = fields.get("loops").map_or(1., |n| *n);
            node.loops = Some(loops as u64);
            node.actual_rows = fields.get("rows").copied();
            node.actual_ms = fields.get("time").map(|ms| ms * loops);
        } else if inside.starts_with("cost=") || inside.starts_with("rows=") {
            let fields = measures(inside);
            node.est_cost = fields.get("cost").copied();
            node.est_rows = fields.get("rows").copied();
        } else {
            break;
        }
        text = text[..open].trim_end();
    }
    if !analyzed {
        node.actual_rows = None;
        node.actual_ms = None;
        node.loops = None;
    }

    node.details.push(("Detail".into(), text.to_owned()));
    // `Index lookup on i using fk (product_id=p.id)`: the operation, then
    // the table and index it reads.
    if let Some((operation, rest)) = text.split_once(" on ") {
        node.operation = operation.to_owned();
        let mut words = rest.split(' ');
        node.relation = words.next().map(str::to_owned);
        if words.next() == Some("using") {
            node.index = words.next().map(str::to_owned);
        }
    } else if let Some((operation, _)) = text.split_once(": ") {
        // `Filter: (…)`, `Sort: …`, `Limit: 5 row(s)`.
        node.operation = operation.to_owned();
    } else if let Some((operation, _)) = text.split_once(" (") {
        // `Inner hash join (o.user_id = u.id)`, `Select #2 (subquery …)`.
        node.operation = operation.to_owned();
    } else {
        node.operation = text.to_owned();
    }
    node
}

/// `time=0.025..0.0305 rows=2 loops=1` or `cost=2.16..3.42 rows=2` as
/// numbers; a range keeps its end, the total.
fn measures(text: &str) -> std::collections::HashMap<&str, f64> {
    let text = text.strip_prefix("actual ").unwrap_or(text);
    let text = text.strip_prefix("actual time=").map_or(text, |rest| rest);
    let mut fields = std::collections::HashMap::new();
    for (ix, part) in text.split_whitespace().enumerate() {
        let (key, value) = match part.split_once('=') {
            Some(pair) => pair,
            // The first part of `actual time=…` arrives without its key.
            None if ix == 0 => ("time", part),
            None => continue,
        };
        let value = value.rsplit("..").next().unwrap_or(value);
        if let Ok(number) = value.parse::<f64>() {
            fields.insert(key, number);
        }
    }
    fields
}

fn mysql_tree_warnings(node: &mut PlanNode, under_limit: bool) {
    let detail = node
        .details
        .first()
        .map(|(_, d)| d.to_ascii_lowercase())
        .unwrap_or_default();
    let temporary = node.relation.as_deref().is_some_and(|r| r.starts_with('<'));
    if node.operation == "Table scan" && !temporary {
        let read = match (node.actual_rows, node.loops) {
            (Some(rows), Some(loops)) => rows * loops as f64,
            _ => node.est_rows.unwrap_or(0.),
        };
        if read >= FULL_SCAN_ROWS {
            node.warnings.push(PlanWarning::FullScan);
        }
    }
    if let (Some(estimated), Some(actual)) = (node.est_rows, node.actual_rows)
        && node.loops.is_some_and(|n| n > 0)
        && misestimated(estimated, actual)
        && !(under_limit && actual < estimated)
    {
        node.warnings
            .push(PlanWarning::RowMisestimate { estimated, actual });
    }
    if node.operation == "Sort" {
        node.warnings.push(PlanWarning::Filesort);
    }
    if detail.contains("temporary table") && !detail.starts_with("table scan on") {
        node.warnings.push(PlanWarning::TempTable);
    }
    let under_limit = under_limit || node.operation == "Limit";
    for child in &mut node.children {
        mysql_tree_warnings(child, under_limit);
    }
}

// ------------------------------------------------------------ MySQL JSON

/// Read `EXPLAIN FORMAT=JSON` from MySQL before 8.0.16 or MariaDB, and
/// MariaDB's `ANALYZE FORMAT=JSON`. Steps nest as objects under keys such
/// as `query_block`, `nested_loop`, and `table`; the rest are the step's
/// details. Measured times are MariaDB's `r_*` fields.
pub(crate) fn parse_mysql_json(raw: &str, analyzed: bool) -> Result<Plan, String> {
    let value: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    let top = value
        .as_object()
        .ok_or_else(|| t!("plan.unexpected_json").into_owned())?;
    let block = top
        .get("query_block")
        .and_then(Value::as_object)
        .ok_or_else(|| t!("plan.missing", name = "query_block").into_owned())?;
    let root = json_step("query_block", block, analyzed, false);
    let planning_ms = top
        .get("query_optimization")
        .and_then(|q| q.get("r_total_time_ms"))
        .and_then(Value::as_f64)
        .filter(|_| analyzed);
    let execution_ms = root.actual_ms;
    Ok(Plan {
        roots: vec![root],
        analyzed,
        planning_ms,
        execution_ms,
        raw: raw.to_owned(),
    })
}

/// Keys that hold a step's measures, or nothing worth listing.
const JSON_HIDDEN: &[&str] = &[
    "table_name",
    "key",
    "rows",
    "rows_examined_per_scan",
    "cost",
    "r_rows",
    "r_loops",
    "r_table_time_ms",
    "r_other_time_ms",
    "r_total_time_ms",
    "r_engine_stats",
    "used_columns",
];

/// Keys under which the same kind of step repeats, in an array.
const JSON_LISTS: &[&str] = &[
    "nested_loop",
    "query_specifications",
    "subqueries",
    "attached_subqueries",
    "optimized_away_subqueries",
    "order_by_subqueries",
    "group_by_subqueries",
    "having_subqueries",
    "select_list_subqueries",
    "update_value_subqueries",
];

fn json_step(
    key: &str,
    fields: &Map<String, Value>,
    analyzed: bool,
    under_limit: bool,
) -> PlanNode {
    let number = |key: &str| {
        fields.get(key).and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
    };
    let mut node = PlanNode {
        operation: json_operation(key, fields),
        ..PlanNode::default()
    };
    let under_limit = under_limit || fields.contains_key("r_limit") || fields.contains_key("limit");

    let mut children = Vec::new();
    for (name, value) in fields {
        match value {
            Value::Object(inner) if name == "cost_info" => {
                for (cost, value) in inner {
                    node.details
                        .push((format!("cost_info.{cost}"), json_text(value)));
                }
            }
            Value::Object(inner) if !JSON_HIDDEN.contains(&name.as_str()) => {
                children.push(json_step(name, inner, analyzed, under_limit));
            }
            Value::Array(items)
                if JSON_LISTS.contains(&name.as_str()) && items.iter().all(Value::is_object) =>
            {
                let mut listed = Vec::new();
                for item in items.iter().filter_map(Value::as_object) {
                    if name == "nested_loop" {
                        // `{ "table": … }`: only wraps its step.
                        for (inner_name, inner) in item {
                            if let Some(inner) = inner.as_object() {
                                listed.push(json_step(inner_name, inner, analyzed, under_limit));
                            }
                        }
                    } else {
                        // `{ "dependent": true, "query_block": … }`: a step.
                        listed.push(json_step(name, item, analyzed, under_limit));
                    }
                }
                if name == "nested_loop" && listed.len() > 1 {
                    children.push(PlanNode {
                        operation: "Nested loop".into(),
                        children: listed,
                        ..PlanNode::default()
                    });
                } else {
                    children.extend(listed);
                }
            }
            _ if JSON_HIDDEN.contains(&name.as_str()) => {}
            Value::Null => {}
            other => node.details.push((name.clone(), json_text(other))),
        }
    }
    // A step wrapped in a nested loop sums the steps it holds.
    for child in &mut children {
        sum_container(child);
    }
    node.children = children;

    if key == "table" {
        node.relation = fields
            .get("table_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        node.index = fields.get("key").and_then(Value::as_str).map(str::to_owned);
        node.est_rows = number("rows_examined_per_scan").or(number("rows"));
        // MySQL's `prefix_cost` runs along the join order; its own share
        // is reading plus evaluating.
        node.est_cost = match fields.get("cost_info").and_then(Value::as_object) {
            Some(costs) => {
                let part = |key: &str| {
                    costs.get(key).and_then(|v| {
                        v.as_str()
                            .and_then(|t| t.parse::<f64>().ok())
                            .or(v.as_f64())
                    })
                };
                match (part("read_cost"), part("eval_cost")) {
                    (None, None) => None,
                    (read, eval) => Some(read.unwrap_or(0.) + eval.unwrap_or(0.)),
                }
            }
            None => number("cost"),
        };
        if analyzed {
            node.loops = number("r_loops").map(|n| n as u64);
            node.actual_rows = number("r_rows").or(node.loops.filter(|n| *n == 0).map(|_| 0.));
            let own =
                number("r_table_time_ms").unwrap_or(0.) + number("r_other_time_ms").unwrap_or(0.);
            let below: f64 = node.children.iter().filter_map(|c| c.actual_ms).sum();
            node.actual_ms = Some(own + below);
        }
        let read = match (node.actual_rows, node.loops) {
            (Some(rows), Some(loops)) => rows * loops as f64,
            _ => node.est_rows.unwrap_or(0.),
        };
        if fields.get("access_type").and_then(Value::as_str) == Some("ALL")
            && read >= FULL_SCAN_ROWS
        {
            node.warnings.push(PlanWarning::FullScan);
        }
        if let (Some(estimated), Some(actual)) = (node.est_rows, node.actual_rows)
            && node.loops.is_some_and(|n| n > 0)
            && misestimated(estimated, actual)
            && !(under_limit && actual < estimated)
        {
            node.warnings
                .push(PlanWarning::RowMisestimate { estimated, actual });
        }
    } else {
        sum_container(&mut node);
        if analyzed {
            node.loops = number("r_loops").map(|n| n as u64);
            node.actual_rows = number("r_output_rows");
            if let Some(ms) = number("r_total_time_ms") {
                // A query block's time covers everything in it; a sort's is
                // its own.
                let below: f64 = node.children.iter().filter_map(|c| c.actual_ms).sum();
                node.actual_ms = Some(if key == "query_block" {
                    ms.max(below)
                } else {
                    ms + below
                });
            }
        }
    }
    if key == "filesort" || fields.get("using_filesort") == Some(&Value::Bool(true)) {
        node.warnings.push(PlanWarning::Filesort);
    }
    if key == "temporary_table" || fields.get("using_temporary_table") == Some(&Value::Bool(true)) {
        node.warnings.push(PlanWarning::TempTable);
    }
    node
}

/// A step that only holds others costs and takes what they do.
fn sum_container(node: &mut PlanNode) {
    if node.est_cost.is_none() && node.children.iter().any(|c| c.est_cost.is_some()) {
        node.est_cost = Some(node.children.iter().filter_map(|c| c.est_cost).sum());
    }
    if node.actual_ms.is_none() && node.children.iter().any(|c| c.actual_ms.is_some()) {
        node.actual_ms = Some(node.children.iter().filter_map(|c| c.actual_ms).sum());
    }
}

/// A readable name for the step under `key`.
fn json_operation(key: &str, fields: &Map<String, Value>) -> String {
    let named = match key {
        "query_block" => {
            return match fields.get("select_id").and_then(Value::as_u64) {
                Some(id) => format!("Query block #{id}"),
                None => "Query block".into(),
            };
        }
        "table" => {
            let access = fields
                .get("access_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            return match access {
                "ALL" => "Table scan",
                "index" => "Full index scan",
                "range" => "Index range scan",
                "ref" => "Index lookup",
                "eq_ref" => "Unique index lookup",
                "ref_or_null" => "Index lookup or null",
                "index_merge" => "Index merge",
                "fulltext" => "Fulltext search",
                "const" | "system" => "Constant row",
                "unique_subquery" | "index_subquery" => "Subquery index lookup",
                "" => "Table",
                other => other,
            }
            .into();
        }
        "ordering_operation" => "Order",
        "grouping_operation" => "Group",
        "duplicates_removal" => "Distinct",
        "filesort" => "Sort",
        "temporary_table" => "Temporary table",
        "union_result" => "Union",
        "query_specifications" => "Union part",
        "materialized_from_subquery" => "Materialized subquery",
        "materialized" => "Materialize",
        "windowing" => "Window",
        "buffer_result" => "Buffer result",
        "read_sorted_file" => "Read sorted file",
        key if key.ends_with("subqueries") => "Subquery",
        _ => "",
    };
    if !named.is_empty() {
        return named.into();
    }
    // Anything else by its own name: `having_condition` → `Having condition`.
    let mut words = key.replace('_', " ");
    if let Some(first) = words.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG_ANALYZED: &str = r#"[
      {
        "Plan": {
          "Node Type": "Limit",
          "Startup Cost": 0.27, "Total Cost": 1.42, "Plan Rows": 5, "Plan Width": 398,
          "Actual Startup Time": 0.017, "Actual Total Time": 0.021,
          "Actual Rows": 5, "Actual Loops": 1,
          "Shared Hit Blocks": 5, "Shared Read Blocks": 0,
          "Plans": [
            {
              "Node Type": "Nested Loop", "Parent Relationship": "Outer",
              "Join Type": "Left", "Parallel Aware": false,
              "Startup Cost": 0.27, "Total Cost": 80.76, "Plan Rows": 352, "Plan Width": 398,
              "Actual Startup Time": 0.016, "Actual Total Time": 0.020,
              "Actual Rows": 5, "Actual Loops": 1,
              "Join Filter": "(c.relnamespace = n.oid)",
              "Plans": [
                {
                  "Node Type": "Index Scan", "Parent Relationship": "Outer",
                  "Scan Direction": "Backward", "Index Name": "pg_class_oid_index",
                  "Relation Name": "pg_class", "Alias": "c",
                  "Startup Cost": 0.27, "Total Cost": 61.76, "Plan Rows": 352, "Plan Width": 273,
                  "Actual Startup Time": 0.008, "Actual Total Time": 0.009,
                  "Actual Rows": 5, "Actual Loops": 1,
                  "Filter": "(relname ~~ 'pg%'::text)", "Rows Removed by Filter": 0
                },
                {
                  "Node Type": "Seq Scan", "Parent Relationship": "Inner",
                  "Relation Name": "pg_namespace", "Alias": "pg_namespace",
                  "Startup Cost": 0.00, "Total Cost": 1.04, "Plan Rows": 4, "Plan Width": 125,
                  "Actual Startup Time": 0.001, "Actual Total Time": 0.002,
                  "Actual Rows": 3000, "Actual Loops": 5,
                  "Rows Removed by Filter": 1
                }
              ]
            }
          ]
        },
        "Planning Time": 0.781,
        "Triggers": [],
        "Execution Time": 0.062
      }
    ]"#;

    #[test]
    fn postgres_plans_become_trees() {
        let plan = parse_postgres(PG_ANALYZED, true).unwrap();
        assert_eq!(plan.planning_ms, Some(0.781));
        assert_eq!(plan.execution_ms, Some(0.062));
        let limit = &plan.roots[0];
        assert_eq!(limit.operation, "Limit");
        let join = &limit.children[0];
        assert_eq!(join.operation, "Nested Loop Left Join");
        let index = &join.children[0];
        assert_eq!(index.operation, "Index Scan Backward");
        assert_eq!(index.relation.as_deref(), Some("pg_class c"));
        assert_eq!(index.index.as_deref(), Some("pg_class_oid_index"));
        let seq = &join.children[1];
        assert_eq!(seq.relation.as_deref(), Some("pg_namespace"));
        // Times are per loop on the server; nodes hold the total.
        assert_eq!(seq.loops, Some(5));
        assert!((seq.actual_ms.unwrap() - 0.010).abs() < 1e-9);
        // Details: the useful keys first, zero counters and hidden keys gone.
        assert_eq!(index.details[0].0, "Parent Relationship");
        assert_eq!(
            index.details[1],
            ("Filter".into(), "(relname ~~ 'pg%'::text)".into())
        );
        assert!(
            limit
                .details
                .iter()
                .any(|(k, v)| k == "Shared Hit Blocks" && v == "5")
        );
        assert!(!limit.details.iter().any(|(k, _)| k == "Shared Read Blocks"));
        assert!(!join.details.iter().any(|(k, _)| k == "Parallel Aware"));
        assert!(!index.details.iter().any(|(k, _)| k == "Relation Name"));
    }

    #[test]
    fn postgres_warnings() {
        let plan = parse_postgres(PG_ANALYZED, true).unwrap();
        let join = &plan.roots[0].children[0];
        // 3,001 rows read on each of 5 loops.
        let seq = &join.children[1];
        assert!(seq.warnings.contains(&PlanWarning::FullScan));
        // 4 planned, 3,000 found: far off, though under a Limit.
        assert!(seq.warnings.contains(&PlanWarning::RowMisestimate {
            estimated: 4.,
            actual: 3000.
        }));
        // 352 planned, 5 found, but a Limit stopped it early.
        assert!(join.warnings.is_empty());
        assert_eq!(plan.warning_count(), 2);
    }

    #[test]
    fn estimates_carry_no_actuals() {
        let plan = parse_postgres(PG_ANALYZED, false).unwrap();
        let limit = &plan.roots[0];
        assert_eq!(limit.actual_ms, None);
        assert_eq!(limit.loops, None);
        assert!(!plan.analyzed);
        // By cost the index scan (61.76) outweighs the join's own 17.96.
        assert_eq!(plan.heaviest(), Some(vec![0, 0, 0]));
        assert!((plan.roots[0].children[0].self_cost().unwrap() - 17.96).abs() < 1e-9);
    }

    #[test]
    fn weights_are_self_times() {
        let plan = parse_postgres(PG_ANALYZED, true).unwrap();
        let join = &plan.roots[0].children[0];
        // 0.020 less 0.009 and 0.010.
        assert!((join.self_ms().unwrap() - 0.001).abs() < 1e-9);
        assert_eq!(plan.heaviest(), Some(vec![0, 0, 1]));
        assert!((plan.total_weight() - 0.021).abs() < 1e-9);
        assert_eq!(plan.node(&[0, 0, 1]).unwrap().operation, "Seq Scan");
        assert_eq!(plan.node(&[0, 3]), None);
    }

    #[test]
    fn postgres_operation_names() {
        assert_eq!(
            pg_operation("Hash Join", Some("Anti"), None, None),
            "Hash Anti Join"
        );
        assert_eq!(
            pg_operation("Aggregate", None, Some("Hashed"), None),
            "HashAggregate"
        );
        assert_eq!(
            pg_operation("Hash Join", Some("Inner"), None, None),
            "Hash Join"
        );
        assert!(parse_postgres("not json", false).is_err());
        assert!(parse_postgres("[]", false).is_err());
    }

    fn step(id: i64, parent: i64, detail: &str) -> SqliteStep {
        SqliteStep {
            id,
            parent,
            detail: detail.into(),
        }
    }

    #[test]
    fn sqlite_plans_become_trees() {
        let plan = parse_sqlite(&[
            step(2, 0, "CO-ROUTINE sq"),
            step(5, 2, "SCAN t"),
            step(9, 0, "SEARCH u USING INDEX u_x (x=?)"),
            step(12, 0, "SCAN sq"),
            step(14, 0, "SCAN v USING COVERING INDEX v_y"),
            step(20, 0, "USE TEMP B-TREE FOR ORDER BY"),
        ]);
        assert_eq!(plan.roots.len(), 5);
        let co = &plan.roots[0];
        assert_eq!(co.operation, "CO-ROUTINE sq");
        assert_eq!(co.children[0].relation.as_deref(), Some("t"));
        assert_eq!(co.children[0].warnings, [PlanWarning::FullScan]);
        let search = &plan.roots[1];
        assert_eq!(search.operation, "SEARCH");
        assert_eq!(search.index.as_deref(), Some("u_x"));
        assert!(search.warnings.is_empty());
        // Scanning the subquery's rows is not a table scan.
        assert!(plan.roots[2].warnings.is_empty());
        assert_eq!(plan.roots[3].index.as_deref(), Some("v_y"));
        assert!(plan.roots[3].warnings.is_empty());
        assert_eq!(plan.roots[4].warnings, [PlanWarning::TempBTree]);
        assert_eq!(
            plan.raw,
            "QUERY PLAN\n|--CO-ROUTINE sq\n|  `--SCAN t\n|--SEARCH u USING INDEX u_x (x=?)\n\
             |--SCAN sq\n|--SCAN v USING COVERING INDEX v_y\n`--USE TEMP B-TREE FOR ORDER BY\n"
        );
        // No costs: the first warning is where to look.
        assert_eq!(plan.heaviest(), Some(vec![0, 0]));
    }

    #[test]
    fn explain_statements() {
        let explain =
            |kind, version, mode| Dialect::of(kind, version).explain_sql(mode, "SELECT 1");
        let pg = DbKind::Postgres;
        let my = DbKind::MySql;
        let (estimate, analyze) = (ExplainMode::Estimate, ExplainMode::Analyze);
        assert_eq!(
            explain(pg, "17.2", analyze).as_deref(),
            Some("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) SELECT 1")
        );
        assert_eq!(
            explain(DbKind::Sqlite, "3.46.0", estimate).as_deref(),
            Some("EXPLAIN QUERY PLAN SELECT 1")
        );
        assert_eq!(explain(DbKind::Sqlite, "3.46.0", analyze), None);

        assert_eq!(
            explain(my, "8.4.13", estimate).as_deref(),
            Some("EXPLAIN FORMAT=TREE SELECT 1")
        );
        assert_eq!(
            explain(my, "8.4.13", analyze).as_deref(),
            Some("EXPLAIN ANALYZE FORMAT=TREE SELECT 1")
        );
        assert_eq!(
            explain(my, "8.0.19", analyze).as_deref(),
            Some("EXPLAIN ANALYZE SELECT 1")
        );
        assert_eq!(explain(my, "8.0.17", analyze), None);
        assert_eq!(
            explain(my, "5.7.44-log", estimate).as_deref(),
            Some("EXPLAIN FORMAT=JSON SELECT 1")
        );
        assert_eq!(explain(my, "5.7.44-log", analyze), None);

        // MariaDB, whether saved as MariaDB or as MySQL.
        for (kind, version) in [
            (DbKind::MariaDb, "10.6.18"),
            (my, "11.8.10-MariaDB-ubu2404"),
            (my, "5.5.5-10.6.12-MariaDB"),
        ] {
            assert_eq!(Dialect::of(kind, version), Dialect::MariaDb);
        }
        assert_eq!(
            explain(DbKind::MariaDb, "10.6.18", analyze).as_deref(),
            Some("ANALYZE FORMAT=JSON SELECT 1")
        );
        assert_eq!(version_numbers("5.5.5-10.6.12-MariaDB"), (10, 6, 12));
        assert_eq!(version_numbers("8.0.36-0ubuntu0.22.04.1"), (8, 0, 36));
    }

    const MYSQL_ANALYZED: &str = "\
-> Limit: 5 row(s)  (actual time=0.262..0.262 rows=0 loops=1)
    -> Sort: `sum(i.quantity)` DESC, limit input to 5 row(s) per chunk  (actual time=0.261..0.261 rows=0 loops=1)
        -> Table scan on <temporary>  (actual time=0.165..0.165 rows=0 loops=1)
            -> Aggregate using temporary table  (actual time=0.164..0.164 rows=0 loops=1)
                -> Nested loop semijoin  (cost=1.05 rows=1) (actual time=0.0813..0.0813 rows=0 loops=1)
                    -> Nested loop inner join  (cost=0.7 rows=1) (actual time=0.0805..0.0805 rows=0 loops=1)
                        -> Filter: (p.`status` = 'active')  (cost=0.35 rows=1) (actual time=0.025..0.0305 rows=2 loops=1)
                            -> Table scan on p  (cost=1012 rows=20000) (actual time=0.0223..0.0269 rows=30000 loops=1)
                        -> Index lookup on i using fk_order_items_product (product_id=p.id)  (cost=0.35 rows=1) (actual time=0.00504..0.00504 rows=0 loops=2)
                    -> Filter: (order_items.quantity > 1)  (cost=0.35 rows=1) (never executed)
                        -> Index lookup on order_items using fk_order_items_product (product_id=p.id)  (cost=0.35 rows=1) (never executed)
";

    #[test]
    fn mysql_trees() {
        let plan = parse_mysql_tree(MYSQL_ANALYZED, true).unwrap();
        assert_eq!(plan.execution_ms, Some(0.262));
        let limit = &plan.roots[0];
        assert_eq!(limit.operation, "Limit");
        let sort = &limit.children[0];
        assert_eq!(sort.operation, "Sort");
        assert_eq!(sort.warnings, [PlanWarning::Filesort]);
        let scan_temp = &sort.children[0];
        assert_eq!(scan_temp.relation.as_deref(), Some("<temporary>"));
        assert!(scan_temp.warnings.is_empty());
        let aggregate = &scan_temp.children[0];
        assert_eq!(aggregate.operation, "Aggregate using temporary table");
        assert_eq!(aggregate.warnings, [PlanWarning::TempTable]);
        let semijoin = &aggregate.children[0];
        assert_eq!(semijoin.est_cost, Some(1.05));
        let join = &semijoin.children[0];
        let filter = &join.children[0];
        assert_eq!(filter.operation, "Filter");
        assert_eq!(filter.details[0].1, "Filter: (p.`status` = 'active')");
        let scan = &filter.children[0];
        assert_eq!(scan.operation, "Table scan");
        assert_eq!(scan.relation.as_deref(), Some("p"));
        assert_eq!(scan.actual_rows, Some(30000.));
        assert!(scan.warnings.contains(&PlanWarning::FullScan));
        let lookup = &join.children[1];
        assert_eq!(lookup.operation, "Index lookup");
        assert_eq!(lookup.index.as_deref(), Some("fk_order_items_product"));
        assert_eq!(lookup.loops, Some(2));
        assert!((lookup.actual_ms.unwrap() - 0.01008).abs() < 1e-9);
        let skipped = &semijoin.children[1];
        assert_eq!(skipped.loops, Some(0));
        assert_eq!(skipped.actual_ms, Some(0.));

        let estimate = parse_mysql_tree(
            "-> Table scan on <union temporary>  (cost=2.16..3.42 rows=2)\n    \
             -> Union materialize with deduplication  (cost=0.9..0.9 rows=2)\n",
            false,
        )
        .unwrap();
        let root = &estimate.roots[0];
        assert_eq!(root.est_cost, Some(3.42));
        assert_eq!(root.actual_ms, None);
        assert_eq!(
            root.children[0].operation,
            "Union materialize with deduplication"
        );
        assert!(parse_mysql_tree("", false).is_err());
    }

    const MARIADB_ANALYZED: &str = r#"{
      "query_optimization": { "r_total_time_ms": 0.142647855 },
      "query_block": {
        "select_id": 1, "cost": 0.01619, "r_loops": 1, "r_total_time_ms": 0.04546379,
        "filesort": {
          "sort_key": "sum(i.quantity) desc", "r_loops": 1, "r_total_time_ms": 0.010636024,
          "r_limit": 5, "r_output_rows": 0,
          "temporary_table": {
            "nested_loop": [
              { "table": {
                  "table_name": "i", "access_type": "ALL", "possible_keys": ["fk_order_items_product"],
                  "loops": 1, "r_loops": 1, "rows": 50000, "r_rows": 49000, "cost": 0.0110178,
                  "r_table_time_ms": 0.011845611, "r_other_time_ms": 0.007674621,
                  "r_engine_stats": { "pages_accessed": 1 }, "filtered": 100
              } },
              { "table": {
                  "table_name": "p", "access_type": "eq_ref", "key": "PRIMARY",
                  "ref": ["shop.i.product_id"], "loops": 1, "r_loops": 0,
                  "rows": 1, "r_rows": null, "cost": 0.00171364,
                  "attached_condition": "p.`status` = 'active'"
              } }
            ]
          }
        },
        "subqueries": [
          { "expression_cache": { "state": "uninitialized" },
            "query_block": { "select_id": 2, "nested_loop": [ { "table": {
              "table_name": "order_items", "access_type": "ref", "key": "fk", "rows": 1, "cost": 0.003
            } } ] } }
        ]
      }
    }"#;

    #[test]
    fn mariadb_json() {
        let plan = parse_mysql_json(MARIADB_ANALYZED, true).unwrap();
        assert_eq!(plan.planning_ms, Some(0.142647855));
        assert_eq!(plan.execution_ms, Some(0.04546379));
        let block = &plan.roots[0];
        assert_eq!(block.operation, "Query block #1");
        let sort = &block.children[0];
        assert_eq!(sort.operation, "Sort");
        assert!(sort.warnings.contains(&PlanWarning::Filesort));
        assert!(
            sort.details
                .iter()
                .any(|(k, v)| k == "sort_key" && v == "sum(i.quantity) desc")
        );
        let temporary = &sort.children[0];
        assert_eq!(temporary.warnings, [PlanWarning::TempTable]);
        let nested = &temporary.children[0];
        assert_eq!(nested.operation, "Nested loop");
        let scan = &nested.children[0];
        assert_eq!(scan.operation, "Table scan");
        assert_eq!(scan.relation.as_deref(), Some("i"));
        assert_eq!(scan.est_rows, Some(50000.));
        assert_eq!(scan.actual_rows, Some(49000.));
        assert_eq!(scan.warnings, [PlanWarning::FullScan]);
        assert!((scan.actual_ms.unwrap() - 0.019520232).abs() < 1e-9);
        assert!(!scan.details.iter().any(|(k, _)| k.starts_with("r_")));
        let lookup = &nested.children[1];
        assert_eq!(lookup.operation, "Unique index lookup");
        assert_eq!(lookup.index.as_deref(), Some("PRIMARY"));
        assert_eq!(lookup.actual_rows, Some(0.));
        // The sort's own time plus what it holds.
        assert!((sort.actual_ms.unwrap() - (0.010636024 + 0.019520232)).abs() < 1e-9);
        // A subquery is a step holding its own query block.
        let subquery = &block.children[1];
        assert_eq!(subquery.operation, "Subquery");
        assert_eq!(
            subquery.children.last().unwrap().operation,
            "Query block #2"
        );
        assert!(plan.total_weight() > 0.);
    }

    #[test]
    fn mysql_json_estimates() {
        let raw = r#"{ "query_block": { "select_id": 1, "cost_info": { "query_cost": "1.05" },
          "ordering_operation": { "using_filesort": true,
            "grouping_operation": { "using_temporary_table": true, "using_filesort": false,
              "nested_loop": [
                { "table": { "table_name": "p", "access_type": "ALL", "rows_examined_per_scan": 20000,
                  "cost_info": { "read_cost": "0.25", "eval_cost": "0.10", "prefix_cost": "0.35" },
                  "used_columns": ["id", "name"], "attached_condition": "(`p`.`status` = 'active')" } },
                { "table": { "table_name": "i", "access_type": "ref", "key": "fk",
                  "rows_examined_per_scan": 1,
                  "cost_info": { "read_cost": "0.25", "eval_cost": "0.10", "prefix_cost": "0.70" },
                  "materialized_from_subquery": { "query_block": { "select_id": 2,
                    "table": { "table_name": "x", "access_type": "index", "rows_examined_per_scan": 3 } } } } }
              ] } } } }"#;
        let plan = parse_mysql_json(raw, false).unwrap();
        assert!(!plan.analyzed);
        let order = &plan.roots[0].children[0];
        assert_eq!(order.operation, "Order");
        assert_eq!(order.warnings, [PlanWarning::Filesort]);
        let group = &order.children[0];
        assert_eq!(group.warnings, [PlanWarning::TempTable]);
        let nested = &group.children[0];
        let scan = &nested.children[0];
        assert_eq!(scan.est_cost, Some(0.35));
        assert_eq!(scan.warnings, [PlanWarning::FullScan]);
        assert!(!scan.details.iter().any(|(k, _)| k == "used_columns"));
        let lookup = &nested.children[1];
        assert_eq!(lookup.children[0].operation, "Materialized subquery");
        assert_eq!(
            lookup.children[0].children[0].children[0].operation,
            "Full index scan"
        );
        // Containers take the cost of what they hold.
        assert!((order.est_cost.unwrap() - 0.70).abs() < 1e-9);
        assert_eq!(plan.heaviest(), Some(vec![0, 0, 0, 0, 0]));
        assert!(parse_mysql_json("[]", false).is_err());
    }
}
