//! Import, export and dump/restore on SQLite, and on a server when `SQV_PG_URL` or `SQV_MYSQL_URL` is set.

mod common;

use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, Instant};

use common::{all, count, scratch, table};
use dbms_core::bulk::{self, DumpOptions, ImportPlan, ImportReport, ScriptReport};
use dbms_core::transfer::{Format, InsertTarget, TextOptions, export, preview};
use dbms_core::*;
use dbms_drivers::{MySqlDriver, PostgresDriver, SqliteDriver};

async fn memory() -> SqliteDriver {
    SqliteDriver::open(Path::new(":memory:"), false, false, Duration::from_secs(30)).await.unwrap()
}

const SCHEMA: &str = "CREATE TABLE v (id INTEGER PRIMARY KEY, name TEXT, price NUMERIC, data BLOB, note TEXT)";

fn plan(skip_errors: bool) -> ImportPlan {
    let columns = [("id", "INTEGER"), ("name", "TEXT"), ("price", "NUMERIC"), ("data", "BLOB"), ("note", "TEXT")];
    ImportPlan {
        schema: None,
        table: "v".into(),
        columns: columns.iter().enumerate().map(|(i, (n, t))| (i, (*n).into(), (*t).into())).collect(),
        skip_errors,
        ..ImportPlan::default()
    }
}

async fn import(
    db: &dyn Driver,
    format: Format,
    file: &Path,
    options: &TextOptions,
    plan: &ImportPlan,
) -> Result<ImportReport> {
    bulk::import(db, format, file, options, plan, &CancelToken::new(), |_, _| {}).await
}

async fn dump(db: &dyn Driver, file: &Path) {
    bulk::dump(db, &Scope::default(), file, &DumpOptions::default(), &CancelToken::new(), |_, _| {}).await.unwrap();
}

async fn run(db: &dyn Driver, file: &Path, stop: bool) -> ScriptReport {
    bulk::run_script(db, file, None, stop, &CancelToken::new(), |_, _| {}).await.unwrap()
}

async fn awkward() -> SqliteDriver {
    let db = memory().await;
    db.execute(SCHEMA).await.unwrap();
    db.execute(
        "INSERT INTO v VALUES (1, 'a,b\"c'';\nd\te', 1.5, x'00ff', NULL), (2, 'é $$ -- /*', -3, NULL, ''), \
         (3, '007', 0, x'', 'NULL')",
    )
    .await
    .unwrap();
    db
}

async fn source(db: &SqliteDriver) -> QueryResult {
    db.query("SELECT * FROM v ORDER BY id", QueryOpts { chunk_rows: 2, ..Default::default() }).await.unwrap()
}

#[tokio::test]
async fn every_format_round_trips() {
    let db = awkward().await;
    let expected = all(&db, "SELECT * FROM v ORDER BY id").await;
    let options = TextOptions { null: "\\N".into(), ..Default::default() };
    for format in [Format::Csv, Format::Tsv, Format::Json] {
        let file = scratch(&format!("{format:?}.txt"));
        let mut seen = Vec::new();
        assert_eq!(export(source(&db).await, format, &file, &options, None, |n| seen.push(n)).await.unwrap(), 3);
        assert_eq!(seen, [2, 3]);
        let copy = memory().await;
        copy.execute(SCHEMA).await.unwrap();
        let report = import(&copy, format, &file, &options, &plan(false)).await.unwrap();
        assert_eq!((report.inserted, report.failed), (3, 0), "{format:?} {:?}", report.errors);
        assert_eq!(all(&copy, "SELECT * FROM v ORDER BY id").await, expected, "{format:?}");
        let shown = preview(format, &file, &options, 2).unwrap();
        assert_eq!((shown.rows.len(), shown.names.len()), (2, 5));
    }

    let file = scratch("v.sql");
    let target = InsertTarget { dialect: Dialect::Sqlite, schema: None, table: "v".into() };
    export(source(&db).await, Format::SqlInsert, &file, &options, Some(&target), |_| {}).await.unwrap();
    let copy = memory().await;
    copy.execute(SCHEMA).await.unwrap();
    let report = run(&copy, &file, true).await;
    assert_eq!((report.executed, report.errors.len()), (3, 0), "{:?}", report.errors);
    assert_eq!(all(&copy, "SELECT * FROM v ORDER BY id").await, expected);

    let file = scratch("v.xlsx");
    export(source(&db).await, Format::Xlsx, &file, &options, None, |_| {}).await.unwrap();
    assert!(std::fs::read(&file).unwrap().starts_with(b"PK"));

    let file = scratch("v.md");
    export(source(&db).await, Format::Markdown, &file, &options, None, |_| {}).await.unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    // A header, a rule and one line a row, whatever the values hold.
    assert_eq!(text.lines().count(), 5, "{text}");
    assert!(text.lines().all(|l| l.starts_with("| ") || l.starts_with("| --- |")), "{text}");
}

