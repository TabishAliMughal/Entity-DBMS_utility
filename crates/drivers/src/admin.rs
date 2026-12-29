//! Statistics and administration queries of the server engines. Every one is plain SQL run through
//! the driver, so the results are whatever columns the server's own catalog gives.

use std::future::poll_fn;

use async_trait::async_trait;
use dbms_core::ResultColumn;
use dbms_core::{Admin, DataSet, DbError, Dialect, Driver, Engine, QueryOpts, Result, StatKind};

const MYSQL_SYSTEM: &str = "('mysql','sys','performance_schema','information_schema','metrics_schema')";
const CLICKHOUSE_SYSTEM: &str = "('system','information_schema','INFORMATION_SCHEMA')";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserAction {
    Create,
    Password,
    Read,
    Full,
    Revoke,
    Drop,
}

/// The statements for one change to a user. `user` is `name` or, on MySQL, `name@host`.
pub fn user_sql(engine: Engine, action: UserAction, user: &str, password: &str, schema: &str) -> Vec<String> {
    use UserAction::*;
    let d = engine.dialect();
    let q = |name: &str| d.quote(name);
    match d {
        Dialect::MySql => {
            let (name, host) = user.rsplit_once('@').unwrap_or((user, "%"));
            let who = format!("{}@{}", d.literal(name), d.literal(host));
            let on = format!("{}.*", q(schema));
            match action {
                Create => vec![format!("CREATE USER {who} IDENTIFIED BY {}", d.literal(password))],
                Password => vec![format!("ALTER USER {who} IDENTIFIED BY {}", d.literal(password))],
                Read => vec![format!("GRANT SELECT ON {on} TO {who}")],
                Full => vec![format!("GRANT ALL PRIVILEGES ON {on} TO {who}")],
                Revoke => vec![format!("REVOKE ALL PRIVILEGES ON {on} FROM {who}")],
                Drop => vec![format!("DROP USER {who}")],
            }
        }
        Dialect::Postgres | Dialect::Redshift => {
            let (who, on) = (q(user), q(schema));
            let secret = d.literal(password);
            match action {
                Create if d == Dialect::Redshift => vec![format!("CREATE USER {who} PASSWORD {secret}")],
                Create => vec![format!("CREATE ROLE {who} LOGIN PASSWORD {secret}")],
                Password => vec![format!("ALTER USER {who} PASSWORD {secret}")],
                Read => vec![
                    format!("GRANT USAGE ON SCHEMA {on} TO {who}"),
                    format!("GRANT SELECT ON ALL TABLES IN SCHEMA {on} TO {who}"),
                ],
                Full => vec![
                    format!("GRANT ALL ON SCHEMA {on} TO {who}"),
                    format!("GRANT ALL ON ALL TABLES IN SCHEMA {on} TO {who}"),
                ],
                Revoke => vec![
                    format!("REVOKE ALL ON ALL TABLES IN SCHEMA {on} FROM {who}"),
                    format!("REVOKE ALL ON SCHEMA {on} FROM {who}"),
                ],
                Drop => vec![format!("DROP ROLE {who}")],
            }
        }
        Dialect::MsSql => {
            let (who, on) = (q(user), format!("SCHEMA::{}", q(schema)));
            let secret = d.literal(password);
            match action {
                Create => vec![
                    format!("CREATE LOGIN {who} WITH PASSWORD = {secret}"),
                    format!("CREATE USER {who} FOR LOGIN {who}"),
                ],
                Password => vec![format!("ALTER LOGIN {who} WITH PASSWORD = {secret}")],
                Read => vec![format!("GRANT SELECT ON {on} TO {who}")],
                Full => vec![format!("GRANT CONTROL ON {on} TO {who}")],
                Revoke => vec![format!("REVOKE CONTROL ON {on} FROM {who} CASCADE")],
                Drop => vec![format!("DROP USER {who}"), format!("DROP LOGIN {who}")],
            }
        }
        Dialect::Oracle => {
            // Sign-in reads an unquoted name in upper case, so a name typed in lower case is made upper case.
            let user = if user.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_$#".contains(c)) {
                user.to_ascii_uppercase()
            } else {
                user.to_owned()
            };
            // A password is written as a quoted name, which cannot hold a double quote.
            let secret = format!("\"{}\"", password.replace('"', ""));
            let who = q(&user);
            let each = |verb: &str, way: &str| {
                vec![format!(
                    "BEGIN FOR t IN (SELECT table_name FROM all_tables WHERE owner = {}) LOOP \
                     EXECUTE IMMEDIATE '{verb} ON {}.\"' || t.table_name || '\" {way} {}'; END LOOP; END;",
                    d.literal(schema),
                    q(schema).replace('\'', "''"),
                    who.replace('\'', "''"),
                )]
            };
            match action {
                Create => {
                    vec![format!("CREATE USER {who} IDENTIFIED BY {secret}"), format!("GRANT CREATE SESSION TO {who}")]
                }
                Password => vec![format!("ALTER USER {who} IDENTIFIED BY {secret}")],
                Read => each("GRANT SELECT", "TO"),
                Full => each("GRANT ALL", "TO"),
                Revoke => each("REVOKE ALL", "FROM"),
                Drop => vec![format!("DROP USER {who} CASCADE")],
            }
        }
        Dialect::ClickHouse | Dialect::Snowflake => {
            let (who, on) = (q(user), format!("{}.*", q(schema)));
            let secret = d.literal(password);
            match action {
                Create if d == Dialect::Snowflake => vec![format!("CREATE USER {who} PASSWORD = {secret}")],
                Create => vec![format!("CREATE USER {who} IDENTIFIED BY {secret}")],
                Password if d == Dialect::Snowflake => vec![format!("ALTER USER {who} SET PASSWORD = {secret}")],
                Password => vec![format!("ALTER USER {who} IDENTIFIED BY {secret}")],
                Read => vec![format!("GRANT SELECT ON {on} TO {who}")],
                Full => vec![format!("GRANT ALL ON {on} TO {who}")],
                Revoke => vec![format!("REVOKE ALL ON {on} FROM {who}")],
                Drop => vec![format!("DROP USER {who}")],
            }
        }
        _ => Vec::new(),
    }
}

