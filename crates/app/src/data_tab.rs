//! The editable view of one table: pages, filter, sort, inline edits kept until Apply.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use dbms_core::edit::{self, Cell, Statement};
use dbms_core::transfer::plain;
use dbms_core::{DataSet, DbError, Dialect, Row, Table, Value, sql};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{IndentInline, Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::query::{Selected, home, read_rows};
use crate::tool::{self, Ctx, ToolEvent, button, icon_button};
use crate::{icon, menus, tx};

/// Width of the row-number column.
const NUMBER: f32 = 56.;

actions!(data, [SaveData]);

/// One pending statement and the row it is about.
enum Target {
    Update(usize),
    Delete(usize),
    Insert(usize),
}

/// The query a result grid came from, instead of the pages of the table.
pub struct Source {
    pub sql: String,
    /// The query tab's own session.
    pub session: Arc<tx::Tx>,
    pub limit: usize,
}

pub struct DataTab {
    source: Option<Source>,
    /// Lower case text the rows of a result must contain.
    matching: String,
    ctx: Ctx,
    table: Table,
    filter: Entity<InputState>,
    editor: Entity<InputState>,
    /// The cell the editor sits in.
    editing: Option<(usize, usize)>,
    selected: Option<(usize, usize)>,
    /// The whole row is selected, by its number.
    whole_row: bool,
    widths: Vec<f32>,
    /// Rows per page; 0 reads everything.
    page: usize,
    offset: usize,
    more: bool,
    sort: Option<(usize, bool)>,
    rows: Vec<Row>,
    /// Columns of the result, which can differ from the catalog's after a change.
    names: Vec<String>,
    edits: BTreeMap<(usize, usize), Cell>,
    deleted: BTreeSet<usize>,
    /// Rows already deleted on the server, where a save cannot be one transaction.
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
pub fn key_columns(table: &Table) -> Vec<String> {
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
    pub fn new(ctx: Ctx, table: Table, page: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut tab = Self::build(ctx, table, page, window, cx);
        tab.measure();
        tab.load(cx);
        tab
    }

    fn build(ctx: Ctx, table: Table, page: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = tool::input(window, cx, "WHERE condition, for example salary > 1000", "");
        let editor = tool::input(window, cx, "", "");
        let events = vec![
            cx.subscribe_in(&filter, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) && !this.pending() {
                    this.offset = 0;
                    this.load(cx);
                }
            }),
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.enter(window, cx),
                InputEvent::Blur => this.commit(cx),
                _ => {}
            }),
        ];
        Self {
            source: None,
            matching: String::new(),
            names: table.columns.iter().map(|c| c.name.clone()).collect(),
            ctx,
            table,
            filter,
            editor,
            editing: None,
            selected: None,
            whole_row: false,
            widths: Vec::new(),
            page,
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
        }
    }

    /// The rows of a query's result, with `names` the table column behind each result column.
    #[allow(clippy::too_many_arguments)]
    pub fn of_result(
        ctx: Ctx,
        table: Table,
        names: Vec<String>,
        rows: Vec<Row>,
        source: Source,
        matching: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut tab = Self::build(ctx, table, 0, window, cx);
        (tab.names, tab.rows, tab.source) = (names, rows, Some(source));
        tab.matching = matching.to_lowercase();
        tab.measure();
        tab
    }

    pub fn filter_rows(&mut self, text: &str, cx: &mut Context<Self>) {
        self.matching = text.to_lowercase();
        cx.notify();
    }

    /// Rows shown and rows loaded.
    pub fn counts(&self) -> (usize, usize) {
        let total = self.rows.len() - self.gone.len() + self.added.len();
        (self.shown().len(), total)
    }

    /// What Export writes: the rows as they are on screen.
    /// The rows as last read, without the filter or changes not saved.
    pub fn loaded(&self) -> &[Row] {
        &self.rows
    }

    pub fn data(&self) -> crate::grid::Data {
        let column = |name: &String| dbms_core::ResultColumn { name: name.clone(), data_type: String::new() };
        let row = |r: usize| (0..self.names.len()).map(|c| self.cell(r, c).unwrap_or(Value::Null)).collect();
        crate::grid::Data {
            columns: self.names.iter().map(column).collect(),
            rows: self.shown().into_iter().map(row).collect(),
        }
    }

    /// The selected cell, for the details panel.
    pub fn selection(&self) -> Option<Selected> {
        let (row, column) = self.selected?;
        let name = self.names.get(column)?;
        let value = self.cell(row, column);
        Some(Selected {
            column: name.clone(),
            data_type: self
                .table
                .columns
                .iter()
                .find(|c| c.name == *name)
                .map_or_else(String::new, |c| c.data_type.clone()),
            value: value.as_ref().and_then(plain),
            bytes: match value {
                Some(Value::Bytes(bytes)) => Some(Arc::new(bytes)),
                _ => None,
            },
        })
    }

    /// Column widths that fit the names and the first rows.
    fn measure(&mut self) {
        self.widths = self
            .names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let longest =
                    self.rows.iter().take(100).filter_map(|r| r.get(i)).map(|v| crate::grid::show(v).chars().count());
                let chars = longest.max().unwrap_or(0).max(name.chars().count() + 3).clamp(8, 48);
                chars as f32 * 7.5 + 24.
            })
            .collect();
    }

    pub fn pending(&self) -> bool {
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

    /// Runs the query of a result grid again.
    fn rerun(&mut self, cx: &mut Context<Self>) {
        let Some(source) = &self.source else { return };
        let session = tx::current(&self.ctx.tx).unwrap_or_else(|| source.session.clone());
        let work = read_rows(self.ctx.connection.clone(), session, source.sql.clone(), source.limit);
        self.busy = true;
        self.editing = None;
        (self.message, self.failed) = (String::new(), false);
        tool::run(cx, work, |this, result, _| {
            this.busy = false;
            match result {
                Ok(rows) => {
                    this.rows = rows;
                    this.gone.clear();
                    this.selected = None;
                }
                Err(e) => (this.message, this.failed) = (e.to_string(), true),
            }
        });
        cx.notify();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.source.is_some() {
            return self.rerun(cx);
        }
        let dialect = self.ctx.dialect;
        let order = match self.sort {
            Some((column, descending)) => self
                .names
                .get(column)
                .map_or_else(String::new, |c| format!("{}{}", dialect.quote(c), if descending { " DESC" } else { "" })),
            None => key_columns(&self.table).iter().map(|c| dialect.quote(c)).collect::<Vec<_>>().join(", "),
        };
        let filter = tool::text(&self.filter, cx);
        let (page, offset) = (self.page, self.offset);
        // One row more tells that there is a next page; `i64::MAX` is every engine's "all".
        let limit = if page == 0 { i64::MAX as usize } else { page + 1 };
        let query = edit::page(dialect, &self.name(), &filter, &order, offset, limit);
        let (connection, open) = (self.ctx.connection.clone(), tx::current(&self.ctx.tx));
        self.busy = true;
        self.editing = None;
        (self.message, self.failed) = (String::new(), false);
        tool::run(
            cx,
            async move {
                // The filter is the user's own SQL; it must not smuggle in a second statement.
                let query = sql::single(dialect, &query)?;
                let mut data: DataSet = read(&connection, open.as_deref(), &query).await?;
                // shortcut: ODBC has no common paging, so earlier pages are read and dropped.
                if dialect == Dialect::Ansi {
                    data.rows = data.rows.into_iter().skip(offset).take(limit).collect();
                }
                Ok(data)
            },
            |this, result, _| {
                this.busy = false;
                match result {
                    Ok(mut data) => {
                        this.more = this.page > 0 && data.rows.len() > this.page;
                        if this.more {
                            data.rows.truncate(this.page);
                        }
                        if !data.columns.is_empty() {
                            this.names = data.columns.into_iter().map(|c| c.name).collect();
                        }
                        this.rows = data.rows;
                        this.gone.clear();
                        this.selected = None;
                        this.measure();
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
        let matches = |i: &usize| {
            self.matching.is_empty()
                || self.rows[*i].iter().any(|v| plain(v).is_some_and(|s| s.to_lowercase().contains(&self.matching)))
        };
        let mut loaded: Vec<usize> = (0..self.rows.len()).filter(|i| !self.gone.contains(i) && matches(i)).collect();
        // A table's pages are sorted by the server; a result is sorted here.
        if self.source.is_some()
            && let Some((column, descending)) = self.sort
        {
            loaded.sort_by(|&a, &b| {
                let order = crate::grid::compare(self.rows[a].get(column), self.rows[b].get(column));
                if descending { order.reverse() } else { order }
            });
        }
        loaded.extend(self.rows.len()..self.rows.len() + self.added.len());
        loaded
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

    /// Enter keeps the value; in the last new row it also starts the next one.
    fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, _)) = self.editing else { return };
        self.commit(cx);
        let new = row.checked_sub(self.rows.len()).and_then(|i| self.added.get(i).map(|r| (i, r)));
        if let Some((i, values)) = new
            && i + 1 == self.added.len()
            && values.iter().any(Option::is_some)
        {
            let next = row + 1;
            self.add_row(Vec::new(), cx);
            let first = self.first_typed();
            self.selected = Some((next, first));
            self.start_edit(next, first, window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }

    /// The first column the server does not fill by itself.
    fn first_typed(&self) -> usize {
        let typed = |name: &String| !self.table.columns.iter().any(|c| c.name == *name && c.auto_increment);
        self.names.iter().position(typed).unwrap_or(0)
    }

    /// Tab goes on to the next cell of the row.
    fn next_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, column)) = self.editing else { return };
        self.commit(cx);
        let column = (column + 1) % self.names.len().max(1);
        self.selected = Some((row, column));
        self.start_edit(row, column, window, cx);
    }

    fn select(&mut self, row: usize, column: usize, whole: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        self.selected = Some((row, column));
        self.whole_row = whole;
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// The row as the grid's copy formats take it.
    fn one_row(&self, row: usize) -> crate::grid::Grid {
        let column = |name: &String| dbms_core::ResultColumn { name: name.clone(), data_type: String::new() };
        let values = (0..self.names.len()).map(|c| self.cell(row, c).unwrap_or(Value::Null)).collect();
        let mut grid = crate::grid::Grid::default();
        let data = crate::grid::Data { columns: self.names.iter().map(column).collect(), rows: vec![values] };
        grid.set(std::sync::Arc::new(data));
        grid
    }

    fn copy(&self, text: Option<String>, cx: &mut Context<Self>) {
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn copy_all(&self, cx: &mut Context<Self>) {
        let mut lines = vec![self.names.join("\t")];
        lines.extend(self.shown().into_iter().filter_map(|row| self.one_row(row).row_tsv(0)));
        self.copy(Some(lines.join("\n")), cx);
    }

    fn insert_text(&self, row: usize) -> String {
        let cells: Vec<Cell> = (0..self.names.len()).map(|c| self.cell(row, c)).collect();
        let cells: Vec<(&str, &Cell)> = self.names.iter().map(String::as_str).zip(&cells).collect();
        let d = self.ctx.dialect;
        format!("{};", edit::insert(d, &self.name(), &self.table.columns, &cells).script(d))
    }

    /// A new row with the values of this one, without what the server fills by itself.
    fn duplicate(&mut self, row: usize, cx: &mut Context<Self>) {
        let values = self
            .names
            .iter()
            .enumerate()
            .map(|(c, name)| {
                let filled =
                    self.table.columns.iter().any(|x| x.name == *name && (x.auto_increment || x.generated.is_some()));
                if filled { None } else { self.cell(row, c) }
            })
            .collect();
        self.add_row(values, cx);
    }

    /// Drops the pending changes of one row.
    fn revert(&mut self, row: usize, cx: &mut Context<Self>) {
        self.editing = None;
        if let Some(added) = row.checked_sub(self.rows.len()) {
            if added < self.added.len() {
                self.added.remove(added);
                self.selected = None;
            }
        } else {
            self.edits.retain(|k, _| k.0 != row);
            self.deleted.remove(&row);
        }
        self.changed(cx);
    }

    /// The original values that identify a loaded row.
    fn key_of(&self, row: usize) -> Vec<(&str, &Value)> {
        let mut key = key_columns(&self.table);
        if key.is_empty() {
            key.clone_from(&self.names);
        }
        self.names.iter().zip(&self.rows[row]).filter(|(n, _)| key.contains(n)).map(|(n, v)| (n.as_str(), v)).collect()
    }

    /// Reads one row again, dropping its pending changes.
    fn reload_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if row >= self.rows.len() {
            return;
        }
        let dialect = self.ctx.dialect;
        let query = edit::row(dialect, &self.name(), &self.table.columns, &self.key_of(row)).script(dialect);
        let (connection, open) = (self.ctx.connection.clone(), tx::current(&self.ctx.tx));
        self.busy = true;
        tool::run(cx, async move { read(&connection, open.as_deref(), &query).await }, move |this, result, cx| {
            this.busy = false;
            match result.map(|data: DataSet| data.rows.into_iter().next()) {
                Ok(Some(found)) => {
                    if let Some(slot) = this.rows.get_mut(row) {
                        *slot = found;
                    }
                    this.revert(row, cx);
                    (this.message, this.failed) = ("Row read again.".into(), false);
                }
                Ok(None) => (this.message, this.failed) = ("The row is no longer there.".into(), true),
                Err(e) => (this.message, this.failed) = (e.to_string(), true),
            }
        });
        cx.notify();
    }

    fn row_menu(this: &Entity<Self>, menu: PopupMenu, cx: &App) -> PopupMenu {
        let tab = this.read(cx);
        let Some((row, column)) = tab.selected else { return menu };
        let loaded = row < tab.rows.len();
        let changed = !loaded || tab.deleted.contains(&row) || tab.edits.keys().any(|k| k.0 == row);
        let locked = tab.locked().is_some();
        type Run = fn(&mut DataTab, usize, usize, &mut Window, &mut Context<DataTab>);
        let entries: Vec<(&str, bool, Run)> = vec![
            ("Copy cell", true, |t, r, c, _, cx| {
                let text = t.cell(r, c).map(|v| plain(&v).unwrap_or_else(|| "NULL".into()));
                t.copy(text, cx);
            }),
            ("Copy row", true, |t, r, _, _, cx| t.copy(t.one_row(r).row_tsv(0), cx)),
            ("Copy row as JSON", true, |t, r, _, _, cx| t.copy(t.one_row(r).row_json(0), cx)),
            ("Copy row as INSERT", true, |t, r, _, _, cx| t.copy(Some(t.insert_text(r)), cx)),
            ("Copy all rows", true, |t, _, _, _, cx| t.copy_all(cx)),
            ("Reload row", loaded, |t, r, _, _, cx| t.reload_row(r, cx)),
            ("Reload table", !tab.pending(), |t, _, _, _, cx| t.load(cx)),
            ("Edit cell", !locked, |t, r, c, window, cx| t.start_edit(r, c, window, cx)),
            ("Set NULL", !locked, |t, r, c, _, cx| t.set(r, c, Some(Value::Null), cx)),
            ("Duplicate row", !tab.ctx.read_only, |t, r, _, _, cx| t.duplicate(r, cx)),
            ("Revert row", changed, |t, r, _, _, cx| t.revert(r, cx)),
        ];
        let item = |(label, on, run): (&'static str, bool, Run)| {
            let this = this.clone();
            PopupMenuItem::new(label).disabled(!on).on_click(move |_, window, cx| {
                menus::used(label, cx);
                this.update(cx, |tab, cx| run(tab, row, column, window, cx));
            })
        };
        let delete = if tab.deleted.contains(&row) { "Undo delete" } else { "Delete row" };
        // Deleting stays at the bottom however often it is used.
        menus::arrange(entries, |e| e.0, cx)
            .into_iter()
            .fold(menu, |menu, entry| menu.item(item(entry)))
            .separator()
            .item(item((delete, !locked || !loaded, |t, _, _, _, cx| t.delete_row(cx))))
    }

    fn transaction(&mut self, commit: Option<bool>, cx: &mut Context<Self>) {
        let (connection, dialect, slot) = (self.ctx.connection.clone(), self.ctx.dialect, self.ctx.tx.clone());
        self.busy = true;
        tool::run(
            cx,
            async move {
                match commit {
                    None => tx::begin(connection, dialect, slot).await,
                    Some(commit) => tx::end(slot, commit).await,
                }
            },
            move |this, result, cx| {
                this.busy = false;
                match result {
                    Ok(()) if !this.pending() && commit.is_some() => this.load(cx),
                    Ok(()) => {}
                    Err(e) => (this.message, this.failed) = (e.to_string(), true),
                }
            },
        );
        cx.notify();
    }

    fn add_row(&mut self, values: Vec<Cell>, cx: &mut Context<Self>) {
        if !self.insertable() {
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
        let name = self.name();
        let columns = &self.table.columns;
        let mut out = Vec::new();
        for &row in &self.deleted {
            out.push((Target::Delete(row), edit::delete(d, &name, columns, &self.key_of(row))));
        }
        let rows: BTreeSet<usize> = self.edits.keys().map(|k| k.0).filter(|r| !self.deleted.contains(r)).collect();
        for row in rows {
            let set: Vec<(&str, &Cell)> = self
                .edits
                .range((row, 0)..(row + 1, 0))
                .filter_map(|(&(_, c), v)| Some((self.names.get(c)?.as_str(), v)))
                .collect();
            out.push((Target::Update(row), edit::update(d, &name, columns, &set, &self.key_of(row))));
        }
        // A new row nothing was typed into is not sent.
        for (i, row) in self.added.iter().enumerate().filter(|(_, r)| r.iter().any(Option::is_some)) {
            let cells: Vec<(&str, &Cell)> = self.names.iter().map(String::as_str).zip(row).collect();
            out.push((Target::Insert(i), edit::insert(d, &name, columns, &cells)));
        }
        out
    }

    /// Saves every pending change as one transaction.
    fn apply(&mut self, cx: &mut Context<Self>) {
        self.commit(cx);
        if let Err(e) = self.ctx.writable() {
            (self.message, self.failed) = (e.to_string(), true);
            return;
        }
        let (targets, statements): (Vec<Target>, Vec<Statement>) = self.statements().into_iter().unzip();
        if statements.is_empty() {
            self.discard(cx);
            return;
        }
        let (connection, dialect) = (self.ctx.connection.clone(), self.ctx.dialect);
        let open = tx::current(&self.ctx.tx);
        let joined = open.is_some();
        self.busy = true;
        tool::run(
            cx,
            async move {
                Ok(match &open {
                    Some(tx) => match tx.session.lock().await.as_mut() {
                        Some(session) => {
                            edit::save(session.as_mut(), dialect, &statements, true).await.map_err(|(i, e)| (i, 0, e))
                        }
                        None => Err((0, 0, DbError::Other("the transaction's session is gone".into()))),
                    },
                    None => save(connection.driver.as_ref(), dialect, &statements).await,
                })
            },
            move |this, result, cx| {
                this.busy = false;
                let count = targets.len();
                let (done, error) = match result {
                    Ok(Ok(())) => (count, None),
                    Ok(Err((index, done, e))) => {
                        let row = match targets.get(index) {
                            Some(Target::Update(r) | Target::Delete(r)) => format!("row {}", this.offset + r + 1),
                            Some(Target::Insert(i)) => format!("new row {}", i + 1),
                            None => "the changes".into(),
                        };
                        let kept = if done == 0 {
                            "Nothing was saved.".to_owned()
                        } else {
                            format!("{done} changes before it were saved; this engine has no transaction here.")
                        };
                        (done, Some(format!("Failed on {row}: {e}. {kept}")))
                    }
                    Err(e) => (0, Some(e.to_string())),
                };
                let mut inserted = Vec::new();
                for target in targets.into_iter().take(done) {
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
                        Target::Insert(i) => inserted.push(i),
                    }
                }
                for i in inserted.into_iter().rev() {
                    this.added.remove(i);
                }
                match error {
                    Some(error) => {
                        this.changed(cx);
                        (this.message, this.failed) = (error, true);
                    }
                    None => {
                        this.added.clear();
                        this.changed(cx);
                        // Defaults and generated values show only after reading again.
                        this.load(cx);
                        this.message = if joined {
                            format!("{count} changes are in the open transaction; commit to keep them.")
                        } else {
                            format!("Saved {count} changes.")
                        };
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

    fn render_rows(&mut self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let shown = self.shown();
        let theme = cx.theme().clone();
        let this = cx.entity();
        range
            .map(|i| {
                let Some(&row) = shown.get(i) else { return self.insert_row(cx) };
                let new = row >= self.rows.len();
                let deleted = self.deleted.contains(&row);
                let marked = self.whole_row && self.selected.is_some_and(|(r, _)| r == row);
                let number = if new { "new".to_owned() } else { (self.offset + row + 1).to_string() };
                let cells = (0..self.names.len()).map(|column| {
                    let cell = self.cell(row, column);
                    let null = matches!(cell, Some(Value::Null) | None);
                    let right =
                        matches!(cell, Some(Value::Int(_) | Value::UInt(_) | Value::Float(_) | Value::Decimal(_)));
                    let text = cell.as_ref().map_or_else(|| "default".to_owned(), crate::grid::show);
                    let selected = !self.whole_row && self.selected == Some((row, column));
                    let edited = self.edits.contains_key(&(row, column));
                    div()
                        .id(("cell", row * self.names.len() + column))
                        .w(px(self.widths.get(column).copied().unwrap_or(120.)))
                        .h_full()
                        .flex_none()
                        .px_2()
                        .flex()
                        .items_center()
                        .when(right, |d| d.justify_end())
                        .border_r_1()
                        .border_color(theme.table_row_border)
                        .when(edited, |d| d.bg(theme.primary.opacity(0.22)))
                        .when(selected, |d| d.bg(theme.list_active).border_1().border_color(theme.primary))
                        .map(|d| {
                            if self.editing == Some((row, column)) {
                                d.px_0()
                                    .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                                        cx.stop_propagation();
                                        this.next_cell(window, cx);
                                    }))
                                    .child(Input::new(&self.editor).small())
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
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, _, window, cx| {
                                let whole = this.whole_row && this.selected.is_some_and(|(r, _)| r == row);
                                this.select(row, column, whole, window, cx);
                            }),
                        )
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if this.editing == Some((row, column)) {
                                return;
                            }
                            this.select(row, column, false, window, cx);
                            if event.click_count() == 2 {
                                this.start_edit(row, column, window, cx);
                            }
                        }))
                });
                let number = div()
                    .id(("number", row))
                    .w(px(NUMBER))
                    .h_full()
                    .flex_none()
                    .px_2()
                    .flex()
                    .items_center()
                    .justify_end()
                    .cursor_pointer()
                    .border_r_1()
                    .border_color(theme.table_row_border)
                    .bg(if marked { theme.primary.opacity(0.35) } else { theme.muted })
                    .text_color(theme.muted_foreground)
                    .child(number)
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, window, cx| this.select(row, 0, true, window, cx)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.select(row, 0, true, window, cx)));
                let this = this.clone();
                h_flex()
                    .id(("row", row))
                    .h(px(28.))
                    .flex_none()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(12.5))
                    .border_b_1()
                    .border_color(theme.table_row_border)
                    .when(i % 2 == 1, |d| d.bg(theme.muted.opacity(0.35)))
                    .hover(|d| d.bg(theme.list_hover))
                    .when(new, |d| d.bg(theme.success.opacity(0.15)))
                    .when(deleted, |d| d.bg(theme.danger.opacity(0.2)))
                    .when(marked, |d| d.bg(theme.list_active))
                    .child(number)
                    .children(cells)
                    .context_menu(move |menu, _, cx| Self::row_menu(&this, menu, cx))
                    .into_any_element()
            })
            .collect()
    }

    /// The empty row at the end: a double click in it, or a click on its mark, starts a new one.
    fn insert_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let cells = (0..self.names.len()).map(|column| {
            div()
                .id(("insert", column))
                .w(px(self.widths.get(column).copied().unwrap_or(120.)))
                .h_full()
                .flex_none()
                .border_r_1()
                .border_color(theme.table_row_border)
                .on_click(cx.listener(move |this, _, window, cx| this.begin_row(column, window, cx)))
        });
        h_flex()
            .id("insert-row")
            .h(px(28.))
            .flex_none()
            .border_b_1()
            .border_color(theme.table_row_border)
            .child(
                div()
                    .id("insert-mark")
                    .w(px(NUMBER))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .px_2()
                    .bg(theme.muted)
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .child("+")
                    .on_click(cx.listener(|this, _, window, cx| this.begin_row(this.first_typed(), window, cx))),
            )
            .children(cells)
            .into_any_element()
    }

    fn begin_row(&mut self, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let row = self.rows.len() + self.added.len();
        self.add_row(Vec::new(), cx);
        if row < self.rows.len() + self.added.len() {
            self.selected = Some((row, column));
            self.whole_row = false;
            self.start_edit(row, column, window, cx);
        }
    }

    /// Whether rows can be added: a table without a key still takes new ones.
    fn insertable(&self) -> bool {
        !self.ctx.read_only && self.ctx.dialect != Dialect::ClickHouse
    }
}