#[tokio::test]
async fn import_error_policy() {
    let file = scratch("bad.csv");
    std::fs::write(&file, "id,name,price,data,note\n1,a,1,,\n1,again,2,,\n2,b,3,,\n").unwrap();
    let db = memory().await;
    db.execute(SCHEMA).await.unwrap();
    let report = import(&db, Format::Csv, &file, &TextOptions::default(), &plan(false)).await.unwrap();
    assert_eq!((report.inserted, report.failed, report.errors[0].0), (1, 1, 2));
    db.execute("DELETE FROM v").await.unwrap();
    let report = import(&db, Format::Csv, &file, &TextOptions::default(), &plan(true)).await.unwrap();
    assert_eq!((report.inserted, report.failed), (2, 1));

    std::fs::write(
        &file,
        "[{\"id\": 1, \"name\": null, \"price\": null, \"data\": null, \"note\": null}, {\"id\": 2, \"surprise\": 3}]",
    )
    .unwrap();
    let error = import(&db, Format::Json, &file, &TextOptions::default(), &plan(false)).await.unwrap_err();
    assert!(error.to_string().contains("surprise"), "{error}");
    std::fs::write(&file, "[{\"id\": 1}").unwrap();
    assert!(import(&db, Format::Json, &file, &TextOptions::default(), &plan(true)).await.is_err());
}

#[tokio::test]
async fn a_dump_restores_the_sample() {
    let db = memory().await;
    db.execute(include_str!("../../../tests/fixtures/sample.sqlite.sql")).await.unwrap();
    let file = scratch("dump.sql");
    dump(&db, &file).await;
    let copy = memory().await;
    let report = run(&copy, &file, true).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(copy.catalog(&Scope::default()).await.unwrap(), db.catalog(&Scope::default()).await.unwrap());
    for name in ["department", "employee", "assignment", "assignment_note", "event_log"] {
        let sql = format!("SELECT * FROM {name} ORDER BY 1, 2");
        assert!(all(&copy, &sql).await == all(&db, &sql).await, "{name} differs");
    }
    assert_eq!(count(&copy, "PRAGMA foreign_keys").await, 1);

    std::fs::write(&file, "BEGIN; DELETE FROM event_log; NONSENSE; SELECT 1").unwrap();
    let report = run(&copy, &file, false).await;
    assert_eq!((report.executed, report.errors.len()), (3, 1));
    assert_eq!(count(&copy, "SELECT count(*) FROM event_log").await, 100_000, "the open transaction rolled back");
}

