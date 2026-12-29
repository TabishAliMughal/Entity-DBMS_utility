//! DuckDB files and in-memory databases. Parquet and CSV files open as tables of an in-memory one.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ::duckdb::arrow::array::{Array, AsArray, RecordBatch};
use ::duckdb::arrow::datatypes::{self as arrow, DataType};
use ::duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use ::duckdb::{AccessMode, Config, Connection, InterruptHandle};
use async_trait::async_trait;
use dbms_core::*;
use tokio::sync::mpsc;

const D: Dialect = Dialect::DuckDb;
/// Separates the items of a list column in catalog queries.
const SEP: char = '\u{1f}';

/// Cancel token to the connection running its statement.
type Running = Arc<Mutex<HashMap<u64, Arc<InterruptHandle>>>>;

pub struct DuckDbDriver {
    /// Never runs statements itself; every operation works on a clone of it.
    root: Mutex<Connection>,
    running: Running,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn map_err(error: ::duckdb::Error) -> DbError {
    let message = match error {
        ::duckdb::Error::DuckDBFailure(_, Some(message)) => message,
        other => other.to_string(),
    };
    if message.starts_with("Parser Error") {
        DbError::Syntax { message, line: None, column: None }
    } else if message.starts_with("INTERRUPT") {
        DbError::Cancelled
    } else if message.starts_with("Permission Error") || message.contains("read-only mode") {
        DbError::Permission(message)
    } else if message.starts_with("IO Error") {
        DbError::Connect(message)
    } else {
        DbError::Other(message)
    }
}

/// DuckDB is in-process and blocking; every call runs on a blocking thread.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|e| DbError::Other(e.to_string()))?
}

fn cells(column: &dyn Array, out: &mut [Row]) -> Result<()> {
    let options = FormatOptions::default();
    let other = |e: ::duckdb::arrow::error::ArrowError| DbError::Other(e.to_string());
    let formatter = ArrayFormatter::try_new(column, &options).map_err(other)?;
    let kind = column.data_type();
    for (i, row) in out.iter_mut().enumerate() {
        let value = if column.is_null(i) || *kind == DataType::Null {
            Value::Null
        } else {
            let text = || formatter.value(i).try_to_string().map_err(other);
            match kind {
                DataType::Boolean => Value::Bool(column.as_boolean().value(i)),
                DataType::Int8 => Value::Int(column.as_primitive::<arrow::Int8Type>().value(i).into()),
                DataType::Int16 => Value::Int(column.as_primitive::<arrow::Int16Type>().value(i).into()),
                DataType::Int32 => Value::Int(column.as_primitive::<arrow::Int32Type>().value(i).into()),
                DataType::Int64 => Value::Int(column.as_primitive::<arrow::Int64Type>().value(i)),
                DataType::UInt8 => Value::UInt(column.as_primitive::<arrow::UInt8Type>().value(i).into()),
                DataType::UInt16 => Value::UInt(column.as_primitive::<arrow::UInt16Type>().value(i).into()),
                DataType::UInt32 => Value::UInt(column.as_primitive::<arrow::UInt32Type>().value(i).into()),
                DataType::UInt64 => Value::UInt(column.as_primitive::<arrow::UInt64Type>().value(i)),
                DataType::Float32 => Value::Float(column.as_primitive::<arrow::Float32Type>().value(i).into()),
                DataType::Float64 => Value::Float(column.as_primitive::<arrow::Float64Type>().value(i)),
                DataType::Binary => Value::Bytes(column.as_binary::<i32>().value(i).to_vec()),
                DataType::LargeBinary => Value::Bytes(column.as_binary::<i64>().value(i).to_vec()),
                DataType::Decimal128(..) | DataType::Decimal256(..) => Value::Decimal(text()?),
                DataType::Date32 | DataType::Time64(_) | DataType::Timestamp(..) | DataType::Interval(_) => {
                    Value::Temporal(text()?)
                }
                _ => Value::Text(text()?),
            }
        };
        row.push(value);
    }
    Ok(())
}

fn decode(batch: &RecordBatch) -> Result<Vec<Row>> {
    let mut rows: Vec<Row> = (0..batch.num_rows()).map(|_| Vec::with_capacity(batch.num_columns())).collect();
    for column in batch.columns() {
        cells(column, &mut rows)?;
    }
    Ok(rows)
}

