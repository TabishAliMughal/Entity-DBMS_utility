//! Drivers with heavy native dependencies, each behind a cargo feature.

use std::path::Path;
use std::time::Duration;

use dbms_core::{ConnectionProfile, Driver, Engine, Result, Target};
use dbms_drivers::{Connection, Secrets};

#[cfg(feature = "duckdb")]
mod duckdb;
#[cfg(feature = "odbc")]
mod odbc;
#[cfg(feature = "oracle")]
mod oracle;

#[cfg(feature = "duckdb")]
pub use self::duckdb::DuckDbDriver;
#[cfg(feature = "odbc")]
pub use self::odbc::OdbcDriver;
#[cfg(feature = "oracle")]
pub use self::oracle::{OracleDriver, OracleOptions, set_oracle_client_dir};

/// Connects any profile: the engines of this crate here, everything else in `dbms_drivers`.
pub async fn connect(profile: &ConnectionProfile, secrets: &Secrets, known_hosts: &Path) -> Result<Connection> {
    let timeout = Duration::from_secs(profile.timeout_secs.max(1).into());
    let driver: Box<dyn Driver> = match (profile.engine, &profile.target) {
        #[cfg(feature = "duckdb")]
        (Engine::DuckDb, Target::File { path }) => Box::new(DuckDbDriver::open(path, profile.read_only, false).await?),
        #[cfg(feature = "odbc")]
        (Engine::Odbc, Target::Odbc { connection_string }) => {
            profile.validate()?;
            let password = secrets.password.as_deref();
            Box::new(OdbcDriver::connect(connection_string, password, profile.read_only, timeout).await?)
        }
        #[cfg(feature = "oracle")]
        (Engine::Oracle, Target::Host(host)) => {
            if host.ssh.is_some() || host.ca_file.is_some() || host.client_cert_file.is_some() {
                return Err(dbms_core::DbError::Unsupported(
                    "SSH tunnels and certificate files for Oracle; configure TLS in the Oracle client".into(),
                ));
            }
            let options = OracleOptions {
                host: host.host.clone(),
                port: host.port,
                user: host.user.clone(),
                password: secrets.password.clone().unwrap_or_default(),
                service: host.database.clone().unwrap_or_default(),
                tls: !matches!(host.tls, dbms_core::TlsMode::Disable | dbms_core::TlsMode::Prefer),
                read_only: profile.read_only,
            };
            Box::new(OracleDriver::connect(options, timeout).await?)
        }
        _ => return dbms_drivers::connect(profile, secrets, known_hosts).await,
    };
    Ok(driver.into())
}
