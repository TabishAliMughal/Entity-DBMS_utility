mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{all, batches, count, drain, scratch, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers::SqliteDriver;

const WAIT: Duration = Duration::from_secs(5);

async fn open(path: &Path) -> SqliteDriver {
    SqliteDriver::open(path, false, true, WAIT).await.unwrap()
}

/// An in-memory database holding the sample schema.
async fn sample() -> SqliteDriver {
    let db = open(Path::new(":memory:")).await;
    db.execute(include_str!("../../../tests/fixtures/sample.sqlite.sql")).await.unwrap();
    db
}

async fn script(sql: &str) -> SqliteDriver {
    let db = open(Path::new(":memory:")).await;
    db.execute(sql).await.unwrap();
    db
}

async fn alter(db: &SqliteDriver, name: &str, actions: Vec<TableAction>) -> Result<()> {
    let current = table(&db.catalog(&Scope::default()).await.unwrap(), name).clone();
    let statements = db.render_ddl(&SchemaChange::AlterTable { table: Box::new(current), actions })?;
    db.apply(&statements).await
}

fn column(db_table: &Table, name: &str) -> Column {
    db_table.columns.iter().find(|c| c.name == name).unwrap().clone()
}

#[tokio::test]
async fn conforms() {
    let db = sample().await;
    let failures =
        run(&db, &Sample { three_rows: "SELECT id FROM department ORDER BY id LIMIT 3", table: "employee" }).await;
    assert_eq!(failures, Vec::<String>::new());
}

#[tokio::test]
async fn catalog_reads_the_sample() {
    let db = sample().await;
    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert!(column(employee, "id").auto_increment);
    assert_eq!(employee.checks, ["salary > 0"]);
    assert_eq!(employee.triggers.len(), 1);
    let names: Vec<&str> = employee.foreign_keys.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["fk_employee_department", "fk_employee_manager"]);
    assert_eq!(employee.foreign_keys[1].on_delete, FkAction::SetNull);
    let index = employee.indexes.iter().find(|i| i.name == "ix_employee_name").unwrap();
    assert!(index.columns[1].descending);
    let assignment = table(&catalog, "assignment");
    assert_eq!(assignment.primary_key, ["employee_id", "project_id"]);
    assert_eq!(assignment.options.as_deref(), Some("WITHOUT ROWID"));
    assert_eq!(column(assignment, "role").default.as_deref(), Some("'member'"));
    let note = table(&catalog, "assignment_note");
    assert_eq!(note.foreign_keys[0].ref_columns, ["employee_id", "project_id"]);
    assert_eq!(catalog.schemas[0].views[0].columns.len(), 3);

    let ddl = db.ddl(&ObjectRef { name: "employee".into(), ..Default::default() }).await.unwrap();
    assert!(
        ddl.starts_with("CREATE TABLE employee") && ddl.contains("ix_employee_name") && ddl.contains("employee_left")
    );

    let counts = db.stats(StatKind::RowCounts).await.unwrap();
    assert!(counts.rows.contains(&vec![Value::Text("event_log".into()), Value::Int(100_000)]));
    assert!(!db.stats(StatKind::Sizes).await.unwrap().rows.is_empty());
}

/// What the catalog reports can be rendered to DDL that yields the same catalog.
#[tokio::test]
async fn catalog_round_trips_through_ddl() {
    let db = script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY);
         CREATE TABLE t (
            a INTEGER NOT NULL, b TEXT COLLATE NOCASE DEFAULT 'x''y', c TEXT DEFAULT (datetime('now')),
            d INT DEFAULT -5 CHECK (d < 10), e INT GENERATED ALWAYS AS (a * 2) STORED, f REFERENCES p,
            CONSTRAINT pk_t PRIMARY KEY (a), UNIQUE (b));
         CREATE INDEX part ON t (d DESC) WHERE d > 0;",
    )
    .await;
    let before = db.catalog(&Scope::default()).await.unwrap();
    let t = table(&before, "t");
    assert!(t.rebuild_blockers.is_empty(), "{:?}", t.rebuild_blockers);
    let copy = script("CREATE TABLE p (id INTEGER PRIMARY KEY)").await;
    let statements = copy.render_ddl(&SchemaChange::CreateTable(Box::new(t.clone()))).unwrap();
    copy.apply(&statements).await.unwrap();
    assert_eq!(table(&copy.catalog(&Scope::default()).await.unwrap(), "t"), t);
}