/// What a privilege is given on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Server,
    Database,
    Schema,
    Table,
}

impl Level {
    pub const ALL: [Self; 4] = [Self::Server, Self::Database, Self::Schema, Self::Table];
}

/// The privileges offered at a level; empty where the engine has no such level.
pub fn privilege_names(engine: Engine, level: Level) -> &'static [&'static str] {
    use Level::*;
    match (engine.dialect(), level) {
        (Dialect::MySql, Server) => &["ALL PRIVILEGES", "SELECT", "PROCESS", "RELOAD", "CREATE USER", "SHOW DATABASES"],
        (Dialect::MySql, Database) => {
            &["ALL PRIVILEGES", "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "INDEX", "EXECUTE"]
        }
        (Dialect::MySql, Table) => {
            &["ALL PRIVILEGES", "SELECT", "INSERT", "UPDATE", "DELETE", "ALTER", "DROP", "INDEX"]
        }
        // Attributes of the role.
        (Dialect::Postgres, Server) => &["CREATEDB", "CREATEROLE", "LOGIN", "REPLICATION", "SUPERUSER"],
        (Dialect::Postgres, Database) => &["CONNECT", "CREATE", "TEMPORARY", "ALL"],
        (Dialect::Postgres, Schema) => &["USAGE", "CREATE", "ALL"],
        (Dialect::Postgres, Table) => &["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "ALL"],
        (Dialect::MsSql, Server) => &["VIEW SERVER STATE", "VIEW ANY DATABASE", "ALTER ANY LOGIN", "CONNECT SQL"],
        (Dialect::MsSql, Database) => &["CONNECT", "SELECT", "INSERT", "UPDATE", "DELETE", "EXECUTE", "CREATE TABLE"],
        (Dialect::MsSql, Schema | Table) => &["SELECT", "INSERT", "UPDATE", "DELETE", "EXECUTE", "ALTER", "CONTROL"],
        _ => &[],
    }
}

/// Grants or revokes one of `privilege_names`. `target` is the database or schema, or for a table
/// `schema.table`. `None` if something is missing or the engine has no such thing.
pub fn grant_sql(
    engine: Engine,
    grant: bool,
    privilege: &str,
    level: Level,
    target: &str,
    user: &str,
) -> Option<String> {
    let d = engine.dialect();
    // Only the listed words are ever written into a statement as they are.
    let privilege = privilege_names(engine, level).iter().find(|p| **p == privilege)?;
    if user.is_empty() || (level != Level::Server && target.is_empty()) {
        return None;
    }
    let table = || target.split_once('.').map(|(s, t)| d.qualify(Some(s), t));
    let (verb, way) = if grant { ("GRANT", "TO") } else { ("REVOKE", "FROM") };
    Some(match (d, level) {
        (Dialect::MySql, _) => {
            let on = match level {
                Level::Server => "*.*".to_owned(),
                Level::Table => table()?,
                _ => format!("{}.*", d.quote(target)),
            };
            format!("{verb} {privilege} ON {on} {way} {}", account(user))
        }
        (Dialect::Postgres, Level::Server) => {
            let not = if grant { "" } else { "NO" };
            format!("ALTER ROLE {} {not}{privilege}", d.quote(user))
        }
        (Dialect::Postgres, _) => {
            let on = match level {
                Level::Database => format!("DATABASE {}", d.quote(target)),
                Level::Schema => format!("SCHEMA {}", d.quote(target)),
                _ => format!("TABLE {}", table()?),
            };
            format!("{verb} {privilege} ON {on} {way} {}", d.quote(user))
        }
        (Dialect::MsSql, Level::Server) => {
            // Server permissions are given from `master`; this runs there without moving the session.
            let inner = format!("{verb} {privilege} {way} {}", d.quote(user));
            format!("EXEC master..sp_executesql {}", d.literal(&inner))
        }
        (Dialect::MsSql, _) => {
            let on = match level {
                // The database the connection is in.
                Level::Database => String::new(),
                Level::Schema => format!(" ON SCHEMA::{}", d.quote(target)),
                _ => format!(" ON OBJECT::{}", table()?),
            };
            format!("{verb} {privilege}{on} {way} {}", d.quote(user))
        }
        _ => return None,
    })
}

/// MySQL's `'name'@'host'`.
fn account(user: &str) -> String {
    let (name, host) = user.rsplit_once('@').unwrap_or((user, "%"));
    format!("{}@{}", Dialect::MySql.literal(name), Dialect::MySql.literal(host))
}

/// Puts `user` into `role` or takes them out. On SQL Server `server` picks a server role.
pub fn member_sql(engine: Engine, add: bool, role: &str, user: &str, server: bool) -> Option<String> {
    let d = engine.dialect();
    if role.is_empty() || user.is_empty() {
        return None;
    }
    let (verb, way) = if add { ("GRANT", "TO") } else { ("REVOKE", "FROM") };
    Some(match d {
        Dialect::MySql => format!("{verb} {} {way} {}", account(role), account(user)),
        Dialect::Postgres => format!("{verb} {} {way} {}", d.quote(role), d.quote(user)),
        Dialect::MsSql => {
            let change = if add { "ADD" } else { "DROP" };
            let kind = if server { "SERVER ROLE" } else { "ROLE" };
            let inner = format!("ALTER {kind} {} {change} MEMBER {}", d.quote(role), d.quote(user));
            if server { format!("EXEC master..sp_executesql {}", d.literal(&inner)) } else { inner }
        }
        _ => return None,
    })
}

/// The statement stopping what a session is running, leaving the session open.
pub fn cancel_sql(engine: Engine, id: &str) -> Option<String> {
    let id = id.parse::<u64>().ok()?;
    match engine.dialect() {
        Dialect::MySql => Some(format!("KILL QUERY {id}")),
        Dialect::Postgres if engine != Engine::CockroachDb => Some(format!("SELECT pg_cancel_backend({id})")),
        _ => None,
    }
}

/// Views a user may lack the privilege or setting for: say what is needed instead of the raw error.
async fn fetch_view(driver: &dyn Driver, sql: &str, hint: &str) -> Result<DataSet> {
    fetch(driver, sql).await.map_err(|error| match error {
        e @ (DbError::Connect(_) | DbError::Timeout(_) | DbError::Auth(_) | DbError::Cancelled) => e,
        e => DbError::PrerequisiteMissing(format!("{hint} ({e})")),
    })
}

/// A statement's whole result.
pub(crate) async fn fetch(driver: &dyn Driver, sql: &str) -> Result<DataSet> {
    let mut result = driver.query(sql, QueryOpts::default()).await?;
    let mut rows = Vec::new();
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        rows.extend(chunk?);
    }
    let mut columns = result.columns;
    // MySQL names no columns for statements such as `SHOW GRANTS`, which would hide the rows.
    if columns.is_empty() {
        let width = rows.first().map_or(0, Vec::len);
        columns = (1..=width).map(|i| ResultColumn { name: format!("result {i}"), data_type: String::new() }).collect();
    }
    Ok(DataSet { columns, rows })
}

/// The statement behind a view, and what to tell the user when the server refuses it.
fn stat_sql(engine: Engine, kind: StatKind) -> Option<(String, &'static str)> {
    use StatKind::*;
    let grant = "the connected user needs the privilege to read this view";
    let (sql, hint): (&str, &str) = match (engine.dialect(), engine) {
        (Dialect::MySql, _) => match kind {
            Sizes => {
                return Some((
                    format!(
                        "SELECT table_schema AS schema_name, table_name AS table_name, data_length AS data_bytes, index_length AS index_bytes, data_length + index_length AS total_bytes FROM information_schema.tables WHERE table_type = 'BASE TABLE' AND table_schema NOT IN {MYSQL_SYSTEM} ORDER BY total_bytes DESC, 1, 2"
                    ),
                    grant,
                ));
            }
            RowCounts => {
                return Some((
                    format!(
                        "SELECT table_schema AS schema_name, table_name AS table_name, table_rows AS estimated_rows FROM information_schema.tables WHERE table_type = 'BASE TABLE' AND table_schema NOT IN {MYSQL_SYSTEM} ORDER BY table_rows DESC, 1, 2"
                    ),
                    grant,
                ));
            }
            IndexUsage => {
                return Some((
                    format!(
                        "SELECT object_schema AS schema_name, object_name AS table_name, index_name AS index_name, count_read AS read_count, count_write AS write_count FROM performance_schema.table_io_waits_summary_by_index_usage WHERE index_name IS NOT NULL AND object_schema NOT IN {MYSQL_SYSTEM} ORDER BY count_read, 1, 2, 3"
                    ),
                    "performance_schema: set performance_schema=ON in the server configuration and restart",
                ));
            }
            TopQueries => (
                "SELECT schema_name AS schema_name, digest_text AS query, count_star AS calls, ROUND(sum_timer_wait / 1000000000, 3) AS total_ms, ROUND(avg_timer_wait / 1000000000, 3) AS mean_ms, sum_rows_examined AS rows_examined FROM performance_schema.events_statements_summary_by_digest WHERE digest_text IS NOT NULL ORDER BY sum_timer_wait DESC LIMIT 50",
                "performance_schema: set performance_schema=ON in the server configuration and restart",
            ),
            ServerStatus => (
                "SHOW GLOBAL STATUS WHERE Variable_name IN ('Uptime','Threads_connected','Threads_running','Max_used_connections','Questions','Com_select','Com_insert','Com_update','Com_delete','Bytes_received','Bytes_sent','Slow_queries','Innodb_buffer_pool_reads','Innodb_buffer_pool_read_requests','Innodb_row_lock_waits')",
                grant,
            ),
            Sessions => (
                "SELECT id AS id, user AS user, host AS host, db AS db, command AS command, time AS seconds, state AS state, LEFT(info, 500) AS query FROM information_schema.processlist ORDER BY time DESC, id",
                grant,
            ),
            Locks if engine == Engine::MariaDb => (
                "SELECT l.lock_trx_id AS transaction_id, l.lock_mode AS mode, l.lock_type AS type, l.lock_table AS table_name, l.lock_index AS index_name FROM information_schema.innodb_locks l",
                grant,
            ),
            Locks if engine == Engine::TiDb => ("SELECT * FROM information_schema.data_lock_waits", grant),
            Locks => (
                "SELECT engine_transaction_id AS transaction_id, object_schema AS schema_name, object_name AS table_name, index_name AS index_name, lock_type AS type, lock_mode AS mode, lock_status AS status FROM performance_schema.data_locks",
                "performance_schema.data_locks (MySQL 8.0)",
            ),
        },
        (Dialect::Postgres, Engine::CockroachDb) => match kind {
            Sizes => return None,
            RowCounts => (
                "SELECT schema_name, table_name, estimated_row_count AS estimated_rows FROM [SHOW TABLES] WHERE type = 'table' ORDER BY 3 DESC, 1, 2",
                grant,
            ),
            IndexUsage => (
                "SELECT t.descriptor_name AS table_name, t.index_name, s.total_reads AS scans, s.last_read FROM crdb_internal.index_usage_statistics s JOIN crdb_internal.table_indexes t ON t.descriptor_id = s.table_id AND t.index_id = s.index_id ORDER BY s.total_reads, 1, 2",
                "access to crdb_internal, which recent CockroachDB versions restrict",
            ),
            TopQueries => (
                "SELECT key AS query, count AS calls, round((count * service_lat_avg * 1000)::numeric, 3) AS total_ms, round((service_lat_avg * 1000)::numeric, 3) AS mean_ms FROM crdb_internal.node_statement_statistics ORDER BY 3 DESC LIMIT 50",
                "access to crdb_internal statement statistics, which recent CockroachDB versions restrict",
            ),
            ServerStatus => (
                "SELECT 'sessions' AS name, count(*)::text AS value FROM crdb_internal.cluster_sessions UNION ALL SELECT 'active queries', count(*)::text FROM crdb_internal.cluster_queries UNION ALL SELECT 'open transactions', count(*)::text FROM crdb_internal.cluster_transactions",
                grant,
            ),
            Sessions => (
                "SELECT session_id AS id, user_name AS user, client_address AS client, application_name AS application, active_queries AS query, session_start FROM crdb_internal.cluster_sessions ORDER BY session_start",
                grant,
            ),
            Locks => (
                "SELECT database_name, schema_name, table_name, lock_key_pretty AS key, lock_strength AS mode, granted, contended FROM crdb_internal.cluster_locks",
                "access to crdb_internal.cluster_locks",
            ),
        },
        (Dialect::Postgres, _) => match kind {
            Sizes => (
                "SELECT schemaname AS schema_name, relname AS table_name, pg_table_size(relid) AS data_bytes, pg_indexes_size(relid) AS index_bytes, pg_total_relation_size(relid) AS total_bytes FROM pg_stat_user_tables ORDER BY 5 DESC, 1, 2",
                grant,
            ),
            RowCounts => (
                "SELECT schemaname AS schema_name, relname AS table_name, n_live_tup AS estimated_rows FROM pg_stat_user_tables ORDER BY 3 DESC, 1, 2",
                grant,
            ),
            IndexUsage => (
                "SELECT s.schemaname AS schema_name, s.relname AS table_name, s.indexrelname AS index_name, s.idx_scan AS scans, s.idx_tup_read AS tuples_read, pg_relation_size(s.indexrelid) AS bytes, i.indisunique AS is_unique FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid ORDER BY s.idx_scan, 6 DESC, 1, 2, 3",
                grant,
            ),
            TopQueries => (
                "SELECT query, calls, round(total_exec_time::numeric, 3) AS total_ms, round(mean_exec_time::numeric, 3) AS mean_ms, rows FROM pg_stat_statements ORDER BY total_exec_time DESC LIMIT 50",
                "pg_stat_statements: add it to shared_preload_libraries, restart the server, then CREATE EXTENSION pg_stat_statements in this database",
            ),
            ServerStatus => (
                "SELECT 'connections' AS name, count(*)::text AS value FROM pg_stat_activity UNION ALL SELECT 'active connections', count(*)::text FROM pg_stat_activity WHERE state = 'active' UNION ALL SELECT 'waiting locks', count(*)::text FROM pg_locks WHERE NOT granted UNION ALL SELECT 'commits', sum(xact_commit)::text FROM pg_stat_database UNION ALL SELECT 'rollbacks', sum(xact_rollback)::text FROM pg_stat_database UNION ALL SELECT 'cache hit ratio %', round(100.0 * sum(blks_hit) / nullif(sum(blks_hit) + sum(blks_read), 0), 2)::text FROM pg_stat_database UNION ALL SELECT 'uptime seconds', floor(extract(epoch FROM now() - pg_postmaster_start_time()))::text",
                grant,
            ),
            Sessions => (
                "SELECT pid AS id, usename AS user, datname AS db, client_addr::text AS client, state, floor(extract(epoch FROM now() - query_start))::bigint AS seconds, wait_event, left(query, 500) AS query FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND usename IS NOT NULL ORDER BY query_start",
                grant,
            ),
            Locks => (
                "SELECT pid, locktype AS type, relation::regclass::text AS relation, mode, granted FROM pg_locks WHERE pid <> pg_backend_pid() ORDER BY granted, pid",
                grant,
            ),
        },
        (Dialect::Redshift, _) => match kind {
            Sizes => (
                "SELECT \"schema\" AS schema_name, \"table\" AS table_name, size * 1048576 AS total_bytes FROM svv_table_info ORDER BY size DESC",
                grant,
            ),
            RowCounts => (
                "SELECT \"schema\" AS schema_name, \"table\" AS table_name, tbl_rows AS estimated_rows FROM svv_table_info ORDER BY tbl_rows DESC",
                grant,
            ),
            IndexUsage => return None,
            TopQueries => (
                "SELECT querytxt AS query, datediff(ms, starttime, endtime) AS total_ms FROM stl_query ORDER BY 2 DESC LIMIT 50",
                grant,
            ),
            ServerStatus => ("SELECT 'sessions' AS name, count(*)::text AS value FROM stv_sessions", grant),
            Sessions => ("SELECT process AS id, user_name AS user, db_name AS db, starttime FROM stv_sessions", grant),
            Locks => ("SELECT * FROM stv_locks", grant),
        },
        (Dialect::MsSql, _) => {
            let state = "the VIEW SERVER STATE permission";
            match kind {
                Sizes => (
                    "SELECT s.name AS schema_name, t.name AS table_name, SUM(CASE WHEN p.index_id IN (0,1) THEN p.used_page_count ELSE 0 END) * 8192 AS data_bytes, SUM(CASE WHEN p.index_id > 1 THEN p.used_page_count ELSE 0 END) * 8192 AS index_bytes, SUM(p.reserved_page_count) * 8192 AS total_bytes FROM sys.dm_db_partition_stats p JOIN sys.tables t ON t.object_id = p.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id GROUP BY s.name, t.name ORDER BY total_bytes DESC, 1, 2",
                    state,
                ),
                RowCounts => (
                    "SELECT s.name AS schema_name, t.name AS table_name, SUM(p.rows) AS estimated_rows FROM sys.partitions p JOIN sys.tables t ON t.object_id = p.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE p.index_id IN (0,1) GROUP BY s.name, t.name ORDER BY 3 DESC, 1, 2",
                    grant,
                ),
                IndexUsage => (
                    "SELECT s.name AS schema_name, t.name AS table_name, i.name AS index_name, ISNULL(u.user_seeks, 0) AS seeks, ISNULL(u.user_scans, 0) AS scans, ISNULL(u.user_lookups, 0) AS lookups, ISNULL(u.user_updates, 0) AS updates, i.is_unique FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id LEFT JOIN sys.dm_db_index_usage_stats u ON u.object_id = i.object_id AND u.index_id = i.index_id AND u.database_id = DB_ID() WHERE i.name IS NOT NULL ORDER BY seeks + scans + lookups, 1, 2, 3",
                    state,
                ),
                TopQueries => (
                    "SELECT TOP 50 SUBSTRING(t.text, 1, 500) AS query, q.execution_count AS calls, q.total_elapsed_time / 1000 AS total_ms, q.total_elapsed_time / 1000 / q.execution_count AS mean_ms, q.total_logical_reads AS logical_reads FROM sys.dm_exec_query_stats q CROSS APPLY sys.dm_exec_sql_text(q.sql_handle) t ORDER BY q.total_elapsed_time DESC",
                    state,
                ),
                ServerStatus => (
                    "SELECT RTRIM(counter_name) AS name, cntr_value AS value FROM sys.dm_os_performance_counters WHERE RTRIM(counter_name) IN ('User Connections','Batch Requests/sec','Transactions/sec','Page life expectancy','Buffer cache hit ratio','Buffer cache hit ratio base','Lock Waits/sec') AND RTRIM(instance_name) IN ('','_Total') ORDER BY 1",
                    state,
                ),
                Sessions => (
                    "SELECT s.session_id AS id, s.login_name AS [user], DB_NAME(s.database_id) AS db, s.host_name AS client, s.status, r.wait_type, SUBSTRING(t.text, 1, 500) AS query FROM sys.dm_exec_sessions s LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) t WHERE s.is_user_process = 1 ORDER BY s.session_id",
                    state,
                ),
                Locks => (
                    "SELECT request_session_id AS id, resource_type AS type, DB_NAME(resource_database_id) AS db, resource_description AS resource, request_mode AS mode, request_status AS status FROM sys.dm_tran_locks WHERE request_session_id <> @@SPID ORDER BY request_session_id",
                    state,
                ),
            }
        }
        (Dialect::Oracle, _) => {
            let role = "SELECT on the V$ and DBA views (GRANT SELECT_CATALOG_ROLE TO the user)";
            match kind {
                Sizes => (
                    "SELECT segment_name, segment_type, bytes AS total_bytes FROM user_segments ORDER BY bytes DESC, segment_name",
                    grant,
                ),
                RowCounts => (
                    "SELECT owner AS schema_name, table_name, num_rows AS estimated_rows FROM all_tables WHERE owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') ORDER BY num_rows DESC NULLS LAST, table_name",
                    grant,
                ),
                IndexUsage => (
                    "SELECT owner AS schema_name, name AS index_name, total_access_count AS scans, last_used FROM dba_index_usage ORDER BY total_access_count, owner, name",
                    role,
                ),
                TopQueries => (
                    "SELECT SUBSTR(sql_text, 1, 500) AS query, executions AS calls, ROUND(elapsed_time / 1000, 3) AS total_ms, ROUND(elapsed_time / 1000 / GREATEST(executions, 1), 3) AS mean_ms FROM v$sqlstats ORDER BY elapsed_time DESC FETCH FIRST 50 ROWS ONLY",
                    role,
                ),
                ServerStatus => (
                    "SELECT name, value FROM v$sysstat WHERE name IN ('logons current', 'user commits', 'user rollbacks', 'execute count', 'physical reads', 'session logical reads', 'bytes sent via SQL*Net to client') ORDER BY name",
                    role,
                ),
                Sessions => (
                    "SELECT sid || ',' || serial# AS id, username AS \"user\", machine AS client, status, event AS wait_event, sql_id FROM v$session WHERE type = 'USER' ORDER BY sid",
                    role,
                ),
                Locks => (
                    "SELECT s.sid || ',' || s.serial# AS id, l.type, l.lmode AS held, l.request AS requested, l.block AS blocking FROM v$lock l JOIN v$session s ON s.sid = l.sid WHERE s.type = 'USER' ORDER BY s.sid",
                    role,
                ),
            }
        }
        (Dialect::ClickHouse, _) => match kind {
            Sizes => {
                return Some((
                    format!(
                        "SELECT database AS schema_name, table AS table_name, sum(data_compressed_bytes) AS data_bytes, sum(primary_key_bytes_in_memory) AS index_bytes, sum(bytes_on_disk) AS total_bytes FROM system.parts WHERE active AND database NOT IN {CLICKHOUSE_SYSTEM} GROUP BY database, table ORDER BY total_bytes DESC, 1, 2"
                    ),
                    grant,
                ));
            }
            RowCounts => {
                return Some((
                    format!(
                        "SELECT database AS schema_name, name AS table_name, total_rows AS estimated_rows FROM system.tables WHERE database NOT IN {CLICKHOUSE_SYSTEM} AND total_rows IS NOT NULL ORDER BY total_rows DESC, 1, 2"
                    ),
                    grant,
                ));
            }
            IndexUsage | Locks => return None,
            TopQueries => (
                "SELECT any(query) AS query, count() AS calls, sum(query_duration_ms) AS total_ms, avg(query_duration_ms) AS mean_ms, sum(read_rows) AS rows_read FROM system.query_log WHERE type = 'QueryFinish' GROUP BY normalized_query_hash ORDER BY total_ms DESC LIMIT 50",
                "system.query_log: enable query logging (log_queries) on the server",
            ),
            ServerStatus => (
                "SELECT metric AS name, value FROM system.metrics WHERE metric IN ('Query','Merge','TCPConnection','HTTPConnection','MemoryTracking','BackgroundMergesAndMutationsPoolTask') ORDER BY metric",
                grant,
            ),
            Sessions => (
                "SELECT query_id AS id, user, elapsed AS seconds, read_rows, memory_usage, substring(query, 1, 500) AS query FROM system.processes ORDER BY elapsed DESC",
                grant,
            ),
        },
        (Dialect::Snowflake, _) => match kind {
            Sizes => (
                "SELECT table_schema, table_name, bytes AS total_bytes FROM information_schema.tables WHERE table_type = 'BASE TABLE' ORDER BY bytes DESC",
                grant,
            ),
            RowCounts => (
                "SELECT table_schema, table_name, row_count AS estimated_rows FROM information_schema.tables WHERE table_type = 'BASE TABLE' ORDER BY row_count DESC",
                grant,
            ),
            TopQueries => (
                "SELECT query_text AS query, total_elapsed_time AS total_ms, rows_produced FROM TABLE(information_schema.query_history()) ORDER BY total_elapsed_time DESC LIMIT 50",
                grant,
            ),
            Sessions => ("SHOW SESSIONS", grant),
            Locks => ("SHOW LOCKS", grant),
            IndexUsage | ServerStatus => return None,
        },
        _ => return None,
    };
    Some((sql.to_owned(), hint))
}

pub async fn stats(driver: &dyn Driver, kind: StatKind) -> Result<DataSet> {
    let engine = driver.kind();
    let Some((sql, hint)) = stat_sql(engine, kind) else {
        return Err(DbError::Unsupported(format!("{kind:?} statistics in {}", engine.name())));
    };
    // With performance_schema off the views exist and are empty, which would read as "nothing used".
    if engine.dialect() == Dialect::MySql
        && engine != Engine::TiDb
        && matches!(kind, StatKind::IndexUsage | StatKind::TopQueries)
    {
        let on = fetch(driver, "SELECT @@performance_schema").await?;
        if on.rows.first().and_then(|r| r.first()).is_some_and(|v| matches!(v, dbms_core::Value::Int(0))) {
            return Err(DbError::PrerequisiteMissing(hint.into()));
        }
    }
    fetch_view(driver, &sql, hint).await
}

fn users_sql(engine: Engine) -> Option<&'static str> {
    Some(match engine.dialect() {
        Dialect::MySql if engine == Engine::MariaDb => {
            "SELECT CONVERT(user USING utf8mb4) AS user, CONVERT(host USING utf8mb4) AS host, is_role FROM mysql.user ORDER BY 1, 2"
        }
        Dialect::MySql => {
            "SELECT CONVERT(user USING utf8mb4) AS user, CONVERT(host USING utf8mb4) AS host, account_locked, password_expired FROM mysql.user ORDER BY 1, 2"
        }
        Dialect::Postgres => {
            "SELECT rolname AS user, rolcanlogin AS can_login, rolsuper AS superuser, rolcreatedb AS create_db, rolcreaterole AS create_role FROM pg_roles WHERE rolname NOT LIKE 'pg\\_%' ORDER BY rolname"
        }
        Dialect::Redshift => {
            "SELECT usename AS user, usesuper AS superuser, usecreatedb AS create_db FROM pg_user ORDER BY usename"
        }
        Dialect::MsSql => {
            "SELECT name AS [user], type_desc AS type, is_disabled, default_database_name FROM sys.server_principals WHERE type IN ('S','U','G','R') AND name NOT LIKE '##%' ORDER BY type_desc, name"
        }
        Dialect::Oracle => "SELECT username AS \"user\", created, common FROM all_users ORDER BY username",
        Dialect::ClickHouse => "SELECT name AS user, storage FROM system.users ORDER BY name",
        Dialect::Snowflake => "SHOW USERS",
        _ => return None,
    })
}

