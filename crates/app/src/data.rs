//! What the app keeps on disk, in `%APPDATA%\EntitySQLViewer` (`SQV_DATA_DIR` moves it).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const HISTORY: usize = 200;

pub fn dir() -> PathBuf {
    std::env::var_os("SQV_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from).join("EntitySQLViewer")
    })
}

pub fn connections_file() -> PathBuf {
    dir().join("connections.toml")
}

pub fn known_hosts_file() -> PathBuf {
    dir().join("known_hosts")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub dark: bool,
    /// Rows a result keeps.
    pub row_limit: usize,
    pub inspector: bool,
    pub sidebar: bool,
    pub history: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { dark: true, row_limit: 1000, inspector: true, sidebar: true, history: true }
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

/// Statements that were run, newest first. SQL text only.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    pub entries: Vec<String>,
}

impl History {
    pub fn add(&mut self, sql: &str) {
        // Statements that set a password are not written to disk.
        let lower = sql.to_ascii_lowercase();
        if lower.contains("password") || lower.contains("identified ") {
            return;
        }
        self.entries.retain(|e| e != sql);
        self.entries.insert(0, sql.to_owned());
        self.entries.truncate(HISTORY);
    }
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
        for sql in ["SELECT 1", "CREATE USER a IDENTIFIED BY 'x'", "ALTER ROLE a PASSWORD 'x'", "SELECT 1"] {
            history.add(sql);
        }
        assert_eq!(history.entries, ["SELECT 1"]);
    }
}
