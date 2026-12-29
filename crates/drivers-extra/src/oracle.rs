//! Oracle through the `oracle` crate (ODPI-C). The Oracle Instant Client is loaded on the first
//! connection; every call runs on a blocking thread.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ::oracle::sql_type::OracleType;
use ::oracle::{Connection, ErrorKind, InitParams, SqlValue};
use async_trait::async_trait;
use dbms_core::*;
use tokio::sync::mpsc;

const D: Dialect = Dialect::Oracle;
const DOWNLOAD: &str = "https://www.oracle.com/database/technologies/instant-client/winx64-64-downloads.html";
/// Idle connections kept for reuse.
const IDLE: usize = 4;

static CLIENT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The "Oracle client folder" setting. It takes effect until the client has been loaded once;
/// changing it after that needs a restart.
pub fn set_oracle_client_dir(dir: Option<PathBuf>) {
    *lock(&CLIENT_DIR) = dir.filter(|d| !d.as_os_str().is_empty());
}

/// The configured folder, else the folder of the program if the library is there. `None` leaves
/// the search to Windows, which uses PATH.
fn client_dir() -> Option<PathBuf> {
    lock(&CLIENT_DIR).clone().or_else(|| {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        dir.join("oci.dll").is_file().then(|| dir.to_owned())
    })
}

fn load_client() -> Result<()> {
    static LOADING: Mutex<()> = Mutex::new(());
    let _one = lock(&LOADING);
    if InitParams::is_initialized() {
        return Ok(());
    }
    let mut params = InitParams::new();
    if let Some(dir) = client_dir() {
        params.oracle_client_lib_dir(dir).map_err(map_err)?;
    }
    params.init().map(drop).map_err(map_err)
}

fn map_err(error: ::oracle::Error) -> DbError {
    let text = error.to_string();
    // ODPI-C could not load oci.dll, or it is too old.
    if text.contains("DPI-1047") || text.contains("DPI-1050") || text.contains("DPI-1072") {
        return DbError::ClientMissing { url: DOWNLOAD.into() };
    }
    let Some(db) = error.db_error() else {
        return DbError::Other(text);
    };
    let message = db.message().to_owned();
    match db.code() {
        1013 => DbError::Cancelled,
        1017 | 1005 | 28000 => DbError::Auth(message),
        1031 | 16000 => DbError::Permission(message),
        900..=999 | 1747 | 1756 => DbError::Syntax { message, line: None, column: None },
        3113 | 3114 | 3135 | 12000..=12999 => DbError::Connect(message),
        _ if error.kind() == ErrorKind::DpiError && message.contains("DPI-1067") => DbError::Timeout(message),
        _ => DbError::Other(message),
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|e| DbError::Other(e.to_string()))?
}

#[derive(Clone, Debug, Default)]
pub struct OracleOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// Service name.
    pub service: String,
    /// `tcps`, with certificates taken from the client's own configuration.
    pub tls: bool,
    pub read_only: bool,
}

impl OracleOptions {
    fn connect_string(&self) -> Result<String> {
        // Anything else could add connect descriptor parameters.
        let plain = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "._-$#".contains(c));
        if !plain(&self.host) || !plain(&self.service) {
            return Err(DbError::Connect(
                "the host and the service name may hold only letters, digits and . _ -".into(),
            ));
        }
        let scheme = if self.tls { "tcps://" } else { "" };
        Ok(format!("{scheme}//{}:{}/{}", self.host, self.port, self.service).replace("tcps:////", "tcps://"))
    }
}

struct Inner {
    options: OracleOptions,
    idle: Mutex<Vec<Connection>>,
    /// Cancel token to the connection running its statement.
    running: Mutex<HashMap<u64, Arc<Connection>>>,
}

impl Inner {
    fn open(&self) -> Result<Connection> {
        load_client()?;
        let o = &self.options;
        let conn = Connection::connect(&o.user, &o.password, o.connect_string()?).map_err(map_err)?;
        // Dates and numbers bound as text are read as the app prints them, whatever the locale.
        conn.execute(
            "ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' \
             NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF' \
             NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF TZH:TZM' NLS_NUMERIC_CHARACTERS = '. '",
            &[],
        )
        .map_err(map_err)?;
        Ok(conn)
    }

    fn take(&self) -> Result<Connection> {
        loop {
            let Some(conn) = lock(&self.idle).pop() else { return self.open() };
            if conn.ping().is_ok() {
                return Ok(conn);
            }
        }
    }

