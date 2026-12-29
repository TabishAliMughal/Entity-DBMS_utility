#![cfg(feature = "oracle")]
//! Runs against a server holding the sample schema; set `SQV_ORACLE` to
//! `host,port,user,password,service` (see docs/LOCAL_SETUP.md). Needs the Oracle Instant Client.

#[path = "../../drivers/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{all, batches, count, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers_extra::{OracleDriver, OracleOptions, set_oracle_client_dir};

fn options() -> Option<OracleOptions> {
    let target = std::env::var("SQV_ORACLE").ok()?;
    let p: Vec<&str> = target.split(',').collect();
    Some(OracleOptions {
        host: p[0].into(),
        port: p[1].parse().unwrap(),
        user: p[2].into(),
        password: p[3].into(),
        service: p[4].into(),
        ..Default::default()
    })
}

#[tokio::test]
async fn server() {
    let Some(options) = options() else {
        eprintln!("skipped: SQV_ORACLE is not set");
        return;
    };
    let wait = Duration::from_secs(60);
    // A wrong client folder gives the download hint, and the next attempt with a good one works.
    set_oracle_client_dir(Some(PathBuf::from("C:/no-oracle-client-here")));
    let missing = OracleDriver::connect(options.clone(), wait).await.err();
    assert!(matches!(&missing, Some(DbError::ClientMissing { url }) if url.contains("instant-client")), "{missing:?}");
    set_oracle_client_dir(std::env::var_os("SQV_ORACLE_CLIENT").map(PathBuf::from));
    let db = OracleDriver::connect(options.clone(), wait).await.unwrap();
    println!("{}", db.ping().await.unwrap().version);

    let sample =
        Sample { three_rows: "SELECT id FROM department ORDER BY id FETCH FIRST 3 ROWS ONLY", table: "employee" };
    let failures = run(&db, &sample).await;
    assert!(failures.is_empty(), "{failures:?}");

    for kind in [
        StatKind::Sizes,
        StatKind::RowCounts,
        StatKind::IndexUsage,
        StatKind::TopQueries,
        StatKind::Sessions,
        StatKind::Locks,
    ] {
        match db.stats(kind).await {
            Ok(set) => println!("{kind:?}: {} rows", set.rows.len()),
            Err(e @ DbError::PrerequisiteMissing(_)) => println!("{kind:?}: {e}"),
            Err(e) => panic!("{kind:?}: {e}"),
        }
    }
    let admin = db.admin().await.unwrap();
    for set in [admin.privileges("SQV_SAMPLE").await, admin.variables().await] {
        assert!(matches!(set, Ok(_) | Err(DbError::PrerequisiteMissing(_))), "{set:?}");
    }
    for (label, sql) in dbms_drivers::admin::maintenance(Engine::Oracle, Some("SQV_SAMPLE"), "DEPARTMENT") {
        db.execute(&sql).await.unwrap_or_else(|e| panic!("{label}: {e}"));
    }

    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["ID"]);
    assert_eq!(employee.columns.len(), 7);
    assert_eq!(employee.columns[5].data_type, "NUMBER(10,2)");
    assert!(!employee.columns[3].nullable);
    assert_eq!(employee.foreign_keys.len(), 2);
    let manager = employee.foreign_keys.iter().find(|f| f.name == "FK_EMPLOYEE_MANAGER").unwrap();
    assert_eq!((manager.columns[0].as_str(), manager.on_delete), ("MANAGER_ID", FkAction::SetNull));
    assert!(employee.indexes.iter().any(|i| i.name == "IX_EMPLOYEE_NAME"), "{:?}", employee.indexes);
    assert!(employee.indexes.iter().any(|i| i.unique && i.columns[0].name == "EMAIL"));
    assert_eq!(employee.checks, ["salary > 0"]);
    assert_eq!(table(&catalog, "assignment_note").foreign_keys[0].ref_columns, ["EMPLOYEE_ID", "PROJECT_ID"]);
    let schema = &catalog.schemas[0];
    assert!(schema.views.iter().any(|v| v.name == "EMPLOYEE_DEPARTMENT" && v.columns.len() == 3));
    assert!(schema.routines.iter().any(|r| r.name == "ANNUAL_SALARY" && r.function));
    for (kind, name, expect) in [
        (ObjectKind::Table, "EMPLOYEE", "CREATE TABLE"),
        (ObjectKind::View, "EMPLOYEE_DEPARTMENT", "VIEW"),
        (ObjectKind::Routine, "ANNUAL_SALARY", "monthly * 12"),
    ] {
        let ddl = db.ddl(&ObjectRef { name: name.into(), kind, ..Default::default() }).await.unwrap();
        assert!(ddl.contains(expect), "{ddl}");
    }

    let row = all(
        &db,
        "SELECT 9223372036854775807, CAST(1.5 AS NUMBER(5,2)), N'é', HEXTORAW('00FF'), CAST(NULL AS INT), \
         DATE '2024-02-03', CAST(2.5 AS BINARY_DOUBLE), TO_CLOB('long') FROM dual;",
    )
    .await
    .remove(0);
    assert_eq!(row[0], Value::Int(i64::MAX));
    assert_eq!(row[1], Value::Decimal("1.5".into()));
    assert_eq!(row[2], Value::Text("é".into()));
    assert_eq!(row[3], Value::Bytes(vec![0, 255]));
    assert_eq!(row[4], Value::Null);
    assert!(matches!(&row[5], Value::Temporal(v) if v.starts_with("2024-02-03")), "{:?}", row[5]);
    assert_eq!(row[6], Value::Float(2.5));
    assert_eq!(row[7], Value::Text("long".into()));
    assert_eq!(all(&db, "SELECT id FROM event_log").await.len(), 100_000);
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));

    let mut session = db.session().await.unwrap();
    session.execute("BEGIN").await.unwrap();
    let insert = "INSERT ALL INTO project VALUES (100, 'a', 'a') INTO project VALUES (101, 'b', 'b') \
                  INTO project VALUES (102, 'c', 'c') SELECT * FROM dual";
    assert!(matches!(batches(&mut *session, insert).await[..], [Batch::Affected(3)]));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project").await, 10, "not committed yet");
    let got = batches(&mut *session, "SELECT * FROM project WHERE id >= 100").await;
    assert!(
        matches!(&got[..], [Batch::Columns(c), Batch::Rows(a), Batch::Rows(b)] if c.len() == 3 && a.len() == 2 && b.len() == 1)
    );
    session.execute("ROLLBACK").await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project").await, 10);
    // Outside a transaction a statement is committed at once.
    session.execute("INSERT INTO project VALUES (100, 'a', 'a')").await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project").await, 11);
    session.execute("DELETE FROM project WHERE id = 100").await.unwrap();

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let (out, _in) = tokio::sync::mpsc::channel(4);
    let endless = "SELECT COUNT(*) FROM event_log a, event_log b WHERE a.id + b.id = -1";
    let started = Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let (result, ()) = tokio::join!(session.query(endless, opts, out), stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
    session.finish().await.unwrap();

    let read_only = OracleDriver::connect(OracleOptions { read_only: true, ..options.clone() }, wait).await.unwrap();
    let refused = read_only.execute("DELETE FROM project").await;
    assert!(matches!(refused, Err(DbError::Permission(_))), "{refused:?}");
    let wrong = OracleOptions { password: "wrong".into(), ..options.clone() };
    assert!(matches!(OracleDriver::connect(wrong, wait).await, Err(DbError::Auth(_))));
    common::bound_edits(&db).await;
    common::designer(&db, Some("SQV_SAMPLE")).await;
    // The throwaway server gives `system` the same password; only it may create users.
    let system = OracleDriver::connect(OracleOptions { user: "system".into(), ..options.clone() }, wait).await.unwrap();
    let base = options.clone();
    common::user_sign_in(&system, "SQV_SAMPLE", "SQV_SAMPLE.DEPARTMENT", async |user, password| {
        let options = OracleOptions { user: user.into(), password: password.into(), ..base.clone() };
        let driver = OracleDriver::connect(options, wait).await?;
        Ok(Box::new(driver) as Box<dyn Driver>)
    })
    .await;
}