/// PRD 5.6 acceptance: a million rows export and re-import unchanged.
#[tokio::test]
async fn a_million_rows_survive_csv() {
    let db = memory().await;
    db.execute(
        "CREATE TABLE big (id INTEGER PRIMARY KEY, name TEXT, amount REAL);
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 1000000)
         INSERT INTO big SELECT n, 'row ' || n, n / 8.0 FROM s",
    )
    .await
    .unwrap();
    let file = scratch("big.csv");
    let checksum = "SELECT count(*), sum(id), sum(length(name)), sum(amount), min(name), max(name) FROM big";
    let expected = all(&db, checksum).await;
    let result = db.query("SELECT * FROM big", QueryOpts::default()).await.unwrap();
    let started = Instant::now();
    let options = TextOptions::default();
    assert_eq!(export(result, Format::Csv, &file, &options, None, |_| {}).await.unwrap(), 1_000_000);
    println!("export of 1M rows: {:?}", started.elapsed());

    db.execute("DELETE FROM big").await.unwrap();
    let plan = ImportPlan {
        schema: None,
        table: "big".into(),
        columns: vec![
            (0, "id".into(), "INTEGER".into()),
            (1, "name".into(), "TEXT".into()),
            (2, "amount".into(), "REAL".into()),
        ],
        skip_errors: false,
        ..ImportPlan::default()
    };
    let started = Instant::now();
    let report = import(&db, Format::Csv, &file, &options, &plan).await.unwrap();
    println!("import of 1M rows: {:?}", started.elapsed());
    assert_eq!(report.inserted, 1_000_000);
    assert_eq!(all(&db, checksum).await, expected);
    std::fs::remove_file(file).unwrap();
}

/// Dumps the sample schema of a server, restores it into a scratch database and compares the two.
async fn server_dump(source: &dyn Driver, copy: &dyn Driver, scope: &Scope, copy_scope: &Scope) {
    let file = scratch(&format!("{:?}-dump.sql", source.kind()));
    bulk::dump(source, scope, &file, &DumpOptions::default(), &CancelToken::new(), |_, _| {}).await.unwrap();
    let report = run(copy, &file, true).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let (before, after) = (source.catalog(scope).await.unwrap(), copy.catalog(copy_scope).await.unwrap());
    for name in ["department", "employee", "assignment", "assignment_note", "event_log"] {
        let (a, b) = (table(&before, name), table(&after, name));
        assert_eq!(a.columns, b.columns, "{name}");
        assert_eq!((&a.primary_key, a.foreign_keys.len()), (&b.primary_key, b.foreign_keys.len()), "{name}");
        assert_eq!(a.indexes.len(), b.indexes.len(), "{name}");
        let sql = format!("SELECT * FROM {name} ORDER BY 1, 2");
        assert!(all(source, &sql).await == all(copy, &sql).await, "{name} differs");
    }
}

#[tokio::test]
async fn postgres_dump() {
    let Ok(url) = std::env::var("SQV_PG_URL") else { return };
    let options = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap();
    let wait = Duration::from_secs(60);
    let source = PostgresDriver::connect(options.clone(), "127.0.0.1", wait).await.unwrap();
    for sql in ["DROP DATABASE IF EXISTS sqv_copy", "CREATE DATABASE sqv_copy"] {
        source.execute(sql).await.unwrap();
    }
    let copy = PostgresDriver::connect(options.database("sqv_copy"), "127.0.0.1", wait).await.unwrap();
    server_dump(&source, &copy, &Scope::default(), &Scope::default()).await;
    // Sequences and identity columns continue after the copied ids.
    copy.execute("INSERT INTO department (id, name) VALUES (99, 'x')").await.unwrap();
}

#[tokio::test]
async fn mysql_dump() {
    let Ok(url) = std::env::var("SQV_MYSQL_URL") else { return };
    let options = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
    let wait = Duration::from_secs(60);
    let source = MySqlDriver::connect(options.clone(), "127.0.0.1", wait, false).await.unwrap();
    for sql in ["DROP DATABASE IF EXISTS sqv_copy", "CREATE DATABASE sqv_copy"] {
        source.execute(sql).await.unwrap();
    }
    let copy = MySqlDriver::connect(options.database("sqv_copy"), "127.0.0.1", wait, false).await.unwrap();
    server_dump(&source, &copy, &Scope::default(), &Scope::default()).await;
}