    fn keep(&self, conn: Connection) {
        // Ends the read transaction a query may have opened.
        if conn.rollback().is_ok() {
            let mut idle = lock(&self.idle);
            if idle.len() < IDLE {
                idle.push(conn);
            }
        }
    }

    fn check_read_only(&self, sql: &str) -> Result<()> {
        let word = dbms_core::sql::first_word(sql);
        if self.options.read_only && !matches!(word.as_str(), "SELECT" | "WITH") {
            return Err(DbError::Permission("this connection is read-only".into()));
        }
        Ok(())
    }
}

/// Keeps a cancel token pointing at the connection while its statement runs.
struct Registered {
    inner: Arc<Inner>,
    id: u64,
}

impl Registered {
    fn new(inner: &Arc<Inner>, conn: &Arc<Connection>, id: u64) -> Self {
        lock(&inner.running).insert(id, conn.clone());
        Self { inner: inner.clone(), id }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        lock(&self.inner.running).remove(&self.id);
    }
}

/// A trailing `;` is an error for SQL and required by PL/SQL blocks.
fn trimmed(sql: &str) -> &str {
    let sql = sql.trim();
    let block = matches!(dbms_core::sql::first_word(sql).as_str(), "BEGIN" | "DECLARE") || {
        let head: Vec<String> = sql.split_whitespace().take(4).map(str::to_ascii_uppercase).collect();
        head.first().is_some_and(|w| w == "CREATE")
            && head.iter().any(|w| ["FUNCTION", "PROCEDURE", "TRIGGER", "PACKAGE"].contains(&w.as_str()))
    };
    if block { sql } else { sql.trim_end_matches(';').trim_end() }
}

fn value(cell: &SqlValue) -> Result<Value> {
    if cell.is_null().map_err(map_err)? {
        return Ok(Value::Null);
    }
    let kind = cell.oracle_type().map_err(map_err)?;
    let text = || cell.get::<String>().map_err(map_err);
    Ok(match kind {
        OracleType::Number(..) | OracleType::Float(_) | OracleType::Int64 | OracleType::UInt64 => {
            let text = text()?;
            text.parse().map_or_else(|_| Value::Decimal(text), Value::Int)
        }
        OracleType::BinaryFloat | OracleType::BinaryDouble => Value::Float(cell.get().map_err(map_err)?),
        OracleType::Raw(_) | OracleType::LongRaw | OracleType::BLOB => Value::Bytes(cell.get().map_err(map_err)?),
        OracleType::Boolean => Value::Bool(cell.get().map_err(map_err)?),
        OracleType::Date
        | OracleType::Timestamp(_)
        | OracleType::TimestampTZ(_)
        | OracleType::TimestampLTZ(_)
        | OracleType::IntervalDS(..)
        | OracleType::IntervalYM(_) => Value::Temporal(text()?),
        OracleType::Json => Value::Json(text()?),
        _ => Value::Text(text()?),
    })
}

/// Runs `sql` and hands its result to `emit` in order; `emit` returns false when nobody listens.
fn run(conn: &Connection, sql: &str, opts: &QueryOpts, emit: &mut dyn FnMut(Batch) -> bool) -> Result<()> {
    let cancel = &opts.cancel;
    let stopped = || if cancel.is_cancelled() { Err(DbError::Cancelled) } else { Ok(()) };
    stopped()?;
    let size = opts.chunk_rows.max(1);
    let fetch = u32::try_from(size.min(1000)).unwrap_or(100);
    let mut statement =
        conn.statement(trimmed(sql)).fetch_array_size(fetch).prefetch_rows(fetch).build().map_err(map_err)?;
    if !statement.is_query() {
        statement.execute(&[]).map_err(map_err)?;
        let rows = if statement.is_dml() { statement.row_count().map_err(map_err)? } else { 0 };
        emit(Batch::Affected(rows));
        return Ok(());
    }
    let rows = statement.query(&[]).map_err(map_err)?;
    let columns = rows
        .column_info()
        .iter()
        .map(|c| ResultColumn { name: c.name().to_owned(), data_type: c.oracle_type().to_string() })
        .collect();
    if !emit(Batch::Columns(columns)) {
        return Ok(());
    }
    let mut chunk = Vec::new();
    for row in rows {
        stopped()?;
        let row = row.map_err(map_err)?;
        chunk.push(row.sql_values().iter().map(value).collect::<Result<Row>>()?);
        if chunk.len() >= size && !emit(Batch::Rows(std::mem::take(&mut chunk))) {
            return Ok(());
        }
    }
    stopped()?;
    if !chunk.is_empty() {
        emit(Batch::Rows(chunk));
    }
    Ok(())
}

