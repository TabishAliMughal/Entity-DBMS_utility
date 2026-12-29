//! Bulk import and export: a file into a table, a script into a database, a database into a script
//! and tables into files. Everything streams.

use std::collections::HashSet;
use std::fs::File;
use std::future::poll_fn;
use std::io::{BufRead as _, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::transfer::{
    Counted, Format, GuessedType, TextOptions, TextReader, UTF_8, bytes_literal, export_until, is_number, literal,
    read_each,
};
use crate::{
    CancelToken, Catalog, Column, DbError, Dialect, Driver, Engine, ObjectKind, ObjectRef, QueryOpts, Result,
    SchemaChange, Scope, Session, Table, TableAction, Value, ddl, edit, sql,
};

const BATCH: usize = 500;
/// Rejected rows or statements whose message is kept.
const KEPT_ERRORS: usize = 100;
/// The longest statement a script may hold.
const STATEMENT_LIMIT: usize = 256 * 1024 * 1024;

fn io(e: impl std::fmt::Display) -> DbError {
    DbError::Other(e.to_string())
}

// Import of records into a table

/// The column type a new table gets for what a file's values look like.
pub fn column_type(d: Dialect, kind: GuessedType) -> &'static str {
    use Dialect::*;
    use GuessedType as G;
    match (kind, d) {
        (G::Integer, Oracle) => "NUMBER(19)",
        (G::Integer, ClickHouse) => "Nullable(Int64)",
        (G::Integer, Sqlite) => "INTEGER",
        (G::Integer, _) => "bigint",
        (G::Decimal, MySql) => "decimal(65,30)",
        (G::Decimal, MsSql) => "decimal(38,12)",
        (G::Decimal, Oracle) => "NUMBER",
        (G::Decimal, ClickHouse) => "Nullable(Decimal(38,12))",
        (G::Decimal, Sqlite) => "NUMERIC",
        (G::Decimal, _) => "numeric",
        (G::Boolean, MsSql) => "bit",
        (G::Boolean, Oracle) => "VARCHAR2(5)",
        (G::Boolean, ClickHouse) => "Nullable(Bool)",
        (G::Boolean, _) => "boolean",
        (G::Date, ClickHouse) => "Nullable(Date32)",
        (G::Date, _) => "date",
        (G::Timestamp, MySql) => "datetime(6)",
        (G::Timestamp, MsSql) => "datetime2",
        (G::Timestamp, ClickHouse) => "Nullable(DateTime64(6))",
        (G::Timestamp, _) => "timestamp",
        (G::Text, MySql) => "longtext",
        (G::Text, MsSql) => "nvarchar(max)",
        (G::Text, Oracle) => "VARCHAR2(4000)",
        (G::Text, ClickHouse) => "Nullable(String)",
        (G::Text, _) => "text",
    }
}

/// Where the records of a file go.
#[derive(Clone, Debug, Default)]
pub struct ImportPlan {
    pub schema: Option<String>,
    pub table: String,
    /// Index in the file, name and type of the table column.
    pub columns: Vec<(usize, String, String)>,
    /// Make the table first; it fails if there is one of that name.
    pub create: bool,
    /// Delete every row of the table first.
    pub truncate: bool,
    /// One transaction for everything: a stop or a cancel leaves the table as it was.
    pub single: bool,
    /// Continue past rows that are rejected.
    pub skip_errors: bool,
    /// An identity or serial column is among those written.
    pub identity: bool,
}

#[derive(Debug, Default)]
pub struct ImportReport {
    pub inserted: u64,
    pub failed: u64,
    /// The first rejected rows: number in the file (from 1) and the reason.
    pub errors: Vec<(u64, String)>,
    /// Stopped before the end of the file, by a rejected row.
    pub stopped: bool,
    pub cancelled: bool,
    /// Nothing that was inserted or deleted is kept.
    pub rolled_back: bool,
}

fn has_transactions(engine: Engine) -> bool {
    !matches!(engine.dialect(), Dialect::ClickHouse | Dialect::Ansi) && engine != Engine::D1
}

fn hex_bytes(value: &str) -> Option<Vec<u8>> {
    let digits = value.strip_prefix("0x")?;
    if digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..digits.len()).step_by(2).map(|i| u8::from_str_radix(&digits[i..i + 2], 16).ok()).collect()
}