/// Statements whose result is a row count or nothing, not a table of their own.
fn writes(sql: &str) -> bool {
    let words = [
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "TRUNCATE",
        "CREATE",
        "DROP",
        "ALTER",
        "BEGIN",
        "START",
        "COMMIT",
        "ROLLBACK",
        "SET",
        "RESET",
        "USE",
        "ATTACH",
        "DETACH",
        "INSTALL",
        "LOAD",
        "CHECKPOINT",
        "COPY",
        "VACUUM",
        "ANALYZE",
        "COMMENT",
        "EXPORT",
        "IMPORT",
    ];
    words.contains(&dbms_core::sql::first_word(sql).as_str()) && !sql.to_ascii_lowercase().contains("returning")
}

/// Runs `sql` and hands its result to `emit` in order; `emit` returns false when nobody listens.
fn run(conn: &Connection, sql: &str, opts: &QueryOpts, emit: &mut dyn FnMut(Batch) -> bool) -> Result<()> {
    let cancel = &opts.cancel;
    let stopped = || if cancel.is_cancelled() { Err(DbError::Cancelled) } else { Ok(()) };
    stopped()?;
    let mut statement = conn.prepare(sql).map_err(map_err)?;
    if writes(sql) {
        let affected = statement.execute([]).map_err(map_err)?;
        emit(Batch::Affected(affected as u64));
        return Ok(());
    }
    let stream = statement.stream_arrow([]).map_err(map_err)?;
    let columns = stream
        .get_schema()
        .fields()
        .iter()
        .map(|f| ResultColumn { name: f.name().clone(), data_type: type_name(f.data_type()) })
        .collect();
    if !emit(Batch::Columns(columns)) {
        return Ok(());
    }
    let size = opts.chunk_rows.max(1);
    let mut chunk = Vec::new();
    for batch in stream {
        stopped()?;
        chunk.append(&mut decode(&batch.map_err(map_err)?)?);
        while chunk.len() >= size {
            let rest = chunk.split_off(size);
            if !emit(Batch::Rows(std::mem::replace(&mut chunk, rest))) {
                return Ok(());
            }
        }
    }
    // An interrupted stream can end as if it were complete.
    stopped()?;
    if !chunk.is_empty() {
        emit(Batch::Rows(chunk));
    }
    Ok(())
}

fn type_name(kind: &DataType) -> String {
    match kind {
        DataType::Boolean => "BOOLEAN".into(),
        DataType::Int8 => "TINYINT".into(),
        DataType::Int16 => "SMALLINT".into(),
        DataType::Int32 => "INTEGER".into(),
        DataType::Int64 => "BIGINT".into(),
        DataType::UInt8 => "UTINYINT".into(),
        DataType::UInt16 => "USMALLINT".into(),
        DataType::UInt32 => "UINTEGER".into(),
        DataType::UInt64 => "UBIGINT".into(),
        DataType::Float32 => "FLOAT".into(),
        DataType::Float64 => "DOUBLE".into(),
        DataType::Utf8 | DataType::LargeUtf8 => "VARCHAR".into(),
        DataType::Binary | DataType::LargeBinary => "BLOB".into(),
        DataType::Decimal128(precision, scale) => format!("DECIMAL({precision},{scale})"),
        DataType::Date32 => "DATE".into(),
        DataType::Time64(_) => "TIME".into(),
        DataType::Timestamp(_, None) => "TIMESTAMP".into(),
        DataType::Timestamp(..) => "TIMESTAMPTZ".into(),
        DataType::Interval(_) => "INTERVAL".into(),
        other => other.to_string(),
    }
}

/// Keeps a cancel token pointing at the connection while its statement runs.
struct Registered {
    running: Running,
    id: u64,
}

impl Registered {
    fn new(running: &Running, conn: &Connection, id: u64) -> Self {
        lock(running).insert(id, conn.interrupt_handle());
        Self { running: running.clone(), id }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        lock(&self.running).remove(&self.id);
    }
}