/// What `user` has been granted. For MySQL the name is `user@host`.
fn privileges_sql(engine: Engine, user: &str) -> Option<String> {
    let d = engine.dialect();
    let name = d.literal(user);
    Some(match d {
        Dialect::MySql => {
            let (user, host) = user.rsplit_once('@').unwrap_or((user, "%"));
            format!("SHOW GRANTS FOR {}@{}", d.literal(user), d.literal(host))
        }
        Dialect::Postgres => format!(
            "SELECT 'member of ' || g.rolname AS privilege, '' AS object FROM pg_auth_members m JOIN pg_roles g ON g.oid = m.roleid JOIN pg_roles r ON r.oid = m.member WHERE r.rolname = {name} \
             UNION ALL SELECT concat_ws(' ', CASE WHEN rolsuper THEN 'SUPERUSER' END, CASE WHEN rolcreatedb THEN 'CREATEDB' END, CASE WHEN rolcreaterole THEN 'CREATEROLE' END, CASE WHEN rolcanlogin THEN 'LOGIN' END, CASE WHEN rolreplication THEN 'REPLICATION' END), 'server' FROM pg_roles WHERE rolname = {name} \
             UNION ALL SELECT a.privilege_type, 'database ' || d.datname FROM pg_database d, aclexplode(d.datacl) a JOIN pg_roles r ON r.oid = a.grantee WHERE r.rolname = {name} \
             UNION ALL SELECT a.privilege_type, 'schema ' || n.nspname FROM pg_namespace n, aclexplode(n.nspacl) a JOIN pg_roles r ON r.oid = a.grantee WHERE r.rolname = {name} \
             UNION ALL SELECT privilege_type::text, (table_schema || '.' || table_name)::text FROM information_schema.role_table_grants WHERE grantee = {name} ORDER BY 2, 1"
        ),
        Dialect::Redshift => format!(
            "SELECT privilege_type, namespace_name, relation_name FROM svv_relation_privileges WHERE identity_name = {name}"
        ),
        Dialect::MsSql => format!(
            "SELECT p.permission_name COLLATE DATABASE_DEFAULT AS privilege, p.state_desc COLLATE DATABASE_DEFAULT AS state, p.class_desc COLLATE DATABASE_DEFAULT AS class, CASE p.class WHEN 3 THEN SCHEMA_NAME(p.major_id) ELSE OBJECT_NAME(p.major_id) END COLLATE DATABASE_DEFAULT AS object FROM sys.database_permissions p JOIN sys.database_principals u ON u.principal_id = p.grantee_principal_id WHERE u.name = {name} \
             UNION ALL SELECT p.permission_name COLLATE DATABASE_DEFAULT, p.state_desc COLLATE DATABASE_DEFAULT, 'SERVER', NULL FROM sys.server_permissions p JOIN sys.server_principals u ON u.principal_id = p.grantee_principal_id WHERE u.name = {name} \
             UNION ALL SELECT 'member of ' + r.name COLLATE DATABASE_DEFAULT, 'GRANT', 'SERVER_ROLE', NULL FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id = m.role_principal_id JOIN sys.server_principals u ON u.principal_id = m.member_principal_id WHERE u.name = {name} \
             UNION ALL SELECT 'member of ' + r.name COLLATE DATABASE_DEFAULT, 'GRANT', 'DATABASE_ROLE', NULL FROM sys.database_role_members m JOIN sys.database_principals r ON r.principal_id = m.role_principal_id JOIN sys.database_principals u ON u.principal_id = m.member_principal_id WHERE u.name = {name}"
        ),
        Dialect::Oracle => format!(
            "SELECT granted_role AS privilege, NULL AS object FROM user_role_privs WHERE username = {name} UNION ALL SELECT privilege, NULL FROM user_sys_privs WHERE username = {name} UNION ALL SELECT privilege, table_schema || '.' || table_name FROM all_tab_privs WHERE grantee = {name}"
        ),
        Dialect::ClickHouse => format!("SHOW GRANTS FOR {}", d.quote(user)),
        Dialect::Snowflake => format!("SHOW GRANTS TO USER {}", d.quote(user)),
        _ => return None,
    })
}

