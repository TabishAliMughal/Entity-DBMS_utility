//! What the app keeps on disk, in `%APPDATA%\EntityDBMS` (`SQV_DATA_DIR` moves it).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Against a runaway script; the days kept are what limit the history.
const HISTORY: usize = 20_000;
/// A longer statement is not kept: cut short, it could run as something else.
const STATEMENT: usize = 100_000;
/// Choices of how many days the history is kept; 0 is for ever.
pub const HISTORY_DAYS: [u32; 5] = [7, 30, 90, 365, 0];

pub fn dir() -> PathBuf {
    std::env::var_os("SQV_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from).join("EntityDBMS")
    })
}

/// Copies the files of the folder the app used as "Entity SQL Viewer", once. The old folder stays.
pub fn migrate() {
    if std::env::var_os("SQV_DATA_DIR").is_none()
        && let Some(roaming) = std::env::var_os("APPDATA").map(PathBuf::from)
        && let Err(e) = copy_once(&roaming.join("EntitySQLViewer"), &dir())
    {
        log(&format!("cannot copy the data of the old version: {e}"));
    }
}

/// Until `connections.toml` is there: it goes last, so that a copy cut short is finished next time.
fn copy_once(old: &Path, new: &Path) -> std::io::Result<()> {
    let done = new.join("connections.toml");
    if done.exists() || !old.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(new)?;
    for entry in std::fs::read_dir(old)? {
        let entry = entry?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        // Logs and the running app's lock stay behind.
        let wanted = entry.file_type()?.is_file() && !text.starts_with("instance.") && text != "connections.toml";
        if wanted && !new.join(&name).exists() {
            std::fs::copy(entry.path(), new.join(name))?;
        }
    }
    let connections = old.join("connections.toml");
    if connections.is_file() {
        let partial = new.join("connections.partial");
        std::fs::copy(connections, &partial)?;
        std::fs::rename(partial, done)?;
    }
    Ok(())
}

pub fn connections_file() -> PathBuf {
    dir().join("connections.toml")
}

pub fn known_hosts_file() -> PathBuf {
    dir().join("known_hosts")
}

pub fn log_dir() -> PathBuf {
    dir().join("logs")
}

/// Adds a timed line to the log. A log that cannot be written is not worth stopping for.
pub fn log(line: &str) {
    let _ = log_to(&log_dir(), line);
}

/// shortcut: one older file of `LOG_LIMIT` is kept; add levels and rotation if more is logged.
const LOG_LIMIT: u64 = 1_000_000;

fn log_to(dir: &Path, line: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join("app.log");
    if std::fs::metadata(&file).is_ok_and(|m| m.len() > LOG_LIMIT) {
        std::fs::rename(&file, dir.join("app.old.log"))?;
    }
    let seconds = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
    let line = line.replace(['\r', '\n'], " ");
    writeln!(std::fs::File::options().create(true).append(true).open(file)?, "{} {line}", utc(seconds))
}

/// `YYYY-MM-DD hh:mm:ssZ` of a Unix time.
fn utc(seconds: u64) -> String {
    let (day, rest) = (seconds / 86_400, seconds % 86_400);
    // Days to a civil date (H. Hinnant), counting years from March.
    let z = day + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub dark: bool,
    /// Rows a result keeps.
    pub row_limit: usize,
    pub inspector: bool,
    pub sidebar: bool,
    pub sidebar_width: f32,
    pub inspector_width: f32,
    /// Opening a connection or database closes the others in the list.
    pub auto_collapse: bool,
    pub history: bool,
    pub history_days: u32,
    pub history_panel: bool,
    pub history_width: f32,
    pub mica: bool,
    /// Offer starting and stopping the database services of this computer.
    pub services: bool,
    /// Folder of the Oracle Instant Client; empty: the app's folder, then PATH.
    pub oracle_client: String,
    /// `#rrggbb`; `None` follows the Windows accent colour.
    pub accent: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dark: true,
            row_limit: 1000,
            inspector: true,
            sidebar: true,
            sidebar_width: 260.,
            inspector_width: 280.,
            auto_collapse: false,
            history: true,
            history_days: 30,
            history_panel: false,
            history_width: 300.,
            mica: true,
            services: false,
            oracle_client: String::new(),
            accent: None,
        }
    }
}

