//! PostgreSQL and the servers that speak its protocol.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::pool::PoolConnection;
use sqlx::postgres::{PgColumn, PgConnectOptions, PgPool, PgPoolOptions, PgRow};
use sqlx::{
    AssertSqlSafe, Column as _, ConnectOptions, Executor, Postgres, Row as _, SqlSafeStr, Statement, TypeInfo, ValueRef,
};
use sqv_core::{
    Admin, Batch, CancelToken, Capabilities, Catalog, Column, DataSet, DbError, Dialect, Driver, Engine, ExecResult,
    FkAction, ForeignKey, Index, IndexColumn, ObjectKind, ObjectRef, Plan, QueryOpts, QueryResult, Result,
    ResultColumn, Routine, Row, Schema, SchemaChange, Scope, ServerInfo, Session, StatKind, Table, Value, View, ddl,
};
use tokio::sync::mpsc;

use crate::common::{
    self, Lease, Sessions, flag, map_err, number, opt, row_stream, session_query, text, text_or_bytes,
};
use crate::explain;

const D: Dialect = Dialect::Postgres;

pub struct PostgresDriver {
    pool: PgPool,
    engine: Engine,
    sessions: Sessions,
}

impl PostgresDriver {
    pub async fn connect(options: PgConnectOptions, host: &str, timeout: Duration) -> Result<Self> {
        // Cached column descriptions would go stale after schema changes.
        let options = options.statement_cache_capacity(0).application_name("Entity SQL Viewer");
        // One direct attempt first: the pool would retry and report only a timeout.
        let first = tokio::time::timeout(timeout, options.connect())
            .await
            .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))?
            .map_err(map_err)?;
        sqlx::Connection::close(first).await.map_err(map_err)?;
        let pool = PgPoolOptions::new().max_connections(16).acquire_timeout(timeout).connect_lazy_with(options);
        let mut driver = Self { pool, engine: Engine::PostgreSql, sessions: Sessions::default() };
        driver.engine = driver.detect(host).await?;
        Ok(driver)
    }

    async fn detect(&self, host: &str) -> Result<Engine> {
        let version = self.scalar("SELECT version()").await?;
        Ok(if version.contains("Redshift") {
            Engine::Redshift
        } else if version.contains("CockroachDB") {
            Engine::CockroachDb
        } else if version.contains("-YB-") {
            Engine::YugabyteDb
        } else if self.scalar("SELECT count(*) FROM pg_proc WHERE proname = 'aurora_version'").await? != "0" {
            Engine::AuroraPostgres
        } else if host.ends_with(".rds.amazonaws.com") {
            Engine::RdsPostgres
        } else {
            Engine::PostgreSql
        })
    }

    async fn conn(&self) -> Result<PoolConnection<Postgres>> {
        self.pool.acquire().await.map_err(map_err)
    }

    async fn rows(&self, sql: &str) -> Result<Vec<Row>> {
        let mut conn = self.conn().await?;
        let rows = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch_all(&mut *conn).await.map_err(map_err)?;
        rows.iter().map(decode).collect()
    }

    async fn scalar(&self, sql: &str) -> Result<String> {
        Ok(self.rows(sql).await?.first().map(|r| text(r, 0)).unwrap_or_default())
    }

    /// SQL condition selecting the schemas of `scope`, on the column `column`.
    fn schema_filter(scope: &Scope, column: &str) -> String {
        match &scope.schema {
            Some(schema) => format!("{column} = {}", D.literal(schema)),
            None => format!(
                "{column} NOT IN ('information_schema', 'crdb_internal', 'pg_extension') AND {column} NOT LIKE 'pg!_%' ESCAPE '!'"
            ),
        }
    }

    async fn pg_catalog(&self, scope: &Scope) -> Result<Catalog> {
        let filter = Self::schema_filter(scope, "n.nspname");
        let from = "FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace";
        let mut schemas: BTreeMap<String, Schema> = self
            .rows(&format!("SELECT n.nspname FROM pg_catalog.pg_namespace n WHERE {filter}"))
            .await?
            .iter()
            .map(|r| (text(r, 0), Schema { name: text(r, 0), ..Default::default() }))
            .collect();
        let mut tables: BTreeMap<(String, String), Table> = BTreeMap::new();
        let mut views: BTreeMap<(String, String), View> = BTreeMap::new();
        // CockroachDB writes the database into view definitions, so a dump would only restore into it.
        let database = match self.engine {
            Engine::CockroachDb => Some(self.scalar("SELECT current_database()").await?),
            _ => None,
        };

        // CockroachDB has no size function. The function reads every file of a table, which took 50 s
        // for 5,000 tables, so a large schema gets the planner's page counts instead.
        // shortcut: the estimate leaves out TOAST and is 0 until a table is analyzed.
        let size = if self.engine == Engine::CockroachDb {
            "NULL"
        } else {
            "CASE WHEN count(*) OVER () <= 100 THEN pg_total_relation_size(c.oid) ELSE (c.relpages + coalesce((\
             SELECT sum(x.relpages) FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid \
             WHERE i.indrelid = c.oid), 0)) * current_setting('block_size')::bigint END"
        };
        for r in self
            .rows(&format!(
                "SELECT n.nspname, c.relname, c.relkind, obj_description(c.oid, 'pg_class'), c.reltuples::bigint, \
                 CASE WHEN c.relkind IN ('r', 'p', 'm') THEN {size} END, \
                 CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid) END \
                 {from} WHERE c.relkind IN ('r', 'p', 'v', 'm', 'S') AND {filter}"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            match text(&r, 2).as_str() {
                "S" => {
                    if let Some(s) = schemas.get_mut(&key.0) {
                        s.sequences.push(key.1);
                    }
                }
                kind @ ("v" | "m") => {
                    let mut definition = text(&r, 6).trim().trim_end_matches(';').to_owned();
                    if let Some(database) = &database {
                        for schema in schemas.keys() {
                            definition = definition.replace(&format!("{database}.{schema}."), &format!("{schema}."));
                        }
                    }
                    let view =
                        View { name: key.1.clone(), definition, materialized: kind == "m", ..Default::default() };
                    views.insert(key, view);
                }
                _ => {
                    let table = Table {
                        schema: Some(key.0.clone()),
                        name: key.1.clone(),
                        comment: opt(&r, 3),
                        row_estimate: number(&r, 4),
                        size_bytes: number(&r, 5),
                        ..Default::default()
                    };
                    tables.insert(key, table);
                }
            }
        }

        for r in self
            .rows(&format!(
                "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                 pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated, \
                 CASE WHEN a.attcollation <> t.typcollation THEN l.collname END, col_description(c.oid, a.attnum) \
                 {from} JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
                 JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
                 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum \
                 LEFT JOIN pg_catalog.pg_collation l ON l.oid = a.attcollation \
                 WHERE a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r', 'p', 'v', 'm') AND {filter} \
                 ORDER BY n.nspname, c.relname, a.attnum"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            let generated = !text(&r, 7).trim().is_empty();
            let column = Column {
                name: text(&r, 2),
                data_type: text(&r, 3),
                nullable: !flag(&r, 4),
                default: opt(&r, 5).filter(|_| !generated),
                generated: opt(&r, 5).filter(|_| generated),
                auto_increment: !text(&r, 6).trim().is_empty(),
                collation: opt(&r, 8),
                comment: opt(&r, 9),
            };
            if let Some(table) = tables.get_mut(&key) {
                table.columns.push(column);
            } else if let Some(view) = views.get_mut(&key) {
                view.columns.push(column);
            }
        }

        for r in self
            .rows(&format!(
                "SELECT n.nspname, c.relname, ic.relname, i.indisunique, i.indisprimary, am.amname, \
                 pg_get_expr(i.indpred, i.indrelid), pg_get_indexdef(i.indexrelid, k.k::int, true), \
                 (i.indoption[k.k - 1]::int & 1) \
                 {from} JOIN pg_catalog.pg_index i ON i.indrelid = c.oid \
                 JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
                 JOIN pg_catalog.pg_am am ON am.oid = ic.relam \
                 JOIN generate_series(1, 32) AS k(k) ON k.k <= i.indnkeyatts \
                 WHERE {filter} ORDER BY n.nspname, c.relname, ic.relname, k.k"
            ))
            .await?
        {
            let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) else { continue };
            let name = text(&r, 2);
            let column = crate::sqlite_ddl::unquote(&text(&r, 7));
            if flag(&r, 4) {
                table.primary_key_name = Some(name);
                table.primary_key.push(column);
                continue;
            }
            if table.indexes.last().is_none_or(|i| i.name != name) {
                // The default method of each server is left out.
                let kind = opt(&r, 5).filter(|k| !matches!(k.as_str(), "btree" | "prefix" | "lsm"));
                table.indexes.push(Index {
                    name,
                    unique: flag(&r, 3),
                    kind,
                    predicate: opt(&r, 6),
                    ..Default::default()
                });
            }
            if let Some(index) = table.indexes.last_mut() {
                index.columns.push(IndexColumn { name: column, descending: text(&r, 8) == "1" });
            }
        }

        for r in self
            .rows(&format!(
                "SELECT n.nspname, c.relname, o.conname, a.attname, fn.nspname, fc.relname, fa.attname, \
                 o.confdeltype, o.confupdtype \
                 {from} JOIN pg_catalog.pg_constraint o ON o.conrelid = c.oid AND o.contype = 'f' \
                 JOIN generate_series(1, 32) AS k(k) ON k.k <= array_length(o.conkey, 1) \
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = o.conkey[k.k] \
                 JOIN pg_catalog.pg_class fc ON fc.oid = o.confrelid \
                 JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace \
                 JOIN pg_catalog.pg_attribute fa ON fa.attrelid = fc.oid AND fa.attnum = o.confkey[k.k] \
                 WHERE {filter} ORDER BY n.nspname, c.relname, o.conname, k.k"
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

        for r in self
            .rows(&format!(
                "SELECT n.nspname, c.relname, pg_get_expr(o.conbin, o.conrelid), o.conname \
                 {from} JOIN pg_catalog.pg_constraint o ON o.conrelid = c.oid AND o.contype = 'c' \
                 WHERE {filter} ORDER BY n.nspname, c.relname, o.conname"
            ))
            .await?
        {
            if let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) {
                table.checks.push(text(&r, 2));
                table.check_names.push(text(&r, 3));
            }
        }

        // CockroachDB and others may lack trigger or routine support; the rest of the catalog still shows.
        let triggers = format!(
            "SELECT n.nspname, c.relname, pg_get_triggerdef(t.oid) {from} \
             JOIN pg_catalog.pg_trigger t ON t.tgrelid = c.oid WHERE NOT t.tgisinternal AND {filter} ORDER BY t.tgname"
        );
        for r in self.rows(&triggers).await.unwrap_or_default() {
            if let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) {
                table.triggers.push(text(&r, 2));
            }
        }
        let routines = format!(
            "SELECT n.nspname, p.proname, p.prokind FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE p.prokind IN ('f', 'p') AND {filter} ORDER BY p.proname"
        );
        for r in self.rows(&routines).await.unwrap_or_default() {
            if let Some(s) = schemas.get_mut(&text(&r, 0)) {
                s.routines.push(Routine { name: text(&r, 1), function: text(&r, 2) == "f" });
            }
        }
        Ok(assemble(schemas, tables, views))
    }

    /// Catalog from `information_schema` alone, for Redshift, which lacks most of `pg_catalog`.
    async fn standard_catalog(&self, scope: &Scope) -> Result<Catalog> {
        let filter = Self::schema_filter(scope, "c.table_schema");
        let mut schemas = BTreeMap::new();
        let mut tables: BTreeMap<(String, String), Table> = BTreeMap::new();
        let mut views: BTreeMap<(String, String), View> = BTreeMap::new();
        for r in self
            .rows(&format!(
                "SELECT c.table_schema, c.table_name, c.table_type FROM information_schema.tables c WHERE {filter}"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            schemas.entry(key.0.clone()).or_insert_with(|| Schema { name: key.0.clone(), ..Default::default() });
            if text(&r, 2) == "VIEW" {
                views.insert(key.clone(), View { name: key.1, ..Default::default() });
            } else {
                let table = Table { schema: Some(key.0.clone()), name: key.1.clone(), ..Default::default() };
                tables.insert(key, table);
            }
        }
        for r in self
            .rows(&format!(
                "SELECT c.table_schema, c.table_name, c.column_name, c.data_type, c.is_nullable, c.column_default, \
                 c.character_maximum_length FROM information_schema.columns c WHERE {filter} \
                 ORDER BY c.table_schema, c.table_name, c.ordinal_position"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            let length = opt(&r, 6).map(|n| format!("({n})")).unwrap_or_default();
            let column = Column {
                name: text(&r, 2),
                data_type: format!("{}{length}", text(&r, 3)),
                nullable: flag(&r, 4),
                default: opt(&r, 5),
                ..Default::default()
            };
            if let Some(table) = tables.get_mut(&key) {
                table.columns.push(column);
            } else if let Some(view) = views.get_mut(&key) {
                view.columns.push(column);
            }
        }
        for r in self
            .rows(&format!(
                "SELECT c.table_schema, c.table_name, c.constraint_name, c.constraint_type, k.column_name, \
                 f.table_schema, f.table_name, f.column_name \
                 FROM information_schema.table_constraints c \
                 JOIN information_schema.key_column_usage k ON k.constraint_schema = c.constraint_schema \
                 AND k.constraint_name = c.constraint_name AND k.table_name = c.table_name \
                 LEFT JOIN information_schema.referential_constraints r ON r.constraint_schema = c.constraint_schema \
                 AND r.constraint_name = c.constraint_name \
                 LEFT JOIN information_schema.key_column_usage f ON f.constraint_schema = r.unique_constraint_schema \
                 AND f.constraint_name = r.unique_constraint_name AND f.ordinal_position = k.position_in_unique_constraint \
                 WHERE {filter} ORDER BY c.table_schema, c.table_name, c.constraint_name, k.ordinal_position"
            ))
            .await?
        {
            let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) else { continue };
            let (name, column) = (text(&r, 2), text(&r, 4));
            match text(&r, 3).as_str() {
                "PRIMARY KEY" => {
                    table.primary_key_name = Some(name);
                    table.primary_key.push(column);
                }
                "UNIQUE" => {
                    if table.indexes.last().is_none_or(|i| i.name != name) {
                        table.indexes.push(Index { name, unique: true, ..Default::default() });
                    }
                    if let Some(index) = table.indexes.last_mut() {
                        index.columns.push(IndexColumn { name: column, descending: false });
                    }
                }
                "FOREIGN KEY" => {
                    if table.foreign_keys.last().is_none_or(|f| f.name != name) {
                        table.foreign_keys.push(ForeignKey {
                            name,
                            ref_schema: opt(&r, 5),
                            ref_table: text(&r, 6),
                            ..Default::default()
                        });
                    }
                    if let Some(key) = table.foreign_keys.last_mut() {
                        key.columns.push(column);
                        key.ref_columns.push(text(&r, 7));
                    }
                }
                _ => {}
            }
        }
        Ok(assemble(schemas, tables, views))
    }
}

fn assemble(
    mut schemas: BTreeMap<String, Schema>,
    tables: BTreeMap<(String, String), Table>,
    views: BTreeMap<(String, String), View>,
) -> Catalog {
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
    Catalog { schemas: schemas.into_values().collect() }
}

fn fk_action(code: &str) -> FkAction {
    match code {
        "r" => FkAction::Restrict,
        "c" => FkAction::Cascade,
        "n" => FkAction::SetNull,
        "d" => FkAction::SetDefault,
        _ => FkAction::NoAction,
    }
}

/// Rows of the simple query protocol arrive as text; the type name decides the variant.
fn decode(row: &PgRow) -> Result<Row> {
    (0..row.len())
        .map(|i| {
            let raw = row.try_get_raw(i).map_err(map_err)?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let kind = raw.type_info().name().to_owned();
            let bytes = raw.as_bytes().map_err(|e| DbError::Other(e.to_string()))?;
            let Ok(s) = std::str::from_utf8(bytes) else { return Ok(Value::Bytes(bytes.to_vec())) };
            let owned = || s.to_owned();
            Ok(match kind.as_str() {
                "BOOL" => Value::Bool(s == "t"),
                "INT2" | "INT4" | "INT8" | "OID" => s.parse().map_or_else(|_| Value::Text(owned()), Value::Int),
                "FLOAT4" | "FLOAT8" => s.parse().map_or_else(|_| Value::Text(owned()), Value::Float),
                "NUMERIC" => Value::Decimal(owned()),
                "BYTEA" => s.strip_prefix("\\x").and_then(unhex).map_or_else(|| text_or_bytes(bytes), Value::Bytes),
                "JSON" | "JSONB" => Value::Json(owned()),
                "DATE" | "TIME" | "TIMETZ" | "TIMESTAMP" | "TIMESTAMPTZ" | "INTERVAL" => Value::Temporal(owned()),
                _ => Value::Text(owned()),
            })
        })
        .collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn result_columns(columns: &[PgColumn]) -> Vec<ResultColumn> {
    columns
        .iter()
        .map(|c| ResultColumn { name: c.name().to_owned(), data_type: c.type_info().name().to_owned() })
        .collect()
}

async fn fetch_on(conn: &mut PoolConnection<Postgres>, sql: &str) -> Result<DataSet> {
    let statement = (&mut **conn).prepare(AssertSqlSafe(sql.to_owned()).into_sql_str()).await.map_err(map_err)?;
    let columns = result_columns(statement.columns());
    let rows = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).fetch_all(&mut **conn).await.map_err(map_err)?;
    Ok(DataSet { columns, rows: rows.iter().map(decode).collect::<Result<_>>()? })
}

/// The table an `ALTER TABLE` or `CREATE INDEX` statement changes, as written.
fn altered_table(statement: &str) -> Option<&str> {
    let rest = match statement.strip_prefix("ALTER TABLE ") {
        Some(rest) => rest,
        None if statement.starts_with("CREATE ") && statement.contains(" INDEX ") => statement.split_once(" ON ")?.1,
        None => return None,
    };
    let mut quoted = false;
    let end = rest.find(|c| {
        quoted ^= c == '"';
        !quoted && (c == ' ' || c == '(')
    });
    rest.get(..end.unwrap_or(rest.len()))
}

async fn run(conn: &mut PoolConnection<Postgres>, sql: &str) -> Result<u64> {
    let done = sqlx::raw_sql(AssertSqlSafe(sql.to_owned())).execute(&mut **conn).await.map_err(map_err)?;
    Ok(done.rows_affected())
}

/// The statement with `params` bound in order.
fn bound<'q>(sql: &str, params: &[Value]) -> sqlx::query::Query<'q, Postgres, <Postgres as sqlx::Database>::Arguments> {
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

struct PgSession {
    conn: PoolConnection<Postgres>,
    /// Server session id, for cancel.
    id: String,
    running: Sessions,
}

#[async_trait]
impl Session for PgSession {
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
impl Driver for PostgresDriver {
    fn kind(&self) -> Engine {
        self.engine
    }

    fn capabilities(&self) -> Capabilities {
        let mut capabilities = self.engine.capabilities();
        // YugabyteDB commits schema changes even inside a transaction.
        capabilities.transactional_ddl &= self.engine != Engine::YugabyteDb;
        capabilities
    }

    async fn ping(&self) -> Result<ServerInfo> {
        Ok(ServerInfo { version: self.scalar("SELECT version()").await?, flavour: Some(self.engine) })
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        if self.engine == Engine::Redshift { self.standard_catalog(scope).await } else { self.pg_catalog(scope).await }
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        let mut conn = self.conn().await?;
        // CockroachDB names sessions differently and has no `pg_cancel_backend`.
        let identify = if self.engine == Engine::CockroachDb { "SHOW session_id" } else { "SELECT pg_backend_pid()" };
        let session = fetch_on(&mut conn, identify).await?;
        let session = session.rows.first().map(|r| text(r, 0)).unwrap_or_default();
        let statement = (&mut *conn).prepare(AssertSqlSafe(sql.to_owned()).into_sql_str()).await.map_err(map_err)?;
        let columns = result_columns(statement.columns());
        drop(statement);
        let running = self.sessions.start(opts.cancel.id(), session);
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

    async fn apply(&self, statements: &[String]) -> Result<()> {
        let mut conn = self.conn().await?;
        let statements = statements.to_vec();
        // CockroachDB would otherwise commit before every schema change and nothing could be rolled back.
        if self.engine == Engine::CockroachDb {
            conn.close_on_drop();
            // Versions without the setting are transactional already.
            let _ = run(&mut conn, "SET autocommit_before_ddl = off").await;
        }
        // It also locks schemas by default and cannot unlock one from inside a transaction.
        let mut locked: Vec<String> = Vec::new();
        if self.engine == Engine::CockroachDb {
            for table in statements.iter().filter_map(|s| altered_table(s)) {
                let shown = fetch_on(&mut conn, &format!("SHOW CREATE TABLE {table}")).await;
                let is_locked = shown.is_ok_and(|set| {
                    set.rows.iter().flatten().any(|v| matches!(v, Value::Text(t) if t.contains("schema_locked = true")))
                });
                if is_locked && !locked.iter().any(|t| t == table) {
                    locked.push(table.to_owned());
                }
            }
        }
        // A task of its own, so that a dropped caller cannot leave the transaction open.
        let task = tokio::spawn(async move {
            for table in &locked {
                run(&mut conn, &format!("ALTER TABLE {table} SET (schema_locked = false)")).await?;
            }
            run(&mut conn, "BEGIN").await?;
            let mut outcome = Ok(());
            for statement in &statements {
                outcome = run(&mut conn, statement).await.map(drop);
                if outcome.is_err() {
                    break;
                }
            }
            let end = if outcome.is_ok() { "COMMIT" } else { "ROLLBACK" };
            let mut ended = run(&mut conn, end).await.map(drop);
            for table in &locked {
                // A table the changes renamed or dropped has nothing left to lock.
                let _ = run(&mut conn, &format!("ALTER TABLE IF EXISTS {table} SET (schema_locked = true)")).await;
            }
            if outcome.is_err() {
                ended = Ok(());
            }
            outcome.and(ended)
        });
        task.await.map_err(|e| DbError::Other(e.to_string()))?
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let mut conn = self.conn().await?;
        // Session settings made by the script must not reach other queries.
        conn.close_on_drop();
        let identify = if self.engine == Engine::CockroachDb { "SHOW session_id" } else { "SELECT pg_backend_pid()" };
        let id = fetch_on(&mut conn, identify).await?.rows.first().map(|r| text(r, 0)).unwrap_or_default();
        Ok(Box::new(PgSession { conn, id, running: self.sessions.clone() }))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = sqv_core::sql::single(D, sql)?;
        // Both print a text tree and nothing else.
        let text_only = matches!(self.engine, Engine::CockroachDb | Engine::Redshift);
        let options = if text_only { "" } else { "(FORMAT JSON) " };
        let lines: Vec<String> =
            self.rows(&format!("EXPLAIN {options}{sql}")).await?.iter().map(|r| text(r, 0)).collect();
        if text_only { Ok(explain::text_plan(&lines)) } else { explain::node_type_json(&lines.concat()) }
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let missing = || DbError::Other(format!("no object named {}", object.name));
        let schema = match &object.schema {
            Some(s) => s.clone(),
            None => self.scalar("SELECT current_schema()").await?,
        };
        let (s, n) = (D.literal(&schema), D.literal(&object.name));
        let scripts = match object.kind {
            ObjectKind::Table | ObjectKind::View => {
                let catalog = self.catalog(&Scope { database: None, schema: Some(schema.clone()) }).await?;
                let found = catalog.schemas.into_iter().next().ok_or_else(missing)?;
                if let Some(mut table) = found.tables.into_iter().find(|t| t.name == object.name) {
                    let triggers = std::mem::take(&mut table.triggers);
                    let mut scripts = ddl::render(D, &SchemaChange::CreateTable(Box::new(table)))?;
                    scripts.extend(triggers);
                    scripts
                } else {
                    let view = found.views.into_iter().find(|v| v.name == object.name).ok_or_else(missing)?;
                    let kind = if view.materialized { "MATERIALIZED VIEW" } else { "VIEW" };
                    vec![format!("CREATE {kind} {} AS\n{}", D.qualify(Some(&schema), &view.name), view.definition)]
                }
            }
            ObjectKind::Routine => common::column(&DataSet {
                columns: Vec::new(),
                rows: self
                    .rows(&format!(
                        "SELECT pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                         WHERE n.nspname = {s} AND p.proname = {n}"
                    ))
                    .await?,
            }),
            ObjectKind::Trigger => common::column(&DataSet {
                columns: Vec::new(),
                rows: self
                    .rows(&format!(
                        "SELECT pg_get_triggerdef(t.oid) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                         JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND t.tgname = {n}"
                    ))
                    .await?,
            }),
            ObjectKind::Sequence => self
                .rows(&format!(
                    "SELECT data_type, start_value, increment, minimum_value, maximum_value \
                     FROM information_schema.sequences WHERE sequence_schema = {s} AND sequence_name = {n}"
                ))
                .await?
                .iter()
                .map(|r| {
                    format!(
                        "CREATE SEQUENCE {} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {}",
                        D.qualify(Some(&schema), &object.name),
                        text(r, 0),
                        text(r, 1),
                        text(r, 2),
                        text(r, 3),
                        text(r, 4),
                    )
                })
                .collect(),
            ObjectKind::Event => return Err(DbError::Unsupported("events in PostgreSQL".into())),
        };
        if scripts.is_empty() {
            return Err(missing());
        }
        Ok(scripts.iter().map(|s| format!("{};", s.trim_end().trim_end_matches(';'))).collect::<Vec<_>>().join("\n"))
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
            let stop = if self.engine == Engine::CockroachDb {
                format!(
                    "CANCEL QUERIES IF EXISTS SELECT query_id FROM [SHOW CLUSTER QUERIES] WHERE session_id = {}",
                    D.literal(&session)
                )
            } else {
                format!("SELECT pg_cancel_backend({})", D.literal(&session))
            };
            run(&mut self.conn().await?, &stop).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_changed_table_is_read_from_the_statement() {
        let altered = super::altered_table;
        assert_eq!(altered(r#"ALTER TABLE "public"."a b" ADD CHECK (x > 0)"#), Some(r#""public"."a b""#));
        assert_eq!(altered(r#"CREATE UNIQUE INDEX "i" ON "t" ("c")"#), Some(r#""t""#));
        assert_eq!(altered("CREATE TABLE t (a int)"), None);
    }

    use std::str::FromStr;

    use super::*;

    /// The Redshift catalog path, run against PostgreSQL holding the sample schema (`SQV_PG_URL`).
    #[tokio::test]
    async fn information_schema_catalog() {
        let Ok(url) = std::env::var("SQV_PG_URL") else { return };
        let options = PgConnectOptions::from_str(&url).unwrap();
        let db = PostgresDriver::connect(options, "127.0.0.1", Duration::from_secs(60)).await.unwrap();
        let scope = Scope { database: None, schema: Some("public".into()) };
        let catalog = db.standard_catalog(&scope).await.unwrap();
        let tables = &catalog.schemas[0].tables;
        let find = |name: &str| tables.iter().find(|t| t.name == name).unwrap();
        assert_eq!(find("assignment").primary_key, ["employee_id", "project_id"]);
        assert_eq!(find("employee").foreign_keys.len(), 2);
        assert_eq!(find("assignment_note").foreign_keys[0].ref_columns, ["employee_id", "project_id"]);
        assert_eq!(catalog.schemas[0].views[0].columns.len(), 3);
    }
}