fn variables_sql(engine: Engine) -> Option<&'static str> {
    Some(match engine.dialect() {
        Dialect::MySql => "SHOW GLOBAL VARIABLES",
        Dialect::Postgres | Dialect::Redshift => "SELECT name, setting, unit, context FROM pg_settings ORDER BY name",
        Dialect::MsSql => {
            "SELECT name, value_in_use AS value, is_dynamic, description FROM sys.configurations ORDER BY name"
        }
        Dialect::Oracle => "SELECT name, value, issys_modifiable FROM v$parameter ORDER BY name",
        Dialect::ClickHouse => "SELECT name, value, changed, readonly FROM system.settings ORDER BY name",
        Dialect::Snowflake => "SHOW PARAMETERS",
        _ => return None,
    })
}

/// The statement ending a session listed by `StatKind::Sessions`. The id is checked, never spliced raw.
fn kill_sql(engine: Engine, id: &str) -> Result<String> {
    let number = |s: &str| s.parse::<u64>().map_err(|_| DbError::Other(format!("`{id}` is not a session id")));
    Ok(match (engine.dialect(), engine) {
        (Dialect::MySql, Engine::TiDb) => format!("KILL TIDB {}", number(id)?),
        (Dialect::MySql, _) => format!("KILL {}", number(id)?),
        (_, Engine::CockroachDb) => {
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(DbError::Other(format!("`{id}` is not a session id")));
            }
            format!("CANCEL SESSION '{id}'")
        }
        (Dialect::Postgres | Dialect::Redshift, _) => format!("SELECT pg_terminate_backend({})", number(id)?),
        (Dialect::MsSql, _) => format!("KILL {}", number(id)?),
        (Dialect::Oracle, _) => {
            let (sid, serial) =
                id.split_once(',').ok_or_else(|| DbError::Other(format!("`{id}` is not sid,serial#")))?;
            format!("ALTER SYSTEM KILL SESSION '{},{}' IMMEDIATE", number(sid)?, number(serial)?)
        }
        (Dialect::ClickHouse, _) => format!("KILL QUERY WHERE query_id = {} SYNC", Dialect::ClickHouse.literal(id)),
        (Dialect::Snowflake, _) => format!("SELECT SYSTEM$ABORT_SESSION({})", number(id)?),
        _ => return Err(DbError::Unsupported(format!("ending sessions in {}", engine.name()))),
    })
}