/// All rows of a catalog query.
fn fetch(conn: &Connection, sql: &str) -> Result<DataSet> {
    let mut set = DataSet::default();
    run(conn, sql, &QueryOpts::default(), &mut |batch| {
        match batch {
            Batch::Columns(columns) => set.columns = columns,
            Batch::Rows(mut rows) => set.rows.append(&mut rows),
            Batch::Affected(_) => {}
        }
        true
    })?;
    Ok(set)
}

fn opt(row: &Row, i: usize) -> Option<String> {
    match row.get(i)? {
        Value::Null => None,
        Value::Bool(v) => Some(v.to_string()),
        Value::Int(v) => Some(v.to_string()),
        Value::UInt(v) => Some(v.to_string()),
        Value::Float(v) => Some(v.to_string()),
        Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => Some(v.clone()),
        Value::Bytes(v) => Some(String::from_utf8_lossy(v).into_owned()),
    }
}

fn text(row: &Row, i: usize) -> String {
    opt(row, i).unwrap_or_default()
}

fn list(row: &Row, i: usize) -> Vec<String> {
    opt(row, i).map(|s| s.split(SEP).map(str::to_owned).collect()).unwrap_or_default()
}

/// Columns of an index from the `expressions` text, for example `['"name"', hired]`. `None` when
/// a part is not a plain column.
fn index_columns(expressions: &str, table: &[Column]) -> Option<Vec<IndexColumn>> {
    expressions
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(", ")
        .map(|part| {
            let name = part.trim().trim_matches('\'').trim_matches('"');
            table.iter().any(|c| c.name == name).then(|| IndexColumn { name: name.to_owned(), descending: false })
        })
        .collect()
}

fn read_catalog(conn: &Connection, scope: &Scope) -> Result<Catalog> {
    let database = match &scope.database {
        Some(database) => D.literal(database),
        None => "current_database()".into(),
    };
    let sep = format!("chr({})", SEP as u32);
    let filter = |column: &str| {
        let mut sql = format!("database_name = {database}");
        if let Some(schema) = &scope.schema {
            sql.push_str(&format!(" AND {column} = {}", D.literal(schema)));
        }
        sql
    };
    let query = |select: &str, from: &str, more: &str| {
        fetch(conn, &format!("SELECT {select} FROM {from} WHERE {} {more}", filter("schema_name")))
    };
    let schemas = query("DISTINCT schema_name", "duckdb_schemas()", "ORDER BY 1")?;
    let tables = query("schema_name, table_name, comment", "duckdb_tables()", "AND NOT internal ORDER BY 1, 2")?;
    let views = query("schema_name, view_name, sql", "duckdb_views()", "AND NOT internal ORDER BY 1, 2")?;
    let columns = query(
        "schema_name, table_name, column_name, data_type, is_nullable, column_default, comment",
        "duckdb_columns()",
        "AND NOT internal ORDER BY 1, 2, column_index",
    )?;
    let constraints = query(
        &format!(
            "schema_name, table_name, constraint_type, array_to_string(constraint_column_names, {sep}), \
             referenced_table, array_to_string(referenced_column_names, {sep}), expression, constraint_name"
        ),
        "duckdb_constraints()",
        "ORDER BY 1, 2, constraint_index",
    )?;
    let indexes =
        query("schema_name, table_name, index_name, is_unique, expressions", "duckdb_indexes()", "ORDER BY 1, 2, 3")?;
    let macros = query(
        "DISTINCT schema_name, function_name",
        "duckdb_functions()",
        "AND NOT internal AND function_type IN ('macro', 'table_macro') ORDER BY 1, 2",
    )?;
    let sequences = query("schema_name, sequence_name", "duckdb_sequences()", "ORDER BY 1, 2")?;

    let columns_of = |schema: &str, table: &str| -> Vec<Column> {
        columns
            .rows
            .iter()
            .filter(|r| text(r, 0) == schema && text(r, 1) == table)
            .map(|r| Column {
                name: text(r, 2),
                data_type: text(r, 3),
                nullable: text(r, 4) == "true",
                default: opt(r, 5),
                comment: opt(r, 6),
                ..Default::default()
            })
            .collect()
    };
    let mut catalog = Catalog::default();
    for name in schemas.rows.iter().map(|r| text(r, 0)) {
        let mut schema = Schema { name: name.clone(), ..Default::default() };
        let mine = |r: &&Row| text(r, 0) == name;
        for row in tables.rows.iter().filter(mine) {
            let table_name = text(row, 1);
            let mut table = Table {
                schema: (name != "main").then(|| name.clone()),
                name: table_name.clone(),
                columns: columns_of(&name, &table_name),
                comment: opt(row, 2),
                ..Default::default()
            };
            for c in constraints.rows.iter().filter(mine).filter(|r| text(r, 1) == table_name) {
                let names = list(c, 3);
                match text(c, 2).as_str() {
                    "PRIMARY KEY" => {
                        table.primary_key_name = opt(c, 7);
                        table.primary_key = names;
                    }
                    "FOREIGN KEY" => table.foreign_keys.push(ForeignKey {
                        name: text(c, 7),
                        columns: names,
                        ref_table: text(c, 4),
                        ref_columns: list(c, 5),
                        ..Default::default()
                    }),
                    "UNIQUE" => table.indexes.push(Index {
                        name: text(c, 7),
                        columns: names.into_iter().map(|name| IndexColumn { name, descending: false }).collect(),
                        unique: true,
                        ..Default::default()
                    }),
                    "CHECK" => table.checks.extend(opt(c, 6)),
                    _ => {}
                }
            }
            for i in indexes.rows.iter().filter(mine).filter(|r| text(r, 1) == table_name) {
                match index_columns(&text(i, 4), &table.columns) {
                    Some(columns) => table.indexes.push(Index {
                        name: text(i, 2),
                        columns,
                        unique: text(i, 3) == "true",
                        ..Default::default()
                    }),
                    None => table.rebuild_blockers.push(format!("expression index {}", text(i, 2))),
                }
            }
            table.indexes.sort_by(|a, b| a.name.cmp(&b.name));
            table.foreign_keys.sort_by(|a, b| a.name.cmp(&b.name));
            schema.tables.push(table);
        }
        for row in views.rows.iter().filter(mine) {
            let view = text(row, 1);
            schema.views.push(View {
                columns: columns_of(&name, &view),
                definition: text(row, 2),
                name: view,
                materialized: false,
            });
        }
        schema.routines =
            macros.rows.iter().filter(mine).map(|r| Routine { name: text(r, 1), function: true }).collect();
        schema.sequences = sequences.rows.iter().filter(mine).map(|r| text(r, 1)).collect();
        catalog.schemas.push(schema);
    }
    Ok(catalog)
}

