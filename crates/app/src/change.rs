//! The dialog for a change picked in the object tree: the statement is shown before it runs.

use dbms_core::Dialect;
use dbms_core::actions::{self, Action, Object};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::tool::{self, Ctx};

/// What a menu entry asks for.
#[derive(Clone, Debug)]
pub struct Change {
    pub connection: String,
    pub action: Action,
    pub object: Object,
    pub schema: Option<String>,
    /// Empty for `Create`.
    pub name: String,
}

pub enum ChangeEvent {
    Close,
    /// Put the statement into an editor tab instead of running it.
    Script(String),
    /// The statement ran.
    Done,
}

pub struct ChangeDialog {
    ctx: Ctx,
    change: Change,
    input: Entity<InputState>,
    production: bool,
    busy: bool,
    error: String,
}

impl EventEmitter<ChangeEvent> for ChangeDialog {}

impl ChangeDialog {
    pub fn new(ctx: Ctx, change: Change, production: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = tool::input(window, cx, "Name", &change.name);
        if matches!(change.action, Action::Create | Action::Rename) {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        Self { ctx, change, input, production, busy: false, error: String::new() }
    }

    pub fn connection(&self) -> &str {
        &self.change.connection
    }

    pub fn object(&self) -> Object {
        self.change.object
    }

    /// The statement, once there is a name where one is needed.
    fn statement(&self, cx: &App) -> Result<String, String> {
        let typed = self.input.read(cx).value().trim().to_owned();
        let change = &self.change;
        let (name, new) = match change.action {
            Action::Create => (typed.as_str(), ""),
            Action::Rename => (change.name.as_str(), typed.as_str()),
            _ => (change.name.as_str(), ""),
        };
        if name.is_empty() || (change.action == Action::Rename && (new.is_empty() || new == name)) {
            return Err("Type the name.".into());
        }
        let d: Dialect = self.ctx.dialect;
        actions::statement(d, change.action, change.object, change.schema.as_deref(), name, new)
            .map_err(|e| e.to_string())
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        let Ok(sql) = self.statement(cx) else { return };
        if let Err(e) = self.ctx.writable() {
            self.error = e.to_string();
            return;
        }
        let connection = self.ctx.connection.clone();
        self.busy = true;
        // Not inside a transaction: several engines refuse to create or drop a database in one.
        tool::run(cx, async move { connection.driver.execute(&sql).await }, |this, result, cx| {
            this.busy = false;
            match result {
                Ok(_) => cx.emit(ChangeEvent::Done),
                Err(e) => this.error = e.to_string(),
            }
        });
        cx.notify();
    }
}

impl Render for ChangeDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let change = &self.change;
        let word = change.object.word().to_ascii_lowercase();
        let (title, verb) = match change.action {
            Action::Create => (format!("New {word}"), "Create"),
            Action::Rename => (format!("Rename {word} {}", change.name), "Rename"),
            Action::Drop => (format!("Drop {word} {}?", change.name), "Drop"),
            Action::Truncate => (format!("Delete every row of {}?", change.name), "Truncate"),
        };
        let destructive = matches!(change.action, Action::Drop | Action::Truncate);
        let named = matches!(change.action, Action::Create | Action::Rename);
        let statement = self.statement(cx);
        let ready = statement.is_ok() && !self.busy;
        let shown = statement.clone().unwrap_or_else(|why| format!("-- {why}"));
        let script = statement.ok();
        v_flex()
            .gap_3()
            .p_4()
            .w(px(560.))
            .child(tool::heading(title))
            .when(destructive, |d| {
                let what = if self.production { "This is a production connection. " } else { "" };
                d.child(div().text_sm().text_color(cx.theme().danger).child(format!("{what}This cannot be undone.")))
            })
            .when(named, |d| d.child(Input::new(&self.input).small()))
            .child(
                div()
                    .p_2()
                    .rounded(px(6.))
                    .bg(cx.theme().muted)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(12.5))
                    .child(shown),
            )
            .when(!self.error.is_empty(), |d| {
                d.child(div().text_sm().text_color(cx.theme().danger).child(self.error.clone()))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("script")
                            .label("Open in editor")
                            .outline()
                            .small()
                            .disabled(script.is_none())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if let Some(sql) = &script {
                                    cx.emit(ChangeEvent::Script(format!("{sql};")));
                                }
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .outline()
                            .small()
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ChangeEvent::Close))),
                    )
                    .child(
                        Button::new("run")
                            .label(verb)
                            .small()
                            .map(|b| if destructive { b.danger() } else { b.primary() })
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
                    ),
            )
    }
}
