//! Editors for databases, views, routines, triggers, sequences and events: the script is the
//! preview, started from the current definition or from a template of the dialect.

use dbms_core::{Dialect, Engine, ObjectRef};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, v_flex};
use gpui_kit::*;

use crate::tool::{self, Ctx, ToolEvent, button};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Database,
    View,
    Routine,
    Trigger,
    Sequence,
    Event,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Database => "database",
            Kind::View => "view",
            Kind::Routine => "routine",
            Kind::Trigger => "trigger",
            Kind::Sequence => "sequence",
            Kind::Event => "event",
        }
    }

    /// The kinds the engine can hold.
    pub fn available(engine: Engine) -> Vec<Kind> {
        use Kind::*;
        match engine.dialect() {
            Dialect::MySql if engine == Engine::TiDb => vec![Database, View],
            Dialect::MySql => vec![Database, View, Routine, Trigger, Event],
            Dialect::Postgres if engine == Engine::CockroachDb => vec![Database, View, Routine, Sequence],
            Dialect::Postgres | Dialect::MsSql => vec![Database, View, Routine, Trigger, Sequence],
            Dialect::Oracle => vec![View, Routine, Trigger, Sequence],
            Dialect::Sqlite => vec![View, Trigger],
            Dialect::DuckDb => vec![Database, View, Sequence],
            _ => vec![Database, View],
        }
    }
}

/// A line holding only `GO` separates statements; a routine body may contain semicolons.
pub fn batches(script: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for line in script.lines() {
        if line.trim().eq_ignore_ascii_case("GO") {
            out.push(String::new());
        } else if let Some(last) = out.last_mut() {
            last.push_str(line);
            last.push('\n');
        }
    }
    out.into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| s.lines().any(|l| !l.trim().is_empty() && !l.trim_start().starts_with("--")))
        .collect()
}

/// A new object of `kind` in `schema`.
pub fn template(d: Dialect, kind: Kind, schema: &str) -> String {
    let schema = (!schema.is_empty()).then_some(schema);
    let name = |n: &str| d.qualify(schema, n);
    match (kind, d) {
        (Kind::Database, Dialect::MySql) => {
            "CREATE DATABASE new_database CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci\n\
             -- ALTER DATABASE new_database CHARACTER SET utf8mb4\n-- DROP DATABASE new_database"
                .into()
        }
        (Kind::Database, Dialect::Postgres) => {
            "CREATE SCHEMA new_schema\n-- ALTER SCHEMA new_schema OWNER TO some_role\n\
             -- DROP SCHEMA new_schema\n-- CREATE DATABASE new_database ENCODING 'UTF8'"
                .into()
        }
        (Kind::Database, Dialect::MsSql) => {
            "CREATE SCHEMA new_schema\n-- ALTER AUTHORIZATION ON SCHEMA::new_schema TO some_user\n\
             -- DROP SCHEMA new_schema\n-- CREATE DATABASE new_database COLLATE Latin1_General_100_CI_AS_SC_UTF8"
                .into()
        }
        (Kind::Database, Dialect::ClickHouse) => "CREATE DATABASE new_database\n-- DROP DATABASE new_database".into(),
        (Kind::Database, _) => "CREATE SCHEMA new_schema\n-- DROP SCHEMA new_schema".into(),
        (Kind::View, _) => format!(
            "CREATE VIEW {} AS\nSELECT 1 AS one{}",
            name("new_view"),
            if d == Dialect::Oracle { " FROM dual" } else { "" }
        ),
        (Kind::Routine, Dialect::MySql) => {
            format!("CREATE PROCEDURE {}(IN wanted INT)\nBEGIN\n    SELECT wanted;\nEND", name("new_procedure"))
        }
        (Kind::Routine, Dialect::MsSql) => {
            format!("CREATE PROCEDURE {} @wanted int\nAS\nBEGIN\n    SELECT @wanted;\nEND", name("new_procedure"))
        }
        (Kind::Routine, Dialect::Oracle) => {
            format!(
                "CREATE OR REPLACE PROCEDURE {} (wanted IN NUMBER) AS\nBEGIN\n    NULL;\nEND;",
                name("new_procedure")
            )
        }
        (Kind::Routine, _) => format!(
            "CREATE FUNCTION {}(wanted int) RETURNS int\nLANGUAGE sql\nAS $$\n    SELECT wanted\n$$",
            name("new_function")
        ),
        (Kind::Trigger, Dialect::MySql) => format!(
            "CREATE TRIGGER {} BEFORE INSERT ON some_table\nFOR EACH ROW\nBEGIN\n    SET NEW.some_column = NEW.some_column;\nEND",
            name("new_trigger")
        ),
        (Kind::Trigger, Dialect::Postgres) => format!(
            "CREATE FUNCTION {f}() RETURNS trigger\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    RETURN NEW;\nEND\n$$\nGO\n\
             CREATE TRIGGER new_trigger BEFORE INSERT ON {t}\nFOR EACH ROW EXECUTE FUNCTION {f}()",
            f = name("new_trigger_function"),
            t = name("some_table")
        ),
        (Kind::Trigger, Dialect::MsSql) => format!(
            "CREATE TRIGGER {} ON {}\nAFTER INSERT\nAS\nBEGIN\n    SET NOCOUNT ON;\nEND",
            name("new_trigger"),
            name("some_table")
        ),
        (Kind::Trigger, Dialect::Oracle) => format!(
            "CREATE OR REPLACE TRIGGER {} BEFORE INSERT ON {}\nFOR EACH ROW\nBEGIN\n    NULL;\nEND;",
            name("new_trigger"),
            name("some_table")
        ),
        (Kind::Trigger, _) => {
            format!("CREATE TRIGGER {} AFTER INSERT ON some_table\nBEGIN\n    SELECT 1;\nEND", name("new_trigger"))
        }
        (Kind::Sequence, _) => format!("CREATE SEQUENCE {} START WITH 1 INCREMENT BY 1", name("new_sequence")),
        (Kind::Event, _) => format!(
            "CREATE EVENT {}\nON SCHEDULE EVERY 1 DAY\nDO\nBEGIN\n    DELETE FROM some_table WHERE 1 = 0;\nEND",
            name("new_event")
        ),
    }
}

