# TaskList: Entity SQL Viewer

Status: [x] done, [ ] pending. This is the only task record (never put tasks or changelogs in README.md). One release: tasks are grouped by functional area in build order, with no phases.

## How to work this list
- Read `docs/PRD.md`, `docs/ARCHITECTURE.md` and the one task you are given. Do exactly that task; tick it `[x]` when "Done when" is met.
- Respect "Depends on". After each task update `docs/` and README (setup and usage only).
- Agent: a Rust specialist (backend-rust or closest); if none exists, ask before improvising.
- Temp files, logs and screenshots go to `F:\TrashCache` only. No credentials in git; use placeholders from `docs/LOCAL_SETUP.md`.
- UI follows `docs/PRD.md` section 7 and the screenshots in `docs/ui-reference/`.
- Ecosystem rules: `D:\persional\Entity\CLAUDE.md`. Docs are committed in the root repo, code in the project repo.

## Foundation
1. [x] Planning docs, UI reference screenshots. **Done when:** README, `docs/` and `docs/ui-reference/` exist.
2. [x] Toolchain: install rustup + MSVC Build Tools (+ aarch64 target); confirm which gpui and gpui-component git revisions Rusty Files uses, pin them and record in `docs/ARCHITECTURE.md`. **Done when:** `cargo --version` works and pins are recorded. **Depends on:** 1.
3. [x] Scaffold workspace (`core`, `drivers`, `drivers-extra`, `app`), MIT `LICENSE`, release profile, rustfmt/clippy config, `.gitignore`. **Done when:** `cargo build` succeeds. **Depends on:** 2.
4. [x] `docker/compose.yml` with the test instances from `docs/LOCAL_SETUP.md` and a start/stop script. **Done when:** `docker compose up` brings up all listed images. **Depends on:** 3.
5. [x] Sample schema fixtures per engine family (keys, FKs, composite keys, self reference, views, routines, 100k rows) and a loader script. **Done when:** loaded into local and docker servers and a SQLite and DuckDB file. **Depends on:** 4. _Local MySQL, PostgreSQL and SQL Server loaded 2026-12-24._
6. [x] Confirm SQL Server TCP port on this PC (OQ1) and enable TCP if needed; record in `docs/LOCAL_SETUP.md`. **Depends on:** 1. _Port 1433, TCP enabled by the user 2026-12-24._

## Core
7. [x] `core` models: `Engine`, `Dialect`, `Capabilities`, `ConnectionProfile` (Host/File/Http/Odbc), `Catalog`, `Table`, `Column`, `Index`, `ForeignKey`, `Value`, `DbError`, `SchemaChange`. **Done when:** unit tests pass. **Depends on:** 3.
8. [x] `Driver` trait and the conformance suite skeleton (runs per engine against the features its Capabilities claim). **Depends on:** 7.
9. [x] DDL rendering per dialect (`SchemaChange` to SQL) with golden-file tests for every engine family. **Depends on:** 7.
10. [x] Import/export engine: CSV, TSV, JSON, SQL INSERT, optional XLSX, dump/restore script runner. **Depends on:** 8.

