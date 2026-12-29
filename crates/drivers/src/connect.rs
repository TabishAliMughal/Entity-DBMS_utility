//! Turns a saved profile and its secrets into a connected driver.

use std::path::Path;
use std::time::Duration;

use dbms_core::{ConnectionProfile, DbError, Dialect, Driver, Engine, HostTarget, Result, Target, TlsMode};
use sqlx::mysql::{MySqlConnectOptions, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgSslMode};

use tiberius::{AuthMethod, Config, EncryptionLevel};

use crate::{
    ClickHouseDriver, ClickHouseOptions, MsSqlDriver, MySqlDriver, PostgresDriver, SnowflakeAuth, SnowflakeDriver,
    SnowflakeOptions, SqliteDriver, SqliteHttpDriver, Tunnel,
};

/// What is kept in the credential store rather than in the profile.
#[derive(Clone, Default)]
pub struct Secrets {
    pub password: Option<String>,
    /// SSH password, or the passphrase of the SSH key file.
    pub ssh: Option<String>,
}

pub struct Connection {
    pub driver: Box<dyn Driver>,
    _tunnel: Option<Tunnel>,
}

/// `known_hosts` is the app's list of accepted SSH host keys.
pub async fn connect(profile: &ConnectionProfile, secrets: &Secrets, known_hosts: &Path) -> Result<Connection> {
    profile.validate()?;
    // sqlx builds rustls with ring and tiberius with aws-lc, so rustls cannot pick one itself and panics.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let timeout = Duration::from_secs(profile.timeout_secs.max(1).into());
    let dialect = profile.engine.dialect();
    match &profile.target {
        Target::File { path } if dialect == Dialect::Sqlite => {
            let driver = SqliteDriver::open(path, profile.read_only, false, timeout).await?;
            Ok(Connection { driver: Box::new(driver), _tunnel: None })
        }
        Target::Host(target)
            if matches!(
                dialect,
                Dialect::MySql | Dialect::Postgres | Dialect::Redshift | Dialect::MsSql | Dialect::ClickHouse
            ) =>
        {
            let tunnel = match &target.ssh {
                Some(_) if target.tls == TlsMode::VerifyFull => {
                    return Err(DbError::Tls(
                        "the server name cannot be verified through an SSH tunnel; choose verify-ca".into(),
                    ));
                }
                Some(ssh) => Some(
                    Tunnel::open(ssh, secrets.ssh.as_deref(), known_hosts, &target.host, target.port, timeout).await?,
                ),
                None => None,
            };
            let (host, port) = match &tunnel {
                Some(tunnel) => ("127.0.0.1", tunnel.local_port),
                None => (target.host.as_str(), target.port),
            };
            let password = secrets.password.as_deref();
            let driver: Box<dyn Driver> = if dialect == Dialect::ClickHouse {
                let options = ClickHouseOptions {
                    host: host.to_owned(),
                    port,
                    user: target.user.clone(),
                    password: secrets.password.clone(),
                    database: target.database.clone(),
                    tls: target.tls,
                    ca_file: target.ca_file.clone(),
                    client_cert_file: target.client_cert_file.clone(),
                    client_key_file: target.client_key_file.clone(),
                    read_only: profile.read_only,
                };
                Box::new(ClickHouseDriver::connect(options, timeout).await?)
            } else if dialect == Dialect::MsSql {
                let config = mssql_config(target, host, port, password)?;
                Box::new(MsSqlDriver::connect(config, &target.host, timeout).await?)
            } else if dialect == Dialect::MySql {
                let options = mysql_options(target, host, port, password);
                Box::new(MySqlDriver::connect(options, &target.host, timeout, profile.read_only).await?)
            } else {
                let mut options = pg_options(target, host, port, password);
                if profile.read_only {
                    options = options.options([("default_transaction_read_only", "on")]);
                }
                Box::new(PostgresDriver::connect(options, &target.host, timeout).await?)
            };
            Ok(Connection { driver, _tunnel: tunnel })
        }
        Target::Http(http) => {
            let token = secrets.password.clone();
            let account = http.account.clone().unwrap_or_default();
            let driver: Box<dyn Driver> = match profile.engine {
                Engine::LibSql => {
                    Box::new(SqliteHttpDriver::libsql(&http.url, token, profile.read_only, timeout).await?)
                }
                Engine::D1 => {
                    let database = http.database.clone().unwrap_or_default();
                    let driver =
                        SqliteHttpDriver::d1(&http.url, &account, &database, token, profile.read_only, timeout);
                    Box::new(driver.await?)
                }
                Engine::Snowflake => {
                    let auth = match (&http.key_file, token) {
                        (Some(file), _) => SnowflakeAuth::KeyPair(file.clone()),
                        (None, Some(token)) => SnowflakeAuth::Token(token),
                        (None, None) => return Err(DbError::Auth("enter a token or choose a key file".into())),
                    };
                    let options = SnowflakeOptions {
                        url: http.url.clone(),
                        account,
                        user: http.user.clone().unwrap_or_default(),
                        database: http.database.clone(),
                        warehouse: http.warehouse.clone(),
                        role: http.role.clone(),
                    };
                    Box::new(SnowflakeDriver::connect(options, auth, profile.read_only, timeout).await?)
                }
                other => return Err(DbError::Unsupported(format!("connecting to {} by URL", other.name()))),
            };
            Ok(Connection { driver, _tunnel: None })
        }
        _ => Err(DbError::Unsupported(format!("connecting to {} this way yet", profile.engine.name()))),
    }
}

