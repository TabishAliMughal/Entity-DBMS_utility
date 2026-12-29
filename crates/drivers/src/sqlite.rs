//! SQLite files and in-memory databases.

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use dbms_core::{
    Admin, Batch, CancelToken, Catalog, Column, DataSet, DbError, Dialect, Driver, Engine, ExecResult, FkAction,
    ForeignKey, Index, IndexColumn, ObjectRef, Plan, QueryOpts, QueryResult, Result, ResultColumn, Row, Schema, Scope,
    ServerInfo, Session, StatKind, Table, Value, View,
};
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions, SqliteRow};
use sqlx::{AssertSqlSafe, Column as _, Executor, Row as _, SqlSafeStr, Sqlite, Statement, TypeInfo, ValueRef};
use tokio::sync::mpsc;

use crate::common::{self, Lease, flag, map_err, number, opt, row_stream, session_query, text};
use crate::sqlite_ddl;

const D: Dialect = Dialect::Sqlite;

/// Runs a catalog query; the SQLite servers reached over HTTP read their schema the same way.
#[async_trait]
pub(crate) trait Fetch: Send + Sync {
    async fn fetch(&self, sql: &str) -> Result<DataSet>;
}

pub struct SqliteDriver {
    pool: SqlitePool,
}

impl SqliteDriver {
    /// Opens `path` (`:memory:` for an in-memory database). A missing file is an error unless `create`.
    pub async fn open(path: &Path, read_only: bool, create: bool, timeout: Duration) -> Result<Self> {
        let memory = path.as_os_str() == ":memory:";
        let options = if memory {
            SqliteConnectOptions::from_str("sqlite::memory:").map_err(map_err)?
        } else {
            SqliteConnectOptions::new().filename(path).read_only(read_only).create_if_missing(create && !read_only)
        };
        let options = options.foreign_keys(true).busy_timeout(timeout);
        // An in-memory database lives in its connection, so there is exactly one and it is never recycled.
        let pool = if memory {
            SqlitePoolOptions::new().max_connections(1).idle_timeout(None).max_lifetime(None)
        } else {
            SqlitePoolOptions::new().max_connections(16)
        };
        let pool = pool.acquire_timeout(timeout).connect_with(options).await.map_err(map_err)?;
        let driver = Self { pool };
        // Fails now, not on the first query, if the file is not a database.
        driver.fetch("PRAGMA schema_version").await?;
        Ok(driver)
    }

    async fn conn(&self) -> Result<PoolConnection<Sqlite>> {
        let mut conn = self.pool.acquire().await.map_err(map_err)?;
        // A dropped stream can leave its cancel handler behind.
        conn.lock_handle().await.map_err(map_err)?.remove_progress_handler();
        Ok(conn)
    }
}

#[async_trait]
impl Fetch for SqliteDriver {
    async fn fetch(&self, sql: &str) -> Result<DataSet> {
        fetch_on(&mut self.conn().await?, sql).await
    }
}

pub(crate) async fn catalog(db: &dyn Fetch, scope: &Scope) -> Result<Catalog> {
    // D1 has no `database_list`.
    let databases = db.fetch("PRAGMA database_list").await.unwrap_or_default();
    let mut schemas = Vec::new();
    let mut names: Vec<String> = databases.rows.iter().map(|r| text(r, 1)).collect();
    if names.is_empty() {
        names.push("main".into());
    }
    for name in names {
        if name != "temp" && scope.schema.as_ref().is_none_or(|s| *s == name) {
            schemas.push(tables_of(db, &name).await?);
        }
    }
    Ok(Catalog { schemas })
}

