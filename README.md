# Entity SQL Viewer

A fast, native, all-in-one database viewer and designer for Windows, written in Rust. It reproduces the feature set of MySQL Workbench for every major SQL engine (MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, CockroachDB, ClickHouse, DuckDB, Snowflake and wire-compatible services; NoSQL excluded), with a modern UI modelled on the Rusty Files file manager (screenshots in `docs/ui-reference/`) and live diagrams and usage charts.

Status: early development. The drivers for SQLite, DuckDB, the MySQL family, the PostgreSQL family and SQL Server, the connection layer (TLS, SSH tunnel, stored credentials) and import/export/dump work, and the app can connect to them, browse objects and run SQL (see [Using the app](docs/app.md)). Designers, diagrams, charts and the other engines are not built yet. Snowflake, Redshift, Azure SQL, Turso and D1 connections will be labelled "untested".

Licence: MIT.

Stack: Rust, GPUI + gpui-component, sqlx (MySQL, PostgreSQL, SQLite families), tiberius (SQL Server), oracle, duckdb, libsql, odbc-api and reqwest (HTTP engines), tokio, keyring, russh.

## Build and test
Needs Rust stable (MSVC) and Visual Studio 2022 C++ tools. GPUI and the bundled DuckDB are large: the first build takes a long time and several GB, so you may want `CARGO_TARGET_DIR` on a roomy drive.
```
cargo run                       # the app
cargo test
cargo clippy --all-targets -- -D warnings
```
Test servers (Docker), sample data and DDL checks are described in [Local setup](docs/LOCAL_SETUP.md).

## Docs
- [Using the app](docs/app.md): connections, editor, shortcuts, where data is kept
- [PRD](docs/PRD.md): scope, features, Workbench parity table, UI spec, acceptance criteria
- [Architecture](docs/ARCHITECTURE.md): stack, workspace layout, driver trait, testing, packaging
- [Local setup](docs/LOCAL_SETUP.md): running the old Workbench against the local servers, dev prerequisites
- Build tasks: [TaskList.md](TaskList.md)