## Drivers (one task per engine or family)
11. [x] MySQL family driver (`sqlx` mysql): connect, catalog, streamed query, execute, cancel, DDL fetch; flavour detection for MySQL, MariaDB, Percona, TiDB, Aurora/RDS. **Depends on:** 8, 5.
12. [x] PostgreSQL family driver (`sqlx` postgres): same surface; flavour detection for PostgreSQL, CockroachDB, YugabyteDB, Aurora/RDS PG, Redshift (catalog fallbacks). **Depends on:** 8, 5.
13. [x] SQL Server / Azure SQL driver (`tiberius`). **Depends on:** 8, 5, 6.
14. [x] SQLite driver (`sqlx` sqlite): file open/create/read-only, PRAGMA support, rebuild-based ALTER. **Depends on:** 8, 5.
15. [x] DuckDB driver (`duckdb`, in `drivers-extra`): file and in-memory, Parquet/CSV as tables. **Depends on:** 8, 5.
16. [x] Oracle driver (`oracle` crate, `spawn_blocking`; Instant Client error path); spike sibyl if the crate blocks. **Done when:** the "Oracle client folder" setting is passed to `InitParams::oracle_client_lib_dir`; empty falls back to the exe folder then PATH; a failed `oci.dll` load shows a clear message with the Instant Client download link and the rest of the app keeps working. **Depends on:** 8, 5.
17. [x] ClickHouse driver (HTTP, JSONCompact streaming; `clickhouse` crate for bulk insert). **Depends on:** 8, 5. _Plain HTTP for everything; the `clickhouse` crate is not used._
18. [ ] Snowflake driver (SQL REST API v2: key-pair JWT, OAuth/PAT; async statement polling and result partitions). **Depends on:** 8. _Built 2026-12-24, labelled untested: run against canned answers only, no Snowflake account._
19. [ ] libSQL/Turso driver (`libsql`) and Cloudflare D1 (REST). **Depends on:** 8. _Built 2026-12-24 without the `libsql` crate (plain Hrana over HTTP). libSQL server verified; D1 untested (canned answers only)._
20. [x] Generic ODBC driver (`odbc-api`): DSN/connection string, metadata-call catalog, reduced Capabilities. **Depends on:** 8, 5.
21. [x] Connection layer: TLS modes, SSH tunnel (russh), pooling, reconnect, timeouts, keyring storage, profile TOML store, recent files. **Done when:** connects through TLS and a tunnel on the server engines and opens SQLite/DuckDB files. **Depends on:** 11, 12, 13, 14.
22. [ ] Explain in each driver (JSON/XML/text plan parsed into a common plan tree). **Depends on:** 11, 12, 13, 14, 15, 16, 17, 18. _Built 2026-12-24 and verified on SQLite, DuckDB, libSQL, PostgreSQL, CockroachDB, MySQL, MariaDB, TiDB, SQL Server, ClickHouse and Oracle. Snowflake, D1 and Redshift untested (no account); YugabyteDB not rerun._
23. [ ] Stats queries per engine (sizes, row counts, index usage, top queries, server status, sessions, locks), returning "prerequisite missing" where needed. **Depends on:** 11, 12, 13, 14, 15, 16, 17, 18. _Queries built 2026-12-24 and run on MySQL, MariaDB, PostgreSQL, CockroachDB, SQL Server, Oracle and ClickHouse; Snowflake and Redshift never run, D1 untested; SQLite and DuckDB give only what their files hold._
24. [ ] Admin queries per engine with `has_users` (users/roles/privileges, variables, process list, kill, maintenance commands). **Depends on:** 11, 12, 13, 16, 17, 18. _Built 2026-12-24 and run on MySQL, MariaDB, PostgreSQL, CockroachDB, SQL Server, Oracle and ClickHouse; Snowflake never run._

## Diagram engine
25. [x] Diagram model from `Catalog` (tables, columns, edges, cardinality, inferred relations) and layered auto layout with grid fallback; 200 tables under 2 s. **Depends on:** 7.
26. [x] SVG writer and PNG export (resvg) from the scene model. **Depends on:** 25.
27. [x] Join-path finder and visual join query builder logic. **Depends on:** 25.

