//! An editor tab: SQL text, its own database session and the results.

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, resizable_panel, v_flex, v_resizable,
};
use gpui_kit::*;
use sqv_core::transfer::{Format, InsertTarget, TextOptions, export, plain};
use sqv_core::{Batch, CancelToken, DbError, Dialect, QueryOpts, QueryResult, ResultColumn, Session, sql};
use sqv_drivers::Connection;
use tokio::sync::Mutex;

use crate::grid::{CopyAll, CopyCell, CopyRow, CopyRowInsert, CopyRowJson, Data, Grid};
use crate::{icon, rt};

actions!(query, [RunStatement, RunScript, Stop]);

pub enum QueryEvent {
    /// Statements that ran without error.
    Ran(Vec<String>),
    /// A statement may have changed the schema.
    SchemaChanged(String),
}

struct ResultSet {
    sql: String,
    data: Arc<Data>,
    message: String,
}

struct Outcome {
    results: Vec<ResultSet>,
    ran: Vec<String>,
    error: Option<String>,
    in_transaction: bool,
}

pub struct Selected {
    pub column: String,
    pub data_type: String,
    pub value: Option<String>,
}

type SharedSession = Arc<Mutex<Option<Box<dyn Session>>>>;

pub struct QueryTab {
    pub connection_id: Option<String>,
    connection: Option<Arc<Connection>>,
    dialect: Dialect,
    read_only: bool,
    pub editor: Entity<EditorState>,
    table: Entity<TableState<Grid>>,
    filter: Entity<InputState>,
    session: SharedSession,
    results: Vec<ResultSet>,
    current: usize,
    running: Option<CancelToken>,
    error: Option<String>,
    autocommit: bool,
    pub in_transaction: bool,
    row_limit: usize,
    pub selected: Option<Selected>,
    pub status: String,
    _events: Vec<Subscription>,
}

impl EventEmitter<QueryEvent> for QueryTab {}

