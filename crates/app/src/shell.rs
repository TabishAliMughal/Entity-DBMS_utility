//! The window: tab strip, navigation bar, sidebar, inspector, status bar and command palette.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use dbms_core::actions::{Action, Object};
use dbms_core::transfer::{InsertTarget, TextOptions, export};
use dbms_core::{
    Catalog, ConnectionProfile, Dialect, Engine, ObjectKind, ObjectRef, QueryOpts, Schema, Scope, Table, Target,
};
use dbms_drivers::store::{self, Store};
use dbms_drivers::{Connection, Secrets, schemas, update};
use dbms_drivers_extra::{connect, set_oracle_client_dir};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, TitleBar, h_flex, h_resizable, resizable_panel,
    tree, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::admin_tab::{AdminTab, Section};
use crate::badge::badge;
use crate::change::{Change, ChangeDialog, ChangeEvent};
use crate::charts::Charts;
use crate::connection::{COLORS, ConnectionForm, FormEvent, secrets_of};
use crate::data::{self, History, Recent, RecentTable, Run, SavedTab, Session, Settings, Snippets, remember};
use crate::data_tab::{DataTab, SaveData};
use crate::designer::Designer;
use crate::diagram_view::DiagramView;
use crate::export_wizard::ExportWizard;
use crate::finder::{Compare, Search, Side};
use crate::grid::CopyCell;
use crate::import_wizard::ImportWizard;
use crate::menus::{self, Menus};
use crate::object_editor::{Kind, ObjectEditor};
use crate::objects::{self, Node};
use crate::query::{
    FormatSql, LIMITS, OpenScript, QueryEvent, QueryTab, Ran, RunScript, RunStatement, SaveScript, Stop, Targets,
    ToggleComment, format_of, home, limit_name,
};
use crate::structure::Structure;
use crate::system::{self, System};
use crate::tool::{Ctx, ToolEvent};
use crate::tx::{self, Slot};
use crate::{icon, rt, theme, workbench};

actions!(
    shell,
    [
        Palette,
        NewQuery,
        CloseTab,
        NextTab,
        ToggleSplit,
        ToggleSidebar,
        ToggleInspector,
        ToggleHistory,
        OpenSettings,
        ClosePalette
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-p", Palette, Some("Shell")),
        KeyBinding::new("ctrl-k", Palette, Some("Shell")),
        KeyBinding::new("ctrl-t", NewQuery, Some("Shell")),
        KeyBinding::new("ctrl-w", CloseTab, Some("Shell")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Shell")),
        KeyBinding::new("ctrl-b", ToggleSidebar, Some("Shell")),
        KeyBinding::new("ctrl-\\", ToggleSplit, Some("Shell")),
        KeyBinding::new("ctrl-i", ToggleInspector, Some("Shell")),
        KeyBinding::new("ctrl-h", ToggleHistory, Some("Shell")),
        KeyBinding::new("ctrl-,", OpenSettings, Some("Shell")),
        KeyBinding::new("escape", ClosePalette, Some("Palette")),
        KeyBinding::new("f5", RunScript, Some("Query")),
        KeyBinding::new("escape", Stop, Some("Query")),
        KeyBinding::new("ctrl-enter", RunStatement, Some("Query")),
        KeyBinding::new("ctrl-shift-f", FormatSql, Some("Query")),
        KeyBinding::new("ctrl-/", ToggleComment, Some("Query")),
        KeyBinding::new("ctrl-o", OpenScript, Some("Query")),
        KeyBinding::new("ctrl-s", SaveScript, Some("Query")),
        KeyBinding::new("ctrl-s", SaveData, Some("Data")),
        KeyBinding::new("ctrl-c", CopyCell, Some("DataTable")),
    ]);
}

enum TabKind {
    Home,
    Query(Entity<QueryTab>),
    Connection(Entity<ConnectionForm>),
    Settings,
    About,
    /// A tool of one connection: data editor, designer, diagram and the like.
    Tool {
        view: AnyView,
        connection: String,
        icon: &'static str,
        /// Closing the tab would lose edits.
        dirty: bool,
    },
}

struct TabState {
    title: String,
    kind: TabKind,
    _events: Vec<Subscription>,
}

#[derive(Default)]
struct Live {
    /// The server's databases (with access) and the one in use; empty where there is no such level.
    databases: Vec<(String, bool)>,
    database: String,
    connection: Option<Arc<Connection>>,
    catalog: Arc<Catalog>,
    /// Schemas not read yet; they are read when opened in the tree.
    unloaded: Vec<String>,
    version: String,
    /// Size of a file database when it was opened.
    file_bytes: Option<u64>,
    busy: bool,
    error: Option<String>,
}

/// Where the tab at `index` is after the tab at `from` was moved to `to`.
fn moved(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < index && index <= to {
        index - 1
    } else if to <= index && index < from {
        index + 1
    } else {
        index
    }
}

/// The two shown tabs after the one at `closed` is gone: the active one and, if the split stays,
/// the other one. `active` is after the close as if there were no split.
fn after_close(active: usize, other: Option<usize>, closed: usize) -> (usize, Option<usize>) {
    let shift = |i: usize| if i > closed { i - 1 } else { i };
    match other {
        None => (if active >= closed { active - 1 } else { active }, None),
        // The focused pane goes; the one that stays takes the whole width.
        Some(other) if active == closed => (shift(other), None),
        Some(other) if other == closed => (shift(active), None),
        Some(other) => (shift(active), Some(shift(other))),
    }
}

/// A tab being dragged along the strip.
#[derive(Clone)]
struct DraggedTab {
    index: usize,
    title: SharedString,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded(px(6.))
            .bg(cx.theme().popover)
            .text_color(cx.theme().foreground)
            .text_sm()
            .child(self.title.clone())
    }
}

/// The object the inspector describes.
struct Inspected {
    connection: String,
    object: ObjectRef,
    ddl: Option<String>,
}

