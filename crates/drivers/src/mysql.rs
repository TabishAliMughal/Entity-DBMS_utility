//! MySQL and the servers that speak its protocol.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use dbms_core::{
    Admin, Batch, CancelToken, Capabilities, Catalog, Column, DataSet, DbError, Dialect, Driver, Engine, ExecResult,
    FkAction, ForeignKey, Index, IndexColumn, ObjectKind, ObjectRef, Plan, QueryOpts, QueryResult, Result,
    ResultColumn, Routine, Row, Schema, Scope, ServerInfo, Session, StatKind, Table, Value, View,
};
use sqlx::mysql::{MySqlColumn, MySqlConnectOptions, MySqlPool, MySqlPoolOptions, MySqlRow};
use sqlx::pool::PoolConnection;
use sqlx::{
    AssertSqlSafe, Column as _, ConnectOptions, Executor, MySql, Row as _, SqlSafeStr, Statement, TypeInfo, ValueRef,
};
use tokio::sync::mpsc;

use crate::common::{Lease, Sessions, flag, map_err, number, opt, row_stream, session_query, text, text_or_bytes};
use crate::explain;

const D: Dialect = Dialect::MySql;
const READ_ONLY: &str = "SET SESSION TRANSACTION READ ONLY";

pub struct MySqlDriver {
    pool: MySqlPool,
    engine: Engine,
    sessions: Sessions,
}

impl MySqlDriver {
    pub async fn connect(options: MySqlConnectOptions, host: &str, timeout: Duration, read_only: bool) -> Result<Self> {
        let options = options.statement_cache_capacity(0);
        // One direct attempt first: the pool would retry and report only a timeout.
        let mut first = tokio::time::timeout(timeout, options.connect())
            .await
            .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))?
            .map_err(map_err)?;
        if read_only {
            sqlx::raw_sql(READ_ONLY).execute(&mut first).await.map_err(|e| {
                DbError::Unsupported(format!("read-only connections on this server, which cannot enforce them: {e}"))
            })?;
        }
        sqlx::Connection::close(first).await.map_err(map_err)?;
        let mut pool = MySqlPoolOptions::new().max_connections(16).acquire_timeout(timeout);
        if read_only {
            pool = pool.after_connect(|conn, _| {
                Box::pin(async move { sqlx::raw_sql(READ_ONLY).execute(conn).await.map(drop) })
            });
        }
        let pool = pool.connect_lazy_with(options);
        let mut driver = Self { pool, engine: Engine::MySql, sessions: Sessions::default() };
        driver.engine = driver.detect(host).await?;
        Ok(driver)
    }

    async fn detect(&self, host: &str) -> Result<Engine> {
        let banner = self.rows("SELECT CONCAT(VERSION(), ' ', @@version_comment)").await?;
        let banner = banner.first().map(|r| text(r, 0)).unwrap_or_default();
        Ok(if banner.contains("TiDB") {
            Engine::TiDb
        } else if banner.contains("MariaDB") {
            Engine::MariaDb
        } else if banner.contains("Percona") {
            Engine::Percona
        } else if !self.rows("SHOW VARIABLES LIKE 'aurora_version'").await?.is_empty() {
            Engine::AuroraMySql
        } else if host.ends_with(".rds.amazonaws.com") {
            Engine::RdsMySql
        } else {
            Engine::MySql
        })
    }

    async fn conn(&self) -> Result<PoolConnection<MySql>> {
        self.pool.acquire().await.map_err(map_err)
    }

    async fn rows(&self, sql: &str) -> Result<Vec<Row>> {
        let mut conn = self.conn().await?;
        let rows = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch_all(&mut *conn).await.map_err(map_err)?;
        rows.iter().map(decode).collect()
    }

    /// Condition selecting the databases of `scope`: the named one, else the current one, else all.
    async fn schema_names(&self, scope: &Scope) -> Result<Vec<String>> {
        if let Some(name) = scope.schema.as_ref().or(scope.database.as_ref()) {
            return Ok(vec![name.clone()]);
        }
        let current = self.rows("SELECT DATABASE()").await?;
        if let Some(name) = current.first().and_then(|r| opt(r, 0)) {
            return Ok(vec![name]);
        }
        let all = self
            .rows(
                "SELECT schema_name FROM information_schema.schemata WHERE LOWER(schema_name) NOT IN \
                 ('information_schema', 'mysql', 'performance_schema', 'sys', 'metrics_schema') ORDER BY 1",
            )
            .await?;
        Ok(all.iter().map(|r| text(r, 0)).collect())
    }
}

