//! The connection editor tab.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use sqv_core::{ConnectionProfile, DbError, Engine, HostTarget, SshTunnel, Target, TlsMode};
use sqv_drivers::{Secrets, store, trust_host_key};
use sqv_drivers_extra::{DuckDbDriver, connect};

use crate::{data, icon, rt};

/// Colour tags of connections.
pub const COLORS: [(&str, u32); 5] =
    [("red", 0xe5484d), ("orange", 0xf76b15), ("yellow", 0xffc53d), ("green", 0x46a758), ("blue", 0x3e8ed0)];

/// Engines with a driver; the server flavour is detected after connecting.
const ENGINES: [(Engine, &str, u16); 5] = [
    (Engine::Sqlite, "SQLite", 0),
    (Engine::DuckDb, "DuckDB", 0),
    (Engine::PostgreSql, "PostgreSQL", 5432),
    (Engine::MySql, "MySQL / MariaDB", 3306),
    (Engine::SqlServer, "SQL Server", 1433),
];

const TLS: [(TlsMode, &str); 5] = [
    (TlsMode::Disable, "Disable"),
    (TlsMode::Prefer, "Prefer"),
    (TlsMode::Require, "Require"),
    (TlsMode::VerifyCa, "Verify CA"),
    (TlsMode::VerifyFull, "Verify full"),
];

pub enum FormEvent {
    Save {
        profile: Box<ConnectionProfile>,
        secrets: Secrets,
        connect: bool,
    },
    /// Open a new form filled like this one.
    Duplicate(Box<ConnectionProfile>, Secrets),
    Delete(String),
}

pub struct ConnectionForm {
    pub id: String,
    saved: bool,
    engine: Engine,
    tls: TlsMode,
    ssh: bool,
    read_only: bool,
    color: Option<String>,
    /// Kept as they were: the form has no fields for them.
    original: Option<ConnectionProfile>,
    name: Entity<InputState>,
    file: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    ca_file: Entity<InputState>,
    cert_file: Entity<InputState>,
    key_file: Entity<InputState>,
    group: Entity<InputState>,
    timeout: Entity<InputState>,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    ssh_secret: Entity<InputState>,
    busy: bool,
    message: Option<(bool, String)>,
    unknown_host: Option<(String, u16, String)>,
}

impl EventEmitter<FormEvent> for ConnectionForm {}

