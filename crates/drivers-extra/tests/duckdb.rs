#![cfg(feature = "duckdb")]

#[path = "../../drivers/tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{all, batches, count, drain, scratch, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers_extra::DuckDbDriver;

async fn open(path: &Path) -> DuckDbDriver {
    DuckDbDriver::open(path, false, true).await.unwrap()
}

async fn sample() -> DuckDbDriver {
    let db = open(Path::new(":memory:")).await;
    db.execute(include_str!("../../../tests/fixtures/sample.duckdb.sql")).await.unwrap();
    db
}

#[tokio::test]
async fn conforms() {
    let db = sample().await;
    let failures =
        run(&db, &Sample { three_rows: "SELECT id FROM department ORDER BY id LIMIT 3", table: "employee" }).await;
    assert_eq!(failures, Vec::<String>::new());
}

#[tokio::test]
async fn catalog_ddl_and_row_counts() {
    let db = sample().await;
    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert_eq!(employee.columns.len(), 7);
    assert!(!employee.columns[3].nullable);
    assert_eq!(employee.columns[5].data_type, "DECIMAL(10,2)");
    assert_eq!(employee.foreign_keys.len(), 2);
    let index = employee.indexes.iter().find(|i| i.name == "ix_employee_name").unwrap();
    assert_eq!(index.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["name", "hired"]);
    assert_eq!(employee.indexes.len(), 2, "the index and the unique email: {:?}", employee.indexes);
    assert_eq!(table(&catalog, "assignment_note").foreign_keys[0].ref_columns, ["employee_id", "project_id"]);
    let main = &catalog.schemas[0];
    assert_eq!(main.views[0].columns.len(), 3);
    assert_eq!(main.routines[0].name, "annual_salary");

    let object = |name: &str, kind| ObjectRef { name: name.into(), kind, ..Default::default() };
    let ddl = db.ddl(&object("employee", ObjectKind::Table)).await.unwrap();
    assert!(ddl.contains("CREATE TABLE employee") && ddl.contains("ix_employee_name"), "{ddl}");
    assert!(db.ddl(&object("annual_salary", ObjectKind::Routine)).await.unwrap().contains("monthly * 12"));
    assert!(db.ddl(&object("nothing", ObjectKind::View)).await.is_err());

    let counts = db.stats(StatKind::RowCounts).await.unwrap();
    assert!(counts.rows.contains(&vec![Value::Text("event_log".into()), Value::Int(100_000)]), "{counts:?}");
}

#[tokio::test]
async fn values_errors_and_plans() {
    let db = sample().await;
    let row = all(
        &db,
        "SELECT TRUE, 170141183460469231731687303715884105727::HUGEINT, 1.50::DECIMAL(5,2), DATE '2024-02-03', \
         TIMESTAMP '2024-02-03 04:05:06', 'é', '\\x00\\xFF'::BLOB, [1, 2], NULL, 18446744073709551615::UBIGINT",
    )
    .await
    .remove(0);
    assert_eq!(row[0], Value::Bool(true));
    assert!(matches!(&row[1], Value::Decimal(v) | Value::Text(v) if v.starts_with("170141")), "{:?}", row[1]);
    assert_eq!(row[2], Value::Decimal("1.50".into()));
    assert_eq!(row[3], Value::Temporal("2024-02-03".into()));
    assert!(matches!(&row[4], Value::Temporal(v) if v.starts_with("2024-02-03") && v.ends_with("04:05:06")));
    assert_eq!(row[5], Value::Text("é".into()));
    assert_eq!(row[6], Value::Bytes(vec![0, 255]));
    assert_eq!(row[7], Value::Text("[1, 2]".into()));
    assert_eq!(row[8], Value::Null);
    assert_eq!(row[9], Value::UInt(u64::MAX));
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));
    assert!(db.query("SELECT * FROM nothing", QueryOpts::default()).await.is_err());
    let plan = db.explain("SELECT * FROM employee ORDER BY name").await.unwrap();
    assert!(!plan.children.is_empty(), "{plan:?}");
    // An error while streaming is reported, not swallowed.
    let failing = db
        .query("SELECT CASE WHEN i < 5000 THEN i ELSE error('boom') END FROM range(10000) t(i)", QueryOpts::default())
        .await;
    match failing {
        Ok(result) => assert!(drain(result).await.is_err()),
        Err(e) => assert!(e.to_string().contains("boom"), "{e}"),
    }
}

