//! The schemas of a server, so that the browser can read them one at a time.

use sqv_core::{Dialect, Driver, Result, Value};

/// Every schema and the session's current one. Empty for engines that are read in one go.
pub async fn schemas(driver: &dyn Driver) -> Result<(Vec<String>, Option<String>)> {
    let (list, current) = match driver.kind().dialect() {
        Dialect::Postgres => (
            "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname NOT LIKE 'pg\\_%' \
             AND nspname NOT IN ('information_schema', 'crdb_internal') ORDER BY 1",
            "SELECT current_schema()",
        ),
        Dialect::MySql => (
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN \
             ('mysql','sys','performance_schema','information_schema','metrics_schema') ORDER BY 1",
            "SELECT DATABASE()",
        ),
        Dialect::MsSql => (
            "SELECT s.name FROM sys.schemas s WHERE s.name = SCHEMA_NAME() OR EXISTS \
             (SELECT 1 FROM sys.objects o WHERE o.schema_id = s.schema_id AND o.is_ms_shipped = 0) ORDER BY 1",
            "SELECT SCHEMA_NAME()",
        ),
        _ => return Ok((Vec::new(), None)),
    };
    let mut names = Vec::new();
    for row in crate::admin::fetch(driver, list).await?.rows {
        names.extend(row.first().and_then(name));
    }
    let current = crate::admin::fetch(driver, current).await?.rows.first().and_then(|r| r.first().and_then(name));
    Ok((names, current))
}

fn name(value: &Value) -> Option<String> {
    match value {
        Value::Text(s) => Some(s.clone()),
        Value::Bytes(b) => String::from_utf8(b.clone()).ok(),
        _ => None,
    }
}
