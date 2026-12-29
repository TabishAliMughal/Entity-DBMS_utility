//! SQL Server and Azure SQL over TDS (`tiberius`).
//!
//! TDS has no cancel in this client, so a cancelled statement closes its connection: the server
//! stops it and rolls back an open transaction, and the next statement opens a new connection.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use dbms_core::{
    Admin, Batch, CancelToken, Catalog, Column, DataSet, DbError, Dialect, Driver, Engine, ExecResult, FkAction,
    ForeignKey, Index, IndexColumn, ObjectKind, ObjectRef, Plan, QueryOpts, QueryResult, Result, ResultColumn, Routine,
    Row, SchemaChange, Scope, ServerInfo, Session, StatKind, Table, Value, View, ddl, sql,
};
use futures_util::TryStreamExt as _;
use tiberius::{Client, ColumnData, Config, FromSql, QueryItem, ToSql, error::Error};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt as _};

use crate::common::{flag, number, opt, text};
use crate::explain;

const D: Dialect = Dialect::MsSql;
const IDLE: usize = 4;
/// Name of the column that carries `@@ROWCOUNT` after a data change.
const ROWCOUNT: &str = "sqv_rows_affected";

type Conn = Client<Compat<TcpStream>>;

pub struct MsSqlDriver {
    config: Config,
    idle: Mutex<Vec<Conn>>,
    timeout: Duration,
    engine: Engine,
}

fn map_err(error: Error) -> DbError {
    match error {
        Error::Server(e) => {
            let message = e.message().to_owned();
            match e.code() {
                18456 | 18452 => DbError::Auth(message),
                229 | 230 | 262 | 297 | 300 | 15247 => DbError::Permission(message),
                102 | 105 | 156 | 319 => DbError::Syntax { message, line: Some(e.line()), column: None },
                _ => DbError::Other(message),
            }
        }
        Error::Tls(e) => DbError::Tls(e),
        Error::Io { message, .. } if message.contains("certificate") => DbError::Tls(message),
        Error::Io { message, .. } => DbError::Connect(message),
        other => DbError::Other(other.to_string()),
    }
}

async fn open(config: &Config, timeout: Duration) -> Result<Conn> {
    let attempt = async {
        let mut config = config.clone();
        // Azure SQL may send the client on to another server.
        for _ in 0..2 {
            let tcp = TcpStream::connect(config.get_addr()).await.map_err(|e| DbError::Connect(e.to_string()))?;
            tcp.set_nodelay(true).map_err(|e| DbError::Connect(e.to_string()))?;
            match Client::connect(config.clone(), tcp.compat_write()).await {
                Ok(client) => return Ok(client),
                Err(Error::Routing { host, port }) => {
                    config.host(host);
                    config.port(port);
                }
                Err(e) => return Err(map_err(e)),
            }
        }
        Err(DbError::Connect("the server redirected too often".into()))
    };
    tokio::time::timeout(timeout, attempt)
        .await
        .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))?
}

fn decimal(value: i128, scale: u8) -> String {
    let digits = value.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    let sign = if value < 0 { "-" } else { "" };
    if fraction.is_empty() { format!("{sign}{whole}") } else { format!("{sign}{whole}.{fraction}") }
}

