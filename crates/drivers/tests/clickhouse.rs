//! Runs against a server holding the sample schema; set `SQV_CLICKHOUSE` to
//! `host,port,user,password,database` (see docs/LOCAL_SETUP.md).

mod common;

use std::time::{Duration, Instant};

use common::{all, batches, table};
use dbms_core::conformance::{Sample, run};
use dbms_core::*;
use dbms_drivers::{ClickHouseDriver, ClickHouseOptions};

const D: Dialect = Dialect::ClickHouse;

#[tokio::test]
async fn server() {
    let Ok(target) = std::env::var("SQV_CLICKHOUSE") else {
        eprintln!("skipped: SQV_CLICKHOUSE is not set");
        return;
    };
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
    let wait = Duration::from_secs(60);
    let db = ClickHouseDriver::connect(options.clone(), wait).await.unwrap();

    let sample = Sample { three_rows: "SELECT id FROM department ORDER BY id LIMIT 3", table: "employee" };
    let failures = run(&db, &sample).await;
    assert!(failures.is_empty(), "{failures:?}");

    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let employee = table(&catalog, "employee");
    assert_eq!(employee.primary_key, ["id"]);
    assert_eq!(employee.columns.len(), 7);
    assert!(employee.columns.iter().any(|c| c.name == "manager_id" && c.nullable));
    assert_eq!(table(&catalog, "assignment").primary_key, ["employee_id", "project_id"]);
    assert_eq!(catalog.schemas[0].views[0].columns.len(), 3);
    let ddl = db.ddl(&ObjectRef { name: "employee".into(), ..Default::default() }).await.unwrap();
    assert!(ddl.contains("CREATE TABLE") && ddl.contains("MergeTree"), "{ddl}");

    let row = all(
        &db,
        "SELECT toUInt64(18446744073709551615), -5, 1.5, toDecimal64('1.50', 2), toDate('2024-02-03'), 'é', NULL, \
         [1, 2], toFloat64('nan')",
    )
    .await
    .remove(0);
    assert_eq!(row[0], Value::UInt(u64::MAX));
    assert_eq!(row[1], Value::Int(-5));
    assert_eq!(row[2], Value::Float(1.5));
    assert!(matches!(&row[3], Value::Decimal(v) if v.starts_with("1.5")), "{:?}", row[3]);
    assert_eq!(row[4], Value::Temporal("2024-02-03".into()));
    assert_eq!(row[5], Value::Text("é".into()));
    assert_eq!(row[6], Value::Null);
    assert_eq!(row[7], Value::Json("[1,2]".into()));
    assert!(matches!(row[8], Value::Float(f) if f.is_nan()), "{:?}", row[8]);
    assert_eq!(all(&db, "SELECT id FROM event_log").await.len(), 100_000);
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));
    // An error after rows have been sent is reported, not shown as a row.
    let late = db.query("SELECT throwIf(number = 500000, 'boom') FROM numbers(1000000)", QueryOpts::default()).await;
    let error = match late {
        Ok(result) => common::drain(result).await.unwrap_err(),
        Err(e) => e,
    };
    assert!(error.to_string().contains("boom"), "{error}");

    let mut session = db.session().await.unwrap();
    session.execute("CREATE TEMPORARY TABLE scratch (a Int32)").await.unwrap();
    let inserted = batches(&mut *session, "INSERT INTO scratch VALUES (1), (2), (3)").await;
    assert!(matches!(inserted[..], [Batch::Affected(3)]), "{inserted:?}");
    let got = batches(&mut *session, "SELECT a FROM scratch ORDER BY a").await;
    assert!(matches!(&got[..], [Batch::Columns(_), Batch::Rows(a), Batch::Rows(b)] if a.len() == 2 && b.len() == 1));
    session.finish().await.unwrap();

    db.execute("DROP TABLE IF EXISTS sqv_bound").await.unwrap();
    db.execute("CREATE TABLE sqv_bound (a Int64, b Nullable(String)) ENGINE = MergeTree ORDER BY a").await.unwrap();
    let hostile = "O'Brien \\ \t\n\"x\"; DROP TABLE sqv_bound; -- é";
    let values = [Value::Int(1), Value::Text(hostile.into())];
    let holders: Vec<String> = (0..2).map(|i| D.placeholder(i + 1, &values[i])).collect();
    db.execute_bound(&format!("INSERT INTO sqv_bound VALUES ({})", holders.join(", ")), &values).await.unwrap();
    assert_eq!(all(&db, "SELECT b FROM sqv_bound").await[0][0], Value::Text(hostile.into()));
    db.execute("DROP TABLE sqv_bound").await.unwrap();

    common::designer(&db, Some("sqv_sample")).await;
    let base = options.clone();
    common::user_sign_in(&db, "sqv_sample", "sqv_sample.department", async |user, password| {
        let options = ClickHouseOptions { user: user.into(), password: Some(password.into()), ..base.clone() };
        let driver = ClickHouseDriver::connect(options, wait).await?;
        Ok(Box::new(driver) as Box<dyn Driver>)
    })
    .await;

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let started = Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.cancel(&token).await.unwrap();
    };
    let endless = "SELECT max(cityHash64(number)) FROM system.numbers";
    let work = async {
        match db.query(endless, opts).await {
            Ok(result) => common::drain(result).await.map(drop),
            Err(e) => Err(e),
        }
    };
    let (result, ()) = tokio::join!(work, stop);
    assert!(matches!(result, Err(DbError::Cancelled)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let running = "SELECT count() FROM system.processes WHERE query LIKE 'SELECT max(cityHash64%'";
    assert!(matches!(all(&db, running).await[0][0], Value::UInt(0)), "the server kept running it");

    let read_only = ClickHouseDriver::connect(ClickHouseOptions { read_only: true, ..options.clone() }, wait).await;
    let refused = read_only.unwrap().execute("CREATE TABLE nope (a Int32) ENGINE = Memory").await;
    assert!(matches!(refused, Err(DbError::Permission(_))), "{refused:?}");
    let wrong = ClickHouseOptions { password: Some("wrong".into()), ..options };
    assert!(matches!(ClickHouseDriver::connect(wrong, wait).await, Err(DbError::Auth(_))));
}