impl QueryTab {
    pub fn new(connection_id: Option<String>, text: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").default_value(text));
        let table = cx.new(|cx| TableState::new(Grid::default(), window, cx).cell_selectable(true).col_movable(false));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter rows"));
        let events = vec![
            cx.subscribe_in(&filter, window, |this, filter, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = filter.read(cx).value();
                    this.table.update(cx, |table, cx| {
                        table.delegate_mut().set_filter(&text);
                        table.refresh(cx);
                    });
                }
            }),
            cx.subscribe_in(&table, window, |this, table, event: &TableEvent, _, cx| {
                if let TableEvent::SelectCell(row, column) | TableEvent::RightClickedCell(row, column) = *event {
                    let grid = table.read(cx).delegate();
                    this.selected = grid.data.columns.get(column).map(|c| Selected {
                        column: c.name.clone(),
                        data_type: c.data_type.clone(),
                        value: grid.value(row, column).and_then(plain),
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
            editor,
            table,
            filter,
            session: Arc::default(),
            results: Vec::new(),
            current: 0,
            running: None,
            error: None,
            autocommit: true,
            in_transaction: false,
            row_limit: 1000,
            selected: None,
            status: String::new(),
            _events: events,
        }
    }

    /// Binds the tab to a connection, or unbinds it with `None`.
    pub fn connect(&mut self, connection: Option<(Arc<Connection>, Dialect, bool)>, row_limit: usize) {
        self.row_limit = row_limit;
        let (connection, dialect, read_only) = match connection {
            Some((c, d, r)) => (Some(c), d, r),
            None => (None, Dialect::Ansi, false),
        };
        let same = matches!((&self.connection, &connection), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
        if !same {
            self.close();
            self.session = Arc::default();
            self.in_transaction = false;
        }
        (self.connection, self.dialect, self.read_only) = (connection, dialect, read_only);
    }

    /// Stops what runs and rolls back what is open.
    pub fn close(&mut self) {
        self.cancel();
        let session = self.session.clone();
        rt().spawn(async move {
            if let Some(session) = session.lock().await.take() {
                let _ = session.finish().await;
            }
        });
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

    /// Runs statements, each with the editor line it starts on.
    fn start(&mut self, statements: Vec<(usize, String)>, cx: &mut Context<Self>) {
        if self.running.is_some() || statements.is_empty() {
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
        self.results.clear();
        self.selected = None;
        self.status = "Running…".into();
        let session = self.session.clone();
        let (autocommit, in_transaction, limit) = (self.autocommit, self.in_transaction, self.row_limit.max(1));
        let dialect = self.dialect;
        let started = Instant::now();
        let task = rt().spawn(async move {
            let mut slot = session.lock().await;
            let mut outcome = Outcome { results: Vec::new(), ran: Vec::new(), error: None, in_transaction };
            if slot.is_none() {
                match connection.driver.session().await {
                    Ok(new) => *slot = Some(new),
                    Err(e) => {
                        outcome.error = Some(e.to_string());
                        return outcome;
                    }
                }
            }
            let Some(session) = slot.as_mut() else { return outcome };
            for (line, statement) in statements {
                let word = sql::first_word(&statement);
                let controls = ["BEGIN", "START", "COMMIT", "ROLLBACK", "END", "SET"].contains(&word.as_str());
                if !autocommit && !outcome.in_transaction && !controls {
                    let begin = if dialect == Dialect::MsSql { "BEGIN TRANSACTION" } else { "BEGIN" };
                    if let Err(e) = session.execute(begin).await {
                        outcome.error = Some(e.to_string());
                        break;
                    }
                    outcome.in_transaction = true;
                }
                let opts = QueryOpts { cancel: token.clone(), ..Default::default() };
                match run_one(session.as_mut(), &statement, opts, limit).await {
                    Ok(set) => {
                        let upper = statement.to_ascii_uppercase();
                        match word.as_str() {
                            // In T-SQL `BEGIN` alone only opens a block.
                            "BEGIN" if dialect == Dialect::MsSql && !upper.contains("TRAN") => {}
                            "BEGIN" | "START" => outcome.in_transaction = true,
                            "COMMIT" | "END" => outcome.in_transaction = false,
                            "ROLLBACK" if !upper.contains(" TO ") => {
                                outcome.in_transaction = false;
                            }
                            _ => {}
                        }
                        outcome.ran.push(statement);
                        outcome.results.push(set);
                    }
                    Err(e) => {
                        // Cancelling on SQL Server closes the connection, which rolls back.
                        if dialect == Dialect::MsSql && matches!(e, DbError::Cancelled) {
                            outcome.in_transaction = false;
                        }
                        outcome.error = Some(describe(e, line));
                        break;
                    }
                }
            }
            outcome
        });
        cx.spawn(async move |this, cx| {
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

    fn finished(&mut self, outcome: Outcome, started: Instant, cx: &mut Context<Self>) {
        self.in_transaction = outcome.in_transaction;
        self.error = outcome.error;
        let elapsed = started.elapsed();
        self.status = match outcome.results.last() {
            _ if self.error.is_some() => "Failed".into(),
            Some(last) => format!("{}  ·  {:.3} s", last.message, elapsed.as_secs_f64()),
            None => String::new(),
        };
        if !outcome.results.is_empty() {
            self.results = outcome.results;
            // The last result with rows is what the user most likely wants.
            let last = self.results.iter().rposition(|r| !r.data.columns.is_empty()).unwrap_or(self.results.len() - 1);
            self.show(last, cx);
        }
        let changes_schema = |s: &String| ["CREATE", "DROP", "ALTER", "RENAME"].contains(&sql::first_word(s).as_str());
        if outcome.ran.iter().any(changes_schema)
            && let Some(id) = &self.connection_id
        {
            cx.emit(QueryEvent::SchemaChanged(id.clone()));
        }
        cx.emit(QueryEvent::Ran(outcome.ran));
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
        let folder = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&folder, Some("result.csv"));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
            let format = match extension.as_str() {
                "tsv" => Format::Tsv,
                "json" => Format::Json,
                "sql" => Format::SqlInsert,
                "xlsx" => Format::Xlsx,
                _ => Format::Csv,
            };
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

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running.is_some();
        let button = |id: &'static str, label: &'static str, name: &str| {
            Button::new(id).label(label).icon(icon(name)).ghost().small()
        };
        h_flex()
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
            .child(div().w_px().h_4().mx_1().bg(cx.theme().border))
            .child(
                Button::new("autocommit")
                    .label("Auto-commit")
                    .ghost()
                    .small()
                    .selected(self.autocommit)
                    .disabled(running || self.in_transaction)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.autocommit = !this.autocommit;
                        cx.notify();
                    })),
            )
            .child(
                button("commit", "Commit", "check")
                    .disabled(running || !self.in_transaction)
                    .on_click(cx.listener(|this, _, _, cx| this.start(vec![(0, "COMMIT".into())], cx))),
            )
            .child(
                button("rollback", "Rollback", "undo-2")
                    .disabled(running || !self.in_transaction)
                    .on_click(cx.listener(|this, _, _, cx| this.start(vec![(0, "ROLLBACK".into())], cx))),
            )
            .child(div().flex_1())
            .children(self.read_only.then(|| div().text_xs().text_color(cx.theme().danger).child("Read-only")))
            .children(
                self.in_transaction.then(|| div().text_xs().text_color(cx.theme().primary).child("Transaction open")),
            )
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
            Some(set) if set.data.columns.is_empty() => {
                Some(message(set.message.clone(), cx.theme().foreground).into_any_element())
            }
            Some(_) => Some(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.results_bar(cx))
                    .child(div().flex_1().min_h_0().child(DataTable::new(&self.table).bordered(false)))
                    .into_any_element(),
            ),
        };
        v_flex().size_full().children(error).children(body).into_any_element()
    }
}

/// Runs one statement and keeps at most `limit` rows of it.
async fn run_one(
    session: &mut dyn Session,
    statement: &str,
    opts: QueryOpts,
    limit: usize,
) -> Result<ResultSet, DbError> {
    let (out, mut incoming) = tokio::sync::mpsc::channel(2);
    let collect = async move {
        let mut columns: Vec<ResultColumn> = Vec::new();
        let mut rows = Vec::new();
        let mut affected = None;
        while let Some(batch) = incoming.recv().await {
            match batch {
                Batch::Columns(c) => columns = c,
                Batch::Affected(n) => affected = Some(n),
                Batch::Rows(chunk) => {
                    rows.extend(chunk);
                    // Dropping the receiver ends the query; one row more tells that there was more.
                    if rows.len() > limit {
                        break;
                    }
                }
            }
        }
        (columns, rows, affected)
    };
    let (done, (columns, mut rows, affected)) = tokio::join!(session.query(statement, opts, out), collect);
    done?;
    let message = if let Some(n) = affected {
        format!("Done, {n} rows affected")
    } else if rows.len() > limit {
        rows.truncate(limit);
        format!("First {limit} rows (row limit)")
    } else {
        format!("{} rows", rows.len())
    };
    Ok(ResultSet { sql: statement.to_owned(), data: Arc::new(Data { columns, rows }), message })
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

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .key_context("Query")
            .on_action(cx.listener(|this, _: &RunStatement, _, cx| this.run(false, cx)))
            .on_action(cx.listener(|this, _: &RunScript, _, cx| this.run(true, cx)))
            .on_action(cx.listener(|this, _: &Stop, _, _| this.cancel()))
            .on_action(cx.listener(|this, _: &CopyCell, _, cx| this.copy(|g, r, c| g.value(r, c).and_then(plain), cx)))
            .on_action(cx.listener(|this, _: &CopyRow, _, cx| this.copy(|g, r, _| g.row_tsv(r), cx)))
            .on_action(cx.listener(|this, _: &CopyRowJson, _, cx| this.copy(|g, r, _| g.row_json(r), cx)))
            .on_action(cx.listener(|this, _: &CopyRowInsert, _, cx| {
                let dialect = this.dialect;
                this.copy(move |g, r, _| g.row_insert(r, dialect), cx)
            }))
            .on_action(cx.listener(|this, _: &CopyAll, _, cx| this.copy(|g, _, _| Some(g.all_tsv()), cx)))
            .child(self.toolbar(cx))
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