pub(crate) async fn ddl(db: &dyn Fetch, object: &ObjectRef) -> Result<String> {
    let schema = D.quote(object.schema.as_deref().unwrap_or("main"));
    let name = D.literal(&object.name);
    let set = db
        .fetch(&format!(
            "SELECT sql FROM {schema}.sqlite_schema WHERE sql IS NOT NULL AND (name = {name} \
             OR (tbl_name = {name} AND type IN ('index', 'trigger'))) ORDER BY name <> {name}, type, name"
        ))
        .await?;
    if set.rows.is_empty() {
        return Err(DbError::Other(format!("no object named {}", object.name)));
    }
    Ok(common::column(&set).iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n"))
}

pub(crate) async fn stats(db: &dyn Fetch, kind: StatKind) -> Result<DataSet> {
    match kind {
        StatKind::Sizes => db
            .fetch("SELECT name, SUM(pgsize) AS bytes FROM dbstat GROUP BY name ORDER BY bytes DESC, name")
            .await
            .map_err(|e| DbError::PrerequisiteMissing(format!("the dbstat table: {e}"))),
        StatKind::RowCounts => {
            let tables =
                db.fetch("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'").await?;
            let counts: Vec<String> = common::column(&tables)
                .iter()
                .map(|t| format!("SELECT {} AS name, COUNT(*) AS \"rows\" FROM {}", D.literal(t), D.quote(t)))
                .collect();
            if counts.is_empty() {
                return Ok(DataSet::default());
            }
            db.fetch(&counts.join(" UNION ALL ")).await
        }
        _ => Err(DbError::Unsupported(format!("{kind:?} statistics in SQLite"))),
    }
}

/// One PRAGMA for every object of a kind at once, keyed by the object's name. Thousands of single
/// queries took seconds.
struct Pragma {
    pragma: &'static str,
    schema: String,
    /// `None` when the batch failed, for example on one broken table; each object is then asked alone.
    rows: Option<HashMap<String, Vec<Row>>>,
}

impl Pragma {
    async fn read(db: &dyn Fetch, schema: &str, kind: &str, pragma: &'static str, columns: &str) -> Self {
        let sql = format!(
            "SELECT m.name, {columns} FROM {}.sqlite_schema m, pragma_{pragma}(m.name, {}) p WHERE m.type = '{kind}'",
            D.quote(schema),
            D.literal(schema),
        );
        let rows = db.fetch(&sql).await.ok().map(|set| {
            let mut rows: HashMap<String, Vec<Row>> = HashMap::new();
            for mut row in set.rows {
                let name = text(&row, 0);
                row.remove(0);
                rows.entry(name).or_default().push(row);
            }
            rows
        });
        Self { pragma, schema: D.quote(schema), rows }
    }

    async fn of(&self, db: &dyn Fetch, name: &str) -> Result<Vec<Row>> {
        match &self.rows {
            Some(rows) => Ok(rows.get(name).cloned().unwrap_or_default()),
            None => Ok(db.fetch(&format!("PRAGMA {}.{}({})", self.schema, self.pragma, D.quote(name))).await?.rows),
        }
    }
}

struct Pragmas {
    columns: Pragma,
    indexes: Pragma,
    index_columns: Pragma,
    keys: Pragma,
}

async fn tables_of(db: &dyn Fetch, schema: &str) -> Result<Schema> {
    let mut out = Schema { name: schema.to_owned(), ..Default::default() };
    let q = D.quote(schema);
    let list = db.fetch(&format!("PRAGMA {q}.table_list")).await?;
    let found = db.fetch(&format!("SELECT type, name, tbl_name, sql FROM {q}.sqlite_schema")).await?;
    let mut scripts: HashMap<(String, String), String> = HashMap::new();
    let mut triggers: HashMap<String, Vec<String>> = HashMap::new();
    for row in &found.rows {
        let Some(sql) = opt(row, 3) else { continue };
        if text(row, 0) == "trigger" {
            triggers.entry(text(row, 2)).or_default().push(sql.clone());
        }
        scripts.insert((text(row, 0), text(row, 1)), sql);
    }
    let script = |kind: &str, name: &str| scripts.get(&(kind.to_owned(), name.to_owned())).cloned();
    let batch = async |kind, pragma, columns| Pragma::read(db, schema, kind, pragma, columns).await;
    let batches = Pragmas {
        columns: batch("table", "table_xinfo", r#"p.cid, p.name, p.type, p."notnull", p.dflt_value, p.pk, p.hidden"#)
            .await,
        indexes: batch("table", "index_list", r#"p.seq, p.name, p."unique", p.origin, p.partial"#).await,
        index_columns: batch("index", "index_xinfo", r#"p.seqno, p.cid, p.name, p."desc", p.coll, p.key"#).await,
        keys: batch(
            "table",
            "foreign_key_list",
            r#"p.id, p.seq, p."table", p."from", p."to", p.on_update, p.on_delete"#,
        )
        .await,
    };
    let mut names: Vec<(String, String)> = list
        .rows
        .iter()
        .map(|r| (text(r, 1), text(r, 2)))
        .filter(|(name, kind)| !name.starts_with("sqlite_") && !name.starts_with("_cf_") && kind != "shadow")
        .collect();
    names.sort();
    for (name, kind) in names {
        if kind == "view" {
            // A view over a dropped table still has to be listed, so each is asked alone.
            let info = db.fetch(&format!("PRAGMA {q}.table_xinfo({})", D.quote(&name))).await;
            let columns = info.map(|i| i.rows.iter().map(plain_column).collect()).unwrap_or_default();
            let definition = script("view", &name).unwrap_or_default();
            out.views.push(View { name, columns, definition, materialized: false });
            continue;
        }
        let info = batches.columns.of(db, &name).await?;
        let create = script("table", &name).unwrap_or_default();
        let mut extra = sqlite_ddl::table_extra(&create);
        let mut table = Table {
            schema: (schema != "main").then(|| schema.to_owned()),
            name: name.clone(),
            primary_key_name: extra.primary_key_name.take(),
            checks: std::mem::take(&mut extra.checks),
            options: extra.options.take(),
            rebuild_blockers: std::mem::take(&mut extra.blockers),
            ..Default::default()
        };
        if kind == "virtual" {
            table.rebuild_blockers = vec!["virtual table".into()];
        }
        let mut key: Vec<(u64, String)> = Vec::new();
        // Hidden column 1 belongs to virtual tables.
        for row in info.iter().filter(|r| text(r, 6) != "1") {
            let mut column = plain_column(row);
            if let Some(position) = number(row, 5).filter(|&p| p > 0) {
                key.push((position, column.name.clone()));
            }
            if let Some(more) = extra.columns.iter().find(|c| c.name == column.name) {
                column.collation.clone_from(&more.collation);
                column.generated.clone_from(&more.generated);
                column.auto_increment = more.auto_increment;
            }
            table.columns.push(column);
        }
        key.sort();
        table.primary_key = key.into_iter().map(|(_, name)| name).collect();
        read_indexes(db, &batches, &mut table, &script).await?;
        read_foreign_keys(db, &batches, &mut table, &extra.foreign_key_names).await?;
        table.triggers = triggers.remove(&name).unwrap_or_default();
        out.tables.push(table);
    }
    Ok(out)
}

async fn read_indexes(
    db: &dyn Fetch,
    batches: &Pragmas,
    table: &mut Table,
    script: &(dyn Fn(&str, &str) -> Option<String> + Sync),
) -> Result<()> {
    let list = batches.indexes.of(db, &table.name).await?;
    // seq, name, unique, origin, partial
    for row in list.iter().filter(|r| text(r, 3) != "pk") {
        let name = text(row, 1);
        let columns = batches.index_columns.of(db, &name).await?;
        let mut index = Index { name: name.clone(), unique: flag(row, 2), ..Default::default() };
        let mut expression = false;
        // seqno, cid, name, desc, coll, key
        for part in columns.iter().filter(|r| flag(r, 5)) {
            let Some(column) = opt(part, 2) else {
                expression = true;
                continue;
            };
            let own = table.columns.iter().find(|c| c.name == column).and_then(|c| c.collation.clone());
            if !text(part, 4).eq_ignore_ascii_case(own.as_deref().unwrap_or("BINARY")) {
                table.rebuild_blockers.push(format!("collation of index {name}"));
            }
            index.columns.push(IndexColumn { name: column, descending: flag(part, 3) });
        }
        if expression {
            table.rebuild_blockers.push(format!("expression index {name}"));
            continue;
        }
        index.predicate = script("index", &name).and_then(|sql| sqlite_ddl::index_predicate(&sql));
        table.indexes.push(index);
    }
    table.indexes.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

async fn read_foreign_keys(
    db: &dyn Fetch,
    batches: &Pragmas,
    table: &mut Table,
    names: &[(Vec<String>, String)],
) -> Result<()> {
    // id, seq, table, from, to, on_update, on_delete
    let mut rows = batches.keys.of(db, &table.name).await?;
    rows.sort_by_key(|r| (number(r, 0), number(r, 1)));
    for group in rows.chunk_by(|a, b| a[0] == b[0]) {
        let columns: Vec<String> = group.iter().map(|r| text(r, 3)).collect();
        let ref_table = text(&group[0], 2);
        let mut ref_columns: Vec<String> = group.iter().filter_map(|r| opt(r, 4)).collect();
        if ref_columns.is_empty() {
            // `REFERENCES t` without columns means the primary key of t.
            let info = batches.columns.of(db, &ref_table).await?;
            let mut key: Vec<(u64, String)> =
                info.iter().filter_map(|r| Some((number(r, 5).filter(|&p| p > 0)?, text(r, 1)))).collect();
            key.sort();
            ref_columns = key.into_iter().map(|(_, name)| name).collect();
        }
        let name = names
            .iter()
            .find(|(c, _)| *c == columns)
            .map_or_else(|| format!("fk_{}_{}", table.name, columns.join("_")), |(_, n)| n.clone());
        table.foreign_keys.push(ForeignKey {
            name,
            columns,
            ref_schema: None,
            ref_table,
            ref_columns,
            on_update: fk_action(&text(&group[0], 5)),
            on_delete: fk_action(&text(&group[0], 6)),
        });
    }
    table.foreign_keys.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

fn fk_action(word: &str) -> FkAction {
    match word {
        "RESTRICT" => FkAction::Restrict,
        "CASCADE" => FkAction::Cascade,
        "SET NULL" => FkAction::SetNull,
        "SET DEFAULT" => FkAction::SetDefault,
        _ => FkAction::NoAction,
    }
}

/// A row of `PRAGMA table_xinfo`: cid, name, type, notnull, dflt_value, pk, hidden.
fn plain_column(row: &Row) -> Column {
    Column {
        name: text(row, 1),
        data_type: text(row, 2),
        nullable: !flag(row, 3),
        // The PRAGMA strips the parentheses that an expression default needs.
        default: opt(row, 4).map(|d| if is_simple_default(&d) { d } else { format!("({d})") }),
        ..Default::default()
    }
}

fn is_simple_default(d: &str) -> bool {
    let quoted =
        d.len() >= 2 && d.starts_with('\'') && d.ends_with('\'') && !d[1..d.len() - 1].replace("''", "").contains('\'');
    quoted
        || d.parse::<f64>().is_ok()
        || d.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || (d.starts_with(['x', 'X']) && d.ends_with('\'') && d.matches('\'').count() == 2)
}

fn decode(row: &SqliteRow) -> Result<Row> {
    (0..row.len())
        .map(|i| {
            let raw = row.try_get_raw(i).map_err(map_err)?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let kind = raw.type_info().name().to_owned();
            Ok(match kind.as_str() {
                "INTEGER" => Value::Int(row.try_get_unchecked(i).map_err(map_err)?),
                "REAL" => Value::Float(row.try_get_unchecked(i).map_err(map_err)?),
                "BLOB" => Value::Bytes(row.try_get_unchecked(i).map_err(map_err)?),
                _ => common::text_or_bytes(row.try_get_unchecked::<&[u8], _>(i).map_err(map_err)?),
            })
        })
        .collect()
}

async fn fetch_on(conn: &mut PoolConnection<Sqlite>, sql: &str) -> Result<DataSet> {
    let statement = (&mut **conn).prepare(AssertSqlSafe(sql.to_owned()).into_sql_str()).await.map_err(map_err)?;
    let columns = result_columns(statement.columns());
    let rows = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch_all(&mut **conn).await.map_err(map_err)?;
    Ok(DataSet { columns, rows: rows.iter().map(decode).collect::<Result<_>>()? })
}

fn result_columns(columns: &[sqlx::sqlite::SqliteColumn]) -> Vec<ResultColumn> {
    columns
        .iter()
        .map(|c| {
            // An expression has no declared type; "NULL" would read as the value.
            let data_type = Some(c.type_info().name()).filter(|t| *t != "NULL").unwrap_or_default();
            ResultColumn { name: c.name().to_owned(), data_type: data_type.to_owned() }
        })
        .collect()
}

async fn run(conn: &mut PoolConnection<Sqlite>, sql: &str) -> Result<u64> {
    let done = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut **conn).await.map_err(map_err)?;
    Ok(done.rows_affected())
}

/// Names of the views that cannot be queried.
async fn broken_views(conn: &mut PoolConnection<Sqlite>) -> Result<Vec<String>> {
    let views = fetch_on(conn, "SELECT name FROM sqlite_schema WHERE type = 'view'").await?;
    let mut broken = Vec::new();
    for name in common::column(&views) {
        if run(conn, &format!("SELECT * FROM {} LIMIT 0", D.quote(&name))).await.is_err() {
            broken.push(name);
        }
    }
    Ok(broken)
}

/// Runs the statements on one connection inside a transaction. A rebuild brings its own `BEGIN` and
/// `COMMIT`; anything else is wrapped. Nothing is committed if a statement fails, a foreign key is
/// left dangling or a view that worked before stops working.
async fn apply_on(conn: &mut PoolConnection<Sqlite>, statements: &[String]) -> Result<()> {
    let broken_before = broken_views(conn).await?;
    let wrap = !statements.iter().any(|s| s == "BEGIN");
    if wrap {
        run(conn, "BEGIN").await?;
    }
    for statement in statements {
        if statement == "PRAGMA foreign_key_check" {
            let rows = fetch_on(conn, statement).await?.rows;
            if !rows.is_empty() {
                let mut tables: Vec<String> = rows.iter().map(|r| text(r, 0)).collect();
                tables.dedup();
                return Err(DbError::Other(format!(
                    "nothing was changed: {} rows would break a foreign key (tables: {})",
                    rows.len(),
                    tables.join(", ")
                )));
            }
        } else {
            if statement == "COMMIT" {
                let broken = broken_views(conn).await?;
                if let Some(view) = broken.iter().find(|v| !broken_before.contains(v)) {
                    return Err(DbError::Other(format!("nothing was changed: view {view} would stop working")));
                }
            }
            run(conn, statement).await?;
        }
    }
    if wrap {
        run(conn, "COMMIT").await?;
    }
    Ok(())
}

/// The statement with `params` bound in order.
fn bound<'q>(sql: &str, params: &[Value]) -> sqlx::query::Query<'q, Sqlite, <Sqlite as sqlx::Database>::Arguments> {
    let mut query = sqlx::query(AssertSqlSafe(sql.to_owned())).persistent(false);
    for value in params {
        query = match value {
            Value::Null => query.bind(None::<String>),
            Value::Bool(v) => query.bind(*v),
            Value::Int(v) => query.bind(*v),
            Value::UInt(v) => match i64::try_from(*v) {
                Ok(v) => query.bind(v),
                Err(_) => query.bind(v.to_string()),
            },
            Value::Float(v) => query.bind(*v),
            Value::Bytes(v) => query.bind(v.clone()),
            Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => query.bind(v.clone()),
        };
    }
    query
}

struct SqliteSession(PoolConnection<Sqlite>);

#[async_trait]
impl Session for SqliteSession {
    async fn execute_bound(&mut self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let done = bound(sql, params).execute(&mut *self.0).await.map_err(map_err)?;
        Ok(ExecResult { rows_affected: done.rows_affected() })
    }

    async fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        Ok(ExecResult { rows_affected: run(&mut self.0, sql).await? })
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        let token = opts.cancel.clone();
        self.0.lock_handle().await.map_err(map_err)?.set_progress_handler(1000, move || !token.is_cancelled());
        let conn = &mut self.0;
        let done = async { session_query!(conn, sql, opts, out, result_columns, decode) }.await;
        self.0.lock_handle().await.map_err(map_err)?.remove_progress_handler();
        done
    }

    async fn finish(mut self: Box<Self>) -> Result<()> {
        // Fails harmlessly when no transaction is open.
        let _ = run(&mut self.0, "ROLLBACK").await;
        run(&mut self.0, "PRAGMA foreign_keys = ON").await?;
        Ok(())
    }
}

#[async_trait]
impl Driver for SqliteDriver {
    fn kind(&self) -> Engine {
        Engine::Sqlite
    }

    async fn ping(&self) -> Result<ServerInfo> {
        let set = self.fetch("SELECT sqlite_version()").await?;
        Ok(ServerInfo { version: common::column(&set).concat(), flavour: None })
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        let mut conn = self.conn().await?;
        let statement = (&mut *conn).prepare(AssertSqlSafe(sql.to_owned()).into_sql_str()).await.map_err(map_err)?;
        let columns = result_columns(statement.columns());
        drop(statement);
        let token = opts.cancel.clone();
        // Interrupts a long step, for example a big sort before the first row.
        conn.lock_handle().await.map_err(map_err)?.set_progress_handler(1000, move || !token.is_cancelled());
        // Closing would destroy an in-memory database.
        let lease = Lease { conn, done: false, discard_unfinished: false, _running: None };
        Ok(QueryResult { columns, rows: row_stream!(lease, sql.to_owned(), opts, decode) })
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        Ok(ExecResult { rows_affected: run(&mut self.conn().await?, sql).await? })
    }

    async fn apply(&self, statements: &[String]) -> Result<()> {
        let mut conn = self.conn().await?;
        let statements = statements.to_vec();
        // A task of its own, so that a dropped caller cannot leave the transaction open.
        let task = tokio::spawn(async move {
            let outcome = apply_on(&mut conn, &statements).await;
            if outcome.is_err() {
                // Fails harmlessly when no transaction is open.
                let _ = run(&mut conn, "ROLLBACK").await;
            }
            // Both are no-ops or restore what a rebuild switched off.
            run(&mut conn, "PRAGMA legacy_alter_table = OFF").await?;
            run(&mut conn, "PRAGMA foreign_keys = ON").await?;
            outcome
        });
        task.await.map_err(|e| DbError::Other(e.to_string()))?
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let query = bound(sql, params);
        let done = query.execute(&mut *self.conn().await?).await.map_err(map_err)?;
        Ok(ExecResult { rows_affected: done.rows_affected() })
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let conn = self.conn().await?;
        Ok(Box::new(SqliteSession(conn)))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        let set = self.fetch(&format!("EXPLAIN QUERY PLAN {sql}")).await?;
        Ok(plan_tree(&set.rows))
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        catalog(self, scope).await
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        ddl(self, object).await
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Err(DbError::Unsupported("user administration in SQLite".into()))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        // The progress handler and the stream both watch the token.
        token.mark_cancelled();
        Ok(())
    }
}

/// Builds the tree from the id, parent, unused, detail rows of `EXPLAIN QUERY PLAN`.
pub(crate) fn plan_tree(rows: &[Row]) -> Plan {
    fn children(rows: &[Row], parent: &str) -> Vec<Plan> {
        rows.iter()
            .filter(|r| text(r, 1) == parent)
            .map(|r| {
                let detail = text(r, 3);
                let operation = detail.split_whitespace().next().unwrap_or_default().to_owned();
                Plan { operation, detail, children: children(rows, &text(r, 0)), ..Default::default() }
            })
            .collect()
    }
    Plan { operation: "QUERY".into(), children: children(rows, "0"), ..Default::default() }
}
