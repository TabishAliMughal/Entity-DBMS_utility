//! Administration of a server: users and privileges, variables, processes, logs and maintenance.
//! File engines get their settings (PRAGMA) and maintenance only.

use std::path::PathBuf;

use dbms_core::Driver;
use dbms_core::transfer::plain;
use dbms_core::{DataSet, Dialect, Engine, Result, StatKind};
use dbms_drivers::admin::{
    Level, UserAction, cancel_sql, grant_sql, maintenance, member_sql, privilege_names, user_sql,
};
use dbms_drivers::service::{self, Action, Service, State};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Editor, EditorState, Input};
use gpui_kit::component::table::TableEvent;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use crate::tool::{self, Ctx, ToolEvent, button, fetch, picker};
use crate::{config_file, data, rt};

/// Between automatic refreshes.
const REFRESH: std::time::Duration = std::time::Duration::from_secs(5);

const LOADING: &str = "Loading…";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Status,
    Locks,
    Users,
    Variables,
    Processes,
    Databases,
    Logs,
    Maintenance,
    Config,
    Service,
}

/// The statement that changes a server variable.
fn variable_sql(engine: Engine, name: &str, value: &str) -> Vec<String> {
    let d = engine.dialect();
    let plain_name = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.".contains(c));
    if !plain_name {
        return Vec::new();
    }
    let value = if value.parse::<f64>().is_ok() { value.to_owned() } else { d.literal(value) };
    match d {
        Dialect::MySql => vec![format!("SET GLOBAL {name} = {value}")],
        Dialect::Postgres => vec![format!("ALTER SYSTEM SET {name} = {value}"), "SELECT pg_reload_conf()".into()],
        Dialect::MsSql => vec![format!("EXEC sp_configure {}, {value}", d.literal(name)), "RECONFIGURE".into()],
        Dialect::Oracle => vec![format!("ALTER SYSTEM SET {name} = {value}")],
        Dialect::Sqlite => vec![format!("PRAGMA {name} = {value}")],
        Dialect::DuckDb => vec![format!("SET {name} = {value}")],
        _ => Vec::new(),
    }
}

const PRAGMAS: [&str; 10] = [
    "foreign_keys",
    "journal_mode",
    "synchronous",
    "busy_timeout",
    "cache_size",
    "page_size",
    "page_count",
    "freelist_count",
    "auto_vacuum",
    "user_version",
];

async fn variables(driver: &dyn Driver) -> Result<DataSet> {
    match driver.kind().dialect() {
        Dialect::Sqlite => {
            let columns: Vec<String> = PRAGMAS.iter().map(|p| format!("(SELECT * FROM pragma_{p}) AS {p}")).collect();
            let one = fetch(driver, &format!("SELECT {}", columns.join(", "))).await?;
            // One row per setting.
            let rows = one.columns.iter().zip(one.rows.into_iter().next().unwrap_or_default());
            Ok(DataSet {
                columns: ["pragma", "value"]
                    .map(|n| dbms_core::ResultColumn { name: n.into(), data_type: "text".into() })
                    .into(),
                rows: rows.map(|(c, v)| vec![dbms_core::Value::Text(c.name.clone()), v]).collect(),
            })
        }
        Dialect::DuckDb => fetch(driver, "SELECT name, value, description FROM duckdb_settings() ORDER BY name").await,
        _ => driver.admin().await?.variables().await,
    }
}

/// Version, uptime and connections, in one row.
fn info_sql(d: Dialect) -> &'static str {
    match d {
        Dialect::MySql => {
            "SELECT VERSION() AS version, @@hostname AS host, @@port AS port, (SELECT variable_value FROM performance_schema.global_status WHERE variable_name = 'Uptime') AS uptime_seconds, (SELECT variable_value FROM performance_schema.global_status WHERE variable_name = 'Threads_connected') AS connections, @@max_connections AS max_connections, @@datadir AS data_folder"
        }
        Dialect::Postgres => {
            "SELECT version() AS version, floor(extract(epoch FROM now() - pg_postmaster_start_time())) AS uptime_seconds, (SELECT count(*) FROM pg_stat_activity) AS connections, current_setting('max_connections') AS max_connections"
        }
        Dialect::MsSql => {
            "SELECT @@VERSION AS version, DATEDIFF(second, sqlserver_start_time, SYSDATETIME()) AS uptime_seconds, (SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE is_user_process = 1) AS sessions, @@SERVERNAME AS server FROM sys.dm_os_sys_info"
        }
        Dialect::Oracle => "SELECT banner FROM v$version",
        Dialect::ClickHouse => "SELECT version() AS version, hostName() AS host, uptime() AS uptime_seconds",
        Dialect::Sqlite => "SELECT sqlite_version() AS version",
        Dialect::DuckDb => "SELECT version() AS version",
        _ => "SELECT CURRENT_VERSION() AS version",
    }
}

