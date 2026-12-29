//! The Data Import Wizard: a CSV, TSV or JSON file into a new or existing table, or a script into
//! a database, step by step.

use std::path::PathBuf;

use dbms_core::bulk::{self, ImportPlan, column_type};
use dbms_core::transfer::{Encoding, Format, Preview, TextOptions, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252, preview};
use dbms_core::{CancelToken, DbError, Dialect, Scope, Table};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::query::format_of;
use crate::rt;
use crate::tool::{self, Ctx, ToolEvent, button, picker};

const DELIMITERS: [(&str, u8); 4] = [("Comma", b','), ("Semicolon", b';'), ("Tab", b'\t'), ("Pipe", b'|')];
const QUOTES: [(&str, Option<u8>); 3] =
    [("Double quote \"", Some(b'"')), ("Single quote '", Some(b'\'')), ("None", None)];
const ENCODINGS: [(&str, &Encoding); 4] =
    [("UTF-8", UTF_8), ("UTF-16 LE", UTF_16LE), ("UTF-16 BE", UTF_16BE), ("Windows-1252 (Latin-1)", WINDOWS_1252)];
/// Rows read to guess the types of a new table; the first of them are shown.
const SAMPLED: usize = 10_000;
const SHOWN: usize = 20;

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Source,
    Options,
    Target,
    Run,
}

/// One column of the file.
struct Mapping {
    include: bool,
    /// Column of the existing table.
    to: Option<usize>,
    /// Name and type in a new table.
    name: Entity<InputState>,
    kind: Entity<InputState>,
}

pub struct ImportWizard {
    ctx: Ctx,
    step: Step,
    schemas: Vec<String>,
    schema: String,
    /// The databases of the server, by connection id, and the one `ctx` is in.
    databases: Vec<(String, String)>,
    database: String,
    /// A database being connected to.
    pub waiting: Option<String>,
    path: Option<PathBuf>,
    /// `None`: an SQL script.
    format: Option<Format>,
    delimiter: usize,
    quote: usize,
    encoding: usize,
    header: bool,
    null: Entity<InputState>,
    found: Preview,
    /// Why the file cannot be read as set.
    unreadable: Option<String>,
    tables: Vec<Table>,
    new_table: bool,
    table: String,
    new_name: Entity<InputState>,
    mapping: Vec<Mapping>,
    truncate: bool,
    single: bool,
    skip_errors: bool,
    stop_on_error: bool,
    running: Option<CancelToken>,
    /// Set when an import finished, so that a second click cannot add the rows again.
    done: bool,
    message: String,
    errors: Vec<String>,
    failed: bool,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for ImportWizard {}

impl Drop for ImportWizard {
    // Closing the tab stops the work, which undoes a single transaction.
    fn drop(&mut self) {
        if let Some(token) = &self.running {
            token.mark_cancelled();
        }
    }
}

fn head_of(path: &std::path::Path) -> Vec<u8> {
    let mut head = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = std::io::Read::read_to_end(&mut std::io::Read::take(file, 64 * 1024), &mut head);
    }
    head
}

/// The delimiter the first line uses most outside quotes, as a number in `DELIMITERS`; comma if none.
fn sniff(head: &[u8]) -> usize {
    let mut counts = [0usize; DELIMITERS.len()];
    let mut quoted = false;
    for &byte in head {
        match byte {
            b'"' => quoted = !quoted,
            b'\n' if !quoted => break,
            _ if !quoted => {
                if let Some(i) = DELIMITERS.iter().position(|d| d.1 == byte) {
                    counts[i] += 1;
                }
            }
            _ => {}
        }
    }
    (1..counts.len()).fold(0, |best, i| if counts[i] > counts[best] { i } else { best })
}

/// File columns onto table columns of the same name, ignoring case.
fn match_names(file: &[String], table: &[&str]) -> Vec<Option<usize>> {
    file.iter().map(|name| table.iter().position(|c| c.eq_ignore_ascii_case(name.trim()))).collect()
}

/// Names for a new table: the file's, filled in where empty and numbered where repeated.
fn column_names(file: &[String]) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    file.iter()
        .enumerate()
        .map(|(i, name)| {
            let name = if name.trim().is_empty() { format!("column_{}", i + 1) } else { name.trim().to_owned() };
            let mut unique = name.clone();
            let mut n = 1;
            while !taken.insert(unique.to_lowercase()) {
                n += 1;
                unique = format!("{name}_{n}");
            }
            unique
        })
        .collect()
}

