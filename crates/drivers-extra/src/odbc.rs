//! Any database with a Windows ODBC driver: a DSN or connection string, the catalog read with the
//! ODBC metadata calls, and no explain, statistics or administration.
//!
//! ODBC offers no safe way to interrupt a running call, so cancel stops waiting at once and the
//! statement's connection is dropped when the driver returns.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use dbms_core::*;
use odbc_api::parameter::InputParameter;
use odbc_api::{
    Connection, ConnectionOptions, Cursor, CursorRow, DataType, IntoParameter as _, ResultSetMetadata as _, environment,
};
use tokio::sync::mpsc;

/// Idle connections kept for reuse.
const IDLE: usize = 4;

fn map_err(error: odbc_api::Error) -> DbError {
    let state = match &error {
        odbc_api::Error::Diagnostics { record, .. } => Some(record.state.0),
        _ => None,
    };
    let message = error.to_string();
    let Some(state) = state else { return DbError::Other(message) };
    match &state {
        b"28000" => DbError::Auth(message),
        b"42000" if message.to_ascii_lowercase().contains("syntax") => {
            DbError::Syntax { message, line: None, column: None }
        }
        b"HY008" => DbError::Cancelled,
        b"HYT00" | b"HYT01" => DbError::Timeout(message),
        [b'0', b'8', ..] | b"IM002" | b"IM003" => DbError::Connect(message),
        _ => DbError::Other(message),
    }
}

struct Inner {
    connection_string: String,
    idle: Mutex<Vec<Connection<'static>>>,
    timeout: Duration,
    read_only: bool,
}

impl Inner {
    fn open(&self) -> Result<Connection<'static>> {
        let options = ConnectionOptions {
            login_timeout_sec: Some(u32::try_from(self.timeout.as_secs()).unwrap_or(15)),
            ..Default::default()
        };
        environment()
            .map_err(map_err)?
            .connect_with_connection_string(&self.connection_string, options)
            .map_err(map_err)
    }

    fn take(&self) -> Result<Connection<'static>> {
        match self.idle.lock().unwrap_or_else(PoisonError::into_inner).pop() {
            Some(conn) => Ok(conn),
            None => self.open(),
        }
    }

    fn keep(&self, conn: Connection<'static>) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() < IDLE {
            idle.push(conn);
        }
    }

    /// Drivers differ on a read-only mode, so only statements that start like a read pass.
    fn check_read_only(&self, sql: &str) -> Result<()> {
        if self.read_only && !matches!(dbms_core::sql::first_word(sql).as_str(), "SELECT" | "WITH") {
            return Err(DbError::Permission("this connection is read-only".into()));
        }
        Ok(())
    }
}

fn type_name(kind: DataType) -> String {
    let size = |n: Option<std::num::NonZeroUsize>| n.map_or_else(String::new, |n| format!("({n})"));
    match kind {
        DataType::Char { length } => format!("CHAR{}", size(length)),
        DataType::Varchar { length } | DataType::WVarchar { length } => format!("VARCHAR{}", size(length)),
        DataType::WChar { length } => format!("NCHAR{}", size(length)),
        DataType::LongVarchar { .. } | DataType::WLongVarchar { .. } => "TEXT".into(),
        DataType::Binary { length } => format!("BINARY{}", size(length)),
        DataType::Varbinary { length } => format!("VARBINARY{}", size(length)),
        DataType::LongVarbinary { .. } => "BLOB".into(),
        DataType::Numeric { precision, scale } => format!("NUMERIC({precision},{scale})"),
        DataType::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
        DataType::Integer => "INTEGER".into(),
        DataType::SmallInt => "SMALLINT".into(),
        DataType::TinyInt => "TINYINT".into(),
        DataType::BigInt => "BIGINT".into(),
        DataType::Bit => "BIT".into(),
        DataType::Real => "REAL".into(),
        DataType::Float { .. } => "FLOAT".into(),
        DataType::Double => "DOUBLE".into(),
        DataType::Date => "DATE".into(),
        DataType::Time { .. } => "TIME".into(),
        DataType::Timestamp { .. } => "TIMESTAMP".into(),
        _ => "OTHER".into(),
    }
}

