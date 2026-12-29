//! Runs against a server holding the sample schema; set `SQV_PG_URL` (see docs/LOCAL_SETUP.md).

mod common;

use std::str::FromStr;
use std::time::{Duration, Instant};

use common::{all, batches, count, drain, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers::PostgresDriver;
use sqlx::postgres::PgConnectOptions;

async fn open() -> Option<PostgresDriver> {
    let Ok(url) = std::env::var("SQV_PG_URL") else {
        return None;
    };
    let options = PgConnectOptions::from_str(&url).unwrap();
    Some(PostgresDriver::connect(options, "127.0.0.1", Duration::from_secs(60)).await.unwrap())
}

/// Reads only, so any server will do.
#[tokio::test]
async fn the_server_lists_its_databases() {
    let Some(db) = open().await else { return };
    let (names, current) = dbms_drivers::schemas::databases(&db).await.unwrap();
    assert!(names.contains(&(current, true)));
}

#[tokio::test]
async fn server() {
    let Some(db) = open().await else { return };
    let info = db.ping().await.unwrap();
    println!("{:?} {}", info.flavour, info.version);

    let sample = Sample { three_rows: "SELECT id FROM department ORDER BY id LIMIT 3", table: "employee" };
    let failures = run(&db, &sample).await;
    assert!(failures.is_empty(), "{failures:?}");

    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert_eq!(employee.columns.len(), 7);
    assert_eq!(employee.foreign_keys.len(), 2);
    let manager = employee.foreign_keys.iter().find(|f| f.name == "fk_employee_manager").unwrap();
    assert_eq!((manager.columns[0].as_str(), manager.on_delete), ("manager_id", FkAction::SetNull));
    assert!(employee.indexes.iter().any(|i| i.name == "ix_employee_name" && i.columns[1].descending));
    assert!(employee.indexes.iter().any(|i| i.unique && i.columns[0].name == "email"));
    assert!(!employee.checks.is_empty());
    assert_eq!(table(&catalog, "assignment").primary_key, ["employee_id", "project_id"]);
    assert_eq!(table(&catalog, "assignment_note").foreign_keys[0].ref_columns, ["employee_id", "project_id"]);
    let schema = catalog.schemas.iter().find(|s| !s.tables.is_empty()).unwrap();
    assert!(schema.views.iter().any(|v| v.name == "employee_department" && v.columns.len() == 3));
    assert!(schema.routines.iter().any(|r| r.name == "annual_salary" && r.function), "{:?}", schema.routines);

    for (kind, name, expect) in [
        (ObjectKind::Table, "employee", "CREATE TABLE"),
        (ObjectKind::View, "employee_department", "CREATE VIEW"),
        (ObjectKind::Routine, "annual_salary", "annual_salary"),
    ] {
        let ddl = db.ddl(&ObjectRef { schema: None, name: name.into(), kind }).await.unwrap();
        assert!(ddl.contains(expect), "{name}: {ddl}");
    }

    assert_eq!(count(&db, "SELECT count(*) FROM event_log").await, 100_000);
    let rows = all(&db, "SELECT * FROM event_log").await;
    assert_eq!(rows.len(), 100_000);
    let row =
        all(&db, "SELECT true, 1.50::numeric, '\\x00ff'::bytea, '{\"a\":1}'::jsonb, now(), NULL::int, 2.5::float8")
            .await;
    assert_eq!(row[0][0], Value::Bool(true));
    assert_eq!(row[0][1], Value::Decimal("1.50".into()));
    assert_eq!(row[0][2], Value::Bytes(vec![0, 255]));
    assert!(matches!(row[0][3], Value::Json(_)) && matches!(row[0][4], Value::Temporal(_)), "{row:?}");
    assert_eq!(&row[0][5..], [Value::Null, Value::Float(2.5)]);
    let empty = db.query("SELECT id, name FROM employee WHERE false", QueryOpts::default()).await.unwrap();
    assert_eq!(empty.columns.len(), 2);
    drop(empty);
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));

    // Abandoned results do not use up the pool.
    for _ in 0..12 {
        let mut big =
            db.query("SELECT * FROM event_log", QueryOpts { chunk_rows: 10, ..Default::default() }).await.unwrap();
        std::future::poll_fn(|cx| big.rows.as_mut().poll_next(cx)).await.unwrap().unwrap();
    }

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let slow = db
        .query(
            "SELECT count(*) FROM generate_series(1, 3000) a, generate_series(1, 3000) b, generate_series(1, 100) c",
            opts,
        )
        .await
        .unwrap();
    let started = Instant::now();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let (outcome, ()) = tokio::join!(drain(slow), cancel);
    assert!(matches!(outcome, Err(DbError::Cancelled)), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());

    // A failed change leaves nothing behind.
    db.execute("DROP TABLE IF EXISTS sqv_apply").await.unwrap();
    let statements = vec!["CREATE TABLE sqv_apply (a INT)".to_owned(), "CREATE TABLE sqv_apply (a INT)".to_owned()];
    assert!(db.apply(&statements).await.is_err());
    let left_behind = db.execute("SELECT * FROM sqv_apply").await.is_ok();
    assert_eq!(left_behind, !db.capabilities().transactional_ddl);
    common::bound_edits(&db).await;
    common::grid_save(&db).await;
    common::tree_actions(&db, None).await;
    common::designer(&db, Some("public")).await;
    common::user_sign_in(&db, "public", "public.department", async |user, password| {
        let url = std::env::var("SQV_PG_URL").unwrap();
        let options = PgConnectOptions::from_str(&url).unwrap().username(user).password(password);
        let driver = PostgresDriver::connect(options, "127.0.0.1", Duration::from_secs(30)).await?;
        Ok(Box::new(driver) as Box<dyn Driver>)
    })
    .await;
}

