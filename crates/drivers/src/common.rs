//! Error mapping and the chunked row stream shared by the sqlx drivers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use dbms_core::{DataSet, DbError, Row, Value};
use sqlx::Database;
use sqlx::error::DatabaseError;
use sqlx::pool::PoolConnection;

pub(crate) fn map_err(error: sqlx::Error) -> DbError {
    use sqlx::Error as E;
    match error {
        E::Database(db) => database_error(db.as_ref()),
        // rustls reports certificate problems as I/O errors.
        E::Io(e) if e.to_string().contains("certificate") => DbError::Tls(e.to_string()),
        E::Io(e) => DbError::Connect(e.to_string()),
        E::Tls(e) => DbError::Tls(e.to_string()),
        E::PoolTimedOut => DbError::Timeout("no connection became available".into()),
        other => DbError::Other(other.to_string()),
    }
}

fn database_error(db: &dyn DatabaseError) -> DbError {
    let message = db.message().to_owned();
    let code = db.code().unwrap_or_default().into_owned();
    if let Some(pg) = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
        return match code.as_str() {
            "57014" => DbError::Cancelled,
            "28000" | "28P01" => DbError::Auth(message),
            "42501" => DbError::Permission(message),
            "42601" => {
                // The position counts characters of the statement; the editor turns it into a line.
                let column = match pg.position() {
                    Some(sqlx::postgres::PgErrorPosition::Original(p)) => u32::try_from(p).ok(),
                    _ => None,
                };
                DbError::Syntax { message, line: None, column }
            }
            _ => DbError::Other(message),
        };
    }
    if let Some(mysql) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return match mysql.number() {
            1317 => DbError::Cancelled,
            1045 => DbError::Auth(message),
            1044 | 1142 | 1143 | 1227 | 1290 | 1370 => DbError::Permission(message),
            1064 => {
                let line = message.rsplit_once("at line ").and_then(|(_, n)| n.trim().parse().ok());
                DbError::Syntax { message, line, column: None }
            }
            _ => DbError::Other(message),
        };
    }
    // SQLite reports extended result codes; the low byte is the primary one.
    match code.parse::<u32>().map(|c| c & 0xff) {
        Ok(9) => DbError::Cancelled,
        Ok(3 | 8 | 23) => DbError::Permission(message),
        Ok(5 | 6) => DbError::Timeout(message),
        Ok(14 | 26) => DbError::Connect(message),
        _ if message.contains("syntax error") || message.contains("incomplete input") => {
            DbError::Syntax { message, line: None, column: None }
        }
        _ => DbError::Other(message),
    }
}

/// UTF-8 text, or the raw bytes when the server sent something else.
pub(crate) fn text_or_bytes(bytes: &[u8]) -> Value {
    std::str::from_utf8(bytes).map_or_else(|_| Value::Bytes(bytes.to_vec()), |s| Value::Text(s.to_owned()))
}

/// Cell of a catalog result as a string; NULL is `None`.
pub(crate) fn opt(row: &Row, i: usize) -> Option<String> {
    match row.get(i)? {
        Value::Null => None,
        Value::Bool(v) => Some(if *v { "1" } else { "0" }.into()),
        Value::Int(v) => Some(v.to_string()),
        Value::UInt(v) => Some(v.to_string()),
        Value::Float(v) => Some(v.to_string()),
        Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => Some(v.clone()),
        Value::Bytes(v) => Some(String::from_utf8_lossy(v).into_owned()),
    }
}

pub(crate) fn text(row: &Row, i: usize) -> String {
    opt(row, i).unwrap_or_default()
}

pub(crate) fn flag(row: &Row, i: usize) -> bool {
    matches!(opt(row, i).as_deref(), Some("1" | "t" | "true" | "YES" | "yes"))
}

pub(crate) fn number(row: &Row, i: usize) -> Option<u64> {
    opt(row, i).and_then(|s| s.parse().ok())
}

/// First column of every row.
pub(crate) fn column(set: &DataSet) -> Vec<String> {
    set.rows.iter().map(|r| text(r, 0)).collect()
}

/// A pooled connection that is running a query. Dropped before the result was read to the end,
/// it is closed instead of returned, so that nobody has to drain a huge result.
pub(crate) struct Lease<DB: Database> {
    pub conn: PoolConnection<DB>,
    pub done: bool,
    pub discard_unfinished: bool,
    /// Keeps the cancel registration alive while the query runs.
    pub _running: Option<Running>,
}

impl<DB: Database> Lease<DB> {
    /// The result was read to the end.
    pub fn finish(&mut self) {
        self.done = true;
    }
}

impl<DB: Database> Drop for Lease<DB> {
    fn drop(&mut self) {
        if !self.done && self.discard_unfinished {
            self.conn.close_on_drop();
        }
    }
}

/// Server session id of every running query, by cancel token.
#[derive(Clone, Default)]
pub(crate) struct Sessions(Arc<Mutex<HashMap<u64, String>>>);

impl Sessions {
    fn map(&self) -> MutexGuard<'_, HashMap<u64, String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn start(&self, token: u64, session: String) -> Running {
        self.map().insert(token, session);
        Running { sessions: self.clone(), token }
    }

    pub fn session(&self, token: u64) -> Option<String> {
        self.map().get(&token).cloned()
    }
}