/// The value bound for a field of a file, in a column of `data_type`. Text is left to the server to
/// convert, so that it is the server that refuses what does not fit.
fn field(d: Dialect, data_type: &str, value: Option<&str>) -> Value {
    let Some(value) = value else { return Value::Null };
    let kind = data_type.to_ascii_lowercase();
    let bit = kind.starts_with("bit") && matches!(d, Dialect::MySql);
    if (bit || ["blob", "binary", "bytea", "raw", "image"].iter().any(|t| kind.contains(t)))
        && let Some(bytes) = hex_bytes(value)
    {
        return Value::Bytes(bytes);
    }
    let boolean = kind.starts_with("bool")
        || kind == "tinyint(1)"
        || (kind.starts_with("bit") && matches!(d, Dialect::MySql | Dialect::MsSql));
    if boolean {
        if value.eq_ignore_ascii_case("true") {
            return Value::Bool(true);
        }
        if value.eq_ignore_ascii_case("false") {
            return Value::Bool(false);
        }
    }
    Value::Text(value.to_owned())
}

/// The same written into the statement, for engines whose sessions cannot bind.
fn field_literal(d: Dialect, data_type: &str, value: Option<&str>) -> String {
    let kind = data_type.to_ascii_lowercase();
    let numeric = ["int", "dec", "numeric", "float", "double", "real", "number", "money", "serial"];
    match (field(d, data_type, value), value) {
        (Value::Text(_), Some(text))
            if numeric.iter().any(|t| kind.contains(t)) && !kind.contains("interval") && is_number(text) =>
        {
            text.to_owned()
        }
        (Value::Bytes(bytes), _) => bytes_literal(d, &bytes),
        (value, _) => literal(d, &value),
    }
}

type Fields = Vec<Option<String>>;

/// Sends the rows of one `INSERT`.
struct Inserter {
    d: Dialect,
    head: String,
    columns: Vec<Column>,
    literal: bool,
    /// Statements that start, keep and undo a savepoint.
    savepoint: Option<(&'static str, Option<&'static str>, &'static str)>,
}

enum Attempt {
    Done,
    Rejected(String),
    /// The transaction can no longer be used.
    Lost(String),
}

impl Inserter {
    async fn send(&mut self, session: &mut dyn Session, rows: &[Fields]) -> Result<()> {
        if !self.literal {
            let values: Vec<Vec<Value>> = rows
                .iter()
                .map(|row| {
                    self.columns.iter().zip(row).map(|(c, v)| field(self.d, &c.data_type, v.as_deref())).collect()
                })
                .collect();
            let statement = edit::insert_rows(self.d, &self.head, &self.columns, &values);
            match session.execute_bound(&statement.sql, &statement.params).await {
                Err(DbError::Unsupported(_)) => self.literal = true,
                done => return done.map(drop),
            }
        }
        let rows: Vec<String> = rows
            .iter()
            .map(|row| {
                let values: Vec<String> = self
                    .columns
                    .iter()
                    .zip(row)
                    .map(|(c, v)| field_literal(self.d, &c.data_type, v.as_deref()))
                    .collect();
                format!("({})", values.join(", "))
            })
            .collect();
        session.execute(&format!("{} VALUES {}", self.head, rows.join(", "))).await.map(drop)
    }

