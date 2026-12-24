//! The editable view of one table: pages, filter, sort, inline edits kept until Apply.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use sqv_core::edit::{self, Cell, Statement};
use sqv_core::transfer::plain;
use sqv_core::{DataSet, DbError, Dialect, Row, Table, Value, sql};

use crate::query::home;
use crate::tool::{self, Ctx, ToolEvent, button, icon_button};

const PAGE: usize = 200;
const WIDTH: f32 = 170.;

/// One pending statement and the row it is about.
enum Target {
    Update(usize),
    Delete(usize),
    Insert(usize),
}

pub struct DataTab {
    ctx: Ctx,
    table: Table,
    filter: Entity<InputState>,
    editor: Entity<InputState>,
    /// The cell the editor sits in.
    editing: Option<(usize, usize)>,
    selected: Option<(usize, usize)>,
    offset: usize,
    more: bool,
    sort: Option<(usize, bool)>,
    rows: Vec<Row>,
    /// Columns of the result, which can differ from the catalog's after a change.
    names: Vec<String>,
    edits: BTreeMap<(usize, usize), Cell>,
    deleted: BTreeSet<usize>,
    /// Rows already deleted on the server.
    gone: BTreeSet<usize>,
    added: Vec<Vec<Cell>>,
    /// Edit a table without a key by matching every column.
    keyless: bool,
    busy: bool,
    message: String,
    failed: bool,
    dirty: bool,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for DataTab {}

/// Columns that identify a row: the primary key, else a unique index over columns without NULL.
fn key_columns(table: &Table) -> Vec<String> {
    if !table.primary_key.is_empty() {
        return table.primary_key.clone();
    }
    let not_null = |name: &str| table.columns.iter().any(|c| c.name == name && !c.nullable);
    table
        .indexes
        .iter()
        .find(|i| i.unique && i.predicate.is_none() && i.columns.iter().all(|c| not_null(&c.name)))
        .map(|i| i.columns.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default()
}

impl DataTab {
    pub fn new(ctx: Ctx, table: Table, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = tool::input(window, cx, "WHERE condition, for example salary > 1000", "");
        let editor = tool::input(window, cx, "", "");
        let events = vec![
            cx.subscribe_in(&filter, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) && !this.pending() {
                    this.offset = 0;
                    this.load(cx);
                }
            }),
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit(cx);
                }
            }),
        ];
        let mut tab = Self {
            names: table.columns.iter().map(|c| c.name.clone()).collect(),
            ctx,
            table,
            filter,
            editor,
            editing: None,
            selected: None,
            offset: 0,
            more: false,
            sort: None,
            rows: Vec::new(),
            edits: BTreeMap::new(),
            deleted: BTreeSet::new(),
            gone: BTreeSet::new(),
            added: Vec::new(),
            keyless: false,
            busy: false,
            message: String::new(),
            failed: false,
            dirty: false,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            _events: events,
        };
        tab.load(cx);
        tab
    }

    fn pending(&self) -> bool {
        !(self.edits.is_empty() && self.deleted.is_empty() && self.added.is_empty())
    }

    fn name(&self) -> String {
        self.ctx.dialect.qualify(self.table.schema.as_deref(), &self.table.name)
    }

    /// Why cells cannot be changed, if they cannot.
    fn locked(&self) -> Option<&'static str> {
        if self.ctx.read_only {
            Some("Read-only connection.")
        } else if self.ctx.dialect == Dialect::ClickHouse {
            Some("ClickHouse changes rows with asynchronous mutations; write them in the SQL editor.")
        } else if key_columns(&self.table).is_empty() && !self.keyless {
            Some("This table has no key, so a change cannot be aimed at one row.")
        } else {
            None
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let dialect = self.ctx.dialect;
        let order = match self.sort {
            Some((column, descending)) => self
                .names
                .get(column)
                .map_or_else(String::new, |c| format!("{}{}", dialect.quote(c), if descending { " DESC" } else { "" })),
            None => key_columns(&self.table).iter().map(|c| dialect.quote(c)).collect::<Vec<_>>().join(", "),
        };
        let filter = tool::text(&self.filter, cx);
        let query = edit::page(dialect, &self.name(), &filter, &order, self.offset, PAGE + 1);
        let (connection, offset) = (self.ctx.connection.clone(), self.offset);
        self.busy = true;
        self.editing = None;
        (self.message, self.failed) = (String::new(), false);
        tool::run(
            cx,
            async move {
                // The filter is the user's own SQL; it must not smuggle in a second statement.
                let query = sql::single(dialect, &query)?;
                let mut data: DataSet = tool::fetch(connection.driver.as_ref(), &query).await?;
                // shortcut: ODBC has no common paging, so earlier pages are read and dropped.
                if dialect == Dialect::Ansi {
                    data.rows = data.rows.into_iter().skip(offset).take(PAGE + 1).collect();
                }
                Ok(data)
            },
            |this, result, _| {
                this.busy = false;
                match result {
                    Ok(mut data) => {
                        this.more = data.rows.len() > PAGE;
                        data.rows.truncate(PAGE);
                        if !data.columns.is_empty() {
                            this.names = data.columns.into_iter().map(|c| c.name).collect();
                        }
                        this.rows = data.rows;
                        this.gone.clear();
                        this.selected = None;
                        this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    }
                    Err(e) => (this.message, this.failed) = (e.to_string(), true),
                }
            },
        );
        cx.notify();
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        let dirty = self.pending();
        if dirty != self.dirty {
            self.dirty = dirty;
            cx.emit(ToolEvent::Dirty(dirty));
        }
        cx.notify();
    }

    /// Indexes of the rows shown: loaded ones still on the server, then new ones.
    fn shown(&self) -> Vec<usize> {
        (0..self.rows.len())
            .filter(|i| !self.gone.contains(i))
            .chain(self.rows.len()..self.rows.len() + self.added.len())
            .collect()
    }

    fn cell(&self, row: usize, column: usize) -> Cell {
        if row >= self.rows.len() {
            return self.added.get(row - self.rows.len()).and_then(|r| r.get(column)).cloned().flatten();
        }
        match self.edits.get(&(row, column)) {
            Some(cell) => cell.clone(),
            None => self.rows[row].get(column).cloned(),
        }
    }

    fn set(&mut self, row: usize, column: usize, cell: Cell, cx: &mut Context<Self>) {
        if let Some(why) = self.locked() {
            (self.message, self.failed) = (why.into(), true);
        } else if row >= self.rows.len() {
            if let Some(slot) = self.added.get_mut(row - self.rows.len()).and_then(|r| r.get_mut(column)) {
                *slot = cell;
            }
        } else if cell.as_ref() == self.rows[row].get(column) {
            self.edits.remove(&(row, column));
        } else {
            self.edits.insert((row, column), cell);
        }
        self.changed(cx);
    }

    fn start_edit(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        if let Some(why) = self.locked() {
            (self.message, self.failed) = (why.into(), true);
            cx.notify();
            return;
        }
        if matches!(self.cell(row, column), Some(Value::Bytes(_))) {
            (self.message, self.failed) = ("Binary values are changed with Load file.".into(), true);
            cx.notify();
            return;
        }
        let text = self.cell(row, column).as_ref().and_then(plain).unwrap_or_default();
        self.editor.update(cx, |editor, cx| {
            editor.set_value(text, window, cx);
            editor.focus(window, cx);
        });
        self.editing = Some((row, column));
        cx.notify();
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some((row, column)) = self.editing.take() else { return };
        let text = self.editor.read(cx).value().to_string();
        let before = self.cell(row, column);
        // Untouched cells keep their typed value; NULL stays NULL while the box stays empty.
        if before.as_ref().and_then(plain).unwrap_or_default() != text {
            self.set(row, column, Some(Value::Text(text)), cx);
        }
        cx.notify();
    }

    fn add_row(&mut self, values: Vec<Cell>, cx: &mut Context<Self>) {
        if self.ctx.read_only || self.ctx.dialect == Dialect::ClickHouse {
            (self.message, self.failed) = (self.locked().unwrap_or_default().into(), true);
        } else {
            let mut row = values;
            row.resize(self.names.len(), None);
            self.added.push(row);
            self.scroll.scroll_to_item(self.shown().len().saturating_sub(1), ScrollStrategy::Top);
        }
        self.changed(cx);
    }

    fn delete_row(&mut self, cx: &mut Context<Self>) {
        let Some((row, _)) = self.selected else { return };
        self.editing = None;
        if row >= self.rows.len() {
            if row - self.rows.len() < self.added.len() {
                self.added.remove(row - self.rows.len());
                self.selected = None;
            }
        } else if let Some(why) = self.locked() {
            (self.message, self.failed) = (why.into(), true);
        } else if !self.deleted.remove(&row) {
            self.deleted.insert(row);
        }
        self.changed(cx);
    }

    /// Tab separated lines become new rows; `NULL` means NULL, an empty field the default.
    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else { return };
        for line in text.lines().filter(|l| !l.is_empty()) {
            let values = line
                .split('\t')
                .map(|field| match field {
                    "" => None,
                    "NULL" => Some(Value::Null),
                    text => Some(Value::Text(text.to_owned())),
                })
                .collect();
            self.add_row(values, cx);
        }
    }

    fn copy_row(&mut self, cx: &mut Context<Self>) {
        let Some((row, _)) = self.selected else { return };
        let line: Vec<String> = (0..self.names.len())
            .map(|c| match self.cell(row, c) {
                None => String::new(),
                Some(v) => plain(&v).unwrap_or_else(|| "NULL".into()).replace(['\t', '\r', '\n'], " "),
            })
            .collect();
        cx.write_to_clipboard(ClipboardItem::new_string(line.join("\t")));
    }

    fn load_file(&mut self, cx: &mut Context<Self>) {
        let Some((row, column)) = self.selected else { return };
        let chosen =
            cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let read = cx.background_executor().spawn(async move { std::fs::read(path) }).await;
            let _ = this.update(cx, |this, cx| match read {
                Ok(bytes) => this.set(row, column, Some(Value::Bytes(bytes)), cx),
                Err(e) => {
                    (this.message, this.failed) = (e.to_string(), true);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn save_file(&mut self, cx: &mut Context<Self>) {
        let Some((row, column)) = self.selected else { return };
        let Some(value) = self.cell(row, column) else { return };
        let bytes = match value {
            Value::Bytes(bytes) => bytes,
            other => plain(&other).unwrap_or_default().into_bytes(),
        };
        let chosen = cx.prompt_for_new_path(&home(), Some("value"));
        cx.background_spawn(async move {
            let Ok(Ok(Some(path))) = chosen.await else { return Ok(()) };
            std::fs::write(path, bytes)
        })
        .detach_and_log_err(cx);
    }

    fn statements(&self) -> Vec<(Target, Statement)> {
        let d = self.ctx.dialect;
        let mut key = key_columns(&self.table);
        if key.is_empty() {
            key = self.names.clone();
        }
        let name = self.name();
        let columns = &self.table.columns;
        let key_of = |row: usize| -> Vec<(&str, &Value)> {
            self.names
                .iter()
                .zip(&self.rows[row])
                .filter(|(n, _)| key.contains(n))
                .map(|(n, v)| (n.as_str(), v))
                .collect()
        };
        let mut out = Vec::new();
        for &row in &self.deleted {
            out.push((Target::Delete(row), edit::delete(d, &name, columns, &key_of(row))));
        }
        let rows: BTreeSet<usize> = self.edits.keys().map(|k| k.0).filter(|r| !self.deleted.contains(r)).collect();
        for row in rows {
            let set: Vec<(&str, &Cell)> = self
                .edits
                .range((row, 0)..(row + 1, 0))
                .filter_map(|(&(_, c), v)| Some((self.names.get(c)?.as_str(), v)))
                .collect();
            out.push((Target::Update(row), edit::update(d, &name, columns, &set, &key_of(row))));
        }
        for (i, row) in self.added.iter().enumerate() {
            let cells: Vec<(&str, &Cell)> = self.names.iter().map(String::as_str).zip(row).collect();
            out.push((Target::Insert(i), edit::insert(d, &name, columns, &cells)));
        }
        out
    }

    /// Runs the pending statements one by one and stops at the first that fails; the ones that
    /// worked are taken off the list, the rest stay.
    fn apply(&mut self, cx: &mut Context<Self>) {
        self.commit(cx);
        if let Err(e) = self.ctx.writable() {
            (self.message, self.failed) = (e.to_string(), true);
            return;
        }
        let statements = self.statements();
        let connection = self.ctx.connection.clone();
        self.busy = true;
        tool::run(
            cx,
            async move {
                let mut done = Vec::new();
                let mut error = None;
                for (target, statement) in statements {
                    let outcome =
                        connection.driver.execute_bound(&statement.sql, &statement.params).await.and_then(|r| {
                            match target {
                                Target::Update(_) | Target::Delete(_) if r.rows_affected == 0 => {
                                    Err(DbError::Other("no row matched; it was changed or removed meanwhile".into()))
                                }
                                _ => Ok(()),
                            }
                        });
                    match outcome {
                        Ok(()) => done.push(target),
                        Err(e) => {
                            let row = match target {
                                Target::Update(r) | Target::Delete(r) => format!("row {}", r + 1),
                                Target::Insert(i) => format!("new row {}", i + 1),
                            };
                            error = Some(format!("Failed on {row}: {e}"));
                            break;
                        }
                    }
                }
                Ok((done, error))
            },
            |this, result, cx| {
                this.busy = false;
                let (done, error) = match result {
                    Ok(found) => found,
                    Err(e) => (Vec::new(), Some(e.to_string())),
                };
                let count = done.len();
                let mut inserted = 0;
                for target in done {
                    match target {
                        Target::Delete(row) => {
                            this.deleted.remove(&row);
                            this.gone.insert(row);
                            this.edits.retain(|k, _| k.0 != row);
                        }
                        Target::Update(row) => {
                            let columns: Vec<usize> =
                                this.edits.range((row, 0)..(row + 1, 0)).map(|(k, _)| k.1).collect();
                            for column in columns {
                                if let Some(cell) = this.edits.remove(&(row, column))
                                    && let Some(slot) = this.rows[row].get_mut(column)
                                {
                                    *slot = cell.unwrap_or(Value::Null);
                                }
                            }
                        }
                        Target::Insert(_) => inserted += 1,
                    }
                }
                this.added.drain(..inserted);
                this.changed(cx);
                match error {
                    Some(error) => (this.message, this.failed) = (error, true),
                    None => {
                        // Defaults and generated values show only after reading again.
                        this.load(cx);
                        this.message = format!("Applied {count} changes.");
                    }
                }
            },
        );
    }

    fn discard(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        self.edits.clear();
        self.deleted.clear();
        self.added.clear();
        (self.message, self.failed) = (String::new(), false);
        self.changed(cx);
    }

    fn render_rows(&mut self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        let shown = self.shown();
        let theme = cx.theme().clone();
        range
            .filter_map(|i| shown.get(i).copied())
            .map(|row| {
                let new = row >= self.rows.len();
                let deleted = self.deleted.contains(&row);
                let number = if new { "new".to_owned() } else { (self.offset + row + 1).to_string() };
                let cells = (0..self.names.len()).map(|column| {
                    let cell = self.cell(row, column);
                    let null = matches!(cell, Some(Value::Null) | None);
                    let text = match &cell {
                        None => "default".to_owned(),
                        Some(v) => plain(v).map_or_else(
                            || "NULL".into(),
                            |t| t.chars().take(100).map(|c| if c.is_control() { ' ' } else { c }).collect(),
                        ),
                    };
                    let selected = self.selected == Some((row, column));
                    let edited = self.edits.contains_key(&(row, column));
                    div()
                        .id(("cell", row * self.names.len() + column))
                        .w(px(WIDTH))
                        .h_full()
                        .flex_none()
                        .px_2()
                        .flex()
                        .items_center()
                        .border_r_1()
                        .border_color(theme.border)
                        .when(edited, |d| d.bg(theme.primary.opacity(0.22)))
                        .when(selected, |d| d.bg(theme.list_active).border_1().border_color(theme.primary))
                        .map(|d| {
                            if self.editing == Some((row, column)) {
                                d.px_0().child(Input::new(&self.editor).small())
                            } else {
                                d.child(
                                    div()
                                        .truncate()
                                        .when(null, |d| d.italic().text_color(theme.muted_foreground))
                                        .when(deleted, |d| d.line_through())
                                        .child(text),
                                )
                            }
                        })
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if this.editing == Some((row, column)) {
                                return;
                            }
                            this.selected = Some((row, column));
                            if event.click_count() == 2 {
                                this.start_edit(row, column, window, cx);
                            } else {
                                this.commit(cx);
                                this.focus.focus(window, cx);
                                cx.notify();
                            }
                        }))
                });
                h_flex()
                    .id(("row", row))
                    .h(px(28.))
                    .flex_none()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(12.5))
                    .border_b_1()
                    .border_color(theme.border)
                    .when(new, |d| d.bg(theme.success.opacity(0.15)))
                    .when(deleted, |d| d.bg(theme.danger.opacity(0.2)))
                    .child(div().w(px(56.)).flex_none().px_2().text_color(theme.muted_foreground).child(number))
                    .children(cells)
            })
            .collect()
    }
}

