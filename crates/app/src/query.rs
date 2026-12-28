//! An editor tab: SQL text, its own database session and the results.

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::highlighter::Diagnostic;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, Position};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, resizable_panel, v_flex, v_resizable,
};
use gpui_kit::*;
use sqv_core::edit;
use sqv_core::transfer::{Format, InsertTarget, TextOptions, export, plain};
use sqv_core::{
    Batch, CancelToken, Catalog, DbError, Dialect, QueryOpts, QueryResult, ResultColumn, Row, Session, Value, sql,
};
use sqv_drivers::Connection;
use tokio::sync::mpsc::UnboundedSender;

use crate::complete::Completions;
use crate::grid::{CopyAll, CopyCell, CopyRow, CopyRowInsert, CopyRowJson, Data, Grid, ReloadResult};
use crate::tx::{self, Slot, Tx};
use crate::{icon, menus, plan, rt};

actions!(query, [RunStatement, RunScript, Stop, FormatSql, ToggleComment, OpenScript, SaveScript]);

pub enum QueryEvent {
    /// Statements that ran without error.
    Ran(Vec<String>),
    /// The script was opened from or saved to a file of this name.
    Named(String),
    /// The row limit was chosen in the toolbar; 0 is none.
    Limit(usize),
    /// A statement may have changed the schema.
    SchemaChanged(String),
}

struct ResultSet {
    sql: String,
    data: Arc<Data>,
    message: String,
    /// Set for the result of Explain.
    plan: Option<Arc<Vec<plan::Step>>>,
}

/// What a running script reports while it runs.
enum Progress {
    Statement(String),
    Columns(Vec<ResultColumn>),
    Rows(Vec<Row>),
    Done(String),
}

struct Outcome {
    ran: Vec<String>,
    error: Option<String>,
}

pub struct Selected {
    pub column: String,
    pub data_type: String,
    pub value: Option<String>,
    /// The bytes, when the value is binary.
    pub bytes: Option<Arc<Vec<u8>>>,
}