fn value(data: &ColumnData<'static>) -> Result<Value> {
    fn temporal<'a, T: FromSql<'a> + ToString>(data: &'a ColumnData<'static>) -> Result<Value> {
        Ok(T::from_sql(data).map_err(map_err)?.map_or(Value::Null, |v| Value::Temporal(v.to_string())))
    }
    use ColumnData as C;
    Ok(match data {
        C::U8(v) => v.map_or(Value::Null, |v| Value::Int(v.into())),
        C::I16(v) => v.map_or(Value::Null, |v| Value::Int(v.into())),
        C::I32(v) => v.map_or(Value::Null, |v| Value::Int(v.into())),
        C::I64(v) => v.map_or(Value::Null, Value::Int),
        // Through text, so that a `real` does not grow digits.
        C::F32(v) => v.map_or(Value::Null, |v| Value::Float(v.to_string().parse().unwrap_or(f64::from(v)))),
        C::F64(v) => v.map_or(Value::Null, Value::Float),
        C::Bit(v) => v.map_or(Value::Null, Value::Bool),
        C::String(v) => v.as_ref().map_or(Value::Null, |v| Value::Text(v.to_string())),
        C::Guid(v) => v.map_or(Value::Null, |v| Value::Text(v.to_string())),
        C::Binary(v) => v.as_ref().map_or(Value::Null, |v| Value::Bytes(v.to_vec())),
        C::Numeric(v) => v.map_or(Value::Null, |v| Value::Decimal(decimal(v.value(), v.scale()))),
        C::Xml(v) => v.as_ref().map_or(Value::Null, |v| Value::Text(v.to_string())),
        // chrono prints nine fraction digits; the server refuses more than the type holds.
        C::DateTime(_) | C::SmallDateTime(_) => fraction(temporal::<chrono::NaiveDateTime>(data)?, 3),
        C::DateTime2(_) => fraction(temporal::<chrono::NaiveDateTime>(data)?, 7),
        C::Date(_) => temporal::<chrono::NaiveDate>(data)?,
        C::Time(_) => fraction(temporal::<chrono::NaiveTime>(data)?, 7),
        C::DateTimeOffset(_) => fraction(temporal::<chrono::DateTime<chrono::FixedOffset>>(data)?, 7),
    })
}

/// Cuts the fraction of a second to at most `digits`.
fn fraction(value: Value, digits: usize) -> Value {
    let Value::Text(mut text) = value else { return value };
    if let Some(dot) = text.find('.') {
        let found = text[dot + 1..].bytes().take_while(u8::is_ascii_digit).count();
        if found > digits {
            text.replace_range(dot + 1 + digits..dot + 1 + found, "");
        }
    }
    Value::Text(text)
}

fn decode(row: tiberius::Row) -> Result<Row> {
    row.into_iter().map(|data| value(&data)).collect()
}

/// Sends one statement's first result to `out`. The connection comes back only if it was read to the
/// end; otherwise it is in the middle of a reply and is closed.
async fn run(
    mut conn: Conn,
    statement: &str,
    opts: &QueryOpts,
    out: &mpsc::Sender<Batch>,
) -> (Option<Conn>, Result<()>) {
    let cancel = opts.cancel.clone();
    let cancelled = async {
        while !cancel.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let finished = tokio::select! {
        done = read(&mut conn, statement, opts.chunk_rows.max(1), out) => done,
        () = cancelled => return (None, Err(DbError::Cancelled)),
    };
    match finished {
        Ok(true) => (Some(conn), Ok(())),
        Ok(false) => (None, Ok(())),
        // A statement error leaves the connection and its transaction usable.
        Err(e @ Error::Server(_)) => (Some(conn), Err(map_err(e))),
        Err(e) => (None, Err(map_err(e))),
    }
}

/// `false` when the receiver stopped listening before the end.
async fn read(
    conn: &mut Conn,
    statement: &str,
    size: usize,
    out: &mpsc::Sender<Batch>,
) -> std::result::Result<bool, Error> {
    // Without attention or done counts in the client, the server is asked for the count itself.
    let counted = matches!(sql::first_word(statement).as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE");
    let script = if counted {
        format!("{statement}\n;SELECT CAST(@@ROWCOUNT AS bigint) AS {ROWCOUNT}")
    } else {
        statement.into()
    };
    let mut stream = conn.simple_query(script).await?;
    let (mut sets, mut in_count, mut affected) = (0, false, 0);
    let mut chunk = Vec::new();
    let mut flushed = std::time::Instant::now();
    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(meta) => {
                in_count = counted && meta.columns().first().is_some_and(|c| c.name() == ROWCOUNT);
                if !in_count {
                    sets += 1;
                    if sets == 1 {
                        let columns = meta
                            .columns()
                            .iter()
                            .map(|c| ResultColumn {
                                name: c.name().to_owned(),
                                data_type: format!("{:?}", c.column_type()).to_ascii_lowercase(),
                            })
                            .collect();
                        if out.send(Batch::Columns(columns)).await.is_err() {
                            return Ok(false);
                        }
                    }
                }
            }
            QueryItem::Row(row) => {
                if in_count {
                    affected = row.try_get::<i64, _>(0)?.and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
                // Only the first result set is shown.
                } else if sets == 1 {
                    chunk.push(decode(row).map_err(|e| Error::Conversion(e.to_string().into()))?);
                    // A slow query shows what has arrived.
                    let due = chunk.len() >= size || flushed.elapsed() >= crate::common::FLUSH;
                    if due {
                        flushed = std::time::Instant::now();
                    }
                    if due && out.send(Batch::Rows(std::mem::take(&mut chunk))).await.is_err() {
                        return Ok(false);
                    }
                }
            }
        }
    }
    if !chunk.is_empty() {
        let _ = out.send(Batch::Rows(chunk)).await;
    }
    if sets == 0 {
        let _ = out.send(Batch::Affected(affected)).await;
    }
    Ok(true)
}

