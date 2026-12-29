//! Searching the data of every table, and comparing the tables of two schemas.

use dbms_core::edit::{schema_diff, search};
use dbms_core::{DataSet, Scope, Table};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use crate::tool::{self, Ctx, ToolEvent, button, fetch};

/// Most rows taken from one table.
const PER_TABLE: usize = 100;

pub struct Search {
    ctx: Ctx,
    schema: String,
    needle: Entity<InputState>,
    grid: tool::DataView,
    /// Tables with matches, and the matching rows.
    found: Vec<(String, DataSet)>,
    current: usize,
    busy: bool,
    message: String,
    failed: bool,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for Search {}

impl Search {
    pub fn new(ctx: Ctx, schema: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let needle = tool::input(window, cx, "Text to find in any column", "");
        let events = vec![cx.subscribe_in(&needle, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.run(cx);
            }
        })];
        Self {
            ctx,
            schema,
            needle,
            grid: tool::data_view(window, cx),
            found: Vec::new(),
            current: 0,
            busy: false,
            message: String::new(),
            failed: false,
            _events: events,
        }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        let needle = tool::text(&self.needle, cx);
        if needle.is_empty() || self.busy {
            return;
        }
        let dialect = self.ctx.dialect;
        let queries: Vec<(String, String)> = self
            .ctx
            .catalog
            .schemas
            .iter()
            .filter(|s| s.name == self.schema)
            .flat_map(|s| &s.tables)
            .filter_map(|t| Some((t.name.clone(), search(dialect, t, &needle, PER_TABLE)?)))
            .collect();
        let connection = self.ctx.connection.clone();
        self.busy = true;
        (self.message, self.failed) = (format!("Searching {} tables…", queries.len()), false);
        self.found.clear();
        tool::show(&self.grid, &DataSet::default(), cx);
        let work = async move {
            let (mut found, mut errors) = (Vec::new(), Vec::new());
            for (name, sql) in queries {
                match fetch(connection.driver.as_ref(), &sql).await {
                    Ok(data) if !data.rows.is_empty() => found.push((name, data)),
                    Ok(_) => {}
                    Err(e) => errors.push(format!("{name}: {e}")),
                }
            }
            Ok((found, errors))
        };
        tool::run(cx, work, |this, result, cx| {
            this.busy = false;
            match result {
                Ok((found, errors)) => {
                    this.found = found;
                    this.failed = !errors.is_empty();
                    this.message = format!("Matches in {} tables. {}", this.found.len(), errors.join("; "));
                    this.open(0, cx);
                }
                Err(e) => (this.message, this.failed) = (e.to_string(), true),
            }
        });
        cx.notify();
    }

    fn open(&mut self, index: usize, cx: &mut Context<Self>) {
        self.current = index;
        if let Some((_, data)) = self.found.get(index) {
            tool::show(&self.grid, data, cx);
        }
        cx.notify();
    }
}

impl Render for Search {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bar = tool::bar(cx)
            .child(tool::heading(format!("Search {}", self.schema)))
            .child(div().w(px(320.)).child(Input::new(&self.needle).small()))
            .child(
                button("find", "Search")
                    .primary()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
            );
        let tables = h_flex().flex_wrap().gap_1().px_2().py_1().children(self.found.iter().enumerate().map(
            |(i, (name, data))| {
                let more = if data.rows.len() == PER_TABLE { "+" } else { "" };
                button(("match", i), &format!("{name} ({}{more})", data.rows.len()))
                    .selected(i == self.current)
                    .on_click(cx.listener(move |this, _, _, cx| this.open(i, cx)))
            },
        ));
        v_flex().size_full().child(bar).child(tables).child(tool::grid(&self.grid)).child(tool::status(
            &self.message,
            self.failed,
            cx,
        ))
    }
}

/// One schema that can be compared with.
#[derive(Clone)]
pub struct Side {
    pub label: String,
    pub ctx: Ctx,
    pub schema: String,
}

pub struct Compare {
    here: Side,
    others: Vec<Side>,
    other: Option<usize>,
    script: String,
    message: String,
    failed: bool,
}

impl EventEmitter<ToolEvent> for Compare {}

async fn tables(side: &Side) -> dbms_core::Result<Vec<Table>> {
    let scope = Scope { database: None, schema: (!side.schema.is_empty()).then(|| side.schema.clone()) };
    let catalog = side.ctx.driver().catalog(&scope).await?;
    Ok(catalog
        .schemas
        .into_iter()
        .filter(|s| side.schema.is_empty() || s.name == side.schema)
        .flat_map(|s| s.tables)
        .collect())
}

impl Compare {
    pub fn new(here: Side, others: Vec<Side>) -> Self {
        Self { here, others, other: None, script: String::new(), message: String::new(), failed: false }
    }

    /// The script that makes this schema's tables look like those of the other one.
    fn run(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(other) = self.others.get(index).cloned() else { return };
        let here = self.here.clone();
        self.other = Some(index);
        self.script = "-- Comparing…".into();
        let work = async move {
            let (mine, theirs) = (tables(&here).await?, tables(&other).await?);
            let schema = (!here.schema.is_empty()).then_some(here.schema.as_str());
            let mut script = Vec::new();
            for change in schema_diff(&mine, &theirs, schema) {
                match here.ctx.driver().render_ddl(&change) {
                    Ok(statements) => script.push(tool::script(&statements)),
                    Err(e) => script.push(format!("-- {e}")),
                }
            }
            Ok(script)
        };
        tool::run(cx, work, |this, result, _| match result {
            Ok(script) => {
                this.failed = false;
                this.message = format!("{} changes. Nothing has run.", script.len());
                this.script = if script.is_empty() { "-- The tables are the same.".into() } else { script.join("\n") };
            }
            Err(e) => {
                (this.message, this.failed) = (e.to_string(), true);
                this.script.clear();
            }
        });
        cx.notify();
    }
}

impl Render for Compare {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bar = tool::bar(cx)
            .child(tool::heading(format!("Make {} match:", self.here.label)))
            .children(self.others.iter().enumerate().map(|(i, side)| {
                button(("other", i), &side.label)
                    .selected(self.other == Some(i))
                    .on_click(cx.listener(move |this, _, _, cx| this.run(i, cx)))
            }))
            .child(div().flex_1())
            .child(
                button("to-editor", "Copy to editor")
                    .disabled(self.other.is_none())
                    .on_click(cx.listener(|this, _, _, cx| cx.emit(ToolEvent::Sql(this.script.clone())))),
            );
        let hint = self.others.is_empty().then(|| {
            div().p_3().text_sm().text_color(cx.theme().muted_foreground).child(
                "Open a second schema or connection to compare with. Schemas appear here once they have been loaded.",
            )
        });
        v_flex()
            .size_full()
            .child(bar)
            .children(hint)
            .child(div().flex_1().min_h_0().child(tool::preview(&self.script, cx)))
            .child(tool::status(&self.message, self.failed, cx))
    }
}
