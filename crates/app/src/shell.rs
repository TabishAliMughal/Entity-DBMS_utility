//! The window: tab strip, navigation bar, sidebar, inspector, status bar and command palette.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, TitleBar, h_flex, h_resizable, resizable_panel,
    tree, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use sqv_core::{Catalog, ConnectionProfile, Dialect, ObjectKind, ObjectRef, Scope, Table, Target};
use sqv_drivers::store::{self, Store};
use sqv_drivers::{Connection, Secrets, connect};

use crate::connection::{COLORS, ConnectionForm, FormEvent, secrets_of};
use crate::data::{self, History, SavedTab, Session, Settings};
use crate::objects::{self, Node};
use crate::query::{QueryEvent, QueryTab, RunScript, RunStatement, Stop};
use crate::{icon, rt, theme};

actions!(shell, [Palette, NewQuery, CloseTab, NextTab, ToggleSidebar, ToggleInspector, OpenSettings, ClosePalette]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-p", Palette, Some("Shell")),
        KeyBinding::new("ctrl-k", Palette, Some("Shell")),
        KeyBinding::new("ctrl-t", NewQuery, Some("Shell")),
        KeyBinding::new("ctrl-w", CloseTab, Some("Shell")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Shell")),
        KeyBinding::new("ctrl-b", ToggleSidebar, Some("Shell")),
        KeyBinding::new("ctrl-i", ToggleInspector, Some("Shell")),
        KeyBinding::new("ctrl-,", OpenSettings, Some("Shell")),
        KeyBinding::new("escape", ClosePalette, Some("Palette")),
        KeyBinding::new("f5", RunScript, Some("Query")),
        KeyBinding::new("escape", Stop, Some("Query")),
        KeyBinding::new("ctrl-enter", RunStatement, Some("Query")),
    ]);
}

enum TabKind {
    Home,
    Query(Entity<QueryTab>),
    Connection(Entity<ConnectionForm>),
    Settings,
}

struct TabState {
    title: String,
    kind: TabKind,
    _events: Vec<Subscription>,
}

#[derive(Default)]
struct Live {
    connection: Option<Arc<Connection>>,
    catalog: Catalog,
    version: String,
    busy: bool,
    error: Option<String>,
}

/// The object the inspector describes.
struct Inspected {
    connection: String,
    object: ObjectRef,
    ddl: Option<String>,
}

#[derive(Clone)]
enum Act {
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
}

/// The open command palette and its commands.
type OpenPalette = (Entity<CommandState>, Vec<(String, Act)>);

