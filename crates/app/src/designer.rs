//! The table designer: a form over the engine-neutral `Table`, with the SQL it would run.

use dbms_core::edit::table_diff;
use dbms_core::{Column, FkAction, ForeignKey, Index, IndexColumn, SchemaChange, Scope, Table};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, resizable_panel, v_flex, v_resizable,
};
use gpui_kit::*;

use crate::tool::{self, Ctx, ToolEvent, button, icon_button};

struct ColumnRow {
    original: Option<String>,
    /// What the form does not show (generated expression, collation) is kept.
    base: Column,
    name: Entity<InputState>,
    data_type: Entity<InputState>,
    default: Entity<InputState>,
    comment: Entity<InputState>,
    primary: bool,
}

struct IndexRow {
    base: Index,
    name: Entity<InputState>,
    columns: Entity<InputState>,
}

struct KeyRow {
    base: ForeignKey,
    name: Entity<InputState>,
    columns: Entity<InputState>,
    table: Entity<InputState>,
    references: Entity<InputState>,
}

pub struct Designer {
    ctx: Ctx,
    schema: String,
    /// `None` while the table does not exist yet.
    original: Option<Table>,
    name: Entity<InputState>,
    comment: Entity<InputState>,
    engine: Entity<InputState>,
    checks: Entity<InputState>,
    options: Entity<InputState>,
    columns: Vec<ColumnRow>,
    indexes: Vec<IndexRow>,
    keys: Vec<KeyRow>,
    busy: bool,
    message: String,
    failed: bool,
    events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for Designer {}

fn names(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// `a, b desc` as index columns.
fn index_columns(text: &str) -> Vec<IndexColumn> {
    names(text)
        .into_iter()
        .map(|part| match part.rsplit_once(' ') {
            Some((name, order)) if order.eq_ignore_ascii_case("desc") => {
                IndexColumn { name: name.trim().into(), descending: true }
            }
            _ => IndexColumn { name: part, descending: false },
        })
        .collect()
}

fn index_text(columns: &[IndexColumn]) -> String {
    columns
        .iter()
        .map(|c| if c.descending { format!("{} desc", c.name) } else { c.name.clone() })
        .collect::<Vec<_>>()
        .join(", ")
}

fn action_name(a: FkAction) -> &'static str {
    match a {
        FkAction::NoAction => "No action",
        FkAction::Restrict => "Restrict",
        FkAction::Cascade => "Cascade",
        FkAction::SetNull => "Set null",
        FkAction::SetDefault => "Set default",
    }
}

fn next_action(a: FkAction) -> FkAction {
    match a {
        FkAction::NoAction => FkAction::Restrict,
        FkAction::Restrict => FkAction::Cascade,
        FkAction::Cascade => FkAction::SetNull,
        FkAction::SetNull => FkAction::SetDefault,
        FkAction::SetDefault => FkAction::NoAction,
    }
}

impl Designer {
    pub fn new(ctx: Ctx, schema: String, table: Option<Table>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = tool::input(window, cx, "Table name", "");
        let comment = tool::input(window, cx, "Comment", "");
        let engine = tool::input(window, cx, "Storage engine", "");
        let checks = tool::input(window, cx, "Check conditions, separated by ;", "");
        let options = tool::input(window, cx, "Clauses after the columns, for example PARTITION BY or TABLESPACE", "");
        let mut designer = Self {
            ctx,
            schema,
            original: None,
            name,
            comment,
            engine,
            checks,
            options,
            columns: Vec::new(),
            indexes: Vec::new(),
            keys: Vec::new(),
            busy: false,
            message: String::new(),
            failed: false,
            events: Vec::new(),
        };
        match table {
            Some(table) => designer.load(table, window, cx),
            None => {
                designer.watch_all(window, cx);
                let id_type = match designer.ctx.dialect {
                    dbms_core::Dialect::Sqlite => "INTEGER",
                    dbms_core::Dialect::ClickHouse => "UInt64",
                    dbms_core::Dialect::Oracle => "NUMBER(10)",
                    _ => "int",
                };
                let id = Column { name: "id".into(), data_type: id_type.into(), ..Default::default() };
                designer.add_column(id, None, true, window, cx);
            }
        }
        designer
    }

    fn input(
        &mut self,
        placeholder: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let input = tool::input(window, cx, placeholder, value);
        self.watch(&input, window, cx);
        input
    }