    /// Inserts `rows` as a whole or not at all, also inside a transaction.
    async fn attempt(&mut self, session: &mut dyn Session, rows: &[Fields]) -> Attempt {
        if let Some((start, ..)) = self.savepoint
            && let Err(e) = session.execute(start).await
        {
            return Attempt::Lost(e.to_string());
        }
        let done = self.send(session, rows).await;
        let Some((_, keep, undo)) = self.savepoint else {
            return done.map_or_else(|e| Attempt::Rejected(e.to_string()), |()| Attempt::Done);
        };
        match done {
            Ok(()) => match keep {
                Some(keep) => {
                    session.execute(keep).await.map_or_else(|e| Attempt::Lost(e.to_string()), |_| Attempt::Done)
                }
                None => Attempt::Done,
            },
            // Some errors end the whole transaction; what follows would be committed row by row.
            Err(e) => match session.execute(undo).await {
                Ok(_) => Attempt::Rejected(e.to_string()),
                Err(_) => Attempt::Lost(e.to_string()),
            },
        }
    }
}

/// Imports the records of a CSV, TSV or JSON file. Rows go in batches; a batch that is refused is
/// sent again row by row to find the rows at fault. `progress` gets the rows inserted so far and
/// the bytes of the file read.
pub async fn import(
    driver: &dyn Driver,
    format: Format,
    path: &Path,
    options: &TextOptions,
    plan: &ImportPlan,
    cancel: &CancelToken,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<ImportReport> {
    let d = driver.kind().dialect();
    let capabilities = driver.capabilities();
    let single = plan.single && has_transactions(driver.kind());
    if plan.columns.is_empty() {
        return Err(DbError::Other("no column is chosen".into()));
    }
    let target = d.qualify(plan.schema.as_deref(), &plan.table);
    let columns: Vec<Column> = plan
        .columns
        .iter()
        .map(|(_, name, kind)| Column {
            name: name.clone(),
            data_type: kind.clone(),
            nullable: true,
            ..Column::default()
        })
        .collect();
    let names: Vec<String> = columns.iter().map(|c| d.quote(&c.name)).collect();
    let overriding = if plan.identity && d == Dialect::Postgres { " OVERRIDING SYSTEM VALUE" } else { "" };
    let savepoint = match d {
        _ if !single => None,
        // DuckDB has none: a refused row aborts the whole transaction.
        Dialect::DuckDb => None,
        Dialect::MsSql => Some(("SAVE TRANSACTION sqv_row", None, "ROLLBACK TRANSACTION sqv_row")),
        Dialect::Oracle => Some(("SAVEPOINT sqv_row", None, "ROLLBACK TO SAVEPOINT sqv_row")),
        _ => Some(("SAVEPOINT sqv_row", Some("RELEASE SAVEPOINT sqv_row"), "ROLLBACK TO SAVEPOINT sqv_row")),
    };
    let mut inserter = Inserter {
        d,
        head: format!("INSERT INTO {target} ({}){overriding}", names.join(", ")),
        columns: columns.clone(),
        literal: false,
        savepoint,
    };
    let create = plan.create.then(|| {
        let table = Table { schema: plan.schema.clone(), name: plan.table.clone(), columns, ..Table::default() };
        ddl::render(d, &SchemaChange::CreateTable(Box::new(table)))
    });
    let create = create.transpose()?.unwrap_or_default();

    let mut session = driver.session().await?;
    if d == Dialect::MySql {
        // Without it a value that does not fit is cut or zeroed with only a warning.
        session.execute("SET SESSION sql_mode = CONCAT_WS(',', @@SESSION.sql_mode, 'STRICT_ALL_TABLES')").await?;
    }
    if !capabilities.transactional_ddl {
        for statement in &create {
            session.execute(statement).await?;
        }
    }
    if single && let Some(begin) = edit::begin(d) {
        session.execute(begin).await?;
    }
    if capabilities.transactional_ddl {
        for statement in &create {
            session.execute(statement).await?;
        }
    }
    if plan.truncate {
        // DELETE, not TRUNCATE: it is undone with the transaction and never cascades a schema change.
        let empty = if d == Dialect::ClickHouse { "TRUNCATE TABLE" } else { "DELETE FROM" };
        session.execute(&format!("{empty} {target}")).await?;
    }
    if plan.identity && d == Dialect::MsSql {
        session.execute(&format!("SET IDENTITY_INSERT {target} ON")).await?;
    }

    let size = match d {
        // Oracle has no multi-row VALUES.
        Dialect::Oracle => 1,
        // SQL Server takes 2100 parameters a request, the others at least 30,000.
        Dialect::MsSql => (2000 / plan.columns.len()).clamp(1, BATCH),
        _ => (30_000 / plan.columns.len()).clamp(1, BATCH),
    };
    let read = Arc::new(AtomicU64::new(0));
    // The file is read on a blocking thread and hands over batches.
    let (send, mut receive) = tokio::sync::mpsc::channel::<Vec<std::result::Result<Fields, String>>>(4);
    let (file, options, wanted, counted) = (path.to_owned(), options.clone(), plan.columns.clone(), read.clone());
    let reader = tokio::task::spawn_blocking(move || {
        let mut batch = Vec::with_capacity(size);
        read_each(format, &file, &options, counted, |names, record| {
            if let Some((i, name, _)) = wanted.iter().find(|w| w.0 >= names.len()) {
                return Err(DbError::Other(format!("the file has no column {} for {name}", i + 1)));
            }
            batch.push(record.map(|values| wanted.iter().map(|w| values.get(w.0).cloned().flatten()).collect()));
            Ok(batch.len() < size
                || send.blocking_send(std::mem::replace(&mut batch, Vec::with_capacity(size))).is_ok())
        })?;
        if !batch.is_empty() {
            let _ = send.blocking_send(batch);
        }
        Ok::<_, DbError>(())
    });

    let mut report = ImportReport::default();
    let mut number = 0u64;
    let reject = |report: &mut ImportReport, row: u64, why: String| {
        report.failed += 1;
        if report.errors.len() < KEPT_ERRORS {
            report.errors.push((row, why));
        }
        report.stopped |= !plan.skip_errors;
    };
    let mut lost = false;
    while let Some(batch) = receive.recv().await {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        let first = number + 1;
        number += batch.len() as u64;
        let mut rows = Vec::with_capacity(batch.len());
        let mut at = Vec::with_capacity(batch.len());
        for (i, record) in batch.into_iter().enumerate() {
            match record {
                Ok(row) => {
                    at.push(first + i as u64);
                    rows.push(row);
                }
                Err(why) => reject(&mut report, first + i as u64, why),
            }
            if report.stopped {
                break;
            }
        }
        if rows.is_empty() {
            if report.stopped {
                break;
            }
            continue;
        }
        match inserter.attempt(session.as_mut(), &rows).await {
            Attempt::Done => report.inserted += rows.len() as u64,
            Attempt::Lost(why) => {
                (lost, report.stopped) = (true, true);
                report.errors.push((at[0], format!("the server ended the transaction: {why}")));
            }
            // Without savepoints the transaction cannot go on after an error.
            Attempt::Rejected(why) if single && inserter.savepoint.is_none() => {
                report.stopped = true;
                report.errors.push((at[0], why));
            }
            Attempt::Rejected(why) => {
                let before = report.failed;
                let stopped = report.stopped;
                report.stopped = false;
                for (row, number) in rows.iter().zip(&at) {
                    match inserter.attempt(session.as_mut(), std::slice::from_ref(row)).await {
                        Attempt::Done => report.inserted += 1,
                        Attempt::Rejected(why) => reject(&mut report, *number, why),
                        Attempt::Lost(why) => {
                            (lost, report.stopped) = (true, true);
                            report.errors.push((*number, format!("the server ended the transaction: {why}")));
                        }
                    }
                    if report.stopped {
                        break;
                    }
                }
                report.stopped |= stopped;
                // The batch failed as a whole although every row went in.
                if report.failed == before && !report.stopped {
                    report.errors.push((first, why));
                }
            }
        }
        progress(report.inserted, read.load(Ordering::Relaxed));
        if report.stopped {
            break;
        }
    }
    drop(receive);
    let read_result = reader.await.map_err(io)?;

    let abort = report.stopped || report.cancelled || lost || read_result.is_err();
    if single {
        if abort {
            let rollback = if d == Dialect::MsSql { "IF @@TRANCOUNT > 0 ROLLBACK" } else { "ROLLBACK" };
            // A connection that cannot roll back is closed by dropping the session, which does.
            let _ = session.execute(rollback).await;
            (report.rolled_back, report.inserted) = (true, 0);
        } else {
            session.execute("COMMIT").await?;
        }
    }
    if !report.rolled_back && plan.identity {
        if d == Dialect::MsSql {
            let _ = session.execute(&format!("SET IDENTITY_INSERT {target} OFF")).await;
        }
        if d == Dialect::Postgres {
            // The sequence moves past the imported keys, so that the next insert does not collide.
            for (_, name, _) in &plan.columns {
                let statement = format!(
                    "SELECT setval(s, GREATEST((SELECT COALESCE(MAX({}), 0) FROM {target}), 1)) \
                     FROM pg_get_serial_sequence({}, {}) AS s WHERE s IS NOT NULL",
                    d.quote(name),
                    d.literal(&target),
                    d.literal(name),
                );
                session.execute(&statement).await?;
            }
        }
    }
    session.finish().await?;
    read_result.map_err(|e| {
        let kept =
            if report.rolled_back { "Nothing was kept".into() } else { format!("{} rows were kept", report.inserted) };
        DbError::Other(format!("{e}. {kept}."))
    })?;
    Ok(report)
}

// Running a script file

#[derive(Debug, Default)]
pub struct ScriptReport {
    pub executed: u64,
    pub failed: u64,
    /// Number of the statement (from 1) and the server's message.
    pub errors: Vec<(u64, String)>,
    pub cancelled: bool,
}

/// Reads `path` a piece at a time and hands every statement, with the bytes read so far, to `each`,
/// which returns false to stop. A byte order mark names UTF-16; otherwise the file is UTF-8.
fn read_script(d: Dialect, path: &Path, mut each: impl FnMut(String, u64) -> bool) -> Result<()> {
    let file = File::open(path).map_err(|e| io(format!("{}: {e}", path.display())))?;
    let read = Arc::new(AtomicU64::new(0));
    let mut reader = BufReader::new(TextReader::new(Counted(file, read.clone()), UTF_8));
    let mut delimiter = ";".to_owned();
    let (mut buffer, mut line) = (String::new(), String::new());
    let mut wanted = 64 * 1024;
    loop {
        line.clear();
        let end = reader.read_line(&mut line).map_err(io)? == 0;
        // psql's own commands stand between statements, on a line of their own.
        let command = d == Dialect::Postgres && line.starts_with('\\');
        if !command {
            buffer.push_str(&line);
        }
        if end || command || buffer.len() >= wanted {
            let (statements, used) = sql::scan(d, &buffer, &mut delimiter, end);
            for statement in statements {
                if !each(statement, read.load(Ordering::Relaxed)) {
                    return Ok(());
                }
            }
            buffer.drain(..used);
            if command {
                if !sql::split(d, &buffer).is_empty() {
                    buffer.push_str(&line);
                } else if !line.starts_with("\\restrict") && !line.starts_with("\\unrestrict") {
                    let name = line.split_whitespace().next().unwrap_or_default();
                    return Err(DbError::Unsupported(format!("the psql command {name} in a script")));
                }
            }
            if buffer.len() > STATEMENT_LIMIT {
                return Err(DbError::Other("one statement of the script is longer than 256 MB".into()));
            }
            // Twice what is left before looking again, so that a long statement is not read over and over.
            wanted = (buffer.len() * 2).max(64 * 1024);
        }
        if end {
            return Ok(());
        }
    }
}

/// Runs a script file on one connection, in `database` on MySQL and SQL Server when given.
/// `progress` gets the statements run and the bytes of the file read.
pub async fn run_script(
    driver: &dyn Driver,
    path: &Path,
    database: Option<&str>,
    stop_on_error: bool,
    cancel: &CancelToken,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<ScriptReport> {
    let d = driver.kind().dialect();
    let (send, mut receive) = tokio::sync::mpsc::channel::<(String, u64)>(64);
    let file = path.to_owned();
    let reader = tokio::task::spawn_blocking(move || {
        read_script(d, &file, |statement, read| send.blocking_send((statement, read)).is_ok())
    });
    let mut session = driver.session().await?;
    if let Some(database) = database
        && matches!(d, Dialect::MySql | Dialect::MsSql)
    {
        session.execute(&format!("USE {}", d.quote(database))).await?;
    }
    let mut report = ScriptReport::default();
    let mut number = 0;
    while let Some((statement, read)) = receive.recv().await {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        number += 1;
        // The data lines after it are not SQL and must never be run as statements.
        if d == Dialect::Postgres && sql::first_word(&statement) == "COPY" {
            let upper = statement.to_ascii_uppercase();
            if upper.split_whitespace().collect::<Vec<_>>().join(" ").contains("FROM STDIN") {
                return Err(DbError::Unsupported(format!(
                    "COPY ... FROM stdin (statement {number}; {} ran before it). Make the dump with pg_dump --inserts",
                    report.executed
                )));
            }
        }
        match session.execute(&statement).await {
            Ok(_) => report.executed += 1,
            Err(e) => {
                report.failed += 1;
                if report.errors.len() < KEPT_ERRORS {
                    report.errors.push((number, e.to_string()));
                }
                if stop_on_error {
                    break;
                }
            }
        }
        progress(number, read);
    }
    let stopped = report.cancelled || (stop_on_error && report.failed > 0);
    drop(receive);
    let read_result = reader.await.map_err(io)?;
    session.finish().await?;
    if !stopped {
        read_result.map_err(|e| DbError::Other(format!("{e}. {} statements ran before it.", report.executed)))?;
    }
    Ok(report)
}

// Writing a database as a script

#[derive(Clone, Debug)]
pub struct DumpOptions {
    pub structure: bool,
    pub data: bool,
    /// Schema and table; empty takes everything in the scope, views and routines included.
    pub tables: Vec<(String, String)>,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self { structure: true, data: true, tables: Vec::new() }
    }
}

#[derive(Debug, Default)]
pub struct DumpReport {
    pub tables: u64,
    pub rows: u64,
    /// What the script does not hold.
    pub warnings: Vec<String>,
}

/// Tables with the ones they refer to first, so that their rows can go in while keys are checked.
fn in_key_order<'a>(tables: &[(&'a str, &'a Table)]) -> Vec<(&'a str, &'a Table)> {
    fn visit<'a>(
        i: usize,
        all: &[(&'a str, &'a Table)],
        seen: &mut HashSet<usize>,
        out: &mut Vec<(&'a str, &'a Table)>,
    ) {
        if !seen.insert(i) {
            return;
        }
        let (schema, table) = all[i];
        for key in &table.foreign_keys {
            let owner = key.ref_schema.as_deref().unwrap_or(schema);
            if let Some(other) = all.iter().position(|(s, t)| *s == owner && t.name == key.ref_table) {
                visit(other, all, seen, out);
            }
        }
        out.push(all[i]);
    }
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    for i in 0..tables.len() {
        visit(i, tables, &mut seen, &mut out);
    }
    out
}

