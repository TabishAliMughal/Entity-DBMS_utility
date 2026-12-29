//! What the tool tabs (data editor, designers, diagram, charts, administration) share: the
//! connection they work on, running statements off the UI thread and a few view pieces.

use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::sync::Arc;

use dbms_core::transfer::plain;
use dbms_core::{Catalog, DataSet, DbError, Dialect, Driver, Engine, QueryOpts, Result, Table};
use dbms_drivers::Connection;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::table::{DataTable, TableState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex};
use gpui_kit::*;

use crate::grid::{CopyAll, CopyCell, CopyRow, CopyRowInsert, CopyRowJson, Data, Grid};
use crate::{icon, rt};

#[derive(Clone)]
pub struct Ctx {
    pub id: String,
    pub connection: Arc<Connection>,
    pub engine: Engine,
    pub dialect: Dialect,
    pub read_only: bool,
    /// The server runs on this computer, so its files are at the paths it reports.
    pub local: bool,
    pub catalog: Arc<Catalog>,
    /// The open transaction of the connection.
    pub tx: crate::tx::Slot,
}

impl Ctx {
    pub fn driver(&self) -> &dyn Driver {
        self.connection.driver.as_ref()
    }

    pub fn table(&self, schema: &str, name: &str) -> Option<&Table> {
        self.catalog.schemas.iter().find(|s| s.name == schema)?.tables.iter().find(|t| t.name == name)
    }

    /// Refuses on a read-only connection, before anything is sent.
    pub fn writable(&self) -> Result<()> {
        if self.read_only { Err(DbError::Other("This connection is read-only.".into())) } else { Ok(()) }
    }

    /// Runs statements as the engine best can: in one transaction where DDL allows it.
    pub fn apply(&self, statements: Vec<String>) -> impl Future<Output = Result<()>> + Send + 'static {
        let (allowed, connection) = (self.writable(), self.connection.clone());
        async move {
            allowed?;
            connection.driver.apply(&statements).await
        }
    }
}

pub enum ToolEvent {
    /// Open this SQL in an editor tab of the tool's connection.
    Sql(String),
    /// The same, and run it.
    Run(String),
    /// Open the table designer: schema and table; an empty name makes a new table.
    Design(String, String),
    SchemaChanged,
    /// Whether there are edits that closing the tab would lose.
    Dirty(bool),
    /// Connect to this database of the server; the tool is told when it is there.
    Database(String),
}

/// A button that offers `choices`; `pick` gets the number of the one taken.
pub fn picker<V: 'static>(
    cx: &Context<V>,
    id: impl Into<ElementId>,
    label: &str,
    choices: Vec<String>,
    pick: impl Fn(&mut V, usize, &mut Window, &mut Context<V>) + 'static,
) -> AnyElement {
    let view = cx.entity();
    let pick = Rc::new(pick);
    button(id, label)
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, _, _| {
            for (i, choice) in choices.iter().enumerate() {
                let (view, pick) = (view.clone(), pick.clone());
                menu = menu.item(PopupMenuItem::new(choice.clone()).on_click(move |_, window, cx| {
                    view.update(cx, |view, cx| {
                        pick(view, i, window, cx);
                        cx.notify();
                    });
                }));
            }
            menu.max_h(px(320.)).scrollable(true)
        })
        .into_any_element()
}

/// A statement's whole result.
pub async fn fetch(driver: &dyn Driver, sql: &str) -> Result<DataSet> {
    let mut result = driver.query(sql, QueryOpts::default()).await?;
    let mut rows = Vec::new();
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        rows.extend(chunk?);
    }
    Ok(DataSet { columns: result.columns, rows })
}

/// Runs `work` on tokio and hands its result back to the view.
pub fn run<V: 'static, R: Send + 'static>(
    cx: &mut Context<V>,
    work: impl Future<Output = Result<R>> + Send + 'static,
    done: impl FnOnce(&mut V, Result<R>, &mut Context<V>) + 'static,
) {
    let task = rt().spawn(work);
    cx.spawn(async move |this, cx| {
        let result = task.await.unwrap_or_else(|e| Err(DbError::Other(e.to_string())));
        this.update(cx, |this, cx| {
            done(this, result, cx);
            cx.notify();
        })
    })
    .detach();
}