/// Table maintenance statements the engine offers, with their menu labels.
pub fn maintenance(engine: Engine, schema: Option<&str>, table: &str) -> Vec<(&'static str, String)> {
    let d = engine.dialect();
    let t = d.qualify(schema, table);
    match d {
        Dialect::MySql if engine == Engine::TiDb => vec![("Analyze", format!("ANALYZE TABLE {t}"))],
        Dialect::MySql => ["Analyze", "Optimize", "Check", "Repair"]
            .into_iter()
            .map(|verb| (verb, format!("{} TABLE {t}", verb.to_uppercase())))
            .collect(),
        Dialect::Postgres if engine == Engine::CockroachDb => vec![("Analyze", format!("ANALYZE {t}"))],
        // YugabyteDB has no REINDEX.
        Dialect::Postgres if engine == Engine::YugabyteDb => {
            vec![("Vacuum", format!("VACUUM {t}")), ("Analyze", format!("ANALYZE {t}"))]
        }
        Dialect::Postgres => vec![
            ("Vacuum", format!("VACUUM {t}")),
            ("Analyze", format!("ANALYZE {t}")),
            ("Reindex", format!("REINDEX TABLE {t}")),
        ],
        Dialect::Redshift => vec![("Vacuum", format!("VACUUM {t}")), ("Analyze", format!("ANALYZE {t}"))],
        Dialect::MsSql => vec![
            ("Update statistics", format!("UPDATE STATISTICS {t}")),
            ("Rebuild indexes", format!("ALTER INDEX ALL ON {t} REBUILD")),
        ],
        Dialect::Oracle => vec![(
            "Gather statistics",
            format!(
                "BEGIN DBMS_STATS.GATHER_TABLE_STATS({}, {}); END;",
                schema.map_or("USER".into(), |s| d.literal(s)),
                d.literal(table)
            ),
        )],
        Dialect::ClickHouse => vec![("Optimize", format!("OPTIMIZE TABLE {t} FINAL"))],
        Dialect::Sqlite => vec![("Analyze", format!("ANALYZE {t}")), ("Reindex", format!("REINDEX {t}"))],
        Dialect::DuckDb => vec![("Analyze", "ANALYZE".into())],
        Dialect::Snowflake | Dialect::Ansi => Vec::new(),
    }
}