/// A file written under another name first, so that a failure or a cancel leaves what was there.
pub(crate) fn partial(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    path.with_file_name(name)
}

/// Writes schema and rows of the catalog in `scope` as a script that `run_script` can run. Foreign
/// keys and triggers follow the data. `progress` gets the table and the rows written of it.
pub async fn dump(
    driver: &dyn Driver,
    scope: &Scope,
    path: &Path,
    options: &DumpOptions,
    cancel: &CancelToken,
    progress: impl FnMut(&str, u64) + Send,
) -> Result<DumpReport> {
    let d = driver.kind().dialect();
    if options.structure && matches!(d, Dialect::Oracle | Dialect::DuckDb) {
        return Err(DbError::Unsupported(format!("writing the structure of {d:?} yet; choose data only")));
    }
    if !options.structure && !options.data {
        return Err(DbError::Other("choose structure, data or both".into()));
    }
    let temp = partial(path);
    let done = write_dump(driver, scope, &temp, options, cancel, progress).await;
    let done = done.and_then(|report| std::fs::rename(&temp, path).map_err(io).map(|()| report));
    if done.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    done
}

async fn write_dump(
    driver: &dyn Driver,
    scope: &Scope,
    path: &Path,
    options: &DumpOptions,
    cancel: &CancelToken,
    mut progress: impl FnMut(&str, u64) + Send,
) -> Result<DumpReport> {
    let d = driver.kind().dialect();
    let catalog: Catalog = driver.catalog(scope).await?;
    let mut out = BufWriter::new(File::create(path).map_err(io)?);
    let mut report = DumpReport::default();
    let mut after = Vec::new();
    let statement =
        |out: &mut BufWriter<File>, sql: &str| writeln!(out, "{};", sql.trim_end().trim_end_matches(';')).map_err(io);
    let whole = options.tables.is_empty();
    // A MySQL dump of one database restores into whatever database is selected.
    let bare_names = d == Dialect::MySql && catalog.schemas.len() == 1;
    let tables: Vec<(&str, &Table)> = catalog
        .schemas
        .iter()
        .flat_map(|s| s.tables.iter().map(move |t| (s.name.as_str(), t)))
        .filter(|(s, t)| whole || options.tables.iter().any(|w| w.0 == *s && w.1 == t.name))
        .collect();
    if !whole && tables.len() != options.tables.len() {
        return Err(DbError::Other("a chosen table is no longer there; refresh and choose again".into()));
    }
    let tables = in_key_order(&tables);
    // SQLite cannot add foreign keys later, so they stay in the table and are not enforced meanwhile.
    let inline_keys = d == Dialect::Sqlite;
    if inline_keys {
        statement(&mut out, "PRAGMA foreign_keys = OFF")?;
    }
    if d == Dialect::MySql {
        statement(&mut out, "SET FOREIGN_KEY_CHECKS = 0")?;
    }

    if options.structure {
        for schema in &catalog.schemas {
            if !whole && !tables.iter().any(|t| t.0 == schema.name) {
                continue;
            }
            if d == Dialect::Postgres && schema.name != "public" {
                statement(&mut out, &format!("CREATE SCHEMA IF NOT EXISTS {}", d.quote(&schema.name)))?;
            }
            if d == Dialect::MsSql && schema.name != "dbo" {
                let create = d.literal(&format!("CREATE SCHEMA {}", d.quote(&schema.name)));
                statement(&mut out, &format!("IF SCHEMA_ID({}) IS NULL EXEC({create})", d.literal(&schema.name)))?;
            }
            if d == Dialect::Postgres {
                for sequence in &schema.sequences {
                    let name = d.qualify(Some(&schema.name), sequence);
                    statement(&mut out, &format!("CREATE SEQUENCE IF NOT EXISTS {name}"))?;
                }
            } else if !schema.sequences.is_empty() && whole {
                report.warnings.push(format!("Sequences of {} are not included.", schema.name));
            }
        }
    }
    for &(_, table) in &tables {
        let mut bare = table.clone();
        if bare_names {
            bare.schema = None;
        }
        if options.structure {
            let keys = if inline_keys { Vec::new() } else { std::mem::take(&mut bare.foreign_keys) };
            for sql in ddl::render(d, &SchemaChange::CreateTable(Box::new(bare.clone())))? {
                statement(&mut out, &sql)?;
            }
            if !keys.is_empty() {
                let actions = keys
                    .into_iter()
                    .map(|mut fk| {
                        if bare_names {
                            fk.ref_schema = None;
                        }
                        TableAction::AddForeignKey(fk)
                    })
                    .collect();
                after.extend(ddl::render(d, &SchemaChange::AlterTable { table: Box::new(bare.clone()), actions })?);
            }
        }
        report.tables += 1;
        if options.data {
            report.rows += write_rows(driver, &mut out, table, &bare, cancel, &mut progress).await?;
        }
        if d == Dialect::Postgres && (options.data || options.structure) {
            for column in &table.columns {
                let table_name = d.qualify(table.schema.as_deref(), &table.name);
                let serial = column.default.as_deref().and_then(|x| x.strip_prefix("nextval('"));
                let sequence = match serial.and_then(|x| x.split_once('\'')) {
                    Some((name, _)) => d.literal(name),
                    None if column.auto_increment => {
                        format!("pg_get_serial_sequence({}, {})", d.literal(&table_name), d.literal(&column.name))
                    }
                    None => continue,
                };
                after.push(format!(
                    "SELECT setval({sequence}, COALESCE(MAX({}), 0) + 1, false) FROM {table_name}",
                    d.quote(&column.name)
                ));
            }
        }
    }
    for sql in after {
        statement(&mut out, &sql)?;
    }
    if options.structure && whole {
        write_programs(driver, &mut out, &catalog, &mut report).await?;
    }
    if inline_keys {
        statement(&mut out, "PRAGMA foreign_keys = ON")?;
    }
    if d == Dialect::MySql {
        statement(&mut out, "SET FOREIGN_KEY_CHECKS = 1")?;
    }
    out.flush().map_err(io)?;
    Ok(report)
}

