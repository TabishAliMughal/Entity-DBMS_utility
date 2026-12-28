use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use futures_core::Stream;

use crate::{Capabilities, Catalog, Engine, Result, SchemaChange, Value, ddl};

#[derive(Clone, Debug, Default)]
pub struct ServerInfo {
    pub version: String,
    /// Detected flavour of the family, for example MariaDB behind a MySQL profile.
    pub flavour: Option<Engine>,
}

/// Limits a catalog read. `None` means the connection's current database, all schemas.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub database: Option<String>,
    pub schema: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ObjectRef {
    pub schema: Option<String>,
    pub name: String,
    pub kind: ObjectKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObjectKind {
    #[default]
    Table,
    View,
    Routine,
    Trigger,
    Sequence,
    Event,
}

/// Cancellation flag shared between the caller and a running query.
#[derive(Clone, Debug)]
pub struct CancelToken {
    id: u64,
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), cancelled: Arc::default() }
    }

    /// Lets a driver map the query to its server session.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
pub struct QueryOpts {
    /// Rows per chunk of the stream.
    pub chunk_rows: usize,
    pub cancel: CancelToken,
}

impl Default for QueryOpts {
    fn default() -> Self {
        Self { chunk_rows: 1000, cancel: CancelToken::new() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResultColumn {
    pub name: String,
    pub data_type: String,
}

pub type Row = Vec<Value>;
pub type RowStream = Pin<Box<dyn Stream<Item = Result<Vec<Row>>> + Send>>;

pub struct QueryResult {
    pub columns: Vec<ResultColumn>,
    pub rows: RowStream,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ExecResult {
    pub rows_affected: u64,
}

/// Engine-neutral explain plan node.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub operation: String,
    pub detail: String,
    pub rows: Option<f64>,
    pub cost: Option<f64>,
    pub children: Vec<Plan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatKind {
    Sizes,
    RowCounts,
    IndexUsage,
    TopQueries,
    ServerStatus,
    Sessions,
    Locks,
}

/// A small fully-loaded result, used by statistics and administration views.
#[derive(Clone, Debug, Default)]
pub struct DataSet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Row>,
}

#[async_trait]
pub trait Admin: Send + Sync {
    async fn users(&self) -> Result<DataSet>;
    /// What one user or role has been granted.
    async fn privileges(&self, user: &str) -> Result<DataSet>;
    async fn variables(&self) -> Result<DataSet>;
    async fn processes(&self) -> Result<DataSet>;
    async fn kill(&self, process_id: &str) -> Result<()>;
}

/// What a session query sends, in order: columns then chunks of rows, or only the affected count.
#[derive(Clone, Debug)]
pub enum Batch {
    Columns(Vec<ResultColumn>),
    Rows(Vec<Row>),
    Affected(u64),
}

/// One connection, for statements that depend on each other: scripts, transactions and the editor.
#[async_trait]
pub trait Session: Send {
    async fn execute(&mut self, sql: &str) -> Result<ExecResult>;
    /// `Driver::execute_bound` on this connection, so that it belongs to its transaction.
    async fn execute_bound(&mut self, _sql: &str, _params: &[Value]) -> Result<ExecResult> {
        Err(crate::DbError::Unsupported("bound statements in a session on this engine".into()))
    }
    /// Runs one statement and sends its result to `out`; dropping the receiver stops the reading.
    /// `Driver::cancel` with the token of `opts` stops it on the server.
    async fn query(&mut self, sql: &str, opts: QueryOpts, out: tokio::sync::mpsc::Sender<Batch>) -> Result<()>;
    /// Rolls back anything left open. Dropping without this is allowed but cannot clean up as well.
    async fn finish(self: Box<Self>) -> Result<()>;
}

#[async_trait]
pub trait Driver: Send + Sync {
    fn kind(&self) -> Engine;

    fn capabilities(&self) -> Capabilities {
        self.kind().capabilities()
    }

    async fn ping(&self) -> Result<ServerInfo>;
    async fn catalog(&self, scope: &Scope) -> Result<Catalog>;
    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult>;
    async fn execute(&self, sql: &str) -> Result<ExecResult>;
    /// Runs one statement with `params` bound, in order, to its `Dialect::placeholder`s.
    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult>;
    async fn session(&self) -> Result<Box<dyn Session>> {
        Err(crate::DbError::Unsupported("scripts on this engine".into()))
    }

    async fn explain(&self, sql: &str) -> Result<Plan>;
    async fn ddl(&self, object: &ObjectRef) -> Result<String>;

    fn render_ddl(&self, change: &SchemaChange) -> Result<Vec<String>> {
        ddl::render(self.kind().dialect(), change)
    }

    /// Runs rendered DDL in order, stopping at the first error. Drivers of engines with
    /// transactional DDL override this so that a failure leaves nothing behind.
    async fn apply(&self, statements: &[String]) -> Result<()> {
        for statement in statements {
            self.execute(statement).await?;
        }
        Ok(())
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet>;
    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>>;
    async fn cancel(&self, token: &CancelToken) -> Result<()>;
}