/// Administration of an engine with users, over its own driver.
pub struct SqlAdmin<'a>(pub &'a dyn Driver);

#[async_trait]
impl Admin for SqlAdmin<'_> {
    async fn users(&self) -> Result<DataSet> {
        let sql = users_sql(self.0.kind()).ok_or_else(|| self.unsupported("user administration"))?;
        fetch_view(self.0, sql, "the privilege to list users").await
    }

    async fn privileges(&self, user: &str) -> Result<DataSet> {
        let sql = privileges_sql(self.0.kind(), user).ok_or_else(|| self.unsupported("privileges"))?;
        fetch_view(self.0, &sql, "the privilege to read grants").await
    }

    async fn variables(&self) -> Result<DataSet> {
        let sql = variables_sql(self.0.kind()).ok_or_else(|| self.unsupported("server variables"))?;
        fetch_view(self.0, sql, "the privilege to read server variables").await
    }

    async fn processes(&self) -> Result<DataSet> {
        stats(self.0, StatKind::Sessions).await
    }

    async fn kill(&self, process_id: &str) -> Result<()> {
        let sql = kill_sql(self.0.kind(), process_id)?;
        fetch(self.0, &sql).await.map(drop)
    }
}

impl SqlAdmin<'_> {
    fn unsupported(&self, what: &str) -> DbError {
        DbError::Unsupported(format!("{what} in {}", self.0.kind().name()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_cannot_carry_sql() {
        for engine in Engine::ALL {
            if engine.capabilities().has_users && engine != Engine::ClickHouse {
                assert!(kill_sql(engine, "1; DROP TABLE t").is_err(), "{engine:?}");
                assert!(kill_sql(engine, "1'--").is_err(), "{engine:?}");
            }
        }
        assert_eq!(kill_sql(Engine::Oracle, "12,345").unwrap(), "ALTER SYSTEM KILL SESSION '12,345' IMMEDIATE");
        assert_eq!(kill_sql(Engine::ClickHouse, "a'b").unwrap(), "KILL QUERY WHERE query_id = 'a''b' SYNC");
    }

    #[test]
    fn every_engine_with_users_has_the_administration_queries() {
        for engine in Engine::ALL {
            let has = engine.capabilities().has_users;
            assert_eq!(users_sql(engine).is_some(), has, "{engine:?}");
            assert_eq!(variables_sql(engine).is_some(), has, "{engine:?}");
            assert_eq!(privileges_sql(engine, "u").is_some(), has, "{engine:?}");
            assert_eq!(stat_sql(engine, StatKind::Sessions).is_some(), has, "{engine:?}");
        }
    }

    #[test]
    fn grants_quote_names_and_take_only_listed_privileges() {
        use Level::*;
        let pg = |p, l, t| grant_sql(Engine::PostgreSql, true, p, l, t, "a\"b");
        assert_eq!(pg("SELECT", Table, "s.t\"x").unwrap(), "GRANT SELECT ON TABLE \"s\".\"t\"\"x\" TO \"a\"\"b\"");
        assert_eq!(pg("CREATEDB", Server, "").unwrap(), "ALTER ROLE \"a\"\"b\" CREATEDB");
        assert_eq!(pg("SELECT; DROP TABLE t", Table, "s.t"), None);
        assert_eq!(pg("SELECT", Table, "no_schema"), None);
        assert_eq!(
            grant_sql(Engine::MySql, false, "SELECT", Database, "d`b", "o'x@localhost").unwrap(),
            "REVOKE SELECT ON `d``b`.* FROM 'o''x'@'localhost'"
        );
        assert_eq!(
            grant_sql(Engine::SqlServer, true, "VIEW SERVER STATE", Server, "", "u'").unwrap(),
            "EXEC master..sp_executesql N'GRANT VIEW SERVER STATE TO [u'']'"
        );
        assert_eq!(
            member_sql(Engine::SqlServer, true, "db_owner", "u]", false).unwrap(),
            "ALTER ROLE [db_owner] ADD MEMBER [u]]]"
        );
        assert_eq!(member_sql(Engine::Sqlite, true, "r", "u", false), None);
        assert_eq!(cancel_sql(Engine::MySql, "7").unwrap(), "KILL QUERY 7");
        assert_eq!(cancel_sql(Engine::PostgreSql, "7; --"), None);
    }
}