async fn write_rows(
    driver: &dyn Driver,
    out: &mut BufWriter<File>,
    table: &Table,
    bare: &Table,
    cancel: &CancelToken,
    progress: &mut (impl FnMut(&str, u64) + Send),
) -> Result<u64> {
    let d = driver.kind().dialect();
    let writable: Vec<&Column> = table
        .columns
        .iter()
        // SQL Server fills row versions itself.
        .filter(|c| {
            c.generated.is_none()
                && !(d == Dialect::MsSql && ["timestamp", "rowversion"].contains(&c.data_type.as_str()))
        })
        .collect();
    if writable.is_empty() {
        return Ok(0);
    }
    let names: Vec<String> = writable.iter().map(|c| d.quote(&c.name)).collect();
    let names = names.join(", ");
    let source = d.qualify(table.schema.as_deref(), &table.name);
    let target = d.qualify(bare.schema.as_deref(), &table.name);
    let identity = table.columns.iter().any(|c| c.auto_increment);
    // Explicit ids must be accepted by identity columns.
    let overriding = if d == Dialect::Postgres && identity { " OVERRIDING SYSTEM VALUE" } else { "" };
    let head = format!("INSERT INTO {target} ({names}){overriding} VALUES");
    let size = if d == Dialect::Oracle { 1 } else { BATCH };
    let opts = QueryOpts { chunk_rows: size, ..Default::default() };
    let mut result = driver.query(&format!("SELECT {names} FROM {source}"), opts).await?;
    let mut count = 0u64;
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        for part in chunk?.chunks(size) {
            if count == 0 && d == Dialect::MsSql && identity {
                writeln!(out, "SET IDENTITY_INSERT {target} ON;").map_err(io)?;
            }
            let rows: Vec<String> = part
                .iter()
                .map(|row| format!("({})", row.iter().map(|v| literal(d, v)).collect::<Vec<_>>().join(", ")))
                .collect();
            count += rows.len() as u64;
            writeln!(out, "{head}\n{};", rows.join(",\n")).map_err(io)?;
        }
        progress(&table.name, count);
    }
    if count > 0 && d == Dialect::MsSql && identity {
        writeln!(out, "SET IDENTITY_INSERT {target} OFF;").map_err(io)?;
    }
    Ok(count)
}