/// The current definition, turned into a script that replaces the object.
pub fn replacing(d: Dialect, kind: Kind, object: &ObjectRef, definition: &str) -> String {
    let definition = definition.trim().trim_end_matches(';');
    let word = match kind {
        Kind::View => "VIEW",
        Kind::Trigger => "TRIGGER",
        Kind::Sequence => "SEQUENCE",
        Kind::Event => "EVENT",
        Kind::Database => "SCHEMA",
        // A MySQL or SQL Server routine says which of the two it is.
        Kind::Routine if definition.to_ascii_uppercase().contains("FUNCTION ") => "FUNCTION",
        Kind::Routine => "PROCEDURE",
    };
    let rest = definition.strip_prefix("CREATE ").map(|r| r.strip_prefix("OR REPLACE ").unwrap_or(r));
    match (d, kind, rest) {
        (Dialect::MsSql, Kind::View | Kind::Routine | Kind::Trigger, Some(rest)) => format!("CREATE OR ALTER {rest}"),
        (Dialect::Postgres | Dialect::Oracle, Kind::View | Kind::Routine | Kind::Trigger, Some(rest))
        | (Dialect::MySql, Kind::View, Some(rest)) => format!("CREATE OR REPLACE {rest}"),
        _ => {
            let name = d.qualify(object.schema.as_deref(), &object.name);
            format!("DROP {word} {name}\nGO\n{definition}")
        }
    }
}