#[tokio::test]
async fn rebuild_keeps_data_keys_triggers_and_views() {
    let db = sample().await;
    let employee = table(&db.catalog(&Scope::default()).await.unwrap(), "employee").clone();
    let name = Column { data_type: "VARCHAR(80)".into(), ..column(&employee, "name") };
    alter(&db, "employee", vec![TableAction::AlterColumn(name)]).await.unwrap();

    let after = table(&db.catalog(&Scope::default()).await.unwrap(), "employee").clone();
    assert_eq!(column(&after, "name").data_type, "VARCHAR(80)");
    assert_eq!(after.foreign_keys, employee.foreign_keys);
    assert_eq!(after.indexes, employee.indexes);
    assert_eq!(after.triggers, employee.triggers);
    assert_eq!(after.checks, employee.checks);
    assert_eq!(count(&db, "SELECT count(*) FROM employee").await, 100);
    assert_eq!(count(&db, "SELECT count(*) FROM assignment").await, 250);
    assert_eq!(count(&db, "SELECT count(*) FROM employee_department").await, 100);
    assert_eq!(count(&db, "PRAGMA foreign_keys").await, 1);
}

/// Each failure must leave the schema, the data and the connection settings as they were.
#[tokio::test]
async fn failed_rebuilds_change_nothing() {
    let db = sample().await;
    let before = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&before, "employee");
    let department = table(&before, "department");

    // The copy fails: ten employees have no manager.
    let required = Column { nullable: false, ..column(employee, "manager_id") };
    let error = alter(&db, "employee", vec![TableAction::AlterColumn(required)]).await.unwrap_err();
    assert!(error.to_string().contains("NOT NULL"), "{error}");

    // The foreign key check fails: names are not department ids.
    let fk = ForeignKey {
        name: "bad".into(),
        columns: vec!["name".into()],
        ref_table: "department".into(),
        ref_columns: vec!["id".into()],
        ..Default::default()
    };
    let error = alter(&db, "employee", vec![TableAction::AddForeignKey(fk)]).await.unwrap_err();
    assert!(error.to_string().contains("foreign key"), "{error}");

    // A view would break.
    let error = alter(&db, "department", vec![TableAction::DropColumn("name".into())]).await;
    assert!(error.is_err(), "{error:?}");
    let parent = TableAction::DropForeignKey("fk_department_parent".into());
    let error = alter(&db, "department", vec![parent]).await;
    assert!(error.is_ok(), "{error:?}");
    let restore = department.foreign_keys[0].clone();
    alter(&db, "department", vec![TableAction::AddForeignKey(restore)]).await.unwrap();
    let email = TableAction::RenameColumn { from: "name".into(), to: "full_name".into() };
    let kind = TableAction::SetPrimaryKey(vec!["id".into()]);
    assert!(matches!(alter(&db, "employee", vec![email, kind]).await, Err(DbError::Unsupported(_))));

    let after = db.catalog(&Scope::default()).await.unwrap();
    assert_eq!(table(&after, "employee"), employee);
    assert_eq!(after.schemas[0].tables.len(), before.schemas[0].tables.len(), "no temporary table is left");
    assert_eq!(count(&db, "SELECT count(*) FROM employee").await, 100);
    assert_eq!(count(&db, "PRAGMA foreign_keys").await, 1);
    assert_eq!(count(&db, "PRAGMA legacy_alter_table").await, 0);
    // No transaction is left open.
    db.execute("BEGIN; COMMIT").await.unwrap();
}

#[tokio::test]
async fn a_view_broken_by_a_rebuild_stops_the_commit() {
    let db =
        script("CREATE TABLE t (a INT, b INT); INSERT INTO t VALUES (1, 2); CREATE VIEW v AS SELECT b FROM t").await;
    let error = alter(&db, "t", vec![TableAction::DropColumn("b".into())]).await.unwrap_err();
    assert!(error.to_string().contains("view v"), "{error}");
    assert_eq!(count(&db, "SELECT b FROM v").await, 2);
}

#[tokio::test]
async fn rebuild_refuses_what_it_cannot_keep() {
    let db = script("CREATE TABLE t (a INT, b INT UNIQUE ON CONFLICT REPLACE); CREATE INDEX x ON t (lower(a))").await;
    let error = alter(&db, "t", vec![TableAction::DropColumn("a".into())]).await.unwrap_err();
    assert!(
        matches!(&error, DbError::Unsupported(m) if m.contains("ON CONFLICT") && m.contains("expression")),
        "{error}"
    );
}

