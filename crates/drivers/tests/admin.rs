//! Statistics, administration and maintenance on real servers holding the sample schema. Uses the
//! variables of the other server tests; an engine without its variable is skipped. It only ever
//! ends a session it opened itself.

mod common;

use std::str::FromStr;
use std::time::Duration;

use common::{batches, drain};
use dbms_core::*;
use dbms_drivers::admin::maintenance;
use dbms_drivers::{ClickHouseDriver, ClickHouseOptions, Connection, MySqlDriver, PostgresDriver, Secrets, connect};
use sqlx::mysql::MySqlConnectOptions;
use sqlx::postgres::PgConnectOptions;

const WAIT: Duration = Duration::from_secs(60);

/// `own_id` gives a session its own id, where the engine has one to kill.
async fn check(db: &dyn Driver, schema: Option<&str>, table: &str, own_id: Option<&str>) {
    let engine = db.kind();
    let caps = db.capabilities();
    let mut failures = Vec::new();
    for kind in [
        StatKind::Sizes,
        StatKind::RowCounts,
        StatKind::IndexUsage,
        StatKind::TopQueries,
        StatKind::ServerStatus,
        StatKind::Sessions,
        StatKind::Locks,
    ] {
        match db.stats(kind).await {
            Ok(set) => println!("{engine:?} {kind:?}: {} rows", set.rows.len()),
            Err(e @ (DbError::PrerequisiteMissing(_) | DbError::Unsupported(_))) => {
                println!("{engine:?} {kind:?}: {e}")
            }
            Err(e) => failures.push(format!("{kind:?}: {e}")),
        }
    }
    let admin = db.admin().await.unwrap();
    assert!(caps.has_users);
    let users = admin.users().await.unwrap();
    assert!(!users.rows.is_empty());
    let user = match (&users.rows[0][0], users.rows[0].get(1)) {
        (Value::Text(u), Some(Value::Text(h))) if engine.dialect() == Dialect::MySql => format!("{u}@{h}"),
        (Value::Text(u), _) => u.clone(),
        other => panic!("{other:?}"),
    };
    if let Err(e) = admin.privileges(&user).await {
        failures.push(format!("privileges of {user}: {e}"));
    }
    match admin.variables().await {
        Ok(set) => assert!(!set.rows.is_empty()),
        Err(e) => failures.push(format!("variables: {e}")),
    }
    for (label, sql) in maintenance(engine, schema, table) {
        let run = async { drain(db.query(&sql, QueryOpts::default()).await?).await };
        if let Err(e) = run.await {
            failures.push(format!("{label}: {e}"));
        }
    }
    if let Some(sql) = own_id {
        let mut victim = db.session().await.unwrap();
        let id = batches(victim.as_mut(), sql)
            .await
            .into_iter()
            .find_map(|b| match b {
                Batch::Rows(rows) => Some(match &rows[0][0] {
                    Value::Int(n) => n.to_string(),
                    Value::UInt(n) => n.to_string(),
                    Value::Text(s) => s.clone(),
                    other => panic!("{other:?}"),
                }),
                _ => None,
            })
            .unwrap();
        match admin.kill(&id).await {
            Ok(()) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if victim.execute("SELECT 1").await.is_ok() {
                    failures.push(format!("session {id} survived kill"));
                }
            }
            Err(e) => failures.push(format!("kill {id}: {e}")),
        }
    }
    assert!(failures.is_empty(), "{engine:?}: {failures:#?}");
}

#[tokio::test]
async fn postgres_family() {
    let Ok(url) = std::env::var("SQV_PG_URL") else { return };
    let options = PgConnectOptions::from_str(&url).unwrap();
    let db = PostgresDriver::connect(options, "127.0.0.1", WAIT).await.unwrap();
    let id = if db.kind() == Engine::CockroachDb { "SHOW session_id" } else { "SELECT pg_backend_pid()" };
    check(&db, Some("public"), "department", Some(id)).await;
}

#[tokio::test]
async fn mysql_family() {
    let Ok(url) = std::env::var("SQV_MYSQL_URL") else { return };
    let options = MySqlConnectOptions::from_str(&url).unwrap();
    let db = MySqlDriver::connect(options, "127.0.0.1", WAIT, false).await.unwrap();
    check(&db, None, "department", Some("SELECT CONNECTION_ID()")).await;
}

#[tokio::test]
async fn sql_server() {
    let Ok(value) = std::env::var("SQV_MSSQL_TEST") else { return };
    let parts: Vec<&str> = value.splitn(5, ',').collect();
    let [host, port, user, password, database] = parts[..] else { panic!("SQV_MSSQL_TEST needs five parts") };
    let profile = ConnectionProfile {
        id: "test".into(),
        name: "test".into(),
        engine: Engine::SqlServer,
        group: None,
        color: None,
        read_only: false,
        production: false,
        timeout_secs: 60,
        target: Target::Host(HostTarget {
            host: host.into(),
            port: port.parse().unwrap(),
            user: user.into(),
            database: Some(database.into()),
            tls: TlsMode::Require,
            ..Default::default()
        }),
    };
    let secrets = Secrets { password: Some(password.into()), ssh: None };
    let db: Connection = connect(&profile, &secrets, std::path::Path::new("unused")).await.unwrap();
    check(&*db.driver, Some("dbo"), "department", Some("SELECT CAST(@@SPID AS int)")).await;
}

#[tokio::test]
async fn clickhouse() {
    let Ok(target) = std::env::var("SQV_CLICKHOUSE") else { return };
    let p: Vec<&str> = target.split(',').collect();
    let options = ClickHouseOptions {
        host: p[0].into(),
        port: p[1].parse().unwrap(),
        user: p[2].into(),
        password: Some(p[3].into()),
        database: Some(p[4].into()),
        tls: TlsMode::Disable,
        ..Default::default()
    };
    let db = ClickHouseDriver::connect(options, WAIT).await.unwrap();
    check(&db, Some(p[4]), "department", None).await;
}