pub(crate) struct Running {
    sessions: Sessions,
    token: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.sessions.map().remove(&self.token);
    }
}

/// How long fetched rows may wait for a chunk to fill.
pub const FLUSH: std::time::Duration = std::time::Duration::from_millis(100);

/// Streams `sql` on the leased connection `$lease` in chunks of `$opts.chunk_rows`.
/// A macro because the sqlx executor bounds cannot be written once for all databases.
macro_rules! row_stream {
    ($lease:expr, $sql:expr, $opts:expr, $decode:path) => {{
        let mut lease = $lease;
        let sql: String = $sql;
        let cancel = $opts.cancel.clone();
        let size = $opts.chunk_rows.max(1);
        let stream = async_stream::try_stream! {
            if cancel.is_cancelled() {
                lease.finish();
                Err(dbms_core::DbError::Cancelled)?;
            }
            {
                let mut rows = sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).fetch(&mut *lease.conn);
                let mut chunk = Vec::with_capacity(size.min(1000));
                while let Some(row) = futures_util::TryStreamExt::try_next(&mut rows)
                    .await
                    .map_err($crate::common::map_err)?
                {
                    chunk.push($decode(&row)?);
                    if chunk.len() >= size {
                        if cancel.is_cancelled() {
                            Err(dbms_core::DbError::Cancelled)?;
                        }
                        yield std::mem::replace(&mut chunk, Vec::with_capacity(size.min(1000)));
                    }
                }
                if !chunk.is_empty() {
                    yield chunk;
                }
            }
            lease.finish();
            // Some servers end a killed query as if it had finished.
            if cancel.is_cancelled() {
                Err(dbms_core::DbError::Cancelled)?;
            }
        };
        Box::pin(stream) as dbms_core::RowStream
    }};
}
pub(crate) use row_stream;

/// The body of `Session::query`: like `row_stream!`, but on a connection the caller keeps.
macro_rules! session_query {
    ($conn:expr, $sql:expr, $opts:expr, $out:expr, $columns:path, $decode:path) => {{
        use dbms_core::{Batch, DbError};
        use futures_util::TryStreamExt as _;
        use sqlx::{Either, Executor as _, Row as _, SqlSafeStr as _, Statement as _};

        let size = $opts.chunk_rows.max(1);
        let cancel = &$opts.cancel;
        // Only needed for a result without rows; MySQL cannot prepare every statement.
        let prepared = (&mut **$conn)
            .prepare(sqlx::AssertSqlSafe($sql.to_owned()).into_sql_str())
            .await
            .map(|statement| $columns(statement.columns()));
        let mut columns_sent = false;
        let mut affected = 0;
        let mut chunk = Vec::with_capacity(size.min(1000));
        let mut flushed = std::time::Instant::now();
        {
            let mut items = sqlx::raw_sql(sqlx::AssertSqlSafe($sql.to_owned())).fetch_many(&mut **$conn);
            loop {
                if cancel.is_cancelled() {
                    return Err(DbError::Cancelled);
                }
                // Rows that have waited are sent on, also while the server is still working.
                let next = if chunk.is_empty() {
                    Some(items.try_next().await)
                } else {
                    let wait = $crate::common::FLUSH.saturating_sub(flushed.elapsed());
                    tokio::time::timeout(wait, items.try_next()).await.ok()
                };
                let Some(next) = next else {
                    flushed = std::time::Instant::now();
                    if $out.send(Batch::Rows(std::mem::take(&mut chunk))).await.is_err() {
                        return Ok(());
                    }
                    continue;
                };
                match next.map_err($crate::common::map_err)? {
                    Some(Either::Left(done)) => affected += done.rows_affected(),
                    Some(Either::Right(row)) => {
                        if !columns_sent {
                            columns_sent = true;
                            // The prepared statement knows the declared types; a cached one can be stale.
                            let actual = $columns(row.columns());
                            let columns = match &prepared {
                                Ok(p) if p.iter().map(|c| &c.name).eq(actual.iter().map(|c| &c.name)) => p.clone(),
                                _ => actual,
                            };
                            if $out.send(Batch::Columns(columns)).await.is_err() {
                                return Ok(());
                            }
                        }
                        chunk.push($decode(&row)?);
                        if chunk.len() >= size || flushed.elapsed() >= $crate::common::FLUSH {
                            flushed = std::time::Instant::now();
                            let full = std::mem::replace(&mut chunk, Vec::with_capacity(size.min(1000)));
                            if $out.send(Batch::Rows(full)).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                    None => break,
                }
            }
        }
        // Some servers end a killed query as if it had finished.
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        // A closed receiver means nobody wants the rest.
        if !chunk.is_empty() {
            let _ = $out.send(Batch::Rows(chunk)).await;
        } else if !columns_sent {
            let _ = match prepared {
                Ok(columns) if !columns.is_empty() => $out.send(Batch::Columns(columns)).await,
                _ => $out.send(Batch::Affected(affected)).await,
            };
        }
        Ok(())
    }};
}
pub(crate) use session_query;