#[tokio::test]
async fn sessions_keep_transactions_and_report_batches() {
    let db = sample().await;
    let mut session = db.session().await.unwrap();
    session.execute("BEGIN").await.unwrap();
    let insert = "INSERT INTO project VALUES (100, 'a', 'a'), (101, 'b', 'b'), (102, 'c', 'c')";
    assert!(matches!(batches(&mut *session, insert).await[..], [Batch::Affected(3)]));
    let got = batches(&mut *session, "SELECT * FROM project WHERE id >= 100").await;
    assert!(
        matches!(&got[..], [Batch::Columns(c), Batch::Rows(a), Batch::Rows(b)] if c.len() == 3 && a.len() == 2 && b.len() == 1),
        "{got:?}"
    );
    assert!(matches!(batches(&mut *session, "SELECT * FROM project WHERE id < 0").await[..], [Batch::Columns(_)]));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project").await, 10);
    session.execute("COMMIT").await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM project").await, 13);
    session.finish().await.unwrap();
}

#[tokio::test]
async fn running_statements_can_be_cancelled() {
    let db = open(Path::new(":memory:")).await;
    let endless = "SELECT COUNT(*) FROM range(100000000) a(x), range(100000000) b(y) WHERE x + y = -1";
    let mut session = db.session().await.unwrap();
    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let (out, _in) = tokio::sync::mpsc::channel(4);
    let started = Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        db.cancel(&token).await.unwrap();
    };
    let (result, ()) = tokio::join!(session.query(endless, opts, out), stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(batches(&mut *session, "SELECT 1").await.len(), 2);
}

#[tokio::test]
async fn files_read_only_and_data_files_as_tables() {
    let path = scratch("files.duckdb");
    assert!(DuckDbDriver::open(&path, false, false).await.is_err(), "a missing file is not created");
    let db = open(&path).await;
    db.execute("CREATE TABLE t (a INT); INSERT INTO t VALUES (1)").await.unwrap();
    let csv = scratch("people.csv");
    let parquet = scratch("people.parquet");
    std::fs::write(&csv, "id,name\n1,Ann\n2,Bo\n").unwrap();
    let file = csv.display().to_string().replace('\'', "''");
    let target = parquet.display().to_string().replace('\'', "''");
    db.execute(&format!("COPY (SELECT * FROM read_csv('{file}')) TO '{target}' (FORMAT parquet)")).await.unwrap();
    drop(db);

    let db = DuckDbDriver::open(&path, true, false).await.unwrap();
    assert_eq!(count(&db, "SELECT a::BIGINT FROM t").await, 1);
    let refused = db.execute("INSERT INTO t VALUES (2)").await;
    assert!(matches!(refused, Err(DbError::Permission(_))), "{refused:?}");

    for file in [&csv, &parquet] {
        let db = DuckDbDriver::open(file, false, false).await.unwrap();
        let catalog = db.catalog(&Scope::default()).await.unwrap();
        let view = &catalog.schemas[0].views[0];
        assert_eq!(view.columns.len(), 2, "{file:?}");
        let sql = format!("SELECT COUNT(*) FROM {}", Dialect::DuckDb.quote(&view.name));
        assert_eq!(count(&db, &sql).await, 2);
    }
}

#[tokio::test]
async fn edits_bind_their_values() {
    common::bound_edits(&open(Path::new(":memory:")).await).await;
}

#[tokio::test]
async fn the_designer_creates_reopens_and_alters() {
    common::designer(&open(Path::new(":memory:")).await, None).await;
}