/// Reads in the open transaction when there is one.
async fn read(connection: &dbms_drivers::Connection, open: Option<&tx::Tx>, sql: &str) -> dbms_core::Result<DataSet> {
    match open {
        Some(open) => tx::fetch(open, sql).await,
        None => tool::fetch(connection.driver.as_ref(), sql).await,
    }
}

/// Runs the statements in one transaction where a session can; else one by one. The error holds
/// the failed statement, how many before it stayed, and why.
async fn save(
    driver: &dyn dbms_core::Driver,
    dialect: Dialect,
    statements: &[Statement],
) -> Result<(), (usize, usize, DbError)> {
    match driver.session().await {
        Ok(mut session) => {
            let done = edit::save(session.as_mut(), dialect, statements, false).await;
            let _ = session.finish().await;
            match done {
                Err((_, DbError::Unsupported(_))) => {}
                done => return done.map_err(|(i, e)| (i, 0, e)),
            }
        }
        Err(DbError::Unsupported(_)) => {}
        Err(e) => return Err((0, 0, e)),
    }
    for (i, statement) in statements.iter().enumerate() {
        let done = driver.execute_bound(&statement.sql, &statement.params).await;
        match done {
            Ok(r) if r.rows_affected == 0 && !statement.sql.starts_with("INSERT") => {
                return Err((i, i, edit::missed()));
            }
            Ok(_) => {}
            Err(e) => return Err((i, i, e)),
        }
    }
    Ok(())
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
                        this.offset = this.offset.saturating_sub(this.page);
                        this.load(cx);
                    })),
            )
            .child(div().text_xs().child(match self.page {
                0 => "All rows".to_owned(),
                page => format!("Page {}", self.offset / page + 1),
            }))
            .child(icon_button("next", "arrow-right", "Next page").disabled(!idle || pending || !self.more).on_click(
                cx.listener(|this, _, _, cx| {
                    this.offset += this.page;
                    this.load(cx);
                }),
            ))
            .child(
                icon_button("reload", "refresh-cw", "Read the page again")
                    .disabled(!idle || pending)
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            );
        let second = tool::bar(cx)
            .child(icon_button("add", "plus", "Add row").disabled(!self.insertable()).on_click(cx.listener(
                |this, _, window, cx| {
                    this.begin_row(this.first_typed(), window, cx);
                },
            )))
            .child(
                icon_button("delete", "trash", "Delete row")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.delete_row(cx))),
            )
            .child(icon_button("null", "circle-slash", "Set NULL").disabled(!selected).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some((row, column)) = this.selected {
                        this.editing = None;
                        this.set(row, column, Some(Value::Null), cx);
                    }
                },
            )))
            .child(
                // SQLite cannot set a column back to its default in an UPDATE.
                icon_button("default", "rotate-ccw", "Set default")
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
                icon_button("paste", "clipboard-paste", "Paste rows")
                    .on_click(cx.listener(|this, _, _, cx| this.paste(cx))),
            )
            .child(
                icon_button("load-file", "upload", "Load file into the cell")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.load_file(cx))),
            )
            .child(
                icon_button("save-file", "file-down", "Save the cell value to a file")
                    .disabled(!selected)
                    .on_click(cx.listener(|this, _, _, cx| this.save_file(cx))),
            )
            .child(div().flex_1())
            .children(self.source.is_none().then(|| {
                icon_button("begin", "play", "Begin a transaction: saved changes wait until you commit")
                    .disabled(
                        !idle
                            || self.ctx.read_only
                            || tx::current(&self.ctx.tx).is_some()
                            // Oracle starts one from the editor; the others have none.
                            || edit::begin(self.ctx.dialect).is_none(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.transaction(None, cx)))
            }))
            .child(
                button("apply", &changes.to_string())
                    .icon(icon("save"))
                    .tooltip(format!("Save {changes} changes (Ctrl+S)"))
                    .accessibility_label(format!("Save {changes} changes"))
                    .primary()
                    .disabled(!idle || !pending)
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            )
            .child(icon_button("sql", "code", "Show SQL").disabled(!pending).on_click(cx.listener(|this, _, _, cx| {
                let d = this.ctx.dialect;
                let statements: Vec<String> = this.statements().iter().map(|(_, s)| s.script(d)).collect();
                cx.emit(ToolEvent::Sql(tool::script(&statements)));
            })))
            .child(
                icon_button("discard", "undo-2", "Discard the changes")
                    .disabled(!idle || !pending)
                    .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
            );

        let total = NUMBER + self.widths.iter().sum::<f32>();
        let header = h_flex()
            .h(px(30.))
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted)
            .text_sm()
            .child(div().w(px(NUMBER)).flex_none().px_2().flex().justify_end().child("#"))
            .children(self.names.iter().enumerate().map(|(i, name)| {
                let mark = match self.sort {
                    Some((c, false)) if c == i => "  ▲",
                    Some((c, true)) if c == i => "  ▼",
                    _ => "",
                };
                div()
                    .id(("head", i))
                    .w(px(self.widths.get(i).copied().unwrap_or(120.)))
                    .flex_none()
                    .px_2()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .child(format!("{name}{mark}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.pending() && this.source.is_none() {
                            (this.message, this.failed) = ("Save or discard before sorting.".into(), true);
                            cx.notify();
                            return;
                        }
                        this.sort = match this.sort {
                            Some((c, false)) if c == i => Some((i, true)),
                            Some((c, true)) if c == i => None,
                            _ => Some((i, false)),
                        };
                        this.offset = 0;
                        if this.source.is_none() {
                            this.load(cx);
                        }
                        cx.notify();
                    }))
            }));
        let count = self.shown().len();
        let ghost = usize::from(self.insertable());
        let list =
            uniform_list("rows", count + ghost, cx.processor(Self::render_rows)).flex_1().track_scroll(&self.scroll);
        let message = if self.message.is_empty() {
            let note = locked.map_or(
                "Double-click a cell to edit it, or the last row to add one. Right-click for more.".to_owned(),
                str::to_owned,
            );
            format!("{count} rows. {}", if self.busy { "Working…".to_owned() } else { note })
        } else {
            self.message.clone()
        };
        // The query tab shows its own banner over a result.
        let banner = (self.source.is_none() && tx::current(&self.ctx.tx).is_some()).then(|| {
            let this = cx.entity();
            let other = this.clone();
            tx::banner(
                move |_, _, cx| this.update(cx, |this, cx| this.transaction(Some(true), cx)),
                move |_, _, cx| other.update(cx, |this, cx| this.transaction(Some(false), cx)),
                cx,
            )
        });
        v_flex()
            .size_full()
            .key_context("Data")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &SaveData, _, cx| this.apply(cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.editing.take().is_some() {
                    cx.notify();
                }
            }))
            .children(self.source.is_none().then_some(first))
            .child(second)
            .children(banner)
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
