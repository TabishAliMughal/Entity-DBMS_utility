//! The Data Export Wizard: tables, a schema or a whole database to an SQL script or CSV files.

use std::collections::BTreeSet;
use std::path::PathBuf;

use dbms_core::bulk::{self, DumpOptions, csv_files};
use dbms_core::transfer::TextOptions;
use dbms_core::{CancelToken, DbError, Dialect, Scope};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::import_wizard::field;
use crate::query::home;
use crate::rt;
use crate::tool::{self, Ctx, ToolEvent, button, picker};

const DELIMITERS: [(&str, u8); 4] = [("Comma", b','), ("Semicolon", b';'), ("Tab", b'\t'), ("Pipe", b'|')];
const CONTENTS: [&str; 3] = ["Structure and data", "Structure only", "Data only"];
const ALL: &str = "Whole database";

/// Schema and table.
type Name = (String, String);

pub struct ExportWizard {
    ctx: Ctx,
    step: usize,
    schemas: Vec<String>,
    /// Empty: the whole database.
    schema: String,
    tables: Vec<Name>,
    chosen: BTreeSet<Name>,
    loading: bool,
    csv: bool,
    content: usize,
    delimiter: usize,
    header: bool,
    null: Entity<InputState>,
    running: Option<CancelToken>,
    message: String,
    failed: bool,
}

impl EventEmitter<ToolEvent> for ExportWizard {}

impl Drop for ExportWizard {
    fn drop(&mut self) {
        if let Some(token) = &self.running {
            token.mark_cancelled();
        }
    }
}

impl ExportWizard {
    /// `schema` empty starts with the whole database; `table` names the only one ticked.
    pub fn new(
        ctx: Ctx,
        schemas: Vec<String>,
        schema: String,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let null = tool::input(window, cx, "Empty field", "");
        // SQL Server, Oracle and DuckDB can be written as data only when the structure cannot.
        let content = if matches!(ctx.dialect, Dialect::Oracle | Dialect::DuckDb) { 2 } else { 0 };
        let mut this = Self {
            ctx,
            step: 0,
            schemas,
            schema,
            tables: Vec::new(),
            chosen: BTreeSet::new(),
            loading: false,
            csv: false,
            content,
            delimiter: 0,
            header: true,
            null,
            running: None,
            message: String::new(),
            failed: false,
        };
        this.load(table, cx);
        this
    }

    fn scope(&self) -> Scope {
        Scope { database: None, schema: (!self.schema.is_empty()).then(|| self.schema.clone()) }
    }

    fn load(&mut self, only: String, cx: &mut Context<Self>) {
        self.loading = true;
        (self.tables, self.chosen) = (Vec::new(), BTreeSet::new());
        let (connection, scope, schema) = (self.ctx.connection.clone(), self.scope(), self.schema.clone());
        let work = async move { connection.driver.catalog(&scope).await };
        tool::run(cx, work, move |this, found, _| {
            if this.schema != schema {
                return;
            }
            this.loading = false;
            match found {
                Ok(catalog) => {
                    this.tables = catalog
                        .schemas
                        .iter()
                        .flat_map(|s| s.tables.iter().map(|t| (s.name.clone(), t.name.clone())))
                        .collect();
                    this.chosen = this.tables.iter().filter(|t| only.is_empty() || t.1 == only).cloned().collect();
                }
                Err(e) => (this.message, this.failed) = (e.to_string(), true),
            }
        });
    }