pub struct QueryTab {
    pub connection_id: Option<String>,
    connection: Option<Arc<Connection>>,
    dialect: Dialect,
    read_only: bool,
    production: bool,
    /// Statements waiting for the user to confirm them, and why.
    confirm: Option<(Vec<(usize, String)>, &'static str)>,
    pub editor: Entity<EditorState>,
    table: Entity<TableState<Grid>>,
    filter: Entity<InputState>,
    /// This tab's own session; a transaction opened on the connection elsewhere is used instead.
    session: Arc<Tx>,
    slot: Slot,
    results: Vec<ResultSet>,
    current: usize,
    running: Option<CancelToken>,
    explaining: bool,
    /// Shows a plan as the grid instead of the tree.
    plan_table: bool,
    error: Option<String>,
    /// Run the whole script as soon as the connection is up.
    pending: bool,
    autocommit: bool,
    row_limit: usize,
    pub selected: Option<Selected>,
    pub status: String,
    /// The file the text was opened from or saved to.
    file: Option<std::path::PathBuf>,
    _events: Vec<Subscription>,
}

impl EventEmitter<QueryEvent> for QueryTab {}

impl QueryTab {
    pub fn new(connection_id: Option<String>, text: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").searchable(true).default_value(text));
        let table = cx.new(|cx| {
            let mut grid = Grid::default();
            grid.reloadable = true;
            TableState::new(grid, window, cx).cell_selectable(true).row_header(false).col_movable(false)
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter rows"));
        let events = vec![
            cx.subscribe_in(&filter, window, |this, filter, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = filter.read(cx).value();
                    this.table.update(cx, |table, cx| {
                        table.delegate_mut().filter_later(&text, cx);
                        table.refresh(cx);
                    });
                }
            }),
            cx.subscribe_in(&table, window, |this, table, event: &TableEvent, _, cx| {
                if let TableEvent::SelectCell(row, column) | TableEvent::RightClickedCell(row, column) = *event {
                    // The row number selects the whole row.
                    let Some(column) = Grid::data_column(column) else {
                        table.update(cx, |table, cx| table.set_selected_row(row, cx));
                        return;
                    };
                    let grid = table.read(cx).delegate();
                    this.selected = grid.data.columns.get(column).map(|c| Selected {
                        column: c.name.clone(),
                        data_type: c.data_type.clone(),
                        value: grid.value(row, column).and_then(plain),
                        bytes: match grid.value(row, column) {
                            Some(Value::Bytes(bytes)) => Some(Arc::new(bytes.clone())),
                            _ => None,
                        },
                    });
                    cx.notify();
                }
            }),
            // The inspector and the session file follow the text.
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { secondary: true, .. }) {
                    this.run(false, cx);
                }
                cx.notify();
            }),
        ];
        Self {
            connection_id,
            connection: None,
            dialect: Dialect::Ansi,
            read_only: false,
            production: false,
            confirm: None,
            editor,
            table,
            filter,
            session: Arc::default(),
            slot: Slot::default(),
            results: Vec::new(),
            current: 0,
            running: None,
            explaining: false,
            plan_table: false,
            error: None,
            pending: false,
            autocommit: true,
            row_limit: 1000,
            selected: None,
            status: String::new(),
            file: None,
            _events: events,
        }
    }

    /// Binds the tab to a connection, or unbinds it with `None`.
    pub fn connect(
        &mut self,
        connection: Option<(Arc<Connection>, Dialect, bool)>,
        production: bool,
        row_limit: usize,
        slot: Slot,
    ) {
        self.production = production;
        self.row_limit = row_limit;
        self.slot = slot;
        let (connection, dialect, read_only) = match connection {
            Some((c, d, r)) => (Some(c), d, r),
            None => (None, Dialect::Ansi, false),
        };
        let same = matches!((&self.connection, &connection), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
        if !same {
            self.close();
            self.session = Arc::default();
        }
        (self.connection, self.dialect, self.read_only) = (connection, dialect, read_only);
    }

    /// Runs the script now, or when the connection that is being opened arrives.
    pub fn run_when_connected(&mut self, cx: &mut Context<Self>) {
        self.pending = self.connection.is_none();
        if !self.pending {
            self.run(true, cx);
        }
    }

    /// Offers the objects of `catalog` while typing.
    pub fn complete_with(&mut self, catalog: Arc<Catalog>, cx: &mut Context<Self>) {
        let provider = Completions::provider(catalog, self.dialect);
        self.editor.update(cx, |editor, _| editor.lsp_mut().completion_provider = Some(provider));
        if self.pending && self.connection.is_some() {
            self.pending = false;
            self.run(true, cx);
        }
    }

    /// Stops what runs and rolls back what is open.
    pub fn close(&mut self) {
        self.cancel();
        let session = self.session.clone();
        rt().spawn(async move {
            let taken = session.session.lock().await.take();
            session.set_open(false);
            if let Some(session) = taken {
                let _ = session.finish().await;
            }
        });
    }

    /// Whether closing this tab would roll back a transaction.
    pub fn owns_transaction(&self) -> bool {
        self.session.is_open()
    }

    pub fn in_transaction(&self) -> bool {
        tx::current(&self.slot).is_some()
    }

    /// `BEGIN`, `COMMIT` or `ROLLBACK` in the words of the engine.
    fn control(&mut self, word: &str, cx: &mut Context<Self>) {
        // Oracle opens a transaction with the first change; only auto-commit has to stop.
        if word == "BEGIN" && self.dialect == Dialect::Oracle {
            self.autocommit = false;
            self.session.set_open(true);
            tx::keep(&self.slot, self.session.clone());
            cx.notify();
            return;
        }
        let statement = match word {
            "BEGIN" => edit::begin(self.dialect).unwrap_or("BEGIN"),
            // `END` is another name of `COMMIT` where it exists at all.
            "END" if !matches!(self.dialect, Dialect::Postgres | Dialect::Sqlite) => "COMMIT",
            word => word,
        };
        self.start(vec![(0, statement.to_owned())], cx);
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    fn cancel(&mut self) {
        let (Some(token), Some(connection)) = (self.running.clone(), self.connection.clone()) else { return };
        self.status = "Stopping…".into();
        rt().spawn(async move {
            let _ = connection.driver.cancel(&token).await;
        });
    }

    /// The selection, else the statement at the cursor, or the whole text.
    fn statements(&self, script: bool, cx: &App) -> Vec<(usize, String)> {
        let editor = self.editor.read(cx);
        let text = editor.value();
        let selection = editor.selected_value();
        if !selection.is_empty() {
            let offset = text.find(selection.as_str()).unwrap_or(0);
            sql::statements(self.dialect, &selection).into_iter().map(|(at, s)| (offset + at, s)).collect()
        } else if script {
            sql::statements(self.dialect, &text)
        } else {
            sql::statement_at(self.dialect, &text, editor.cursor()).into_iter().collect()
        }
    }

    pub fn run(&mut self, script: bool, cx: &mut Context<Self>) {
        let text = self.text(cx);
        let statements = self
            .statements(script, cx)
            .into_iter()
            .map(|(at, statement)| (text.get(..at).unwrap_or_default().matches('\n').count(), statement))
            .collect();
        self.start(statements, cx);
    }

    /// Shows the server's plan for the statement at the cursor; nothing is executed.
    fn explain(&mut self, cx: &mut Context<Self>) {
        let Some((_, statement)) = self.statements(false, cx).into_iter().next() else { return };
        let Some(connection) = self.connection.clone() else {
            self.error = Some("Not connected. Choose a connection in the sidebar.".into());
            cx.notify();
            return;
        };
        if self.running.is_some() || self.explaining {
            return;
        }
        self.explaining = true;
        self.error = None;
        self.mark_error(cx);
        self.status = "Explaining…".into();
        let sql = statement.clone();
        // shortcut: asked on a pooled connection, so temporary tables of this tab are not seen.
        let task = rt().spawn(async move { connection.driver.explain(&sql).await });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                this.explaining = false;
                match done {
                    Ok(Ok(found)) => {
                        let steps = plan::steps(&found);
                        let data = Arc::new(plan::table(&steps));
                        let message = format!("{} plan steps", steps.len());
                        this.status.clone_from(&message);
                        this.results = vec![ResultSet { sql: statement, data, message, plan: Some(Arc::new(steps)) }];
                        this.show(0, cx);
                    }
                    Ok(Err(e)) => (this.status, this.error) = ("Failed".into(), Some(e.to_string())),
                    Err(e) => (this.status, this.error) = ("Failed".into(), Some(e.to_string())),
                }
                cx.notify();
            })
        })
        .detach();
        cx.notify();
    }

    /// Runs statements, each with the editor line it starts on.
    fn start(&mut self, statements: Vec<(usize, String)>, cx: &mut Context<Self>) {
        if self.running.is_some() || self.explaining {
            return;
        }
        match statements.iter().find_map(|(_, s)| sql::risk(s, self.production)) {
            Some(why) if self.connection.is_some() => {
                self.confirm = Some((statements, why));
                cx.notify();
            }
            _ => self.execute(statements, cx),
        }
    }

    /// The strip asking before a statement that reaches far.
    fn confirmation(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (statements, why) = self.confirm.as_ref()?;
        let shown: String = statements.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>().join("; ");
        let shown: String = shown.chars().take(160).collect();
        Some(
            h_flex()
                .flex_none()
                .gap_2()
                .px_3()
                .py_1()
                .items_center()
                .bg(cx.theme().danger.opacity(0.18))
                .border_b_1()
                .border_color(cx.theme().danger)
                .text_sm()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Run this?"))
                .child(v_flex().flex_1().min_w_0().child(*why).child(div().truncate().text_xs().child(shown)))
                .child(Button::new("confirm-run").label("Run anyway").danger().xsmall().on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some((statements, _)) = this.confirm.take() {
                            this.execute(statements, cx);
                        }
                    },
                )))
                .child(Button::new("confirm-cancel").label("Cancel").outline().xsmall().on_click(cx.listener(
                    |this, _, _, cx| {
                        this.confirm = None;
                        cx.notify();
                    },
                ))),
        )
    }

    fn execute(&mut self, statements: Vec<(usize, String)>, cx: &mut Context<Self>) {
        self.confirm = None;
        if self.running.is_some() || self.explaining || statements.is_empty() {
            return;
        }
        let Some(connection) = self.connection.clone() else {
            self.error = Some("Not connected. Choose a connection in the sidebar.".into());
            cx.notify();
            return;
        };
        if self.read_only
            && let Some((_, refused)) = statements.iter().find(|(_, s)| !sql::read_only_allows(s))
        {
            self.error = Some(format!("This connection is read-only; {} is not allowed.", sql::first_word(refused)));
            cx.notify();
            return;
        }
        let token = CancelToken::new();
        self.running = Some(token.clone());
        self.error = None;
        self.mark_error(cx);
        self.results.clear();
        self.current = 0;
        self.selected = None;
        self.table.update(cx, |table, cx| {
            table.delegate_mut().set(Arc::default());
            table.refresh(cx);
        });
        self.status = "Running…".into();
        // The connection has one transaction; while it is open every tab works in it.
        let shared = tx::current(&self.slot).unwrap_or_else(|| self.session.clone());
        let slot = self.slot.clone();
        let autocommit = self.autocommit;
        let limit = if self.row_limit == 0 { usize::MAX } else { self.row_limit };
        let dialect = self.dialect;
        let started = Instant::now();
        let (progress, mut steps) = tokio::sync::mpsc::unbounded_channel();
        let task = rt().spawn(async move {
            let mut held = shared.session.lock().await;
            let mut outcome = Outcome { ran: Vec::new(), error: None };
            let mut in_transaction = shared.is_open();
            if held.is_none() {
                match connection.driver.session().await {
                    Ok(new) => *held = Some(new),
                    Err(e) => {
                        outcome.error = Some(e.to_string());
                        return outcome;
                    }
                }
            }
            let Some(session) = held.as_mut() else { return outcome };
            let mut lost = false;
            for (line, statement) in statements {
                let word = sql::first_word(&statement);
                let controls = ["BEGIN", "START", "COMMIT", "ROLLBACK", "END", "SET"].contains(&word.as_str());
                if !autocommit && !in_transaction && !controls {
                    let begin = if dialect == Dialect::MsSql { "BEGIN TRANSACTION" } else { "BEGIN" };
                    if let Err(e) = session.execute(begin).await {
                        outcome.error = Some(e.to_string());
                        break;
                    }
                    in_transaction = true;
                }
                // Marked before anything else can look, so that the grid does not miss it.
                shared.set_open(in_transaction);
                if in_transaction {
                    tx::keep(&slot, shared.clone());
                }
                let opts = QueryOpts { cancel: token.clone(), ..Default::default() };
                let _ = progress.send(Progress::Statement(statement.clone()));
                // A statement that asks for a number of rows itself gets them.
                let limit = if sql::has_limit(&statement) { usize::MAX } else { limit };
                match run_one(session.as_mut(), &statement, opts, limit, &progress).await {
                    Ok(()) => {
                        let upper = statement.to_ascii_uppercase();
                        match word.as_str() {
                            // In T-SQL `BEGIN` alone only opens a block.
                            "BEGIN" if dialect == Dialect::MsSql && !upper.contains("TRAN") => {}
                            // A PL/SQL block.
                            "BEGIN" if dialect == Dialect::Oracle && upper.trim_end_matches(';').trim() != "BEGIN" => {}
                            "BEGIN" | "START" => in_transaction = true,
                            "COMMIT" | "END" => in_transaction = false,
                            "ROLLBACK" if !upper.contains(" TO ") => {
                                in_transaction = false;
                            }
                            _ => {}
                        }
                        outcome.ran.push(statement);
                    }
                    Err(e) => {
                        // Cancelling on SQL Server closes the connection, which rolls back.
                        if dialect == Dialect::MsSql && matches!(e, DbError::Cancelled) {
                            in_transaction = false;
                        }
                        lost = matches!(e, DbError::Connect(_) | DbError::Tls(_));
                        outcome.error = Some(describe(e, line));
                        break;
                    }
                }
            }
            // A dead connection is dropped, so that the next run opens a new one.
            if lost {
                *held = None;
                in_transaction = false;
            }
            shared.set_open(in_transaction);
            if in_transaction {
                tx::keep(&slot, shared.clone());
            }
            outcome
        });
        cx.spawn(async move |this, cx| {
            while let Some(step) = steps.recv().await {
                if this.update(cx, |this, cx| this.progress(step, cx)).is_err() {
                    break;
                }
            }
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.running = None;
                match outcome {
                    Ok(outcome) => this.finished(outcome, started, cx),
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            })
        })
        .detach();
        cx.notify();
    }

    /// Puts what has arrived of the running statement on screen.
    fn progress(&mut self, step: Progress, cx: &mut Context<Self>) {
        if let Progress::Statement(sql) = step {
            self.results.push(ResultSet { sql, data: Arc::default(), message: String::new(), plan: None });
            return;
        }
        let Some(index) = self.results.len().checked_sub(1) else { return };
        match step {
            Progress::Statement(_) => {}
            Progress::Columns(columns) => {
                Arc::make_mut(&mut self.results[index].data).columns = columns;
                self.show(index, cx);
            }
            Progress::Rows(rows) => {
                let first = self.results[index].data.rows.is_empty();
                // The grid lets go of the rows first, so that appending does not copy them.
                if self.current == index {
                    self.table.update(cx, |table, _| table.delegate_mut().data = Arc::default());
                }
                Arc::make_mut(&mut self.results[index].data).rows.extend(rows);
                if first || self.current != index {
                    // The column widths follow the first rows.
                    if self.current == index {
                        self.show(index, cx);
                    }
                } else {
                    let data = self.results[index].data.clone();
                    self.table.update(cx, |table, cx| {
                        table.delegate_mut().append(data, cx);
                        cx.notify();
                    });
                }
                self.status = format!("Running…  {} rows", self.results[index].data.rows.len());
                cx.notify();
            }
            Progress::Done(message) => self.results[index].message = message,
        }
    }

    fn finished(&mut self, outcome: Outcome, started: Instant, cx: &mut Context<Self>) {
        self.error = outcome.error;
        self.mark_error(cx);
        let elapsed = started.elapsed();
        self.status = match self.results.last() {
            _ if self.error.is_some() => "Failed".into(),
            Some(last) => format!("{}  ·  {:.3} s", last.message, elapsed.as_secs_f64()),
            None => String::new(),
        };
        // A statement that failed before returning anything has nothing to show.
        self.results.retain(|r| !r.message.is_empty() || !r.data.columns.is_empty());
        // The last result with rows is what the user most likely wants.
        let last = self.results.iter().rposition(|r| !r.data.columns.is_empty());
        if let Some(index) = last.or_else(|| self.results.len().checked_sub(1))
            && (index != self.current || self.results[index].data.columns.is_empty())
        {
            self.show(index, cx);
        }
        let changes_schema = |s: &String| ["CREATE", "DROP", "ALTER", "RENAME"].contains(&sql::first_word(s).as_str());
        if outcome.ran.iter().any(changes_schema)
            && let Some(id) = &self.connection_id
        {
            cx.emit(QueryEvent::SchemaChanged(id.clone()));
        }
        cx.emit(QueryEvent::Ran(outcome.ran));
    }

    /// Underlines the line the error names, or clears the last mark.
    fn mark_error(&mut self, cx: &mut Context<Self>) {
        let at = self.error.as_deref().and_then(|e| {
            let line: u32 = e.strip_prefix("Line ")?.split(':').next()?.parse().ok()?;
            Some((line.saturating_sub(1), e.to_owned()))
        });
        self.editor.update(cx, |editor, cx| {
            let text = editor.value();
            let Some(marks) = editor.diagnostics_mut() else { return };
            marks.clear();
            if let Some((line, message)) = at {
                let length = text.lines().nth(line as usize).map_or(0, |l| l.encode_utf16().count());
                let range = Position::new(line, 0)..Position::new(line, u32::try_from(length).unwrap_or(u32::MAX));
                marks.push(Diagnostic::new(range, message));
            }
            cx.notify();
        });
    }

    fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        self.current = index;
        self.selected = None;
        let Some(set) = self.results.get(index) else { return };
        let data = set.data.clone();
        let filter = self.filter.read(cx).value();
        self.table.update(cx, |table, cx| {
            let grid = table.delegate_mut();
            grid.set(data);
            grid.set_filter(&filter);
            table.refresh(cx);
        });
        cx.notify();
    }

    fn copy(&mut self, what: impl FnOnce(&Grid, usize, usize) -> Option<String>, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let (row, column) = table.right_clicked_cell().or_else(|| table.selected_cell()).unwrap_or((0, 0));
        if let Some(text) = what(table.delegate(), row, column) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        let Some(set) = self.results.get(self.current) else { return };
        let (data, dialect) = (set.data.clone(), self.dialect);
        let chosen = cx.prompt_for_new_path(&home(), Some("result.csv"));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let format = format_of(&path);
            let file = path.clone();
            let done = rt()
                .spawn(async move {
                    let result = QueryResult {
                        columns: data.columns.clone(),
                        rows: Box::pin(futures_util::stream::iter([Ok(data.rows.clone())])),
                    };
                    let target = InsertTarget { dialect, schema: None, table: "table_name".into() };
                    export(result, format, &file, &TextOptions::default(), Some(&target), |_| {}).await
                })
                .await;
            let message = match done {
                Ok(Ok(rows)) => format!("Exported {rows} rows to {}", path.display()),
                Ok(Err(e)) => format!("Export failed: {e}"),
                Err(e) => format!("Export failed: {e}"),
            };
            let _ = this.update(cx, |this, cx| {
                this.status = message;
                cx.notify();
            });
        })
        .detach();
    }

    /// Reformats the selection, or the whole script.
    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let selection = editor.selected_value();
            if selection.is_empty() {
                let text = tidy(&editor.value());
                editor.replace_all(text, window, cx);
            } else {
                editor.replace(tidy(&selection), window, cx);
            }
        });
    }

    fn toggle_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let text = editor.value();
            let selected = editor.selected_range();
            // Whole lines; a selection that ends at a line start does not take that line.
            let start = text[..selected.start].rfind('\n').map_or(0, |i| i + 1);
            let last = if selected.end > selected.start { selected.end - 1 } else { selected.end };
            let end = text[last..].find('\n').map_or(text.len(), |i| last + i);
            let lines = commented(&text[start..end]);
            editor.set_selected_range(start..end, cx);
            editor.replace(lines, window, cx);
        });
    }

    fn open_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths =
            cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let file = path.clone();
            let read = rt().spawn(async move { tokio::fs::read_to_string(&file).await }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match read {
                    Ok(Ok(text)) => {
                        this.editor.update(cx, |editor, cx| editor.replace_all(text, window, cx));
                        this.use_file(path, cx);
                    }
                    Ok(Err(e)) => this.error = Some(format!("Cannot open {}: {e}", path.display())),
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_script(&mut self, cx: &mut Context<Self>) {
        let known = self.file.clone();
        let chosen = known.is_none().then(|| cx.prompt_for_new_path(&home(), Some("query.sql")));
        cx.spawn(async move |this, cx| {
            let path = match (known, chosen) {
                (Some(path), _) => path,
                (None, Some(chosen)) => {
                    let Ok(Ok(Some(path))) = chosen.await else { return };
                    path
                }
                (None, None) => return,
            };
            let Ok(text) = this.update(cx, |this, cx| this.text(cx)) else { return };
            let file = path.clone();
            let written = rt().spawn(async move { tokio::fs::write(&file, text).await }).await;
            let _ = this.update(cx, |this, cx| {
                match written {
                    Ok(Ok(())) => {
                        this.status = format!("Saved {}", path.display());
                        this.use_file(path, cx);
                    }
                    Ok(Err(e)) => this.error = Some(format!("Cannot save {}: {e}", path.display())),
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn use_file(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        if let Some(name) = path.file_name() {
            cx.emit(QueryEvent::Named(name.to_string_lossy().into_owned()));
        }
        self.file = Some(path);
    }

    /// The selection, else the statement at the cursor: what a snippet is made of.
    pub fn snippet(&self, cx: &App) -> Option<String> {
        self.statements(false, cx).into_iter().map(|(_, s)| s).reduce(|all, next| format!("{all};\n{next}"))
    }

    pub fn insert(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.replace(text, window, cx);
            editor.focus(window, cx);
        });
    }

    fn transactional(&self) -> bool {
        self.connection.is_some() && !matches!(self.dialect, Dialect::ClickHouse | Dialect::Snowflake)
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running.is_some();
        let button = |id: &'static str, label: &'static str, name: &str| {
            Button::new(id).label(label).icon(icon(name)).ghost().small()
        };
        h_flex()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                button("run", "Run", "play")
                    .tooltip("Run the selection or the statement at the cursor (Ctrl+Enter)")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, _, cx| this.run(false, cx))),
            )
            .child(
                button("script", "Run all", "list-video")
                    .tooltip("Run every statement (F5)")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, _, cx| this.run(true, cx))),
            )
            .child(
                button("stop", "Stop", "square")
                    .tooltip("Cancel the running statement (Esc)")
                    .disabled(!running)
                    .on_click(cx.listener(|this, _, _, _| this.cancel())),
            )
            .children(self.connection.as_ref().is_some_and(|c| c.driver.capabilities().has_explain).then(|| {
                button("explain", "Explain", "list-tree")
                    .tooltip("Show the plan of the selection or the statement at the cursor")
                    .disabled(running || self.explaining)
                    .on_click(cx.listener(|this, _, _, cx| this.explain(cx)))
            }))
            .child(div().w_px().h_4().mx_1().bg(cx.theme().border))
            .child(
                Button::new("autocommit")
                    .label("Auto-commit")
                    .ghost()
                    .small()
                    .selected(self.autocommit)
                    .disabled(running || self.in_transaction())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.autocommit = !this.autocommit;
                        cx.notify();
                    })),
            )
            .children(self.transactional().then(|| {
                let open = self.in_transaction();
                let control = |id: &'static str, label: &'static str, name: &str, word: &'static str, on: bool| {
                    button(id, label, name)
                        .disabled(running || !on)
                        .on_click(cx.listener(move |this, _, _, cx| this.control(word, cx)))
                };
                h_flex()
                    .gap_1()
                    .child(control("begin", "Begin", "play", "BEGIN", !open && !self.read_only))
                    .child(control("commit", "Commit", "check", "COMMIT", open))
                    .child(control("rollback", "Rollback", "undo-2", "ROLLBACK", open))
                    .child(control("end", "End", "square", "END", open).tooltip("End the transaction and keep it"))
            }))
            .child({
                let this = cx.entity();
                let chosen = self.row_limit;
                Button::new("row-limit")
                    .label(format!("Limit: {}", limit_name(chosen)))
                    .ghost()
                    .small()
                    .dropdown_caret(true)
                    .tooltip("Rows kept of a statement that has no LIMIT of its own")
                    .dropdown_menu(move |mut menu, _, _| {
                        for limit in LIMITS {
                            let this = this.clone();
                            menu = menu.item(PopupMenuItem::new(limit_name(limit)).checked(limit == chosen).on_click(
                                move |_, _, cx| {
                                    this.update(cx, |this, cx| {
                                        this.row_limit = limit;
                                        cx.emit(QueryEvent::Limit(limit));
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                        menu
                    })
            })
            .child(div().w_px().h_4().mx_1().bg(cx.theme().border))
            .child(
                button("format", "Format", "wand")
                    .tooltip("Format the selection or the script (Ctrl+Shift+F)")
                    .on_click(cx.listener(|this, _, window, cx| this.format(window, cx))),
            )
            .child(
                button("open", "Open", "folder-open")
                    .tooltip("Open a script file (Ctrl+O)")
                    .on_click(cx.listener(|this, _, window, cx| this.open_script(window, cx))),
            )
            .child(
                button("save-script", "Save", "save")
                    .tooltip("Save the script (Ctrl+S)")
                    .on_click(cx.listener(|this, _, _, cx| this.save_script(cx))),
            )
            .child(div().flex_1())
            .children(self.read_only.then(|| div().text_xs().text_color(cx.theme().danger).child("Read-only")))
    }

    fn results_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.table.read(cx).delegate().view.len();
        let total = self.results.get(self.current).map_or(0, |r| r.data.rows.len());
        let many = self.results.len() > 1;
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .children(many.then(|| {
                h_flex().gap_1().children((0..self.results.len()).map(|i| {
                    Button::new(("result", i))
                        .label(format!("Result {}", i + 1))
                        .tooltip(self.results[i].sql.chars().take(200).collect::<String>())
                        .ghost()
                        .small()
                        .selected(i == self.current)
                        .on_click(cx.listener(move |this, _, _, cx| this.show(i, cx)))
                }))
            }))
            .child(div().w_64().child(Input::new(&self.filter).small().cleanable(true)))
            .child(div().flex_1())
            .children(self.running.is_some().then(|| {
                h_flex().gap_2().items_center().child(Spinner::new().small()).child(
                    Button::new("cancel")
                        .label("Cancel")
                        .outline()
                        .xsmall()
                        .on_click(cx.listener(|this, _, _, _| this.cancel())),
                )
            }))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(if shown == total {
                format!("{total} rows")
            } else {
                format!("{shown} of {total} rows")
            }))
            .child(
                Button::new("export")
                    .label("Export")
                    .icon(icon("download"))
                    .ghost()
                    .small()
                    .disabled(total == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
            )
    }

    fn grid_view(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.results_bar(cx))
            .child(div().flex_1().min_h_0().child(DataTable::new(&self.table).bordered(false)))
            .into_any_element()
    }

    fn plan_view(&self, steps: &[plan::Step], cx: &mut Context<Self>) -> AnyElement {
        let choice = |id: &'static str, label: &'static str, table: bool| {
            Button::new(id).label(label).ghost().small().selected(self.plan_table == table).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.plan_table = table;
                    cx.notify();
                },
            ))
        };
        let bar = h_flex().gap_1().px_2().py_1().child(choice("plan-tree", "Tree", false)).child(choice(
            "plan-grid",
            "Table",
            true,
        ));
        let body = if self.plan_table {
            self.grid_view(cx)
        } else {
            div().flex_1().min_h_0().child(plan::tree(steps, cx)).into_any_element()
        };
        v_flex().flex_1().min_h_0().child(bar).child(body).into_any_element()
    }

    fn results(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = |text: String, color: Hsla| div().flex_none().p_3().text_sm().text_color(color).child(text);
        let error = self.error.clone().map(|e| message(e, cx.theme().danger));
        let body = match self.results.get(self.current) {
            None if error.is_some() => None,
            None => Some(
                message(
                    "Ctrl+Enter runs the statement at the cursor, F5 the whole script.".into(),
                    cx.theme().muted_foreground,
                )
                .into_any_element(),
            ),
            Some(ResultSet { plan: Some(steps), .. }) => Some(self.plan_view(steps, cx)),
            Some(set) if set.data.columns.is_empty() => {
                Some(message(set.message.clone(), cx.theme().foreground).into_any_element())
            }
            Some(_) => Some(self.grid_view(cx)),
        };
        v_flex().size_full().children(error).children(body).into_any_element()
    }
}

