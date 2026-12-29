//! Administration of a server: users and privileges, variables, processes, logs and maintenance.
//! File engines get their settings (PRAGMA) and maintenance only.

use std::path::PathBuf;

use dbms_core::Driver;
use dbms_core::transfer::plain;
use dbms_core::{DataSet, Dialect, Engine, Result, StatKind};
use dbms_drivers::admin::{UserAction, maintenance, user_sql};
use dbms_drivers::service::{self, Action, Service, State};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Editor, EditorState, Input};
use gpui_kit::component::table::TableEvent;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use crate::tool::{self, Ctx, ToolEvent, button, fetch};
use crate::{config_file, data, rt};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Users,
    Variables,
    Processes,
    Server,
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

fn server_sql(d: Dialect) -> &'static str {
    match d {
        Dialect::MySql => {
            "SELECT VERSION() AS version, @@hostname AS host, @@port AS port, @@datadir AS data_folder, (SELECT variable_value FROM performance_schema.global_status WHERE variable_name = 'Uptime') AS uptime_seconds"
        }
        Dialect::Postgres => {
            "SELECT d.datname AS database, pg_database_size(d.datname) AS bytes, version() AS server, floor(extract(epoch FROM now() - pg_postmaster_start_time())) AS uptime_seconds FROM pg_database d WHERE NOT d.datistemplate ORDER BY 1"
        }
        Dialect::MsSql => {
            "SELECT d.name AS [database], SUM(CAST(f.size AS bigint)) * 8192 AS bytes, @@SERVERNAME AS server FROM sys.databases d JOIN sys.master_files f ON f.database_id = d.database_id GROUP BY d.name ORDER BY 1"
        }
        Dialect::Oracle => "SELECT banner FROM v$version",
        Dialect::ClickHouse => "SELECT version() AS version, hostName() AS host, uptime() AS uptime_seconds",
        Dialect::Sqlite => "SELECT sqlite_version() AS version",
        Dialect::DuckDb => "SELECT version() AS version",
        _ => "SELECT CURRENT_VERSION() AS version",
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
    data: DataSet,
    selected: Option<usize>,
    name: Entity<gpui_kit::component::input::InputState>,
    variable: Entity<gpui_kit::component::input::InputState>,
    table: Entity<gpui_kit::component::input::InputState>,
    value: Entity<gpui_kit::component::input::InputState>,
    password: Entity<gpui_kit::component::input::InputState>,
    target: Entity<gpui_kit::component::input::InputState>,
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
    pub fn new(ctx: Ctx, schema: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = tool::data_view(window, cx);
        let events = vec![cx.subscribe_in(&grid, window, |this, _, event: &TableEvent, window, cx| {
            if let TableEvent::SelectCell(row, _) | TableEvent::SelectRow(row) = *event {
                this.pick(row, window, cx);
            }
        })];
        let password = tool::input(window, cx, "Password", "");
        password.update(cx, |input, cx| input.set_masked(true, window, cx));
        let mut tab = Self {
            section: if ctx.driver().capabilities().has_users { Section::Users } else { Section::Variables },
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

    fn load(&mut self, cx: &mut Context<Self>) {
        let (connection, section, dialect) = (self.ctx.connection.clone(), self.section, self.ctx.dialect);
        tool::show(&self.grid, &DataSet::default(), cx);
        tool::show(&self.detail, &DataSet::default(), cx);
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
                Section::Server => fetch(driver, server_sql(dialect)).await,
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
                    if this.message.is_empty() {
                        let done = if section == Section::Logs && data.rows.is_empty() {
                            "No log lines: the server is not writing a log file that can be read over SQL.".to_owned()
                        } else {
                            format!("{} rows", data.rows.len())
                        };
                        this.report(Ok(()), &done);
                    }
                    this.data = data;
                }
                Err(e) => this.report(Err(e), ""),
            }
        });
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
        let work = async move {
            for statement in statements {
                connection.driver.execute(&statement).await?;
            }
            Ok(())
        };
        tool::run(cx, work, |this, result, cx| {
            let ok = result.is_ok();
            this.report(result, "Done.");
            if ok {
                this.load(cx);
            }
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
                (Section::Users, "Users"),
                (Section::Variables, "Variables"),
                (Section::Processes, "Processes"),
            ]);
        } else {
            sections.push((Section::Variables, "Settings"));
        }
        sections.push((Section::Server, "Server"));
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
                tool::bar(cx).child(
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
        let body = if section == Section::Service {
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
        v_flex().size_full().child(tabs).children(tools).children(proposal).child(body).child(tool::status(
            &self.message,
            self.failed,
            cx,
        ))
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
}