/// Every row of every result set; for catalog queries and statements whose rows do not matter.
async fn fetch_on(conn: &mut Conn, statement: &str) -> Result<Vec<Row>> {
    let results = conn.simple_query(statement).await.map_err(map_err)?.into_results().await.map_err(map_err)?;
    results.into_iter().flatten().map(decode).collect()
}

impl MsSqlDriver {
    /// `config` holds the address, login, database and encryption; `host` is the name the user gave.
    pub async fn connect(mut config: Config, host: &str, timeout: Duration) -> Result<Self> {
        config.application_name("Entity DBMS");
        // The library gives up on any answer after 30 s, which ends long statements and slow
        // catalog reads; Cancel and the app's own connect limit cover that here.
        config.command_timeout(None);
        let first = open(&config, timeout).await?;
        let mut driver = Self { config, idle: Mutex::new(vec![first]), timeout, engine: Engine::SqlServer };
        let edition = driver.fetch("SELECT CAST(SERVERPROPERTY('EngineEdition') AS int)").await?;
        // 5 is Azure SQL Database, 8 Managed Instance.
        if matches!(edition.first().and_then(|r| number(r, 0)), Some(5 | 8)) || host.ends_with(".database.windows.net")
        {
            driver.engine = Engine::AzureSql;
        }
        Ok(driver)
    }

    fn idle(&self) -> MutexGuard<'_, Vec<Conn>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn conn(&self) -> Result<Conn> {
        loop {
            let Some(mut conn) = self.idle().pop() else { return open(&self.config, self.timeout).await };
            // The server may have dropped an idle connection; a dead one is discarded here.
            let alive = tokio::time::timeout(self.timeout, fetch_on(&mut conn, "SELECT 1")).await;
            if matches!(alive, Ok(Ok(_))) {
                return Ok(conn);
            }
        }
    }

    fn release(&self, conn: Conn) {
        let mut idle = self.idle();
        if idle.len() < IDLE {
            idle.push(conn);
        }
    }

    async fn fetch(&self, statement: &str) -> Result<Vec<Row>> {
        let mut conn = self.conn().await?;
        let rows = fetch_on(&mut conn, statement).await;
        // After anything but a statement error the connection is suspect.
        if !matches!(rows, Err(DbError::Connect(_) | DbError::Tls(_))) {
            self.release(conn);
        }
        rows
    }

    fn filter(scope: &Scope) -> String {
        match &scope.schema {
            Some(schema) => format!("s.name = {}", D.literal(schema)),
            None => "s.name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest') AND s.name NOT LIKE 'db[_]%'".into(),
        }
    }
}