/// All rows of a catalog query.
fn fetch(conn: &Connection, sql: &str) -> Result<Vec<Row>> {
    let mut all = Vec::new();
    run(conn, sql, &QueryOpts::default(), &mut |batch| {
        if let Batch::Rows(mut rows) = batch {
            all.append(&mut rows);
        }
        true
    })?;
    Ok(all)
}

fn opt(row: &Row, i: usize) -> Option<String> {
    match row.get(i)? {
        Value::Null => None,
        Value::Int(v) => Some(v.to_string()),
        Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => Some(v.clone()),
        Value::Bytes(v) => Some(String::from_utf8_lossy(v).into_owned()),
        Value::Bool(v) => Some(v.to_string()),
        Value::UInt(v) => Some(v.to_string()),
        Value::Float(v) => Some(v.to_string()),
    }
}

fn text(row: &Row, i: usize) -> String {
    opt(row, i).unwrap_or_default()
}

/// The type as it would be written in `CREATE TABLE`.
fn column_type(row: &Row) -> String {
    // data_type, char_length, data_precision, data_scale, data_length
    let kind = text(row, 2);
    match kind.as_str() {
        "VARCHAR2" | "NVARCHAR2" | "CHAR" | "NCHAR" => format!("{kind}({})", text(row, 3)),
        "RAW" => format!("{kind}({})", text(row, 6)),
        "NUMBER" => match (opt(row, 4), opt(row, 5)) {
            (Some(p), Some(s)) if s != "0" => format!("NUMBER({p},{s})"),
            (Some(p), _) => format!("NUMBER({p})"),
            (None, Some(s)) if s == "0" => "INTEGER".into(),
            _ => kind,
        },
        _ => kind,
    }
}

fn oracle_plan(rows: &[Row], parent: Option<&str>) -> Vec<Plan> {
    rows.iter()
        .filter(|r| opt(r, 1).as_deref() == parent)
        .map(|r| Plan {
            operation: format!("{} {}", text(r, 2), text(r, 3)).trim_end().to_owned(),
            detail: text(r, 4),
            rows: opt(r, 5).and_then(|n| n.parse().ok()),
            cost: opt(r, 6).and_then(|n| n.parse().ok()),
            children: oracle_plan(rows, Some(&text(r, 0))),
        })
        .collect()
}