/// Choices of the row limit; 0 is no limit.
pub const LIMITS: [usize; 6] = [100, 500, 1000, 10_000, 100_000, 0];

pub fn limit_name(limit: usize) -> String {
    if limit == 0 { "No limit".into() } else { format!("{limit} rows") }
}

/// Runs one statement, reporting its result as it arrives and keeping at most `limit` rows of it.
async fn run_one(
    session: &mut dyn Session,
    statement: &str,
    opts: QueryOpts,
    limit: usize,
    progress: &UnboundedSender<Progress>,
) -> Result<(), DbError> {
    let (out, mut incoming) = tokio::sync::mpsc::channel(2);
    let collect = async move {
        let (mut kept, mut affected, mut more) = (0, None, false);
        while let Some(batch) = incoming.recv().await {
            let _ = match batch {
                Batch::Columns(columns) => progress.send(Progress::Columns(columns)),
                Batch::Affected(n) => {
                    affected = Some(n);
                    continue;
                }
                Batch::Rows(mut chunk) => {
                    more = chunk.len() > limit - kept;
                    chunk.truncate(limit - kept);
                    kept += chunk.len();
                    progress.send(Progress::Rows(chunk))
                }
            };
            // Dropping the receiver ends the query; one row more tells that there was more.
            if more {
                break;
            }
        }
        (kept, affected, more)
    };
    let (done, (kept, affected, more)) = tokio::join!(session.query(statement, opts, out), collect);
    done?;
    let message = match affected {
        Some(n) => format!("Done, {n} rows affected"),
        None if more => format!("First {limit} rows (row limit)"),
        None => format!("{kept} rows"),
    };
    let _ = progress.send(Progress::Done(message));
    Ok(())
}