#[tokio::test]
async fn values_and_errors() {
    let db = script("CREATE TABLE t (a, b, c, d, e)").await;
    db.execute("INSERT INTO t VALUES (1, 2.5, 'é', x'00ff', NULL)").await.unwrap();
    let result = db.query("SELECT * FROM t WHERE 0", QueryOpts::default()).await.unwrap();
    assert_eq!(result.columns.len(), 5, "columns are known without rows");
    // An in-memory database has one connection, held until the result is dropped.
    drop(result);
    let row = all(&db, "SELECT * FROM t").await.remove(0);
    let expected = [Value::Int(1), Value::Float(2.5), Value::Text("é".into()), Value::Bytes(vec![0, 255]), Value::Null];
    assert_eq!(row, expected);
    assert_eq!(db.execute("UPDATE t SET a = 2").await.unwrap().rows_affected, 1);
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));
    let plan = db.explain("SELECT * FROM t ORDER BY a").await.unwrap();
    assert!(!plan.children.is_empty());
}

#[tokio::test]
async fn a_running_query_can_be_cancelled() {
    let db = open(Path::new(":memory:")).await;
    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let result = db
        .query("WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s) SELECT count(*) FROM s", opts)
        .await
        .unwrap();
    let started = Instant::now();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        db.cancel(&token).await.unwrap();
    };
    let (outcome, ()) = tokio::join!(drain(result), cancel);
    assert!(matches!(outcome, Err(DbError::Cancelled)), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    // The connection is usable again.
    assert_eq!(count(&db, "SELECT 1").await, 1);
}

#[tokio::test]
async fn files_open_create_and_read_only() {
    let path = scratch("files.db");
    assert!(SqliteDriver::open(&path, false, false, WAIT).await.is_err(), "a missing file is not created");
    let db = open(&path).await;
    db.execute("CREATE TABLE t (a)").await.unwrap();
    drop(db);
    let db = SqliteDriver::open(&path, true, false, WAIT).await.unwrap();
    assert!(matches!(db.execute("INSERT INTO t VALUES (1)").await, Err(DbError::Permission(_))));
    drop(db);

    let junk = scratch("junk.db");
    std::fs::write(&junk, vec![b'x'; 4096]).unwrap();
    assert!(SqliteDriver::open(&junk, false, false, WAIT).await.is_err());
}

#[tokio::test]
async fn a_session_keeps_its_transaction_and_reports_batches() {
    let path = scratch("session.db");
    let db = open(&path).await;
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)").await.unwrap();
    let mut session = db.session().await.unwrap();
    session.execute("BEGIN").await.unwrap();
    let insert = "INSERT INTO t (name) VALUES ('a'), ('b'), ('c')";
    assert!(matches!(batches(&mut *session, insert).await[..], [Batch::Affected(3)]));
    let got = batches(&mut *session, "SELECT * FROM t").await;
    assert!(
        matches!(&got[..], [Batch::Columns(c), Batch::Rows(a), Batch::Rows(b)] if c.len() == 2 && a.len() == 2 && b.len() == 1)
    );
    assert!(matches!(batches(&mut *session, "SELECT * FROM t WHERE id < 0").await[..], [Batch::Columns(_)]));
    // Not committed: invisible to the pool.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM t").await, 0);
    session.execute("COMMIT").await.unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM t").await, 3);

    let token = CancelToken::new();
    let endless = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT COUNT(*) FROM r";
    let (out, _in) = tokio::sync::mpsc::channel(1);
    let opts = QueryOpts { chunk_rows: 1, cancel: token.clone() };
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        db.cancel(&token).await.unwrap();
    };
    let (result, ()) = tokio::join!(session.query(endless, opts, out), stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    // The connection is usable afterwards.
    assert_eq!(batches(&mut *session, "SELECT 1").await.len(), 2);
    session.finish().await.unwrap();
}

#[tokio::test]
async fn edits_bind_their_values() {
    common::bound_edits(&open(Path::new(":memory:")).await).await;
    common::grid_save(&open(&common::scratch("grid.db")).await).await;
    common::tree_actions(&open(&common::scratch("tree.db")).await, None).await;
}

#[tokio::test]
async fn the_designer_creates_reopens_and_alters() {
    common::designer(&open(Path::new(":memory:")).await, None).await;
}

/// Times the catalog read of a large file: `SQV_SQLITE_BIG=<file> cargo test --release --test sqlite -- --ignored`.
#[tokio::test]
#[ignore = "needs a large database file"]
async fn time_the_catalog() {
    let Ok(path) = std::env::var("SQV_SQLITE_BIG") else { return };
    let db = open(Path::new(&path)).await;
    let started = Instant::now();
    let catalog = db.catalog(&Scope::default()).await.unwrap();
    println!("{} tables in {:?}", catalog.schemas[0].tables.len(), started.elapsed());
}