fn read_ddl(conn: &Connection, object: &ObjectRef) -> Result<String> {
    let schema = D.literal(object.schema.as_deref().unwrap_or("main"));
    let name = D.literal(&object.name);
    let at =
        |column: &str| format!("database_name = current_database() AND schema_name = {schema} AND {column} = {name}");
    let sql = match object.kind {
        ObjectKind::Table => format!(
            "SELECT sql FROM duckdb_tables() WHERE {} UNION ALL \
             SELECT sql FROM duckdb_indexes() WHERE sql IS NOT NULL AND {}",
            at("table_name"),
            at("table_name")
        ),
        ObjectKind::View => format!("SELECT sql FROM duckdb_views() WHERE {}", at("view_name")),
        ObjectKind::Sequence => format!("SELECT sql FROM duckdb_sequences() WHERE {}", at("sequence_name")),
        ObjectKind::Routine => format!(
            "SELECT 'CREATE MACRO ' || function_name || '(' || array_to_string(parameters, ', ') || ') AS ' || \
             CASE function_type WHEN 'table_macro' THEN 'TABLE ' ELSE '' END || macro_definition \
             FROM duckdb_functions() WHERE {}",
            at("function_name")
        ),
        _ => return Err(DbError::Unsupported("this object kind in DuckDB".into())),
    };
    let scripts: Vec<String> = fetch(conn, &sql)?
        .rows
        .iter()
        .filter_map(|r| opt(r, 0))
        .map(|s| format!("{};", s.trim_end().trim_end_matches(';')))
        .collect();
    if scripts.is_empty() {
        return Err(DbError::Other(format!("no object named {}", object.name)));
    }
    Ok(scripts.join("\n"))
}