/// Views, routines and triggers, after the data.
async fn write_programs(
    driver: &dyn Driver,
    out: &mut BufWriter<File>,
    catalog: &Catalog,
    report: &mut DumpReport,
) -> Result<()> {
    let d = driver.kind().dialect();
    let mut programs = Vec::new();
    // shortcut: views are written in catalog order; a view on a later view needs a second run.
    for schema in &catalog.schemas {
        let owner = matches!(d, Dialect::Postgres | Dialect::MsSql).then(|| schema.name.clone());
        for view in &schema.views {
            let object = ObjectRef { schema: owner.clone(), name: view.name.clone(), kind: ObjectKind::View };
            programs.push(driver.ddl(&object).await?);
        }
    }
    for schema in &catalog.schemas {
        for routine in &schema.routines {
            let object =
                ObjectRef { schema: Some(schema.name.clone()), name: routine.name.clone(), kind: ObjectKind::Routine };
            programs.push(driver.ddl(&object).await?);
        }
        programs.extend(schema.tables.iter().flat_map(|t| t.triggers.iter().cloned()));
    }
    if d == Dialect::MsSql {
        // The catalog does not list triggers.
        let query =
            "SELECT OBJECT_DEFINITION(object_id) FROM sys.triggers WHERE parent_class = 1 AND is_ms_shipped = 0";
        let mut result = driver.query(query, QueryOpts::default()).await?;
        while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
            for row in chunk? {
                match row.first() {
                    Some(Value::Text(text)) => programs.push(text.clone()),
                    _ => report.warnings.push("An encrypted trigger is not included.".into()),
                }
            }
        }
    }
    for program in programs {
        let program = program.trim_end().trim_end_matches(';');
        match d {
            Dialect::MySql => writeln!(out, "DELIMITER $$\n{program}$$\nDELIMITER ;"),
            // Each must be the only statement of its batch.
            Dialect::MsSql => writeln!(out, "GO\n{program}\nGO"),
            _ => writeln!(out, "{program};"),
        }
        .map_err(io)?;
    }
    Ok(())
}