## App shell and UI
28. [x] App shell: window, theme system (dark first from the sampled tokens, then light), tab strip, nav bar, sidebar, status bar, inspector, command palette, settings storage, session restore. **Depends on:** 3, 1.
29. [x] Light theme (sampled values in `docs/PRD.md` 7.2), Mica background material option and accent choice (Windows colour, presets, custom). **Depends on:** 28.
30. [x] Home page (recent connections, database cards, recent items). **Depends on:** 28.
31. [x] Connection manager UI: engine picker, profile editor per connection type (host, file, HTTP/cloud, ODBC), TLS and SSH fields, test, groups, colour tags, Workbench `connections.xml` import. **Depends on:** 21, 28.
32. [x] Object browser tree with filter, context menus, object info panel, lazy loading; hides features by Capabilities. **Depends on:** 28, 31.
33. [x] Virtualised streaming results grid (copy, sort, filter, blob/text viewer). **Depends on:** 28, 8.
34. [x] SQL editor: tabs, highlight, autocomplete, format, run modes, cancel, history, snippets, transactions toolbar, multiple result sets. **Depends on:** 32, 33.
35. [x] Visual Explain view. **Depends on:** 22, 34.
36. [x] Editable data view: inline edit, batch apply/discard, paging, filter. **Depends on:** 33. _2026-12-25: edits are bound parameters (`Driver::execute_bound`), round trip checked on SQLite, DuckDB, libSQL, PostgreSQL, CockroachDB, YugabyteDB, MySQL, MariaDB, Percona, TiDB, SQL Server, ClickHouse, Oracle and ODBC; D1 and Snowflake requests against canned answers only. Edit, Show SQL and Apply checked in the release window on SQLite._
37. [x] Table designer with SQL preview and apply. **Depends on:** 9, 32. _2026-12-25: create with primary key, foreign key and index, reopen unchanged, widen a column and add/drop a check verified on SQLite, DuckDB, libSQL, PostgreSQL, CockroachDB, YugabyteDB, MySQL, MariaDB, Percona, TiDB (keeps no checks), SQL Server, Oracle and ClickHouse (no keys there). Redshift, Snowflake, Azure SQL, D1 and Turso cannot be run (no accounts, PRD OQ11). Partitioning, tablespace and other table options are typed text for new tables only._
38. [x] Database, view, routine, trigger, sequence and event editors. **Depends on:** 37.
39. [x] Import/export wizards UI and dump/restore UI. **Depends on:** 10, 32.
40. [x] ER diagram view: render, drag, zoom/pan/minimap, search/focus, notation toggle, save layout, export PNG/SVG. **Depends on:** 25, 26, 32.
41. [x] Join diagram / visual query builder view. **Depends on:** 27, 40.
42. [x] Data-structure views (table cards, schema size treemap). **Depends on:** 23, 40.
43. [x] Usage charts and dashboards (sizes, row counts, index usage, queries, live status, local history file). **Depends on:** 23, 28.
44. [ ] Admin UI: users and privileges, variables, process list, logs viewer, server info, maintenance actions. **Depends on:** 24, 32. _2026-12-25: create user, grant, sign in as that user, revoke and drop verified on PostgreSQL, CockroachDB, YugabyteDB, MySQL, MariaDB, Percona, TiDB, Oracle and ClickHouse (driver tests running the Admin tab statements). Open: SQL Server (the test container would not start; the local server takes Windows sign-in only and was not given test logins). Snowflake is untested (PRD OQ11)._
45. [ ] Should-haves: forward engineering and diagram/live sync, schema diff and DDL export, search data in all tables, local service start/stop, config file editor, update check. **Depends on:** 40, 37. _Built: diagram sync, schema diff and DDL export, search in all tables, update check, config file editor (clicked through on a scratch file 2026-12-25: open, edit, confirm, save with a `.bak`). Local service start/stop built behind `ServiceControl` (off by default in Settings), tested against a double; the window listed the SQL Server services and its confirmation was cancelled. Open: never run against a real service._