/// The node of `EXPLAIN (FORMAT JSON)`.
fn plan(node: &serde_json::Value) -> Plan {
    let extra = node["extra_info"].as_object();
    let detail = extra
        .into_iter()
        .flatten()
        .filter(|(key, _)| *key != "Estimated Cardinality")
        .map(|(key, value)| match value.as_str() {
            Some(text) => format!("{key}: {text}"),
            None => format!("{key}: {value}"),
        })
        .collect::<Vec<_>>()
        .join("; ");
    Plan {
        operation: node["name"].as_str().unwrap_or_default().trim().to_owned(),
        detail,
        rows: extra.and_then(|e| e.get("Estimated Cardinality")?.as_str()?.parse().ok()),
        cost: None,
        children: node["children"].as_array().into_iter().flatten().map(plan).collect(),
    }
}

impl DuckDbDriver {
    /// Opens `path`: `:memory:`, a database file, or a Parquet or CSV file to query as a table.
    /// A missing file is an error unless `create`.
    pub async fn open(path: &Path, read_only: bool, create: bool) -> Result<Self> {
        let path = path.to_owned();
        let root = blocking(move || {
            if path.as_os_str() == ":memory:" {
                return Connection::open_in_memory().map_err(map_err);
            }
            let extension = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            let reader = match extension.as_str() {
                "parquet" => Some("read_parquet"),
                "csv" | "tsv" => Some("read_csv"),
                _ => None,
            };
            if !(path.is_file() || (create && !read_only && reader.is_none())) {
                return Err(DbError::Connect(format!("there is no file {}", path.display())));
            }
            if let Some(reader) = reader {
                let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let conn = Connection::open_in_memory().map_err(map_err)?;
                let file = D.literal(&path.display().to_string());
                conn.execute_batch(&format!("CREATE VIEW {} AS SELECT * FROM {reader}({file})", D.quote(&name)))
                    .map_err(map_err)?;
                return Ok(conn);
            }
            let mode = if read_only { AccessMode::ReadOnly } else { AccessMode::Automatic };
            let config = Config::default().access_mode(mode).map_err(map_err)?;
            Connection::open_with_flags(&path, config).map_err(map_err)
        })
        .await?;
        Ok(Self { root: Mutex::new(root), running: Running::default() })
    }

    fn conn(&self) -> Result<Connection> {
        lock(&self.root).try_clone().map_err(map_err)
    }

    async fn with<T: Send + 'static>(&self, work: impl FnOnce(&Connection) -> Result<T> + Send + 'static) -> Result<T> {
        let conn = self.conn()?;
        blocking(move || work(&conn)).await
    }
}

struct DuckDbSession {
    conn: Arc<Mutex<Connection>>,
    running: Running,
}

#[async_trait]
impl Session for DuckDbSession {
    async fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        let (conn, sql) = (self.conn.clone(), sql.to_owned());
        blocking(move || execute_on(&lock(&conn), &sql)).await
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        let (conn, sql, running) = (self.conn.clone(), sql.to_owned(), self.running.clone());
        blocking(move || {
            let conn = lock(&conn);
            let _registered = Registered::new(&running, &conn, opts.cancel.id());
            run(&conn, &sql, &opts, &mut |batch| out.blocking_send(batch).is_ok())
        })
        .await
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        let conn = self.conn;
        // Fails harmlessly when no transaction is open.
        blocking(move || {
            let _ = lock(&conn).execute_batch("ROLLBACK");
            Ok(())
        })
        .await
    }
}

fn execute_on(conn: &Connection, sql: &str) -> Result<ExecResult> {
    // `prepare` runs all statements of a script but the last.
    let rows = conn.prepare(sql).and_then(|mut s| s.execute([])).map_err(map_err)?;
    Ok(ExecResult { rows_affected: rows as u64 })
}

#[async_trait]
impl Driver for DuckDbDriver {
    fn kind(&self) -> Engine {
        Engine::DuckDb
    }

