//! Runs against a libSQL server holding the sample schema; set `SQV_LIBSQL_URL` (docker:
//! `http://127.0.0.1:18080`).

mod common;

use std::time::Duration;

use common::{all, batches, count, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers::SqliteHttpDriver;

#[tokio::test]
async fn server() {
    let Ok(url) = std::env::var("SQV_LIBSQL_URL") else {
        eprintln!("skipped: SQV_LIBSQL_URL is not set");
        return;
    };
    let wait = Duration::from_secs(60);
    let db = SqliteHttpDriver::libsql(&url, None, false, wait).await.unwrap();
    println!("{}", db.ping().await.unwrap().version);

    let sample = Sample { three_rows: "SELECT id FROM department ORDER BY id LIMIT 3", table: "employee" };
    assert_eq!(run(&db, &sample).await, Vec::<String>::new());

    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert_eq!(employee.columns.len(), 7);
    assert_eq!(employee.foreign_keys.len(), 2);
    assert!(employee.indexes.iter().any(|i| i.name == "ix_employee_name"));
    let ddl = db.ddl(&ObjectRef { name: "employee".into(), ..Default::default() }).await.unwrap();
    assert!(ddl.contains("CREATE TABLE employee") && ddl.contains("ix_employee_name"), "{ddl}");

    let row = all(&db, "SELECT 9223372036854775807, 1.5, 'é', x'00FF', NULL").await.remove(0);
    assert_eq!(
        row,
        [Value::Int(i64::MAX), Value::Float(1.5), Value::Text("é".into()), Value::Bytes(vec![0, 255]), Value::Null]
    );
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));

    db.execute("DROP TABLE IF EXISTS scratch").await.unwrap();
    db.execute("CREATE TABLE scratch (a INTEGER)").await.unwrap();
    let mut session = db.session().await.unwrap();
    session.execute("BEGIN").await.unwrap();
    let inserted = batches(&mut *session, "INSERT INTO scratch VALUES (1), (2), (3)").await;
    assert!(matches!(inserted[..], [Batch::Affected(3)]), "{inserted:?}");
    session.execute("ROLLBACK").await.unwrap();
    session.execute("BEGIN").await.unwrap();
    session.execute("INSERT INTO scratch VALUES (7)").await.unwrap();
    session.finish().await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM scratch").await, 0, "closing a session rolls back");

    let failed = db.apply(&["INSERT INTO scratch VALUES (1)".into(), "INSERT INTO nothing VALUES (1)".into()]).await;
    assert!(failed.is_err());
    assert_eq!(count(&db, "SELECT COUNT(*) FROM scratch").await, 0, "a failed apply leaves nothing");
    db.execute("DROP TABLE scratch").await.unwrap();

    common::bound_edits(&db).await;
    common::designer(&db, None).await;
    // Rebuilding a referenced table must not cascade into its children.
    for sql in [
        "DROP TABLE IF EXISTS sqv_kid",
        "DROP TABLE IF EXISTS sqv_top",
        "CREATE TABLE sqv_top (id INT PRIMARY KEY, n INT)",
        "CREATE TABLE sqv_kid (top INT REFERENCES sqv_top (id) ON DELETE CASCADE)",
        "INSERT INTO sqv_top VALUES (1, 2)",
        "INSERT INTO sqv_kid VALUES (1)",
    ] {
        db.execute(sql).await.unwrap();
    }
    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let top = table(&catalog, "sqv_top").clone();
    let wider = Column { data_type: "bigint".into(), ..top.columns[1].clone() };
    let change = SchemaChange::AlterTable { table: Box::new(top), actions: vec![TableAction::AlterColumn(wider)] };
    db.apply(&db.render_ddl(&change).unwrap()).await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM sqv_kid").await, 1);
    db.execute("DROP TABLE sqv_kid").await.unwrap();
    db.execute("DROP TABLE sqv_top").await.unwrap();

    let read_only = SqliteHttpDriver::libsql(&url, None, true, wait).await.unwrap();
    let refused = read_only.execute("DELETE FROM department").await;
    assert!(matches!(refused, Err(DbError::Permission(_))), "{refused:?}");
}