    /// The preview follows the form.
    fn watch(&mut self, input: &Entity<InputState>, window: &mut Window, cx: &mut Context<Self>) {
        self.events.push(cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.message.clear();
                cx.emit(ToolEvent::Dirty(!this.statements(cx).is_ok_and(|s| s.is_empty())));
                cx.notify();
            }
        }));
    }

    fn watch_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let inputs = [&self.name, &self.comment, &self.engine, &self.checks, &self.options].map(Clone::clone);
        for input in inputs {
            self.watch(&input, window, cx);
        }
    }

    /// Fills the form from a table of the catalog.
    fn load(&mut self, table: Table, window: &mut Window, cx: &mut Context<Self>) {
        self.events.clear();
        let values = [
            (self.name.clone(), table.name.clone()),
            (self.comment.clone(), table.comment.clone().unwrap_or_default()),
            (self.engine.clone(), table.engine.clone().unwrap_or_default()),
            (self.checks.clone(), table.checks.join("; ")),
            (self.options.clone(), table.options.clone().unwrap_or_default()),
        ];
        for (input, value) in values {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        self.watch_all(window, cx);
        (self.columns, self.indexes, self.keys) = Default::default();
        for column in &table.columns {
            let primary = table.primary_key.contains(&column.name);
            self.add_column(column.clone(), Some(column.name.clone()), primary, window, cx);
        }
        for index in &table.indexes {
            self.add_index(index.clone(), window, cx);
        }
        for key in &table.foreign_keys {
            self.add_key(key.clone(), window, cx);
        }
        self.original = Some(table);
    }

    fn add_column(
        &mut self,
        base: Column,
        original: Option<String>,
        primary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = ColumnRow {
            name: self.input("Column", &base.name, window, cx),
            data_type: self.input("Type", &base.data_type, window, cx),
            default: self.input("Default (SQL)", base.default.as_deref().unwrap_or_default(), window, cx),
            comment: self.input("Comment", base.comment.as_deref().unwrap_or_default(), window, cx),
            original,
            primary,
            base,
        };
        self.columns.push(row);
        cx.notify();
    }

    fn add_index(&mut self, base: Index, window: &mut Window, cx: &mut Context<Self>) {
        let row = IndexRow {
            name: self.input("Index name", &base.name, window, cx),
            columns: self.input("Columns: a, b desc", &index_text(&base.columns), window, cx),
            base,
        };
        self.indexes.push(row);
        cx.notify();
    }

    fn add_key(&mut self, base: ForeignKey, window: &mut Window, cx: &mut Context<Self>) {
        let row = KeyRow {
            name: self.input("Key name", &base.name, window, cx),
            columns: self.input("Columns", &base.columns.join(", "), window, cx),
            table: self.input("References table", &base.ref_table, window, cx),
            references: self.input("Referenced columns", &base.ref_columns.join(", "), window, cx),
            base,
        };
        self.keys.push(row);
        cx.notify();
    }

    /// The table the form describes, and the (old, new) names of renamed columns.
    fn build(&self, cx: &App) -> (Table, Vec<(String, String)>) {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let some = |text: String| (!text.is_empty()).then_some(text);
        let mut table = self.original.clone().unwrap_or_else(|| Table {
            schema: (!self.schema.is_empty()).then(|| self.schema.clone()),
            ..Default::default()
        });
        table.name = read(&self.name);
        table.comment = some(read(&self.comment));
        table.engine = some(read(&self.engine));
        table.checks =
            read(&self.checks).split(';').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
        table.options = some(read(&self.options));
        let mut renamed = Vec::new();
        table.columns = Vec::new();
        let mut primary = Vec::new();
        for row in &self.columns {
            let mut column = row.base.clone();
            column.name = read(&row.name);
            column.data_type = read(&row.data_type);
            column.default = some(read(&row.default));
            column.comment = some(read(&row.comment));
            if row.primary {
                // A column that joins the key stops being nullable; an existing key stays as it is.
                let had = self
                    .original
                    .as_ref()
                    .is_some_and(|t| row.original.as_ref().is_some_and(|name| t.primary_key.contains(name)));
                column.nullable &= had;
                primary.push(column.name.clone());
            }
            if let Some(original) = &row.original
                && *original != column.name
            {
                renamed.push((original.clone(), column.name.clone()));
            }
            table.columns.push(column);
        }
        // The order of an existing key is kept while its columns are the same.
        let kept: Vec<String> = table
            .primary_key
            .iter()
            .map(|k| renamed.iter().find(|r| r.0 == *k).map_or(k.clone(), |r| r.1.clone()))
            .collect();
        if kept.len() != primary.len() || !kept.iter().all(|k| primary.contains(k)) {
            table.primary_key = primary;
        } else {
            table.primary_key = kept;
        }
        table.indexes = self
            .indexes
            .iter()
            .map(|row| Index { name: read(&row.name), columns: index_columns(&read(&row.columns)), ..row.base.clone() })
            .collect();
        table.foreign_keys = self
            .keys
            .iter()
            .map(|row| ForeignKey {
                name: read(&row.name),
                columns: names(&read(&row.columns)),
                ref_table: read(&row.table),
                ref_columns: names(&read(&row.references)),
                // An existing key is left as the catalog gave it; a new one points into this schema.
                ref_schema: if row.base.ref_table.is_empty() {
                    table.schema.clone()
                } else {
                    row.base.ref_schema.clone()
                },
                ..row.base.clone()
            })
            .collect();
        (table, renamed)
    }

    /// What Apply would run; empty when nothing differs.
    fn statements(&self, cx: &App) -> Result<Vec<String>, String> {
        let (table, renamed) = self.build(cx);
        if table.name.is_empty() {
            return Err("Name the table.".into());
        }
        if table.columns.iter().any(|c| c.name.is_empty()) {
            return Err("Every column needs a name.".into());
        }
        if table.indexes.iter().any(|i| i.name.is_empty() || i.columns.is_empty()) {
            return Err("Every index needs a name and columns.".into());
        }
        if table.foreign_keys.iter().any(|k| k.columns.is_empty() || k.ref_table.is_empty() || k.ref_columns.is_empty())
        {
            return Err("Every foreign key needs columns, a table and referenced columns.".into());
        }
        let change = match &self.original {
            None => SchemaChange::CreateTable(Box::new(table)),
            Some(old) => {
                let actions = table_diff(old, &table, &renamed);
                if actions.is_empty() {
                    return Ok(Vec::new());
                }
                SchemaChange::AlterTable { table: Box::new(old.clone()), actions }
            }
        };
        self.ctx.driver().render_ddl(&change).map_err(|e| e.to_string())
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(statements) = self.statements(cx) else { return };
        let destructive = statements.iter().any(|s| s.contains("DROP "));
        let answer = destructive.then(|| {
            window.prompt(
                PromptLevel::Warning,
                "Apply changes that drop something?",
                Some(&tool::script(&statements)),
                &["Apply", "Cancel"],
                cx,
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(answer) = answer
                && answer.await != Ok(0)
            {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| this.run(statements, window, cx));
        })
        .detach();
    }

    fn run(&mut self, statements: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (table, _) = self.build(cx);
        let apply = self.ctx.apply(statements);
        let connection = self.ctx.connection.clone();
        let schema = table.schema.clone().or_else(|| (!self.schema.is_empty()).then(|| self.schema.clone()));
        self.busy = true;
        let task = crate::rt().spawn(async move {
            apply.await?;
            let scope = Scope { database: None, schema };
            connection.driver.catalog(&scope).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let done = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match done {
                    Ok(Ok(catalog)) => {
                        // Read back, so that what is shown is what the server made.
                        let found = catalog
                            .schemas
                            .iter()
                            .filter(|s| this.schema.is_empty() || s.name == this.schema)
                            .flat_map(|s| &s.tables)
                            .find(|t| t.name.eq_ignore_ascii_case(&table.name))
                            .cloned();
                        if let Some(found) = found {
                            this.load(found, window, cx);
                        }
                        (this.message, this.failed) = ("Applied.".into(), false);
                        cx.emit(ToolEvent::SchemaChanged);
                        cx.emit(ToolEvent::Dirty(false));
                    }
                    Ok(Err(e)) => (this.message, this.failed) = (e.to_string(), true),
                    Err(e) => (this.message, this.failed) = (e.to_string(), true),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn form(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let field = |input: &Entity<InputState>, width: f32| div().w(px(width)).child(Input::new(input).small());
        let columns = self.columns.iter().enumerate().map(|(i, row)| {
            h_flex()
                .gap_2()
                .child(field(&row.name, 170.))
                .child(field(&row.data_type, 150.))
                .child(button(("pk", i), "PK").selected(row.primary).on_click(cx.listener(move |this, _, _, cx| {
                    this.columns[i].primary = !this.columns[i].primary;
                    cx.notify();
                })))
                .child(
                    button(("null", i), "Null")
                        .selected(row.base.nullable && !row.primary)
                        .disabled(row.primary)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.columns[i].base.nullable = !this.columns[i].base.nullable;
                            cx.notify();
                        })),
                )
                .child(button(("auto", i), "Auto").selected(row.base.auto_increment).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.columns[i].base.auto_increment = !this.columns[i].base.auto_increment;
                        cx.notify();
                    },
                )))
                .child(field(&row.default, 150.))
                .child(field(&row.comment, 180.))
                .child(icon_button(("drop-column", i), "close", "Remove the column").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.columns.remove(i);
                        cx.notify();
                    },
                )))
        });
        let indexes = self.indexes.iter().enumerate().map(|(i, row)| {
            h_flex()
                .gap_2()
                .child(field(&row.name, 220.))
                .child(field(&row.columns, 320.))
                .child(button(("unique", i), "Unique").selected(row.base.unique).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.indexes[i].base.unique = !this.indexes[i].base.unique;
                        cx.notify();
                    },
                )))
                .child(icon_button(("drop-index", i), "close", "Remove the index").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.indexes.remove(i);
                        cx.notify();
                    },
                )))
        });
        let keys = self.keys.iter().enumerate().map(|(i, row)| {
            h_flex()
                .gap_2()
                .child(field(&row.name, 170.))
                .child(field(&row.columns, 150.))
                .child(field(&row.table, 150.))
                .child(field(&row.references, 150.))
                .child(button(("on-delete", i), &format!("Delete: {}", action_name(row.base.on_delete))).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.keys[i].base.on_delete = next_action(this.keys[i].base.on_delete);
                        cx.notify();
                    }),
                ))
                .child(button(("on-update", i), &format!("Update: {}", action_name(row.base.on_update))).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.keys[i].base.on_update = next_action(this.keys[i].base.on_update);
                        cx.notify();
                    }),
                ))
                .child(icon_button(("drop-key", i), "close", "Remove the foreign key").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.keys.remove(i);
                        cx.notify();
                    },
                )))
        });
        div().id("designer").size_full().overflow_scroll().p_3().child(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .child(field(&self.name, 260.))
                        .child(field(&self.comment, 260.))
                        .child(field(&self.engine, 180.)),
                )
                .child(h_flex().gap_2().pt_2().child(tool::heading("Columns")).child(
                    button("add-column", "Add").on_click(cx.listener(|this, _, window, cx| {
                        let column = Column { nullable: true, ..Default::default() };
                        this.add_column(column, None, false, window, cx);
                    })),
                ))
                .children(columns)
                .child(
                    h_flex().gap_2().pt_2().child(tool::heading("Indexes")).child(
                        button("add-index", "Add")
                            .on_click(cx.listener(|this, _, window, cx| this.add_index(Index::default(), window, cx))),
                    ),
                )
                .children(indexes)
                .child(
                    h_flex().gap_2().pt_2().child(tool::heading("Foreign keys")).child(
                        button("add-key", "Add").on_click(
                            cx.listener(|this, _, window, cx| this.add_key(ForeignKey::default(), window, cx)),
                        ),
                    ),
                )
                .children(keys)
                .child(section_title("Checks"))
                .child(field(&self.checks, 600.))
                .child(section_title("Table options (new tables only)"))
                .child(field(&self.options, 600.)),
        )
    }
}

