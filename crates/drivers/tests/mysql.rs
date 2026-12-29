//! Runs against a server holding the sample schema; set `SQV_MYSQL_URL` (see docs/LOCAL_SETUP.md).

mod common;

use std::str::FromStr;
use std::time::{Duration, Instant};

use common::{all, batches, count, drain, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers::MySqlDriver;
use sqlx::mysql::MySqlConnectOptions;

#[tokio::test]
async fn server() {
    let Ok(url) = std::env::var("SQV_MYSQL_URL") else {
        eprintln!("skipped: SQV_MYSQL_URL is not set");
        return;
    };
    let options = MySqlConnectOptions::from_str(&url).unwrap();
    let wait = Duration::from_secs(60);
    let db = MySqlDriver::connect(options.clone(), "127.0.0.1", wait, false).await.unwrap();
    let info = db.ping().await.unwrap();
    println!("{:?} {}", info.flavour, info.version);
    let tidb = db.kind() == Engine::TiDb;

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
    assert!(employee.indexes.iter().any(|i| i.name == "ix_employee_name"));
    assert!(employee.indexes.iter().any(|i| i.unique && i.columns[0].name == "email"));
    assert!(!employee.checks.is_empty() || tidb, "TiDB does not keep checks by default");
    assert_eq!(table(&catalog, "assignment").primary_key, ["employee_id", "project_id"]);
    let role = table(&catalog, "assignment").columns.iter().find(|c| c.name == "role").unwrap();
    assert_eq!(role.default.as_deref(), Some("'member'"));
    assert_eq!(table(&catalog, "assignment_note").foreign_keys[0].ref_columns, ["employee_id", "project_id"]);
    let schema = catalog.schemas.iter().find(|s| !s.tables.is_empty()).unwrap();
    assert!(schema.views.iter().any(|v| v.name == "employee_department" && v.columns.len() == 3));

    let mut objects = vec![
        (ObjectKind::Table, "employee", "CREATE TABLE"),
        (ObjectKind::View, "employee_department", "employee_department"),
    ];
    if !tidb {
        assert!(schema.routines.iter().any(|r| r.name == "annual_salary" && r.function), "{:?}", schema.routines);
        objects.push((ObjectKind::Routine, "annual_salary", "annual_salary"));
        objects.push((ObjectKind::Routine, "department_size", "department_size"));
    }
    for (kind, name, expect) in objects {
        let ddl = db.ddl(&ObjectRef { schema: None, name: name.into(), kind }).await.unwrap();
        assert!(ddl.contains(expect), "{name}: {ddl}");
    }

    assert_eq!(all(&db, "SELECT * FROM event_log").await.len(), 100_000);
    let row = all(
        &db,
        "SELECT CAST(1.50 AS DECIMAL(10,2)), x'00ff', JSON_OBJECT('a', 1), NOW(), NULL, 2.5e0, \
                        CAST(18446744073709551615 AS UNSIGNED), 'é'",
    )
    .await
    .remove(0);
    assert_eq!(row[0], Value::Decimal("1.50".into()));
    assert_eq!(row[1], Value::Bytes(vec![0, 255]));
    assert!(matches!(row[2], Value::Json(_) | Value::Text(_)) && matches!(row[3], Value::Temporal(_)), "{row:?}");
    assert_eq!(&row[4..], [Value::Null, Value::Float(2.5), Value::UInt(u64::MAX), Value::Text("é".into())]);
    let empty = db.query("SELECT id, name FROM employee WHERE FALSE", QueryOpts::default()).await.unwrap();
    assert_eq!(empty.columns.len(), 2);
    drop(empty);
    assert_eq!(all(&db, "SHOW TABLES").await.len(), 7, "six tables and a view");
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));

    // Abandoned results do not use up the pool.
    for _ in 0..12 {
        let opts = QueryOpts { chunk_rows: 10, ..Default::default() };
        let mut big = db.query("SELECT * FROM event_log", opts).await.unwrap();
        std::future::poll_fn(|cx| big.rows.as_mut().poll_next(cx)).await.unwrap().unwrap();
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM event_log").await, 100_000);

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let slow =
        db.query("SELECT COUNT(*) FROM event_log a JOIN event_log b ON a.message <> b.message", opts).await.unwrap();
    let started = Instant::now();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let (outcome, ()) = tokio::join!(drain(slow), cancel);
    assert!(matches!(outcome, Err(DbError::Cancelled)), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());

    common::bound_edits(&db).await;
    common::grid_save(&db).await;
    common::tree_actions(&db, None).await;
    common::designer(&db, Some("sqv_sample")).await;
    let base = options.clone();
    common::user_sign_in(&db, "sqv_sample", "sqv_sample.department", async |user, password| {
        let options = base.clone().username(user).password(password);
        let driver = MySqlDriver::connect(options, "127.0.0.1", wait, false).await?;
        Ok(Box::new(driver) as Box<dyn Driver>)
    })
    .await;

    let read_only = MySqlDriver::connect(options, "127.0.0.1", wait, true).await;
    if tidb {
        assert!(matches!(read_only.err(), Some(DbError::Unsupported(_))), "TiDB cannot enforce it");
    } else {
        assert!(read_only.unwrap().execute("DELETE FROM assignment_note").await.is_err());
    }
}

/// Loads the sample schema into a test server that has no client of its own (TiDB). Drops
/// `sqv_sample` first, so it only runs when asked: `cargo test --test mysql -- --ignored`.
#[tokio::test]
#[ignore = "drops the sqv_sample database"]
async fn load_fixture() {
    let Ok(url) = std::env::var("SQV_MYSQL_URL") else { return };
    let options = MySqlConnectOptions::from_str(&url).unwrap();
    let db = MySqlDriver::connect(options, "127.0.0.1", Duration::from_secs(60), false).await.unwrap();
    let script = format!(
        "DROP DATABASE IF EXISTS sqv_sample; CREATE DATABASE sqv_sample; USE sqv_sample;\n{}",
        include_str!("../../../tests/fixtures/sample.mysql.sql")
    );
    let file = std::env::temp_dir().join("dbms-load-fixture.sql");
    std::fs::write(&file, script).unwrap();
    let cancel = dbms_core::CancelToken::new();
    let report = dbms_core::bulk::run_script(&db, &file, None, true, &cancel, |_, _| {}).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[tokio::test]
async fn a_session_keeps_its_transaction_and_can_be_cancelled() {
    let Ok(url) = std::env::var("SQV_MYSQL_URL") else { return };
    let options = MySqlConnectOptions::from_str(&url).unwrap();
    let db = MySqlDriver::connect(options, "127.0.0.1", Duration::from_secs(60), false).await.unwrap();
    let mut session = db.session().await.unwrap();
    // A temporary table is only visible to the connection that made it.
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
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let (result, ()) = tokio::join!(session.query("SELECT SLEEP(30)", opts, out), stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(batches(&mut *session, "SELECT 1").await.len(), 2);
}