## Quality and release
46. [x] Run conformance and integration suites on every engine with a local or docker instance; fix defects. **Depends on:** 11, 12, 13, 14, 15, 16, 17, 20. _2026-12-25: pass on SQLite, DuckDB, libSQL, PostgreSQL, CockroachDB, YugabyteDB, MySQL, MariaDB, Percona, TiDB, SQL Server (local server, scratch database; the container would not start this run), ClickHouse, Oracle and ODBC. Cloud engines are task 47._
47. [ ] Label the Snowflake, Redshift, Azure SQL, Turso and D1 connections "untested" in the app and docs (no trial accounts, user 2026-12-23); run the opt-in cloud tests for Aurora/RDS only, with the user's test account, and fix defects. **Depends on:** 18, 19, 46.
48. [ ] Performance pass: startup, memory, 1M-row stream, 200-table diagram; record in `docs/performance.md`. **Depends on:** 34, 40, 43. _2026-12-25: recorded in `docs/performance.md`. Within target: cold start (median 378 ms), idle memory, 1M-row memory and CSV export (3.1 s), autocomplete, 5,000-table SQLite catalog read. A 5,000-table PostgreSQL schema went from 55.9 s to 2.4 s (debug build). Open: the 1 s target for opening 5,000 tables in the window (SQLite 0.7 to 1.9 s, PostgreSQL 2.4 s); diagram frame rate (60 fps) not measured. Later on 2026-12-25, release window, SQLite: 0.46 to 0.74 s warm (8 runs); over 4 s for the first opens after a build. PostgreSQL not re-timed._
49. [ ] Feature walk-through against the PRD acceptance criteria, parity table and engine matrix; screenshots in `docs/`. **Depends on:** 45, 46. _2026-12-25: `docs/walkthrough.md` with screenshots; fixed a query tab that could not take a connection, lost keyboard focus after switching or opening tabs, many tabs pushing the window buttons off, and "NULL" shown as the type of an SQLite expression. Open: server engines and file import/export were not repeated in the window (covered by tests); PRD items in task 54._
50. [ ] Accessibility, DPI and error-path review (bad credentials, lost connection, huge values, missing Instant Client). **Depends on:** 49. _2026-12-25: error paths, huge values, keyboard focus, contrast and UI Automation names checked (`docs/walkthrough.md`). Open: scaling above 100%, mixed-DPI monitors, high contrast and larger text need Windows display settings changed; no screen reader run. Home cards, colour circles and accent swatches are now buttons with names, reachable by Tab._
51. [ ] Packaging: release build x64 and ARM64, Inno Setup installer, portable zip, app icon from `Branding/`. **Depends on:** 49. _2026-12-25: CI builds x64 and ARM64; the published x64 installer and zip were packed from the CI build, and the installer was installed, started and uninstalled. Open: ARM64 has never run on a device; the CI artifacts lacked the installer (path fixed in `tools/package.ps1`, not yet run in CI)._
52. [ ] CI (fmt, clippy, tests with service containers, build artifacts) and `docs/release.md`. **Depends on:** 51. _CI passed on 2026-12-25 (fmt, clippy, tests on Windows, PostgreSQL and MySQL containers, x64 and ARM64 builds); `docs/release.md` written. Open: one CI run showing the installer in the artifacts._
53. [ ] Publish the first release (version YY.MM.DD). **Depends on:** 52. _2026-12-25: `v26.12.24` published as a pre-release (unsigned, x64; installer, portable zip, checksums). The repository is private, so only people with access see it. Open: full release once 49 to 52 are done._
54. [x] PRD items found missing by the walk-through: drag tabs, split panes, single instance, logs folder link, connection URL paste/import, Markdown export, diagram print to PDF. **Done when:** each is built and tried in the window, or dropped from `docs/PRD.md` by the user. **Depends on:** 49. _2026-12-25: all seven built and tried in the debug window (tab drag with mouse messages posted to the window)._
55. [ ] (user, 2026-12-28 "i want the glass UI look for all native windows applications too"; root task 197) Glass look: Mica backdrop in light and dark, layered translucent chrome, short transitions, fallbacks for transparency off, high contrast, reduced motion and Windows 10. **Done when:** screenshots of the main screens and each fallback, tests pass, text stays readable, grids stay solid.
56. [ ] (root 205, 208) PostgreSQL tree shows nothing for an empty default database; list every database of a PostgreSQL or SQL Server connection, each opening to schemas and tables. **Done when:** tried in the window on a scratch server.
57. [ ] (root 206) Active/inactive connections, grid redesign, insert row and Save in one transaction, row numbers and row menu, Begin/Commit/Rollback, streaming rows with Cancel, row limiter as in Workbench.
58. [ ] (root 209) DDL actions from the tree with preview and confirmation; Design Table index and foreign key sections (reproduce "not available" first).
59. [ ] (root 210, 212) Configurable most-used context menus, tab context menu, sidebar width kept, Format (reproduce "not working" first), merged title and menu bar with tabs in the query pane, tree auto-collapse.
60. [ ] (root 212, docs/ideas/sqlviewer-feature-gap.md) Guard for UPDATE or DELETE without WHERE and DROP on production connections; the rest of that backlog afterwards (root 211).