/// Databases and their sizes.
fn sizes_sql(d: Dialect) -> Option<&'static str> {
    match d {
        Dialect::MySql => Some(
            "SELECT s.schema_name AS database_name, COALESCE(SUM(t.data_length + t.index_length), 0) AS bytes, COUNT(t.table_name) AS tables FROM information_schema.schemata s LEFT JOIN information_schema.tables t ON t.table_schema = s.schema_name GROUP BY s.schema_name ORDER BY 1",
        ),
        // A database one may not connect to has no readable size.
        Dialect::Postgres => Some(
            "SELECT datname AS database, CASE WHEN has_database_privilege(datname, 'CONNECT') THEN pg_database_size(datname) END AS bytes FROM pg_database WHERE NOT datistemplate ORDER BY 1",
        ),
        Dialect::MsSql => Some(
            "SELECT d.name AS [database], SUM(CAST(f.size AS bigint)) * 8192 AS bytes FROM sys.databases d JOIN sys.master_files f ON f.database_id = d.database_id GROUP BY d.name ORDER BY 1",
        ),
        _ => None,
    }
}

/// A refusal for want of a permission is said as such, and never with the password in it.
fn explain(error: String, password: &str) -> String {
    let error = if password.is_empty() { error } else { error.replace(password, "********") };
    let lower = error.to_ascii_lowercase();
    if ["permission", "denied", "privilege", "must be superuser", "not allowed"].iter().any(|w| lower.contains(w)) {
        format!("The connected account lacks the permission for this. {error}")
    } else {
        error
    }
}

fn log_sql(d: Dialect) -> Option<&'static str> {
    match d {
        Dialect::MySql => Some(
            "SELECT logged, prio, subsystem, data FROM performance_schema.error_log ORDER BY logged DESC LIMIT 500",
        ),
        Dialect::Postgres => Some(
            "SELECT line FROM regexp_split_to_table(pg_read_file(pg_current_logfile()), '\\n') AS line WHERE line <> '' OFFSET GREATEST(0, (SELECT count(*) FROM regexp_split_to_table(pg_read_file(pg_current_logfile()), '\\n')) - 500)",
        ),
        Dialect::MsSql => Some("EXEC master.dbo.xp_readerrorlog 0, 1"),
        _ => None,
    }
}