pub struct Shell {
    settings: Settings,
    store: Store,
    live: HashMap<String, Live>,
    tabs: Vec<TabState>,
    active: usize,
    tree: Entity<tree::TreeState>,
    items: Vec<tree::TreeItem>,
    nodes: Rc<HashMap<String, Node>>,
    details: Rc<HashMap<String, String>>,
    filter: Entity<InputState>,
    inspected: Option<Inspected>,
    /// Objects opened so far, for back and forward.
    trail: Vec<(String, ObjectRef)>,
    trail_at: usize,
    palette: Option<OpenPalette>,
    history: History,
    saved: Session,
    queries: usize,
    message: String,
    focus: FocusHandle,
    _events: Vec<Subscription>,
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings: Settings = data::load("settings.toml");
        theme::apply(settings.dark, cx);
        let (store, message) = match Store::load(&data::connections_file()) {
            Ok(store) => (store, String::new()),
            Err(e) => (Store::default(), e.to_string()),
        };
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects"));
        let events = vec![cx.subscribe_in(&filter, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.rebuild_tree(cx);
            }
        })];
        let mut shell = Self {
            history: data::load("history.toml"),
            saved: data::load("session.toml"),
            settings,
            store,
            live: HashMap::new(),
            tabs: vec![TabState { title: "Home".into(), kind: TabKind::Home, _events: Vec::new() }],
            active: 0,
            tree: cx.new(|cx| tree::TreeState::new(cx)),
            items: Vec::new(),
            nodes: Rc::default(),
            details: Rc::default(),
            filter,
            inspected: None,
            trail: Vec::new(),
            trail_at: 0,
            palette: None,
            queries: 0,
            message,
            focus: cx.focus_handle(),
            _events: events,
        };
        shell.restore(window, cx);
        shell.rebuild_tree(cx);
        let this = cx.entity();
        window.on_window_should_close(cx, move |_, cx| {
            this.update(cx, |this, cx| this.save_session(cx));
            true
        });
        // Editor text is kept even if the app is killed.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if this.update(cx, |this, cx| this.save_session(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        shell.focus.focus(window, cx);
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

    fn profile(&self, id: &str) -> Option<&ConnectionProfile> {
        self.store.connections.iter().find(|p| p.id == id)
    }

    /// The connection of the active query tab, or of the inspected object.
    fn current_connection(&self, cx: &App) -> Option<String> {
        match &self.tabs[self.active].kind {
            TabKind::Query(query) => query.read(cx).connection_id.clone(),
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
            cx.subscribe(&query, |this, _, event: &QueryEvent, cx| match event {
                QueryEvent::Ran(statements) => {
                    if this.settings.history {
                        statements.iter().for_each(|s| this.history.add(s));
                        data::save("history.toml", &this.history);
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
        let limit = self.settings.row_limit;
        query.update(cx, |query, cx| {
            query.connect(bound, limit);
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
            self.active = index;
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
            }),
        ];
        self.tabs.push(TabState { title, kind: TabKind::Connection(form), _events: events });
        self.active = self.tabs.len() - 1;
        cx.notify();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|t| matches!(t.kind, TabKind::Settings)) {
            Some(index) => self.active = index,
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
        if self.active >= index {
            self.active -= 1;
        }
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
        let Some(profile) = self.profile(&id).cloned() else { return };
        let live = self.live.entry(id.clone()).or_default();
        if live.busy || live.connection.is_some() {
            return;
        }
        live.busy = true;
        live.error = None;
        let task = rt().spawn(async move {
            let secrets = match profile.target {
                Target::File { .. } => Secrets::default(),
                _ => secrets_of(&profile.id),
            };
            let connection = connect(&profile, &secrets, &data::known_hosts_file()).await?;
            let info = connection.driver.ping().await?;
            let catalog = connection.driver.catalog(&Scope::default()).await?;
            Ok::<_, sqv_core::DbError>((connection, info, catalog))
        });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                // Disconnected or deleted while connecting.
                let Some(live) = this.live.get_mut(&id).filter(|l| l.busy) else { return };
                live.busy = false;
                match done {
                    Ok(Ok((connection, info, catalog))) => {
                        live.connection = Some(Arc::new(connection));
                        live.version = info.version;
                        live.catalog = catalog;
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

    fn disconnect(&mut self, id: &str, cx: &mut Context<Self>) {
        self.live.remove(id);
        if self.inspected.as_ref().is_some_and(|i| i.connection == id) {
            self.inspected = None;
        }
        self.bind_all(cx);
        self.rebuild_tree(cx);
    }

    fn load_catalog(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(connection) = self.live.get(&id).and_then(|l| l.connection.clone()) else { return };
        let task = rt().spawn(async move { connection.driver.catalog(&Scope::default()).await });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                match (done, this.live.get_mut(&id)) {
                    (Ok(Ok(catalog)), Some(live)) => live.catalog = catalog,
                    (Ok(Err(e)), _) => this.message = e.to_string(),
                    _ => {}
                }
                this.rebuild_tree(cx);
            })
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

        let filter = self.filter.read(cx).value().trim().to_owned();
        let mut nodes = HashMap::new();
        let mut details = HashMap::new();
        let mut roots = Vec::new();
        for profile in &self.store.connections {
            let live = self.live.get(&profile.id);
            let children = live
                .filter(|l| l.connection.is_some())
                .map(|l| objects::build(&profile.id, &l.catalog, &filter, &mut nodes))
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
            roots.push((item, children, profile.id.clone()));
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
        self.items = roots
            .into_iter()
            .map(|(item, children, _)| {
                item.children(children.into_iter().map(|c| convert(c, &before, !filter.is_empty(), &mut details)))
            })
            .collect();
        self.nodes = Rc::new(nodes);
        self.details = Rc::new(details);
        let items = self.items.clone();
        self.tree.update(cx, |tree, cx| tree.set_items(items, cx));
        cx.notify();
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

    fn run_act(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = |this: &Self, id: &str| this.profile(id).map_or(Dialect::Ansi, |p| p.engine.dialect());
        match act {
            Act::NewQuery(connection) => self.new_query(connection, String::new(), window, cx),
            Act::NewConnection => self.open_form(None, window, cx),
            Act::Settings => self.open_settings(cx),
            Act::ToggleTheme => self.change_settings(cx, |s| s.dark = !s.dark),
            Act::Connect(id) => self.connect(id, cx),
            Act::Disconnect(id) => self.disconnect(&id, cx),
            Act::Refresh(id) => self.load_catalog(id, cx),
            Act::Edit(id) => self.open_form(Some(id), window, cx),
            Act::SelectTop(id, object) => {
                let dialect = dialect(self, &id);
                let name = dialect.qualify(object.schema.as_deref(), &object.name);
                let sql = match dialect {
                    Dialect::MsSql => format!("SELECT TOP 1000 * FROM {name};"),
                    _ => format!("SELECT * FROM {name} LIMIT 1000;"),
                };
                self.new_query(Some(id), sql, window, cx);
                if let TabKind::Query(query) = &self.tabs[self.active].kind {
                    query.clone().update(cx, |query, cx| query.run(true, cx));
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
        }
        cx.notify();
    }

    fn change_settings(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        let dark = self.settings.dark;
        change(&mut self.settings);
        data::save("settings.toml", &self.settings);
        if dark != self.settings.dark {
            theme::apply(self.settings.dark, cx);
        }
        self.bind_all(cx);
        cx.notify();
    }

    // Command palette

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut commands: Vec<(String, Act)> = vec![
            ("New query".into(), Act::NewQuery(None)),
            ("New connection".into(), Act::NewConnection),
            ("Settings".into(), Act::Settings),
            ("Switch light / dark theme".into(), Act::ToggleTheme),
        ];
        for profile in &self.store.connections {
            let (id, name) = (profile.id.clone(), &profile.name);
            match self.live.get(&id).filter(|l| l.connection.is_some()) {
                Some(live) => {
                    commands.push((format!("New query on {name}"), Act::NewQuery(Some(id.clone()))));
                    commands.push((format!("Refresh {name}"), Act::Refresh(id.clone())));
                    commands.push((format!("Disconnect {name}"), Act::Disconnect(id.clone())));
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
        for sql in self.history.entries.iter().take(50) {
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
                .child(
                    div()
                        .w(px(560.))
                        .rounded(px(10.))
                        .shadow_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(command),
                ),
        )
    }

    // Views

    fn tab_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = self.tabs.iter().enumerate().map(|(i, tab)| {
            let (name, color) = match &tab.kind {
                TabKind::Home => ("house", None),
                TabKind::Settings => ("settings", None),
                TabKind::Connection(_) => ("plug", None),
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
            shown.suffix(Button::new(("close", i)).icon(icon("close")).ghost().xsmall().mr_1().on_click(cx.listener(
                move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_tab(i, window, cx);
                },
            )))
        });
        TitleBar::new().child(
            h_flex()
                .gap_1()
                .flex_1()
                .min_w_0()
                .child(
                    Button::new("sidebar")
                        .icon(icon("panel-left"))
                        .ghost()
                        .small()
                        .tooltip("Sidebar (Ctrl+B)")
                        .on_click(cx.listener(|this, _, _, cx| this.change_settings(cx, |s| s.sidebar = !s.sidebar))),
                )
                .child(
                    TabBar::new("tabs")
                        .segmented()
                        .children(tabs)
                        .selected_index(self.active)
                        .max_width(px(220.))
                        .on_click(cx.listener(|this, index: &usize, _, cx| {
                            this.active = *index;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("new-tab")
                        .icon(icon("plus"))
                        .ghost()
                        .small()
                        .tooltip("New query (Ctrl+T)")
                        .on_click(cx.listener(|this, _, window, cx| this.new_query(None, String::new(), window, cx))),
                ),
        )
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
        h_flex()
            .h(px(38.))
            .flex_none()
            .gap_2()
            .px_2()
            .items_center()
            .bg(cx.theme().title_bar)
            .child(
                nav("back", "arrow-left", "Previous object", self.trail_at > 0)
                    .on_click(cx.listener(|this, _, _, cx| this.travel(-1, cx))),
            )
            .child(
                nav("forward", "arrow-right", "Next object", self.trail_at + 1 < self.trail.len())
                    .on_click(cx.listener(|this, _, _, cx| this.travel(1, cx))),
            )
            .child(nav("up", "arrow-up", "Up to the connection", self.inspected.is_some()).on_click(cx.listener(
                |this, _, _, cx| {
                    this.inspected = None;
                    cx.notify();
                },
            )))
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
                Button::new("palette")
                    .icon(icon("search"))
                    .ghost()
                    .small()
                    .tooltip("Command palette (Ctrl+K)")
                    .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx))),
            )
            .child(
                Button::new("inspector")
                    .icon(icon("panel-right"))
                    .ghost()
                    .small()
                    .selected(self.settings.inspector)
                    .tooltip("Details panel (Ctrl+I)")
                    .on_click(cx.listener(|this, _, _, cx| this.change_settings(cx, |s| s.inspector = !s.inspector))),
            )
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let nodes = self.nodes.clone();
        let details = self.details.clone();
        let shell = cx.entity();
        let colors: HashMap<String, u32> =
            self.store.connections.iter().filter_map(|p| Some((p.id.clone(), color_of(p.color.as_deref())?))).collect();
        let connected: Vec<String> =
            self.live.iter().filter(|(_, l)| l.connection.is_some()).map(|(id, _)| id.clone()).collect();

        let rows = {
            let (nodes, shell, connected) = (nodes.clone(), shell.clone(), connected.clone());
            move |ix: usize, entry: &tree::TreeEntry, _: bool, _: &mut Window, cx: &mut App| {
                let item = entry.item();
                let id = item.id.to_string();
                let node = nodes.get(&id).cloned();
                let name = match &node {
                    Some(Node::Connection(id)) if connected.contains(id) => "database-zap",
                    Some(Node::Connection(_)) => "database",
                    Some(Node::Object { object, .. }) => match object.kind {
                        ObjectKind::Table => "table",
                        ObjectKind::View => "eye",
                        ObjectKind::Routine => "square-function",
                        _ => "list-ordered",
                    },
                    Some(Node::Column { .. }) => "columns-2",
                    _ => "folder",
                };
                let chevron = entry
                    .is_folder()
                    .then(|| icon(if entry.is_expanded() { "chevron-down" } else { "chevron-right" }).xsmall());
                let shell = shell.clone();
                ListItem::new(ix)
                    .py_0()
                    .h(px(28.))
                    .pl(px(entry.depth() as f32 * 14. + 4.))
                    .child(
                        h_flex()
                            .gap_1()
                            .w_full()
                            .text_sm()
                            .child(div().w_3().flex_none().children(chevron))
                            .child(icon(name).xsmall().text_color(cx.theme().primary))
                            .children(colors.get(&id).map(|c| div().size_2().flex_none().rounded_full().bg(rgb(*c))))
                            .child(div().truncate().child(item.label.clone()))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(120.))
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(details.get(&id).cloned().unwrap_or_default()),
                            ),
                    )
                    .on_click(move |event: &ClickEvent, window, cx| {
                        let double = event.click_count() == 2;
                        let act = match &node {
                            Some(Node::Connection(id)) => Some(Act::Connect(id.clone())),
                            Some(Node::Object { connection, object }) if double && is_relation(object.kind) => {
                                Some(Act::SelectTop(connection.clone(), object.clone()))
                            }
                            Some(Node::Object { connection, object }) => {
                                Some(Act::Inspect(connection.clone(), object.clone()))
                            }
                            Some(Node::Column { connection, table, .. }) => {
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

        let menu_shell = shell.clone();
        let objects = tree::tree(&self.tree, rows).context_menu(move |_, entry, mut menu, _, _| {
            let id = entry.item().id.to_string();
            let mut entries: Vec<(&str, Act)> = Vec::new();
            match nodes.get(&id) {
                Some(Node::Connection(id)) => {
                    if connected.contains(id) {
                        entries.push(("New query", Act::NewQuery(Some(id.clone()))));
                        entries.push(("Refresh", Act::Refresh(id.clone())));
                        entries.push(("Disconnect", Act::Disconnect(id.clone())));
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
                    entries.push(("Script as CREATE", Act::Ddl(id, object.clone())));
                }
                _ => {}
            }
            if let Some(Node::Column { name, .. }) = nodes.get(&id) {
                let name = name.clone();
                menu = menu.item(PopupMenuItem::new("Copy name").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                }));
            }
            if let Some(Node::Object { object, .. }) = nodes.get(&id) {
                let name = object.name.clone();
                menu = menu.item(PopupMenuItem::new("Copy name").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                }));
            }
            for (label, act) in entries {
                let shell = menu_shell.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    let act = act.clone();
                    shell.update(cx, |this, cx| this.run_act(act, window, cx));
                }));
            }
            // Destructive statements open in an editor and wait there.
            if let Some(Node::Object { connection, object }) = nodes.get(&id)
                && is_relation(object.kind)
            {
                let shell = menu_shell.clone();
                let (connection, object) = (connection.clone(), object.clone());
                menu = menu.separator().item(PopupMenuItem::new("Script as DROP").on_click(move |_, window, cx| {
                    shell.update(cx, |this, cx| {
                        let dialect = this.profile(&connection).map_or(Dialect::Ansi, |p| p.engine.dialect());
                        let keyword = if object.kind == ObjectKind::View { "VIEW" } else { "TABLE" };
                        let name = dialect.qualify(object.schema.as_deref(), &object.name);
                        let act = Act::Script(connection.clone(), format!("DROP {keyword} {name};"));
                        this.run_act(act, window, cx);
                    });
                }));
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
            .child(item("home", "Home", "house", self.active == 0, cx).on_click(cx.listener(|this, _, _, cx| {
                this.active = 0;
                cx.notify();
            })))
            .child(
                h_flex()
                    .pt_2()
                    .px_1()
                    .justify_between()
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child("CONNECTIONS"))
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
            .child(div().flex_1().min_h_0().child(objects))
            .child(
                item("settings", "Settings", "settings", false, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
            )
    }

    fn home(&self, cx: &mut Context<Self>) -> AnyElement {
        let card = |id: SharedString, cx: &App| {
            v_flex()
                .id(ElementId::Name(id))
                .w(px(240.))
                .h(px(116.))
                .p_3()
                .gap_1()
                .rounded(px(8.))
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .cursor_pointer()
        };
        let muted = cx.theme().muted_foreground;
        let connections = self.store.connections.iter().map(|profile| {
            let id = profile.id.clone();
            let live = self.live.get(&id);
            let place = match &profile.target {
                Target::File { path } => path.display().to_string(),
                Target::Host(h) => format!("{}:{}", h.host, h.port),
                Target::Http(h) => h.url.clone(),
                Target::Odbc { .. } => "ODBC".into(),
            };
            let state = match live {
                Some(l) if l.busy => "Connecting…".to_owned(),
                Some(l) if l.connection.is_some() => {
                    let tables: Vec<&Table> = l.catalog.schemas.iter().flat_map(|s| &s.tables).collect();
                    let size: u64 = tables.iter().filter_map(|t| t.size_bytes).sum();
                    let size = if size > 0 { format!(", {:.1} MB", size as f64 / 1_048_576.) } else { String::new() };
                    format!("Connected: {} tables{size}", tables.len())
                }
                Some(l) if l.error.is_some() => "Failed".into(),
                _ => "Not connected".into(),
            };
            card(format!("card-{id}").into(), cx)
                .child(
                    h_flex()
                        .gap_2()
                        .child(icon("database").small().text_color(cx.theme().primary))
                        .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(profile.name.clone()))
                        .children(color_of(profile.color.as_deref()).map(|c| div().size_2().rounded_full().bg(rgb(c)))),
                )
                .child(div().flex_none().text_xs().text_color(muted).child(profile.engine.name()))
                .child(div().flex_none().text_xs().text_color(muted).truncate().child(place))
                .child(div().flex_none().text_xs().child(state))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.connect(id.clone(), cx);
                    this.new_query(Some(id.clone()), String::new(), window, cx);
                }))
        });
        let new = card("card-new".into(), cx)
            .items_center()
            .justify_center()
            .child(icon("plus").text_color(cx.theme().primary))
            .child(div().text_sm().child("New connection"))
            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx)));
        let cards = h_flex().flex_wrap().gap_3().children(connections.collect::<Vec<_>>()).child(new);

        let recent = self.history.entries.iter().take(8).enumerate().map(|(i, sql)| {
            let sql = sql.clone();
            let line: String = sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
            div()
                .id(("recent", i))
                .px_2()
                .py_1()
                .rounded(px(6.))
                .text_sm()
                .truncate()
                .font_family(cx.theme().mono_font_family.clone())
                .cursor_pointer()
                .hover(|d| d.bg(cx.theme().list_hover))
                .child(line)
                .on_click(cx.listener(move |this, _, window, cx| this.new_query(None, sql.clone(), window, cx)))
        });
        let section = |title: &'static str| div().font_weight(FontWeight::SEMIBOLD).child(title);
        div()
            .id("home")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .child(
                v_flex()
                    .gap_4()
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Entity SQL Viewer"))
                    .child(section("Connections"))
                    .child(cards)
                    .when(!self.history.entries.is_empty(), |home| {
                        home.child(section("Recent queries")).child(v_flex().children(recent.collect::<Vec<_>>()))
                    }),
            )
            .into_any_element()
    }

    fn settings_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let row = |title: &'static str, description: &'static str, control: AnyElement, cx: &App| {
            h_flex()
                .gap_3()
                .p_4()
                .rounded(px(8.))
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .child(
                    v_flex()
                        .flex_1()
                        .child(title)
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(description)),
                )
                .child(control)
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
        let limits = h_flex()
            .gap_1()
            .children([200_usize, 1000, 10_000, 100_000].map(|limit| {
                Button::new(("limit", limit))
                    .label(limit.to_string())
                    .outline()
                    .small()
                    .selected(self.settings.row_limit == limit)
                    .on_click(cx.listener(move |this, _, _, cx| this.change_settings(cx, |s| s.row_limit = limit)))
            }))
            .into_any_element();
        div()
            .id("settings")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .child(
                v_flex()
                    .gap_3()
                    .max_w(px(720.))
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                    .child(row("Dark theme", "Off uses the light theme.", dark, cx))
                    .child(row("Row limit", "Rows a result keeps in the grid.", limits, cx))
                    .child(row("Query history", "Keeps the text of statements that ran.", history, cx))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("Data folder: {}", data::dir().display())),
                    ),
            )
            .into_any_element()
    }

    fn inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let title = |text: String| div().font_weight(FontWeight::SEMIBOLD).child(text);
        let mut body = v_flex().gap_3().p_3().text_sm();
        let selected = match &self.tabs[self.active].kind {
            TabKind::Query(query) => {
                query.read(cx).selected.as_ref().map(|s| (s.column.clone(), s.data_type.clone(), s.value.clone()))
            }
            _ => None,
        };
        if let Some((column, data_type, value)) = selected {
            // Long values are cut so that the panel stays fast.
            let text = value.as_ref().map(|v| v.chars().take(20_000).collect::<String>());
            let copy = value.clone().unwrap_or_default();
            body = body
                .child(title(column))
                .child(div().text_xs().text_color(muted).child(data_type))
                .child(Button::new("copy-value").label("Copy value").outline().xsmall().on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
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
        } else {
            body = body.child(div().text_color(muted).child("Select an object or a cell to see its details."));
        }
        div().id("inspector").size_full().overflow_y_scroll().border_l_1().border_color(cx.theme().border).child(body)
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
            Some(format!("{}  ·  {state}", profile.name))
        });
        let (status, transaction) = match &self.tabs[self.active].kind {
            TabKind::Query(query) => {
                let query = query.read(cx);
                (query.status.clone(), query.in_transaction)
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
            .child(div().flex_1().min_w_0().truncate().text_color(cx.theme().danger).child(self.message.clone()))
            .child(status)
    }
}