impl ImportWizard {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: Ctx,
        schemas: Vec<String>,
        schema: String,
        databases: Vec<(String, String)>,
        database: String,
        table: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let null = tool::input(window, cx, "Empty fields", "");
        let new_name = tool::input(window, cx, "Name of the new table", "");
        let events = vec![cx.subscribe_in(&null, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                this.read_file(window, cx);
            }
        })];
        let mut this = Self {
            ctx,
            step: Step::Source,
            schemas,
            schema,
            databases,
            database,
            waiting: None,
            path: None,
            format: None,
            delimiter: 0,
            quote: 0,
            encoding: 0,
            header: true,
            null,
            found: Preview::default(),
            unreadable: None,
            tables: Vec::new(),
            new_table: table.is_empty(),
            table: table.to_owned(),
            new_name,
            mapping: Vec::new(),
            truncate: false,
            single: true,
            skip_errors: false,
            stop_on_error: true,
            running: None,
            done: false,
            message: String::new(),
            errors: Vec::new(),
            failed: false,
            _events: events,
        };
        this.load_tables(true, window, cx);
        this
    }

    /// The shell has connected to the database that was chosen.
    pub fn set_database(
        &mut self,
        ctx: Ctx,
        schemas: Vec<String>,
        database: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.waiting = None;
        self.ctx = ctx;
        if !schemas.contains(&self.schema) {
            self.schema =
                schemas.iter().find(|s| *s == "public" || *s == "dbo").or(schemas.first()).cloned().unwrap_or_default();
        }
        (self.schemas, self.database) = (schemas, database);
        self.load_tables(true, window, cx);
        cx.notify();
    }

    /// `remap` starts the column mapping over; without it the choices made are kept.
    fn load_tables(&mut self, remap: bool, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.ctx.connection.clone();
        let schema = self.schema.clone();
        let scope = Scope { database: None, schema: (!schema.is_empty()).then(|| schema.clone()) };
        let task = rt().spawn(async move { connection.driver.catalog(&scope).await });
        cx.spawn_in(window, async move |this, cx| {
            let done = task.await;
            this.update_in(cx, |this, window, cx| {
                // Another schema may have been chosen meanwhile.
                if this.schema != schema {
                    return;
                }
                match done {
                    Ok(Ok(catalog)) => {
                        this.tables = catalog.schemas.into_iter().flat_map(|s| s.tables).collect();
                        if !this.tables.iter().any(|t| t.name == this.table) {
                            this.table = String::new();
                        }
                        if remap {
                            this.remap(window, cx);
                        }
                    }
                    Ok(Err(e)) => this.fail(e.to_string()),
                    Err(e) => this.fail(e.to_string()),
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn fail(&mut self, message: String) {
        (self.message, self.failed) = (message, true);
    }

    fn target(&self) -> Option<&Table> {
        self.tables.iter().find(|t| t.name == self.table)
    }

    fn options(&self, cx: &App) -> TextOptions {
        TextOptions {
            null: self.null.read(cx).value().to_string(),
            delimiter: Some(DELIMITERS[self.delimiter].1),
            quote: QUOTES[self.quote].1,
            header: self.header,
            encoding: ENCODINGS[self.encoding].1,
        }
    }

    fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen =
            cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update_in(cx, |this, window, cx| this.set_file(path, window, cx));
        })
        .detach();
    }

    fn set_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let format = format_of(&path);
        self.format = (format != Format::SqlInsert).then_some(format);
        if self.new_table && self.new_name.read(cx).value().is_empty() {
            let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            self.new_name.update(cx, |input, cx| input.set_value(name, window, cx));
        }
        self.delimiter = if format == Format::Tsv { 2 } else { sniff(&head_of(&path)) };
        self.path = Some(path);
        (self.message, self.failed) = (String::new(), false);
        self.errors.clear();
        self.read_file(window, cx);
        cx.notify();
    }

    /// Reads the start of a record file again, after it or an option changed.
    fn read_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(path), Some(format)) = (self.path.clone(), self.format) else {
            self.found = Preview::default();
            self.unreadable = None;
            return;
        };
        let options = self.options(cx);
        let task = rt().spawn_blocking(move || preview(format, &path, &options, SAMPLED));
        cx.spawn_in(window, async move |this, cx| {
            let done = task.await;
            this.update_in(cx, |this, window, cx| {
                this.unreadable = None;
                match done.map_err(|e| DbError::Other(e.to_string())).and_then(|r| r) {
                    Ok(mut found) => {
                        found.rows.truncate(SHOWN);
                        this.found = found;
                    }
                    Err(e) => {
                        this.found = Preview::default();
                        this.unreadable = Some(e.to_string());
                    }
                }
                this.remap(window, cx);
                cx.notify();
            })
        })
        .detach();
    }

    fn remap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let columns: Vec<&str> =
            self.target().map(|t| t.columns.iter().map(|c| c.name.as_str()).collect()).unwrap_or_default();
        let matched = match_names(&self.found.names, &columns);
        let names = column_names(&self.found.names);
        let dialect = self.ctx.dialect;
        self.mapping = names
            .iter()
            .zip(&self.found.types)
            .zip(matched)
            .map(|((name, kind), to)| Mapping {
                include: true,
                to,
                name: tool::input(window, cx, "Column name", name),
                kind: tool::input(window, cx, "Type", column_type(dialect, *kind)),
            })
            .collect();
    }

    /// The plan the choices make, or what is still missing.
    fn plan(&self, cx: &App) -> Result<ImportPlan, String> {
        let schema = (!self.schema.is_empty()
            && (self.ctx.driver().capabilities().has_schemas || self.ctx.dialect == Dialect::MySql))
            .then(|| self.schema.clone());
        let mut plan = ImportPlan {
            schema,
            create: self.new_table,
            truncate: !self.new_table && self.truncate,
            single: self.single,
            skip_errors: self.skip_errors,
            ..ImportPlan::default()
        };
        if self.new_table {
            plan.table = self.new_name.read(cx).value().trim().to_owned();
            if plan.table.is_empty() {
                return Err("Name the new table.".into());
            }
            // After a run the table is there because this made it.
            if !self.done && self.tables.iter().any(|t| t.name.eq_ignore_ascii_case(&plan.table)) {
                return Err(format!("There is already a table {}; choose an existing table instead.", plan.table));
            }
            for (i, m) in self.mapping.iter().enumerate().filter(|(_, m)| m.include) {
                let name = m.name.read(cx).value().trim().to_owned();
                let kind = m.kind.read(cx).value().trim().to_owned();
                if name.is_empty() || kind.is_empty() {
                    return Err("Every column needs a name and a type.".into());
                }
                if plan.columns.iter().any(|c| c.1.eq_ignore_ascii_case(&name)) {
                    return Err(format!("Two columns are named {name}."));
                }
                plan.columns.push((i, name, kind));
            }
        } else {
            let table = self.target().ok_or("Choose the table to import into.")?;
            plan.table.clone_from(&table.name);
            plan.schema.clone_from(&table.schema);
            for (i, m) in self.mapping.iter().enumerate() {
                let Some(column) = m.to.and_then(|t| table.columns.get(t)) else { continue };
                if plan.columns.iter().any(|c| c.1 == column.name) {
                    return Err(format!("Two columns of the file go to {}.", column.name));
                }
                plan.identity |= column.auto_increment;
                plan.columns.push((i, column.name.clone(), column.data_type.clone()));
            }
        }
        if plan.columns.is_empty() {
            return Err("Choose at least one column.".into());
        }
        Ok(plan)
    }

    fn file_size(&self) -> u64 {
        self.path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len()).max(1)
    }

    /// Asks before rows are deleted, then runs.
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.ctx.writable() {
            self.fail(e.to_string());
            cx.notify();
            return;
        }
        if self.format.is_none() || self.new_table || !self.truncate {
            self.run(window, cx);
            return;
        }
        let question = format!("Delete every row of {} before importing?", self.table);
        let detail = if self.single {
            "The deletion is undone if the import stops or is cancelled. Rows of other tables that cascade on delete go too."
        } else {
            "This cannot be undone, even if the import stops. Rows of other tables that cascade on delete go too."
        };
        let answer = window.prompt(PromptLevel::Warning, &question, Some(detail), &["Delete and import", "Cancel"], cx);
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update_in(cx, |this, window, cx| this.run(window, cx));
            }
        })
        .detach();
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else { return };
        if self.running.is_some() {
            return;
        }
        let token = CancelToken::new();
        let size = self.file_size();
        let connection = self.ctx.connection.clone();
        let (send, mut steps) = tokio::sync::mpsc::unbounded_channel::<String>();
        let cancel = token.clone();
        let percent = move |bytes: u64| (bytes * 100 / size).min(100);
        let task = if let Some(format) = self.format {
            let plan = match self.plan(cx) {
                Ok(plan) => plan,
                Err(e) => {
                    self.fail(e);
                    cx.notify();
                    return;
                }
            };
            let options = self.options(cx);
            rt().spawn(async move {
                let driver = connection.driver.as_ref();
                let report = bulk::import(driver, format, &path, &options, &plan, &cancel, |rows, bytes| {
                    let _ = send.send(format!("{rows} rows inserted, {}% of the file", percent(bytes)));
                })
                .await?;
                let mut summary = format!("Inserted {} rows, {} rejected.", report.inserted, report.failed);
                if report.cancelled {
                    summary = format!("Cancelled. {summary}");
                } else if report.stopped {
                    summary = format!("Stopped at an error. {summary}");
                }
                if report.rolled_back {
                    summary.push_str(" The transaction was rolled back: the table is as before.");
                } else if report.cancelled || report.stopped {
                    summary.push_str(" The rows inserted before that are kept.");
                }
                if report.rolled_back && plan.create && !driver.capabilities().transactional_ddl {
                    summary.push_str(" The new table was created and is empty.");
                }
                let errors = report.errors.iter().map(|(row, e)| format!("Row {row}: {e}")).collect();
                Ok::<_, DbError>((summary, errors, report.failed > 0 || report.stopped || report.cancelled))
            })
        } else {
            let (database, stop) = (self.database.clone(), self.stop_on_error);
            rt().spawn(async move {
                let database = (!database.is_empty()).then_some(database.as_str());
                let driver = connection.driver.as_ref();
                let report = bulk::run_script(driver, &path, database, stop, &cancel, |statements, bytes| {
                    let _ = send.send(format!("Statement {statements}, {}% of the file", percent(bytes)));
                })
                .await?;
                let mut summary = format!("Ran {} statements, {} failed.", report.executed, report.failed);
                if report.cancelled {
                    summary = format!("Cancelled. {summary}");
                } else if stop && report.failed > 0 {
                    summary = format!("Stopped at the first error. {summary}");
                }
                let errors = report.errors.iter().map(|(at, e)| format!("Statement {at}: {e}")).collect();
                Ok((summary, errors, report.failed > 0 || report.cancelled))
            })
        };
        self.running = Some(token);
        (self.message, self.failed) = ("Importing…".into(), false);
        self.errors.clear();
        cx.emit(ToolEvent::Dirty(true));
        cx.spawn_in(window, async move |this, cx| {
            while let Some(mut step) = steps.recv().await {
                // Only the newest one matters.
                while let Ok(newer) = steps.try_recv() {
                    step = newer;
                }
                if this
                    .update(cx, |this, cx| {
                        this.message = step;
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let done = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // The table just made is offered at once.
                this.load_tables(false, window, cx);
                (this.running, this.done) = (None, true);
                match done.map_err(|e| DbError::Other(e.to_string())).and_then(|r| r) {
                    Ok((summary, errors, failed)) => {
                        (this.message, this.errors, this.failed) = (summary, errors, failed);
                    }
                    Err(e) => this.fail(e.to_string()),
                }
                cx.emit(ToolEvent::Dirty(false));
                cx.emit(ToolEvent::SchemaChanged);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn steps(&self) -> &'static [(Step, &'static str)] {
        if self.path.is_some() && self.format.is_none() {
            &[(Step::Source, "File"), (Step::Options, "Options"), (Step::Run, "Run")]
        } else {
            &[(Step::Source, "File"), (Step::Options, "Format"), (Step::Target, "Table"), (Step::Run, "Run")]
        }
    }

    fn go(&mut self, by: isize, cx: &mut Context<Self>) {
        let steps = self.steps();
        let at = steps.iter().position(|s| s.0 == self.step).unwrap_or(0);
        if by > 0
            && self.step == Step::Target
            && let Err(e) = self.plan(cx)
        {
            self.fail(e);
            cx.notify();
            return;
        }
        if let Some((step, _)) = steps.get(at.saturating_add_signed(by)) {
            self.step = *step;
            self.done = false;
            (self.message, self.failed) = (String::new(), false);
            self.errors.clear();
        }
        cx.notify();
    }

    fn database_picker(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.databases.is_empty() {
            return None;
        }
        let names: Vec<String> = self.databases.iter().map(|d| d.1.clone()).collect();
        let label = if self.database.is_empty() { "Choose database" } else { &self.database };
        let picker = picker(cx, "database", label, names, |this: &mut Self, i, window, cx| {
            let Some((id, name)) = this.databases.get(i).cloned() else { return };
            if this.ctx.dialect == Dialect::MySql {
                // One connection holds them all.
                (this.database, this.schema) = (name.clone(), name);
                this.load_tables(true, window, cx);
            } else if this.ctx.dialect == Dialect::MsSql || this.ctx.dialect == Dialect::Postgres {
                this.waiting = Some(id.clone());
                cx.emit(ToolEvent::Database(id));
            }
            cx.notify();
        });
        Some(field("Database", picker))
    }

    fn source_step(&self, cx: &mut Context<Self>) -> Div {
        let file = self.path.as_ref().map_or("No file chosen".to_owned(), |p| p.display().to_string());
        v_flex().gap_3().child("Choose a CSV, TSV or JSON file to put into a table, or an SQL script to run.").child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .child(
                    button("choose", "Choose file…")
                        .on_click(cx.listener(|this, _, window, cx| this.choose(window, cx))),
                )
                .child(div().min_w_0().child(file)),
        )
    }

    fn options_step(&self, cx: &mut Context<Self>) -> Div {
        let Some(format) = self.format else {
            let stop = Checkbox::new("stop")
                .label("Stop at the first statement that fails (off: run the rest and list the failures)")
                .checked(self.stop_on_error)
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    this.stop_on_error = *on;
                    cx.notify();
                }));
            let note = match self.ctx.dialect {
                Dialect::MySql | Dialect::MsSql => "Statements run in this database unless the script names another.",
                Dialect::Postgres => "Statements run in this database. pg_dump files need --inserts.",
                _ => "Statements run on this connection.",
            };
            return v_flex().gap_3().children(self.database_picker(cx)).child(note).child(stop);
        };
        let mut options = h_flex().flex_wrap().gap_3();
        if matches!(format, Format::Csv | Format::Tsv) {
            let names = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            options = options
                .child(field(
                    "Delimiter",
                    picker(
                        cx,
                        "delimiter",
                        DELIMITERS[self.delimiter].0,
                        names(&DELIMITERS.map(|d| d.0)),
                        |this: &mut Self, i, window, cx| {
                            this.delimiter = i;
                            this.read_file(window, cx);
                        },
                    ),
                ))
                .child(field(
                    "Quote",
                    picker(
                        cx,
                        "quote",
                        QUOTES[self.quote].0,
                        names(&QUOTES.map(|d| d.0)),
                        |this: &mut Self, i, window, cx| {
                            this.quote = i;
                            this.read_file(window, cx);
                        },
                    ),
                ));
        }
        options = options.child(field(
            "Encoding",
            picker(
                cx,
                "encoding",
                ENCODINGS[self.encoding].0,
                ENCODINGS.map(|d| d.0.to_owned()).to_vec(),
                |this: &mut Self, i, window, cx| {
                    this.encoding = i;
                    this.read_file(window, cx);
                },
            ),
        ));
        if matches!(format, Format::Csv | Format::Tsv) {
            options = options
                .child(field("Text that means NULL", div().w(px(130.)).child(Input::new(&self.null).small())))
                .child(Checkbox::new("header").label("First row holds the names").checked(self.header).on_click(
                    cx.listener(|this, on: &bool, window, cx| {
                        this.header = *on;
                        this.read_file(window, cx);
                    }),
                ));
        }
        let muted = cx.theme().muted_foreground;
        let cell = |text: String| div().w(px(150.)).flex_none().truncate().px_1().child(text);
        let head =
            h_flex().font_weight(FontWeight::SEMIBOLD).children(self.found.names.iter().map(|n| cell(n.clone())));
        let rows = self.found.rows.iter().map(|row| {
            h_flex().children(row.iter().map(|v| {
                cell(v.as_ref().map_or_else(|| "NULL".into(), |v| v.chars().take(60).collect()))
                    .when(v.is_none(), |d| d.text_color(muted))
            }))
        });
        v_flex()
            .gap_3()
            .child(options)
            .children(self.unreadable.clone().map(|e| div().text_color(cx.theme().danger).child(e)))
            .child(tool::heading(format!("Preview (first {} rows)", self.found.rows.len())))
            .child(
                div()
                    .id("preview")
                    .w_full()
                    .overflow_x_scrollbar()
                    .child(v_flex().text_xs().pb_3().child(head).children(rows)),
            )
    }

    fn target_step(&self, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let check =
            |id: &'static str, label: &'static str, on: bool, set: fn(&mut Self, bool), cx: &mut Context<Self>| {
                Checkbox::new(id).label(label).checked(on).on_click(cx.listener(move |this, on: &bool, _, cx| {
                    set(this, *on);
                    cx.notify();
                }))
            };
        let mut head = h_flex().flex_wrap().gap_3();
        // In MySQL the database is the schema.
        head = head.children(self.database_picker(cx));
        if !self.schemas.is_empty() && self.ctx.dialect != Dialect::MySql {
            let schemas = self.schemas.clone();
            head = head.child(field(
                "Schema",
                picker(cx, "schema", &self.schema, schemas, |this: &mut Self, i, window, cx| {
                    let Some(schema) = this.schemas.get(i) else { return };
                    this.schema.clone_from(schema);
                    this.load_tables(true, window, cx);
                }),
            ));
        }
        let new = check("new-table", "Create a new table", self.new_table, |t, on| t.new_table = on, cx);
        head = head.child(new);
        head = if self.new_table {
            head.child(field("Table name", div().w(px(220.)).child(Input::new(&self.new_name).small())))
        } else {
            let names: Vec<String> = self.tables.iter().map(|t| t.name.clone()).collect();
            let label = if self.table.is_empty() { "Choose table" } else { &self.table };
            head.child(field(
                "Table",
                picker(cx, "table", label, names, |this: &mut Self, i, window, cx| {
                    let Some(table) = this.tables.get(i) else { return };
                    this.table = table.name.clone();
                    this.remap(window, cx);
                }),
            ))
        };

        let columns: Vec<String> =
            self.target().map(|t| t.columns.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
        let rows = self.mapping.iter().zip(&self.found.names).enumerate().map(|(i, (m, name))| {
            let sample = self.found.rows.iter().take(3);
            let sample: Vec<String> = sample
                .map(|r| r.get(i).cloned().flatten().unwrap_or_else(|| "NULL".into()).chars().take(30).collect())
                .collect();
            let source = div().w(px(150.)).flex_none().truncate().child(name.clone());
            let row = h_flex().flex_wrap().gap_2().items_center();
            let row = if self.new_table {
                row.child(Checkbox::new(("include", i)).checked(m.include).accessibility_label(name.clone()).on_click(
                    cx.listener(move |this, on: &bool, _, cx| {
                        if let Some(m) = this.mapping.get_mut(i) {
                            m.include = *on;
                        }
                        cx.notify();
                    }),
                ))
                .child(source)
                .child(div().w(px(170.)).child(Input::new(&m.name).small()))
                .child(div().w(px(150.)).child(Input::new(&m.kind).small()))
            } else {
                let mut choices = vec!["(skip)".to_owned()];
                choices.extend(columns.iter().cloned());
                let label = m.to.and_then(|t| columns.get(t)).map_or("(skip)", String::as_str);
                row.child(source).child("→").child(div().w(px(220.)).child(picker(
                    cx,
                    ("map", i),
                    label,
                    choices,
                    move |this: &mut Self, choice, _, _| {
                        if let Some(m) = this.mapping.get_mut(i) {
                            m.to = choice.checked_sub(1);
                        }
                    },
                )))
            };
            row.child(div().min_w_0().truncate().text_xs().text_color(muted).child(sample.join("  |  ")))
        });
        let rows: Vec<_> = rows.collect();
        let mut options = v_flex().gap_2().pt_2();
        if !self.new_table {
            options = options.child(check(
                "truncate",
                "Delete the table's rows first (asks before it does)",
                self.truncate,
                |t, on| t.truncate = on,
                cx,
            ));
        }
        options = options
            .child(check(
                "single",
                "All in one transaction: an error or Cancel leaves the table as it was",
                self.single,
                |t, on| t.single = on,
                cx,
            ))
            .child(check(
                "skip",
                "Skip rejected rows and go on (off: stop at the first)",
                self.skip_errors,
                |t, on| t.skip_errors = on,
                cx,
            ));
        v_flex().gap_3().child(head).child(tool::heading("Columns")).children(rows).child(options)
    }

    fn run_step(&self, cx: &mut Context<Self>) -> Div {
        let file = self.path.as_ref().map_or(String::new(), |p| p.display().to_string());
        let what = match (self.format, self.plan(cx)) {
            (None, _) => format!(
                "Run the script; {}.",
                if self.stop_on_error { "stop at the first error" } else { "go on after errors" }
            ),
            (Some(_), Ok(plan)) => format!(
                "Import {} columns into {}{}; {}; {}.",
                plan.columns.len(),
                if plan.create { "the new table " } else { "" },
                plan.table,
                if plan.single { "one transaction" } else { "rows are committed as they go" },
                if plan.skip_errors { "rejected rows are skipped" } else { "stops at the first rejected row" },
            ),
            (Some(_), Err(e)) => e,
        };
        let database = (!self.database.is_empty()).then(|| format!("Database: {}", self.database));
        v_flex()
            .gap_2()
            .child(file)
            .children(database)
            .child(what)
            .children(
                self.ctx.read_only.then(|| div().text_color(cx.theme().danger).child("This connection is read-only.")),
            )
            .children(self.errors.iter().map(|e| div().text_xs().text_color(cx.theme().danger).child(e.clone())))
    }
}