pub fn input<V>(window: &mut Window, cx: &mut Context<V>, placeholder: &str, value: &str) -> Entity<InputState> {
    let (placeholder, value) = (placeholder.to_owned(), value.to_owned());
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

pub fn text<V>(input: &Entity<InputState>, cx: &Context<V>) -> String {
    input.read(cx).value().trim().to_owned()
}

pub fn button(id: impl Into<ElementId>, label: &str) -> Button {
    Button::new(id).label(label.to_owned()).outline().small()
}

pub fn icon_button(id: impl Into<ElementId>, name: &str, tip: &'static str) -> Button {
    Button::new(id).icon(icon(name)).ghost().small().tooltip(tip).accessibility_label(tip)
}

pub fn bar(cx: &App) -> Div {
    h_flex().flex_wrap().flex_none().gap_2().px_2().py_1().items_center().border_b_1().border_color(cx.theme().border)
}

/// The last result or error of a tool.
pub fn status(text: &str, failed: bool, cx: &App) -> Div {
    let color = if failed { cx.theme().danger } else { cx.theme().muted_foreground };
    div().flex_none().px_3().py_1().text_xs().text_color(color).child(text.to_owned())
}

pub fn heading(text: impl Into<SharedString>) -> Div {
    div().font_weight(FontWeight::SEMIBOLD).child(text.into())
}

/// SQL as it will run.
pub fn preview(sql: &str, cx: &App) -> impl IntoElement + use<> {
    div()
        .id("sql-preview")
        .size_full()
        .p_3()
        .font_family(cx.theme().mono_font_family.clone())
        .text_size(px(12.5))
        .children(sql.lines().map(|line| div().min_h(px(16.)).child(line.to_owned())))
        .overflow_y_scrollbar()
}

pub fn script(statements: &[String]) -> String {
    statements.iter().map(|s| format!("{};", s.trim_end().trim_end_matches(';'))).collect::<Vec<_>>().join("\n")
}

pub type DataView = Entity<TableState<Grid>>;

pub fn data_view<V>(window: &mut Window, cx: &mut Context<V>) -> DataView {
    cx.new(|cx| TableState::new(Grid::default(), window, cx).cell_selectable(true).row_header(false).col_movable(false))
}

pub fn show<V>(view: &DataView, data: &DataSet, cx: &mut Context<V>) {
    let data = Arc::new(Data { columns: data.columns.clone(), rows: data.rows.clone() });
    view.update(cx, |table, cx| {
        table.delegate_mut().set(data);
        table.refresh(cx);
    });
}

/// The grid with its copy menu working.
pub fn grid(view: &DataView) -> Div {
    let copy = |view: &DataView, what: fn(&Grid, usize, usize) -> Option<String>| {
        let view = view.clone();
        move |cx: &mut App| {
            let table = view.read(cx);
            let (row, column) = table.right_clicked_cell().or_else(|| table.selected_cell()).unwrap_or((0, 0));
            if let Some(text) = what(table.delegate(), row, column) {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    };
    let cell = copy(view, |g, r, c| g.value(r, Grid::data_column(c)?).and_then(plain));
    let row = copy(view, |g, r, _| g.row_tsv(r));
    let json = copy(view, |g, r, _| g.row_json(r));
    let insert = copy(view, |g, r, _| g.row_insert(r, Dialect::Ansi));
    let all = copy(view, |g, _, _| Some(g.all_tsv()));
    div()
        .flex_1()
        .min_h_0()
        .on_action(move |_: &CopyCell, _, cx| cell(cx))
        .on_action(move |_: &CopyRow, _, cx| row(cx))
        .on_action(move |_: &CopyRowJson, _, cx| json(cx))
        .on_action(move |_: &CopyRowInsert, _, cx| insert(cx))
        .on_action(move |_: &CopyAll, _, cx| all(cx))
        .child(DataTable::new(view).bordered(false))
}
