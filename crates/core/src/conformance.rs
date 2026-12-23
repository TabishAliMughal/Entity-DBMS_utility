//! Behaviour every driver must have, limited to what its `Capabilities` claim.
//! Driver tests call [`run`] against a live database holding the sample schema.

use std::future::poll_fn;

use crate::{DbError, Driver, QueryOpts, Result, Scope, StatKind};

/// Engine-specific inputs.
pub struct Sample<'a> {
    /// A query returning exactly three rows.
    pub three_rows: &'a str,
    /// A table that exists in the sample schema.
    pub table: &'a str,
}

/// Returns one message per failed check; an empty list means the driver conforms.
pub async fn run(driver: &dyn Driver, sample: &Sample<'_>) -> Vec<String> {
    let mut failures = Vec::new();
    let mut check = |name: &str, outcome: Result<bool>| match outcome {
        Ok(true) => {}
        Ok(false) => failures.push(format!("{name}: wrong result")),
        Err(e) => failures.push(format!("{name}: {e}")),
    };
    let caps = driver.capabilities();

    check("ping", driver.ping().await.map(|info| !info.version.is_empty()));
    check(
        "catalog",
        driver
            .catalog(&Scope::default())
            .await
            .map(|c| c.schemas.iter().flat_map(|s| &s.tables).any(|t| t.name.eq_ignore_ascii_case(sample.table))),
    );
    check("query streams in chunks", stream_shape(driver, sample.three_rows).await.map(|s| s == [2, 1]));
    check("syntax error is reported", Ok(driver.execute("THIS IS NOT SQL").await.is_err()));

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    check("cancel", driver.cancel(&token).await.map(|()| token.is_cancelled()));

    if caps.has_explain {
        check("explain", driver.explain(sample.three_rows).await.map(|p| !p.operation.is_empty()));
    }
    for (kind, claimed) in [
        (StatKind::IndexUsage, caps.has_index_stats),
        (StatKind::TopQueries, caps.has_query_stats),
        (StatKind::ServerStatus, caps.has_server_status),
    ] {
        if claimed {
            let ok = match driver.stats(kind).await {
                Ok(_) | Err(DbError::PrerequisiteMissing(_)) => Ok(true),
                Err(e) => Err(e),
            };
            check(&format!("stats {kind:?}"), ok);
        }
    }
    if caps.has_users {
        let users = async { driver.admin().await?.users().await };
        check("admin users", users.await.map(|u| !u.rows.is_empty()));
    }
    failures
}

/// Sizes of the chunks returned for `sql` with two rows per chunk.
async fn stream_shape(driver: &dyn Driver, sql: &str) -> Result<Vec<usize>> {
    let mut rows = driver.query(sql, QueryOpts { chunk_rows: 2, ..Default::default() }).await?.rows;
    let mut sizes = Vec::new();
    while let Some(chunk) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        sizes.push(chunk?.len());
    }
    Ok(sizes)
}