fn read_catalog(conn: &Connection, scope: &Scope) -> Result<Catalog> {
    let owner = match &scope.schema {
        Some(schema) => schema.clone(),
        None => fetch(conn, "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual")?
            .first()
            .map(|r| text(r, 0))
            .unwrap_or_default(),
    };
    let of = D.literal(&owner);
    let tables = fetch(
        conn,
        &format!(
            "SELECT t.table_name, t.num_rows, c.comments FROM all_tables t LEFT JOIN all_tab_comments c \
             ON c.owner = t.owner AND c.table_name = t.table_name \
             WHERE t.owner = {of} AND t.nested = 'NO' AND t.table_name NOT LIKE 'BIN$%' ORDER BY 1"
        ),
    )?;
    let views = fetch(conn, &format!("SELECT view_name, text FROM all_views WHERE owner = {of} ORDER BY 1"))?;
    let columns = fetch(
        conn,
        &format!(
            "SELECT table_name, column_name, data_type, char_length, data_precision, data_scale, data_length, \
             nullable, identity_column, virtual_column, data_default FROM all_tab_cols \
             WHERE owner = {of} AND hidden_column = 'NO' ORDER BY table_name, column_id"
        ),
    )?;
    let constraints = fetch(
        conn,
        &format!(
            "SELECT c.table_name, c.constraint_name, c.constraint_type, k.column_name, r.table_name, r.owner, \
             rk.column_name, c.delete_rule, c.search_condition_vc, c.generated \
             FROM all_constraints c \
             LEFT JOIN all_cons_columns k ON k.owner = c.owner AND k.constraint_name = c.constraint_name \
             LEFT JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
             LEFT JOIN all_cons_columns rk ON rk.owner = r.owner AND rk.constraint_name = r.constraint_name \
             AND rk.position = k.position \
             WHERE c.owner = {of} AND c.constraint_type IN ('P', 'R', 'U', 'C') \
             ORDER BY c.table_name, c.constraint_name, k.position"
        ),
    )?;
    let indexes = fetch(
        conn,
        &format!(
            "SELECT i.table_name, i.index_name, i.uniqueness, i.index_type, k.column_name, k.descend \
             FROM all_indexes i JOIN all_ind_columns k ON k.index_owner = i.owner AND k.index_name = i.index_name \
             WHERE i.owner = {of} AND NOT EXISTS (SELECT 1 FROM all_constraints c WHERE c.owner = i.owner \
             AND c.index_name = i.index_name AND c.constraint_type = 'P') \
             ORDER BY i.table_name, i.index_name, k.column_position"
        ),
    )?;
    let routines = fetch(
        conn,
        &format!(
            "SELECT object_name, object_type FROM all_objects WHERE owner = {of} \
             AND object_type IN ('FUNCTION', 'PROCEDURE') ORDER BY 1"
        ),
    )?;
    let sequences = fetch(
        conn,
        &format!(
            "SELECT sequence_name FROM all_sequences WHERE sequence_owner = {of} \
             AND sequence_name NOT LIKE 'ISEQ$$%' ORDER BY 1"
        ),
    )?;

    let columns_of = |table: &str| -> Vec<Column> {
        columns
            .iter()
            .filter(|r| text(r, 0) == table)
            .map(|r| {
                let virtual_column = text(r, 9) == "YES";
                let identity = text(r, 8) == "YES";
                let expression = opt(r, 10).map(|d| d.trim().to_owned()).filter(|d| !d.is_empty());
                Column {
                    name: text(r, 1),
                    data_type: column_type(r),
                    nullable: text(r, 7) == "Y",
                    default: expression.clone().filter(|_| !virtual_column && !identity),
                    generated: expression.filter(|_| virtual_column),
                    auto_increment: identity,
                    ..Default::default()
                }
            })
            .collect()
    };
    let mut schema = Schema { name: owner.clone(), ..Default::default() };
    for t in &tables {
        let name = text(t, 0);
        let mut table = Table {
            schema: Some(owner.clone()),
            columns: columns_of(&name),
            row_estimate: opt(t, 1).and_then(|n| n.parse().ok()),
            comment: opt(t, 2),
            name: name.clone(),
            ..Default::default()
        };
        let own: Vec<&Row> = constraints.iter().filter(|r| text(r, 0) == name).collect();
        for group in own.chunk_by(|a, b| a[1] == b[1]) {
            let first = group[0];
            let constraint = text(first, 1);
            let names: Vec<String> = group.iter().filter_map(|r| opt(r, 3)).collect();
            match text(first, 2).as_str() {
                "P" => {
                    table.primary_key_name = Some(constraint);
                    table.primary_key = names;
                }
                "R" => table.foreign_keys.push(ForeignKey {
                    name: constraint,
                    columns: names,
                    ref_schema: opt(first, 5),
                    ref_table: text(first, 4),
                    ref_columns: group.iter().filter_map(|r| opt(r, 6)).collect(),
                    on_delete: match text(first, 7).as_str() {
                        "CASCADE" => FkAction::Cascade,
                        "SET NULL" => FkAction::SetNull,
                        _ => FkAction::NoAction,
                    },
                    ..Default::default()
                }),
                // NOT NULL shows up as a check with a generated name.
                "C" if !(text(first, 9) == "GENERATED NAME" && text(first, 8).ends_with("IS NOT NULL")) => {
                    if let Some(check) = opt(first, 8) {
                        table.checks.push(check);
                        table.check_names.push(constraint);
                    }
                }
                _ => {}
            }
        }
        let own: Vec<&Row> = indexes.iter().filter(|r| text(r, 0) == name).collect();
        for group in own.chunk_by(|a, b| a[1] == b[1]) {
            let first = group[0];
            let kind = text(first, 3);
            let parts: Vec<IndexColumn> =
                group.iter().map(|r| IndexColumn { name: text(r, 4), descending: text(r, 5) == "DESC" }).collect();
            // A descending or expression part is stored as a hidden column with a generated name.
            table.indexes.push(Index {
                name: text(first, 1),
                columns: parts,
                unique: text(first, 2) == "UNIQUE",
                kind: (kind != "NORMAL").then_some(kind),
                ..Default::default()
            });
        }
        schema.tables.push(table);
    }
    for v in &views {
        let name = text(v, 0);
        schema.views.push(View { columns: columns_of(&name), definition: text(v, 1), name, materialized: false });
    }
    schema.routines =
        routines.iter().map(|r| Routine { name: text(r, 0), function: text(r, 1) == "FUNCTION" }).collect();
    schema.sequences = sequences.iter().map(|r| text(r, 0)).collect();
    Ok(Catalog { schemas: vec![schema] })
}

