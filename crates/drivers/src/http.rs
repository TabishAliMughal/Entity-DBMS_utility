//! What the engines reached over HTTP share: the client, error mapping, cancel and result delivery.

use std::time::Duration;

use async_trait::async_trait;
use sqv_core::*;
use tokio::sync::mpsc;

/// A statement runner. A clone that carries server-side state (a stream or session id) is a session.
#[async_trait]
pub(crate) trait Remote: Clone + Send + Sync + 'static {
    /// Runs one statement and sends its result: columns then rows, or the affected count.
    async fn run(&self, sql: &str, opts: &QueryOpts, out: &mpsc::Sender<Batch>) -> Result<()>;

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

pub(crate) struct RemoteSession<R>(pub R);

#[async_trait]
impl<R: Remote> Session for RemoteSession<R> {
    async fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        execute(&self.0, sql).await
    }

    async fn query(&mut self, sql: &str, opts: QueryOpts, out: mpsc::Sender<Batch>) -> Result<()> {
        self.0.run(sql, &opts, &out).await
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        self.0.close().await
    }
}

pub(crate) async fn query<R: Remote>(remote: &R, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
    let (remote, sql) = (remote.clone(), sql.to_owned());
    let (out, mut incoming) = mpsc::channel(2);
    let task = tokio::spawn(async move { remote.run(&sql, &opts, &out).await });
    let finished = |done: std::result::Result<Result<()>, tokio::task::JoinError>| {
        done.map_err(|e| DbError::Other(e.to_string())).and_then(|r| r)
    };
    let columns = match incoming.recv().await {
        Some(Batch::Columns(columns)) => columns,
        _ => {
            finished(task.await)?;
            return Ok(QueryResult { columns: Vec::new(), rows: Box::pin(futures_util::stream::empty()) });
        }
    };
    let rows = async_stream::try_stream! {
        while let Some(batch) = incoming.recv().await {
            if let Batch::Rows(rows) = batch {
                yield rows;
            }
        }
        finished(task.await)?;
    };
    Ok(QueryResult { columns, rows: Box::pin(rows) })
}

/// The whole result of a statement, for catalog queries.
pub(crate) async fn fetch<R: Remote>(remote: &R, sql: &str) -> Result<DataSet> {
    Ok(collect(remote, sql).await?.0)
}

pub(crate) async fn execute<R: Remote>(remote: &R, sql: &str) -> Result<ExecResult> {
    Ok(ExecResult { rows_affected: collect(remote, sql).await?.1 })
}

async fn collect<R: Remote>(remote: &R, sql: &str) -> Result<(DataSet, u64)> {
    let (out, mut incoming) = mpsc::channel(2);
    let opts = QueryOpts::default();
    let gather = async {
        let (mut set, mut affected) = (DataSet::default(), 0);
        while let Some(batch) = incoming.recv().await {
            match batch {
                Batch::Columns(columns) => set.columns = columns,
                Batch::Rows(mut rows) => set.rows.append(&mut rows),
                Batch::Affected(n) => affected = n,
            }
        }
        (set, affected)
    };
    let run = async move { remote.run(sql, &opts, &out).await };
    let (done, got) = tokio::join!(run, gather);
    done?;
    Ok(got)
}

/// Sends a fully loaded result in chunks; stops quietly when nobody listens.
pub(crate) async fn deliver(
    out: &mpsc::Sender<Batch>,
    columns: Vec<ResultColumn>,
    mut rows: Vec<Row>,
    affected: u64,
    chunk_rows: usize,
) {
    if columns.is_empty() {
        let _ = out.send(Batch::Affected(affected)).await;
        return;
    }
    if out.send(Batch::Columns(columns)).await.is_err() {
        return;
    }
    let size = chunk_rows.max(1);
    while !rows.is_empty() {
        let rest = rows.split_off(size.min(rows.len()));
        if out.send(Batch::Rows(std::mem::replace(&mut rows, rest))).await.is_err() {
            return;
        }
    }
}

/// Gives up on `work` as soon as the token is cancelled.
pub(crate) async fn cancellable<T>(token: &CancelToken, work: impl Future<Output = Result<T>>) -> Result<T> {
    let cancelled = async {
        while !token.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Err(DbError::Cancelled),
        done = work => done,
    }
}

pub(crate) fn map_err(error: reqwest::Error) -> DbError {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    if message.to_ascii_lowercase().contains("certificate") {
        DbError::Tls(message)
    } else if error.is_timeout() {
        DbError::Timeout(message)
    } else if error.is_connect() || error.is_request() || error.is_body() {
        DbError::Connect(message)
    } else {
        DbError::Other(message)
    }
}

/// `timeout` limits connecting only; a statement may run for long.
pub(crate) fn client(timeout: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder().connect_timeout(timeout).user_agent("EntitySQLViewer")
}

pub(crate) fn build(builder: reqwest::ClientBuilder) -> Result<reqwest::Client> {
    builder.build().map_err(map_err)
}

/// The error of a response that is not a success, by status.
pub(crate) fn status_error(status: reqwest::StatusCode, message: String) -> DbError {
    match status.as_u16() {
        401 => DbError::Auth(message),
        403 => DbError::Permission(message),
        408 | 504 => DbError::Timeout(message),
        _ if message.contains("syntax error") => DbError::Syntax { message, line: None, column: None },
        _ => DbError::Other(message),
    }
}
