//! Import of a CSV, TSV or JSON file into a table, and dump and restore of SQL scripts.

use std::path::PathBuf;

use dbms_core::transfer::{Format, ImportPlan, Preview, TextOptions, dump, import, preview, restore};
use dbms_core::{DbError, Scope, Table};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use crate::query::{format_of, home};
use crate::rt;
use crate::tool::{self, Ctx, ToolEvent, button};

pub struct Wizard {
    ctx: Ctx,
    schema: String,
    file: Option<(PathBuf, Format)>,
    found: Preview,
    target: Entity<InputState>,
    /// For each column of the file, the table column it goes to; `None` leaves it out.
    mapping: Vec<Option<usize>>,
    skip_errors: bool,
    stop_on_error: bool,
    with_data: bool,
    busy: bool,
    message: String,
    errors: Vec<String>,
    failed: bool,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for Wizard {}

/// File columns onto table columns of the same name, ignoring case.
fn match_names(file: &[String], table: &[&str]) -> Vec<Option<usize>> {
    file.iter().map(|name| table.iter().position(|c| c.eq_ignore_ascii_case(name.trim()))).collect()
}

impl Wizard {
    pub fn new(ctx: Ctx, schema: String, table: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let target = tool::input(window, cx, "Table to import into", table);
        let events = vec![cx.subscribe_in(&target, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.remap(cx);
            }
        })];
        Self {
            ctx,
            schema,
            file: None,
            found: Preview::default(),
            target,
            mapping: Vec::new(),
            skip_errors: false,
            stop_on_error: true,
            with_data: true,
            busy: false,
            message: String::new(),
            errors: Vec::new(),
            failed: false,
            _events: events,
        }
    }

    fn table(&self, cx: &App) -> Option<&Table> {
        self.ctx.table(&self.schema, self.target.read(cx).value().trim())
    }

    fn remap(&mut self, cx: &mut Context<Self>) {
        let columns: Vec<&str> =
            self.table(cx).map(|t| t.columns.iter().map(|c| c.name.as_str()).collect()).unwrap_or_default();
        self.mapping = match_names(&self.found.names, &columns);
        cx.notify();
    }

    fn report(&mut self, message: String, failed: bool) {
        (self.message, self.failed, self.busy) = (message, failed, false);
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let chosen =
            cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let format = format_of(&path);
            let file = path.clone();
            let done = rt().spawn_blocking(move || preview(format, &file, &TextOptions::default(), 20)).await;
            let _ = this.update(cx, |this, cx| {
                match done {
                    Ok(Ok(found)) => {
                        this.found = found;
                        this.file = Some((path, format));
                        this.errors.clear();
                        this.report(String::new(), false);
                        this.remap(cx);
                    }
                    Ok(Err(e)) => this.report(e.to_string(), true),
                    Err(e) => this.report(e.to_string(), true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_import(&mut self, cx: &mut Context<Self>) {
        let Some((path, format)) = self.file.clone() else { return };
        let Some(table) = self.table(cx) else { return };
        let columns: Vec<(usize, String, String)> = self
            .mapping
            .iter()
            .enumerate()
            .filter_map(|(file, to)| {
                let column = table.columns.get((*to)?)?;
                Some((file, column.name.clone(), column.data_type.clone()))
            })
            .collect();
        if columns.is_empty() {
            return;
        }
        let plan = ImportPlan {
            schema: table.schema.clone(),
            table: table.name.clone(),
            columns,
            skip_errors: self.skip_errors,
        };
        if let Err(e) = self.ctx.writable() {
            self.report(e.to_string(), true);
            return;
        }
        let connection = self.ctx.connection.clone();
        self.busy = true;
        self.message = "Importing…".into();
        self.errors.clear();
        let work = async move {
            import(connection.driver.as_ref(), format, &path, &TextOptions::default(), &plan, |_| {}).await
        };
        tool::run(cx, work, |this, result, cx| match result {
            Ok(report) => {
                this.errors = report.errors.iter().map(|(row, e)| format!("Row {row}: {e}")).collect();
                this.report(format!("Inserted {} rows, {} failed.", report.inserted, report.failed), report.failed > 0);
                cx.emit(ToolEvent::SchemaChanged);
            }
            Err(e) => this.report(e.to_string(), true),
        });
        cx.notify();
    }

    fn run_dump(&mut self, cx: &mut Context<Self>) {
        let name = format!("{}.sql", if self.schema.is_empty() { "dump" } else { &self.schema });
        let chosen = cx.prompt_for_new_path(&home(), Some(&name));
        let connection = self.ctx.connection.clone();
        let scope = Scope { database: None, schema: (!self.schema.is_empty()).then(|| self.schema.clone()) };
        let data = self.with_data;
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let _ = this.update(cx, |this, cx| {
                (this.busy, this.message) = (true, "Writing the script…".into());
                cx.notify();
            });
            let file = path.clone();
            let done =
                rt().spawn(async move { dump(connection.driver.as_ref(), &scope, &file, data, |_, _| {}).await }).await;
            let _ = this.update(cx, |this, cx| {
                match done {
                    Ok(Ok(())) => this.report(format!("Wrote {}", path.display()), false),
                    Ok(Err(e)) => this.report(e.to_string(), true),
                    Err(e) => this.report(e.to_string(), true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_restore(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.ctx.writable() {
            self.report(e.to_string(), true);
            return;
        }
        let chosen =
            cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
        let (connection, stop) = (self.ctx.connection.clone(), self.stop_on_error);
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this, cx| {
                (this.busy, this.message) = (true, "Running the script…".into());
                this.errors.clear();
                cx.notify();
            });
            let (send, mut steps) = tokio::sync::mpsc::unbounded_channel();
            let task = rt().spawn(async move {
                let script = tokio::fs::read_to_string(&path).await.map_err(|e| DbError::Other(e.to_string()))?;
                restore(connection.driver.as_ref(), &script, stop, |done, total| {
                    let _ = send.send((done, total));
                })
                .await
            });
            while let Some((done, total)) = steps.recv().await {
                if this
                    .update(cx, |this, cx| {
                        this.message = format!("Statement {done} of {total}");
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let done = task.await;
            let _ = this.update(cx, |this, cx| {
                match done {
                    Ok(Ok(report)) => {
                        this.errors = report.errors.iter().map(|(at, e)| format!("Statement {at}: {e}")).collect();
                        let summary = format!("Ran {} statements, {} failed.", report.executed, report.errors.len());
                        this.report(summary, !report.errors.is_empty());
                        cx.emit(ToolEvent::SchemaChanged);
                    }
                    Ok(Err(e)) => this.report(e.to_string(), true),
                    Err(e) => this.report(e.to_string(), true),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Wizard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let columns: Vec<String> =
            self.table(cx).map(|t| t.columns.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
        let muted = cx.theme().muted_foreground;
        let file = self.file.as_ref().map_or("No file chosen".to_owned(), |f| f.0.display().to_string());
        let ready = !self.busy && !self.ctx.read_only && self.mapping.iter().any(Option::is_some);
        let mapping = self.found.names.iter().enumerate().map(|(i, name)| {
            let to = self.mapping.get(i).copied().flatten();
            let label = to.and_then(|t| columns.get(t)).map_or("(skip)".to_owned(), Clone::clone);
            let kind = self.found.types.get(i).map(|t| format!("{t:?}")).unwrap_or_default();
            let sample: Vec<String> = self
                .found
                .rows
                .iter()
                .take(3)
                .map(|r| r.get(i).cloned().flatten().unwrap_or_else(|| "NULL".into()).chars().take(30).collect())
                .collect();
            let count = columns.len();
            h_flex()
                .gap_2()
                .child(div().w(px(180.)).truncate().child(name.clone()))
                .child(div().w(px(90.)).text_xs().text_color(muted).child(kind))
                .child(div().w(px(200.)).child(button(("map", i), &label).on_click(cx.listener(
                    move |this, _, _, cx| {
                        // Each click moves to the next table column, then to skip.
                        if let Some(slot) = this.mapping.get_mut(i) {
                            *slot = match *slot {
                                None if count > 0 => Some(0),
                                Some(t) if t + 1 < count => Some(t + 1),
                                _ => None,
                            };
                        }
                        cx.notify();
                    },
                ))))
                .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(sample.join("  |  ")))
        });
        let import = v_flex()
            .gap_2()
            .child(tool::heading("Import a CSV, TSV or JSON file"))
            .child(
                h_flex()
                    .gap_2()
                    .child(button("choose", "Choose file…").on_click(cx.listener(|this, _, _, cx| this.choose(cx))))
                    .child(div().text_sm().child(file))
                    .child(div().w(px(220.)).child(Input::new(&self.target).small())),
            )
            .children(mapping)
            .child(
                h_flex()
                    .gap_2()
                    .child(button("skip", "Skip rejected rows").selected(self.skip_errors).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.skip_errors = !this.skip_errors;
                            cx.notify();
                        },
                    )))
                    .child(
                        button("import", "Import")
                            .primary()
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| this.run_import(cx))),
                    ),
            );
        let script = v_flex()
            .gap_2()
            .pt_4()
            .child(tool::heading("Dump and restore"))
            .child(
                h_flex()
                    .gap_2()
                    .child(button("data", "With rows").selected(self.with_data).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.with_data = !this.with_data;
                            cx.notify();
                        },
                    )))
                    .child(
                        button("dump", "Dump to .sql…")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.run_dump(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(button("stop", "Stop on first error").selected(self.stop_on_error).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.stop_on_error = !this.stop_on_error;
                            cx.notify();
                        },
                    )))
                    .child(
                        button("restore", "Run a .sql file…")
                            .disabled(self.busy || self.ctx.read_only)
                            .on_click(cx.listener(|this, _, _, cx| this.run_restore(cx))),
                    ),
            );
        v_flex()
            .size_full()
            .child(
                div().id("wizard").flex_1().min_h_0().overflow_y_scroll().p_4().child(
                    v_flex().gap_2().text_sm().child(import).child(script).children(
                        self.errors
                            .iter()
                            .take(100)
                            .map(|e| div().text_xs().text_color(cx.theme().danger).child(e.clone())),
                    ),
                ),
            )
            .child(tool::status(&self.message, self.failed, cx))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::match_names;

    #[test]
    fn file_columns_find_table_columns_by_name() {
        let file = ["ID".to_owned(), "extra".into(), " name".into()];
        assert_eq!(match_names(&file, &["name", "id"]), [Some(1), None, Some(0)]);
    }
}