fn section_title(text: &'static str) -> Div {
    tool::heading(text).pt_2()
}

impl Render for Designer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (sql, problem) = match self.statements(cx) {
            Ok(statements) if statements.is_empty() => ("-- No changes.".to_owned(), false),
            Ok(statements) => (tool::script(&statements), false),
            Err(e) => (format!("-- {e}"), true),
        };
        let runnable = !problem && !sql.starts_with("-- No changes") && !self.busy && !self.ctx.read_only;
        let title = match &self.original {
            Some(table) => format!("Design {}", table.name),
            None => "New table".to_owned(),
        };
        let copy = sql.clone();
        let form = self.form(cx);
        let message = if self.ctx.read_only { "Read-only connection." } else { &self.message };
        v_flex()
            .size_full()
            .child(
                tool::bar(cx)
                    .child(tool::heading(title))
                    .child(div().flex_1())
                    .child(
                        button("apply", "Apply")
                            .primary()
                            .disabled(!runnable)
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    )
                    .child(button("to-editor", "Copy to editor").on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ToolEvent::Sql(copy.clone()));
                    }))),
            )
            .child(div().flex_1().min_h_0().child(
                v_resizable("designer-split").child(resizable_panel().child(form)).child(
                    resizable_panel().size(px(220.)).child(
                        div().size_full().border_t_1().border_color(cx.theme().border).child(tool::preview(&sql, cx)),
                    ),
                ),
            ))
            .child(tool::status(message, self.failed, cx))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::{index_columns, index_text};

    #[test]
    fn index_columns_round_trip() {
        let columns = index_columns("a, b DESC,");
        assert!(columns[1].descending && !columns[0].descending);
        assert_eq!(index_text(&columns), "a, b desc");
    }
}