pub struct AdminTab {
    ctx: Ctx,
    schema: String,
    section: Section,
    grid: tool::DataView,
    detail: tool::DataView,
    /// The second grid: privileges, or the server's counters.
    data: DataSet,
    selected: Option<usize>,
    name: Entity<gpui_kit::component::input::InputState>,
    variable: Entity<gpui_kit::component::input::InputState>,
    table: Entity<gpui_kit::component::input::InputState>,
    value: Entity<gpui_kit::component::input::InputState>,
    password: Entity<gpui_kit::component::input::InputState>,
    target: Entity<gpui_kit::component::input::InputState>,
    role: Entity<gpui_kit::component::input::InputState>,
    /// What the privilege is given on.
    scope: Entity<gpui_kit::component::input::InputState>,
    level: Level,
    privilege: &'static str,
    /// Refreshing by itself while set.
    auto: Option<Task<()>>,
    /// Statements waiting for Apply, with what is shown of them.
    pending: Vec<String>,
    shown: String,
    config_path: Entity<gpui_kit::component::input::InputState>,
    config: Entity<EditorState>,
    /// The path the server reported, for the box to take at the next frame.
    found: Option<String>,
    /// The file in the editor and whether it ends lines with `\r\n`.
    opened: Option<(PathBuf, bool)>,
    message: String,
    failed: bool,
    services: Vec<Service>,
    /// A start or stop is under way.
    changing: bool,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for AdminTab {}

impl AdminTab {
    pub fn new(ctx: Ctx, schema: String, open: Option<Section>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = tool::data_view(window, cx);
        let events = vec![cx.subscribe_in(&grid, window, |this, _, event: &TableEvent, window, cx| {
            if let TableEvent::SelectCell(row, _) | TableEvent::SelectRow(row) = *event {
                this.pick(row, window, cx);
            }
        })];
        let password = tool::input(window, cx, "Password", "");
        password.update(cx, |input, cx| input.set_masked(true, window, cx));
        let mut tab = Self {
            section: open.unwrap_or(if ctx.driver().capabilities().has_users {
                Section::Users
            } else {
                Section::Variables
            }),
            role: tool::input(window, cx, "Role", ""),
            scope: tool::input(window, cx, "Database, schema or schema.table", ""),
            level: Level::Database,
            privilege: "",
            auto: None,
            grid,
            detail: tool::data_view(window, cx),
            data: DataSet::default(),
            selected: None,
            name: tool::input(window, cx, "Name", ""),
            variable: tool::input(window, cx, "Variable", ""),
            table: tool::input(window, cx, "Table", ""),
            value: tool::input(window, cx, "Value", ""),
            password,
            target: tool::input(window, cx, "Schema or table", &schema),
            pending: Vec::new(),
            shown: String::new(),
            config_path: tool::input(window, cx, "Path of my.ini or postgresql.conf", ""),
            config: cx.new(|cx| EditorState::new(window, cx).searchable(true)),
            opened: None,
            found: None,
            message: String::new(),
            failed: false,
            services: Vec::new(),
            changing: false,
            ctx,
            schema,
            _events: events,
        };
        tab.load(cx);
        tab
    }

    fn report(&mut self, result: Result<()>, done: &str) {
        (self.message, self.failed) = match result {
            Ok(()) => (done.to_owned(), false),
            Err(e) => (e.to_string(), true),
        };
    }

    /// Fills the inputs from the chosen row.
    fn pick(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.grid.read(cx).delegate();
        let text = |column: usize| table.value(row, column).and_then(plain).unwrap_or_default();
        let (first, second) = (text(0), text(1));
        self.selected = table.view.get(row).copied();
        match self.section {
            Section::Users => {
                // MySQL names a user by name and host.
                let user = if self.ctx.dialect == Dialect::MySql && !first.contains('@') && !second.is_empty() {
                    format!("{first}@{second}")
                } else {
                    first
                };
                self.name.update(cx, |input, cx| input.set_value(user.clone(), window, cx));
                let connection = self.ctx.connection.clone();
                let work = async move { connection.driver.admin().await?.privileges(&user).await };
                tool::run(cx, work, |this, result, cx| match result {
                    Ok(data) => tool::show(&this.detail, &data, cx),
                    Err(e) => this.report(Err(e), ""),
                });
            }
            Section::Variables => {
                self.variable.update(cx, |input, cx| input.set_value(first, window, cx));
                self.value.update(cx, |input, cx| input.set_value(second, window, cx));
            }
            _ => {}
        }
        cx.notify();
    }

    fn open(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = section;
        self.pending.clear();
        self.shown.clear();
        self.selected = None;
        self.message.clear();
        self.load(cx);
    }

    /// Whether the engine has anything to show in this section.
    fn applies(&self, section: Section) -> bool {
        self.ctx.driver().capabilities().has_users
            || !matches!(section, Section::Status | Section::Locks | Section::Users | Section::Processes)
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        tool::show(&self.grid, &DataSet::default(), cx);
        tool::show(&self.detail, &DataSet::default(), cx);
        // Sizes can take long on a server with many tables.
        if self.message.is_empty() && self.applies(self.section) {
            self.message = LOADING.into();
        }
        self.fill(cx);
    }