fn mssql_config(target: &HostTarget, host: &str, port: u16, password: Option<&str>) -> Result<Config> {
    if target.client_cert_file.is_some() {
        return Err(DbError::Unsupported("client certificates on SQL Server".into()));
    }
    let mut config = Config::new();
    config.host(host);
    config.port(port);
    // No user name means the Windows account the app runs as.
    config.authentication(match target.user.as_str() {
        #[cfg(windows)]
        "" => AuthMethod::Integrated,
        user => AuthMethod::sql_server(user, password.unwrap_or_default()),
    });
    if let Some(database) = &target.database {
        config.database(database);
    }
    match target.tls {
        TlsMode::Disable => config.encryption(EncryptionLevel::NotSupported),
        // Encrypted without checking the certificate, as the other engines do in these modes.
        TlsMode::Prefer | TlsMode::Require => {
            config.encryption(EncryptionLevel::Required);
            config.trust_cert();
        }
        // The client always checks the name too, so verify-ca is as strict as verify-full.
        TlsMode::VerifyCa | TlsMode::VerifyFull => {
            config.encryption(EncryptionLevel::Required);
            if let Some(file) = &target.ca_file {
                config.trust_cert_ca(file.display());
            }
        }
    }
    Ok(config)
}

fn pg_options(target: &HostTarget, host: &str, port: u16, password: Option<&str>) -> PgConnectOptions {
    let mode = match target.tls {
        TlsMode::Disable => PgSslMode::Disable,
        TlsMode::Prefer => PgSslMode::Prefer,
        TlsMode::Require => PgSslMode::Require,
        TlsMode::VerifyCa => PgSslMode::VerifyCa,
        TlsMode::VerifyFull => PgSslMode::VerifyFull,
    };
    // Built from empty values so that PG* environment variables and .pgpass do not change the target.
    let mut options =
        PgConnectOptions::new_without_pgpass().host(host).port(port).username(&target.user).ssl_mode(mode);
    if let Some(password) = password {
        options = options.password(password);
    }
    if let Some(database) = &target.database {
        options = options.database(database);
    }
    if let Some(file) = &target.ca_file {
        options = options.ssl_root_cert(file);
    }
    if let Some(file) = &target.client_cert_file {
        options = options.ssl_client_cert(file);
    }
    if let Some(file) = &target.client_key_file {
        options = options.ssl_client_key(file);
    }
    options
}

fn mysql_options(target: &HostTarget, host: &str, port: u16, password: Option<&str>) -> MySqlConnectOptions {
    let mode = match target.tls {
        TlsMode::Disable => MySqlSslMode::Disabled,
        TlsMode::Prefer => MySqlSslMode::Preferred,
        TlsMode::Require => MySqlSslMode::Required,
        TlsMode::VerifyCa => MySqlSslMode::VerifyCa,
        TlsMode::VerifyFull => MySqlSslMode::VerifyIdentity,
    };
    let mut options = MySqlConnectOptions::new().host(host).port(port).username(&target.user).ssl_mode(mode);
    if let Some(password) = password {
        options = options.password(password);
    }
    if let Some(database) = &target.database {
        options = options.database(database);
    }
    if let Some(file) = &target.ca_file {
        options = options.ssl_ca(file);
    }
    if let Some(file) = &target.client_cert_file {
        options = options.ssl_client_cert(file);
    }
    if let Some(file) = &target.client_key_file {
        options = options.ssl_client_key(file);
    }
    options
}

/// A driver that needs no tunnel, for the engines connected outside this crate.
impl From<Box<dyn Driver>> for Connection {
    fn from(driver: Box<dyn Driver>) -> Self {
        Self { driver, _tunnel: None }
    }
}