fn cell(row: &mut CursorRow<'_>, column: u16, kind: DataType, wide: &mut Vec<u16>) -> Result<Value> {
    if matches!(kind, DataType::Binary { .. } | DataType::Varbinary { .. } | DataType::LongVarbinary { .. }) {
        let mut bytes = Vec::new();
        let present = row.get_binary(column, &mut bytes).map_err(map_err)?;
        return Ok(if present { Value::Bytes(bytes) } else { Value::Null });
    }
    // UTF-16, because the narrow form uses the machine's code page.
    if !row.get_wide_text(column, wide).map_err(map_err)? {
        return Ok(Value::Null);
    }
    let text = String::from_utf16_lossy(wide);
    Ok(match kind {
        DataType::Integer | DataType::SmallInt | DataType::TinyInt | DataType::BigInt => {
            text.parse().map_or_else(|_| Value::Decimal(text), Value::Int)
        }
        DataType::Bit => Value::Bool(text == "1"),
        DataType::Real | DataType::Float { .. } | DataType::Double => {
            text.parse().map_or_else(|_| Value::Text(text), Value::Float)
        }
        DataType::Numeric { .. } | DataType::Decimal { .. } => Value::Decimal(text),
        DataType::Date | DataType::Time { .. } | DataType::Timestamp { .. } => Value::Temporal(text),
        _ => Value::Text(text),
    })
}

/// Sends the rows of a cursor; `emit` returns false when nobody listens.
fn read(mut cursor: impl Cursor, cancel: &CancelToken, size: usize, emit: &mut dyn FnMut(Batch) -> bool) -> Result<()> {
    let count = u16::try_from(cursor.num_result_cols().map_err(map_err)?).unwrap_or(0);
    let mut kinds = Vec::new();
    let mut columns = Vec::new();
    for i in 1..=count {
        let kind = cursor.col_data_type(i).map_err(map_err)?;
        columns.push(ResultColumn { name: cursor.col_name(i).map_err(map_err)?, data_type: type_name(kind) });
        kinds.push(kind);
    }
    if !emit(Batch::Columns(columns)) {
        return Ok(());
    }
    let (mut chunk, mut wide) = (Vec::new(), Vec::new());
    // shortcut: one round trip per cell; bind row buffers if large results prove slow.
    while let Some(mut row) = cursor.next_row().map_err(map_err)? {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let values = (1..=count).zip(&kinds).map(|(i, &k)| cell(&mut row, i, k, &mut wide));
        chunk.push(values.collect::<Result<Row>>()?);
        if chunk.len() >= size && !emit(Batch::Rows(std::mem::take(&mut chunk))) {
            return Ok(());
        }
    }
    if !chunk.is_empty() {
        emit(Batch::Rows(chunk));
    }
    Ok(())
}

fn run(conn: &Connection<'_>, sql: &str, opts: &QueryOpts, emit: &mut dyn FnMut(Batch) -> bool) -> Result<()> {
    if opts.cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }
    let mut statement = conn.preallocate().map_err(map_err)?;
    if let Some(mut cursor) = statement.execute(sql, ()).map_err(map_err)?
        && cursor.num_result_cols().map_err(map_err)? > 0
    {
        return read(cursor, &opts.cancel, opts.chunk_rows.max(1), emit);
    }
    let rows = statement.row_count().map_err(map_err)?.unwrap_or(0);
    emit(Batch::Affected(rows as u64));
    Ok(())
}

/// Every row of a metadata cursor.
fn rows_of(cursor: std::result::Result<impl Cursor, odbc_api::Error>) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    read(cursor.map_err(map_err)?, &CancelToken::new(), 500, &mut |batch| {
        if let Batch::Rows(mut chunk) = batch {
            rows.append(&mut chunk);
        }
        true
    })?;
    Ok(rows)
}

fn opt(row: &Row, i: usize) -> Option<String> {
    match row.get(i)? {
        Value::Null => None,
        Value::Int(v) => Some(v.to_string()),
        Value::Bool(v) => Some(u8::from(*v).to_string()),
        Value::Decimal(v) | Value::Text(v) | Value::Temporal(v) => Some(v.clone()),
        _ => None,
    }
}