    /// Reads the section again, leaving what is shown until the new rows are there.
    fn fill(&mut self, cx: &mut Context<Self>) {
        let (connection, section, dialect) = (self.ctx.connection.clone(), self.section, self.ctx.dialect);
        if !self.applies(section) {
            cx.notify();
            return;
        }
        if section == Section::Config {
            self.find_config(cx);
        }
        if section == Section::Service {
            self.load_services(cx);
        }
        if matches!(section, Section::Maintenance | Section::Config | Section::Service) {
            cx.notify();
            return;
        }
        let work = async move {
            let driver = connection.driver.as_ref();
            match section {
                Section::Users => driver.admin().await?.users().await,
                Section::Variables => variables(driver).await,
                Section::Processes => driver.stats(StatKind::Sessions).await,
                Section::Locks => driver.stats(StatKind::Locks).await,
                Section::Status => fetch(driver, info_sql(dialect)).await,
                Section::Databases => fetch(driver, sizes_sql(dialect).unwrap_or_default()).await,
                _ => fetch(driver, log_sql(dialect).unwrap_or_default()).await,
            }
        };
        tool::run(cx, work, move |this, result, cx| {
            if this.section != section {
                return;
            }
            match result {
                Ok(data) => {
                    tool::show(&this.grid, &data, cx);
                    this.selected = None;
                    if this.message.is_empty() || this.message == LOADING || this.auto.is_some() {
                        let done = if section == Section::Logs && data.rows.is_empty() {
                            "No log lines: the server is not writing a log file that can be read over SQL.".to_owned()
                        } else {
                            format!("{} rows", data.rows.len())
                        };
                        this.report(Ok(()), &done);
                    }
                    this.data = data;
                }
                Err(e) => (this.message, this.failed) = (explain(e.to_string(), ""), true),
            }
        });
        if section == Section::Status {
            let connection = self.ctx.connection.clone();
            let work = async move { connection.driver.stats(StatKind::ServerStatus).await };
            tool::run(cx, work, move |this, result, cx| {
                if this.section != section {
                    return;
                }
                match result {
                    Ok(data) => tool::show(&this.detail, &data, cx),
                    Err(e) => (this.message, this.failed) = (explain(e.to_string(), ""), true),
                }
            });
        }
        cx.notify();
    }

