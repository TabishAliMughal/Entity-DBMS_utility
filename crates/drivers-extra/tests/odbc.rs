#![cfg(feature = "odbc")]
//! Runs against any ODBC source holding the sample schema; set `SQV_ODBC` to a connection string
//! without the password and `SQV_ODBC_PASSWORD` (see docs/LOCAL_SETUP.md).

#[path = "../../drivers/tests/common/mod.rs"]
mod common;

use std::time::Duration;

use common::{all, batches, count, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers_extra::OdbcDriver;

#[tokio::test]
async fn server() {
    let Ok(connection) = std::env::var("SQV_ODBC") else {
        eprintln!("skipped: SQV_ODBC is not set");
        return;
    };
    let password = std::env::var("SQV_ODBC_PASSWORD").ok();
    let wait = Duration::from_secs(30);
    let db = OdbcDriver::connect(&connection, password.as_deref(), false, wait).await.unwrap();
    println!("{}", db.ping().await.unwrap().version);

    let sample = Sample { three_rows: "SELECT TOP 3 id FROM department ORDER BY id", table: "employee" };
    assert_eq!(run(&db, &sample).await, Vec::<String>::new());

    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert_eq!(employee.columns.len(), 7);
    assert_eq!(employee.foreign_keys.len(), 2);
    assert_eq!(table(&catalog, "assignment").primary_key, ["employee_id", "project_id"]);
    assert_eq!(table(&catalog, "assignment_note").foreign_keys[0].ref_columns, ["employee_id", "project_id"]);
    assert!(catalog.schemas.iter().flat_map(|s| &s.views).any(|v| v.name == "employee_department"));

    let row = all(&db, "SELECT CAST(5 AS bigint), CAST(1.50 AS decimal(5,2)), N'é日', 0x00FF, NULL").await.remove(0);
    assert_eq!(row[0], Value::Int(5));
    assert_eq!(row[1], Value::Decimal("1.50".into()));
    assert_eq!(row[2], Value::Text("é日".into()));
    assert_eq!(row[3], Value::Bytes(vec![0, 255]));
    assert_eq!(row[4], Value::Null);
    assert_eq!(all(&db, "SELECT id FROM event_log").await.len(), 100_000);
    assert!(matches!(db.execute("SELEC 1 FROM").await, Err(DbError::Syntax { .. })));

    let mut session = db.session().await.unwrap();
    session.execute("BEGIN").await.unwrap();
    let insert = "INSERT INTO project (id, code, name) VALUES (100, 'a', 'a'), (101, 'b', 'b'), (102, 'c', 'c')";
    let got = batches(&mut *session, insert).await;
    assert!(matches!(got[..], [Batch::Affected(3)]), "{got:?}");
    session.execute("ROLLBACK").await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project").await, 10);
    session.finish().await.unwrap();

    common::bound_edits(&db).await;

    let read_only = OdbcDriver::connect(&connection, password.as_deref(), true, wait).await.unwrap();
    let refused = read_only.execute("DELETE FROM project").await;
    assert!(matches!(refused, Err(DbError::Permission(_))), "{refused:?}");
}