impl Render for DataTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.pending();
        let idle = !self.busy;
        let locked = self.locked();
        let selected = self.selected.is_some();
        let changes = self.deleted.len()
            + self.added.len()
            + self.edits.keys().map(|k| k.0).filter(|r| !self.deleted.contains(r)).collect::<BTreeSet<_>>().len();
        let keyless = key_columns(&self.table).is_empty() && !self.ctx.read_only;
        let first = tool::bar(cx)
            .child(tool::heading(self.table.name.clone()))
            .child(div().w(px(360.)).child(Input::new(&self.filter).small().cleanable(true)))
            .child(button("filter", "Filter").disabled(!idle || pending).on_click(cx.listener(|this, _, _, cx| {
                this.offset = 0;
                this.load(cx);
            })))
            .child(
                icon_button("previous", "arrow-left", "Previous page")
                    .disabled(!idle || pending || self.offset == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.offset = this.offset.saturating_sub(PAGE);
                        this.load(cx);
                    })),
            )
            .child(div().text_xs().child(format!("Page {}", self.offset / PAGE + 1)))
            .child(icon_button("next", "arrow-right", "Next page").disabled(!idle || pending || !self.more).on_click(
                cx.listener(|this, _, _, cx| {
                    this.offset += PAGE;
                    this.load(cx);
                }),
            ))
            .child(
                icon_button("reload", "refresh-cw", "Read the page again")
                    .disabled(!idle || pending)
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            );
        let second = tool::bar(cx)
            .child(button("add", "Add row").on_click(cx.listener(|this, _, _, cx| this.add_row(Vec::new(), cx))))
            .child(
                button("delete", "Delete row")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.delete_row(cx))),
            )
            .child(button("null", "Set NULL").disabled(!selected).on_click(cx.listener(|this, _, _, cx| {
                if let Some((row, column)) = this.selected {
                    this.editing = None;
                    this.set(row, column, Some(Value::Null), cx);
                }
            })))
            .child(
                // SQLite cannot set a column back to its default in an UPDATE.
                button("default", "Set default")
                    .disabled(
                        !self
                            .selected
                            .is_some_and(|(r, _)| r >= self.rows.len() || self.ctx.dialect != Dialect::Sqlite),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some((row, column)) = this.selected {
                            this.editing = None;
                            this.set(row, column, None, cx);
                        }
                    })),
            )
            .child(
                button("copy", "Copy row")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.copy_row(cx))),
            )
            .child(button("paste", "Paste rows").on_click(cx.listener(|this, _, _, cx| this.paste(cx))))
            .child(
                button("load-file", "Load file")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.load_file(cx))),
            )
            .child(
                button("save-file", "Save value")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.save_file(cx))),
            )
            .child(div().flex_1())
            .child(
                button("apply", &format!("Apply ({changes})"))
                    .primary()
                    .disabled(!idle || !pending)
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            )
            .child(button("sql", "Show SQL").disabled(!pending).on_click(cx.listener(|this, _, _, cx| {
                let d = this.ctx.dialect;
                let statements: Vec<String> = this.statements().iter().map(|(_, s)| s.script(d)).collect();
                cx.emit(ToolEvent::Sql(tool::script(&statements)));
            })))
            .child(
                button("discard", "Discard")
                    .disabled(!idle || !pending)
                    .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
            );

        let total = 56. + WIDTH * self.names.len() as f32;
        let header = h_flex()
            .h(px(30.))
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted)
            .text_sm()
            .child(div().w(px(56.)).flex_none().px_2().child("#"))
            .children(self.names.iter().enumerate().map(|(i, name)| {
                let mark = match self.sort {
                    Some((c, false)) if c == i => "  ▲",
                    Some((c, true)) if c == i => "  ▼",
                    _ => "",
                };
                div()
                    .id(("head", i))
                    .w(px(WIDTH))
                    .flex_none()
                    .px_2()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .child(format!("{name}{mark}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.pending() {
                            (this.message, this.failed) = ("Apply or discard before sorting.".into(), true);
                            cx.notify();
                            return;
                        }
                        this.sort = match this.sort {
                            Some((c, false)) if c == i => Some((i, true)),
                            Some((c, true)) if c == i => None,
                            _ => Some((i, false)),
                        };
                        this.offset = 0;
                        this.load(cx);
                    }))
            }));
        let count = self.shown().len();
        let list = uniform_list("rows", count, cx.processor(Self::render_rows)).flex_1().track_scroll(&self.scroll);
        let message = if self.message.is_empty() {
            let note = locked.map_or("Double-click a cell to edit it.".to_owned(), str::to_owned);
            format!("{count} rows. {}", if self.busy { "Working…".to_owned() } else { note })
        } else {
            self.message.clone()
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.editing.take().is_some() {
                    cx.notify();
                }
            }))
            .child(first)
            .child(second)
            .children(keyless.then(|| {
                tool::bar(cx)
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().danger)
                            .child("No primary key: a change is matched on every column and also hits identical rows."),
                    )
                    .child(button("keyless", "Edit anyway").selected(self.keyless).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.keyless = !this.keyless;
                            this.discard(cx);
                        },
                    )))
            }))
            .child(
                div()
                    .id("sheet")
                    .flex_1()
                    .min_h_0()
                    .overflow_x_scroll()
                    .child(v_flex().h_full().w(px(total)).child(header).child(list)),
            )
            .child(tool::status(&message, self.failed, cx))
    }
}
