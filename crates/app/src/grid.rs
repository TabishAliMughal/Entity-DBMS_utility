//! A loaded result: what the grid shows of it, and how it is copied.

use std::cmp::Ordering;
use std::sync::Arc;

use dbms_core::transfer::{literal, plain};
use dbms_core::{Dialect, ResultColumn, Row, Value};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Longest text a cell draws; the inspector shows the whole value.
const CELL: usize = 200;

actions!(grid, [CopyCell, CopyRow, CopyRowJson, CopyRowInsert, CopyAll, ReloadResult]);

/// Width of the row-number column, the first one of the table.
const NUMBER: f32 = 56.;
/// Above this many rows, filtering and sorting run in the background.
const BACKGROUND_ABOVE: usize = 20_000;

#[derive(Default, Clone)]
pub struct Data {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Row>,
}

#[derive(Default)]
pub struct Grid {
    pub data: Arc<Data>,
    /// Shown rows, as indexes into `data.rows`, after filter and sort.
    pub view: Vec<usize>,
    widths: Vec<f32>,
    sorted: Option<(usize, bool)>,
    filter: String,
    /// Rows of `data` already in `view`.
    seen: usize,
    /// Which background rebuild of `view` is the newest.
    generation: u64,
    /// Offers running the statement again.
    pub reloadable: bool,
}

impl Grid {
    pub fn set(&mut self, data: Arc<Data>) {
        self.widths = data
            .columns
            .iter()
            .enumerate()
            .map(|(i, column)| {
                let longest =
                    data.rows.iter().take(100).filter_map(|r| r.get(i)).map(|v| show(v).chars().count()).max();
                let chars = longest.unwrap_or(0).max(column.name.chars().count() + 3).clamp(6, 48);
                chars as f32 * 7.5 + 24.
            })
            .collect();
        self.data = data;
        self.sorted = None;
        self.refresh_view();
    }

    /// The same result with more rows.
    pub fn append(&mut self, data: Arc<Data>, cx: &mut Context<TableState<Self>>) {
        self.data = data;
        // Without a sort only the new rows are looked at, so that a long stream stays linear.
        if self.sorted.is_some() {
            self.rebuild(cx);
        } else {
            let from = self.seen;
            self.extend_view(from);
        }
    }