fn new_id() -> String {
    format!("c{:x}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()))
}

impl ConnectionForm {
    pub fn new(
        profile: Option<ConnectionProfile>,
        secrets: Secrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |value: String, placeholder: &'static str, masked: bool| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).masked(masked).default_value(value))
        };
        let host = match profile.as_ref().map(|p| &p.target) {
            Some(Target::Host(h)) => h.clone(),
            _ => HostTarget { host: "127.0.0.1".into(), port: 5432, tls: TlsMode::Prefer, ..Default::default() },
        };
        let file = match profile.as_ref().map(|p| &p.target) {
            Some(Target::File { path }) => path.display().to_string(),
            _ => String::new(),
        };
        let path = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let ssh = host.ssh.clone();
        Self {
            id: profile.as_ref().map_or_else(new_id, |p| p.id.clone()),
            saved: profile.is_some(),
            engine: profile.as_ref().map_or(Engine::Sqlite, |p| match p.engine.dialect() {
                sqv_core::Dialect::Sqlite => Engine::Sqlite,
                sqv_core::Dialect::DuckDb => Engine::DuckDb,
                sqv_core::Dialect::MySql => Engine::MySql,
                sqv_core::Dialect::MsSql => Engine::SqlServer,
                _ => Engine::PostgreSql,
            }),
            tls: host.tls,
            ssh: ssh.is_some(),
            read_only: profile.as_ref().is_some_and(|p| p.read_only),
            color: profile.as_ref().and_then(|p| p.color.clone()),
            name: input(profile.as_ref().map(|p| p.name.clone()).unwrap_or_default(), "My database", false),
            file: input(file, "Path of the database file", false),
            host: input(host.host.clone(), "Host or IP address", false),
            port: input(host.port.to_string(), "Port", false),
            user: input(host.user.clone(), "User", false),
            password: input(secrets.password.unwrap_or_default(), "Password", true),
            database: input(host.database.clone().unwrap_or_default(), "Database (optional)", false),
            ca_file: input(path(&host.ca_file), "CA certificate file (optional)", false),
            cert_file: input(path(&host.client_cert_file), "Client certificate (optional)", false),
            key_file: input(path(&host.client_key_file), "Client key (optional)", false),
            group: input(
                profile.as_ref().and_then(|p| p.group.clone()).unwrap_or_default(),
                "Folder in the sidebar (optional)",
                false,
            ),
            timeout: input(profile.as_ref().map_or(15, |p| p.timeout_secs).to_string(), "Seconds", false),
            ssh_host: input(ssh.as_ref().map(|s| s.host.clone()).unwrap_or_default(), "SSH server", false),
            ssh_port: input(ssh.as_ref().map_or(22, |s| s.port).to_string(), "Port", false),
            ssh_user: input(ssh.as_ref().map(|s| s.user.clone()).unwrap_or_default(), "SSH user", false),
            ssh_key: input(
                ssh.as_ref().map(|s| path(&s.key_file)).unwrap_or_default(),
                "Private key file (empty: password)",
                false,
            ),
            ssh_secret: input(secrets.ssh.unwrap_or_default(), "Password or key passphrase", true),
            original: profile,
            busy: false,
            message: None,
            unknown_host: None,
        }
    }

    fn text(input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_owned()
    }

    fn profile(&self, cx: &App) -> Result<(ConnectionProfile, Secrets), String> {
        let text = |i: &Entity<InputState>| Self::text(i, cx);
        let optional = |i: &Entity<InputState>| Some(text(i)).filter(|s| !s.is_empty());
        let number = |i: &Entity<InputState>, what: &str| {
            text(i)
                .parse::<u16>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("{what} must be a number from 1 to 65535"))
        };
        let original_host = match self.original.as_ref().map(|p| &p.target) {
            Some(Target::Host(h)) => h.clone(),
            _ => HostTarget::default(),
        };
        let target = if self.engine.capabilities().file_based {
            let path = text(&self.file).trim_matches('"').to_owned();
            if path.is_empty() {
                return Err("Choose a database file".into());
            }
            Target::File { path: path.into() }
        } else {
            let ssh = if self.ssh {
                Some(SshTunnel {
                    host: text(&self.ssh_host),
                    port: number(&self.ssh_port, "SSH port")?,
                    user: text(&self.ssh_user),
                    key_file: optional(&self.ssh_key).map(Into::into),
                })
            } else {
                None
            };
            if text(&self.host).is_empty() {
                return Err("Enter a host".into());
            }
            Target::Host(HostTarget {
                host: text(&self.host),
                port: number(&self.port, "Port")?,
                user: text(&self.user),
                database: optional(&self.database),
                tls: self.tls,
                ca_file: optional(&self.ca_file).map(Into::into),
                client_cert_file: optional(&self.cert_file).map(Into::into),
                client_key_file: optional(&self.key_file).map(Into::into),
                ssh,
                ..original_host
            })
        };
        let name = optional(&self.name).unwrap_or_else(|| match &target {
            Target::File { path } => path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            Target::Host(h) => h.host.clone(),
            _ => "Connection".into(),
        });
        let profile = ConnectionProfile {
            id: self.id.clone(),
            name,
            engine: self.engine,
            group: optional(&self.group),
            color: self.color.clone(),
            read_only: self.read_only,
            timeout_secs: text(&self.timeout)
                .parse()
                .ok()
                .filter(|n| (1..=3600).contains(n))
                .ok_or("The timeout must be 1 to 3600 seconds")?,
            target,
        };
        profile.validate().map_err(|e| e.to_string())?;
        // An empty password is a valid one, and storing nothing means the same.
        let secret = |i: &Entity<InputState>| Some(i.read(cx).value().to_string()).filter(|s| !s.is_empty());
        let host = !self.engine.capabilities().file_based;
        let secrets = Secrets {
            password: secret(&self.password).filter(|_| host),
            ssh: secret(&self.ssh_secret).filter(|_| host && self.ssh),
        };
        Ok((profile, secrets))
    }

    fn save(&mut self, connect: bool, cx: &mut Context<Self>) {
        match self.profile(cx) {
            Ok((profile, secrets)) => {
                self.saved = true;
                self.original = Some(profile.clone());
                self.message = Some((true, "Saved".into()));
                cx.emit(FormEvent::Save { profile: Box::new(profile), secrets, connect });
            }
            Err(e) => self.message = Some((false, e)),
        }
        cx.notify();
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        let (profile, secrets) = match self.profile(cx) {
            Ok(ready) => ready,
            Err(e) => {
                self.message = Some((false, e));
                cx.notify();
                return;
            }
        };
        self.busy = true;
        self.unknown_host = None;
        self.message = Some((true, "Connecting…".into()));
        let task = rt().spawn(async move {
            let connection = connect(&profile, &secrets, &data::known_hosts_file()).await?;
            connection.driver.ping().await
        });
        cx.spawn(async move |this, cx| {
            let done = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.message = Some(match done {
                    Ok(Ok(info)) => (true, format!("Connected. Server {}", info.version)),
                    Ok(Err(e)) => {
                        if let DbError::UnknownHostKey { host, port, key, .. } = &e {
                            this.unknown_host = Some((host.clone(), *port, key.clone()));
                        }
                        (false, e.to_string())
                    }
                    Err(e) => (false, e.to_string()),
                });
                cx.notify();
            })
        })
        .detach();
        cx.notify();
    }

    fn browse(&mut self, create: bool, window: &mut Window, cx: &mut Context<Self>) {
        let folder = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        let duckdb = self.engine == Engine::DuckDb;
        let chosen = if create {
            let name = if duckdb { "database.duckdb" } else { "database.db" };
            let path = cx.prompt_for_new_path(&folder, Some(name));
            cx.background_spawn(async move { path.await.ok()?.ok()? })
        } else {
            let paths = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: None,
            });
            cx.background_spawn(async move { paths.await.ok()?.ok()??.into_iter().next() })
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = chosen.await else { return };
            if create && let Err(e) = new_database(path.clone(), duckdb).await {
                let _ = this.update(cx, |this, cx| {
                    this.message = Some((false, e));
                    cx.notify();
                });
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.file.update(cx, |input, cx| input.set_value(path.display().to_string(), window, cx));
            });
        })
        .detach();
    }
}