#[derive(Clone)]
enum Act {
    /// Open (`true`) or save a script file.
    ScriptFile(bool),
    About,
    Tool(Tool, String, String, String),
    LoadSchema(String, String),
    NewQuery(Option<String>),
    NewConnection,
    Settings,
    ToggleTheme,
    Connect(String),
    Disconnect(String),
    Refresh(String),
    Edit(String),
    SelectTop(String, ObjectRef),
    Ddl(String, ObjectRef),
    Script(String, String),
    Inspect(String, ObjectRef),
    SaveSnippet,
    Snippet(String),
    DeleteSnippet(String),
    ImportWorkbench,
    Export(String, ObjectRef),
    CheckUpdate,
    Split,
    Logs,
    Change(Change),
    Copy(String),
    ScriptDrop(String, ObjectRef),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Data,
    Design,
    NewTable,
    Diagram,
    Object(Kind),
    Structure,
    Charts,
    Admin,
    Status,
    Users,
    Import,
    Export,
    Search,
    Compare,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Active,
    Connecting,
    Failed,
    Inactive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Closing {
    One,
    Others,
    Right,
    All,
}

const HISTORY_PAGE: usize = 100;

/// Every entry the object and row menus can show, for the Settings page.
const MENU_ENTRIES: [&str; 38] = [
    "New query",
    "Refresh",
    "Disconnect",
    "Connect",
    "Edit connection",
    "Select top 1000",
    "Edit data",
    "Design table",
    "Show in diagram",
    "Edit definition",
    "Import data…",
    "Export data…",
    "Script as CREATE",
    "Script as DROP",
    "Copy name",
    "New table",
    "ER diagram",
    "Structure",
    "Statistics",
    "Search data",
    "Server status",
    "Users and privileges",
    "New schema…",
    "New database…",
    "Rename…",
    "Truncate…",
    "Drop…",
    "Copy cell",
    "Copy row",
    "Copy row as JSON",
    "Copy row as INSERT",
    "Copy all rows",
    "Reload row",
    "Reload table",
    "Edit cell",
    "Set NULL",
    "Duplicate row",
    "Revert row",
];

/// What waits for open transactions to be ended.
#[derive(Clone, Copy)]
enum Then {
    Quit,
    Disconnect,
}

/// The open command palette and its commands.
type OpenPalette = (Entity<CommandState>, Vec<(String, Act)>);

pub struct Shell {
    settings: Settings,
    store: Store,
    live: HashMap<String, Live>,
    /// The open transaction of each connection id.
    transactions: HashMap<String, Slot>,
    /// Closing the window was confirmed.
    closing: bool,
    tabs: Vec<TabState>,
    active: usize,
    /// The tab shown beside the active one.
    other: Option<usize>,
    /// Whether the active tab is the right one of the two.
    on_right: bool,
    /// The tab a right click was last on.
    menu_tab: usize,
    /// The message last written to the log.
    logged: String,
    tree: Entity<tree::TreeState>,
    /// Table rows that have been expanded; only their columns are built.
    opened: HashSet<String>,
    items: Vec<tree::TreeItem>,
    /// Rows to close at the next rebuild of the tree.
    collapsed: Vec<String>,
    nodes: Rc<HashMap<String, Node>>,
    details: Rc<HashMap<String, String>>,
    filter: Entity<InputState>,
    inspected: Option<Inspected>,
    /// Objects opened so far, for back and forward.
    trail: Vec<(String, ObjectRef)>,
    trail_at: usize,
    palette: Option<OpenPalette>,
    change: Option<(Entity<ChangeDialog>, Subscription)>,
    history: History,
    history_filter: Entity<InputState>,
    /// Entries the panel draws; more on demand, so that a long history stays quick.
    history_shown: usize,
    /// The day of the last purge.
    purged: u64,
    snippets: Snippets,
    recent: Recent,
    /// Whether the window has the Mica material now.
    /// The backdrop and frame the window was last given: see-through and dark.
    frame: Option<(bool, bool)>,
    system: System,
    tab_scroll: ScrollHandle,
    /// The tab last scrolled into view.
    revealed: usize,
    accent: Entity<InputState>,
    oracle_client: Entity<InputState>,
    saved: Session,
    queries: usize,
    message: String,
    focus: FocusHandle,
    _events: Vec<Subscription>,
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings: Settings = data::load("settings.toml");
        let system = System::read();
        apply_theme(&settings, &system, cx);
        let (store, message) = match Store::load(&data::connections_file()) {
            Ok(store) => (store, String::new()),
            Err(e) => (Store::default(), e.to_string()),
        };
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects"));
        let accent = cx.new(|cx| {
            let value = settings.accent.clone().unwrap_or_default();
            InputState::new(window, cx).placeholder("#rrggbb").default_value(value)
        });
        set_oracle_client_dir(Some(settings.oracle_client.clone().into()));
        let oracle_client = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Folder with oci.dll").default_value(settings.oracle_client.clone())
        });
        let events = vec![
            // Back from Windows Settings, or Windows changed colour mode.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.follow_system(false, cx);
                }
            }),
            cx.observe_window_appearance(window, |this, _, cx| this.follow_system(true, cx)),
            cx.subscribe_in(&oracle_client, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let folder = input.read(cx).value().trim().trim_matches('"').to_owned();
                    set_oracle_client_dir(Some(folder.clone().into()));
                    this.change_settings(cx, |s| s.oracle_client = folder);
                }
            }),
            cx.subscribe_in(&filter, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild_tree(cx);
                }
            }),
            cx.subscribe_in(&accent, window, |this, accent, event: &InputEvent, _, cx| {
                let text = accent.read(cx).value();
                if matches!(event, InputEvent::Change) && theme::parse_accent(&text).is_some() {
                    this.change_settings(cx, |s| s.accent = Some(text.to_string()));
                }
            }),
        ];
        let history_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        let filtering = cx.subscribe(&history_filter, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.history_shown = HISTORY_PAGE;
                cx.notify();
            }
        });
        let mut shell = Self {
            history: data::load("history.toml"),
            history_filter,
            history_shown: HISTORY_PAGE,
            purged: 0,
            snippets: data::load("snippets.toml"),
            recent: data::load("recent.toml"),
            frame: None,
            system,
            tab_scroll: ScrollHandle::new(),
            revealed: 0,
            accent,
            oracle_client,
            saved: data::load("session.toml"),
            settings,
            store,
            live: HashMap::new(),
            transactions: HashMap::new(),
            closing: false,
            tabs: vec![TabState { title: "Home".into(), kind: TabKind::Home, _events: Vec::new() }],
            active: 0,
            other: None,
            on_right: false,
            menu_tab: 0,
            logged: String::new(),
            tree: cx.new(|cx| tree::TreeState::new(cx)),
            opened: HashSet::new(),
            items: Vec::new(),
            collapsed: Vec::new(),
            nodes: Rc::default(),
            details: Rc::default(),
            filter,
            inspected: None,
            trail: Vec::new(),
            trail_at: 0,
            palette: None,
            change: None,
            queries: 0,
            message,
            focus: cx.focus_handle(),
            _events: events,
        };
        let expanded = cx.subscribe(&shell.tree, |this, _, event: &tree::TreeEvent, cx| {
            if let tree::TreeEvent::Expanded(id) = event
                && this.settings.auto_collapse
                && matches!(this.nodes.get(id.as_str()), Some(Node::Connection(_) | Node::Database { .. }))
            {
                this.collapse_others(Some(id.as_str()), cx);
            }
            if let tree::TreeEvent::Expanded(id) = event
                && let Some(Node::Database { connection, access: true }) = this.nodes.get(id.as_str())
                && !this.live.contains_key(connection)
            {
                let connection = connection.clone();
                this.connect(connection, cx);
            }
            if let tree::TreeEvent::Expanded(id) = event
                && let Some(Node::Schema { connection, name, loaded: false }) = this.nodes.get(id.as_str())
            {
                let (connection, name) = (connection.clone(), name.clone());
                this.load_schema(connection, name, cx);
            }
            if let tree::TreeEvent::Expanded(id) = event
                && matches!(this.nodes.get(id.as_str()), Some(Node::Object { object, .. }) if object.kind == ObjectKind::Table)
                && this.opened.insert(id.to_string())
            {
                this.rebuild_tree(cx);
            }
        });
        shell._events.push(expanded);
        shell._events.push(filtering);
        shell.purge_history(cx);
        shell.restore(window, cx);
        shell.rebuild_tree(cx);
        let this = cx.entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| {
                this.save_session(cx);
                this.closing || this.ask_transactions(None, Then::Quit, window, cx)
            })
        });
        // Editor text is kept even if the app is killed.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if this
                    .update(cx, |this, cx| {
                        this.save_session(cx);
                        if this.purged != data::now() / 86_400 {
                            this.purge_history(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        shell.focus.focus(window, cx);
        window.set_window_title(crate::NAME);
        shell
    }

    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = std::mem::take(&mut self.saved);
        let mut wanted = Vec::new();
        for tab in &session.tabs {
            let connection = tab.connection.clone().filter(|id| self.profile(id).is_some());
            wanted.extend(connection.clone());
            self.add_query(tab.title.clone(), connection, tab.sql.clone(), window, cx);
        }
        self.active = session.active.min(self.tabs.len() - 1);
        self.saved = session;
        wanted.sort();
        wanted.dedup();
        for id in wanted {
            self.connect(id, cx);
        }
    }

    fn save_session(&mut self, cx: &App) {
        let tabs: Vec<SavedTab> = self
            .tabs
            .iter()
            .filter_map(|tab| match &tab.kind {
                TabKind::Query(query) => {
                    let query = query.read(cx);
                    Some(SavedTab {
                        title: tab.title.clone(),
                        connection: query.connection_id.clone(),
                        sql: query.text(cx),
                    })
                }
                _ => None,
            })
            .collect();
        // The index among the restored tabs: Home comes first.
        let before = self.tabs.iter().take(self.active + 1).filter(|t| matches!(t.kind, TabKind::Query(_))).count();
        let active = if matches!(self.tabs[self.active].kind, TabKind::Query(_)) { before } else { 0 };
        let session = Session { active, tabs };
        if session != self.saved {
            data::save("session.toml", &session);
            self.saved = session;
        }
    }

    fn purge_history(&mut self, cx: &mut Context<Self>) {
        let now = data::now();
        self.purged = now / 86_400;
        if self.history.purge(self.settings.history_days, now) {
            data::save("history.toml", &self.history);
            cx.notify();
        }
    }

    fn record(&mut self, query: Entity<QueryTab>, statements: &[Ran], cx: &mut Context<Self>) {
        let tab = query.read(cx);
        let connection = tab.connection_id.clone().unwrap_or_default();
        let database = tab.database();
        let name = self.profile(&connection).map(|p| p.name.clone()).unwrap_or_default();
        let at = data::now();
        for ran in statements {
            self.history.add(Run {
                sql: ran.sql.clone(),
                at,
                connection: connection.clone(),
                name: name.clone(),
                database: database.clone(),
                ok: ran.ok,
                ms: ran.ms,
                rows: ran.rows,
            });
        }
        data::save("history.toml", &self.history);
        cx.notify();
    }

    /// Asks, then removes the entry, or with `None` every entry.
    fn delete_history(&mut self, entry: Option<Run>, window: &mut Window, cx: &mut Context<Self>) {
        let (question, detail) = match &entry {
            Some(run) => ("Delete this history entry?", run.sql.chars().take(200).collect::<String>()),
            None => ("Clear the whole query history?", format!("{} entries are removed.", self.history.entries.len())),
        };
        let answer = window.prompt(PromptLevel::Warning, question, Some(&detail), &["Delete", "Cancel"], cx);
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                match &entry {
                    Some(run) => {
                        if let Some(at) = this.history.entries.iter().position(|e| e == run) {
                            this.history.entries.remove(at);
                        }
                    }
                    None => this.history.entries.clear(),
                }
                data::save("history.toml", &this.history);
                cx.notify();
            });
        })
        .detach();
    }

    /// The right-hand list of what ran. A click puts the statement in a new editor tab; nothing runs.
    fn history_panel(&self, cx: &mut Context<Self>) -> Div {
        let body = v_flex().size_full().border_l_1().border_color(cx.theme().border);
        if !self.settings.history_panel {
            return body;
        }
        let muted = cx.theme().muted_foreground;
        let (hover, border, danger) = (cx.theme().list_hover, cx.theme().border, cx.theme().danger);
        let mono = cx.theme().mono_font_family.clone();
        let offset = system::utc_offset();
        let wanted = self.history_filter.read(cx).value().trim().to_lowercase();
        let mut found = self.history.entries.iter().filter(|r| {
            wanted.is_empty() || [&r.sql, &r.name, &r.database].iter().any(|text| text.to_lowercase().contains(&wanted))
        });
        let shown: Vec<&Run> = found.by_ref().take(self.history_shown).collect();
        let more = found.next().is_some();
        let empty = shown.is_empty();
        let rows = shown.into_iter().enumerate().map(|(i, run)| {
            let mut place = run.name.clone();
            if !run.database.is_empty() {
                place = format!("{place} / {}", run.database);
            }
            let mut outcome = if run.ok { "OK".to_owned() } else { "Failed".to_owned() };
            // Entries of older versions have only their text.
            if !run.name.is_empty() {
                outcome.push_str(&format!("  ·  {} ms", run.ms));
            }
            if let Some(rows) = run.rows {
                outcome.push_str(&format!("  ·  {rows} rows"));
            }
            let line: String = run.sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
            let open = run.clone();
            let delete = run.clone();
            v_flex()
                .id(("history", i))
                .px_2()
                .py_1()
                .gap_1()
                .border_b_1()
                .border_color(border)
                .cursor_pointer()
                .hover(move |d| d.bg(hover))
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(div().flex_1().min_w_0().truncate().child(data::stamp(run.at, offset)))
                        .child(
                            Button::new(("delete-history", i))
                                .icon(icon("x"))
                                .ghost()
                                .xsmall()
                                .tooltip("Delete this entry")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.delete_history(Some(delete.clone()), window, cx);
                                })),
                        ),
                )
                .child(div().font_family(mono.clone()).text_xs().line_clamp(3).child(line))
                .children((!place.is_empty()).then(|| div().text_xs().text_color(muted).truncate().child(place)))
                .child(div().text_xs().text_color(if run.ok { muted } else { danger }).child(outcome))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let connection = Some(open.connection.clone()).filter(|id| this.profile(id).is_some());
                    this.new_query(connection, open.sql.clone(), window, cx);
                }))
        });
        let list = v_flex()
            .children(rows)
            .children(empty.then(|| {
                let text = if wanted.is_empty() { "Nothing has run yet." } else { "No entry matches." };
                div().p_3().text_sm().text_color(muted).child(text)
            }))
            .children(more.then(|| {
                Button::new("more-history").label("Show more").outline().small().m_2().on_click(cx.listener(
                    |this, _, _, cx| {
                        this.history_shown += HISTORY_PAGE;
                        cx.notify();
                    },
                ))
            }));
        body.child(
            h_flex()
                .flex_none()
                .gap_2()
                .px_2()
                .py_1()
                .items_center()
                .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child("History"))
                .child(
                    Button::new("clear-history")
                        .label("Clear")
                        .outline()
                        .xsmall()
                        .disabled(self.history.entries.is_empty())
                        .on_click(cx.listener(|this, _, window, cx| this.delete_history(None, window, cx))),
                ),
        )
        .child(div().flex_none().px_2().pb_1().child(Input::new(&self.history_filter).small().cleanable(true)))
        .children(
            (!self.settings.history)
                .then(|| div().flex_none().px_2().text_xs().text_color(muted).child("Recording is off in Settings.")),
        )
        .child(div().flex_1().min_h_0().child(div().size_full().child(list).overflow_y_scrollbar()))
    }

    fn profile(&self, id: &str) -> Option<&ConnectionProfile> {
        let (id, _) = objects::split(id);
        self.store.connections.iter().find(|p| p.id == id)
    }

    fn state(&self, id: &str) -> State {
        match self.live.get(id) {
            Some(l) if l.busy => State::Connecting,
            Some(l) if l.connection.is_some() => State::Active,
            Some(l) if l.error.is_some() => State::Failed,
            _ => State::Inactive,
        }
    }

    /// The connection of the active query tab, or of the inspected object.
    fn current_connection(&self, cx: &App) -> Option<String> {
        match &self.tabs[self.active].kind {
            TabKind::Query(query) => query.read(cx).connection_id.clone(),
            TabKind::Tool { connection, .. } => Some(connection.clone()),
            _ => self.inspected.as_ref().map(|i| i.connection.clone()),
        }
    }

    // Tabs

    fn add_query(
        &mut self,
        title: String,
        connection: Option<String>,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.queries += 1;
        let title = if title.is_empty() { format!("Query {}", self.queries) } else { title };
        let query = cx.new(|cx| QueryTab::new(connection, sql, window, cx));
        let events = vec![
            cx.observe(&query, |_, _, cx| cx.notify()),
            cx.subscribe_in(&query, window, |this, query, event: &QueryEvent, window, cx| match event {
                QueryEvent::Target => {
                    let query = query.clone();
                    if let Some(id) = query.read(cx).connection_id.clone() {
                        this.connect(id, cx);
                    }
                    this.bind(&query, cx);
                    this.save_session(cx);
                }
                QueryEvent::Sql(sql) => {
                    let id = query.read(cx).connection_id.clone();
                    this.new_query(id, sql.clone(), window, cx);
                }
                QueryEvent::Limit(limit) => {
                    let limit = *limit;
                    this.change_settings(cx, |s| s.row_limit = limit);
                }
                QueryEvent::Named(name) => {
                    let tab = this.tabs.iter_mut().find(|t| matches!(&t.kind, TabKind::Query(q) if q == query));
                    if let Some(tab) = tab {
                        tab.title = name.clone();
                        cx.notify();
                    }
                }
                QueryEvent::Ran(statements) => {
                    if this.settings.history {
                        this.record(query.clone(), statements, cx);
                    }
                    this.save_session(cx);
                }
                QueryEvent::SchemaChanged(id) => this.load_catalog(id.clone(), cx),
            }),
        ];
        self.bind(&query, cx);
        self.tabs.push(TabState { title, kind: TabKind::Query(query), _events: events });
        self.active = self.tabs.len() - 1;
    }

    /// Switches tabs; a query tab takes the keyboard so that Ctrl+Enter works at once.
    fn show_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(index);
        if let Some(TabKind::Query(query)) = self.tabs.get(index).map(|t| &t.kind) {
            let editor = query.read(cx).editor.clone();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        } else {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    /// Puts a tab in the focused pane, or moves the focus to the pane that shows it.
    fn activate(&mut self, index: usize) {
        if self.other == Some(index) {
            self.other = Some(self.active);
            self.on_right = !self.on_right;
        }
        self.active = index;
    }

    /// Shows the tab next to the active one beside it, or closes the second pane.
    fn toggle_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.other.take().is_none() {
            if self.tabs.len() == 1 {
                self.new_query(None, String::new(), window, cx);
            }
            let next = self.active + 1;
            self.other = Some(if next < self.tabs.len() { next } else { self.active - 1 });
            self.on_right = false;
        }
        self.show_tab(self.active, window, cx);
    }

    fn move_tab(&mut self, from: usize, to: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Home stays first.
        if from == 0 || to == 0 || from == to || from.max(to) >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.other = self.other.map(|i| moved(i, from, to));
        self.show_tab(moved(self.active, from, to), window, cx);
        self.save_session(cx);
    }

    fn new_query(&mut self, connection: Option<String>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let connection = connection.or_else(|| self.current_connection(cx));
        self.add_query(String::new(), connection, sql, window, cx);
        if let TabKind::Query(query) = &self.tabs[self.active].kind {
            let editor = query.read(cx).editor.clone();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        }
        cx.notify();
    }

    /// Gives a query tab the live connection of its id.
    fn bind(&self, query: &Entity<QueryTab>, cx: &mut Context<Self>) {
        let id = query.read(cx).connection_id.clone();
        let bound = id.and_then(|id| {
            let profile = self.profile(&id)?;
            let connection = self.live.get(&id)?.connection.clone()?;
            Some((connection, profile.engine.dialect(), profile.read_only))
        });
        let production = query.read(cx).connection_id.as_ref().and_then(|id| self.profile(id));
        let production = production.is_some_and(|p| p.production);
        let limit = self.settings.row_limit;
        let slot = query.read(cx).connection_id.as_ref().and_then(|id| self.transactions.get(id)).cloned();
        let slot = slot.unwrap_or_default();
        let catalog = query
            .read(cx)
            .connection_id
            .as_ref()
            .and_then(|id| Some(self.live.get(id)?.catalog.clone()))
            .unwrap_or_default();
        let targets = self.targets(query.read(cx).connection_id.as_deref());
        query.update(cx, |query, cx| {
            query.connect(bound, production, limit, slot, cx);
            query.set_targets(targets, cx);
            query.complete_with(catalog, cx);
            cx.notify();
        });
    }

    fn bind_all(&self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let TabKind::Query(query) = &tab.kind {
                self.bind(query, cx);
            }
        }
    }

    fn open_form(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let existing = id.as_ref().and_then(|id| {
            self.tabs.iter().position(|t| matches!(&t.kind, TabKind::Connection(f) if f.read(cx).id == *id))
        });
        if let Some(index) = existing {
            self.activate(index);
            cx.notify();
            return;
        }
        let profile = id.and_then(|id| self.profile(&id).cloned());
        let title = profile.as_ref().map_or_else(|| "New connection".into(), |p| p.name.clone());
        let secrets = profile.as_ref().map(|p| secrets_of(&p.id)).unwrap_or_default();
        let form = cx.new(|cx| ConnectionForm::new(profile, secrets, window, cx));
        let events = vec![
            cx.observe(&form, |_, _, cx| cx.notify()),
            cx.subscribe_in(&form, window, |this, form, event: &FormEvent, window, cx| match event {
                FormEvent::Save { profile, secrets, connect } => {
                    this.save_profile(profile, secrets, cx);
                    if let Some(tab) =
                        this.tabs.iter_mut().find(|t| matches!(&t.kind, TabKind::Connection(f) if f == form))
                    {
                        tab.title = profile.name.clone();
                    }
                    if *connect {
                        let id = profile.id.clone();
                        this.disconnect(&id, cx);
                        this.connect(id.clone(), cx);
                        this.new_query(Some(id), String::new(), window, cx);
                    }
                }
                FormEvent::Delete(id) => this.delete_profile(id, window, cx),
                FormEvent::Duplicate(profile, secrets) => {
                    this.save_profile(profile, secrets, cx);
                    this.open_form(Some(profile.id.clone()), window, cx);
                }
            }),
        ];
        self.tabs.push(TabState { title, kind: TabKind::Connection(form), _events: events });
        self.active = self.tabs.len() - 1;
        cx.notify();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|t| matches!(t.kind, TabKind::Settings)) {
            Some(index) => self.activate(index),
            None => {
                self.tabs.push(TabState { title: "Settings".into(), kind: TabKind::Settings, _events: Vec::new() });
                self.active = self.tabs.len() - 1;
            }
        }
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Home stays.
        if index == 0 || index >= self.tabs.len() {
            return;
        }
        if let TabKind::Query(query) = &self.tabs[index].kind {
            query.update(cx, |query, _| query.close());
        }
        self.tabs.remove(index);
        (self.active, self.other) = after_close(self.active, self.other, index);
        self.focus.focus(window, cx);
        self.save_session(cx);
        cx.notify();
    }

    // Connections

    fn write_store(&mut self) {
        if let Err(e) = self.store.save(&data::connections_file()) {
            self.message = e.to_string();
        }
    }

    fn save_profile(&mut self, profile: &ConnectionProfile, secrets: &Secrets, cx: &mut Context<Self>) {
        match self.store.connections.iter_mut().find(|p| p.id == profile.id) {
            Some(existing) => *existing = profile.clone(),
            None => self.store.connections.push(profile.clone()),
        }
        if let Target::File { path } = &profile.target {
            self.store.add_recent_file(path);
        }
        self.write_store();
        if !matches!(profile.target, Target::File { .. })
            && let Err(e) = store::save_secrets(&profile.id, secrets)
        {
            self.message = e.to_string();
        }
        self.rebuild_tree(cx);
    }

    fn delete_profile(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete this connection?",
            Some("The saved profile and its passwords are removed. The database is not touched."),
            &["Delete", "Cancel"],
            cx,
        );
        let id = id.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.disconnect(&id, cx);
                if this.profile(&id).is_some_and(|p| !matches!(p.target, Target::File { .. }))
                    && let Err(e) = store::save_secrets(&id, &Secrets::default())
                {
                    this.message = e.to_string();
                }
                this.message.clear();
                this.store.connections.retain(|p| p.id != id);
                this.write_store();
                let form =
                    this.tabs.iter().position(|t| matches!(&t.kind, TabKind::Connection(f) if f.read(cx).id == id));
                if let Some(index) = form {
                    this.close_tab(index, window, cx);
                }
                this.rebuild_tree(cx);
            });
        })
        .detach();
    }

    fn connect(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(mut profile) = self.profile(&id).cloned() else { return };
        // Another database of the server: its own session, listed under the saved connection.
        if let (base, Some(database)) = objects::split(&id) {
            if let Target::Host(host) = &mut profile.target {
                host.database = Some(database.to_owned());
            }
            self.connect(base.to_owned(), cx);
        }
        // A query tab without a connection takes the one clicked in the sidebar.
        if let TabKind::Query(query) = &self.tabs[self.active].kind
            && query.read(cx).connection_id.is_none()
        {
            let query = query.clone();
            query.update(cx, |query, _| query.connection_id = Some(id.clone()));
            self.bind(&query, cx);
        }
        let live = self.live.entry(id.clone()).or_default();
        if live.busy || live.connection.is_some() {
            return;
        }
        live.busy = true;
        live.error = None;
        let shown = profile.name.clone();
        let work = async move {
            let secrets = match profile.target {
                Target::File { .. } => Secrets::default(),
                _ => secrets_of(&profile.id),
            };
            let connection = connect(&profile, &secrets, &data::known_hosts_file()).await?;
            let info = connection.driver.ping().await?;
            // Where there are several schemas only the current one is read now.
            let (names, current) = schemas::schemas(connection.driver.as_ref()).await?;
            let lazy = names.len() > 1;
            let (catalog, unloaded) = if lazy {
                let catalog = match &current {
                    Some(schema) => {
                        let scope = Scope { database: None, schema: Some(schema.clone()) };
                        connection.driver.catalog(&scope).await?
                    }
                    None => Catalog::default(),
                };
                let unloaded = names.into_iter().filter(|n| Some(n) != current.as_ref()).collect();
                (catalog, unloaded)
            } else {
                (connection.driver.catalog(&Scope::default()).await?, Vec::new())
            };
            // A server that refuses the list still has its current database to show.
            let databases = schemas::databases(connection.driver.as_ref()).await.unwrap_or_default();
            let file_bytes = match &profile.target {
                Target::File { path } => tokio::fs::metadata(path).await.ok().map(|m| m.len()),
                _ => None,
            };
            let mysql = profile.engine.dialect() == Dialect::MySql;
            let databases = match current.filter(|_| mysql) {
                Some(current) => (databases.0, current),
                None => databases,
            };
            Ok::<_, dbms_core::DbError>((connection, info, catalog, unloaded, databases, file_bytes))
        };
        // A server that stops answering part way must not leave the connection "connecting" for ever.
        let task = rt().spawn(async move {
            let started = std::time::Instant::now();
            let done = tokio::time::timeout(OPEN_TIMEOUT, work).await.unwrap_or_else(|_| {
                Err(dbms_core::DbError::Timeout(format!("not loaded within {} s", OPEN_TIMEOUT.as_secs())))
            });
            if started.elapsed() > Duration::from_secs(5) {
                data::log(&format!("opening {shown} took {} s", started.elapsed().as_secs()));
            }
            done
        });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                // Disconnected or deleted while connecting.
                let Some(live) = this.live.get_mut(&id).filter(|l| l.busy) else { return };
                live.busy = false;
                match done {
                    Ok(Ok((connection, info, catalog, unloaded, (databases, database), file_bytes))) => {
                        live.file_bytes = file_bytes;
                        live.databases = databases;
                        live.database = database;
                        live.unloaded = unloaded;
                        live.connection = Some(Arc::new(connection));
                        this.transactions.insert(id.clone(), Slot::default());
                        live.version = info.version;
                        live.catalog = Arc::new(catalog);
                        remember(&mut this.recent.connections, objects::split(&id).0.to_owned());
                        data::save("recent.toml", &this.recent);
                    }
                    Ok(Err(e)) => live.error = Some(e.to_string()),
                    Err(e) => live.error = Some(e.to_string()),
                }
                if let Some(error) = &live.error {
                    let error = error.clone();
                    this.message = format!("{}: {error}", this.profile(&id).map_or("", |p| &p.name));
                } else {
                    this.message.clear();
                }
                this.bind_all(cx);
                this.rebuild_tree(cx);
            })
        })
        .detach();
        self.rebuild_tree(cx);
    }

    /// Connection ids at or under `id` with an open transaction; every one for `None`.
    fn open_transactions(&self, id: Option<&str>) -> Vec<Slot> {
        let under = |k: &str| id.is_none_or(|id| k == id || k.starts_with(&format!("{id}{}", objects::DATABASE)));
        self.transactions.iter().filter(|(k, v)| under(k) && tx::current(v).is_some()).map(|(_, v)| v.clone()).collect()
    }

    /// True when nothing is open. Otherwise asks what to do with it, and does `then` afterwards.
    fn ask_transactions(
        &mut self,
        id: Option<String>,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let open = self.open_transactions(id.as_deref());
        if open.is_empty() {
            return true;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "A transaction is still open",
            Some("Commit keeps its changes; Rollback discards them."),
            &["Commit", "Rollback", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let Ok(choice @ (0 | 1)) = answer.await else { return };
            let task = rt().spawn(async move {
                for slot in open {
                    tx::end(slot, choice == 0).await?;
                }
                Ok::<_, dbms_core::DbError>(())
            });
            let done = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match done {
                    Ok(Ok(())) => match then {
                        Then::Quit => {
                            this.closing = true;
                            window.remove_window();
                        }
                        Then::Disconnect => {
                            if let Some(id) = &id {
                                this.disconnect(id, cx);
                            }
                        }
                    },
                    Ok(Err(e)) => this.message = format!("The transaction did not end: {e}"),
                    Err(e) => this.message = e.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
        false
    }

    fn disconnect(&mut self, id: &str, cx: &mut Context<Self>) {
        // Disconnecting a connection also closes the other databases opened through it.
        let under = format!("{id}{}", objects::DATABASE);
        self.live.retain(|k, _| k != id && !k.starts_with(&under));
        // Dropping the session rolls back whatever was still open in it.
        self.transactions.retain(|k, _| k != id && !k.starts_with(&under));
        if self.inspected.as_ref().is_some_and(|i| i.connection == id) {
            self.inspected = None;
        }
        self.bind_all(cx);
        self.rebuild_tree(cx);
    }

    /// Reads again what has been read: everything, or the schemas opened so far.
    fn load_catalog(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(live) = self.live.get(&id) else { return };
        let Some(connection) = live.connection.clone() else { return };
        let lazy = !live.unloaded.is_empty();
        let loaded: Vec<String> = live.catalog.schemas.iter().map(|s| s.name.clone()).collect();
        let task = rt().spawn(async move {
            let driver = connection.driver.as_ref();
            let (names, _) = schemas::schemas(driver).await?;
            if !lazy && names.len() <= loaded.len().max(1) {
                return Ok((driver.catalog(&Scope::default()).await?, Vec::new()));
            }
            let mut catalog = Catalog::default();
            for schema in names.iter().filter(|n| loaded.contains(n)) {
                let scope = Scope { database: None, schema: Some(schema.clone()) };
                merge(&mut catalog, driver.catalog(&scope).await?);
            }
            let unloaded = names.into_iter().filter(|n| !loaded.contains(n)).collect();
            Ok::<_, dbms_core::DbError>((catalog, unloaded))
        });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                match (done, this.live.get_mut(&id)) {
                    (Ok(Ok((catalog, unloaded))), Some(live)) => {
                        live.catalog = Arc::new(catalog);
                        live.unloaded = unloaded;
                    }
                    (Ok(Err(e)), _) => this.message = e.to_string(),
                    _ => {}
                }
                this.bind_all(cx);
                this.rebuild_tree(cx);
            })
        })
        .detach();
    }

    fn load_schema(&mut self, id: String, schema: String, cx: &mut Context<Self>) {
        let Some(connection) = self.live.get(&id).and_then(|l| l.connection.clone()) else { return };
        let scope = Scope { database: None, schema: Some(schema.clone()) };
        let task = rt().spawn(async move { connection.driver.catalog(&scope).await });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                match (done, this.live.get_mut(&id)) {
                    (Ok(Ok(found)), Some(live)) if live.unloaded.contains(&schema) => {
                        live.unloaded.retain(|n| *n != schema);
                        let mut catalog = live.catalog.as_ref().clone();
                        // A schema without objects still gets its heading.
                        if found.schemas.is_empty() {
                            catalog.schemas.push(Schema { name: schema.clone(), ..Default::default() });
                        }
                        merge(&mut catalog, found);
                        live.catalog = Arc::new(catalog);
                    }
                    (Ok(Err(e)), _) => this.message = e.to_string(),
                    _ => {}
                }
                this.bind_all(cx);
                this.rebuild_tree(cx);
            })
        })
        .detach();
    }

    // Tools

    fn tool_ctx(&self, id: &str) -> Option<Ctx> {
        let profile = self.profile(id)?;
        let live = self.live.get(id)?;
        Some(Ctx {
            id: id.to_owned(),
            connection: live.connection.clone()?,
            engine: profile.engine,
            dialect: profile.engine.dialect(),
            read_only: profile.read_only,
            local: matches!(&profile.target, Target::Host(h)
                if h.ssh.is_none() && ["localhost", "127.0.0.1", "::1", "."].contains(&h.host.as_str())),
            catalog: live.catalog.clone(),
            tx: self.transactions.get(id).cloned().unwrap_or_default(),
        })
    }

    /// The tools that work on a schema of the connection.
    fn schema_tools(&self, id: &str) -> Option<Vec<(&'static str, Tool)>> {
        let ctx = self.tool_ctx(id)?;
        let admin = if ctx.driver().capabilities().has_users { "Administration" } else { "Settings and maintenance" };
        let mut found = vec![
            ("New table", Tool::NewTable),
            ("ER diagram", Tool::Diagram),
            ("Structure", Tool::Structure),
            ("Statistics", Tool::Charts),
            (admin, Tool::Admin),
            ("Server status", Tool::Status),
            ("Users and privileges", Tool::Users),
            ("Import data…", Tool::Import),
            ("Export data…", Tool::Export),
            ("Search data", Tool::Search),
            ("Compare schema", Tool::Compare),
        ];
        found.extend(Kind::available(ctx.engine).into_iter().map(|kind| {
            let label = match kind {
                Kind::Database => "Databases and schemas",
                Kind::View => "New view",
                Kind::Routine => "New routine",
                Kind::Trigger => "New trigger",
                Kind::Sequence => "New sequence",
                Kind::Event => "New event",
            };
            (label, Tool::Object(kind))
        }));
        Some(found)
    }

    fn side(&self, id: &str, schema: &str) -> Option<Side> {
        let label = match schema {
            "" => self.profile(id)?.name.clone(),
            schema => format!("{} / {schema}", self.profile(id)?.name),
        };
        Some(Side { label, ctx: self.tool_ctx(id)?, schema: schema.to_owned() })
    }

    /// Every loaded schema of every open connection.
    fn sides(&self) -> Vec<Side> {
        self.store
            .connections
            .iter()
            .filter_map(|p| Some((p, self.live.get(&p.id)?)))
            .flat_map(|(p, live)| live.catalog.schemas.iter().filter_map(|s| self.side(&p.id, &s.name)))
            .collect()
    }

    fn check_update(&mut self, cx: &mut Context<Self>) {
        let task = rt().spawn(update::latest_release());
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                let current = env!("CARGO_PKG_VERSION");
                this.message = match done {
                    Ok(Ok(Some(latest))) if latest != current => {
                        cx.open_url("https://github.com/TabishAliMughal/Entity-DBMS_utility/releases/latest");
                        format!("Version {latest} is available; this is {current}.")
                    }
                    Ok(Ok(Some(_))) => format!("Version {current} is the newest."),
                    Ok(Ok(None)) => "No release has been published yet.".into(),
                    Ok(Err(e)) => format!("Cannot check for updates: {e}"),
                    Err(e) => e.to_string(),
                };
                cx.notify();
            })
        })
        .detach();
    }

    /// `public`, `dbo`, `main` or else the first schema that has been read.
    fn default_schema(&self, id: &str) -> Option<String> {
        let schemas = &self.live.get(id)?.catalog.schemas;
        let usual = schemas.iter().find(|s| ["public", "dbo", "main"].contains(&s.name.as_str()));
        Some(usual.or_else(|| schemas.first()).map(|s| s.name.clone()).unwrap_or_default())
    }

    fn open_tool(
        &mut self,
        tool: Tool,
        id: String,
        schema: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ctx) = self.tool_ctx(&id) else { return };
        match tool {
            Tool::Data => {
                let Some(table) = ctx.table(&schema, &name).cloned() else { return };
                let limit = self.settings.row_limit;
                let view = cx.new(|cx| DataTab::new(ctx, table, limit, window, cx));
                self.add_tool(format!("{name} data"), "table", id, view, window, cx);
            }
            Tool::Design | Tool::NewTable => {
                let table = ctx.table(&schema, &name).cloned();
                if tool == Tool::Design && table.is_none() {
                    return;
                }
                let title = if tool == Tool::Design { format!("Design {name}") } else { "New table".into() };
                let view = cx.new(|cx| Designer::new(ctx, schema, table, window, cx));
                self.add_tool(title, "columns-2", id, view, window, cx);
            }
            Tool::Diagram => {
                let focus = (!name.is_empty()).then_some(name);
                let title = format!("Diagram {schema}");
                let view = cx.new(|cx| DiagramView::new(ctx, schema, focus, window, cx));
                self.add_tool(title, "workflow", id, view, window, cx);
            }
            Tool::Structure => {
                let view = cx.new(|_| Structure::new(ctx, schema.clone()));
                self.add_tool(format!("Structure {schema}"), "layout-dashboard", id, view, window, cx);
            }
            Tool::Charts => {
                let view = cx.new(|cx| Charts::new(ctx, window, cx));
                self.add_tool("Statistics".into(), "chart-pie", id, view, window, cx);
            }
            Tool::Admin | Tool::Status | Tool::Users => {
                let open = match tool {
                    Tool::Status => Some(Section::Status),
                    Tool::Users => Some(Section::Users),
                    _ => None,
                };
                let view = cx.new(|cx| AdminTab::new(ctx, schema, open, window, cx));
                self.add_tool("Administration".into(), "user", id, view, window, cx);
            }
            Tool::Import => {
                let schema = if schema.is_empty() { self.default_schema(&id).unwrap_or_default() } else { schema };
                let (databases, database) = self.databases_of(&id, &schema);
                let schemas = self.schema_names(&id);
                let view = cx.new(|cx| ImportWizard::new(ctx, schemas, schema, databases, database, &name, window, cx));
                self.add_tool("Data import".into(), "hard-drive", id, view, window, cx);
            }
            Tool::Export => {
                let schemas = self.schema_names(&id);
                let view = cx.new(|cx| ExportWizard::new(ctx, schemas, schema, name, window, cx));
                self.add_tool("Data export".into(), "hard-drive", id, view, window, cx);
            }
            Tool::Search => {
                let view = cx.new(|cx| Search::new(ctx, schema.clone(), window, cx));
                self.add_tool(format!("Search {schema}"), "search", id, view, window, cx);
            }
            Tool::Compare => {
                let here = self.side(&id, &schema);
                let others = self.sides().into_iter().filter(|s| !(s.ctx.id == id && s.schema == schema)).collect();
                let Some(here) = here else { return };
                let view = cx.new(|_| Compare::new(here, others));
                self.add_tool(format!("Compare {schema}"), "replace", id, view, window, cx);
            }
            Tool::Object(kind) => {
                // A name means an existing object of the schema.
                let existing = (!name.is_empty()).then(|| {
                    let relation = if kind == Kind::View { ObjectKind::View } else { ObjectKind::Routine };
                    ObjectRef { schema: Some(schema.clone()), name: name.clone(), kind: relation }
                });
                let title = if name.is_empty() { format!("New {}", kind.name()) } else { name };
                let view = cx.new(|cx| ObjectEditor::new(ctx, kind, &schema, existing, window, cx));
                self.add_tool(title, "file-code", id, view, window, cx);
            }
        }
    }

    /// Every schema of the connection, read or not.
    fn schema_names(&self, id: &str) -> Vec<String> {
        let Some(live) = self.live.get(id) else { return Vec::new() };
        let mut names: Vec<String> = live.catalog.schemas.iter().map(|s| s.name.clone()).collect();
        names.extend(live.unloaded.iter().cloned());
        names.retain(|n| !n.is_empty());
        names.sort();
        names.dedup();
        names
    }

    /// The databases a wizard can switch between, and the one it starts in.
    fn databases_of(&self, id: &str, schema: &str) -> (Vec<(String, String)>, String) {
        let targets = self.targets(Some(id));
        let mysql = self.profile(id).is_some_and(|p| p.engine.dialect() == Dialect::MySql);
        // In MySQL the schema is the database.
        let database = if mysql { schema.to_owned() } else { targets.database };
        (targets.databases, database)
    }

    /// Opens a wizard on the connection in use, or else the first open one.
    fn open_wizard(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        let open = |id: &String| self.tool_ctx(id).is_some();
        let id = self.current_connection(cx).filter(open);
        let id = id.or_else(|| self.store.connections.iter().map(|p| p.id.clone()).find(open));
        match id {
            Some(id) => self.open_tool(tool, id, String::new(), String::new(), window, cx),
            None => {
                self.message = "Connect to a database first: choose it in the sidebar.".into();
                cx.notify();
            }
        }
    }

    /// Hands an import wizard the database it waits for, and moves its tab to that connection.
    fn arrived(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for index in 0..self.tabs.len() {
            let TabKind::Tool { view, .. } = &self.tabs[index].kind else { continue };
            let Ok(wizard) = view.clone().downcast::<ImportWizard>() else { continue };
            let Some(id) = wizard.read(cx).waiting.clone() else { continue };
            let Some(ctx) = self.tool_ctx(&id) else { continue };
            let schemas = self.schema_names(&id);
            let (_, database) = self.databases_of(&id, "");
            if let TabKind::Tool { connection, .. } = &mut self.tabs[index].kind {
                *connection = id;
            }
            wizard.update(cx, |wizard, cx| wizard.set_database(ctx, schemas, database, window, cx));
        }
    }

    fn add_tool<T: Render + EventEmitter<ToolEvent>>(
        &mut self,
        title: String,
        icon: &'static str,
        connection: String,
        view: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let events = vec![cx.subscribe_in(&view, window, |this, view, event: &ToolEvent, window, cx| {
            let target = view.entity_id();
            let index = this
                .tabs
                .iter()
                .position(|t| matches!(&t.kind, TabKind::Tool { view, .. } if view.entity_id() == target));
            let Some(index) = index else { return };
            let TabKind::Tool { connection, dirty, .. } = &mut this.tabs[index].kind else { return };
            let connection = connection.clone();
            match event {
                ToolEvent::Sql(sql) => this.new_query(Some(connection), sql.clone(), window, cx),
                ToolEvent::Run(sql) => {
                    this.new_query(Some(connection), sql.clone(), window, cx);
                    if let TabKind::Query(query) = &this.tabs[this.active].kind {
                        query.clone().update(cx, |query, cx| query.run_when_connected(cx));
                    }
                }
                ToolEvent::Design(schema, table) => {
                    let tool = if table.is_empty() { Tool::NewTable } else { Tool::Design };
                    let (schema, table) = (schema.clone(), table.clone());
                    this.open_tool(tool, connection, schema, table, window, cx);
                }
                ToolEvent::SchemaChanged => this.load_catalog(connection, cx),
                ToolEvent::Dirty(now) => *dirty = *now,
                ToolEvent::Database(id) => this.connect(id.clone(), cx),
            }
            cx.notify();
        })];
        let kind = TabKind::Tool { view: view.into(), connection, icon, dirty: false };
        self.tabs.push(TabState { title, kind, _events: events });
        self.active = self.tabs.len() - 1;
        // A tool tab has nothing focused of its own; without this Ctrl+W and Ctrl+T stop working.
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Closes a tab, asking first when edits would be lost.
    fn ask_close(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(TabKind::Query(query)) = self.tabs.get(index).map(|t| &t.kind)
            && (query.read(cx).owns_transaction() || query.read(cx).pending(cx))
        {
            let query = query.clone();
            let answer = window.prompt(
                PromptLevel::Warning,
                "Close and lose the changes?",
                Some("This tab has unsaved result edits or a transaction that was not committed."),
                &["Discard and close", "Cancel"],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                if answer.await != Ok(0) {
                    return;
                }
                let _ = this.update_in(cx, |this, window, cx| {
                    let index = this.tabs.iter().position(|t| matches!(&t.kind, TabKind::Query(q) if *q == query));
                    if let Some(index) = index {
                        this.close_tab(index, window, cx);
                    }
                });
            })
            .detach();
            return;
        }
        if !matches!(self.tabs.get(index).map(|t| &t.kind), Some(TabKind::Tool { dirty: true, .. })) {
            self.close_tab(index, window, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Close and lose the changes?",
            Some("This tab has edits that were not applied."),
            &["Discard", "Cancel"],
            cx,
        );
        let view = match &self.tabs[index].kind {
            TabKind::Tool { view, .. } => view.entity_id(),
            _ => return,
        };
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                let index = this
                    .tabs
                    .iter()
                    .position(|t| matches!(&t.kind, TabKind::Tool { view: v, .. } if v.entity_id() == view));
                if let Some(index) = index {
                    this.close_tab(index, window, cx);
                }
            });
        })
        .detach();
    }

    // Object browser

    fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        fn expanded(items: &[tree::TreeItem], out: &mut HashMap<SharedString, bool>) {
            for item in items {
                out.insert(item.id.clone(), item.is_expanded());
                expanded(&item.children, out);
            }
        }
        let mut before = HashMap::new();
        expanded(&self.items, &mut before);
        for id in self.collapsed.drain(..) {
            before.insert(id.into(), false);
        }

        let filter = self.filter.read(cx).value().trim().to_owned();
        let mut nodes = HashMap::new();
        let mut details = HashMap::new();
        let mut roots = Vec::new();
        // Folders after the connections without one, each in name order of the folders.
        let mut ordered: Vec<&ConnectionProfile> = self.store.connections.iter().collect();
        ordered.sort_by_key(|p| p.group.clone());
        for profile in ordered {
            let nested = matches!(profile.engine.dialect(), Dialect::Postgres | Dialect::MsSql | Dialect::MySql);
            let live = self.live.get(&profile.id);
            let children = live
                .filter(|l| l.connection.is_some())
                .map(|l| {
                    if l.databases.is_empty() {
                        return objects::build(
                            &profile.id,
                            &l.catalog,
                            &filter,
                            &self.opened,
                            &l.unloaded,
                            nested,
                            &mut nodes,
                        );
                    }
                    let mut rows = Vec::new();
                    for (name, access) in &l.databases {
                        let current = *name == l.database;
                        // The connection's own database uses the connection's session.
                        let id = if current {
                            profile.id.clone()
                        } else {
                            format!("{}{}{name}", profile.id, objects::DATABASE)
                        };
                        let state = self.live.get(&id);
                        let found = state.filter(|s| s.connection.is_some()).map(|s| {
                            objects::build(&id, &s.catalog, &filter, &self.opened, &s.unloaded, true, &mut nodes)
                        });
                        let named = name.to_lowercase().contains(&filter.to_lowercase());
                        if !named && found.as_ref().is_none_or(Vec::is_empty) {
                            continue;
                        }
                        let note = match state {
                            Some(s) if s.busy => "Connecting…".to_owned(),
                            Some(s) if s.error.is_some() => format!("Failed: {}", s.error.clone().unwrap_or_default()),
                            _ => "Loading…".to_owned(),
                        };
                        rows.push(objects::database(&id, name, *access, found, &note, current, &mut nodes));
                    }
                    rows
                })
                .unwrap_or_default();
            nodes.insert(profile.id.clone(), Node::Connection(profile.id.clone()));
            let state = match live {
                Some(l) if l.busy => "connecting…",
                Some(l) if l.error.is_some() => "failed",
                _ => "",
            };
            details.insert(profile.id.clone(), state.to_owned());
            // A connection that has just come up opens.
            let newly =
                !children.is_empty() && !before.contains_key(&SharedString::from(format!("{}/open", profile.id)));
            let mut item = tree::TreeItem::new(profile.id.clone(), profile.name.clone()).folder(!children.is_empty());
            if !children.is_empty() {
                // Marks that the connection had its objects the last time.
                item = item.expanded(newly || before.get(profile.id.as_str()).copied().unwrap_or(true));
            }
            roots.push((item, children, profile.group.clone()));
        }

        fn convert(
            item: objects::Item,
            before: &HashMap<SharedString, bool>,
            filtering: bool,
            details: &mut HashMap<String, String>,
        ) -> tree::TreeItem {
            let expanded =
                if filtering { item.expanded } else { before.get(item.id.as_str()).copied().unwrap_or(item.expanded) };
            details.insert(item.id.clone(), item.detail);
            tree::TreeItem::new(item.id, item.label)
                .folder(item.folder)
                .expanded(expanded)
                .children(item.children.into_iter().map(|c| convert(c, before, filtering, details)))
        }
        let mut items: Vec<tree::TreeItem> = Vec::new();
        let mut folders: Vec<(String, Vec<tree::TreeItem>)> = Vec::new();
        for (item, children, group) in roots {
            let item =
                item.children(children.into_iter().map(|c| convert(c, &before, !filter.is_empty(), &mut details)));
            match group {
                None => items.push(item),
                Some(group) => match folders.last_mut().filter(|(name, _)| *name == group) {
                    Some((_, list)) => list.push(item),
                    None => folders.push((group, vec![item])),
                },
            }
        }
        for (name, list) in folders {
            let id = format!("group:{name}");
            nodes.insert(id.clone(), Node::Group);
            details.insert(id.clone(), list.len().to_string());
            let expanded = before.get(id.as_str()).copied().unwrap_or(true);
            items.push(tree::TreeItem::new(id, name).folder(true).expanded(expanded).children(list));
        }
        self.items = items;
        self.nodes = Rc::new(nodes);
        self.details = Rc::new(details);
        let items = self.items.clone();
        self.tree.update(cx, |tree, cx| tree.set_items(items, cx));
        cx.notify();
    }

    /// Closes every connection and database row except `keep` and the ones it lies under.
    fn collapse_others(&mut self, keep: Option<&str>, cx: &mut Context<Self>) {
        fn walk(
            items: &[tree::TreeItem],
            keep: Option<&str>,
            nodes: &HashMap<String, Node>,
            out: &mut Vec<String>,
        ) -> bool {
            let mut held = false;
            for item in items {
                let inside = walk(&item.children, keep, nodes, out);
                let mine = inside || keep == Some(item.id.as_ref());
                if !mine && matches!(nodes.get(item.id.as_ref()), Some(Node::Connection(_) | Node::Database { .. })) {
                    out.push(item.id.to_string());
                }
                held |= mine;
            }
            held
        }
        let mut closed = Vec::new();
        walk(&self.items, keep, &self.nodes, &mut closed);
        self.collapsed = closed;
        self.rebuild_tree(cx);
    }

    fn table_of(&self, connection: &str, object: &ObjectRef) -> Option<&Table> {
        let catalog = &self.live.get(connection)?.catalog;
        let schema = catalog.schemas.iter().find(|s| Some(&s.name) == object.schema.as_ref())?;
        schema.tables.iter().find(|t| t.name == object.name)
    }

    /// Back (-1) or forward (1) over the opened objects.
    fn travel(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(at) = self.trail_at.checked_add_signed(step) else { return };
        let Some((connection, object)) = self.trail.get(at).cloned() else { return };
        self.trail_at = at;
        self.show_object(connection, object, cx);
    }

    fn inspect(&mut self, connection: String, object: ObjectRef, cx: &mut Context<Self>) {
        let same = self
            .trail
            .get(self.trail_at)
            .is_some_and(|(c, o)| *c == connection && o.name == object.name && o.schema == object.schema);
        if !same {
            self.trail.truncate(self.trail_at + 1);
            self.trail.push((connection.clone(), object.clone()));
            self.trail_at = self.trail.len() - 1;
        }
        self.show_object(connection, object, cx);
    }

    fn show_object(&mut self, connection: String, object: ObjectRef, cx: &mut Context<Self>) {
        let Some(live) = self.live.get(&connection).and_then(|l| l.connection.clone()) else { return };
        if !live.driver.capabilities().has_ddl {
            self.inspected = Some(Inspected { connection, object, ddl: None });
            cx.notify();
            return;
        }
        let target = object.clone();
        let task = rt().spawn(async move { live.driver.ddl(&target).await });
        let (id, name) = (connection.clone(), object.name.clone());
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                if let Some(inspected) = &mut this.inspected
                    && inspected.connection == id
                    && inspected.object.name == name
                {
                    inspected.ddl = Some(match done {
                        Ok(Ok(ddl)) => ddl,
                        Ok(Err(e)) => format!("-- {e}"),
                        Err(e) => format!("-- {e}"),
                    });
                    cx.notify();
                }
            })
        })
        .detach();
        self.inspected = Some(Inspected { connection, object, ddl: None });
        cx.notify();
    }

    fn open_table(&mut self, table: RecentTable, window: &mut Window, cx: &mut Context<Self>) {
        let kind = if table.view { ObjectKind::View } else { ObjectKind::Table };
        let object = ObjectRef { schema: table.schema, name: table.name, kind };
        self.connect(table.connection.clone(), cx);
        self.run_act(Act::SelectTop(table.connection, object), window, cx);
    }

    /// Adds or updates the connections of MySQL Workbench. Passwords are entered here afterwards.
    fn import_workbench(&mut self, cx: &mut Context<Self>) {
        let file = workbench::file();
        let found = std::fs::read_to_string(&file).map_err(|e| e.to_string()).and_then(|xml| workbench::parse(&xml));
        self.message = match found {
            Err(e) => format!("Cannot import {}: {e}", file.display()),
            Ok(found) => {
                let count = found.len();
                for profile in found {
                    match self.store.connections.iter_mut().find(|p| p.id == profile.id) {
                        Some(existing) => *existing = profile,
                        None => self.store.connections.push(profile),
                    }
                }
                self.message.clear();
                self.write_store();
                self.rebuild_tree(cx);
                if self.message.is_empty() {
                    format!("Imported {count} connections from MySQL Workbench; enter their passwords to connect.")
                } else {
                    self.message.clone()
                }
            }
        };
        cx.notify();
    }

    /// Streams a whole table or view into a file; the file name chooses the format.
    fn export_table(&mut self, id: String, object: ObjectRef, window: &mut Window, cx: &mut Context<Self>) {
        let Some(live) = self.live.get(&id).and_then(|l| l.connection.clone()) else { return };
        let Some(dialect) = self.profile(&id).map(|p| p.engine.dialect()) else { return };
        let chosen = cx.prompt_for_new_path(&home(), Some(&format!("{}.csv", object.name)));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let file = path.clone();
            let task = rt().spawn(async move {
                let sql = format!("SELECT * FROM {}", dialect.qualify(object.schema.as_deref(), &object.name));
                let result = live.driver.query(&sql, QueryOpts::default()).await?;
                let target = InsertTarget { dialect, schema: object.schema.clone(), table: object.name.clone() };
                export(result, format_of(&file), &file, &TextOptions::default(), Some(&target), |_| {}).await
            });
            let message = match task.await {
                Ok(Ok(rows)) => format!("Exported {rows} rows to {}", path.display()),
                Ok(Err(e)) => format!("Export failed: {e}"),
                Err(e) => format!("Export failed: {e}"),
            };
            let _ = this.update(cx, |this, cx| {
                this.message = message;
                cx.notify();
            });
        })
        .detach();
    }

    fn run_act(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = |this: &Self, id: &str| this.profile(id).map_or(Dialect::Ansi, |p| p.engine.dialect());
        match act {
            Act::Tool(tool, id, schema, name) => self.open_tool(tool, id, schema, name, window, cx),
            Act::LoadSchema(id, schema) => self.load_schema(id, schema, cx),
            Act::NewQuery(connection) => self.new_query(connection, String::new(), window, cx),
            Act::NewConnection => self.open_form(None, window, cx),
            Act::Settings => self.open_settings(cx),
            Act::ToggleTheme => self.change_settings(cx, |s| s.dark = !s.dark),
            Act::Connect(id) => self.connect(id, cx),
            Act::Disconnect(id) => {
                if self.ask_transactions(Some(id.clone()), Then::Disconnect, window, cx) {
                    self.disconnect(&id, cx);
                }
            }
            Act::Refresh(id) => self.load_catalog(id, cx),
            Act::Edit(id) => self.open_form(Some(id), window, cx),
            Act::SelectTop(id, object) => {
                let table = RecentTable {
                    connection: id.clone(),
                    schema: object.schema.clone(),
                    name: object.name.clone(),
                    view: object.kind == ObjectKind::View,
                };
                remember(&mut self.recent.tables, table);
                data::save("recent.toml", &self.recent);
                let dialect = dialect(self, &id);
                let database = self.live.get(&id).map(|l| l.database.clone()).filter(|d| !d.is_empty());
                let database = database.or_else(|| objects::split(&id).1.map(str::to_owned)).unwrap_or_else(|| {
                    match self.profile(&id).map(|p| &p.target) {
                        Some(Target::Host(host)) => host.database.clone().unwrap_or_default(),
                        _ => String::new(),
                    }
                });
                let name = dialect.qualify_in(&database, object.schema.as_deref(), &object.name);
                let sql = match dialect {
                    Dialect::MsSql => format!("SELECT TOP 1000 * FROM {name};"),
                    Dialect::Oracle => format!("SELECT * FROM {name} FETCH FIRST 1000 ROWS ONLY;"),
                    // An unknown database behind ODBC: the grid's row limit applies.
                    Dialect::Ansi => format!("SELECT * FROM {name};"),
                    _ => format!("SELECT * FROM {name} LIMIT 1000;"),
                };
                self.new_query(Some(id), sql, window, cx);
                if let TabKind::Query(query) = &self.tabs[self.active].kind {
                    query.clone().update(cx, |query, cx| {
                        if dialect == Dialect::MySql
                            && let Some(schema) = &object.schema
                        {
                            query.wrote_for(dialect, schema.clone());
                        }
                        query.run_when_connected(cx);
                    });
                }
            }
            Act::Ddl(id, object) => {
                let Some(live) = self.live.get(&id).and_then(|l| l.connection.clone()) else { return };
                let task = rt().spawn(async move { live.driver.ddl(&object).await });
                cx.spawn_in(window, async move |this, cx| {
                    let done = task.await;
                    this.update_in(cx, |this, window, cx| match done {
                        Ok(Ok(ddl)) => this.new_query(Some(id), ddl, window, cx),
                        Ok(Err(e)) => this.message = e.to_string(),
                        Err(e) => this.message = e.to_string(),
                    })
                })
                .detach();
            }
            // Destructive statements are only written; the user runs them.
            Act::Script(id, sql) => self.new_query(Some(id), sql, window, cx),
            Act::Inspect(id, object) => self.inspect(id, object, cx),
            Act::SaveSnippet => {
                if let TabKind::Query(query) = &self.tabs[self.active].kind
                    && let Some(sql) = query.read(cx).snippet(cx)
                {
                    self.snippets.add(&sql);
                    data::save("snippets.toml", &self.snippets);
                }
            }
            Act::Snippet(sql) => {
                if !matches!(self.tabs[self.active].kind, TabKind::Query(_)) {
                    self.new_query(None, String::new(), window, cx);
                }
                if let TabKind::Query(query) = &self.tabs[self.active].kind {
                    query.clone().update(cx, |query, cx| query.insert(sql, window, cx));
                }
            }
            Act::DeleteSnippet(name) => {
                self.snippets.entries.retain(|s| s.name != name);
                data::save("snippets.toml", &self.snippets);
            }
            Act::ImportWorkbench => self.import_workbench(cx),
            Act::CheckUpdate => self.check_update(cx),
            Act::Split => self.toggle_split(window, cx),
            Act::Logs => cx.open_with_system(&data::log_dir()),
            Act::ScriptFile(open) => self.script(open, window, cx),
            Act::About => self.open_about(window, cx),
            Act::Change(change) => self.open_change(change, window, cx),
            Act::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            Act::ScriptDrop(id, object) => {
                let keyword = if object.kind == ObjectKind::View { "VIEW" } else { "TABLE" };
                let name = dialect(self, &id).qualify(object.schema.as_deref(), &object.name);
                self.new_query(Some(id), format!("DROP {keyword} {name};"), window, cx);
            }
            Act::Export(id, object) => self.export_table(id, object, window, cx),
        }
        cx.notify();
    }

    fn change_settings(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        let look = |s: &Settings| (s.dark, s.mica, s.accent.clone());
        let before = look(&self.settings);
        change(&mut self.settings);
        data::save("settings.toml", &self.settings);
        if before != look(&self.settings) {
            apply_theme(&self.settings, &self.system, cx);
        }
        self.bind_all(cx);
        cx.notify();
    }

    /// Takes up what Windows changed. GPUI sets the frame again on a change of colour mode,
    /// so `repaint` gives it ours once more.
    fn follow_system(&mut self, repaint: bool, cx: &mut Context<Self>) {
        let system = System::read();
        if repaint || system != self.system {
            self.system = system;
            self.frame = None;
            apply_theme(&self.settings, &system, cx);
            cx.notify();
        }
    }

    // Changes from the object tree

    fn open_change(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.tool_ctx(&change.connection) else { return };
        let production = self.profile(&change.connection).is_some_and(|p| p.production);
        let dialog = cx.new(|cx| ChangeDialog::new(ctx, change, production, window, cx));
        let events = cx.subscribe_in(&dialog, window, |this, dialog, event: &ChangeEvent, window, cx| {
            let (id, object) = (dialog.read(cx).connection().to_owned(), dialog.read(cx).object());
            this.change = None;
            this.focus.focus(window, cx);
            match event {
                ChangeEvent::Close => {}
                ChangeEvent::Script(sql) => this.new_query(Some(id), sql.clone(), window, cx),
                // The list of databases is read when connecting.
                ChangeEvent::Done if object == Object::Database => {
                    let base = objects::split(&id).0.to_owned();
                    this.disconnect(&base, cx);
                    this.connect(base, cx);
                }
                ChangeEvent::Done => this.load_catalog(id, cx),
            }
            cx.notify();
        });
        self.change = Some((dialog, events));
    }

    fn change_dialog(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (dialog, _) = self.change.as_ref()?;
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(120.))
                .bg(hsla(0., 0., 0., if self.system.contrast.is_some() { 0. } else { 0.28 }))
                .child(
                    div()
                        .rounded(px(10.))
                        .shadow_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .child(dialog.clone()),
                ),
        )
    }

    // Command palette

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut commands: Vec<(String, Act)> = vec![
            ("New query".into(), Act::NewQuery(None)),
            ("New connection".into(), Act::NewConnection),
            ("Settings".into(), Act::Settings),
            ("Switch light / dark theme".into(), Act::ToggleTheme),
            ("Import MySQL Workbench connections".into(), Act::ImportWorkbench),
            ("Check for updates".into(), Act::CheckUpdate),
            ("Split view".into(), Act::Split),
            ("Open logs folder".into(), Act::Logs),
            ("Open script file".into(), Act::ScriptFile(true)),
            ("About".into(), Act::About),
        ];
        for profile in &self.store.connections {
            let (id, name) = (profile.id.clone(), &profile.name);
            match self.live.get(&id).filter(|l| l.connection.is_some()) {
                Some(live) => {
                    commands.push((format!("New query on {name}"), Act::NewQuery(Some(id.clone()))));
                    commands.push((format!("Refresh {name}"), Act::Refresh(id.clone())));
                    commands.push((format!("Disconnect {name}"), Act::Disconnect(id.clone())));
                    if let (Some(found), Some(schema)) = (self.schema_tools(&id), self.default_schema(&id)) {
                        for (label, tool) in found {
                            let act = Act::Tool(tool, id.clone(), schema.clone(), String::new());
                            commands.push((format!("{label}: {name}"), act));
                        }
                    }
                    for schema in &live.catalog.schemas {
                        let names = schema
                            .tables
                            .iter()
                            .map(|t| (&t.name, ObjectKind::Table))
                            .chain(schema.views.iter().map(|v| (&v.name, ObjectKind::View)));
                        for (table, kind) in names {
                            let object = ObjectRef { schema: Some(schema.name.clone()), name: table.clone(), kind };
                            let label = format!("Open {}.{table}  ({name})", schema.name);
                            commands.push((label, Act::SelectTop(id.clone(), object)));
                        }
                    }
                }
                None => commands.push((format!("Connect to {name}"), Act::Connect(id.clone()))),
            }
            commands.push((format!("Edit connection {name}"), Act::Edit(id)));
        }
        if matches!(self.tabs[self.active].kind, TabKind::Query(_)) {
            commands.push(("Save statement or selection as a snippet".into(), Act::SaveSnippet));
            commands.push(("Save script file".into(), Act::ScriptFile(false)));
        }
        for snippet in &self.snippets.entries {
            commands.push((format!("Snippet: {}", snippet.name), Act::Snippet(snippet.sql.clone())));
            commands.push((format!("Delete snippet: {}", snippet.name), Act::DeleteSnippet(snippet.name.clone())));
        }
        for run in self.history.recent(50) {
            let sql = &run.sql;
            let line: String = sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(90).collect();
            let connection = self.current_connection(cx).unwrap_or_default();
            commands.push((format!("History: {line}"), Act::Script(connection, sql.clone())));
        }
        let state = cx.new(|cx| CommandState::new(window, cx));
        state.update(cx, |state, cx| state.focus(window, cx));
        self.palette = Some((state, commands));
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn palette(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (state, commands) = self.palette.as_ref()?;
        let shell = cx.entity();
        let acts: Vec<Act> = commands.iter().map(|(_, act)| act.clone()).collect();
        let command = Command::new(state)
            .placeholder("Type a command, table or past query")
            .items(commands.iter().map(|(label, _)| CommandItem::new().label(label.clone())))
            .max_h(px(360.))
            .on_confirm(move |path, window, cx| {
                let Some(act) = acts.get(path.row).cloned() else { return };
                shell.update(cx, |this, cx| {
                    this.close_palette(window, cx);
                    this.run_act(act, window, cx);
                });
            });
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .key_context("Palette")
                .on_action(cx.listener(|this, _: &ClosePalette, window, cx| this.close_palette(window, cx)))
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close_palette(window, cx)))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(80.))
                .bg(hsla(0., 0., 0., if self.system.contrast.is_some() { 0. } else { 0.28 }))
                .child(
                    div()
                        .w(px(560.))
                        .rounded(px(10.))
                        .shadow_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(command)
                        .with_animation(
                            "palette-in",
                            Animation::new(FADE).with_easing(ease_out_quint()),
                            |panel, t| panel.opacity(t).mt(px(-8. * (1. - t))),
                        ),
                ),
        )
    }

    // Views

    /// The tabs, at the top of the work pane: they belong to it, not to the window.
    fn tab_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = self.tabs.iter().enumerate().map(|(i, tab)| {
            let (name, color) = match &tab.kind {
                TabKind::Home => ("house", None),
                TabKind::Settings => ("settings", None),
                TabKind::About => ("database", None),
                TabKind::Connection(_) => ("plug", None),
                TabKind::Tool { connection, icon, .. } => {
                    (*icon, self.profile(connection).and_then(|p| color_of(p.color.as_deref())))
                }
                TabKind::Query(query) => {
                    let id = query.read(cx).connection_id.clone();
                    let color = id.and_then(|id| self.profile(&id)).and_then(|p| color_of(p.color.as_deref()));
                    ("square-terminal", color)
                }
            };
            let prefix = h_flex()
                .gap_1()
                .pl_2()
                .child(icon(name).xsmall())
                .children(color.map(|c| div().size_2().rounded_full().bg(rgb(c))));
            let shown = Tab::new().label(tab.title.clone()).prefix(prefix);
            if i == 0 {
                return shown;
            }
            let dragged = DraggedTab { index: i, title: tab.title.clone().into() };
            let shown = shown
                .on_mouse_down(MouseButton::Right, cx.listener(move |this, _, _, _| this.menu_tab = i))
                .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                .drag_over::<DraggedTab>(|tab, _, _, cx| tab.bg(cx.theme().sidebar_accent))
                .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                    this.move_tab(dragged.index, i, window, cx);
                }));
            shown.suffix(
                Button::new(("close", i))
                    .icon(icon("close"))
                    .ghost()
                    .xsmall()
                    .mr_1()
                    .tooltip("Close tab (Ctrl+W)")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.ask_close(i, window, cx);
                    })),
            )
        });
        let this = cx.entity();
        h_flex()
            .id("tab-strip")
            .flex_none()
            .gap_1()
            .pb_1()
            .min_w_0()
            .child(
                TabBar::new("tabs")
                    .segmented()
                    .min_w_0()
                    .menu(true)
                    .track_scroll(&self.tab_scroll)
                    .children(tabs)
                    .selected_index(self.active)
                    .max_width(px(220.))
                    .on_click(cx.listener(|this, index: &usize, window, cx| this.show_tab(*index, window, cx))),
            )
            .child(
                Button::new("new-tab")
                    .icon(icon("plus"))
                    .ghost()
                    .small()
                    .tooltip("New query (Ctrl+T)")
                    .on_click(cx.listener(|this, _, window, cx| this.new_query(None, String::new(), window, cx))),
            )
            .context_menu(move |menu, _, cx| {
                let index = this.read(cx).menu_tab;
                let count = this.read(cx).tabs.len();
                let item = |label: &'static str, on: bool, which: Closing| {
                    let this = this.clone();
                    PopupMenuItem::new(label).disabled(!on).on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| this.close_many(index, which, window, cx));
                    })
                };
                // Home stays.
                menu.item(item("Close", index > 0, Closing::One))
                    .item(item("Close others", count > if index > 0 { 2 } else { 1 }, Closing::Others))
                    .item(item("Close to the right", index + 1 < count, Closing::Right))
                    .item(item("Close all", count > 1, Closing::All))
            })
    }

    fn close_many(&mut self, index: usize, which: Closing, window: &mut Window, cx: &mut Context<Self>) {
        if which == Closing::One {
            self.ask_close(index, window, cx);
            return;
        }
        let mut kept = 0;
        for i in (1..self.tabs.len()).rev() {
            let chosen = match which {
                Closing::Others => i != index,
                Closing::Right => i > index,
                _ => true,
            };
            if !chosen {
                continue;
            }
            // Closing several at once never throws work away.
            let unsaved = match &self.tabs[i].kind {
                TabKind::Tool { dirty, .. } => *dirty,
                TabKind::Query(query) => query.read(cx).owns_transaction() || query.read(cx).pending(cx),
                _ => false,
            };
            if unsaved {
                kept += 1;
            } else {
                self.close_tab(i, window, cx);
            }
        }
        if kept > 0 {
            self.message = format!("{kept} tabs with unsaved changes or an open transaction stay open.");
        }
        cx.notify();
    }

    fn nav_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connection = self.current_connection(cx);
        let mut crumbs = vec!["Home".to_owned()];
        if let Some(profile) = connection.as_ref().and_then(|id| self.profile(id)) {
            crumbs = vec![profile.name.clone()];
            if let Some(i) = self.inspected.as_ref().filter(|i| Some(&i.connection) == connection.as_ref()) {
                crumbs.extend(i.object.schema.clone());
                crumbs.push(i.object.name.clone());
            }
        }
        let refresh = connection.clone();
        let nav = |id: &'static str, name: &str, tip: &'static str, enabled: bool| {
            Button::new(id).icon(icon(name)).ghost().small().tooltip(tip).disabled(!enabled)
        };
        // The title bar is the menu bar: one row for both. Its free space moves the window, so every
        // group of controls occludes it; without that Windows takes their clicks for the caption.
        let group = || h_flex().flex_none().gap_2().items_center().occlude();
        let menu = h_flex()
            .flex_1()
            .w_0()
            .min_w_0()
            .gap_2()
            .pr_2()
            .items_center()
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .items_center()
                    .child(img(title_image()).size(px(18.)))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(crate::NAME)),
            )
            .child(
                group()
                    .child(
                        Button::new("sidebar")
                            .icon(icon("panel-left"))
                            .ghost()
                            .small()
                            .tooltip("Sidebar (Ctrl+B)")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.change_settings(cx, |s| s.sidebar = !s.sidebar)),
                            ),
                    )
                    .child(self.file_menu(cx))
                    .child(
                        nav("back", "arrow-left", "Previous object", self.trail_at > 0)
                            .on_click(cx.listener(|this, _, _, cx| this.travel(-1, cx))),
                    )
                    .child(
                        nav("forward", "arrow-right", "Next object", self.trail_at + 1 < self.trail.len())
                            .on_click(cx.listener(|this, _, _, cx| this.travel(1, cx))),
                    )
                    .child(nav("up", "arrow-up", "Up to the connection", self.inspected.is_some()).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.inspected = None;
                            cx.notify();
                        }),
                    ))
                    .child(
                        Button::new("refresh")
                            .icon(icon("refresh-cw"))
                            .ghost()
                            .small()
                            .tooltip("Reload the object tree")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(id) = refresh.clone() {
                                    this.load_catalog(id, cx);
                                }
                            })),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h(px(28.))
                    .px_3()
                    .gap_2()
                    .rounded_full()
                    .bg(cx.theme().muted)
                    .text_sm()
                    .child(icon("database").xsmall())
                    .child(crumbs.join("  >  ")),
            )
            .child(
                group()
                    .child(
                        Button::new("palette")
                            .icon(icon("search"))
                            .ghost()
                            .small()
                            .tooltip("Command palette (Ctrl+K)")
                            .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx))),
                    )
                    .child(
                        Button::new("split")
                            .icon(icon("columns-2"))
                            .ghost()
                            .small()
                            .selected(self.other.is_some())
                            .tooltip("Split view (Ctrl+\\)")
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_split(window, cx))),
                    )
                    .child(
                        Button::new("history-panel")
                            .icon(icon("clock"))
                            .ghost()
                            .small()
                            .selected(self.settings.history_panel)
                            .tooltip("Query history (Ctrl+H)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.change_settings(cx, |s| s.history_panel = !s.history_panel)
                            })),
                    )
                    .child(
                        Button::new("inspector")
                            .icon(icon("panel-right"))
                            .ghost()
                            .small()
                            .selected(self.settings.inspector)
                            .tooltip("Details panel (Ctrl+I)")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.change_settings(cx, |s| s.inspector = !s.inspector)),
                            ),
                    ),
            );
        TitleBar::new().child(menu)
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let nodes = self.nodes.clone();
        let details = self.details.clone();
        let shell = cx.entity();
        let colors: HashMap<String, u32> =
            self.store.connections.iter().filter_map(|p| Some((p.id.clone(), color_of(p.color.as_deref())?))).collect();
        let connected: Vec<String> =
            self.live.iter().filter(|(_, l)| l.connection.is_some()).map(|(id, _)| id.clone()).collect();

        // Connections whose engine can give an object's CREATE script.
        let scriptable: Vec<String> = self
            .live
            .iter()
            .filter(|(_, l)| l.connection.as_ref().is_some_and(|c| c.driver.capabilities().has_ddl))
            .map(|(id, _)| id.clone())
            .collect();

        // The engine and state behind every connection and database row.
        let states: HashMap<String, (Engine, State)> = nodes
            .values()
            .filter_map(|node| match node {
                Node::Connection(id) | Node::Database { connection: id, .. } => {
                    Some((id.clone(), (self.profile(id)?.engine, self.state(id))))
                }
                _ => None,
            })
            .collect();
        let contrast = self.system.contrast.is_some();
        let busy: Vec<String> = self.live.iter().filter(|(_, l)| l.busy).map(|(id, _)| id.clone()).collect();

        let rows = {
            let (nodes, shell, connected) = (nodes.clone(), shell.clone(), connected.clone());
            move |ix: usize, entry: &tree::TreeEntry, _: bool, _: &mut Window, cx: &mut App| {
                let item = entry.item();
                let id = item.id.to_string();
                let node = nodes.get(&id).cloned();
                let name = match &node {
                    Some(Node::Connection(id)) if connected.contains(id) => "database-zap",
                    Some(Node::Connection(_)) => "server",
                    Some(Node::Database { connection, .. }) if connected.contains(connection) => "database-zap",
                    Some(Node::Database { .. }) => "database",
                    Some(Node::Object { object, .. }) => match object.kind {
                        ObjectKind::Table => "table",
                        ObjectKind::View => "eye",
                        ObjectKind::Routine => "square-function",
                        _ => "list-ordered",
                    },
                    Some(Node::Column { .. }) => "columns-2",
                    Some(Node::Part { .. }) => "key-round",
                    _ => "folder",
                };
                let chevron = entry
                    .is_folder()
                    .then(|| icon(if entry.is_expanded() { "chevron-down" } else { "chevron-right" }).xsmall());
                let shell = shell.clone();
                let row = match &node {
                    Some(Node::Connection(id) | Node::Database { connection: id, .. }) => states.get(id),
                    _ => None,
                }
                .copied();
                let inactive = row.is_some_and(|(_, state)| state != State::Active);
                let dot = row.map(|(_, state)| {
                    let theme = cx.theme();
                    let dot = div().size_2().flex_none().rounded_full();
                    match state {
                        State::Active => dot.bg(theme.success),
                        State::Connecting => dot.bg(theme.warning),
                        State::Failed => dot.bg(theme.danger),
                        State::Inactive => dot.border_1().border_color(theme.muted_foreground),
                    }
                });
                // Connections are opened and closed where they are listed.
                let power = match &node {
                    Some(Node::Connection(id)) => {
                        let off = row.is_none_or(|(_, s)| matches!(s, State::Inactive | State::Failed));
                        let (id, shell) = (id.clone(), shell.clone());
                        Some(
                            Button::new(SharedString::from(format!("power-{id}")))
                                .icon(icon(if off { "plug" } else { "unplug" }))
                                .ghost()
                                .xsmall()
                                .tooltip(if off { "Connect" } else { "Disconnect" })
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    let act = if off { Act::Connect(id.clone()) } else { Act::Disconnect(id.clone()) };
                                    shell.update(cx, |this, cx| this.run_act(act, window, cx));
                                }),
                        )
                    }
                    _ => None,
                };
                let mark = row.map(|(engine, state)| {
                    let id = SharedString::from(format!("engine-{id}"));
                    badge(id, engine, state == State::Active, contrast, cx)
                });
                ListItem::new(ix)
                    .py_0()
                    .pr(px(16.))
                    .h(px(28.))
                    .pl(px(entry.depth() as f32 * 14. + 4.))
                    .child(
                        h_flex()
                            .gap_1()
                            .w_full()
                            .text_sm()
                            .child(div().w_3().flex_none().children(chevron))
                            .child(icon(name).xsmall().text_color(if inactive {
                                cx.theme().muted_foreground
                            } else {
                                cx.theme().primary
                            }))
                            .children(dot)
                            .children(colors.get(&id).map(|c| div().size_2().flex_none().rounded_full().bg(rgb(*c))))
                            .child(
                                div()
                                    .truncate()
                                    .when(inactive, |d| d.text_color(cx.theme().muted_foreground))
                                    .child(item.label.clone()),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(120.))
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(details.get(&id).cloned().unwrap_or_default()),
                            )
                            .children(power)
                            .children(mark),
                    )
                    .on_click(move |event: &ClickEvent, window, cx| {
                        let double = event.click_count() == 2;
                        let act = match &node {
                            Some(Node::Connection(id)) => Some(Act::Connect(id.clone())),
                            Some(Node::Database { connection, access: true }) => Some(Act::Connect(connection.clone())),
                            // A table opens as data that can be edited; a view can only be read.
                            Some(Node::Object { connection, object }) if double && object.kind == ObjectKind::Table => {
                                let schema = object.schema.clone().unwrap_or_default();
                                Some(Act::Tool(Tool::Data, connection.clone(), schema, object.name.clone()))
                            }
                            Some(Node::Object { connection, object }) if double && is_relation(object.kind) => {
                                Some(Act::SelectTop(connection.clone(), object.clone()))
                            }
                            Some(Node::Object { connection, object }) => {
                                Some(Act::Inspect(connection.clone(), object.clone()))
                            }
                            Some(Node::Column { connection, table, .. } | Node::Part { connection, table, .. }) => {
                                Some(Act::Inspect(connection.clone(), table.clone()))
                            }
                            _ => None,
                        };
                        if let Some(act) = act {
                            shell.update(cx, |this, cx| this.run_act(act, window, cx));
                        }
                    })
            }
        };

        // What each open connection offers for a schema, and the schema its own menu means.
        let schema_tools: HashMap<String, Vec<(&'static str, Tool)>> =
            connected.iter().filter_map(|id| Some((id.clone(), self.schema_tools(id)?))).collect();
        let defaults: HashMap<String, String> =
            connected.iter().filter_map(|id| Some((id.clone(), self.default_schema(id)?))).collect();
        let menu_shell = shell.clone();
        // What may be changed, per connection: engine and whether it writes.
        let writable: HashMap<String, Dialect> = connected
            .iter()
            .filter_map(|id| Some((id.clone(), self.profile(id).filter(|p| !p.read_only)?.engine.dialect())))
            .collect();
        let procedures: HashSet<(String, String, String)> = self
            .live
            .iter()
            .flat_map(|(id, l)| {
                l.catalog.schemas.iter().flat_map(move |s| {
                    s.routines.iter().filter(|r| !r.function).map(move |r| (id.clone(), s.name.clone(), r.name.clone()))
                })
            })
            .collect();
        let objects = tree::tree(&self.tree, rows).context_menu(move |_, entry, mut menu, _, cx| {
            let id = entry.item().id.to_string();
            let mut entries: Vec<(&'static str, Act)> = Vec::new();
            match nodes.get(&id) {
                Some(Node::Connection(id) | Node::Database { connection: id, access: true }) => {
                    if connected.contains(id) {
                        entries.push(("New query", Act::NewQuery(Some(id.clone()))));
                        entries.push(("Refresh", Act::Refresh(id.clone())));
                        entries.push(("Disconnect", Act::Disconnect(id.clone())));
                        if let (Some(found), Some(schema)) = (schema_tools.get(id), defaults.get(id)) {
                            entries.extend(found.iter().map(|(label, tool)| {
                                let whole = matches!(tool, Tool::Import | Tool::Export);
                                let schema = if whole { String::new() } else { schema.clone() };
                                (*label, Act::Tool(*tool, id.clone(), schema, String::new()))
                            }));
                        }
                    } else if busy.contains(id) {
                        entries.push(("Cancel connecting", Act::Disconnect(id.clone())));
                    } else {
                        entries.push(("Connect", Act::Connect(id.clone())));
                    }
                    entries.push(("Edit connection", Act::Edit(id.clone())));
                }
                Some(Node::Object { connection, object }) => {
                    let id = connection.clone();
                    if is_relation(object.kind) {
                        entries.push(("Select top 1000", Act::SelectTop(id.clone(), object.clone())));
                    }
                    if object.kind == ObjectKind::Table {
                        let (schema, name) = (object.schema.clone().unwrap_or_default(), object.name.clone());
                        entries.push(("Edit data", Act::Tool(Tool::Data, id.clone(), schema.clone(), name.clone())));
                        entries
                            .push(("Design table", Act::Tool(Tool::Design, id.clone(), schema.clone(), name.clone())));
                        entries.push(("Show in diagram", Act::Tool(Tool::Diagram, id.clone(), schema, name)));
                    }
                    let editable = match object.kind {
                        ObjectKind::View => Some(Kind::View),
                        ObjectKind::Routine => Some(Kind::Routine),
                        _ => None,
                    };
                    if let Some(kind) = editable {
                        let (schema, name) = (object.schema.clone().unwrap_or_default(), object.name.clone());
                        entries.push(("Edit definition", Act::Tool(Tool::Object(kind), id.clone(), schema, name)));
                    }
                    if object.kind == ObjectKind::Table {
                        let (schema, name) = (object.schema.clone().unwrap_or_default(), object.name.clone());
                        entries.push(("Import data…", Act::Tool(Tool::Import, id.clone(), schema, name)));
                    }
                    if scriptable.contains(&id) {
                        entries.push(("Script as CREATE", Act::Ddl(id, object.clone())));
                    }
                }
                Some(Node::Schema { connection, name, loaded: false }) => {
                    entries.push(("Load", Act::LoadSchema(connection.clone(), name.clone())));
                    // The wizards read what they need themselves.
                    for (label, tool) in [("Import data…", Tool::Import), ("Export data…", Tool::Export)] {
                        entries.push((label, Act::Tool(tool, connection.clone(), name.clone(), String::new())));
                    }
                }
                Some(Node::Schema { connection, name, loaded: true }) => {
                    if let Some(found) = schema_tools.get(connection) {
                        entries.extend(found.iter().map(|(label, tool)| {
                            (*label, Act::Tool(*tool, connection.clone(), name.clone(), String::new()))
                        }));
                    }
                }
                _ => {}
            }
            match nodes.get(&id) {
                Some(Node::Column { name, .. } | Node::Part { name, .. }) => {
                    entries.push(("Copy name", Act::Copy(name.clone())));
                }
                Some(Node::Object { connection, object }) => {
                    entries.push(("Copy name", Act::Copy(object.name.clone())));
                    if is_relation(object.kind) {
                        let export = if object.kind == ObjectKind::Table {
                            let schema = object.schema.clone().unwrap_or_default();
                            Act::Tool(Tool::Export, connection.clone(), schema, object.name.clone())
                        } else {
                            Act::Export(connection.clone(), object.clone())
                        };
                        entries.push(("Export data…", export));
                        entries.push(("Script as DROP", Act::ScriptDrop(connection.clone(), object.clone())));
                    }
                }
                _ => {}
            }
            let change = |connection: &String, action, object, schema: Option<String>, name: &str| {
                Act::Change(Change { connection: connection.clone(), action, object, schema, name: name.to_owned() })
            };
            match nodes.get(&id) {
                Some(Node::Connection(id)) => {
                    if let Some(&d) = writable.get(id) {
                        if matches!(d, Dialect::Postgres | Dialect::Redshift | Dialect::MsSql | Dialect::DuckDb) {
                            entries.push(("New schema…", change(id, Action::Create, Object::Schema, None, "")));
                        }
                        if !matches!(d, Dialect::Sqlite | Dialect::DuckDb | Dialect::Oracle | Dialect::Ansi) {
                            entries.push(("New database…", change(id, Action::Create, Object::Database, None, "")));
                        }
                    }
                }
                Some(Node::Database { connection, access: true }) => {
                    // A database can only be dropped from a session in another one.
                    if let (base, Some(name)) = objects::split(connection)
                        && writable.contains_key(base)
                    {
                        let base = base.to_owned();
                        entries.push(("Drop database…", change(&base, Action::Drop, Object::Database, None, name)));
                    }
                }
                Some(Node::Schema { connection, name, .. }) if writable.contains_key(connection) => {
                    // In MySQL a schema is a database.
                    let object = if writable[connection] == Dialect::MySql { Object::Database } else { Object::Schema };
                    if writable[connection] != Dialect::Sqlite {
                        entries.push(("Drop schema…", change(connection, Action::Drop, object, None, name)));
                    }
                }
                Some(Node::Object { connection, object }) if writable.contains_key(connection) => {
                    let schema = object.schema.clone().unwrap_or_default();
                    let kind = match object.kind {
                        ObjectKind::Table => Some(Object::Table),
                        ObjectKind::View => Some(Object::View),
                        ObjectKind::Sequence => Some(Object::Sequence),
                        ObjectKind::Routine => {
                            let key = (connection.clone(), schema, object.name.clone());
                            Some(if procedures.contains(&key) { Object::Procedure } else { Object::Function })
                        }
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        let entry = |action| change(connection, action, kind, object.schema.clone(), &object.name);
                        if matches!(kind, Object::Table | Object::View | Object::Sequence) {
                            entries.push(("Rename…", entry(Action::Rename)));
                        }
                        if kind == Object::Table {
                            entries.push(("Truncate…", entry(Action::Truncate)));
                        }
                        entries.push(("Drop…", entry(Action::Drop)));
                    }
                }
                _ => {}
            }
            // What removes things stays at the bottom however often it is used.
            let (removing, rest): (Vec<_>, Vec<_>) =
                entries.into_iter().partition(|(label, _)| label.starts_with("Drop") || label.starts_with("Truncate"));
            let ordered = menus::arrange(rest, |e| e.0, cx);
            let separate = !removing.is_empty() && !ordered.is_empty();
            let removing = menus::arrange(removing, |e| e.0, cx);
            let item = |(label, act): (&'static str, Act)| {
                let shell = menu_shell.clone();
                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    menus::used(label, cx);
                    let act = act.clone();
                    shell.update(cx, |this, cx| this.run_act(act, window, cx));
                })
            };
            for entry in ordered {
                menu = menu.item(item(entry));
            }
            if separate {
                menu = menu.separator();
            }
            for entry in removing {
                menu = menu.item(item(entry));
            }
            menu
        });

        let item = |id: &'static str, label: &'static str, name: &str, selected: bool, cx: &App| {
            h_flex()
                .id(id)
                .h(px(32.))
                .px_2()
                .gap_2()
                .flex_none()
                .rounded(px(6.))
                .cursor_pointer()
                .when(selected, |d| d.bg(cx.theme().sidebar_accent))
                .hover(|d| d.bg(cx.theme().sidebar_accent))
                .child(icon(name).small())
                .child(label)
        };
        v_flex()
            .size_full()
            .p_2()
            .gap_1()
            .bg(cx.theme().sidebar)
            .child(
                item("home", "Home", "house", self.active == 0, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.show_tab(0, window, cx))),
            )
            .child(
                h_flex()
                    .pt_2()
                    .px_1()
                    .justify_between()
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("CONNECTIONS"))
                    .child(div().flex_1())
                    .child(
                        Button::new("auto-collapse")
                            .icon(icon("chevrons-down-up"))
                            .ghost()
                            .xsmall()
                            .selected(self.settings.auto_collapse)
                            .tooltip("Auto-collapse: opening a connection or database closes the others")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.change_settings(cx, |s| s.auto_collapse = !s.auto_collapse);
                                if this.settings.auto_collapse {
                                    // The one in use stays open.
                                    let keep = this.current_connection(cx);
                                    this.collapse_others(keep.as_deref(), cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("add-connection")
                            .icon(icon("plus"))
                            .ghost()
                            .xsmall()
                            .tooltip("New connection")
                            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
                    ),
            )
            .child(Input::new(&self.filter).small().cleanable(true))
            // The tree reaches the panel's edge, so that its scrollbar sits there.
            .child(div().flex_1().min_h_0().mr(px(-8.)).child(objects))
            .child(
                item("settings", "Settings", "settings", false, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
            )
    }

    fn home(&self, cx: &mut Context<Self>) -> AnyElement {
        // Buttons, so that Tab reaches them and a screen reader names them.
        let card = |id: SharedString, name: String, cx: &App| {
            Button::new(ElementId::Name(id))
                .accessibility_label(name)
                .ghost()
                .w(px(240.))
                .h(px(116.))
                .p_3()
                .rounded(px(8.))
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .cursor_pointer()
        };
        let body = || v_flex().size_full().gap_1();
        let muted = cx.theme().muted_foreground;
        // Recently used first, the rest in the order they were added.
        let mut ordered: Vec<&ConnectionProfile> = self.store.connections.iter().collect();
        let recent = &self.recent.connections;
        ordered.sort_by_key(|p| recent.iter().position(|id| *id == p.id).unwrap_or(recent.len()));
        let connections = ordered.into_iter().map(|profile| {
            let id = profile.id.clone();
            let place = match &profile.target {
                Target::File { path } => path.display().to_string(),
                Target::Host(h) => format!("{}:{}", h.host, h.port),
                Target::Http(h) => {
                    Some(h.url.clone()).filter(|u| !u.is_empty()).or_else(|| h.account.clone()).unwrap_or_default()
                }
                Target::Odbc { .. } => "ODBC".into(),
            };
            let state = match self.live.get(&id) {
                Some(l) if l.busy => "Connecting…",
                Some(l) if l.connection.is_some() => "Connected",
                Some(l) if l.error.is_some() => "Failed",
                _ => "Not connected",
            };
            let engine =
                format!("{}{}", profile.engine.name(), if profile.engine.is_untested() { " (untested)" } else { "" });
            let spoken = format!("{}, {engine}, {state}", profile.name);
            let content = body()
                .child(
                    h_flex()
                        .gap_2()
                        .child(badge(
                            SharedString::from(format!("home-engine-{id}")),
                            profile.engine,
                            state == "Connected",
                            self.system.contrast.is_some(),
                            cx,
                        ))
                        .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(profile.name.clone()))
                        .children(color_of(profile.color.as_deref()).map(|c| div().size_2().rounded_full().bg(rgb(c)))),
                )
                .child(div().flex_none().text_xs().text_color(muted).child(engine))
                .child(div().flex_none().text_xs().text_color(muted).truncate().child(place))
                .child(div().flex_none().text_xs().child(state));
            card(format!("card-{id}").into(), spoken, cx).child(content).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.connect(id.clone(), cx);
                    this.new_query(Some(id.clone()), String::new(), window, cx);
                },
            ))
        });
        let new = card("card-new".into(), "New connection".into(), cx)
            .child(
                body()
                    .items_center()
                    .justify_center()
                    .child(icon("plus").text_color(cx.theme().primary))
                    .child(div().text_sm().child("New connection")),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx)));
        let cards = h_flex().flex_wrap().gap_3().children(connections.collect::<Vec<_>>()).child(new);

        let databases = self.databases();
        let largest = databases.iter().filter_map(|d| d.bytes).max().unwrap_or(1).max(1);
        let databases = h_flex().flex_wrap().gap_3().children(databases.into_iter().map(|database| {
            let share = database.bytes.map_or(0., |b| (b as f32 / largest as f32).max(0.02));
            let size = database.bytes.map_or_else(|| "size not reported".into(), bytes_text);
            let mut counts = format!("{} tables", database.tables);
            if let Some(rows) = database.rows {
                counts.push_str(&format!("  ·  about {rows} rows"));
            }
            let id = database.connection.clone();
            let spoken = format!("New query on {}, {counts}, {size}", database.name);
            let content = body()
                .child(
                    h_flex()
                        .gap_2()
                        .child(icon("database-zap").small().text_color(cx.theme().primary))
                        .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(database.name)),
                )
                .child(div().flex_none().text_xs().text_color(muted).child(counts))
                .child(
                    div()
                        .flex_none()
                        .h(px(4.))
                        .w_full()
                        .rounded_full()
                        .bg(cx.theme().border)
                        .child(div().h_full().rounded_full().bg(cx.theme().primary).w(relative(share))),
                )
                .child(div().flex_none().text_xs().text_color(muted).child(size));
            card(format!("db-{id}").into(), spoken, cx).child(content).on_click(
                cx.listener(move |this, _, window, cx| this.new_query(Some(id.clone()), String::new(), window, cx)),
            )
        }));

        let row = |id: ElementId, cx: &App| {
            let hover = cx.theme().list_hover;
            div().id(id).px_2().py_1().rounded(px(6.)).text_sm().truncate().cursor_pointer().hover(move |d| d.bg(hover))
        };
        let tables = self.recent.tables.iter().enumerate().filter_map(|(i, table)| {
            let connection = self.profile(&table.connection)?;
            let place = table.schema.as_ref().map_or(table.name.clone(), |s| format!("{s}.{}", table.name));
            let table = table.clone();
            Some(
                row(("recent-table", i).into(), cx)
                    .child(format!("{place}  ·  {}", connection.name))
                    .on_click(cx.listener(move |this, _, window, cx| this.open_table(table.clone(), window, cx))),
            )
        });
        let tables: Vec<_> = tables.collect();
        let queries = self.history.recent(8).into_iter().enumerate().map(|(i, run)| {
            let sql = run.sql.clone();
            let line: String = sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
            row(("recent", i).into(), cx)
                .font_family(cx.theme().mono_font_family.clone())
                .child(line)
                .on_click(cx.listener(move |this, _, window, cx| this.new_query(None, sql.clone(), window, cx)))
        });
        let section = |title: &'static str| div().font_weight(FontWeight::SEMIBOLD).child(title);
        let connected = self.live.values().any(|l| l.connection.is_some());
        div()
            .id("home")
            .size_full()
            .p_6()
            .child(
                v_flex()
                    .gap_4()
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Entity DBMS"))
                    .child(section("Connections"))
                    .child(cards)
                    .when(connected, |home| home.child(section("Databases")).child(databases))
                    .when(!tables.is_empty(), |home| {
                        home.child(section("Recent tables")).child(v_flex().children(tables))
                    })
                    .when(!self.history.entries.is_empty(), |home| {
                        home.child(section("Recent queries")).child(v_flex().children(queries.collect::<Vec<_>>()))
                    }),
            )
            .overflow_y_scrollbar()
            .into_any_element()
    }

    /// What the Home page tells about each open connection.
    fn databases(&self) -> Vec<Database> {
        let open = self.store.connections.iter().filter_map(|p| Some((p, self.live.get(&p.id)?)));
        open.filter(|(_, l)| l.connection.is_some())
            .map(|(profile, live)| {
                let tables: Vec<&Table> = live.catalog.schemas.iter().flat_map(|s| &s.tables).collect();
                let sizes: Vec<u64> = tables.iter().filter_map(|t| t.size_bytes).collect();
                let file = live.file_bytes;
                let rows: Vec<u64> = tables.iter().filter_map(|t| t.row_estimate).collect();
                Database {
                    connection: profile.id.clone(),
                    name: profile.name.clone(),
                    tables: tables.len(),
                    rows: (!rows.is_empty()).then(|| rows.iter().sum()),
                    bytes: (!sizes.is_empty()).then(|| sizes.iter().sum()).or(file),
                }
            })
            .collect()
    }

    fn about(&self, cx: &mut Context<Self>) -> AnyElement {
        const REPOSITORY: &str = "https://github.com/TabishAliMughal/Entity-DBMS_utility";
        let line = |label: &'static str, value: String| {
            h_flex().gap_3().child(div().w(px(90.)).text_color(cx.theme().muted_foreground).child(label)).child(value)
        };
        let link = |id: &'static str, label: &'static str, url: String| {
            Button::new(id).label(label).outline().small().on_click(move |_, _, cx| cx.open_url(&url))
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .text_sm()
            .child(img(app_image()).size(px(64.)))
            .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child(crate::NAME))
            .child(
                v_flex()
                    .gap_1()
                    .child(line("Version", env!("CARGO_PKG_VERSION").into()))
                    .child(line("Publisher", "Entity Corporation".into()))
                    .child(line("Licence", "MIT, Copyright (c) 2026 Entity Corporation".into())),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(link("repository", "Source code", REPOSITORY.into()))
                    .child(link("releases", "Releases", format!("{REPOSITORY}/releases")))
                    .child(
                        Button::new("check-update")
                            .label("Check for updates")
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.check_update(cx))),
                    ),
            )
            .overflow_y_scrollbar()
            .into_any_element()
    }

    fn open_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|t| matches!(t.kind, TabKind::About)) {
            Some(index) => self.activate(index),
            None => {
                self.tabs.push(TabState { title: "About".into(), kind: TabKind::About, _events: Vec::new() });
                self.active = self.tabs.len() - 1;
            }
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Opens or saves a script, from the File menu; opening needs a query tab and makes one.
    fn script(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.tabs[self.active].kind, TabKind::Query(_)) {
            if !open {
                return;
            }
            self.new_query(None, String::new(), window, cx);
        }
        if let TabKind::Query(query) = &self.tabs[self.active].kind {
            query.clone().update(cx, |query, cx| {
                if open {
                    query.open_script(window, cx);
                } else {
                    query.save_script(cx);
                }
            });
        }
    }

    fn file_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shell = cx.entity();
        let query = matches!(self.tabs[self.active].kind, TabKind::Query(_));
        Button::new("file-menu").label("File").ghost().small().dropdown_caret(true).dropdown_menu(move |menu, _, _| {
            let item = |label: &'static str, run: fn(&mut Shell, &mut Window, &mut Context<Shell>)| {
                let shell = shell.clone();
                PopupMenuItem::new(label)
                    .on_click(move |_, window, cx| shell.update(cx, |this, cx| run(this, window, cx)))
            };
            menu.item(item("New query    Ctrl+T", |t, w, cx| t.new_query(None, String::new(), w, cx)))
                .item(item("Open script…    Ctrl+O", |t, w, cx| t.script(true, w, cx)))
                .item(item("Save script    Ctrl+S", |t, w, cx| t.script(false, w, cx)).disabled(!query))
                .separator()
                .item(item("Import data…", |t, w, cx| t.open_wizard(Tool::Import, w, cx)))
                .item(item("Export data…", |t, w, cx| t.open_wizard(Tool::Export, w, cx)))
                .separator()
                .item(item("Settings    Ctrl+,", |t, _, cx| t.open_settings(cx)))
                .item(item("Command palette    Ctrl+K", |t, w, cx| t.open_palette(w, cx)))
                .item(item("About", |t, w, cx| t.open_about(w, cx)))
                .separator()
                .item(item("Exit", |t, w, cx| {
                    t.save_session(cx);
                    if t.ask_transactions(None, Then::Quit, w, cx) {
                        w.remove_window();
                    }
                }))
        })
    }

    /// The connections and databases a query tab can switch between, and what edits its results.
    fn targets(&self, id: Option<&str>) -> Targets {
        let connections = self.store.connections.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
        let Some(id) = id else { return Targets { connections, ..Targets::default() } };
        let (base, other) = objects::split(id);
        let ctx = self.tool_ctx(id);
        let database = self.live.get(id).map(|l| l.database.clone()).filter(|d| !d.is_empty());
        let database = database.or_else(|| other.map(str::to_owned)).unwrap_or_default();
        let mut databases = Vec::new();
        if let Some(live) = self.live.get(base).filter(|l| l.connection.is_some()) {
            let names: Vec<String> = if !live.databases.is_empty() {
                live.databases.iter().filter(|d| d.1).map(|d| d.0.clone()).collect()
            } else if self.profile(base).is_some_and(|p| p.engine.dialect() == Dialect::MySql) {
                let mut names: Vec<String> = live.catalog.schemas.iter().map(|s| s.name.clone()).collect();
                names.extend(live.unloaded.iter().cloned());
                names.sort();
                names
            } else {
                Vec::new()
            };
            databases.extend(names.into_iter().map(|name| {
                let own = name == live.database;
                let id = if own { base.to_owned() } else { format!("{base}{}{name}", objects::DATABASE) };
                (id, name)
            }));
        }
        Targets { ctx, connections, databases, database }
    }

    fn settings_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let row = |title: &'static str, description: &'static str, control: AnyElement, cx: &App| {
            h_flex()
                .flex_wrap()
                .gap_3()
                .p_4()
                .rounded(px(8.))
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .child(
                    v_flex()
                        // Narrower than this, the control goes below the text; narrower still, the text shrinks.
                        .flex_grow(1.)
                        .flex_basis(px(240.))
                        .min_w_0()
                        .child(title)
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(description)),
                )
                .child(div().flex().max_w_full().min_w_0().child(control))
        };
        let toggle = |id: &'static str, on: bool, change: fn(&mut Settings), cx: &mut Context<Self>| {
            Switch::new(id)
                .checked(on)
                .label(if on { "On" } else { "Off" })
                .on_click(cx.listener(move |this, _, _, cx| this.change_settings(cx, change)))
                .into_any_element()
        };
        let dark = toggle("dark", self.settings.dark, |s| s.dark = !s.dark, cx);
        let history = toggle("history", self.settings.history, |s| s.history = !s.history, cx);
        let mica = toggle("mica", self.settings.mica, |s| s.mica = !s.mica, cx);
        let swatch = |id: usize, color: Option<u32>, selected: bool, cx: &mut Context<Self>| {
            let label = color.map_or("Accent colour".into(), |c| format!("Accent colour #{c:06x}"));
            Button::new(("accent", id))
                .accessibility_label(label)
                .aria_selected(selected)
                .ghost()
                .size_5()
                .rounded(px(10.))
                .border_2()
                .border_color(if selected { cx.theme().foreground } else { cx.theme().border })
                .when_some(color, |d, c| d.bg(rgb(c)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let value = color.map(|c| format!("#{c:06x}"));
                    this.accent.update(cx, |input, cx| input.set_value(value.clone().unwrap_or_default(), window, cx));
                    this.change_settings(cx, |s| s.accent = value);
                }))
        };
        let services = toggle("services", self.settings.services, |s| s.services = !s.services, cx);
        let logs = Button::new("logs")
            .label("Open logs folder")
            .outline()
            .small()
            .on_click(|_, _, cx| {
                let folder = data::log_dir();
                // Explorer does nothing with a folder that is not there.
                if std::fs::create_dir_all(&folder).is_ok() {
                    cx.open_with_system(&folder);
                }
            })
            .into_any_element();
        let chosen = self.settings.accent.as_deref().and_then(theme::parse_accent);
        let swatches: Vec<_> = theme::ACCENTS
            .iter()
            .enumerate()
            .map(|(i, &color)| swatch(i + 1, Some(color), chosen == Some(color), cx))
            .collect();
        let accent = h_flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .child(
                Button::new("accent-windows")
                    .label("Windows colour")
                    .outline()
                    .small()
                    .selected(self.settings.accent.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.accent.update(cx, |input, cx| input.set_value("", window, cx));
                        this.change_settings(cx, |s| s.accent = None);
                    })),
            )
            .children(swatches)
            .child(div().w(px(110.)).child(Input::new(&self.accent).small()))
            .into_any_element();
        let limits = h_flex()
            .flex_wrap()
            .gap_1()
            .children(LIMITS.map(|limit| {
                Button::new(("limit", limit))
                    .label(limit_name(limit))
                    .outline()
                    .small()
                    .selected(self.settings.row_limit == limit)
                    .on_click(cx.listener(move |this, _, _, cx| this.change_settings(cx, |s| s.row_limit = limit)))
            }))
            .into_any_element();
        let days = h_flex()
            .flex_wrap()
            .gap_1()
            .children(data::HISTORY_DAYS.map(|days| {
                let label = if days == 0 { "For ever".to_owned() } else { format!("{days} days") };
                Button::new(("days", days as usize))
                    .label(label)
                    .outline()
                    .small()
                    .selected(self.settings.history_days == days)
                    .on_click(cx.listener(move |this, _, _, cx| this.change_settings(cx, |s| s.history_days = days)))
            }))
            .into_any_element();
        div()
            .id("settings")
            .size_full()
            .p_6()
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .max_w(px(720.))
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                    .child(row("Dark theme", "Off uses the light theme.", dark, cx))
                    .child(row(
                        "Mica background",
                        "Desktop tint on the window frame. Off while Windows transparency effects or high contrast ask.",
                        mica,
                        cx,
                    ))
                    .child(row("Accent colour", "Selection, icons and primary buttons.", accent, cx))
                    .child(row("Row limit", "Rows kept of a statement that has no LIMIT of its own.", limits, cx))
                    .child(row(
                        "Oracle client folder",
                        "Instant Client; empty uses the app folder, then PATH. Restart after a successful load.",
                        div().w(px(260.)).max_w_full().child(Input::new(&self.oracle_client).small()).into_any_element(),
                        cx,
                    ))
                    .child(row("Query history", "Keeps the text of statements that ran.", history, cx))
                    .child(row(
                        "Keep history for",
                        "Older statements are removed when the app starts and once a day.",
                        days,
                        cx,
                    ))
                    .child(row(
                        "Service control",
                        "Start and stop this computer's database services from Administration.",
                        services,
                        cx,
                    ))
                    .child(self.menu_settings(cx))
                    .child(row(
                        "Logs",
                        "Window messages and crashes. No passwords; an error may quote a name or a value.",
                        logs,
                        cx,
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("Data folder: {}", data::dir().display())),
                    ),
            )
            .overflow_y_scrollbar()
            .into_any_element()
    }

    /// Puts `label` into, or takes it out of, the pinned or hidden set.
    fn toggle_menu_entry(
        set: fn(&mut Menus) -> &mut std::collections::BTreeSet<String>,
        label: &'static str,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) {
        move |_, _, cx| {
            menus::change(cx, |m| {
                let set = set(m);
                if !set.remove(label) {
                    set.insert(label.to_owned());
                }
            });
            cx.refresh_windows();
        }
    }

    fn menu_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let menus = cx.global::<Menus>();
        let by_use = menus.by_use;
        let entries: Vec<(&'static str, u32, bool, bool)> = MENU_ENTRIES
            .iter()
            .map(|&label| {
                let used = menus.used.get(label).copied().unwrap_or(0);
                (label, used, menus.pinned.contains(label), menus.hidden.contains(label))
            })
            .collect();
        let rows: Vec<_> = entries
            .into_iter()
            .map(|(label, used, pinned, hidden)| {
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(div().w(px(180.)).text_sm().child(label))
                    .child(div().w(px(70.)).text_xs().child(format!("{used} uses")))
                    .child(
                        Button::new(SharedString::from(format!("pin-{label}")))
                            .label("Pin")
                            .outline()
                            .xsmall()
                            .selected(pinned)
                            .on_click(Self::toggle_menu_entry(|m| &mut m.pinned, label)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("hide-{label}")))
                            .label("Hide")
                            .outline()
                            .xsmall()
                            .selected(hidden)
                            .on_click(Self::toggle_menu_entry(|m| &mut m.hidden, label)),
                    )
            })
            .collect();
        v_flex()
            .gap_2()
            .p_4()
            .rounded(px(8.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted)
            .child("Right-click menus")
            .child(
                h_flex()
                    .gap_3()
                    .child(Switch::new("by-use").checked(by_use).label("Most used first").on_click(cx.listener(
                        |_, _, _, cx| {
                            menus::change(cx, |m| m.by_use = !m.by_use);
                            cx.notify();
                        },
                    )))
                    .child(Button::new("reset-menus").label("Reset").outline().xsmall().on_click(cx.listener(
                        |_, _, _, cx| {
                            menus::change(cx, |m| *m = Menus::default());
                            cx.notify();
                        },
                    ))),
            )
            .children(rows)
    }

    fn inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let title = |text: String| div().font_weight(FontWeight::SEMIBOLD).child(text);
        let mut body = v_flex().gap_3().p_3().text_sm();
        let selected = match &self.tabs[self.active].kind {
            TabKind::Query(query) => {
                let selected = query.read(cx).selected.as_ref();
                selected.map(|s| (s.column.clone(), s.data_type.clone(), s.value.clone(), s.bytes.clone()))
            }
            _ => None,
        };
        let has_cell = selected.is_some();
        if let Some((column, data_type, value, bytes)) = selected {
            // Long values are cut so that the panel stays fast.
            let text = value.as_ref().map(|v| v.chars().take(20_000).collect::<String>());
            let copy = value.clone().unwrap_or_default();
            body = body
                .child(title(column))
                .child(div().text_xs().text_color(muted).child(data_type))
                .child(Button::new("copy-value").label("Copy value").outline().xsmall().on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                }))
                .children(value.clone().map(|value| {
                    let content = bytes.clone().unwrap_or_else(|| Arc::new(value.into_bytes()));
                    Button::new("save-value").label("Save to file…").outline().xsmall().on_click(move |_, _, cx| {
                        let chosen = cx.prompt_for_new_path(&home(), Some("value"));
                        let content = content.clone();
                        let task = cx.background_spawn(async move {
                            let Ok(Ok(Some(path))) = chosen.await else { return Ok(()) };
                            std::fs::write(path, content.as_slice())
                        });
                        task.detach_and_log_err(cx);
                    })
                }))
                .children(bytes.and_then(|bytes| {
                    let format = image_format(&bytes)?;
                    let image = Arc::new(Image::from_bytes(format, bytes.to_vec()));
                    Some(img(image).max_w_full().max_h(px(320.)))
                }))
                .child(div().font_family(mono.clone()).child(text.unwrap_or_else(|| "NULL".into())));
        }
        if let Some(inspected) = &self.inspected {
            body = body.child(title(inspected.object.name.clone()));
            if let Some(table) = self.table_of(&inspected.connection, &inspected.object) {
                for (section, lines) in objects::describe(table) {
                    body = body.child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted).child(section))
                            .children(lines.into_iter().map(|line| div().child(line))),
                    );
                }
            }
            if let Some(ddl) = &inspected.ddl {
                let copy = ddl.clone();
                body = body
                    .child(Button::new("copy-ddl").label("Copy DDL").outline().xsmall().on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    }))
                    .child(div().font_family(mono).text_xs().child(ddl.clone()));
            }
        } else if !has_cell {
            body = body.child(div().text_color(muted).child("Select an object or a cell to see its details."));
        }
        let body = div().id("inspector").size_full().child(body).overflow_y_scrollbar();
        div().size_full().border_l_1().border_color(cx.theme().border).child(body)
    }

    fn content(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        match &self.tabs[index].kind {
            TabKind::Home => self.home(cx),
            TabKind::Query(query) => query.clone().into_any_element(),
            TabKind::Connection(form) => form.clone().into_any_element(),
            TabKind::Settings => self.settings_page(cx),
            TabKind::About => self.about(cx),
            TabKind::Tool { view, .. } => view.clone().into_any_element(),
        }
    }

    /// The rounded panel of one tab. With two, pressing in the other one makes it the active one.
    fn pane(&self, index: usize, split: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let border = if split && index == self.active { cx.theme().primary } else { cx.theme().border };
        let side = if split && (index == self.active) == self.on_right { "pane-right" } else { "pane-left" };
        div()
            .id(side)
            .size_full()
            .rounded(px(10.))
            .border_1()
            .border_color(border)
            .bg(cx.theme().colors.list)
            .overflow_hidden()
            .when(split, |pane| {
                pane.capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                    if this.active != index && index < this.tabs.len() {
                        this.activate(index);
                        // The keys leave the other pane now; a clicked control may take them next.
                        this.focus.focus(window, cx);
                        cx.defer_in(window, |this, window, cx| {
                            if this.focus.is_focused(window) {
                                this.show_tab(this.active, window, cx);
                            }
                        });
                        cx.notify();
                    }
                }))
            })
            .relative()
            .child(self.content(index, cx))
            .child(veil(("veil", index), cx))
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connection = self.current_connection(cx).and_then(|id| {
            let profile = self.profile(&id)?;
            let state = match self.live.get(&id) {
                Some(l) if l.busy => "connecting…".to_owned(),
                Some(l) if l.connection.is_some() => {
                    // PostgreSQL names itself in its version; the others give only a number.
                    let version: String = l.version.split(" (").next().unwrap_or_default().chars().take(48).collect();
                    let name = profile.engine.name();
                    if version.starts_with(name) { version } else { format!("{name} {version}") }
                }
                _ => "not connected".into(),
            };
            let database = self.live.get(&id).map(|l| l.database.as_str()).filter(|d| !d.is_empty());
            let name = database.map_or_else(|| profile.name.clone(), |d| format!("{} / {d}", profile.name));
            Some(format!("{name}  ·  {state}"))
        });
        let (status, transaction) = match &self.tabs[self.active].kind {
            TabKind::Query(query) => {
                let query = query.read(cx);
                (query.status.clone(), query.in_transaction())
            }
            _ => (String::new(), false),
        };
        h_flex()
            .h(px(26.))
            .flex_none()
            .px_3()
            .gap_4()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .bg(cx.theme().status_bar)
            .border_t_1()
            .border_color(cx.theme().status_bar_border)
            .child(connection.unwrap_or_else(|| "No connection".into()))
            .children(transaction.then(|| div().text_color(cx.theme().primary).child("Transaction open")))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(cx.theme().danger)
                    .child(self.message.replace(['\r', '\n'], " ")),
            )
            .child(status)
    }
}

