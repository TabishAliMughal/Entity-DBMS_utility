//! Database drivers. One module per engine family; all implement `dbms_core::Driver`.

pub mod admin;
mod clickhouse;
mod common;
mod connect;
mod explain;
mod http;
mod mssql;
mod mysql;
mod postgres;
pub mod schemas;
pub mod service;
mod snowflake;
mod sqlite;
mod sqlite_ddl;
mod sqlite_http;
pub mod store;
mod tunnel;
pub mod update;

pub use clickhouse::{ClickHouseDriver, ClickHouseOptions};
pub use connect::{Connection, Secrets, connect};
pub use mssql::MsSqlDriver;
pub use mysql::MySqlDriver;
pub use postgres::PostgresDriver;
pub use snowflake::{SnowflakeAuth, SnowflakeDriver, SnowflakeOptions};
pub use sqlite::SqliteDriver;
pub use sqlite_http::SqliteHttpDriver;
pub use tunnel::{Tunnel, trust_host_key};
