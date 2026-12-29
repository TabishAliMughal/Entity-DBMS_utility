#![allow(dead_code)]

use std::future::poll_fn;
use std::path::PathBuf;

use dbms_core::*;
use dbms_drivers::admin::{UserAction, user_sql};

/// A scratch file; `SQV_TEST_DIR` chooses the folder.
pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::var_os("SQV_TEST_DIR").map_or_else(|| env!("CARGO_TARGET_TMPDIR").into(), PathBuf::from);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("sqv-{}-{name}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

pub async fn drain(mut result: QueryResult) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        rows.extend(chunk?);
    }
    Ok(rows)
}

pub async fn all(driver: &dyn Driver, sql: &str) -> Vec<Row> {
    drain(driver.query(sql, QueryOpts::default()).await.unwrap()).await.unwrap()
}

pub async fn count(driver: &dyn Driver, sql: &str) -> i64 {
    match all(driver, sql).await[0][0] {
        Value::Int(n) => n,
        ref other => panic!("not a count: {other:?}"),
    }
}

pub fn table<'a>(catalog: &'a Catalog, name: &str) -> &'a Table {
    catalog
        .schemas
        .iter()
        .flat_map(|s| &s.tables)
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| panic!("no table {name}"))
}

/// Everything a session query sends, in chunks of two rows.
pub async fn batches(session: &mut dyn Session, sql: &str) -> Vec<Batch> {
    let (out, mut incoming) = tokio::sync::mpsc::channel(1);
    let opts = QueryOpts { chunk_rows: 2, ..Default::default() };
    let collect = async {
        let mut got = Vec::new();
        while let Some(batch) = incoming.recv().await {
            got.push(batch);
        }
        got
    };
    let (result, got) = tokio::join!(session.query(sql, opts, out), collect);
    result.unwrap();
    got
}

/// Writes awkward values with the data editor's own statements, then finds the row again by every
/// value read back, so that each one survives being bound both ways. Makes and drops `sqv_bound`.
pub async fn bound_edits(driver: &dyn Driver) {
    let d = driver.kind().dialect();
    let types = match d {
        Dialect::MySql => ["int", "varchar(200)", "decimal(20,2)", "datetime", "varbinary(20)"],
        Dialect::Postgres | Dialect::Redshift => ["int", "varchar(200)", "numeric(20,2)", "timestamp", "bytea"],
        Dialect::MsSql | Dialect::Ansi => ["int", "nvarchar(200)", "decimal(20,2)", "datetime2", "varbinary(20)"],
        Dialect::Oracle => ["NUMBER(10)", "VARCHAR2(200 CHAR)", "NUMBER(20,2)", "TIMESTAMP", "RAW(20)"],
        _ => ["INTEGER", "VARCHAR", "DECIMAL(20,2)", "TIMESTAMP", "BLOB"],
    };
    let name = if d == Dialect::Oracle { "SQV_BOUND" } else { "sqv_bound" };
    let table = d.quote(name);
    let _ = driver.execute(&format!("DROP TABLE {table}")).await;
    let fields: Vec<String> = ["id", "name", "price", "at", "data"]
        .iter()
        .zip(types)
        .map(|(field, kind)| {
            let field = if d == Dialect::Oracle { field.to_uppercase() } else { (*field).to_owned() };
            // `at` is a reserved word in places.
            format!("{} {kind}", d.quote(&field))
        })
        .collect();
    driver.execute(&format!("CREATE TABLE {table} ({})", fields.join(", "))).await.unwrap();
    let catalog = driver.catalog(&Scope::default()).await.unwrap();
    let columns = self::table(&catalog, name).columns.clone();
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();

    let hostile = "O'Brien \\ \"x\"; DROP TABLE sqv_bound; -- ? $1 %s é日";
    let cells: Vec<edit::Cell> = [
        Value::Int(1),
        Value::Text(hostile.into()),
        Value::Decimal("1234.50".into()),
        Value::Text("2024-02-03 04:05:06".into()),
        Value::Bytes(vec![0, 39, 92, 255]),
    ]
    .map(Some)
    .into();
    let values: Vec<(&str, &edit::Cell)> = names.iter().copied().zip(&cells).collect();
    let run = async |statement: edit::Statement| {
        let done = driver.execute_bound(&statement.sql, &statement.params).await;
        done.unwrap_or_else(|e| panic!("{}: {e}", statement.sql)).rows_affected
    };
    run(edit::insert(d, &table, &columns, &values)).await;
    let read = async || all(driver, &format!("SELECT * FROM {table}")).await;
    let row = read().await.remove(0);
    assert_eq!(row[1], Value::Text(hostile.into()));
    assert_eq!(row[4], Value::Bytes(vec![0, 39, 92, 255]));

    let key: Vec<(&str, &Value)> = names.iter().copied().zip(&row).collect();
    let changed = Some(Value::Text("changed".into()));
    let null = Some(Value::Null);
    let set = [(names[1], &changed), (names[4], &null)];
    assert_eq!(run(edit::update(d, &table, &columns, &set, &key)).await, 1);
    let row = read().await.remove(0);
    assert_eq!((&row[1], &row[4]), (&Value::Text("changed".into()), &Value::Null));
    let key: Vec<(&str, &Value)> = names.iter().copied().zip(&row).collect();
    assert_eq!(run(edit::delete(d, &table, &columns, &key)).await, 1);
    assert!(read().await.is_empty());

    // A value too long for its column is refused, not cut.
    let long = Some(Value::Text("x".repeat(201)));
    let statement = edit::insert(d, &table, &columns, &[(names[1], &long)]);
    let refused = driver.execute_bound(&statement.sql, &statement.params).await;
    // SQLite and DuckDB do not limit a VARCHAR.
    assert_eq!(refused.is_err(), !matches!(d, Dialect::Sqlite | Dialect::DuckDb), "{refused:?}");
    driver.execute(&format!("DROP TABLE {table}")).await.unwrap();
}