fn is_relation(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Table | ObjectKind::View)
}

fn color_of(name: Option<&str>) -> Option<u32> {
    COLORS.iter().find(|c| Some(c.0) == name).map(|c| c.1)
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.tabs[self.active].kind {
            TabKind::Home => self.home(cx),
            TabKind::Query(query) => query.clone().into_any_element(),
            TabKind::Connection(form) => form.clone().into_any_element(),
            TabKind::Settings => self.settings_page(cx),
        };
        let main = div()
            .size_full()
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .overflow_hidden()
            .child(content);
        let body = h_resizable("body")
            .child(
                resizable_panel()
                    .size(px(260.))
                    .size_range(px(180.)..px(520.))
                    .visible(self.settings.sidebar)
                    .child(self.sidebar(cx)),
            )
            .child(resizable_panel().child(main))
            .child(
                resizable_panel()
                    .size(px(280.))
                    .size_range(px(200.)..px(640.))
                    .visible(self.settings.inspector)
                    .child(self.inspector(cx)),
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
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| this.close_tab(this.active, window, cx)))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| {
                this.active = (this.active + 1) % this.tabs.len();
                cx.notify();
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSidebar, _, cx| this.change_settings(cx, |s| s.sidebar = !s.sidebar)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleInspector, _, cx| {
                    this.change_settings(cx, |s| s.inspector = !s.inspector)
                }),
            )
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .child(self.tab_strip(cx))
            .child(self.nav_bar(cx))
            .child(div().flex_1().min_h_0().child(body))
            .child(self.status_bar(cx))
            .children(self.palette(cx))
    }
}