fn text(row: &Row, i: usize) -> String {
    opt(row, i).unwrap_or_default()
}

fn fk_action(rule: &str) -> FkAction {
    match rule {
        "0" => FkAction::Cascade,
        "1" => FkAction::Restrict,
        "2" => FkAction::SetNull,
        "4" => FkAction::SetDefault,
        _ => FkAction::NoAction,
    }
}

/// Schemas that hold the server's own catalog.
fn system(schema: &str) -> bool {
    matches!(schema.to_ascii_lowercase().as_str(), "information_schema" | "sys" | "pg_catalog" | "performance_schema")
}

fn read_catalog(conn: &Connection<'_>, scope: &Scope) -> Result<Catalog> {
    let database = scope.database.clone().map_or_else(|| conn.current_catalog().map_err(map_err), Ok)?;
    let schema_pattern = scope.schema.clone().unwrap_or_else(|| "%".into());
    let mut statement = conn.preallocate().map_err(map_err)?;
    // catalog, schema, name, type, remarks
    let listed = rows_of(statement.tables_cursor(&database, &schema_pattern, "%", "'TABLE','VIEW'"))?;
    let mut schemas: Vec<Schema> = Vec::new();
    for t in listed.iter().filter(|t| !system(&text(t, 1))) {
        let (schema, name) = (text(t, 1), text(t, 2));
        let qualified = Some(schema.clone()).filter(|s| !s.is_empty());
        let columns: Vec<Column> = rows_of(statement.columns_cursor(&database, &schema, &name, "%"))?
            .iter()
            // The names are patterns, so `_` can match other tables.
            .filter(|c| text(c, 2) == name && text(c, 1) == schema)
            .map(|c| {
                let kind = text(c, 5);
                let lower = kind.to_ascii_lowercase();
                let sized = lower.contains("char") || lower.contains("binary");
                let data_type = match (opt(c, 6), opt(c, 8)) {
                    (Some(size), Some(scale)) if lower == "decimal" || lower == "numeric" => {
                        format!("{kind}({size},{scale})")
                    }
                    (Some(size), _) if sized && size != "0" => format!("{kind}({size})"),
                    _ => kind,
                };
                Column {
                    name: text(c, 3),
                    data_type,
                    nullable: text(c, 10) != "0",
                    comment: opt(c, 11).filter(|s| !s.is_empty()),
                    default: opt(c, 12),
                    ..Default::default()
                }
            })
            .collect();
        let at = schemas.iter().position(|s| s.name == schema).unwrap_or_else(|| {
            schemas.push(Schema { name: schema.clone(), ..Default::default() });
            schemas.len() - 1
        });
        if text(t, 3) == "VIEW" {
            schemas[at].views.push(View { name, columns, ..Default::default() });
            continue;
        }
        let mut table = Table { schema: qualified, name: name.clone(), columns, ..Default::default() };
        // Keys are optional in ODBC drivers, so a driver without them still lists its tables.
        // catalog, schema, table, column, sequence, name
        let catalog = Some(database.as_str()).filter(|d| !d.is_empty());
        let owner = Some(schema.as_str()).filter(|s| !s.is_empty());
        let mut keys = conn
            .preallocate()
            .map_err(map_err)?
            .into_primary_keys_cursor(catalog, owner, &name)
            .map_err(map_err)
            .and_then(|c| rows_of(Ok(c)))
            .unwrap_or_default();
        keys.sort_by_key(|k| text(k, 4).parse::<u32>().unwrap_or(0));
        table.primary_key_name = keys.first().and_then(|k| opt(k, 5));
        table.primary_key = keys.iter().map(|k| text(k, 3)).collect();
        // pk catalog, schema, table, column, fk catalog, schema, table, column, sequence,
        // update rule, delete rule, fk name
        let foreign = rows_of(statement.foreign_keys_cursor("", "", "", &database, &schema, &name)).unwrap_or_default();
        for f in &foreign {
            let fk = text(f, 11);
            let at = table.foreign_keys.iter().position(|k| k.name == fk).unwrap_or_else(|| {
                table.foreign_keys.push(ForeignKey {
                    name: fk.clone(),
                    ref_schema: opt(f, 1),
                    ref_table: text(f, 2),
                    on_update: fk_action(&text(f, 9)),
                    on_delete: fk_action(&text(f, 10)),
                    ..Default::default()
                });
                table.foreign_keys.len() - 1
            });
            table.foreign_keys[at].columns.push(text(f, 7));
            table.foreign_keys[at].ref_columns.push(text(f, 3));
        }
        schemas[at].tables.push(table);
    }
    Ok(Catalog { schemas })
}

