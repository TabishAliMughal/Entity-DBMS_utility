//! Checks the conformance suite itself with an in-memory fake driver.

use async_trait::async_trait;
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use futures_util::stream;

struct Fake {
    engine: Engine,
    ignores_chunk_size: bool,
}

#[async_trait]
impl Driver for Fake {
    fn kind(&self) -> Engine {
        self.engine
    }
    async fn ping(&self) -> Result<ServerInfo> {
        Ok(ServerInfo { version: "1".into(), flavour: None })
    }
    async fn catalog(&self, _: &Scope) -> Result<Catalog> {
        let table = Table { name: "Customer".into(), ..Default::default() };
        Ok(Catalog { schemas: vec![Schema { tables: vec![table], ..Default::default() }] })
    }
    async fn query(&self, _: &str, opts: QueryOpts) -> Result<QueryResult> {
        let size = if self.ignores_chunk_size { 3 } else { opts.chunk_rows };
        let rows: Vec<Row> = (1..=3).map(|i| vec![Value::Int(i)]).collect();
        let chunks: Vec<Result<Vec<Row>>> = rows.chunks(size).map(|c| Ok(c.to_vec())).collect();
        Ok(QueryResult { columns: Vec::new(), rows: Box::pin(stream::iter(chunks)) })
    }
    async fn execute_bound(&self, _: &str, _: &[Value]) -> Result<ExecResult> {
        Err(DbError::Unsupported("bound values".into()))
    }
    async fn execute(&self, _: &str) -> Result<ExecResult> {
        Err(DbError::Syntax { message: "no".into(), line: None, column: None })
    }
    async fn explain(&self, _: &str) -> Result<Plan> {
        Ok(Plan { operation: "scan".into(), ..Default::default() })
    }
    async fn ddl(&self, _: &ObjectRef) -> Result<String> {
        Err(DbError::Unsupported("ddl".into()))
    }
    async fn stats(&self, _: StatKind) -> Result<DataSet> {
        Err(DbError::PrerequisiteMissing("extension".into()))
    }
    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Err(DbError::Unsupported("admin".into()))
    }
    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        token.mark_cancelled();
        Ok(())
    }
}

const SAMPLE: Sample<'static> = Sample { three_rows: "SELECT", table: "customer" };

#[tokio::test]
async fn only_claimed_features_are_checked() {
    let sqlite = Fake { engine: Engine::Sqlite, ignores_chunk_size: false };
    assert_eq!(run(&sqlite, &SAMPLE).await, Vec::<String>::new());
}

#[tokio::test]
async fn failures_are_reported() {
    let mysql = Fake { engine: Engine::MySql, ignores_chunk_size: true };
    let failures = run(&mysql, &SAMPLE).await;
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert!(failures[0].starts_with("query streams in chunks"));
    assert!(failures[1].starts_with("admin users"));
}