/// A short cross-fade from the panel colour. It lies over the content, which keeps its element
/// ids and so its state, takes no clicks, and is gone for good once run. GPUI skips it when
/// Windows animations are off.
fn veil(id: impl Into<ElementId>, cx: &App) -> impl IntoElement {
    div().absolute().top_0().left_0().size_full().bg(cx.theme().colors.list).with_animation(
        id,
        Animation::new(FADE).with_easing(ease_out_quint()),
        |veil, t| veil.opacity(1. - t),
    )
}

/// Longest wait for a connection and its first object list.
const OPEN_TIMEOUT: Duration = Duration::from_secs(120);

const FADE: Duration = Duration::from_millis(160);

/// Adds the schemas of `found`, replacing those of the same name.
fn merge(catalog: &mut Catalog, found: Catalog) {
    for schema in found.schemas {
        match catalog.schemas.iter_mut().find(|s| s.name == schema.name) {
            Some(existing) => *existing = schema,
            None => catalog.schemas.push(schema),
        }
    }
    catalog.schemas.sort_by(|a, b| a.name.cmp(&b.name));
}

/// The kind of picture a binary value holds, by its first bytes.
fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some(ImageFormat::Png),
        [0xff, 0xd8, 0xff, ..] => Some(ImageFormat::Jpeg),
        [b'G', b'I', b'F', b'8', ..] => Some(ImageFormat::Gif),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(ImageFormat::Webp),
        _ => None,
    }
}

