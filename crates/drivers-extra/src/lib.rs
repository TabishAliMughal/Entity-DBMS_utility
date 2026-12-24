//! Drivers with heavy native dependencies, each behind a cargo feature.

use std::path::Path;

use sqv_core::{ConnectionProfile, Result};
use sqv_drivers::{Connection, Secrets};

#[cfg(feature = "duckdb")]
mod duckdb;

#[cfg(feature = "duckdb")]
pub use self::duckdb::DuckDbDriver;

/// Connects any profile: the engines of this crate here, everything else in `sqv_drivers`.
pub async fn connect(profile: &ConnectionProfile, secrets: &Secrets, known_hosts: &Path) -> Result<Connection> {
    #[cfg(feature = "duckdb")]
    if let (sqv_core::Engine::DuckDb, sqv_core::Target::File { path }) = (profile.engine, &profile.target) {
        let driver = DuckDbDriver::open(path, profile.read_only, false).await?;
        let driver: Box<dyn sqv_core::Driver> = Box::new(driver);
        return Ok(driver.into());
    }
    sqv_drivers::connect(profile, secrets, known_hosts).await
}
