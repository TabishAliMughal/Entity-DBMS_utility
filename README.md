# Entity SQL Viewer

A fast, native, all-in-one database viewer and designer for Windows, written in Rust. It reproduces the feature set of MySQL Workbench for every major SQL engine (MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, CockroachDB, ClickHouse, DuckDB, Snowflake and wire-compatible services; NoSQL excluded), with a modern UI modelled on the Rusty Files file manager (screenshots in `docs/ui-reference/`) and live diagrams and usage charts.

Status: planning. No code exists yet.

Licence: MIT.

Stack (planned): Rust, GPUI + gpui-component, sqlx (MySQL, PostgreSQL, SQLite families), tiberius (SQL Server), oracle, duckdb, libsql, odbc-api and reqwest (HTTP engines), tokio, keyring, russh.

## Docs
- [PRD](docs/PRD.md): scope, features, Workbench parity table, UI spec, acceptance criteria
- [Architecture](docs/ARCHITECTURE.md): stack, workspace layout, driver trait, testing, packaging
- [Local setup](docs/LOCAL_SETUP.md): running the old Workbench against the local servers, dev prerequisites
- Build tasks: [TaskList.md](TaskList.md)