/// The title bar is small enough to need the logo's bold cut; `app.ico` holds both.
fn title_image() -> Arc<Image> {
    static ICON: std::sync::OnceLock<Arc<Image>> = std::sync::OnceLock::new();
    let load = || Arc::new(Image::from_bytes(ImageFormat::Png, include_bytes!("../resources/title.png").to_vec()));
    ICON.get_or_init(load).clone()
}

fn app_image() -> Arc<Image> {
    static ICON: std::sync::OnceLock<Arc<Image>> = std::sync::OnceLock::new();
    let load = || Arc::new(Image::from_bytes(ImageFormat::Ico, include_bytes!("../resources/app.ico").to_vec()));
    ICON.get_or_init(load).clone()
}

struct Database {
    connection: String,
    name: String,
    tables: usize,
    rows: Option<u64>,
    bytes: Option<u64>,
}

fn bytes_text(bytes: u64) -> String {
    match bytes {
        0..1_048_576 => format!("{:.0} KB", bytes as f64 / 1024.),
        1_048_576..1_073_741_824 => format!("{:.1} MB", bytes as f64 / 1_048_576.),
        _ => format!("{:.1} GB", bytes as f64 / 1_073_741_824.),
    }
}

fn apply_theme(settings: &Settings, system: &System, cx: &mut App) {
    let accent = settings.accent.as_deref().and_then(theme::parse_accent);
    theme::apply(settings.dark, accent, system.glass(settings.mica), system, cx);
}