/// The server's message, with the line of the editor where it is known.
fn describe(error: DbError, first_line: usize) -> String {
    match &error {
        DbError::Syntax { line: Some(line), .. } => {
            format!("Line {}: {error}", first_line + *line as usize)
        }
        _ => format!("Line {}: {error}", first_line + 1),
    }
}

/// The export format a file name asks for.
pub fn format_of(path: &std::path::Path) -> Format {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    match extension.as_str() {
        "tsv" => Format::Tsv,
        "json" => Format::Json,
        "sql" => Format::SqlInsert,
        "xlsx" => Format::Xlsx,
        "md" => Format::Markdown,
        _ => Format::Csv,
    }
}

pub fn home() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).unwrap_or_default()
}

fn tidy(sql: &str) -> String {
    let options = sqlformat::FormatOptions { uppercase: Some(true), ..Default::default() };
    sqlformat::format(sql, &sqlformat::QueryParams::None, &options)
}

/// Comments every line with `--`, or uncomments when all of them already are.
fn commented(lines: &str) -> String {
    let done = lines.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("--"));
    lines
        .split('\n')
        .map(|line| {
            let code = line.trim_start();
            let indent = &line[..line.len() - code.len()];
            if code.is_empty() {
                line.to_owned()
            } else if done {
                let rest = code.strip_prefix("--").unwrap_or(code);
                format!("{indent}{}", rest.strip_prefix(' ').unwrap_or(rest))
            } else {
                format!("{indent}-- {code}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .key_context("Query")
            .on_action(cx.listener(|this, _: &RunStatement, _, cx| this.run(false, cx)))
            .on_action(cx.listener(|this, _: &RunScript, _, cx| this.run(true, cx)))
            .on_action(cx.listener(|this, _: &Stop, _, _| this.cancel()))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleComment, window, cx| this.toggle_comment(window, cx)))
            .on_action(cx.listener(|this, _: &OpenScript, window, cx| this.open_script(window, cx)))
            .on_action(cx.listener(|this, _: &SaveScript, _, cx| this.save_script(cx)))
            .on_action(cx.listener(|this, _: &CopyCell, _, cx| {
                menus::used("Copy cell", cx);
                this.copy(|g, r, c| g.value(r, Grid::data_column(c)?).and_then(plain), cx);
            }))
            .on_action(cx.listener(|this, _: &CopyRow, _, cx| {
                menus::used("Copy row", cx);
                this.copy(|g, r, _| g.row_tsv(r), cx);
            }))
            .on_action(cx.listener(|this, _: &CopyRowJson, _, cx| {
                menus::used("Copy row as JSON", cx);
                this.copy(|g, r, _| g.row_json(r), cx);
            }))
            .on_action(cx.listener(|this, _: &CopyRowInsert, _, cx| {
                menus::used("Copy row as INSERT", cx);
                let dialect = this.dialect;
                this.copy(move |g, r, _| g.row_insert(r, dialect), cx);
            }))
            .on_action(cx.listener(|this, _: &CopyAll, _, cx| {
                menus::used("Copy all rows", cx);
                this.copy(|g, _, _| Some(g.all_tsv()), cx);
            }))
            .on_action(cx.listener(|this, _: &ReloadResult, _, cx| {
                if let Some(sql) = this.results.get(this.current).map(|r| r.sql.clone()) {
                    this.start(vec![(0, sql)], cx);
                }
            }))
            .child(self.toolbar(cx))
            .children(self.confirmation(cx))
            .children(self.in_transaction().then(|| {
                let this = cx.entity();
                let other = this.clone();
                tx::banner(
                    move |_, _, cx| this.update(cx, |this, cx| this.control("COMMIT", cx)),
                    move |_, _, cx| other.update(cx, |this, cx| this.control("ROLLBACK", cx)),
                    cx,
                )
            }))
            .child(
                v_resizable("query-split")
                    .child(
                        resizable_panel().size(px(240.)).child(
                            div()
                                .size_full()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_size(px(13.))
                                .child(Editor::new(&self.editor).h(relative(1.)).appearance(false)),
                        ),
                    )
                    .child(resizable_panel().child(self.results(cx))),
            )
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::{commented, tidy};

    #[test]
    fn comments_toggle_and_sql_is_formatted() {
        let text = "SELECT 1\n\n  FROM t";
        assert_eq!(commented(text), "-- SELECT 1\n\n  -- FROM t");
        assert_eq!(commented(&commented(text)), text);
        assert!(tidy("select a,b from t where a=1").starts_with("SELECT\n"));
    }
}