    fn toggle_auto(&mut self, cx: &mut Context<Self>) {
        self.auto = match self.auto {
            Some(_) => None,
            None => Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(REFRESH).await;
                    let refreshed = this.update(cx, |this, cx| {
                        // A chosen session must not move under the pointer.
                        let live = matches!(this.section, Section::Status | Section::Locks | Section::Databases)
                            || (this.section == Section::Processes && this.selected.is_none());
                        if live {
                            this.fill(cx);
                        }
                    });
                    if refreshed.is_err() {
                        return;
                    }
                }
            })),
        };
        cx.notify();
    }

    /// Asks the server where its settings file is.
    fn find_config(&mut self, cx: &mut Context<Self>) {
        if !self.ctx.local || !tool::text(&self.config_path, cx).is_empty() {
            return;
        }
        let (connection, dialect) = (self.ctx.connection.clone(), self.ctx.dialect);
        let work = async move {
            let sql = if dialect == Dialect::Postgres { "SHOW config_file" } else { "SELECT @@datadir" };
            let found = fetch(connection.driver.as_ref(), sql).await?;
            let text = found.rows.first().and_then(|r| r.first()).and_then(plain).unwrap_or_default();
            if dialect == Dialect::Postgres {
                return Ok(PathBuf::from(text));
            }
            // The Windows installer puts my.ini beside the data folder.
            let data = PathBuf::from(text);
            let places = [data.parent().map(|p| p.join("my.ini")), Some(data.join("my.ini"))];
            Ok(places.into_iter().flatten().find(|p| p.is_file()).unwrap_or_default())
        };
        tool::run(cx, work, |this, result, _| match result {
            Ok(path) => this.found = Some(path.display().to_string()),
            Err(e) => this.report(Err(e), ""),
        });
    }

    fn read_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = PathBuf::from(tool::text(&self.config_path, cx));
        match config_file::load(&path) {
            Ok((text, windows)) => {
                self.config.update(cx, |editor, cx| editor.set_value(text, window, cx));
                (self.message, self.failed) = (format!("Opened {}", path.display()), false);
                self.opened = Some((path, windows));
            }
            Err(e) => (self.message, self.failed) = (format!("{}: {e}", path.display()), true),
        }
        cx.notify();
    }

    fn write_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, windows)) = self.opened.clone() else { return };
        let detail = format!("{}\nThe present file is copied to a .bak beside it first.", path.display());
        let answer =
            window.prompt(PromptLevel::Warning, "Save the settings file?", Some(&detail), &["Save", "Cancel"], cx);
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let text = this.config.read(cx).value().to_string();
                (this.message, this.failed) = match config_file::save(&path, &text, windows) {
                    Ok(backup) => {
                        (format!("Saved. Restart the server to apply it. The old file is {}", backup.display()), false)
                    }
                    // Files under Program Files and ProgramData need the app run as administrator.
                    Err(e) => (format!("{}: {e}", path.display()), true),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn propose_user(&mut self, action: UserAction, cx: &mut Context<Self>) {
        let (user, password, target) =
            (tool::text(&self.name, cx), self.password.read(cx).value().to_string(), tool::text(&self.target, cx));
        let needs_password = matches!(action, UserAction::Create | UserAction::Password);
        let needs_target = matches!(action, UserAction::Read | UserAction::Full | UserAction::Revoke);
        if user.is_empty() || (needs_password && password.is_empty()) || (needs_target && target.is_empty()) {
            self.report(
                Err(dbms_core::DbError::Other("Fill in the name, and the password or schema it needs.".into())),
                "",
            );
        } else {
            self.pending = user_sql(self.ctx.engine, action, &user, &password, &target);
            // The password is never shown.
            let masked = if password.is_empty() { "" } else { "********" };
            self.shown = tool::script(&user_sql(self.ctx.engine, action, &user, masked, &target));
            self.message.clear();
        }
        cx.notify();
    }

    fn propose(&mut self, statements: Vec<String>, cx: &mut Context<Self>) {
        self.shown = tool::script(&statements);
        self.pending = statements;
        cx.notify();
    }

    /// Runs the proposed statements one by one; server changes have no common transaction.
    fn apply(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.ctx.writable() {
            self.report(Err(e), "");
            return;
        }
        let (connection, statements) = (self.ctx.connection.clone(), std::mem::take(&mut self.pending));
        self.shown.clear();
        let password = self.password.read(cx).value().to_string();
        let work = async move {
            for statement in statements {
                connection.driver.execute(&statement).await?;
            }
            Ok(())
        };
        tool::run(cx, work, move |this, result, cx| match result {
            Ok(()) => {
                this.report(Ok(()), "Done.");
                this.load(cx);
            }
            Err(e) => (this.message, this.failed) = (explain(e.to_string(), &password), true),
        });
        cx.notify();
    }

    fn load_services(&mut self, cx: &mut Context<Self>) {
        let dialect = self.ctx.dialect;
        let task = rt().spawn_blocking(move || service::of_dialect(&service::Windows, dialect));
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                match done {
                    Ok(Ok(found)) => this.services = found,
                    Ok(Err(e)) => (this.message, this.failed) = (e.to_string(), true),
                    Err(e) => (this.message, this.failed) = (e.to_string(), true),
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Asks first: this changes the computer, not only the database.
    fn change_service(&mut self, name: String, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let question = format!("{action:?} the Windows service {name}?");
        let detail = "Everyone using this server is affected. Windows asks for administrator rights.";
        let answer =
            window.prompt(PromptLevel::Warning, &question, Some(detail), &[&format!("{action:?}"), "Cancel"], cx);
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let task = rt().spawn_blocking(move || {
                service::perform(&service::Windows, &name, action, std::time::Duration::from_secs(60))
            });
            if this
                .update(cx, |this, cx| {
                    (this.changing, this.message, this.failed) = (true, "Waiting for Windows…".into(), false);
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            let done = task.await;
            let _ = this.update(cx, |this, cx| {
                this.changing = false;
                (this.message, this.failed) = match done {
                    Ok(Ok(())) => ("Done.".into(), false),
                    Ok(Err(e)) => (e.to_string(), true),
                    Err(e) => (e.to_string(), true),
                };
                this.load_services(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn service_list(&self, cx: &mut Context<Self>) -> Div {
        let rows = self.services.iter().enumerate().map(|(i, found)| {
            let (running, stopped) = (found.state == State::Running, found.state == State::Stopped);
            let act = |id: &'static str, label: &'static str, action: Action, on: bool, cx: &mut Context<Self>| {
                let name = found.name.clone();
                button((id, i), label).disabled(!on || self.changing || self.ctx.read_only).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.change_service(name.clone(), action, window, cx);
                    },
                ))
            };
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(260.)).child(found.name.clone()))
                .child(div().w(px(90.)).child(format!("{:?}", found.state)))
                .child(act("start", "Start", Action::Start, stopped, cx))
                .child(act("stop", "Stop", Action::Stop, running, cx))
                .child(act("restart", "Restart", Action::Restart, running, cx))
        });
        let rows: Vec<_> = rows.collect();
        let empty = rows.is_empty().then(|| div().child("No service of this kind of server was found."));
        v_flex().flex_1().min_h_0().p_3().gap_2().text_sm().children(empty).children(rows)
    }

    fn propose_grant(&mut self, statement: Option<String>, cx: &mut Context<Self>) {
        match statement {
            Some(statement) => {
                self.message.clear();
                self.propose(vec![statement], cx);
            }
            None => {
                (self.message, self.failed) =
                    ("Choose a user, and the privilege and target, or the role.".into(), true);
                cx.notify();
            }
        }
    }

    /// Privileges by level and role membership, where the engine has them.
    fn grant_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let engine = self.ctx.engine;
        let levels: Vec<Level> = Level::ALL.into_iter().filter(|l| !privilege_names(engine, *l).is_empty()).collect();
        if levels.is_empty() {
            return None;
        }
        let names = privilege_names(engine, self.level);
        let privilege = names.iter().find(|p| **p == self.privilege).or(names.first()).copied().unwrap_or("");
        let level_names = levels.iter().map(|l| format!("{l:?}")).collect();
        let privilege_list = names.iter().map(|p| (*p).to_owned()).collect();
        let hint = match self.level {
            Level::Server => None,
            Level::Database if self.ctx.dialect == Dialect::MsSql => None,
            _ => Some(div().w(px(180.)).max_w_full().child(Input::new(&self.scope).small())),
        };
        let change = |id: &'static str, label: &'static str, grant: bool, cx: &mut Context<Self>| {
            button(id, label).on_click(cx.listener(move |this, _, _, cx| {
                // Where the database needs no name, any will do.
                let mut target = tool::text(&this.scope, cx);
                if this.level == Level::Database && this.ctx.dialect == Dialect::MsSql {
                    target = "current".into();
                }
                let user = tool::text(&this.name, cx);
                let statement = grant_sql(this.ctx.engine, grant, privilege, this.level, &target, &user);
                this.propose_grant(statement, cx);
            }))
        };
        let member = |id: &'static str, label: &'static str, add: bool, cx: &mut Context<Self>| {
            button(id, label).on_click(cx.listener(move |this, _, _, cx| {
                let statement = member_sql(
                    this.ctx.engine,
                    add,
                    &tool::text(&this.role, cx),
                    &tool::text(&this.name, cx),
                    this.level == Level::Server,
                );
                this.propose_grant(statement, cx);
            }))
        };
        Some(
            tool::bar(cx)
                .child(div().text_sm().child("On"))
                .child(picker(
                    cx,
                    "level",
                    &format!("{:?}", self.level),
                    level_names,
                    move |this: &mut Self, i, _, _| {
                        if let Some(level) = levels.get(i) {
                            this.level = *level;
                        }
                    },
                ))
                .child(picker(cx, "privilege", privilege, privilege_list, |this: &mut Self, i, _, _| {
                    if let Some(name) = privilege_names(this.ctx.engine, this.level).get(i) {
                        this.privilege = name;
                    }
                }))
                .children(hint)
                .child(change("grant", "Grant", true, cx))
                .child(change("take", "Revoke", false, cx))
                .child(div().w(px(150.)).max_w_full().child(Input::new(&self.role).small()))
                .child(member("join", "Add to role", true, cx))
                .child(member("leave", "Remove from role", false, cx)),
        )
    }

    /// Stops the statement of the chosen session.
    fn cancel_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected else { return };
        let Some(id) = self.data.rows.get(row).and_then(|r| r.first()).and_then(plain) else { return };
        let Some(sql) = cancel_sql(self.ctx.engine, &id) else { return };
        let question = format!("Cancel the running query of session {id}?");
        let answer = window.prompt(PromptLevel::Warning, &question, Some(&sql), &["Cancel query", "Keep it"], cx);
        let ctx = self.ctx.clone();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |_, cx| {
                let work = async move {
                    ctx.writable()?;
                    ctx.driver().execute(&sql).await.map(drop)
                };
                tool::run(cx, work, |this, result, cx| {
                    match result {
                        Ok(()) => this.report(Ok(()), "Asked the server to cancel the query."),
                        Err(e) => (this.message, this.failed) = (explain(e.to_string(), ""), true),
                    }
                    this.selected = None;
                    this.fill(cx);
                });
            });
        })
        .detach();
    }

    fn kill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.selected else { return };
        let Some(id) = self.data.rows.get(row).and_then(|r| r.first()).and_then(plain) else { return };
        let answer =
            window.prompt(PromptLevel::Warning, &format!("End session {id}?"), None, &["End it", "Cancel"], cx);
        let ctx = self.ctx.clone();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |_, cx| {
                let work = async move {
                    ctx.writable()?;
                    ctx.driver().admin().await?.kill(&id).await
                };
                tool::run(cx, work, |this, result, cx| {
                    this.report(result, "Session ended.");
                    this.load(cx);
                });
            });
        })
        .detach();
    }
}

