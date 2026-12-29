//! One change script per dialect, compared with `tests/golden/<dialect>.sql`.
//! Run with `SQV_BLESS=1` to rewrite the files, then review the diff.

use dbms_core::{ddl, *};

fn column(name: &str, data_type: &str, nullable: bool) -> Column {
    Column { name: name.into(), data_type: data_type.into(), nullable, ..Default::default() }
}

fn index_column(name: &str, descending: bool) -> IndexColumn {
    IndexColumn { name: name.into(), descending }
}

/// Applied in order to an empty schema.
fn script(d: Dialect) -> Vec<SchemaChange> {
    use Dialect::*;
    let (int, short, long) = match d {
        Oracle => ("NUMBER(10)", "VARCHAR2(80)", "VARCHAR2(200)"),
        ClickHouse => ("Int32", "String", "FixedString(200)"),
        _ => ("INT", "VARCHAR(80)", "VARCHAR(200)"),
    };
    // SQLite only auto-increments an INTEGER primary key; DuckDB and ClickHouse cannot.
    let auto = !matches!(d, DuckDb | ClickHouse);
    let relations = d != ClickHouse;
    let indexes = !matches!(d, Redshift | ClickHouse | Snowflake);
    let comments = !matches!(d, Sqlite | Ansi);
    let schema = match d {
        Sqlite => Some("main".to_owned()),
        Oracle => None,
        _ => Some("shop".to_owned()),
    };

    let customer = Table {
        schema: schema.clone(),
        name: "customer".into(),
        columns: vec![
            Column { auto_increment: auto, ..column("id", int, false) },
            Column {
                default: Some("'n/a'".into()),
                comment: comments.then(|| "Customer's name".into()),
                ..column("name", short, false)
            },
            column("referrer_id", int, true),
        ],
        primary_key: vec!["id".into()],
        primary_key_name: Some("pk_customer".into()),
        indexes: if indexes {
            vec![Index {
                name: "ix_customer_name".into(),
                columns: vec![index_column("name", false), index_column("id", true)],
                unique: true,
                ..Default::default()
            }]
        } else {
            Vec::new()
        },
        foreign_keys: if relations {
            vec![ForeignKey {
                name: "fk_customer_referrer".into(),
                columns: vec!["referrer_id".into()],
                ref_schema: schema.clone(),
                ref_table: "customer".into(),
                ref_columns: vec!["id".into()],
                ..Default::default()
            }]
        } else {
            Vec::new()
        },
        ..Default::default()
    };
    let orders = Table {
        schema: schema.clone(),
        name: "order line".into(),
        columns: vec![column("order_id", int, false), column("line", int, false), column("customer_id", int, true)],
        primary_key: vec!["order_id".into(), "line".into()],
        checks: if matches!(d, ClickHouse | Snowflake | Redshift) {
            Vec::new()
        } else {
            vec![format!("{} > 0", d.quote("line"))]
        },
        ..Default::default()
    };
    let fk = ForeignKey {
        name: "fk_line_customer".into(),
        columns: vec!["customer_id".into()],
        ref_schema: schema.clone(),
        ref_table: "customer".into(),
        ref_columns: vec!["id".into()],
        on_delete: if matches!(d, DuckDb) { FkAction::Restrict } else { FkAction::Cascade },
        ..Default::default()
    };
    let by_customer = Index {
        name: "ix_line_customer".into(),
        columns: vec![index_column("customer_id", false)],
        ..Default::default()
    };
    let alter =
        |table: &Table, actions: Vec<TableAction>| SchemaChange::AlterTable { table: Box::new(table.clone()), actions };

    let mut changes = Vec::new();
    if !matches!(d, Sqlite | Oracle) {
        changes.push(SchemaChange::CreateSchema("shop".into()));
    }
    changes.push(SchemaChange::CreateTable(Box::new(customer.clone())));
    changes.push(SchemaChange::CreateTable(Box::new(orders.clone())));
    // One action group per change so that a dialect's unsupported action does not hide the others.
    changes.push(alter(&customer, vec![TableAction::AddColumn(column("email", short, true))]));
    let mut current = customer.clone();
    current.columns.push(column("email", short, true));
    let mut email = column("email", long, true);
    changes.push(alter(&current, vec![TableAction::AlterColumn(email.clone())]));
    current.columns[3] = email.clone();
    email.nullable = false;
    email.default = Some("'x'".into());
    changes.push(alter(&current, vec![TableAction::AlterColumn(email.clone())]));
    current.columns[3] = email;
    changes.push(alter(&current, vec![TableAction::RenameColumn { from: "email".into(), to: "mail".into() }]));
    current.columns[3].name = "mail".into();
    changes.push(alter(&current, vec![TableAction::DropColumn("mail".into())]));
    changes.push(alter(&orders, vec![TableAction::AddIndex(by_customer.clone())]));
    let mut current = orders.clone();
    current.indexes.push(by_customer);
    changes.push(alter(&current, vec![TableAction::AddForeignKey(fk.clone())]));
    current.foreign_keys.push(fk);
    changes.push(alter(&current, vec![TableAction::DropForeignKey("fk_line_customer".into())]));
    current.foreign_keys.clear();
    changes.push(alter(&current, vec![TableAction::DropIndex("ix_line_customer".into())]));
    current.indexes.clear();
    changes.push(alter(&current, vec![TableAction::RenameTable("order_line".into())]));
    changes.push(SchemaChange::CreateView {
        schema: schema.clone(),
        name: "customer_names".into(),
        query: format!("SELECT {} FROM {}", d.quote("name"), d.qualify(schema.as_deref(), "customer")),
    });
    changes.push(SchemaChange::DropView { schema: schema.clone(), name: "customer_names".into() });
    changes.push(SchemaChange::DropTable { schema: schema.clone(), name: "order_line".into() });
    changes.push(SchemaChange::DropTable { schema, name: "customer".into() });
    if !matches!(d, Sqlite | Oracle) {
        changes.push(SchemaChange::DropSchema("shop".into()));
    }
    changes
}