pub struct OracleDriver {
    inner: Arc<Inner>,
}

impl OracleDriver {
    pub async fn connect(options: OracleOptions, timeout: Duration) -> Result<Self> {
        let inner = Arc::new(Inner { options, idle: Mutex::default(), running: Mutex::default() });
        let first = inner.clone();
        let connect = blocking(move || {
            let conn = first.open()?;
            first.keep(conn);
            Ok(())
        });
        tokio::time::timeout(timeout, connect)
            .await
            .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))??;
        Ok(Self { inner })
    }

    /// Runs `work` on an idle connection, which is kept when it succeeds.
    async fn with<T: Send + 'static>(&self, work: impl FnOnce(&Connection) -> Result<T> + Send + 'static) -> Result<T> {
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

struct OracleSession {
    inner: Arc<Inner>,
    conn: Arc<Connection>,
    /// Set by `BEGIN`; otherwise every statement is committed when it succeeds.
    transaction: bool,
}

/// What the editor's transaction buttons send. Oracle has no `BEGIN` statement of its own.
enum Control {
    Begin,
    Commit,
    Rollback,
}

fn control(sql: &str) -> Option<Control> {
    let words = sql.trim().trim_end_matches(';').trim().to_ascii_uppercase();
    match words.as_str() {
        "BEGIN" | "START TRANSACTION" => Some(Control::Begin),
        "COMMIT" => Some(Control::Commit),
        "ROLLBACK" => Some(Control::Rollback),
        _ => None,
    }
}

impl OracleSession {
    async fn statement(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        if let Some(control) = control(sql) {
            let conn = self.conn.clone();
            let begin = matches!(control, Control::Begin);
            blocking(move || match control {
                Control::Begin => Ok(()),
                Control::Commit => conn.commit().map_err(map_err),
                Control::Rollback => conn.rollback().map_err(map_err),
            })
            .await?;
            self.transaction = begin;
            let _ = out.send(Batch::Affected(0)).await;
            return Ok(());
        }
        self.inner.check_read_only(sql)?;
        let (inner, conn, sql, commit) = (self.inner.clone(), self.conn.clone(), sql.to_owned(), !self.transaction);
        blocking(move || {
            let _registered = Registered::new(&inner, &conn, opts.cancel.id());
            run(&conn, &sql, &opts, &mut |batch| out.blocking_send(batch).is_ok())?;
            if commit {
                conn.commit().map_err(map_err)?;
            }
            Ok(())
        })
        .await
    }
}

#[async_trait]
impl Session for OracleSession {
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
        let (done, rows_affected) = tokio::join!(self.statement(sql, QueryOpts::default(), out), gather);
        done?;
        Ok(ExecResult { rows_affected })
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        self.statement(sql, opts, out).await
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        let conn = self.conn;
        blocking(move || conn.rollback().map_err(map_err)).await
    }
}

#[async_trait]
impl Driver for OracleDriver {
    fn kind(&self) -> Engine {
        Engine::Oracle
    }