/// Creates two related tables the way the table designer does, reads them back, creates the child
/// again from what was read, and alters it. `schema` is what the designer has selected.
pub async fn designer(driver: &dyn Driver, schema: Option<&str>) {
    let d = driver.kind().dialect();
    let (int, wide, short, long) = match d {
        Dialect::Oracle => ("NUMBER(10)", "NUMBER(19)", "VARCHAR2(20)", "VARCHAR2(40)"),
        Dialect::ClickHouse => ("Int32", "Int64", "String", "String"),
        _ => ("int", "bigint", "varchar(20)", "varchar(40)"),
    };
    // ClickHouse enforces no keys and its indexes are another thing.
    let keys = d != Dialect::ClickHouse;
    let column = |name: &str, data_type: &str, nullable| Column {
        name: name.into(),
        data_type: data_type.into(),
        nullable,
        ..Default::default()
    };
    let apply = async |change: SchemaChange| {
        let statements = driver.render_ddl(&change).unwrap_or_else(|e| panic!("{change:?}: {e}"));
        driver.apply(&statements).await.unwrap_or_else(|e| panic!("{statements:?}: {e}"));
    };
    let drop = async || {
        for name in ["sqv_child", "sqv_parent"] {
            let _ = driver.execute(&format!("DROP TABLE {}", d.qualify(schema, name))).await;
        }
    };
    let read = async || {
        let scope = Scope { database: None, schema: schema.map(str::to_owned) };
        let catalog = driver.catalog(&scope).await.unwrap();
        self::table(&catalog, "sqv_child").clone()
    };
    drop().await;

    let parent = Table {
        schema: schema.map(str::to_owned),
        name: "sqv_parent".into(),
        columns: vec![column("id", int, false)],
        primary_key: vec!["id".into()],
        ..Default::default()
    };
    apply(SchemaChange::CreateTable(Box::new(parent))).await;
    let mut child = Table {
        schema: schema.map(str::to_owned),
        name: "sqv_child".into(),
        columns: vec![
            column("id", int, false),
            column("parent_id", int, true),
            column("amount", int, true),
            column("note", short, true),
        ],
        primary_key: vec!["id".into()],
        ..Default::default()
    };
    if keys {
        child.indexes = vec![Index {
            name: "ix_sqv_child".into(),
            columns: vec![IndexColumn { name: "parent_id".into(), descending: false }],
            ..Default::default()
        }];
        child.foreign_keys = vec![ForeignKey {
            name: "fk_sqv_child".into(),
            columns: vec!["parent_id".into()],
            ref_schema: schema.map(str::to_owned),
            ref_table: "sqv_parent".into(),
            ref_columns: vec!["id".into()],
            ..Default::default()
        }];
    }
    apply(SchemaChange::CreateTable(Box::new(child.clone()))).await;

    let found = read().await;
    let names = |t: &Table| t.columns.iter().map(|c| (c.name.clone(), c.nullable)).collect::<Vec<_>>();
    assert_eq!(names(&found), names(&child));
    assert_eq!(found.primary_key, child.primary_key);
    if keys {
        let key = found.foreign_keys.iter().find(|k| k.ref_table == "sqv_parent").expect("the foreign key");
        // DuckDB names constraints itself.
        assert!(key.name == "fk_sqv_child" || d == Dialect::DuckDb, "{}", key.name);
        assert_eq!((&key.columns, &key.ref_columns), (&vec!["parent_id".to_owned()], &vec!["id".to_owned()]));
        assert_eq!(key.ref_table, "sqv_parent");
        let index = found.indexes.iter().find(|i| i.name == "ix_sqv_child").expect("the index");
        assert_eq!(index.columns, child.indexes[0].columns);
    }

    // What was read makes the same table again, so reopening and saving changes nothing.
    driver.execute(&format!("DROP TABLE {}", d.qualify(schema, "sqv_child"))).await.unwrap();
    apply(SchemaChange::CreateTable(Box::new(found.clone()))).await;
    let again = read().await;
    let shape = |t: &Table| (t.columns.clone(), t.primary_key.clone(), t.indexes.clone(), t.foreign_keys.clone());
    assert_eq!(shape(&again), shape(&found));
    assert_eq!(edit::table_diff(&found, &again, &[]), []);

    let mut wider = again.clone();
    wider.columns[2].data_type = wide.into();
    wider.columns[3].data_type = long.into();
    // TiDB accepts a check and forgets it unless the server is set to keep them.
    let checked = matches!(d, Dialect::MySql | Dialect::Postgres | Dialect::MsSql | Dialect::Oracle | Dialect::Sqlite)
        && driver.kind() != Engine::TiDb;
    if checked {
        wider.checks.push(format!("{} > 0", d.quote("amount")));
    }
    let actions = edit::table_diff(&again, &wider, &[]);
    apply(SchemaChange::AlterTable { table: Box::new(again), actions }).await;
    let altered = read().await;
    // CockroachDB's `int` is already 64 bits, so there the text column is the one that changes.
    let widened = if driver.kind() == Engine::CockroachDb { 3 } else { 2 };
    assert_ne!(altered.columns[widened].data_type, found.columns[widened].data_type, "{:?}", altered.columns);
    if checked {
        assert_eq!(altered.checks.len(), 1, "{:?}", altered.checks);
        let mut without = altered.clone();
        without.checks.clear();
        let actions = edit::table_diff(&altered, &without, &[]);
        apply(SchemaChange::AlterTable { table: Box::new(altered), actions }).await;
        assert_eq!(read().await.checks, Vec::<String>::new());
    }
    drop().await;
}