/// A type as `CREATE TABLE` writes it; `length` is in bytes.
fn type_name(name: &str, length: i64, precision: u64, scale: u64) -> String {
    let sized =
        |divisor: i64| if length < 0 { format!("{name}(max)") } else { format!("{name}({})", length / divisor) };
    match name {
        "nvarchar" | "nchar" => sized(2),
        "varchar" | "char" | "varbinary" | "binary" => sized(1),
        "decimal" | "numeric" => format!("{name}({precision},{scale})"),
        "datetime2" | "datetimeoffset" | "time" if scale != 7 => format!("{name}({scale})"),
        _ => name.into(),
    }
}

fn action(code: Option<u64>) -> FkAction {
    match code {
        Some(1) => FkAction::Cascade,
        Some(2) => FkAction::SetNull,
        Some(3) => FkAction::SetDefault,
        _ => FkAction::NoAction,
    }
}

fn owned(params: &[Value]) -> Vec<Box<dyn ToSql>> {
    params
        .iter()
        .map(|value| -> Box<dyn ToSql> {
            match value {
                Value::Null => Box::new(None::<String>),
                Value::Bool(v) => Box::new(*v),
                Value::Int(v) => Box::new(*v),
                Value::UInt(v) => {
                    i64::try_from(*v).map_or_else(|_| Box::new(v.to_string()) as Box<dyn ToSql>, |v| Box::new(v))
                }
                Value::Float(v) => Box::new(*v),
                Value::Bytes(v) => Box::new(v.clone()),
                Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => Box::new(v.clone()),
            }
        })
        .collect()
}

struct MsSqlSession {
    config: Config,
    timeout: Duration,
    /// `None` after a cancel or a broken connection; the next statement opens a new one.
    conn: Option<Conn>,
}

impl MsSqlSession {
    async fn take(&mut self) -> Result<Conn> {
        match self.conn.take() {
            Some(conn) => Ok(conn),
            None => open(&self.config, self.timeout).await,
        }
    }
}

#[async_trait]
impl Session for MsSqlSession {
    async fn execute_bound(&mut self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let owned = owned(params);
        let borrowed: Vec<&dyn ToSql> = owned.iter().map(AsRef::as_ref).collect();
        let mut conn = self.take().await?;
        let done = conn.execute(sql, &borrowed).await.map(|r| r.total()).map_err(map_err);
        // A broken connection is dropped, which rolls back.
        if !matches!(done, Err(DbError::Connect(_) | DbError::Tls(_))) {
            self.conn = Some(conn);
        }
        Ok(ExecResult { rows_affected: done? })
    }

    async fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        let (out, mut incoming) = mpsc::channel(4);
        let drain = async move {
            let mut affected = 0;
            while let Some(batch) = incoming.recv().await {
                if let Batch::Affected(n) = batch {
                    affected = n;
                }
            }
            affected
        };
        let (done, rows_affected) = tokio::join!(self.query(sql, QueryOpts::default(), out), drain);
        done.map(|()| ExecResult { rows_affected })
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        if opts.cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let conn = self.take().await?;
        let (conn, done) = run(conn, sql, &opts, &out).await;
        self.conn = conn;
        done
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        // Closing the connection rolls back what is open.
        Ok(())
    }
}

#[async_trait]
impl Driver for MsSqlDriver {
    fn kind(&self) -> Engine {
        self.engine
    }