pub struct ObjectEditor {
    ctx: Ctx,
    editor: Entity<EditorState>,
    title: String,
    busy: bool,
    message: String,
    failed: bool,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for ObjectEditor {}

impl ObjectEditor {
    /// With `existing`, its definition is read and turned into a replacing script.
    pub fn new(
        ctx: Ctx,
        kind: Kind,
        schema: &str,
        existing: Option<ObjectRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = match &existing {
            Some(_) => "-- Reading the definition…".to_owned(),
            None => template(ctx.dialect, kind, schema),
        };
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").default_value(text));
        let events = vec![cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.message.clear();
                cx.notify();
            }
        })];
        let title = match &existing {
            Some(object) => format!("Edit {} {}", kind.name(), object.name),
            None => format!("New {}", kind.name()),
        };
        if let Some(object) = existing {
            let (connection, target) = (ctx.connection.clone(), object.clone());
            let dialect = ctx.dialect;
            let task = crate::rt().spawn(async move { connection.driver.ddl(&target).await });
            cx.spawn_in(window, async move |this, cx| {
                let done = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    let text = match done {
                        Ok(Ok(found)) => replacing(dialect, kind, &object, &found),
                        Ok(Err(e)) => format!("-- {e}"),
                        Err(e) => format!("-- {e}"),
                    };
                    this.editor.update(cx, |editor, cx| editor.replace_all(text, window, cx));
                    cx.notify();
                });
            })
            .detach();
        }
        Self { ctx, editor, title, busy: false, message: String::new(), failed: false, _events: events }
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let statements = batches(&self.editor.read(cx).value());
        if statements.is_empty() {
            return;
        }
        let destructive = statements.iter().any(|s| dbms_core::sql::first_word(s) == "DROP");
        let answer = destructive.then(|| {
            window.prompt(
                PromptLevel::Warning,
                "This script drops an object. Apply it?",
                None,
                &["Apply", "Cancel"],
                cx,
            )
        });
        cx.spawn(async move |this, cx| {
            if let Some(answer) = answer
                && answer.await != Ok(0)
            {
                return;
            }
            let _ = this.update(cx, |this, cx| this.run(statements, cx));
        })
        .detach();
    }

    fn run(&mut self, statements: Vec<String>, cx: &mut Context<Self>) {
        self.busy = true;
        let (ctx, single) = (self.ctx.clone(), statements.len() == 1);
        let apply = self.ctx.apply(statements.clone());
        let work = async move {
            // Some statements (CREATE DATABASE) refuse a transaction, so one statement goes alone.
            if single {
                ctx.writable()?;
                ctx.driver().execute(&statements[0]).await.map(drop)
            } else {
                apply.await
            }
        };
        tool::run(cx, work, |this, result, cx| {
            this.busy = false;
            match result {
                Ok(()) => {
                    (this.message, this.failed) = ("Applied.".into(), false);
                    cx.emit(ToolEvent::SchemaChanged);
                }
                Err(e) => (this.message, this.failed) = (e.to_string(), true),
            }
        });
        cx.notify();
    }
}

impl Render for ObjectEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let message = if self.ctx.read_only { "Read-only connection." } else { &self.message };
        v_flex()
            .size_full()
            .child(
                tool::bar(cx)
                    .child(tool::heading(self.title.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("A line with GO separates statements."),
                    )
                    .child(div().flex_1())
                    .child(
                        button("apply", "Apply")
                            .primary()
                            .disabled(self.busy || self.ctx.read_only)
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    )
                    .child(button("to-editor", "Copy to editor").on_click(cx.listener(|this, _, _, cx| {
                        let text = this.editor.read(cx).value().to_string();
                        cx.emit(ToolEvent::Sql(text));
                    }))),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(13.))
                    .child(Editor::new(&self.editor).h(relative(1.)).appearance(false)),
            )
            .child(tool::status(message, self.failed, cx))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use dbms_core::{Dialect, ObjectRef};

    use super::{Kind, batches, replacing};

    #[test]
    fn scripts_split_on_go_and_replace_what_exists() {
        assert_eq!(batches("-- note\nGO\nSELECT 1;\n go \nSELECT 2"), ["SELECT 1;", "SELECT 2"]);
        let view = ObjectRef { schema: Some("s".into()), name: "v".into(), ..Default::default() };
        let found = "CREATE VIEW s.v AS SELECT 1;";
        assert_eq!(replacing(Dialect::Postgres, Kind::View, &view, found), "CREATE OR REPLACE VIEW s.v AS SELECT 1");
        assert!(replacing(Dialect::Sqlite, Kind::View, &view, found).starts_with("DROP VIEW \"s\".\"v\"\nGO\nCREATE"));
    }
}
