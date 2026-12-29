//! Saved connections and recent files in `connections.toml`; secrets in the Windows Credential Manager.

use std::path::{Path, PathBuf};

use dbms_core::{ConnectionProfile, DbError, Result};
use serde::{Deserialize, Serialize};

use crate::Secrets;

// The name the app had before it was Entity DBMS: passwords saved then stay readable.
const SERVICE: &str = "EntitySQLViewer";
const RECENT: usize = 20;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_files: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<ConnectionProfile>,
}

impl Store {
    /// A missing file is an empty store; a damaged one is an error so that it is not overwritten.
    pub fn load(file: &Path) -> Result<Self> {
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str(&text).map_err(|e| DbError::Other(format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(DbError::Other(format!("{}: {e}", file.display()))),
        }
    }

    pub fn save(&self, file: &Path) -> Result<()> {
        for profile in &self.connections {
            profile.validate()?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| DbError::Other(e.to_string()))?;
        let io = |e: std::io::Error| DbError::Other(format!("cannot save {}: {e}", file.display()));
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        // Written beside the file and renamed, so that a crash cannot leave half a file.
        let temp = file.with_extension("toml.tmp");
        std::fs::write(&temp, text).map_err(io)?;
        std::fs::rename(&temp, file).map_err(io)
    }

    pub fn add_recent_file(&mut self, path: &Path) {
        self.recent_files.retain(|p| p != path);
        self.recent_files.insert(0, path.to_owned());
        self.recent_files.truncate(RECENT);
    }
}

fn entry(id: &str, kind: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, &format!("{id}/{kind}")).map_err(credential_error)
}

fn credential_error(error: keyring::Error) -> DbError {
    DbError::Other(format!("credential store: {error}"))
}

fn read(id: &str, kind: &str) -> Result<Option<String>> {
    match entry(id, kind)?.get_password() {
        Ok(secret) => Ok(Some(secret)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(credential_error(e)),
    }
}

/// `None` removes the stored value.
fn write(id: &str, kind: &str, secret: Option<&str>) -> Result<()> {
    let entry = entry(id, kind)?;
    let done = match secret {
        Some(secret) => entry.set_password(secret),
        None => entry.delete_credential(),
    };
    match done {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(credential_error(e)),
    }
}

pub fn load_secrets(profile_id: &str) -> Result<Secrets> {
    Ok(Secrets { password: read(profile_id, "password")?, ssh: read(profile_id, "ssh")? })
}

/// Call with empty secrets to delete them along with a profile.
pub fn save_secrets(profile_id: &str, secrets: &Secrets) -> Result<()> {
    write(profile_id, "password", secrets.password.as_deref())?;
    write(profile_id, "ssh", secrets.ssh.as_deref())
}
