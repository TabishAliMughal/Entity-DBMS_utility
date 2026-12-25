# Entity SQL Viewer

A fast, native, all-in-one database viewer and designer for Windows, written in Rust. It reproduces the feature set of MySQL Workbench for every major SQL engine (MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, CockroachDB, ClickHouse, DuckDB, Snowflake and wire-compatible services; NoSQL excluded), with a modern UI modelled on the Rusty Files file manager (screenshots in `docs/ui-reference/`) and live diagrams and usage charts.

Status: early development. The drivers, the connection layer (TLS, SSH tunnel, stored credentials) and import/export/dump work, and the app can connect, browse, run SQL, edit data, design tables, draw diagrams, chart usage and administer servers (see [Using the app](docs/app.md)). Pre-release builds (x64, unsigned; they need the Microsoft Visual C++ 2015-2022 Redistributable) are on the repository's Releases page. Snowflake, Redshift, Azure SQL, Turso and D1 are labelled "untested": they were never run against the real services. Oracle needs the free Oracle Instant Client; ODBC needs the database's own ODBC driver.

Licence: MIT.

Stack: Rust, GPUI + gpui-component, sqlx (MySQL, PostgreSQL, SQLite families), tiberius (SQL Server), oracle, duckdb, odbc-api and reqwest (ClickHouse, Snowflake, libSQL, D1), tokio, keyring, russh.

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
- [Diagram engine](docs/diagram.md) and [statistics and administration](docs/statistics.md): the libraries behind those tabs
- [Performance](docs/performance.md), [walk-through and accessibility](docs/walkthrough.md) and [releasing](docs/release.md)
- [PRD](docs/PRD.md): scope, features, Workbench parity table, UI spec, acceptance criteria
- [Architecture](docs/ARCHITECTURE.md): stack, workspace layout, driver trait, testing, packaging
- [Local setup](docs/LOCAL_SETUP.md): running the old Workbench against the local servers, dev prerequisites
- Build tasks: [TaskList.md](TaskList.md)