/// Open editor tabs, restored on the next start.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub active: usize,
    pub tabs: Vec<SavedTab>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    pub title: String,
    pub connection: Option<String>,
    pub sql: String,
}

/// One statement that ran.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub sql: String,
    /// Unix time.
    pub at: u64,
    /// Connection id and, for showing, its name and database.
    pub connection: String,
    pub name: String,
    pub database: String,
    pub ok: bool,
    pub ms: u64,
    pub rows: Option<u64>,
}

/// Statements that were run, newest first. SQL text and how it ran, never results or messages.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    #[serde(deserialize_with = "runs")]
    pub entries: Vec<Run>,
}

/// Older versions wrote the bare text.
fn runs<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<Run>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        Text(String),
        Run(Run),
    }
    let found = Vec::<Either>::deserialize(from)?.into_iter().map(|e| match e {
        Either::Text(sql) => Run { sql, ok: true, ..Run::default() },
        Either::Run(run) => run,
    });
    Ok(found.collect())
}

/// Whether a statement looks as if it sets or carries a password or key.
fn secret(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    ["password", "passwd", "pwd=", "identified", "secret", "sp_addlogin", "api_key", "access_key", "token="]
        .iter()
        .any(|word| lower.contains(word))
}

impl History {
    pub fn add(&mut self, run: Run) {
        // Statements that set a password are not written to disk.
        if run.sql.len() > STATEMENT || secret(&run.sql) {
            return;
        }
        self.entries.insert(0, run);
        self.entries.truncate(HISTORY);
    }

    /// Drops what is older than `days` (0 keeps all). Entries of older versions carry no time and
    /// are dated `now`, so that their days start today. Says whether anything changed.
    pub fn purge(&mut self, days: u32, now: u64) -> bool {
        let mut changed = false;
        for run in self.entries.iter_mut().filter(|r| r.at == 0) {
            (run.at, changed) = (now, true);
        }
        let before = self.entries.len();
        if days > 0 {
            let oldest = now.saturating_sub(u64::from(days) * 86_400);
            self.entries.retain(|r| r.at >= oldest);
        }
        changed || self.entries.len() != before
    }

    /// The newest different statements.
    pub fn recent(&self, count: usize) -> Vec<&Run> {
        let mut seen = std::collections::HashSet::new();
        self.entries.iter().filter(|r| seen.insert(r.sql.as_str())).take(count).collect()
    }
}

pub fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs())
}