    async fn ping(&self) -> Result<ServerInfo> {
        self.with(|conn| Ok(ServerInfo { version: conn.version().map_err(map_err)?, flavour: None })).await
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let scope = scope.clone();
        self.with(move |conn| read_catalog(conn, &scope)).await
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        let conn = self.conn()?;
        let registered = Registered::new(&self.running, &conn, opts.cancel.id());
        let sql = sql.to_owned();
        let (out, mut incoming) = mpsc::channel(2);
        tokio::task::spawn_blocking(move || {
            let _registered = registered;
            let done = run(&conn, &sql, &opts, &mut |batch| out.blocking_send(Ok(batch)).is_ok());
            if let Err(e) = done {
                let _ = out.blocking_send(Err(e));
            }
        });
        let columns = match incoming.recv().await {
            Some(Ok(Batch::Columns(columns))) => columns,
            Some(Err(e)) => return Err(e),
            _ => Vec::new(),
        };
        let rows = async_stream::try_stream! {
            while let Some(batch) = incoming.recv().await {
                if let Batch::Rows(rows) = batch? {
                    yield rows;
                }
            }
        };
        Ok(QueryResult { columns, rows: Box::pin(rows) })
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        let sql = sql.to_owned();
        self.with(move |conn| execute_on(conn, &sql)).await
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        use ::duckdb::types::Value as Bound;
        let sql = sql.to_owned();
        let params: Vec<Bound> = params
            .iter()
            .map(|value| match value {
                Value::Null => Bound::Null,
                Value::Bool(v) => Bound::Boolean(*v),
                Value::Int(v) => Bound::BigInt(*v),
                Value::UInt(v) => Bound::UBigInt(*v),
                Value::Float(v) => Bound::Double(*v),
                Value::Bytes(v) => Bound::Blob(v.clone()),
                Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => Bound::Text(v.clone()),
            })
            .collect();
        self.with(move |conn| {
            let mut statement = conn.prepare(&sql).map_err(map_err)?;
            let rows = statement.execute(::duckdb::params_from_iter(params)).map_err(map_err)?;
            Ok(ExecResult { rows_affected: rows as u64 })
        })
        .await
    }

    async fn apply(&self, statements: &[String]) -> Result<()> {
        let statements = statements.to_vec();
        self.with(move |conn| {
            conn.execute_batch("BEGIN").map_err(map_err)?;
            let done = statements.iter().try_for_each(|s| conn.execute_batch(s));
            match done.and_then(|()| conn.execute_batch("COMMIT")) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(map_err(e))
                }
            }
        })
        .await
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        Ok(Box::new(DuckDbSession { conn: Arc::new(Mutex::new(self.conn()?)), running: self.running.clone() }))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        let sql = format!("EXPLAIN (FORMAT JSON) {sql}");
        let set = self.with(move |conn| fetch(conn, &sql)).await?;
        let json = set.rows.first().and_then(|r| opt(r, 1)).unwrap_or_default();
        let nodes: serde_json::Value = serde_json::from_str(&json).map_err(|e| DbError::Other(e.to_string()))?;
        let children: Vec<Plan> = nodes.as_array().into_iter().flatten().map(plan).collect();
        Ok(Plan { operation: "QUERY".into(), children, ..Default::default() })
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let object = object.clone();
        self.with(move |conn| read_ddl(conn, &object)).await
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        if kind != StatKind::RowCounts {
            return Err(DbError::Unsupported(format!("{kind:?} statistics in DuckDB")));
        }
        self.with(|conn| {
            let tables = fetch(
                conn,
                "SELECT schema_name, table_name FROM duckdb_tables() \
                 WHERE database_name = current_database() AND NOT internal ORDER BY 1, 2",
            )?;
            let counts: Vec<String> = tables
                .rows
                .iter()
                .map(|r| {
                    let (schema, table) = (text(r, 0), text(r, 1));
                    format!(
                        "SELECT {} AS name, COUNT(*) AS \"rows\" FROM {}",
                        D.literal(&table),
                        D.qualify(Some(&schema), &table)
                    )
                })
                .collect();
            if counts.is_empty() {
                return Ok(DataSet::default());
            }
            fetch(conn, &counts.join(" UNION ALL "))
        })
        .await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Err(DbError::Unsupported("user administration in DuckDB".into()))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        token.mark_cancelled();
        // An interrupt that arrives before the statement has started is lost, so it is repeated.
        loop {
            let handle = lock(&self.running).get(&token.id()).cloned();
            let Some(handle) = handle else { return Ok(()) };
            handle.interrupt();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