    async fn ping(&self) -> Result<ServerInfo> {
        let rows = self.fetch("SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128))").await?;
        Ok(ServerInfo { version: rows.first().map(|r| text(r, 0)).unwrap_or_default(), flavour: Some(self.engine) })
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let filter = Self::filter(scope);
        let from = "FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id";
        let mut tables: BTreeMap<(String, String), Table> = BTreeMap::new();
        let mut views: BTreeMap<(String, String), View> = BTreeMap::new();
        let mut schemas: BTreeMap<String, dbms_core::Schema> = BTreeMap::new();

        for r in self
            .fetch(&format!(
                "SELECT s.name, o.name, RTRIM(o.type), m.definition, CAST(p.value AS nvarchar(4000)) {from} \
                 LEFT JOIN sys.sql_modules m ON m.object_id = o.object_id \
                 LEFT JOIN sys.extended_properties p ON p.class = 1 AND p.major_id = o.object_id \
                 AND p.minor_id = 0 AND p.name = 'MS_Description' \
                 WHERE o.type IN ('U', 'V', 'P', 'FN', 'IF', 'TF', 'SO') AND o.is_ms_shipped = 0 AND {filter} \
                 ORDER BY s.name, o.name"
            ))
            .await?
        {
            let (schema, name) = (text(&r, 0), text(&r, 1));
            let entry = schemas
                .entry(schema.clone())
                .or_insert_with(|| dbms_core::Schema { name: schema.clone(), ..Default::default() });
            match text(&r, 2).as_str() {
                "U" => {
                    let table = Table {
                        schema: Some(schema.clone()),
                        name: name.clone(),
                        comment: opt(&r, 4),
                        ..Default::default()
                    };
                    tables.insert((schema, name), table);
                }
                "V" => {
                    let view = View { name: name.clone(), definition: text(&r, 3), ..Default::default() };
                    views.insert((schema, name), view);
                }
                "SO" => entry.sequences.push(name),
                kind => entry.routines.push(Routine { name, function: kind != "P" }),
            }
        }

        for r in self
            .fetch(&format!(
                "SELECT s.name, o.name, c.name, t.name, CAST(c.max_length AS int), CAST(c.precision AS int), \
                 CAST(c.scale AS int), c.is_nullable, d.definition, c.is_identity, cc.definition, c.collation_name \
                 {from} JOIN sys.columns c ON c.object_id = o.object_id \
                 JOIN sys.types t ON t.user_type_id = c.user_type_id \
                 LEFT JOIN sys.default_constraints d ON d.object_id = c.default_object_id \
                 LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND {filter} \
                 ORDER BY s.name, o.name, c.column_id"
            ))
            .await?
        {
            let key = (text(&r, 0), text(&r, 1));
            let length = opt(&r, 4).and_then(|n| n.parse().ok()).unwrap_or(0);
            let column = Column {
                name: text(&r, 2),
                data_type: type_name(&text(&r, 3), length, number(&r, 5).unwrap_or(0), number(&r, 6).unwrap_or(0)),
                nullable: flag(&r, 7),
                default: opt(&r, 8),
                auto_increment: flag(&r, 9),
                generated: opt(&r, 10),
                // Only a collation other than the database default matters, and that is not known here.
                collation: None,
                comment: None,
            };
            if let Some(table) = tables.get_mut(&key) {
                table.columns.push(column);
            } else if let Some(view) = views.get_mut(&key) {
                view.columns.push(column);
            }
        }

        for r in self
            .fetch(&format!(
                "SELECT s.name, o.name, i.name, i.is_unique, i.is_primary_key, i.type_desc, c.name, \
                 k.is_descending_key, i.filter_definition {from} \
                 JOIN sys.indexes i ON i.object_id = o.object_id AND i.index_id > 0 AND i.is_hypothetical = 0 \
                 JOIN sys.index_columns k ON k.object_id = i.object_id AND k.index_id = i.index_id \
                 AND k.is_included_column = 0 \
                 JOIN sys.columns c ON c.object_id = k.object_id AND c.column_id = k.column_id \
                 WHERE o.type = 'U' AND {filter} ORDER BY s.name, o.name, i.name, k.key_ordinal"
            ))
            .await?
        {
            let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) else { continue };
            let name = text(&r, 2);
            if flag(&r, 4) {
                table.primary_key_name = Some(name);
                table.primary_key.push(text(&r, 6));
                continue;
            }
            if table.indexes.last().is_none_or(|i| i.name != name) {
                // The default kind is left out.
                let kind = opt(&r, 5).filter(|k| k != "NONCLUSTERED");
                table.indexes.push(Index {
                    name,
                    unique: flag(&r, 3),
                    kind,
                    predicate: opt(&r, 8),
                    ..Default::default()
                });
            }
            if let Some(index) = table.indexes.last_mut() {
                index.columns.push(IndexColumn { name: text(&r, 6), descending: flag(&r, 7) });
            }
        }