/// Text protocol rows arrive as bytes; the type name decides the variant.
fn decode(row: &MySqlRow) -> Result<Row> {
    (0..row.len())
        .map(|i| {
            let raw = row.try_get_raw(i).map_err(map_err)?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let kind = raw.type_info().name().to_owned();
            let bytes: &[u8] = row.try_get_unchecked(i).map_err(map_err)?;
            let parsed = std::str::from_utf8(bytes).ok();
            let fallback = || text_or_bytes(bytes);
            Ok(match kind.as_str() {
                "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BIT" | "GEOMETRY" => {
                    Value::Bytes(bytes.to_vec())
                }
                k if k.ends_with("UNSIGNED") && k.contains("INT") => {
                    parsed.and_then(|s| s.parse().ok()).map_or_else(fallback, Value::UInt)
                }
                "BOOLEAN" | "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" | "YEAR" => {
                    parsed.and_then(|s| s.parse().ok()).map_or_else(fallback, Value::Int)
                }
                "FLOAT" | "DOUBLE" => parsed.and_then(|s| s.parse().ok()).map_or_else(fallback, Value::Float),
                "DECIMAL" => parsed.map_or_else(fallback, |s| Value::Decimal(s.to_owned())),
                "JSON" => parsed.map_or_else(fallback, |s| Value::Json(s.to_owned())),
                "DATE" | "TIME" | "DATETIME" | "TIMESTAMP" => {
                    parsed.map_or_else(fallback, |s| Value::Temporal(s.to_owned()))
                }
                _ => fallback(),
            })
        })
        .collect()
}

fn result_columns(columns: &[MySqlColumn]) -> Vec<ResultColumn> {
    columns
        .iter()
        .map(|c| ResultColumn { name: c.name().to_owned(), data_type: c.type_info().name().to_owned() })
        .collect()
}

async fn run(conn: &mut PoolConnection<MySql>, sql: &str) -> Result<u64> {
    let done = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut **conn).await.map_err(map_err)?;
    Ok(done.rows_affected())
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

/// `COLUMN_DEFAULT` as SQL. MariaDB reports SQL already; MySQL reports the bare value of literals.
fn default_sql(mariadb: bool, value: Option<String>, extra: &str, data_type: &str) -> Option<String> {
    let value = value?;
    if mariadb {
        return (value != "NULL").then_some(value);
    }
    let upper = value.to_ascii_uppercase();
    if upper.starts_with("CURRENT_TIMESTAMP") {
        Some(value)
    } else if extra.contains("DEFAULT_GENERATED") {
        Some(format!("({})", value.replace("\\'", "'")))
    } else if data_type.starts_with("bit")
        || ["int", "decimal", "float", "double"].iter().any(|t| data_type.contains(t))
    {
        Some(value)
    } else {
        Some(D.literal(&value))
    }
}

/// The statement with `params` bound in order.
fn bound<'q>(sql: &str, params: &[Value]) -> sqlx::query::Query<'q, MySql, <MySql as sqlx::Database>::Arguments> {
    let mut query = sqlx::query(AssertSqlSafe(sql.to_owned())).persistent(false);
    for value in params {
        query = match value {
            Value::Null => query.bind(None::<String>),
            Value::Bool(v) => query.bind(*v),
            Value::Int(v) => query.bind(*v),
            Value::UInt(v) => query.bind(*v),
            Value::Float(v) => query.bind(*v),
            Value::Bytes(v) => query.bind(v.clone()),
            Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => query.bind(v.clone()),
        };
    }
    query
}