// Tables as files

/// One file name per table, `schema.table.csv`, with characters Windows refuses replaced and a number
/// where two names would be the same file.
pub fn csv_files(folder: &Path, tables: &[(Option<String>, String)]) -> Vec<PathBuf> {
    let mut taken = HashSet::new();
    tables
        .iter()
        .map(|(schema, table)| {
            let name = schema.as_ref().map_or_else(|| table.clone(), |s| format!("{s}.{table}"));
            let name: String =
                name.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
            let mut unique = name.clone();
            let mut n = 1;
            while !taken.insert(unique.to_lowercase()) {
                n += 1;
                unique = format!("{name}-{n}");
            }
            folder.join(format!("{unique}.csv"))
        })
        .collect()
}

/// Writes every table to its file and returns the rows written. Files that exist are replaced; the
/// caller asks first. `progress` gets the table and its rows so far.
pub async fn export_tables(
    driver: &dyn Driver,
    tables: &[(Option<String>, String)],
    files: &[PathBuf],
    options: &TextOptions,
    cancel: &CancelToken,
    mut progress: impl FnMut(&str, u64) + Send,
) -> Result<u64> {
    let d = driver.kind().dialect();
    let mut total = 0;
    for ((schema, table), file) in tables.iter().zip(files) {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let query = format!("SELECT * FROM {}", d.qualify(schema.as_deref(), table));
        let result = driver.query(&query, QueryOpts::default()).await?;
        let temp = partial(file);
        let format = Format::Csv;
        let done = export_until(result, format, &temp, options, None, cancel, |n| progress(table, n)).await;
        let done = done.and_then(|n| std::fs::rename(&temp, file).map_err(io).map(|()| n));
        if done.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        total += done?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(d: Dialect, name: &str, text: &[u8]) -> Result<Vec<String>> {
        let path = std::env::temp_dir().join(format!("dbms-{name}-{}.sql", std::process::id()));
        std::fs::write(&path, text).map_err(io)?;
        let mut found = Vec::new();
        let done = read_script(d, &path, |s, _| {
            found.push(s);
            true
        });
        let _ = std::fs::remove_file(path);
        done.map(|()| found)
    }

    #[test]
    fn scripts_read_in_pieces_split_as_whole_ones_do() {
        let row = "INSERT INTO t VALUES ('a;\nb', '--', 'x''y'); -- c;\n/* ; */\n";
        let long = format!("INSERT INTO t VALUES\n{};\n", vec!["('é;')"; 40_000].join(",\n"));
        let mysql = "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; END$$\nDELIMITER ;\nSELECT 2;\n";
        let text = format!("{}{long}{mysql}SELECT 'end'", row.repeat(3000));
        let found = script(Dialect::MySql, "pieces", text.as_bytes()).unwrap();
        assert_eq!(found, sql::split(Dialect::MySql, &text));
        assert_eq!(found.len(), 3000 + 1 + 3);
        assert!(text.len() > 300_000);

        let utf16: Vec<u8> = "\u{feff}SELECT N'é';\r\nGO\r\nCREATE PROC p AS SELECT 1; SELECT 2;\r\nGO\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let found = script(Dialect::MsSql, "utf16", &utf16).unwrap();
        assert_eq!(found, ["SELECT N'é'", "CREATE PROC p AS SELECT 1; SELECT 2;"]);

        assert!(script(Dialect::MySql, "bad", b"SELECT '\xff';").is_err());
        let psql = b"-- x\n\\restrict abc\nSELECT 1;\nSELECT $$\n\\d\n$$;\n";
        assert_eq!(script(Dialect::Postgres, "psql", psql).unwrap().len(), 2);
        assert!(script(Dialect::Postgres, "connect", b"SELECT 1;\n\\connect other\n").is_err());
    }

    #[test]
    fn fields_become_values_the_column_takes() {
        use Dialect::*;
        assert_eq!(field(Sqlite, "BLOB", Some("0x0a")), Value::Bytes(vec![10]));
        assert_eq!(field(Sqlite, "TEXT", Some("0x0a")), Value::Text("0x0a".into()));
        assert_eq!(field(MsSql, "bit", Some("TRUE")), Value::Bool(true));
        assert_eq!(field(MySql, "bit(1)", Some("0x01")), Value::Bytes(vec![1]));
        assert_eq!(field(MySql, "int", None), Value::Null);
        assert_eq!(field_literal(MySql, "int", Some("5")), "5");
        assert_eq!(field_literal(MySql, "int", Some("1); DROP")), "'1); DROP'");
    }

    #[test]
    fn file_names_are_safe_and_do_not_collide() {
        let tables = [(None, "a/b".to_owned()), (None, "A_b".to_owned()), (Some("s".to_owned()), "t".to_owned())];
        let names: Vec<String> = csv_files(Path::new("d"), &tables)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a_b.csv", "A_b-2.csv", "s.t.csv"]);
    }
}