        for r in self
            .fetch(&format!(
                "SELECT s.name, o.name, f.name, c.name, rs.name, ro.name, rc.name, \
                 CAST(f.delete_referential_action AS int), CAST(f.update_referential_action AS int) {from} \
                 JOIN sys.foreign_keys f ON f.parent_object_id = o.object_id \
                 JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id \
                 JOIN sys.columns c ON c.object_id = k.parent_object_id AND c.column_id = k.parent_column_id \
                 JOIN sys.objects ro ON ro.object_id = k.referenced_object_id \
                 JOIN sys.schemas rs ON rs.schema_id = ro.schema_id \
                 JOIN sys.columns rc ON rc.object_id = k.referenced_object_id AND rc.column_id = k.referenced_column_id \
                 WHERE {filter} ORDER BY s.name, o.name, f.name, k.constraint_column_id"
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
                    on_delete: action(number(&r, 7)),
                    on_update: action(number(&r, 8)),
                    ..Default::default()
                });
            }
            if let Some(key) = table.foreign_keys.last_mut() {
                key.columns.push(text(&r, 3));
                key.ref_columns.push(text(&r, 6));
            }
        }

        for r in self
            .fetch(&format!(
                "SELECT s.name, o.name, c.definition, c.name {from} JOIN sys.check_constraints c \
                 ON c.parent_object_id = o.object_id WHERE {filter}"
            ))
            .await?
        {
            if let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) {
                table.checks.push(text(&r, 2));
                table.check_names.push(text(&r, 3));
            }
        }

        // Sizes need VIEW DATABASE STATE; without it the tree only lacks the counts.
        let sizes = self
            .fetch(&format!(
                "SELECT s.name, o.name, SUM(CASE WHEN p.index_id < 2 THEN p.row_count ELSE 0 END), \
                 SUM(p.reserved_page_count) * 8192 {from} JOIN sys.dm_db_partition_stats p \
                 ON p.object_id = o.object_id WHERE o.type = 'U' AND {filter} GROUP BY s.name, o.name"
            ))
            .await
            .unwrap_or_default();
        for r in sizes {
            if let Some(table) = tables.get_mut(&(text(&r, 0), text(&r, 1))) {
                table.row_estimate = number(&r, 2);
                table.size_bytes = number(&r, 3);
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
        // A stream has to outlive the borrow of the driver, so its connection is not pooled again.
        let conn = self.conn().await?;
        let (out, mut incoming) = mpsc::channel(2);
        let statement = sql.to_owned();
        let task = tokio::spawn(async move { run(conn, &statement, &opts, &out).await.1 });
        let columns = match incoming.recv().await {
            Some(Batch::Columns(columns)) => columns,
            // No result set, or a failure before one.
            _ => {
                task.await.map_err(|e| DbError::Other(e.to_string()))??;
                return Ok(QueryResult { columns: Vec::new(), rows: Box::pin(futures_util::stream::empty()) });
            }
        };
        let rows = async_stream::try_stream! {
            while let Some(batch) = incoming.recv().await {
                if let Batch::Rows(rows) = batch {
                    yield rows;
                }
            }
            task.await.map_err(|e| DbError::Other(e.to_string()))??;
        };
        Ok(QueryResult { columns, rows: Box::pin(rows) })
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        // `SET` and `USE` must not reach other statements, so the connection is not pooled again.
        self.session().await?.execute(sql).await
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let owned = owned(params);
        let borrowed: Vec<&dyn ToSql> = owned.iter().map(AsRef::as_ref).collect();
        let mut conn = self.conn().await?;
        let done = conn.execute(sql, &borrowed).await.map(|r| r.total()).map_err(map_err);
        // The values travel apart from the text, which runs in its own scope; nothing lingers.
        if !matches!(done, Err(DbError::Connect(_) | DbError::Tls(_))) {
            self.release(conn);
        }
        Ok(ExecResult { rows_affected: done? })
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let conn = self.conn().await?;
        Ok(Box::new(MsSqlSession { config: self.config.clone(), timeout: self.timeout, conn: Some(conn) }))
    }

    async fn apply(&self, statements: &[String]) -> Result<()> {
        let mut conn = self.conn().await?;
        let statements = statements.to_vec();
        // A task of its own, so that a dropped caller cannot leave the transaction open.
        let task = tokio::spawn(async move {
            fetch_on(&mut conn, "SET XACT_ABORT ON; BEGIN TRANSACTION").await?;
            let mut outcome = Ok(());
            for statement in &statements {
                outcome = fetch_on(&mut conn, statement).await.map(drop);
                if outcome.is_err() {
                    break;
                }
            }
            let end = if outcome.is_ok() { "COMMIT" } else { "IF @@TRANCOUNT > 0 ROLLBACK" };
            let ended = fetch_on(&mut conn, end).await.map(drop);
            outcome.and(ended)
        });
        task.await.map_err(|e| DbError::Other(e.to_string()))?
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        // Not released: with showplan on it would only describe the next caller's statements.
        let mut conn = self.conn().await?;
        fetch_on(&mut conn, "SET SHOWPLAN_XML ON").await?;
        let rows = fetch_on(&mut conn, &sql).await?;
        explain::showplan_xml(&rows.first().map(|r| text(r, 0)).unwrap_or_default())
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let missing = || DbError::Other(format!("no object named {}", object.name));
        if object.kind == ObjectKind::Table {
            let scope = Scope { database: None, schema: object.schema.clone() };
            let catalog = self.catalog(&scope).await?;
            let table = catalog
                .schemas
                .into_iter()
                .flat_map(|s| s.tables)
                .find(|t| t.name.eq_ignore_ascii_case(&object.name))
                .ok_or_else(missing)?;
            let statements = ddl::render(D, &SchemaChange::CreateTable(Box::new(table)))?;
            return Ok(statements.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n"));
        }
        let name = D.literal(&D.qualify(object.schema.as_deref(), &object.name));
        let rows = self.fetch(&format!("SELECT OBJECT_DEFINITION(OBJECT_ID({name}))")).await?;
        rows.first().and_then(|r| opt(r, 0)).ok_or_else(missing)
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        crate::admin::stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Ok(Box::new(crate::admin::SqlAdmin(self)))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        // The running statement watches the token.
        token.mark_cancelled();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_types_are_written_as_the_server_writes_them() {
        assert_eq!([decimal(-5, 2), decimal(123_456, 2), decimal(7, 0)], ["-0.05", "1234.56", "7"]);
        assert_eq!(type_name("nvarchar", 160, 0, 0), "nvarchar(80)");
        assert_eq!(type_name("varchar", -1, 0, 0), "varchar(max)");
        assert_eq!(type_name("decimal", 9, 10, 2), "decimal(10,2)");
        assert_eq!(type_name("datetime2", 8, 27, 7), "datetime2");
    }

    #[test]
    fn fractions_are_cut_to_what_the_type_holds() {
        let cut = |s: &str, n| super::fraction(super::Value::Text(s.into()), n);
        assert_eq!(cut("2024-01-01 00:00:00.003333333", 3), super::Value::Text("2024-01-01 00:00:00.003".into()));
        assert_eq!(cut("10:00:00.123456700 +02:00", 7), super::Value::Text("10:00:00.1234567 +02:00".into()));
        assert_eq!(cut("10:00:00", 3), super::Value::Text("10:00:00".into()));
    }
}
