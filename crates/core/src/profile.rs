use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{DbError, Engine, Result};

/// A saved connection. Holds no secrets: passwords, tokens and passphrases live in the
/// Windows Credential Manager under `id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: String,
    pub name: String,
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    /// Statements that remove things are confirmed before they run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub production: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u32,
    pub target: Target,
}

fn default_timeout() -> u32 {
    15
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Target {
    Host(HostTarget),
    /// `path` of `:memory:` opens an in-memory database.
    File {
        path: PathBuf,
    },
    Http(HttpTarget),
    Odbc {
        connection_string: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostTarget {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub user: String,
    pub database: Option<String>,
    /// SQL Server named instance.
    pub instance: Option<String>,
    #[serde(default)]
    pub tls: TlsMode,
    pub ca_file: Option<PathBuf>,
    pub client_cert_file: Option<PathBuf>,
    pub client_key_file: Option<PathBuf>,
    pub ssh: Option<SshTunnel>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    #[default]
    VerifyFull,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SshTunnel {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Private key file; `None` means password authentication.
    pub key_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HttpTarget {
    pub url: String,
    pub account: Option<String>,
    pub user: Option<String>,
    pub database: Option<String>,
    pub warehouse: Option<String>,
    pub role: Option<String>,
    /// Snowflake key-pair authentication.
    pub key_file: Option<PathBuf>,
}

impl ConnectionProfile {
    /// Rejects profiles that would write a secret to disk. Call before saving.
    pub fn validate(&self) -> Result<()> {
        let leaked = match &self.target {
            Target::Odbc { connection_string } => connection_string.split(';').any(is_secret_key),
            Target::Http(http) => url_has_secret(&http.url),
            Target::Host(host) => host.host.contains('@'),
            Target::File { .. } => false,
        };
        if leaked {
            return Err(DbError::Other(
                "remove the password or token from the address; it is stored separately".into(),
            ));
        }
        Ok(())
    }
}

fn is_secret_key(pair: &str) -> bool {
    let Some((key, _)) = pair.split_once('=') else { return false };
    let key = key.trim().to_ascii_lowercase();
    ["pwd", "password", "token", "authtoken", "accesstoken", "secret", "apikey"].contains(&key.as_str())
}

fn url_has_secret(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let query = rest.split_once('?').map_or("", |(_, query)| query);
    authority.contains('@') || query.split('&').any(is_secret_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(target: Target) -> ConnectionProfile {
        ConnectionProfile {
            id: "1".into(),
            name: "test".into(),
            engine: Engine::PostgreSql,
            group: None,
            color: None,
            read_only: false,
            production: false,
            timeout_secs: 15,
            target,
        }
    }

    #[test]
    fn every_target_kind_round_trips_through_toml() {
        let targets = [
            Target::Host(HostTarget {
                host: "db".into(),
                port: 5432,
                ssh: Some(SshTunnel { host: "jump".into(), port: 22, user: "u".into(), key_file: None }),
                ..Default::default()
            }),
            Target::File { path: "a.db".into() },
            Target::Http(HttpTarget { url: "https://x.example".into(), ..Default::default() }),
            Target::Odbc { connection_string: "DSN=x;UID=me".into() },
        ];
        for target in targets {
            let p = profile(target);
            let text = toml::to_string(&p).unwrap();
            assert_eq!(toml::from_str::<ConnectionProfile>(&text).unwrap(), p, "{text}");
        }
    }

    #[test]
    fn secrets_in_addresses_are_rejected() {
        for bad in ["DSN=x;PWD=1", "Driver={x}; Password =1"] {
            assert!(profile(Target::Odbc { connection_string: bad.into() }).validate().is_err(), "{bad}");
        }
        for bad in ["https://u:p@h/", "libsql://h?authToken=1"] {
            let target = Target::Http(HttpTarget { url: bad.into(), ..Default::default() });
            assert!(profile(target).validate().is_err(), "{bad}");
        }
        assert!(profile(Target::Odbc { connection_string: "DSN=x;UID=me".into() }).validate().is_ok());
    }
}