/// Creates an empty database; an existing file is left alone.
async fn new_database(path: PathBuf, duckdb: bool) -> Result<(), String> {
    if duckdb {
        let made = rt().spawn(async move { DuckDbDriver::open(&path, false, true).await.map(drop) }).await;
        return made.map_err(|e| e.to_string())?.map_err(|e| e.to_string());
    }
    // An empty file is an empty SQLite database.
    match std::fs::File::options().write(true).create_new(true).open(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e.to_string()),
        _ => Ok(()),
    }
}

fn field(label: &'static str, control: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .items_center()
        .child(div().w(px(120.)).flex_none().text_sm().text_color(cx.theme().muted_foreground).child(label))
        .child(div().flex_1().child(control))
}

fn card(cx: &App) -> Div {
    v_flex().gap_2().p_4().rounded(px(8.)).border_1().border_color(cx.theme().border).bg(cx.theme().muted)
}

impl Render for ConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let file_based = self.engine.capabilities().file_based;
        let engines = h_flex().gap_1().children(ENGINES.map(|(engine, label, port)| {
            Button::new(label).label(label).outline().small().selected(self.engine == engine).on_click(cx.listener(
                move |this, _, window, cx| {
                    // Follows the engine unless the user typed another port.
                    let typed = Self::text(&this.port, cx);
                    if port > 0 && ENGINES.iter().any(|(_, _, p)| typed == p.to_string()) {
                        this.port.update(cx, |input, cx| input.set_value(port.to_string(), window, cx));
                    }
                    this.engine = engine;
                    cx.notify();
                },
            ))
        }));
        let colors = h_flex().gap_2().children(std::iter::once(None).chain(COLORS.map(Some)).map(|color| {
            let name = color.map(|c| c.0.to_owned());
            let selected = self.color == name;
            div()
                .id(ElementId::Name(color.map_or("none", |c| c.0).into()))
                .size_5()
                .rounded_full()
                .border_2()
                .border_color(if selected { cx.theme().foreground } else { cx.theme().border })
                .when_some(color, |d, c| d.bg(rgb(c.1)))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.color = name.clone();
                    cx.notify();
                }))
        }));

        let general = card(cx)
            .child(field("Engine", engines, cx))
            .child(field("Name", Input::new(&self.name).small(), cx))
            .child(field("Colour tag", colors, cx))
            .child(field("Group", Input::new(&self.group).small(), cx))
            .child(field("Timeout (s)", Input::new(&self.timeout).small(), cx))
            .child(field(
                "",
                Checkbox::new("read-only").label("Read-only").checked(self.read_only).on_click(cx.listener(
                    |this, checked: &bool, _, cx| {
                        this.read_only = *checked;
                        cx.notify();
                    },
                )),
                cx,
            ));

        let target = if file_based {
            card(cx).child(field(
                "Database file",
                h_flex()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(&self.file).small()))
                    .child(
                        Button::new("browse")
                            .label("Browse")
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| this.browse(false, window, cx))),
                    )
                    .child(
                        Button::new("new-file")
                            .label("New")
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| this.browse(true, window, cx))),
                    ),
                cx,
            ))
        } else {
            let tls = h_flex().gap_1().children(TLS.map(|(mode, label)| {
                Button::new(label).label(label).outline().small().selected(self.tls == mode).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.tls = mode;
                        cx.notify();
                    },
                ))
            }));
            card(cx)
                .child(field("Host", Input::new(&self.host).small(), cx))
                .child(field("Port", Input::new(&self.port).small(), cx))
                .child(field("User", Input::new(&self.user).small(), cx))
                .child(field("Password", Input::new(&self.password).small().mask_toggle(), cx))
                .child(field("Database", Input::new(&self.database).small(), cx))
                .child(field("TLS", tls, cx))
                .child(field("CA file", Input::new(&self.ca_file).small(), cx))
                .child(field("Client cert", Input::new(&self.cert_file).small(), cx))
                .child(field("Client key", Input::new(&self.key_file).small(), cx))
                .child(field(
                    "",
                    Checkbox::new("ssh").label("Connect through an SSH tunnel").checked(self.ssh).on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            this.ssh = *checked;
                            cx.notify();
                        }),
                    ),
                    cx,
                ))
                .when(self.ssh, |card| {
                    card.child(field("SSH host", Input::new(&self.ssh_host).small(), cx))
                        .child(field("SSH port", Input::new(&self.ssh_port).small(), cx))
                        .child(field("SSH user", Input::new(&self.ssh_user).small(), cx))
                        .child(field("Key file", Input::new(&self.ssh_key).small(), cx))
                        .child(field("SSH secret", Input::new(&self.ssh_secret).small().mask_toggle(), cx))
                })
        };

        let actions = h_flex()
            .gap_2()
            .child(
                Button::new("connect")
                    .label("Save and connect")
                    .primary()
                    .small()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.save(true, cx))),
            )
            .child(
                Button::new("save")
                    .label("Save")
                    .outline()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| this.save(false, cx))),
            )
            .child(
                Button::new("test")
                    .label("Test")
                    .outline()
                    .small()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.test(cx))),
            )
            .child(div().flex_1())
            .when(self.saved, |row| {
                row.child(Button::new("duplicate").label("Duplicate").ghost().small().on_click(cx.listener(
                    |this, _, _, cx| match this.profile(cx) {
                        Ok((mut profile, secrets)) => {
                            profile.id = new_id();
                            profile.name = format!("{} copy", profile.name);
                            cx.emit(FormEvent::Duplicate(Box::new(profile), secrets));
                        }
                        Err(e) => this.message = Some((false, e)),
                    },
                )))
            })
            .when(self.saved, |row| {
                row.child(
                    Button::new("delete")
                        .label("Delete connection")
                        .icon(icon("trash"))
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| cx.emit(FormEvent::Delete(this.id.clone())))),
                )
            });

        let message = self.message.clone().map(|(ok, text)| {
            let color = if ok { cx.theme().foreground } else { cx.theme().danger };
            div().text_sm().text_color(color).child(text)
        });
        let trust = self.unknown_host.clone().map(|(host, port, key)| {
            Button::new("trust").label("Trust this SSH host and test again").outline().small().on_click(cx.listener(
                move |this, _, _, cx| match trust_host_key(&data::known_hosts_file(), &host, port, &key) {
                    Ok(()) => this.test(cx),
                    Err(e) => {
                        this.message = Some((false, e.to_string()));
                        cx.notify();
                    }
                },
            ))
        });

        div().id("connection-form").size_full().overflow_y_scroll().p_6().child(
            v_flex()
                .gap_4()
                .max_w(px(640.))
                .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(if self.saved {
                    "Edit connection"
                } else {
                    "New connection"
                }))
                .child(general)
                .child(target)
                .child(actions)
                .children(message)
                .children(trust)
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Passwords are kept in the Windows Credential Manager, not in a file."),
                ),
        )
    }
}

/// Reads the stored secrets of a saved profile; a failing credential store gives none.
pub fn secrets_of(id: &str) -> Secrets {
    store::load_secrets(id).unwrap_or_default()
}