fn is_relation(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Table | ObjectKind::View)
}

fn color_of(name: Option<&str>) -> Option<u32> {
    COLORS.iter().find(|c| Some(c.0) == name).map(|c| c.1)
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.revealed != self.active {
            self.revealed = self.active;
            self.tab_scroll.scroll_to_item(self.active);
        }
        let frame = (self.system.glass(self.settings.mica), cx.theme().mode.is_dark());
        if self.frame != Some(frame) {
            self.frame = Some(frame);
            let (glass, dark) = frame;
            window.set_background_appearance(if glass {
                WindowBackgroundAppearance::MicaBackdrop
            } else {
                WindowBackgroundAppearance::Opaque
            });
            if let Ok(handle) = HasWindowHandle::window_handle(window)
                && let RawWindowHandle::Win32(handle) = handle.as_raw()
            {
                system::set_dark_frame(handle.hwnd.get() as _, dark);
            }
        }
        self.arrived(window, cx);
        if self.message != self.logged {
            self.logged.clone_from(&self.message);
            if !self.message.is_empty() {
                data::log(&self.message);
            }
        }
        let main = match self.other.filter(|&i| i != self.active && i < self.tabs.len()) {
            None => self.pane(self.active, false, cx).into_any_element(),
            Some(other) => {
                let (left, right) = if self.on_right { (other, self.active) } else { (self.active, other) };
                h_resizable("split")
                    .child(resizable_panel().child(self.pane(left, true, cx)))
                    .child(resizable_panel().child(self.pane(right, true, cx)))
                    .into_any_element()
            }
        };
        let main = v_flex().size_full().px_1().child(self.tab_strip(cx)).child(div().flex_1().min_h_0().child(main));
        let shell = cx.entity();
        let body = h_resizable("body")
            .on_resize(move |state, _, cx| {
                let sizes = state.read(cx).sizes().clone();
                shell.update(cx, |this, _| {
                    // A hidden panel reports no width worth keeping.
                    if this.settings.sidebar
                        && let Some(width) = sizes.first().filter(|w| **w >= px(180.))
                    {
                        this.settings.sidebar_width = f32::from(*width);
                    }
                    if this.settings.inspector
                        && let Some(width) = sizes.get(2).filter(|w| **w >= px(200.))
                    {
                        this.settings.inspector_width = f32::from(*width);
                    }
                    if this.settings.history_panel
                        && let Some(width) = sizes.get(3).filter(|w| **w >= px(220.))
                    {
                        this.settings.history_width = f32::from(*width);
                    }
                    data::save("settings.toml", &this.settings);
                });
            })
            .child(
                resizable_panel()
                    .size(px(self.settings.sidebar_width))
                    .size_range(px(180.)..px(520.))
                    .visible(self.settings.sidebar)
                    .child(self.sidebar(cx)),
            )
            .child(resizable_panel().child(main))
            .child(
                resizable_panel()
                    .size(px(self.settings.inspector_width))
                    .size_range(px(200.)..px(640.))
                    .visible(self.settings.inspector)
                    .child(self.inspector(cx)),
            )
            .child(
                resizable_panel()
                    .size(px(self.settings.history_width))
                    .size_range(px(220.)..px(640.))
                    .visible(self.settings.history_panel)
                    .child(self.history_panel(cx)),
            );
        v_flex()
            .size_full()
            .relative()
            .bg(cx.theme().title_bar)
            .text_color(cx.theme().foreground)
            .text_size(px(13.5))
            .key_context("Shell")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Palette, window, cx| this.open_palette(window, cx)))
            .on_action(cx.listener(|this, _: &NewQuery, window, cx| this.new_query(None, String::new(), window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSplit, window, cx| this.toggle_split(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| this.ask_close(this.active, window, cx)))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.show_tab((this.active + 1) % this.tabs.len(), window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSidebar, _, cx| this.change_settings(cx, |s| s.sidebar = !s.sidebar)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleInspector, _, cx| {
                    this.change_settings(cx, |s| s.inspector = !s.inspector)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleHistory, _, cx| {
                this.change_settings(cx, |s| s.history_panel = !s.history_panel)
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .child(self.nav_bar(cx))
            .child(div().flex_1().min_h_0().child(body))
            .child(self.status_bar(cx))
            .children(self.palette(cx))
            .children(self.change_dialog(cx))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::{after_close, moved};

    #[test]
    fn tab_positions_follow_moves_and_closes() {
        for (from, to) in [(1, 3), (3, 1), (2, 2)] {
            let mut tabs = vec!['h', 'a', 'b', 'c'];
            let tab = tabs.remove(from);
            tabs.insert(to, tab);
            for (i, name) in ['h', 'a', 'b', 'c'].iter().enumerate() {
                assert_eq!(tabs[moved(i, from, to)], *name, "{from} {to}");
            }
        }
        assert_eq!(after_close(2, None, 2), (1, None));
        assert_eq!(after_close(1, None, 3), (1, None));
        // Tabs h a b c: closing a pane leaves the other one, wherever it moved to.
        assert_eq!(after_close(1, Some(3), 1), (2, None));
        assert_eq!(after_close(3, Some(1), 1), (2, None));
        assert_eq!(after_close(3, Some(2), 1), (2, Some(1)));
    }
}