/// The Admin tab's statements: makes a user, lets it read one schema, signs in as it, takes the
/// right away and drops it. `table` is a sample table of `schema`, written as SQL.
pub async fn user_sign_in(
    admin: &dyn Driver,
    schema: &str,
    table: &str,
    connect: impl AsyncFn(&str, &str) -> Result<Box<dyn Driver>>,
) {
    let engine = admin.kind();
    let (user, password) = ("sqv_reader", "Sqv-Test-7x9!qLm");
    let statements = |action| user_sql(engine, action, user, password, schema);
    let run = async |action| {
        for statement in statements(action) {
            admin.execute(&statement).await.unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
    };
    for statement in statements(UserAction::Drop) {
        let _ = admin.execute(&statement).await;
    }
    run(UserAction::Create).await;
    run(UserAction::Read).await;
    {
        let reader = connect(user, password).await.unwrap_or_else(|e| panic!("sign in: {e}"));
        let count = format!("SELECT COUNT(*) FROM {table}");
        assert!(!all(reader.as_ref(), &count).await.is_empty());
        assert!(reader.execute(&format!("DELETE FROM {table}")).await.is_err(), "read only means read only");
    }
    let users = admin.admin().await.unwrap().users().await.unwrap();
    let listed = |v: &Value| matches!(v, Value::Text(name) if name.eq_ignore_ascii_case(user));
    assert!(users.rows.iter().any(|r| r.iter().any(listed)), "not listed");
    run(UserAction::Revoke).await;
    // The server may take a moment to see the closed connection.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    run(UserAction::Drop).await;
}

/// The data grid's Save: all or nothing on its own, and a savepoint inside the user's
/// transaction. Makes and drops `sqv_grid`.
pub async fn grid_save(driver: &dyn Driver) {
    let d = driver.kind().dialect();
    let _ = driver.execute("DROP TABLE sqv_grid").await;
    driver.execute("CREATE TABLE sqv_grid (id int NOT NULL PRIMARY KEY, name varchar(50))").await.unwrap();
    let catalog = driver.catalog(&Scope::default()).await.unwrap();
    let columns = table(&catalog, "sqv_grid").columns.clone();
    let insert = |id: i64, name: &str| {
        let (id, name) = (Some(Value::Int(id)), Some(Value::Text(name.into())));
        edit::insert(d, "sqv_grid", &columns, &[("id", &id), ("name", &name)])
    };
    let rows = async || all(driver, "SELECT id FROM sqv_grid ORDER BY id").await.len();

    let mut session = driver.session().await.unwrap();
    edit::save(session.as_mut(), d, &[insert(1, "a"), insert(2, "b")], false).await.unwrap();
    assert_eq!(rows().await, 2);
    let failed = edit::save(session.as_mut(), d, &[insert(3, "c"), insert(1, "again")], false).await;
    assert_eq!(failed.unwrap_err().0, 1);
    assert_eq!(rows().await, 2, "a failed save leaves nothing behind");
    let (id, name) = (Value::Int(99), Some(Value::Text("x".into())));
    let gone = edit::update(d, "sqv_grid", &columns, &[("name", &name)], &[("id", &id)]);
    assert!(edit::save(session.as_mut(), d, &[gone], false).await.is_err());

    session.execute(edit::begin(d).unwrap()).await.unwrap();
    edit::save(session.as_mut(), d, &[insert(4, "d")], true).await.unwrap();
    // DuckDB has no savepoints, and PostgreSQL needs one to go on after an error.
    if d != Dialect::DuckDb {
        assert!(edit::save(session.as_mut(), d, &[insert(5, "e"), insert(4, "again")], true).await.is_err());
        let held = batches(session.as_mut(), "SELECT id FROM sqv_grid").await;
        let held: usize = held.iter().map(|b| if let Batch::Rows(r) = b { r.len() } else { 0 }).sum();
        assert_eq!(held, 3, "the user's transaction keeps what was saved before the failure");
    }
    session.execute("ROLLBACK").await.unwrap();
    assert_eq!(rows().await, 2, "nothing was committed for the user");
    session.finish().await.unwrap();
    driver.execute("DROP TABLE sqv_grid").await.unwrap();
}

/// The object tree's create, rename, truncate and drop, run for real on a table of its own.
pub async fn tree_actions(driver: &dyn Driver, schema: Option<&str>) {
    use dbms_core::actions::{Action, Object, statement};
    let d = driver.kind().dialect();
    let run = async |action, object, name: &str, new: &str| {
        let sql = statement(d, action, object, schema, name, new).unwrap();
        driver.execute(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    for name in ["sqv_tree", "sqv_tree2"] {
        let _ = driver.execute(&format!("DROP TABLE {}", d.qualify(schema, name))).await;
    }
    driver.execute(&format!("CREATE TABLE {} (id int)", d.qualify(schema, "sqv_tree"))).await.unwrap();
    run(Action::Truncate, Object::Table, "sqv_tree", "").await;
    run(Action::Rename, Object::Table, "sqv_tree", "sqv_tree2").await;
    run(Action::Drop, Object::Table, "sqv_tree2", "").await;
    if statement(d, Action::Create, Object::Schema, None, "sqv_tree_schema", "").is_ok() {
        for (action, sql_name) in [(Action::Create, "sqv_tree_schema"), (Action::Drop, "sqv_tree_schema")] {
            let sql = statement(d, action, Object::Schema, None, sql_name, "").unwrap();
            driver.execute(&sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
}