    /// What is written: the choices or, with everything ticked, the scope as a whole.
    fn dump_options(&self) -> DumpOptions {
        let all = self.chosen.len() == self.tables.len();
        DumpOptions {
            structure: self.content != 2,
            data: self.content != 1,
            tables: if all { Vec::new() } else { self.chosen.iter().cloned().collect() },
        }
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.csv {
            let chosen = cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("Export here".into()),
            });
            let tables = self.csv_tables();
            cx.spawn_in(window, async move |this, cx| {
                let Ok(Ok(Some(paths))) = chosen.await else { return };
                let Some(folder) = paths.into_iter().next() else { return };
                let files = csv_files(&folder, &tables);
                let existing = files.iter().filter(|f| f.exists()).count();
                if existing > 0 {
                    let Ok(answer) = this.update_in(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            &format!("Replace {existing} existing files?"),
                            Some("Files of the same names are in that folder already."),
                            &["Replace", "Cancel"],
                            cx,
                        )
                    }) else {
                        return;
                    };
                    if answer.await != Ok(0) {
                        return;
                    }
                }
                let _ = this.update(cx, |this, cx| this.write_csv(tables, files, folder, cx));
            })
            .detach();
        } else {
            let stem = self.chosen.first().filter(|_| self.chosen.len() == 1).map(|t| t.1.clone());
            let stem = stem.or_else(|| Some(self.schema.clone()).filter(|s| !s.is_empty()));
            let name = format!("{}.sql", stem.unwrap_or_else(|| "dump".into()));
            // The system's save dialog asks before an existing file is replaced.
            let chosen = cx.prompt_for_new_path(&home(), Some(&name));
            cx.spawn(async move |this, cx| {
                let Ok(Ok(Some(path))) = chosen.await else { return };
                let _ = this.update(cx, |this, cx| this.write_sql(path, cx));
            })
            .detach();
        }
    }

    fn csv_tables(&self) -> Vec<(Option<String>, String)> {
        let qualified = self.ctx.driver().capabilities().has_schemas;
        self.chosen
            .iter()
            .map(|(schema, table)| {
                ((qualified || self.ctx.dialect == Dialect::MySql).then(|| schema.clone()), table.clone())
            })
            .collect()
    }

    fn write_csv(
        &mut self,
        tables: Vec<(Option<String>, String)>,
        files: Vec<PathBuf>,
        folder: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let options = TextOptions {
            null: self.null.read(cx).value().to_string(),
            delimiter: Some(DELIMITERS[self.delimiter].1),
            header: self.header,
            ..TextOptions::default()
        };
        let connection = self.ctx.connection.clone();
        self.work(cx, move |token, send| async move {
            let rows = bulk::export_tables(connection.driver.as_ref(), &tables, &files, &options, &token, |t, n| {
                let _ = send.send(format!("{t}: {n} rows"));
            })
            .await?;
            Ok(format!("Wrote {} files, {rows} rows, to {}", files.len(), folder.display()))
        });
    }

    fn write_sql(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (connection, scope, options) = (self.ctx.connection.clone(), self.scope(), self.dump_options());
        self.work(cx, move |token, send| async move {
            let report = bulk::dump(connection.driver.as_ref(), &scope, &path, &options, &token, |t, n| {
                let _ = send.send(format!("{t}: {n} rows"));
            })
            .await?;
            let mut done = format!("Wrote {} tables, {} rows, to {}", report.tables, report.rows, path.display());
            for warning in report.warnings {
                done.push(' ');
                done.push_str(&warning);
            }
            Ok(done)
        });
    }

    /// Runs an export off the UI thread, showing what it sends and how it ends.
    fn work<F>(
        &mut self,
        cx: &mut Context<Self>,
        start: impl FnOnce(CancelToken, tokio::sync::mpsc::UnboundedSender<String>) -> F,
    ) where
        F: Future<Output = dbms_core::Result<String>> + Send + 'static,
    {
        if self.running.is_some() {
            return;
        }
        let token = CancelToken::new();
        self.running = Some(token.clone());
        (self.message, self.failed) = ("Exporting…".into(), false);
        cx.emit(ToolEvent::Dirty(true));
        let (send, mut steps) = tokio::sync::mpsc::unbounded_channel();
        let task = rt().spawn(start(token, send));
        cx.spawn(async move |this, cx| {
            while let Some(mut step) = steps.recv().await {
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
            let done = task.await.unwrap_or_else(|e| Err(DbError::Other(e.to_string())));
            let _ = this.update(cx, |this, cx| {
                this.running = None;
                (this.message, this.failed) = match done {
                    Ok(message) => (message, false),
                    Err(DbError::Cancelled) => ("Cancelled. The file being written was removed.".into(), true),
                    Err(e) => (e.to_string(), true),
                };
                cx.emit(ToolEvent::Dirty(false));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn objects_step(&self, cx: &mut Context<Self>) -> Div {
        let mut head = h_flex().flex_wrap().gap_3().items_center();
        if !self.schemas.is_empty() {
            let mysql = self.ctx.dialect == Dialect::MySql;
            // In MySQL the schema is the database, and all of them are the server.
            let kind = if mysql { "Database" } else { "Schema" };
            let all = if mysql { "All databases" } else { ALL };
            let mut names = vec![all.to_owned()];
            names.extend(self.schemas.iter().cloned());
            let label = if self.schema.is_empty() { all } else { &self.schema };
            head = head.child(field(
                kind,
                picker(cx, "schema", label, names, |this: &mut Self, i, _, cx| {
                    this.schema = i.checked_sub(1).and_then(|i| this.schemas.get(i)).cloned().unwrap_or_default();
                    this.load(String::new(), cx);
                }),
            ));
        }
        head = head
            .child(button("all", "Select all").on_click(cx.listener(|this, _, _, cx| {
                this.chosen = this.tables.iter().cloned().collect();
                cx.notify();
            })))
            .child(button("none", "Select none").on_click(cx.listener(|this, _, _, cx| {
                this.chosen.clear();
                cx.notify();
            })))
            .child(format!("{} of {} tables", self.chosen.len(), self.tables.len()));
        let several = self.schemas.len() > 1 && self.schema.is_empty();
        let rows = self.tables.iter().enumerate().map(|(i, name)| {
            let label = if several { format!("{}.{}", name.0, name.1) } else { name.1.clone() };
            let name = name.clone();
            Checkbox::new(("table", i)).label(label).checked(self.chosen.contains(&name)).on_click(cx.listener(
                move |this, on: &bool, _, cx| {
                    if *on {
                        this.chosen.insert(name.clone());
                    } else {
                        this.chosen.remove(&name);
                    }
                    cx.notify();
                },
            ))
        });
        v_flex().gap_2().child(head).children(self.loading.then_some("Reading the tables…")).children(rows)
    }

    fn format_step(&self, cx: &mut Context<Self>) -> Div {
        let format = |id: &'static str, label: &'static str, csv: bool, cx: &mut Context<Self>| {
            Checkbox::new(id).label(label).checked(self.csv == csv).on_click(cx.listener(
                move |this, _: &bool, _, cx| {
                    this.csv = csv;
                    cx.notify();
                },
            ))
        };
        let body = v_flex().gap_3().child(format("sql", "SQL script", false, cx)).child(format(
            "csv",
            "CSV, one file for each table",
            true,
            cx,
        ));
        if self.csv {
            let delimiters = DELIMITERS.map(|d| d.0.to_owned()).to_vec();
            body.child(field(
                "Delimiter",
                picker(cx, "delimiter", DELIMITERS[self.delimiter].0, delimiters, |this: &mut Self, i, _, _| {
                    this.delimiter = i;
                }),
            ))
            .child(Checkbox::new("header").label("First row holds the names").checked(self.header).on_click(
                cx.listener(|this, on: &bool, _, cx| {
                    this.header = *on;
                    cx.notify();
                }),
            ))
            .child(field("Write NULL as", div().w(px(130.)).child(Input::new(&self.null).small())))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                "Left empty, NULL and an empty string look the same. \\N keeps them apart; import with the same text.",
            ))
        } else {
            body.child(field(
                "Write",
                picker(
                    cx,
                    "content",
                    CONTENTS[self.content],
                    CONTENTS.map(str::to_owned).to_vec(),
                    |this: &mut Self, i, _, _| {
                        this.content = i;
                    },
                ),
            ))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                "The script never drops anything. Views, routines and triggers are written when every table is chosen.",
            ))
        }
    }

    fn run_step(&self) -> Div {
        let what = if self.csv {
            "as CSV files into a folder you choose".to_owned()
        } else {
            format!("as one SQL script ({})", CONTENTS[self.content].to_lowercase())
        };
        v_flex().gap_2().child(format!("Export {} tables {what}.", self.chosen.len()))
    }
}

impl Render for ExportWizard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (primary, muted) = (cx.theme().primary, cx.theme().muted_foreground);
        let trail = ["Objects", "Format", "Run"].into_iter().enumerate().map(|(i, name)| {
            div()
                .text_color(if i == self.step { primary } else { muted })
                .when(i == self.step, |d| d.font_weight(FontWeight::SEMIBOLD))
                .child(format!("{}. {name}", i + 1))
        });
        let body = match self.step {
            0 => self.objects_step(cx),
            1 => self.format_step(cx),
            _ => self.run_step(),
        };
        let running = self.running.is_some();
        let mut footer = h_flex().flex_none().gap_2().px_4().py_2().border_t_1().border_color(cx.theme().border);
        footer = footer.child(button("back", "Back").disabled(self.step == 0 || running).on_click(cx.listener(
            |this, _, _, cx| {
                this.step -= 1;
                (this.message, this.failed) = (String::new(), false);
                cx.notify();
            },
        )));
        footer = if self.step < 2 {
            footer.child(button("next", "Next").primary().disabled(self.chosen.is_empty()).on_click(cx.listener(
                |this, _, _, cx| {
                    this.step += 1;
                    cx.notify();
                },
            )))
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
                button("start", "Start export…")
                    .primary()
                    .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
            )
        };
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
                    .child(tool::heading("Data Export Wizard"))
                    .children(trail),
            )
            .child(div().flex_1().min_h_0().child(div().size_full().p_4().overflow_y_scrollbar().child(body)))
            .child(tool::status(&self.message, self.failed, cx))
            .child(footer)
    }
}