struct MySqlSession {
    conn: PoolConnection<MySql>,
    /// Server session id, for cancel.
    id: String,
    running: Sessions,
}

#[async_trait]
impl Session for MySqlSession {
    async fn execute_bound(&mut self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let done = bound(sql, params).execute(&mut *self.conn).await.map_err(map_err)?;
        Ok(ExecResult { rows_affected: done.rows_affected() })
    }

    async fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        Ok(ExecResult { rows_affected: run(&mut self.conn, sql).await? })
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        let _running = self.running.start(opts.cancel.id(), self.id.clone());
        let conn = &mut self.conn;
        session_query!(conn, sql, opts, out, result_columns, decode)
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        // The connection was marked to close, which discards the transaction and session settings.
        Ok(())
    }
}

#[async_trait]
impl Driver for MySqlDriver {
    fn kind(&self) -> Engine {
        self.engine
    }

    fn capabilities(&self) -> Capabilities {
        self.engine.capabilities()
    }

    async fn ping(&self) -> Result<ServerInfo> {
        let version = self.rows("SELECT VERSION()").await?;
        Ok(ServerInfo { version: version.first().map(|r| text(r, 0)).unwrap_or_default(), flavour: Some(self.engine) })
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let names = self.schema_names(scope).await?;
        let mut schemas: BTreeMap<String, Schema> =
            names.iter().map(|n| (n.clone(), Schema { name: n.clone(), ..Default::default() })).collect();
        if names.is_empty() {
            return Ok(Catalog::default());
        }
        let list = names.iter().map(|n| D.literal(n)).collect::<Vec<_>>().join(", ");
        let mut tables: BTreeMap<(String, String), Table> = BTreeMap::new();
        let mut views: BTreeMap<(String, String), View> = BTreeMap::new();

        for r in self
            .rows(&format!(
                "SELECT table_schema, table_name, table_type, engine, table_rows, data_length + index_length, \
                 table_comment FROM information_schema.tables WHERE table_schema IN ({list})"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            match text(&r, 2).as_str() {
                "VIEW" | "SYSTEM VIEW" => {
                    views.insert(key.clone(), View { name: key.1, ..Default::default() });
                }
                "SEQUENCE" => {
                    if let Some(s) = schemas.get_mut(&key.0) {
                        s.sequences.push(key.1);
                    }
                }
                _ => {
                    let table = Table {
                        schema: Some(key.0.clone()),
                        name: key.1.clone(),
                        engine: opt(&r, 3),
                        row_estimate: number(&r, 4),
                        size_bytes: number(&r, 5),
                        comment: opt(&r, 6).filter(|c| !c.is_empty()),
                        ..Default::default()
                    };
                    tables.insert(key, table);
                }
            }
        }

        let mariadb = self.engine == Engine::MariaDb;
        for r in self
            .rows(&format!(
                "SELECT c.table_schema, c.table_name, c.column_name, c.column_type, c.is_nullable, c.column_default, \
                 c.extra, CASE WHEN c.collation_name <> t.table_collation THEN c.collation_name END, \
                 c.column_comment, c.generation_expression \
                 FROM information_schema.columns c JOIN information_schema.tables t \
                 ON t.table_schema = c.table_schema AND t.table_name = c.table_name \
                 WHERE c.table_schema IN ({list}) ORDER BY c.table_schema, c.table_name, c.ordinal_position"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            let data_type = text(&r, 3);
            let extra = text(&r, 6);
            let generated = opt(&r, 9).filter(|g| !g.is_empty()).map(|g| g.replace("\\'", "'"));
            let column = Column {
                name: text(&r, 2),
                nullable: flag(&r, 4),
                default: default_sql(mariadb, opt(&r, 5), &extra, &data_type).filter(|_| generated.is_none()),
                auto_increment: extra.contains("auto_increment"),
                collation: opt(&r, 7),
                comment: opt(&r, 8).filter(|c| !c.is_empty()),
                generated,
                data_type,
            };
            if let Some(table) = tables.get_mut(&key) {
                table.columns.push(column);
            } else if let Some(view) = views.get_mut(&key) {
                view.columns.push(column);
            }
        }

        for r in self
            .rows(&format!(
                "SELECT table_schema, table_name, index_name, non_unique, column_name, collation, index_type \
                 FROM information_schema.statistics WHERE table_schema IN ({list}) \
                 ORDER BY table_schema, table_name, index_name, seq_in_index"
            ))
            .await?
        {
            let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) else { continue };
            let name = text(&r, 2);
            // Functional key parts have no column name.
            let column = opt(&r, 4).unwrap_or_default();
            if name == "PRIMARY" {
                table.primary_key.push(column);
                continue;
            }
            if table.indexes.last().is_none_or(|i| i.name != name) {
                let kind = opt(&r, 6).filter(|k| k != "BTREE");
                table.indexes.push(Index { name, unique: text(&r, 3) == "0", kind, ..Default::default() });
            }
            if let Some(index) = table.indexes.last_mut() {
                index.columns.push(IndexColumn { name: column, descending: text(&r, 5) == "D" });
            }
        }

        for r in self
            .rows(&format!(
                "SELECT k.table_schema, k.table_name, k.constraint_name, k.column_name, k.referenced_table_schema, \
                 k.referenced_table_name, k.referenced_column_name, r.delete_rule, r.update_rule \
                 FROM information_schema.key_column_usage k JOIN information_schema.referential_constraints r \
                 ON r.constraint_schema = k.constraint_schema AND r.constraint_name = k.constraint_name \
                 AND r.table_name = k.table_name WHERE k.table_schema IN ({list}) \
                 AND k.referenced_table_name IS NOT NULL \
                 ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
            ))
            .await?
        {
            let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) else { continue };
            let name = text(&r, 2);
            if table.foreign_keys.last().is_none_or(|f| f.name != name) {
                table.foreign_keys.push(ForeignKey {
                    name,
                    ref_schema: opt(&r, 4),
                    ref_table: text(&r, 5),
                    on_delete: fk_action(&text(&r, 7)),
                    on_update: fk_action(&text(&r, 8)),
                    ..Default::default()
                });
            }
            if let Some(key) = table.foreign_keys.last_mut() {
                key.columns.push(text(&r, 3));
                key.ref_columns.push(text(&r, 6));
            }
        }

        // Older servers have no CHECK_CONSTRAINTS table.
        let checks = format!(
            "SELECT t.table_schema, t.table_name, c.check_clause, c.constraint_name FROM information_schema.table_constraints t \
             JOIN information_schema.check_constraints c ON c.constraint_schema = t.constraint_schema \
             AND c.constraint_name = t.constraint_name WHERE t.constraint_type = 'CHECK' \
             AND t.table_schema IN ({list}) ORDER BY 1, 2, c.constraint_name"
        );
        for r in self.rows(&checks).await.unwrap_or_default() {
            if let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) {
                table.checks.push(text(&r, 2).replace("\\'", "'"));
                table.check_names.push(text(&r, 3));
            }
        }