#[tokio::test]
async fn a_session_keeps_its_transaction_and_can_be_cancelled() {
    let Ok(url) = std::env::var("SQV_PG_URL") else { return };
    let options = PgConnectOptions::from_str(&url).unwrap();
    let db = PostgresDriver::connect(options, "127.0.0.1", Duration::from_secs(60)).await.unwrap();
    let mut session = db.session().await.unwrap();
    // A temporary table is only visible to the connection that made it.
    // CockroachDB keeps temporary tables behind an experimental setting.
    if db.kind() == Engine::CockroachDb {
        session.execute("SET experimental_enable_temp_tables = 'on'").await.unwrap();
    }
    session.execute("CREATE TEMPORARY TABLE sqv_session (n int)").await.unwrap();
    session.execute("BEGIN").await.unwrap();
    let insert = "INSERT INTO sqv_session VALUES (1), (2), (3)";
    assert!(matches!(batches(&mut *session, insert).await[..], [Batch::Affected(3)]));
    let got = batches(&mut *session, "SELECT n FROM sqv_session").await;
    assert!(matches!(&got[..], [Batch::Columns(_), Batch::Rows(a), Batch::Rows(b)] if a.len() == 2 && b.len() == 1));
    let empty = batches(&mut *session, "SELECT n FROM sqv_session WHERE n < 0").await;
    assert!(matches!(&empty[..], [Batch::Columns(c)] if c.len() == 1), "{empty:?}");
    session.execute("ROLLBACK").await.unwrap();

    let token = CancelToken::new();
    let (out, _incoming) = tokio::sync::mpsc::channel(4);
    let started = Instant::now();
    let opts = QueryOpts { cancel: token.clone(), ..Default::default() };
    let stop = async {
        // A slow CockroachDB node has not listed the query after half a second.
        let wait = if db.kind() == Engine::CockroachDb { 5000 } else { 500 };
        tokio::time::sleep(Duration::from_millis(wait)).await;
        db.cancel(&token).await.unwrap();
    };
    let (result, ()) = tokio::join!(session.query("SELECT pg_sleep(30)", opts, out), stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    // CockroachDB finds the query in a cluster-wide list first; either way it ends before the sleep would.
    let limit = if db.kind() == Engine::CockroachDb { 25 } else { 10 };
    assert!(started.elapsed() < Duration::from_secs(limit), "{:?}", started.elapsed());
    assert_eq!(batches(&mut *session, "SELECT 1").await.len(), 2);
}