    async fn ping(&self) -> Result<ServerInfo> {
        self.with(|conn| {
            let (version, banner) = conn.server_version().map_err(map_err)?;
            let version = banner.lines().next().map_or_else(|| version.to_string(), str::to_owned);
            Ok(ServerInfo { version, flavour: None })
        })
        .await
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let scope = scope.clone();
        self.with(move |conn| read_catalog(conn, &scope)).await
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        self.inner.check_read_only(sql)?;
        let (inner, sql) = (self.inner.clone(), sql.to_owned());
        let (out, mut incoming) = mpsc::channel(2);
        tokio::task::spawn_blocking(move || {
            let done = inner.take().and_then(|conn| {
                let conn = Arc::new(conn);
                let registered = Registered::new(&inner, &conn, opts.cancel.id());
                let done = run(&conn, &sql, &opts, &mut |batch| out.blocking_send(Ok(batch)).is_ok());
                drop(registered);
                if let Some(conn) = Arc::into_inner(conn).filter(|_| done.is_ok()) {
                    inner.keep(conn);
                }
                done
            });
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
            conn.commit().map_err(map_err)?;
            Ok(ExecResult { rows_affected })
        })
        .await
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        self.inner.check_read_only(sql)?;
        let (sql, params) = (sql.to_owned(), params.to_vec());
        self.with(move |conn| {
            let owned: Vec<Box<dyn ::oracle::sql_type::ToSql>> = params
                .iter()
                .map(|value| -> Box<dyn ::oracle::sql_type::ToSql> {
                    match value {
                        Value::Null => Box::new(None::<String>),
                        Value::Bool(v) => Box::new(i64::from(*v)),
                        Value::Int(v) => Box::new(*v),
                        Value::UInt(v) => Box::new(*v),
                        Value::Float(v) => Box::new(*v),
                        Value::Bytes(v) => Box::new(v.clone()),
                        Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => Box::new(v.clone()),
                    }
                })
                .collect();
            let borrowed: Vec<&dyn ::oracle::sql_type::ToSql> = owned.iter().map(AsRef::as_ref).collect();
            let statement = conn.execute(&sql, &borrowed).map_err(map_err)?;
            let rows_affected = statement.row_count().map_err(map_err)?;
            conn.commit().map_err(map_err)?;
            Ok(ExecResult { rows_affected })
        })
        .await
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let inner = self.inner.clone();
        let conn = blocking(move || inner.open()).await?;
        Ok(Box::new(OracleSession { inner: self.inner.clone(), conn: Arc::new(conn), transaction: false }))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        self.with(move |conn| {
            fetch(conn, &format!("EXPLAIN PLAN SET STATEMENT_ID = 'sqv' FOR {sql}"))?;
            // `keep` rolls the plan rows back.
            let rows = fetch(
                conn,
                "SELECT id, parent_id, operation, options, object_name, cardinality, cost FROM plan_table \
                 WHERE statement_id = 'sqv' ORDER BY id",
            )?;
            Ok(Plan { operation: "QUERY".into(), children: oracle_plan(&rows, None), ..Default::default() })
        })
        .await
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let kind = match object.kind {
            ObjectKind::Table => "TABLE",
            ObjectKind::View => "VIEW",
            ObjectKind::Routine => "",
            ObjectKind::Trigger => "TRIGGER",
            ObjectKind::Sequence => "SEQUENCE",
            ObjectKind::Event => return Err(DbError::Unsupported("events in Oracle".into())),
        };
        let owner = object
            .schema
            .as_deref()
            .map_or_else(|| "SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')".to_owned(), |s| D.literal(s));
        let name = D.literal(&object.name);
        let sql = if kind.is_empty() {
            format!(
                "SELECT DBMS_METADATA.GET_DDL(object_type, object_name, owner) FROM all_objects \
                 WHERE owner = {owner} AND object_name = {name} AND object_type IN ('FUNCTION', 'PROCEDURE')"
            )
        } else {
            format!("SELECT DBMS_METADATA.GET_DDL('{kind}', {name}, {owner}) FROM dual")
        };
        let missing = format!("no object named {}", object.name);
        self.with(move |conn| {
            let script = fetch(conn, &sql)?.first().and_then(|r| opt(r, 0));
            script.map(|s| s.trim().to_owned()).ok_or(DbError::Other(missing))
        })
        .await
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        dbms_drivers::admin::stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Ok(Box::new(dbms_drivers::admin::SqlAdmin(self)))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        token.mark_cancelled();
        // A break that arrives before the call has started is lost, so it is repeated.
        for _ in 0..50 {
            let Some(conn) = lock(&self.inner.running).get(&token.id()).cloned() else { return Ok(()) };
            blocking(move || conn.break_execution().map_err(map_err)).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_and_addresses() {
        assert_eq!(trimmed("SELECT 1 FROM dual; "), "SELECT 1 FROM dual");
        assert_eq!(trimmed("BEGIN NULL; END;"), "BEGIN NULL; END;");
        assert_eq!(
            trimmed("CREATE OR REPLACE FUNCTION f RETURN INT IS BEGIN RETURN 1; END;"),
            "CREATE OR REPLACE FUNCTION f RETURN INT IS BEGIN RETURN 1; END;"
        );
        let mut options = OracleOptions { host: "db".into(), port: 1521, service: "XE".into(), ..Default::default() };
        assert_eq!(options.connect_string().unwrap(), "//db:1521/XE");
        options.tls = true;
        assert_eq!(options.connect_string().unwrap(), "tcps://db:1521/XE");
        options.service = "XE)(x=1".into();
        assert!(options.connect_string().is_err());
    }
}