#[test]
fn golden_files() {
    use Dialect::*;
    let bless = std::env::var_os("SQV_BLESS").is_some();
    for d in [MySql, Postgres, Redshift, MsSql, Sqlite, DuckDb, Oracle, ClickHouse, Snowflake, Ansi] {
        let mut out = String::new();
        for change in script(d) {
            match ddl::render(d, &change) {
                Ok(statements) => statements.iter().for_each(|s| out.push_str(&format!("{s};\n"))),
                Err(e) => out.push_str(&format!("-- {e}\n")),
            }
            out.push('\n');
        }
        let path = format!("{}/tests/golden/{}.sql", env!("CARGO_MANIFEST_DIR"), format!("{d:?}").to_lowercase());
        if bless {
            std::fs::write(&path, &out).unwrap();
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_default().replace("\r\n", "\n");
        assert_eq!(out, expected, "{path} differs");
    }
}

#[test]
fn hostile_names_stay_quoted() {
    let change = SchemaChange::DropTable { schema: None, name: "a`; DROP TABLE b; --".into() };
    let sql = ddl::render(Dialect::MySql, &change).unwrap();
    assert_eq!(sql, ["DROP TABLE `a``; DROP TABLE b; --`"]);
}

#[test]
fn sqlite_rebuild_refuses_to_drop_a_column_in_use() {
    let table = Table {
        name: "t".into(),
        columns: vec![column("a", "INT", true)],
        primary_key: vec!["a".into()],
        ..Default::default()
    };
    let change =
        SchemaChange::AlterTable { table: Box::new(table), actions: vec![TableAction::DropColumn("a".into())] };
    assert!(ddl::render(Dialect::Sqlite, &change).is_err());
}

#[test]
fn duckdb_recreates_indexes_around_a_column_change() {
    let table = Table {
        name: "t".into(),
        columns: vec![column("a", "INT", true)],
        indexes: vec![Index { name: "i".into(), columns: vec![index_column("a", false)], ..Default::default() }],
        ..Default::default()
    };
    let actions = vec![TableAction::RenameColumn { from: "a".into(), to: "b".into() }];
    let sql = ddl::render(Dialect::DuckDb, &SchemaChange::AlterTable { table: Box::new(table), actions }).unwrap();
    assert_eq!(
        sql,
        [r#"DROP INDEX "i""#, r#"ALTER TABLE "t" RENAME COLUMN "a" TO "b""#, r#"CREATE INDEX "i" ON "t" ("b")"#]
    );
}