/// `YYYY-MM-DD hh:mm` of a Unix time, `offset` seconds east of UTC.
pub fn stamp(at: u64, offset: i64) -> String {
    utc(at.saturating_add_signed(offset))[..16].to_owned()
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Snippets {
    pub entries: Vec<Snippet>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snippet {
    pub name: String,
    pub sql: String,
}

impl Snippets {
    /// Named after its first line; saving the same name again replaces it.
    pub fn add(&mut self, sql: &str) {
        let line = sql.trim().lines().next().unwrap_or_default();
        let name: String = line.trim_start_matches("--").trim().chars().take(60).collect();
        self.entries.retain(|s| s.name != name);
        self.entries.insert(0, Snippet { name, sql: sql.to_owned() });
    }
}

const RECENT: usize = 8;

/// Connections and tables opened lately, newest first.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Recent {
    pub connections: Vec<String>,
    pub tables: Vec<RecentTable>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecentTable {
    pub connection: String,
    pub schema: Option<String>,
    pub name: String,
    pub view: bool,
}

/// Puts `entry` first, once.
pub fn remember<T: PartialEq>(list: &mut Vec<T>, entry: T) {
    list.retain(|e| *e != entry);
    list.insert(0, entry);
    list.truncate(RECENT);
}

/// A missing or damaged file gives the default; these files hold nothing that cannot be set again.
pub fn load<T: Default + for<'a> Deserialize<'a>>(name: &str) -> T {
    load_from(&dir().join(name))
}

fn load_from<T: Default + for<'a> Deserialize<'a>>(file: &Path) -> T {
    std::fs::read_to_string(file).ok().and_then(|text| toml::from_str(&text).ok()).unwrap_or_default()
}

pub fn save<T: Serialize>(name: &str, value: &T) {
    if let Err(e) = save_to(&dir().join(name), value) {
        eprintln!("cannot save {name}: {e}");
    }
}

fn save_to<T: Serialize>(file: &Path, value: &T) -> std::io::Result<()> {
    let text = toml::to_string_pretty(value).map_err(std::io::Error::other)?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = file.with_extension("tmp");
    std::fs::write(&temp, text)?;
    std::fs::rename(temp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_folder_is_copied_once_and_kept() {
        let root = std::env::temp_dir().join(format!("dbms-migrate-{}", std::process::id()));
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::create_dir_all(old.join("logs")).unwrap();
        for file in ["connections.toml", "settings.toml", "instance.lock"] {
            std::fs::write(old.join(file), file).unwrap();
        }
        copy_once(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("connections.toml")).unwrap(), "connections.toml");
        assert!(new.join("settings.toml").exists() && !new.join("instance.lock").exists());
        assert!(old.join("connections.toml").exists());
        std::fs::write(new.join("connections.toml"), "changed").unwrap();
        copy_once(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("connections.toml")).unwrap(), "changed");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_log_is_timed_one_line_each_and_rolls_over() {
        assert_eq!(utc(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc(1_798_761_599), "2026-12-31 23:59:59Z");
        assert_eq!(utc(1_835_395_200), "2028-02-29 00:00:00Z");
        let dir = std::env::temp_dir().join(format!("sqv-log-{}", std::process::id()));
        log_to(&dir, "one\ntwo").unwrap();
        assert!(std::fs::read_to_string(dir.join("app.log")).unwrap().ends_with("Z one two\n"));
        std::fs::write(dir.join("app.log"), vec![b'x'; 1_000_001]).unwrap();
        log_to(&dir, "three").unwrap();
        assert!(dir.join("app.old.log").exists());
        assert!(std::fs::metadata(dir.join("app.log")).unwrap().len() < 100);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_session_round_trips_and_history_skips_passwords() {
        let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/sqv-test-session.toml");
        let session = Session {
            active: 1,
            tabs: vec![SavedTab { title: "Query 1".into(), connection: None, sql: "SELECT 1;\n".into() }],
        };
        save_to(&file, &session).unwrap();
        assert_eq!(load_from::<Session>(&file), session);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(load_from::<Session>(&file), Session::default());

        let mut history = History::default();
        let run = |sql: &str, at| Run { sql: sql.into(), at, ok: true, ..Run::default() };
        for sql in ["SELECT 1", "CREATE USER a IDENTIFIED BY 'x'", "ALTER ROLE a PASSWORD 'x'", "SELECT 1"] {
            history.add(run(sql, 1000));
        }
        assert_eq!((history.entries.len(), history.recent(8).len()), (2, 1));

        // The old file held bare text; its entries are dated when first read, not dropped.
        let mut old: History = toml::from_str("entries = [\"SELECT 2\"]").unwrap();
        let now = 100 * 86_400;
        assert!(old.purge(30, now));
        assert_eq!((old.entries[0].at, old.entries.len()), (now, 1));
        old.add(run("SELECT 3", now - 31 * 86_400));
        old.add(run("SELECT 4", now - 29 * 86_400));
        assert!(old.purge(30, now));
        assert_eq!(old.entries.iter().map(|r| r.sql.as_str()).collect::<Vec<_>>(), ["SELECT 4", "SELECT 2"]);
        assert!(!old.purge(0, now + 1000 * 86_400));
        let text = toml::to_string(&old).unwrap();
        assert_eq!(toml::from_str::<History>(&text).unwrap().entries, old.entries);
        assert_eq!(stamp(1_798_761_599, 3600), "2027-01-01 00:59");

        let mut recent = Vec::new();
        for n in (0..12).chain([5]) {
            remember(&mut recent, n);
        }
        assert_eq!(recent, [5, 11, 10, 9, 8, 7, 6, 4]);
        let mut snippets = Snippets::default();
        for sql in ["-- all\nSELECT 1", "SELECT 2", "-- all\nSELECT 3"] {
            snippets.add(sql);
        }
        assert_eq!(snippets.entries.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["all", "SELECT 2"]);
    }
}