pub struct OdbcDriver {
    inner: Arc<Inner>,
}

impl OdbcDriver {
    /// `connection_string` may name a DSN; a password is added here and never stored with it.
    pub async fn connect(
        connection_string: &str,
        password: Option<&str>,
        read_only: bool,
        timeout: Duration,
    ) -> Result<Self> {
        let mut full = connection_string.trim().trim_end_matches(';').to_owned();
        if let Some(password) = password {
            // Braces keep `;` and the like inside the value.
            full.push_str(&format!(";PWD={{{}}}", password.replace('}', "}}")));
        }
        let inner = Arc::new(Inner { connection_string: full, idle: Mutex::default(), timeout, read_only });
        let first = inner.clone();
        blocking(move || {
            let conn = first.open()?;
            first.keep(conn);
            Ok(())
        })
        .await?;
        Ok(Self { inner })
    }

    async fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection<'static>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.inner.clone();
        blocking(move || {
            let conn = inner.take()?;
            let done = work(&conn);
            if !matches!(done, Err(DbError::Connect(_))) {
                inner.keep(conn);
            }
            done
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|e| DbError::Other(e.to_string()))?
}

async fn cancelled(token: &CancelToken) {
    while !token.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct OdbcSession {
    inner: Arc<Inner>,
    /// `None` after a cancel left it busy.
    conn: Option<Arc<Mutex<Connection<'static>>>>,
}

fn lock<'a>(conn: &'a Mutex<Connection<'static>>) -> std::sync::MutexGuard<'a, Connection<'static>> {
    conn.lock().unwrap_or_else(PoisonError::into_inner)
}

fn session_run(conn: &Connection<'_>, sql: &str, opts: &QueryOpts, out: &mpsc::Sender<Batch>) -> Result<()> {
    let word = sql.trim().trim_end_matches(';').trim().to_ascii_uppercase();
    // The portable way to run a transaction over ODBC is through the connection, not SQL.
    let control = match word.as_str() {
        "BEGIN" | "BEGIN TRANSACTION" | "START TRANSACTION" => Some(conn.set_autocommit(false)),
        "COMMIT" => Some(conn.commit().and_then(|()| conn.set_autocommit(true))),
        "ROLLBACK" => Some(conn.rollback().and_then(|()| conn.set_autocommit(true))),
        _ => None,
    };
    if let Some(done) = control {
        done.map_err(map_err)?;
        let _ = out.blocking_send(Batch::Affected(0));
        return Ok(());
    }
    run(conn, sql, opts, &mut |batch| out.blocking_send(batch).is_ok())
}

#[async_trait]
impl Session for OdbcSession {
    async fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        let (out, mut incoming) = mpsc::channel(2);
        let gather = async {
            let mut affected = 0;
            while let Some(batch) = incoming.recv().await {
                if let Batch::Affected(n) = batch {
                    affected = n;
                }
            }
            affected
        };
        let (done, rows_affected) = tokio::join!(self.query(sql, QueryOpts::default(), out), gather);
        done?;
        Ok(ExecResult { rows_affected })
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        if !matches!(sql.trim().to_ascii_uppercase().as_str(), "BEGIN" | "COMMIT" | "ROLLBACK") {
            self.inner.check_read_only(sql)?;
        }
        let Some(conn) = self.conn.clone() else {
            return Err(DbError::Connect("this session was cancelled; open a new one".into()));
        };
        let token = opts.cancel.clone();
        let sql = sql.to_owned();
        let work = blocking(move || session_run(&lock(&conn), &sql, &opts, &out));
        tokio::select! {
            done = work => done,
            () = cancelled(&token) => {
                self.conn = None;
                Err(DbError::Cancelled)
            }
        }
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        let Some(conn) = self.conn else { return Ok(()) };
        // Fails harmlessly when no transaction is open.
        blocking(move || {
            let _ = lock(&conn).rollback();
            Ok(())
        })
        .await
    }
}