        let triggers = format!(
            "SELECT event_object_schema, event_object_table, trigger_name, action_timing, event_manipulation, \
             action_statement FROM information_schema.triggers WHERE event_object_schema IN ({list}) ORDER BY trigger_name"
        );
        for r in self.rows(&triggers).await.unwrap_or_default() {
            if let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) {
                table.triggers.push(format!(
                    "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW {}",
                    D.quote(&text(&r, 2)),
                    text(&r, 3),
                    text(&r, 4),
                    D.qualify(Some(&text(&r, 0)), &text(&r, 1)),
                    text(&r, 5),
                ));
            }
        }

        let view_sql = format!(
            "SELECT table_schema, table_name, view_definition FROM information_schema.views WHERE table_schema IN ({list})"
        );
        for r in self.rows(&view_sql).await? {
            if let Some(view) = views.get_mut(&(text(&r, 0), text(&r, 1))) {
                view.definition = text(&r, 2);
            }
        }
        let routines = format!(
            "SELECT routine_schema, routine_name, routine_type FROM information_schema.routines \
             WHERE routine_schema IN ({list}) ORDER BY routine_name"
        );
        for r in self.rows(&routines).await.unwrap_or_default() {
            if let Some(s) = schemas.get_mut(&text(&r, 0)) {
                s.routines.push(Routine { name: text(&r, 1), function: text(&r, 2) == "FUNCTION" });
            }
        }

        for ((schema, _), table) in tables {
            if let Some(s) = schemas.get_mut(&schema) {
                s.tables.push(table);
            }
        }
        for ((schema, _), view) in views {
            if let Some(s) = schemas.get_mut(&schema) {
                s.views.push(view);
            }
        }
        Ok(Catalog { schemas: schemas.into_values().collect() })
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        let mut conn = self.conn().await?;
        let id = sqlx::raw_sql("SELECT CONNECTION_ID()").fetch_one(&mut *conn).await.map_err(map_err)?;
        let id = decode(&id)?;
        // Statements the server cannot prepare still run; their columns are just not known in advance.
        let columns = match (&mut *conn).prepare(AssertSqlSafe(sql.to_owned()).into_sql_str()).await {
            Ok(statement) => result_columns(statement.columns()),
            Err(sqlx::Error::Database(e)) if e.code().is_some_and(|c| c == "HY000") => Vec::new(),
            Err(e) => return Err(map_err(e)),
        };
        let running = self.sessions.start(opts.cancel.id(), text(&id, 0));
        let lease = Lease { conn, done: false, discard_unfinished: true, _running: Some(running) };
        Ok(QueryResult { columns, rows: row_stream!(lease, sql.to_owned(), opts, decode) })
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        Ok(ExecResult { rows_affected: run(&mut self.conn().await?, sql).await? })
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let query = bound(sql, params);
        let done = query.execute(&mut *self.conn().await?).await.map_err(map_err)?;
        Ok(ExecResult { rows_affected: done.rows_affected() })
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let mut conn = self.conn().await?;
        // Session settings made by the script must not reach other queries.
        conn.close_on_drop();
        let id = sqlx::raw_sql("SELECT CONNECTION_ID()").fetch_one(&mut *conn).await.map_err(map_err)?;
        let id = text(&decode(&id)?, 0);
        Ok(Box::new(MySqlSession { conn, id, running: self.sessions.clone() }))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        if self.engine == Engine::TiDb {
            let rows = self.rows(&format!("EXPLAIN {sql}")).await?;
            let rows: Vec<Vec<String>> = rows.iter().map(|r| (0..r.len()).map(|i| text(r, i)).collect()).collect();
            return Ok(explain::tidb_rows(&rows));
        }
        let rows = self.rows(&format!("EXPLAIN FORMAT=JSON {sql}")).await?;
        explain::mysql_json(&rows.first().map(|r| text(r, 0)).unwrap_or_default())
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let name = D.qualify(object.schema.as_deref(), &object.name);
        // Keyword of SHOW CREATE and the position of the script in its result.
        let kinds: &[(&str, usize)] = match object.kind {
            ObjectKind::Table => &[("TABLE", 1)],
            ObjectKind::View => &[("VIEW", 1)],
            ObjectKind::Routine => &[("FUNCTION", 2), ("PROCEDURE", 2)],
            ObjectKind::Trigger => &[("TRIGGER", 2)],
            ObjectKind::Event => &[("EVENT", 3)],
            ObjectKind::Sequence => &[("SEQUENCE", 1)],
        };
        let mut error = DbError::Other(format!("no object named {}", object.name));
        for (keyword, column) in kinds {
            match self.rows(&format!("SHOW CREATE {keyword} {name}")).await {
                Ok(rows) => {
                    if let Some(script) = rows.first().and_then(|r| opt(r, *column)) {
                        return Ok(format!("{script};"));
                    }
                }
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        crate::admin::stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Ok(Box::new(crate::admin::SqlAdmin(self)))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        token.mark_cancelled();
        if let Some(session) = self.sessions.session(token.id()) {
            let mut conn = self.conn().await?;
            run(&mut conn, &format!("KILL QUERY {session}")).await?;
        }
        Ok(())
    }
}