/// A labelled control.
pub fn field(label: &'static str, control: impl IntoElement) -> Div {
    h_flex().gap_2().items_center().child(label).child(control)
}

impl Render for ImportWizard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let steps = self.steps();
        let at = steps.iter().position(|s| s.0 == self.step).unwrap_or(0);
        let primary = cx.theme().primary;
        let muted = cx.theme().muted_foreground;
        let trail = steps.iter().enumerate().map(|(i, (_, name))| {
            div()
                .text_color(if i == at { primary } else { muted })
                .when(i == at, |d| d.font_weight(FontWeight::SEMIBOLD))
                .child(format!("{}. {name}", i + 1))
        });
        let body = match self.step {
            Step::Source => self.source_step(cx),
            Step::Options => self.options_step(cx),
            Step::Target => self.target_step(cx),
            Step::Run => self.run_step(cx),
        };
        let running = self.running.is_some();
        let ready =
            self.path.is_some() && self.waiting.is_none() && (self.step != Step::Options || self.unreadable.is_none());
        let mut footer = h_flex().flex_none().gap_2().px_4().py_2().border_t_1().border_color(cx.theme().border);
        footer = footer.child(
            button("back", "Back").disabled(at == 0 || running).on_click(cx.listener(|this, _, _, cx| this.go(-1, cx))),
        );
        footer = if self.step != Step::Run {
            footer.child(
                button("next", "Next")
                    .primary()
                    .disabled(!ready)
                    .on_click(cx.listener(|this, _, _, cx| this.go(1, cx))),
            )
        } else if running {
            footer.child(button("cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                if let Some(token) = &this.running {
                    token.mark_cancelled();
                    this.message = "Cancelling…".into();
                    cx.notify();
                }
            })))
        } else {
            footer.child(
                button("start", "Start import")
                    .primary()
                    .disabled(self.ctx.read_only || self.waiting.is_some() || self.done)
                    .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
            )
        };
        let waiting = self.waiting.is_some().then(|| "Connecting to the database…".to_owned());
        v_flex()
            .size_full()
            .text_sm()
            .child(
                h_flex()
                    .flex_none()
                    .flex_wrap()
                    .gap_4()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(tool::heading("Data Import Wizard"))
                    .children(trail),
            )
            .child(div().flex_1().min_h_0().child(div().size_full().p_4().overflow_y_scrollbar().child(body)))
            .child(tool::status(&waiting.unwrap_or_else(|| self.message.clone()), self.failed, cx))
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::{column_names, match_names, sniff};

    #[test]
    fn file_columns_find_table_columns_by_name() {
        let file = ["ID".to_owned(), "extra".into(), " name".into()];
        assert_eq!(match_names(&file, &["name", "id"]), [Some(1), None, Some(0)]);
    }

    #[test]
    fn the_delimiter_comes_from_the_first_line() {
        assert_eq!(sniff(b"id;name;\"a,b,c,d\"\n1,2,3,4"), 1);
        assert_eq!(sniff(b"a\tb"), 2);
        assert_eq!(sniff(b"single"), 0);
    }

    #[test]
    fn new_columns_are_named_once() {
        let file = ["a".to_owned(), String::new(), " A ".into()];
        assert_eq!(column_names(&file), ["a", "column_2", "A_2"]);
    }
}