#[async_trait]
impl Driver for OdbcDriver {
    fn kind(&self) -> Engine {
        Engine::Odbc
    }

    async fn ping(&self) -> Result<ServerInfo> {
        self.with(|conn| {
            Ok(ServerInfo { version: conn.database_management_system_name().map_err(map_err)?, flavour: None })
        })
        .await
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let scope = scope.clone();
        self.with(move |conn| read_catalog(conn, &scope)).await
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        self.inner.check_read_only(sql)?;
        let (inner, sql, token) = (self.inner.clone(), sql.to_owned(), opts.cancel.clone());
        let (out, mut incoming) = mpsc::channel(2);
        tokio::task::spawn_blocking(move || {
            let done = inner.take().and_then(|conn| {
                run(&conn, &sql, &opts, &mut |batch| out.blocking_send(Ok(batch)).is_ok())?;
                inner.keep(conn);
                Ok(())
            });
            if let Err(e) = done {
                let _ = out.blocking_send(Err(e));
            }
        });
        let first = tokio::select! {
            first = incoming.recv() => first,
            () = cancelled(&token) => return Err(DbError::Cancelled),
        };
        let columns = match first {
            Some(Ok(Batch::Columns(columns))) => columns,
            Some(Err(e)) => return Err(e),
            _ => Vec::new(),
        };
        let rows = async_stream::try_stream! {
            loop {
                let next = tokio::select! {
                    next = incoming.recv() => next,
                    () = cancelled(&token) => Some(Err(DbError::Cancelled)),
                };
                let Some(batch) = next else { break };
                if let Batch::Rows(rows) = batch? {
                    yield rows;
                }
            }
        };
        Ok(QueryResult { columns, rows: Box::pin(rows) })
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        self.inner.check_read_only(sql)?;
        let sql = sql.to_owned();
        // Text for everything but bytes: the ODBC driver converts to the column's type.
        let params: Vec<Box<dyn InputParameter>> = params
            .iter()
            .map(|value| -> Box<dyn InputParameter> {
                match value {
                    Value::Null => Box::new(None::<&str>.into_parameter()),
                    Value::Bool(v) => Box::new(u8::from(*v).to_string().into_parameter()),
                    Value::Bytes(v) => Box::new(v.clone().into_parameter()),
                    Value::Int(v) => Box::new(v.to_string().into_parameter()),
                    Value::UInt(v) => Box::new(v.to_string().into_parameter()),
                    Value::Float(v) => Box::new(v.to_string().into_parameter()),
                    Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => {
                        Box::new(v.clone().into_parameter())
                    }
                }
            })
            .collect();
        self.with(move |conn| {
            let mut statement = conn.preallocate().map_err(map_err)?;
            statement.execute(&sql, &params[..]).map_err(map_err)?;
            let rows = statement.row_count().map_err(map_err)?.unwrap_or(0);
            Ok(ExecResult { rows_affected: rows as u64 })
        })
        .await
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        self.inner.check_read_only(sql)?;
        let sql = sql.to_owned();
        self.with(move |conn| {
            let mut rows_affected = 0;
            run(conn, &sql, &QueryOpts::default(), &mut |batch| {
                if let Batch::Affected(n) = batch {
                    rows_affected = n;
                }
                true
            })?;
            Ok(ExecResult { rows_affected })
        })
        .await
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let inner = self.inner.clone();
        let conn = blocking(move || inner.open()).await?;
        Ok(Box::new(OdbcSession { inner: self.inner.clone(), conn: Some(Arc::new(Mutex::new(conn))) }))
    }

    async fn explain(&self, _sql: &str) -> Result<Plan> {
        Err(DbError::Unsupported("explain over ODBC".into()))
    }

    async fn ddl(&self, _object: &ObjectRef) -> Result<String> {
        Err(DbError::Unsupported("object scripts over ODBC".into()))
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        Err(DbError::Unsupported(format!("{kind:?} statistics over ODBC")))
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Err(DbError::Unsupported("administration over ODBC".into()))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        token.mark_cancelled();
        Ok(())
    }
}