impl Render for AdminTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(path) = self.found.take() {
            self.config_path.update(cx, |input, cx| input.set_value(path, window, cx));
        }
        let users = self.ctx.driver().capabilities().has_users;
        let mut sections = Vec::new();
        if users {
            sections.extend([
                (Section::Status, "Server status"),
                (Section::Processes, "Activity"),
                (Section::Locks, "Locks"),
                (Section::Users, "Users and privileges"),
                (Section::Variables, "Variables"),
            ]);
        } else {
            sections.push((Section::Variables, "Settings"));
        }
        if sizes_sql(self.ctx.dialect).is_some() {
            sections.push((Section::Databases, "Database sizes"));
        }
        if log_sql(self.ctx.dialect).is_some() {
            sections.push((Section::Logs, "Logs"));
        }
        sections.push((Section::Maintenance, "Maintenance"));
        if self.ctx.local && matches!(self.ctx.dialect, Dialect::MySql | Dialect::Postgres) {
            sections.push((Section::Config, "Config file"));
        }
        // Off until the user turns it on in Settings.
        if self.ctx.local && data::load::<data::Settings>("settings.toml").services {
            sections.push((Section::Service, "Service"));
        }
        let section = self.section;
        let tabs = tool::bar(cx)
            .children(sections.into_iter().enumerate().map(|(i, (which, name))| {
                button(("section", i), name)
                    .selected(section == which)
                    .on_click(cx.listener(move |this, _, _, cx| this.open(which, cx)))
            }))
            .child(div().flex_1())
            .children(users.then(|| {
                button("auto", "Auto refresh")
                    .selected(self.auto.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_auto(cx)))
            }))
            .child(button("refresh", "Refresh").on_click(cx.listener(|this, _, _, cx| this.open(this.section, cx))));
        let field = |input: &Entity<gpui_kit::component::input::InputState>, width: f32| {
            div().w(px(width)).child(Input::new(input).small())
        };
        let action = |id: &'static str, label: &'static str, what: UserAction, cx: &mut Context<Self>| {
            button(id, label).on_click(cx.listener(move |this, _, _, cx| this.propose_user(what, cx)))
        };
        let tools = match section {
            Section::Users => Some(
                tool::bar(cx)
                    .child(field(&self.name, 180.))
                    .child(field(&self.password, 160.))
                    .child(field(&self.target, 160.))
                    .child(action("create", "Create", UserAction::Create, cx))
                    .child(action("password", "Set password", UserAction::Password, cx))
                    .child(action("read", "Grant read", UserAction::Read, cx))
                    .child(action("full", "Grant all", UserAction::Full, cx))
                    .child(action("revoke", "Revoke", UserAction::Revoke, cx))
                    .child(action("drop", "Drop", UserAction::Drop, cx)),
            ),
            Section::Variables => {
                Some(tool::bar(cx).child(field(&self.variable, 260.)).child(field(&self.value, 260.)).child(
                    button("set", "Change").on_click(cx.listener(|this, _, _, cx| {
                        let statements = variable_sql(
                            this.ctx.engine,
                            &tool::text(&this.variable, cx),
                            &tool::text(&this.value, cx),
                        );
                        this.propose(statements, cx);
                    })),
                ))
            }
            Section::Processes => Some(
                tool::bar(cx)
                    .child(
                        button("cancel-query", "Cancel query")
                            .disabled(
                                self.selected.is_none()
                                    || self.ctx.read_only
                                    || cancel_sql(self.ctx.engine, "1").is_none(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| this.cancel_query(window, cx))),
                    )
                    .child(
                        button("kill", "End selected session")
                            .disabled(self.selected.is_none() || self.ctx.read_only)
                            .on_click(cx.listener(|this, _, window, cx| this.kill(window, cx))),
                    ),
            ),
            Section::Maintenance => {
                let table = tool::text(&self.table, cx);
                let schema = (!self.schema.is_empty()).then_some(self.schema.as_str());
                let known = self.ctx.table(&self.schema, &table).is_some();
                Some(tool::bar(cx).child(field(&self.table, 220.)).children(
                    maintenance(self.ctx.engine, schema, &table).into_iter().enumerate().map(|(i, (label, sql))| {
                        button(("maintain", i), label)
                            .disabled(!known)
                            .on_click(cx.listener(move |this, _, _, cx| this.propose(vec![sql.clone()], cx)))
                    }),
                ))
            }
            Section::Config => Some(
                tool::bar(cx)
                    .child(field(&self.config_path, 460.))
                    .child(
                        button("open-config", "Open")
                            .on_click(cx.listener(|this, _, window, cx| this.read_config(window, cx))),
                    )
                    .child(
                        button("save-config", "Save")
                            .disabled(self.opened.is_none() || self.ctx.read_only)
                            .on_click(cx.listener(|this, _, window, cx| this.write_config(window, cx))),
                    ),
            ),
            _ => None,
        };
        let proposal = (!self.pending.is_empty()).then(|| {
            v_flex()
                .h(px(130.))
                .flex_none()
                .child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .child(tool::heading("Will run"))
                        .child(
                            button("apply", "Apply").primary().on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                        )
                        .child(button("cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.pending.clear();
                            cx.notify();
                        }))),
                )
                .child(div().flex_1().min_h_0().child(tool::preview(&self.shown, cx)))
        });
        let applies = self.applies(section);
        let grants = (section == Section::Users && applies).then(|| self.grant_bar(cx)).flatten();
        let tools = tools.filter(|_| applies);
        let body = if !applies {
            let engine = self.ctx.engine.name();
            div().flex_1().p_3().text_sm().child(format!(
                "Not applicable: {engine} has no server of its own to watch, and no users or privileges."
            ))
        } else if section == Section::Status {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(tool::grid(&self.grid))
                .child(tool::heading("Counters").px_3())
                .child(tool::grid(&self.detail))
        } else if section == Section::Service {
            self.service_list(cx)
        } else if section == Section::Maintenance {
            div().flex_1().p_3().text_sm().child("Name a table, pick an action, read the statement and apply it.")
        } else if section == Section::Config {
            div().flex_1().min_h_0().child(Editor::new(&self.config).h(relative(1.)).appearance(false))
        } else if section == Section::Users {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(tool::grid(&self.grid))
                .child(tool::heading("Privileges").px_3())
                .child(tool::grid(&self.detail))
        } else {
            div().flex_1().min_h_0().flex().flex_col().child(tool::grid(&self.grid))
        };
        v_flex()
            .size_full()
            .child(tabs)
            .children(tools)
            .children(grants)
            .children(proposal)
            .child(body)
            .child(tool::status(&self.message, self.failed, cx))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use dbms_core::Engine;

    use super::{UserAction, user_sql, variable_sql};

    #[test]
    fn user_statements_cannot_be_broken_out_of() {
        let sql = user_sql(Engine::MySql, UserAction::Create, "o'x@localhost", "p'w", "s");
        assert_eq!(sql, ["CREATE USER 'o''x'@'localhost' IDENTIFIED BY 'p''w'"]);
        let sql = user_sql(Engine::PostgreSql, UserAction::Read, "a\"b", "", "s");
        assert_eq!(sql[1], "GRANT SELECT ON ALL TABLES IN SCHEMA \"s\" TO \"a\"\"b\"");
        for engine in Engine::ALL {
            let has = engine.capabilities().has_users;
            assert_eq!(!user_sql(engine, UserAction::Drop, "u", "", "s").is_empty(), has, "{engine:?}");
        }
        assert!(variable_sql(Engine::MySql, "a; DROP TABLE t", "1").is_empty());
        assert_eq!(variable_sql(Engine::MySql, "max_connections", "200"), ["SET GLOBAL max_connections = 200"]);
    }

    #[test]
    fn refusals_are_said_as_such_and_never_show_the_password() {
        let said = super::explain("access denied near 'pw1'".into(), "pw1");
        assert!(said.starts_with("The connected account lacks"), "{said}");
        assert!(!said.contains("pw1"));
        assert_eq!(super::explain("syntax error".into(), ""), "syntax error");
    }
}
