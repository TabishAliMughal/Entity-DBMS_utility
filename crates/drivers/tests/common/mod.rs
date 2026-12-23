#![allow(dead_code)]

use std::future::poll_fn;
use std::path::PathBuf;

use sqv_core::*;

/// A scratch file; `SQV_TEST_DIR` chooses the folder.
pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::var_os("SQV_TEST_DIR").map_or_else(|| env!("CARGO_TARGET_TMPDIR").into(), PathBuf::from);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("sqv-{}-{name}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

pub async fn drain(mut result: QueryResult) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        rows.extend(chunk?);
    }
    Ok(rows)
}

pub async fn all(driver: &dyn Driver, sql: &str) -> Vec<Row> {
    drain(driver.query(sql, QueryOpts::default()).await.unwrap()).await.unwrap()
}

pub async fn count(driver: &dyn Driver, sql: &str) -> i64 {
    match all(driver, sql).await[0][0] {
        Value::Int(n) => n,
        ref other => panic!("not a count: {other:?}"),
    }
}

pub fn table<'a>(catalog: &'a Catalog, name: &str) -> &'a Table {
    catalog
        .schemas
        .iter()
        .flat_map(|s| &s.tables)
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| panic!("no table {name}"))
}

/// Everything a session query sends, in chunks of two rows.
pub async fn batches(session: &mut dyn Session, sql: &str) -> Vec<Batch> {
    let (out, mut incoming) = tokio::sync::mpsc::channel(1);
    let opts = QueryOpts { chunk_rows: 2, ..Default::default() };
    let collect = async {
        let mut got = Vec::new();
        while let Some(batch) = incoming.recv().await {
            got.push(batch);
        }
        got
    };
    let (result, got) = tokio::join!(session.query(sql, opts, out), collect);
    result.unwrap();
    got
}