    /// Filters and sorts again; a large result off the UI thread, so that the window keeps answering.
    fn rebuild(&mut self, cx: &mut Context<TableState<Self>>) {
        self.generation += 1;
        if self.data.rows.len() <= BACKGROUND_ABOVE {
            self.refresh_view();
            return;
        }
        let (data, filter, sorted) = (self.data.clone(), self.filter.clone(), self.sorted);
        let (generation, seen) = (self.generation, self.data.rows.len());
        cx.spawn(async move |table, cx| {
            let view = cx.background_executor().spawn(async move { view_of(&data, &filter, sorted) }).await;
            let _ = table.update(cx, |table, cx| {
                let grid = table.delegate_mut();
                if grid.generation == generation {
                    grid.view = view;
                    grid.seen = seen;
                    if grid.sorted.is_none() {
                        grid.extend_view(seen);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The filter as typed.
    pub fn filter_later(&mut self, filter: &str, cx: &mut Context<TableState<Self>>) {
        self.filter = filter.to_lowercase();
        self.rebuild(cx);
    }

    /// The column of the data behind a column of the table; `None` for the row number.
    pub fn data_column(column: usize) -> Option<usize> {
        column.checked_sub(1)
    }

    fn extend_view(&mut self, from: usize) {
        self.view.extend(matching(&self.data.rows, &self.filter, from));
        self.seen = self.data.rows.len();
    }

    pub fn set_filter(&mut self, filter: &str) {
        self.filter = filter.to_lowercase();
        self.refresh_view();
    }

    fn refresh_view(&mut self) {
        self.view = view_of(&self.data, &self.filter, self.sorted);
        self.seen = self.data.rows.len();
    }

    pub fn value(&self, row: usize, column: usize) -> Option<&Value> {
        self.data.rows.get(*self.view.get(row)?)?.get(column)
    }

    fn row(&self, row: usize) -> Option<&Row> {
        self.data.rows.get(*self.view.get(row)?)
    }

    /// Tab separated, as spreadsheets paste it.
    pub fn row_tsv(&self, row: usize) -> Option<String> {
        Some(self.row(row)?.iter().map(tsv).collect::<Vec<_>>().join("\t"))
    }

    pub fn all_tsv(&self) -> String {
        let mut out = self.data.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join("\t");
        for row in (0..self.view.len()).filter_map(|i| self.row_tsv(i)) {
            out.push('\n');
            out.push_str(&row);
        }
        out
    }

    pub fn row_json(&self, row: usize) -> Option<String> {
        let object: serde_json::Map<String, serde_json::Value> = self
            .data
            .columns
            .iter()
            .zip(self.row(row)?)
            .map(|(column, value)| {
                let json = match value {
                    Value::Null => serde_json::Value::Null,
                    Value::Bool(v) => (*v).into(),
                    Value::Int(v) => (*v).into(),
                    Value::UInt(v) => (*v).into(),
                    Value::Float(v) => (*v).into(),
                    Value::Json(v) => serde_json::from_str(v).unwrap_or_else(|_| v.as_str().into()),
                    other => plain(other).into(),
                };
                (column.name.clone(), json)
            })
            .collect();
        serde_json::to_string(&object).ok()
    }

    /// The table name is left as a placeholder: a result does not know where it came from.
    pub fn row_insert(&self, row: usize, dialect: Dialect) -> Option<String> {
        let values: Vec<String> = self.row(row)?.iter().map(|v| literal(dialect, v)).collect();
        let columns: Vec<String> = self.data.columns.iter().map(|c| dialect.quote(&c.name)).collect();
        Some(format!("INSERT INTO table_name ({}) VALUES ({});", columns.join(", "), values.join(", ")))
    }
}

fn matching<'a>(rows: &'a [Row], filter: &'a str, from: usize) -> impl Iterator<Item = usize> + 'a {
    (from..rows.len()).filter(move |&i| {
        filter.is_empty() || rows[i].iter().any(|v| plain(v).is_some_and(|s| s.to_lowercase().contains(filter)))
    })
}

/// The rows to show, as indexes into `data.rows`.
fn view_of(data: &Data, filter: &str, sorted: Option<(usize, bool)>) -> Vec<usize> {
    let rows = &data.rows;
    let mut view: Vec<usize> = matching(rows, filter, 0).collect();
    if let Some((column, descending)) = sorted {
        view.sort_by(|&a, &b| {
            let order = compare(rows[a].get(column), rows[b].get(column));
            if descending { order.reverse() } else { order }
        });
    }
    view
}

fn tsv(value: &Value) -> String {
    plain(value).unwrap_or_default().replace(['\t', '\r', '\n'], " ")
}

/// The one-line text of a cell.
pub fn show(value: &Value) -> String {
    let Some(text) = plain(value) else { return "NULL".into() };
    let mut short: String = text.chars().take(CELL).map(|c| if c.is_control() { ' ' } else { c }).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Int(v) => Some(*v as f64),
        Value::UInt(v) => Some(*v as f64),
        Value::Float(v) => Some(*v),
        Value::Decimal(v) => v.parse().ok(),
        Value::Bool(v) => Some(f64::from(u8::from(*v))),
        _ => None,
    }
}

/// NULL first, numbers by value, everything else by text.
pub fn compare(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    let (Some(a), Some(b)) = (a, b) else { return Ordering::Equal };
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            _ => plain(a).cmp(&plain(b)),
        },
    }
}

impl TableDelegate for Grid {
    fn columns_count(&self, _: &App) -> usize {
        if self.data.columns.is_empty() { 0 } else { self.data.columns.len() + 1 }
    }

    fn rows_count(&self, _: &App) -> usize {
        self.view.len()
    }

    fn column(&self, i: usize, _: &App) -> Column {
        let Some(i) = Self::data_column(i) else {
            return Column::new("number", "#").width(px(NUMBER)).text_right().resizable(false);
        };
        let column = &self.data.columns[i];
        let mut shown = Column::new(format!("c{i}"), column.name.clone())
            .width(px(self.widths.get(i).copied().unwrap_or(120.)))
            .sortable();
        shown = match self.sorted {
            Some((c, false)) if c == i => shown.ascending(),
            Some((c, true)) if c == i => shown.descending(),
            _ => shown,
        };
        let sample = self.data.rows.iter().take(100).filter_map(|r| r.get(i)).find(|v| !matches!(v, Value::Null));
        if sample.and_then(number).is_some() {
            shown = shown.text_right();
        }
        shown
    }

    fn perform_sort(&mut self, column: usize, sort: ColumnSort, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let Some(column) = Self::data_column(column) else { return };
        self.sorted = match sort {
            ColumnSort::Ascending => Some((column, false)),
            ColumnSort::Descending => Some((column, true)),
            ColumnSort::Default => None,
        };
        self.rebuild(cx);
        cx.notify();
    }

    fn render_td(
        &mut self,
        row: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(column) = Self::data_column(column) else {
            return div()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child((row + 1).to_string())
                .into_any_element();
        };
        let value = self.value(row, column);
        let null = matches!(value, Some(Value::Null));
        div()
            .truncate()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(px(12.5))
            .when(null, |cell| cell.italic().text_color(cx.theme().muted_foreground))
            .child(value.map(show).unwrap_or_default())
            .into_any_element()
    }

    fn context_menu(
        &mut self,
        _: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let entries: Vec<(&str, Box<dyn Action>)> = vec![
            ("Copy cell", Box::new(CopyCell)),
            ("Copy row", Box::new(CopyRow)),
            ("Copy row as JSON", Box::new(CopyRowJson)),
            ("Copy row as INSERT", Box::new(CopyRowInsert)),
            ("Copy all rows", Box::new(CopyAll)),
        ];
        let mut menu = crate::menus::arrange(entries, |e| e.0, cx)
            .into_iter()
            .fold(menu, |menu, (label, action)| menu.menu(label, action));
        if self.reloadable {
            menu = menu.separator().menu("Reload (run again)", Box::new(ReloadResult));
        }
        menu
    }

    fn cell_text(&self, row: usize, column: usize, _: &App) -> String {
        match Self::data_column(column) {
            Some(column) => self.value(row, column).map(show).unwrap_or_default(),
            None => (row + 1).to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use std::sync::Arc;

    use dbms_core::{Dialect, ResultColumn, Value};

    use super::{Data, Grid};

    #[test]
    fn filter_sort_and_copy() {
        let column = |name: &str| ResultColumn { name: name.into(), data_type: String::new() };
        let data = Data {
            columns: vec![column("id"), column("name")],
            rows: vec![
                vec![Value::Int(10), Value::Text("b\tx".into())],
                vec![Value::Int(9), Value::Null],
                vec![Value::Int(100), Value::Text("Box".into())],
            ],
        };
        let mut grid = Grid::default();
        grid.set(Arc::new(data));
        assert_eq!(grid.view, [0, 1, 2]);
        grid.sorted = Some((0, false));
        grid.set_filter("B");
        assert_eq!(grid.view, [0, 2]);
        grid.set_filter("");
        assert_eq!(grid.view, [1, 0, 2]);
        assert_eq!(grid.row_tsv(1).unwrap(), "10\tb x");
        assert_eq!(grid.row_json(0).unwrap(), r#"{"id":9,"name":null}"#);
        assert_eq!(
            grid.row_insert(0, Dialect::Sqlite).unwrap(),
            r#"INSERT INTO table_name ("id", "name") VALUES (9, NULL);"#
        );
    }
}
