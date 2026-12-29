//! Runs against a server holding the sample schema; set `SQV_MSSQL_TEST` to
//! `host,port,user,password,database` (see docs/LOCAL_SETUP.md).

mod common;

use std::time::{Duration, Instant};

use common::{all, batches, count, drain, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers::{Connection, Secrets, connect};

async fn open() -> Option<Connection> {
    let value = std::env::var("SQV_MSSQL_TEST").ok()?;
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
    Some(connect(&profile, &secrets, std::path::Path::new("unused")).await.unwrap())
}

/// The same server and database, signed in as someone else.
async fn open_as(user: &str, password: &str) -> Connection {
    let value = std::env::var("SQV_MSSQL_TEST").unwrap();
    let parts: Vec<&str> = value.splitn(5, ',').collect();
    let target = HostTarget {
        host: parts[0].into(),
        port: parts[1].parse().unwrap(),
        user: user.into(),
        database: Some(parts[4].into()),
        tls: TlsMode::Require,
        ..Default::default()
    };
    let profile = ConnectionProfile {
        id: "test".into(),
        name: "test".into(),
        engine: Engine::SqlServer,
        group: None,
        color: None,
        read_only: false,
        production: false,
        timeout_secs: 60,
        target: Target::Host(target),
    };
    let secrets = Secrets { password: Some(password.into()), ssh: None };
    connect(&profile, &secrets, std::path::Path::new("unused")).await.unwrap()
}

#[tokio::test]
async fn server() {
    let Some(connection) = open().await else { return };
    let db = connection.driver.as_ref();
    let info = db.ping().await.unwrap();
    println!("{:?} {}", info.flavour, info.version);

    let sample = Sample { three_rows: "SELECT TOP 3 id FROM department ORDER BY id", table: "employee" };
    let failures = run(db, &sample).await;
    assert!(failures.is_empty(), "{failures:?}");

    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert_eq!(employee.columns.len(), 7);
    assert_eq!(employee.foreign_keys.len(), 2);
    let manager = employee.foreign_keys.iter().find(|f| f.name == "fk_employee_manager").unwrap();
    // SQL Server refuses SET NULL on a self reference, so the fixture has its cascade elsewhere.
    let cascade = &table(&catalog, "assignment").foreign_keys;
    assert!(cascade.iter().any(|f| f.on_delete == FkAction::Cascade), "{cascade:?}");
    assert_eq!((manager.columns[0].as_str(), manager.on_delete), ("manager_id", FkAction::NoAction));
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

    assert_eq!(count(db, "SELECT count(*) FROM event_log").await, 100_000);
    let rows = all(db, "SELECT * FROM event_log").await;
    assert_eq!(rows.len(), 100_000);
    let empty = db.query("SELECT id, name FROM employee WHERE 1 = 0", QueryOpts::default()).await.unwrap();
    assert_eq!(empty.columns.len(), 2);
    drop(empty);
    assert!(matches!(db.execute("SELECT FROM WHERE").await, Err(DbError::Syntax { .. })));

    // Abandoned results do not use up the pool.
    for _ in 0..12 {
        let mut big =
            db.query("SELECT * FROM event_log", QueryOpts { chunk_rows: 10, ..Default::default() }).await.unwrap();
        std::future::poll_fn(|cx| big.rows.as_mut().poll_next(cx)).await.unwrap().unwrap();
    }

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    // The first row only comes after the delay, so the stream is created by a task.
    let slow = async { drain(db.query("SELECT 1; WAITFOR DELAY '00:00:30'; SELECT 2", opts).await?).await };
    let started = Instant::now();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let (outcome, ()) = tokio::join!(slow, cancel);
    assert!(matches!(outcome, Err(DbError::Cancelled)), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());

    // A failed change leaves nothing behind.
    db.execute("DROP TABLE IF EXISTS sqv_apply").await.unwrap();
    let statements = vec!["CREATE TABLE sqv_apply (a INT)".to_owned(), "CREATE TABLE sqv_apply (a INT)".to_owned()];
    assert!(db.apply(&statements).await.is_err());
    let left_behind = db.execute("SELECT * FROM sqv_apply").await.is_ok();
    assert_eq!(left_behind, !db.capabilities().transactional_ddl);
    common::bound_edits(db).await;
    common::grid_save(db).await;
    common::tree_actions(db, None).await;
    common::designer(db, Some("dbo")).await;
    let count = "dbo.department";
    // With Windows sign-in (no user named) the server is a real one: no logins are made on it.
    if std::env::var("SQV_MSSQL_TEST").is_ok_and(|v| v.split(',').nth(2).is_some_and(|u| !u.is_empty())) {
        common::user_sign_in(db, "dbo", count, async |user, password| Ok(open_as(user, password).await.driver)).await;
    }
}

#[tokio::test]
async fn a_session_keeps_its_transaction_and_can_be_cancelled() {
    let Some(connection) = open().await else { return };
    let db = connection.driver.as_ref();
    let mut session = db.session().await.unwrap();
    session.execute("CREATE TABLE #s (n int)").await.unwrap();
    session.execute("BEGIN TRANSACTION").await.unwrap();
    let insert = "INSERT INTO #s VALUES (1), (2), (3)";
    assert!(matches!(batches(&mut *session, insert).await[..], [Batch::Affected(3)]));
    let got = batches(&mut *session, "SELECT n FROM #s").await;
    assert!(
        matches!(&got[..], [Batch::Columns(_), Batch::Rows(a), Batch::Rows(b)] if a.len() == 2 && b.len() == 1),
        "{got:?}"
    );
    let empty = batches(&mut *session, "SELECT n FROM #s WHERE n < 0").await;
    assert!(matches!(&empty[..], [Batch::Columns(c)] if c.len() == 1), "{empty:?}");
    // A statement error leaves the transaction open.
    assert!(session.execute("SELECT * FROM nothing_here").await.is_err());
    session.execute("ROLLBACK").await.unwrap();

    let values =
        all(db, "SELECT CAST(-0.05 AS decimal(9,2)), CAST('2024-01-02 03:04:05' AS datetime2), 0x0AFF, N'é', NULL")
            .await;
    assert_eq!(
        values[0],
        [
            Value::Decimal("-0.05".into()),
            Value::Temporal("2024-01-02 03:04:05".into()),
            Value::Bytes(vec![10, 255]),
            Value::Text("é".into()),
            Value::Null,
        ]
    );

    let token = CancelToken::new();
    let (out, _incoming) = tokio::sync::mpsc::channel(4);
    let started = Instant::now();
    let opts = QueryOpts { cancel: token.clone(), ..Default::default() };
    let stop = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let (result, ()) = tokio::join!(session.query("WAITFOR DELAY '00:00:30'", opts, out), stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(batches(&mut *session, "SELECT 1").await.len(), 2);
}

#[tokio::test]
async fn the_server_lists_its_databases() {
    let Some(connection) = open().await else { return };
    let (names, current) = dbms_drivers::schemas::databases(connection.driver.as_ref()).await.unwrap();
    assert!(names.iter().any(|(name, access)| name == "master" && *access));
    assert!(names.iter().any(|(name, _)| *name == current), "the database in use is listed: {current}");
}
