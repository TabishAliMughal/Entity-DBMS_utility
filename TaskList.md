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
61. [ ] (root 213) Engine mark at the right of every connection and database entry. Built as original two-letter marks (docs/app.md says why); seen in dark theme only.
62. [ ] (root 214) Temporary freezes and suspected leak. Measured: memory flat over 26 connect/open/query/close cycles; a stalled server and a locked catalog leave the window answering; filtering 1.5M rows blocked it about 1.5 s a keystroke (fixed). **Done when:** the 1-2 minute freeze is reproduced or the watchdog log from the user's machine shows its cause, and it is gone.
63. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G3 Editor safety guard (S). Done when: production mark per connection; UPDATE/DELETE without WHERE, DROP and TRUNCATE ask first; tested on the statement splitter.
64. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G4 Explain Analyze (M). Done when: actual rows and time shown for PG, My, MariaDB, MS, Ora, DuckDB; writes run inside a rolled-back transaction or are refused.
65. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G7 Editable query results (M, after 206). Done when: a single-table SELECT with its key is editable and saved per engine; others say why not.
66. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G6 Multi-cell selection and paging (M). Done when: range select, copy, block paste, clone row, page size, last page and total count work in the window.
67. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G9 Foreign key navigation (M). Done when: a cell opens referenced and referencing rows, composite keys included.
68. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G8 Record view and transpose (M). Done when: a row is read and edited as a form; transpose toggles.
69. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G17 Cell editors and viewers (M). Done when: pretty JSON/XML, hex, date picker, boolean and enum dropdowns.
70. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G18 Server-side filter and sort (M). Done when: per-column filters and "filter by value" produce parameterised SQL.
71. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G16 Column hide, reorder, freeze (M). Done when: layout is remembered per table.
72. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G12 Global object and source search (M). Done when: finds names and routine/view text in unexpanded schemas, per engine.
73. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G10 All object types in the tree (M, after 208). Done when: triggers, events, types, domains, extensions, synonyms, packages, materialized views and users appear per engine with DDL.
74. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G13 Smarter autocomplete (M). Done when: unexpanded schemas, FK join conditions, column lists, snippets and signatures complete within 50 ms.
75. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G14 Server messages and all result sets (M). Done when: notices, PRINT, warnings and DBMS_OUTPUT show; a procedure returning two sets shows both.
76. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G15 Query parameters (M). Done when: :name, ?, $n prompt and bind as parameters.
77. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G5 Editor appearance settings (S). Done when: font, size, zoom, wrap and tab width persist.
78. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G11 Import improvements (M). Done when: XLSX, new table from file, delimiter/encoding, upsert/replace on every writable engine.
79. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G20 Export improvements (M). Done when: HTML, XML, Parquet, column choice, CSV options and multi-table export.
80. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G21 Dump and restore for every engine (L). Done when: MS, Ora, CH and DuckDB round trip a scratch schema with equal row counts; object selection and gzip.
81. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G28 Native backup and restore (L). Done when: pg_dump/pg_restore, mysqldump, BACKUP/RESTORE, Data Pump, VACUUM INTO, EXPORT DATABASE run with progress; missing tools are explained; none bundled.
82. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G2 Copy data between connections (L). Done when: tables copy across SQLite, PG, My, MS with a type-mapping preview and matching checksums.
83. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G1 Data compare and sync (L, after G2). Done when: inserts, updates and deletes are previewed and applied in a transaction where possible.
84. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G33 Full schema compare and model-to-database (L). Done when: tables, views, routines, triggers, sequences diffed and applied; relations drawn in the diagram generate SQL.
85. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G19 Object forms and routine runner (M). Done when: database/schema forms, routine parameter form, type/extension forms, copy table.
86. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G22 Dependencies view (M). Done when: "uses" and "used by" per engine.
87. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G23 Favourites and visible schemas (S). Done when: pinned group persists; system schemas hidden by setting.
88. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G24 History and saved query panel (M). Done when: search, per connection, duration; snippets with folders and rename.
89. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G25 Aggregates and auto-refresh (S, after G6). Done when: selection shows count/sum/avg/min/max; refresh interval works and stops on close.
90. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G29 Roles and grant wizard (M). Done when: roles, membership, object grants, ownership on every server engine, SQL previewed; SQL Server verified.
91. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G34 Admin completion (M). Done when: blocking tree, log viewer, real service start/stop verified.
92. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G26 Charts from results (M). Done when: bar, line, pie from any result, PNG export.
93. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G27 Data dictionary export (M). Done when: HTML and Markdown of a schema with keys, comments and diagram.
94. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G30 Per-connection options and key remapping (M). Done when: startup SQL, keep-alive, default schema; shortcuts editable.
95. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G31 Profile and settings import/export (M). Done when: DBeaver, DataGrip, pgpass, SSMS import; own export has no secrets.
96. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G35 Format options (S). Done when: keyword case, indent and dialect settings change the output.
97. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G36 Savepoints and isolation level (S, after 207). Done when: verified per engine.
98. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G32 Connectivity extras (M). Done when: jump host, ssh-agent, proxy, named instance, pipe/socket verified locally.
99. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G37 Plan diagram and index advice (M, after G4). Done when: diagram, saved plan comparison, unused/duplicate/missing index report.
100. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G38 LISTEN/NOTIFY monitor (S). Done when: messages from a second session appear.
101. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G39 Test data generator and result comparison (M). Done when: 10k rows respecting FKs; two pinned results diffed.
102. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G40 Partitions, row security, advanced constraints (L). Done when: listed, created and dropped on PG, MS, My, Ora.
103. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G41 Offline model files (L, after G33). Done when: a model saves, reopens, has notes and groups, and generates a script.
104. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G42 Migration wizard and bulk load (L, after G2). Done when: schema plus data moves between engine pairs with a report; COPY/LOAD DATA/BCP used.
105. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G43 SQL inspections and refactoring (L). Done when: unknown table/column warnings, go to definition, hover, rename.
106. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G45 Script folders, Git, migration scripts, sharing by folder (L). Done when: a folder tree opens scripts, shows status, commits with the user's git.
107. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G47 Tasks, scheduling, CLI, multi-connection run (L). Done when: a saved export/backup runs from the command line and from Windows Task Scheduler.
108. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G44 Deep monitoring (L). Done when: Query Store, Performance Schema reports, waits, trace tail, alerts.
109. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G46 Server-side features (L). Done when: jobs, replication status, FDW/linked servers, publications, tablespaces, PITR settings on local or Docker servers.
110. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G51 AI assistant and MCP server (L). Done when: opt-in, user's key or Ollama, schema sent only with consent, never runs SQL unasked.
111. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G48 Enterprise and cloud sign-in (L). Done when: LDAP/Kerberos verified in Docker; Entra/IAM verified with the user's account or left labelled untested.
112. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G52 Routine debugger (L). Done when: breakpoints and variables on PG (pldbgapi) and Oracle; others state why not.
113. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G53 External tool hooks (M). Done when: terminal tab for psql/mysql/sqlcmd and SqlPackage BACPAC/DACPAC with user-installed tools.
114. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G50 Advanced editor keys (L). Done when: multi-cursor, folding, Vim mode, or the widget limit is reported.
115. [ ] (root 211, after 55-62; docs/ideas/sqlviewer-feature-gap.md in the root repo) G49 App lock (S). Done when: optional Windows Hello or password at start.
