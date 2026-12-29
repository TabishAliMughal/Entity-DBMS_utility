use serde::{Deserialize, Serialize};

/// Every supported server or file engine. Flavours of one family are detected after connecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    MySql,
    MariaDb,
    Percona,
    TiDb,
    AuroraMySql,
    RdsMySql,
    PostgreSql,
    CockroachDb,
    YugabyteDb,
    AuroraPostgres,
    RdsPostgres,
    Redshift,
    SqlServer,
    AzureSql,
    Sqlite,
    LibSql,
    D1,
    DuckDb,
    Oracle,
    ClickHouse,
    Snowflake,
    Odbc,
}

/// SQL dialect: quoting, DDL syntax and literal rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialect {
    MySql,
    Postgres,
    Redshift,
    MsSql,
    Sqlite,
    DuckDb,
    Oracle,
    ClickHouse,
    Snowflake,
    Ansi,
}

/// What a connected driver can do. Views read this; nothing outside drivers branches on the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub has_users: bool,
    pub has_server_status: bool,
    pub has_index_stats: bool,
    pub has_query_stats: bool,
    pub has_explain: bool,
    pub has_tunnel: bool,
    pub transactional_ddl: bool,
    pub enforced_fks: bool,
    pub file_based: bool,
    pub has_schemas: bool,
    /// Gives the `CREATE` script of an object.
    pub has_ddl: bool,
}

impl Engine {
    pub const ALL: [Engine; 22] = {
        use Engine::*;
        [
            MySql,
            MariaDb,
            Percona,
            TiDb,
            AuroraMySql,
            RdsMySql,
            PostgreSql,
            CockroachDb,
            YugabyteDb,
            AuroraPostgres,
            RdsPostgres,
            Redshift,
            SqlServer,
            AzureSql,
            Sqlite,
            LibSql,
            D1,
            DuckDb,
            Oracle,
            ClickHouse,
            Snowflake,
            Odbc,
        ]
    };

    pub fn name(self) -> &'static str {
        use Engine::*;
        match self {
            MySql => "MySQL",
            MariaDb => "MariaDB",
            Percona => "Percona Server",
            TiDb => "TiDB",
            AuroraMySql => "Aurora MySQL",
            RdsMySql => "Amazon RDS for MySQL",
            PostgreSql => "PostgreSQL",
            CockroachDb => "CockroachDB",
            YugabyteDb => "YugabyteDB",
            AuroraPostgres => "Aurora PostgreSQL",
            RdsPostgres => "Amazon RDS for PostgreSQL",
            Redshift => "Amazon Redshift",
            SqlServer => "SQL Server",
            AzureSql => "Azure SQL",
            Sqlite => "SQLite",
            LibSql => "libSQL / Turso",
            D1 => "Cloudflare D1",
            DuckDb => "DuckDB",
            Oracle => "Oracle",
            ClickHouse => "ClickHouse",
            Snowflake => "Snowflake",
            Odbc => "ODBC",
        }
    }

    /// Shipped without a test run against the real service; the UI labels these "untested".
    pub fn is_untested(self) -> bool {
        use Engine::*;
        matches!(self, Snowflake | Redshift | AzureSql | LibSql | D1)
    }

    pub fn default_port(self) -> Option<u16> {
        use Engine::*;
        Some(match self {
            MySql | MariaDb | Percona | AuroraMySql | RdsMySql => 3306,
            TiDb => 4000,
            PostgreSql | AuroraPostgres | RdsPostgres => 5432,
            CockroachDb => 26257,
            YugabyteDb => 5433,
            Redshift => 5439,
            SqlServer | AzureSql => 1433,
            Oracle => 1521,
            ClickHouse => 8123,
            Sqlite | LibSql | D1 | DuckDb | Snowflake | Odbc => return None,
        })
    }

    pub fn dialect(self) -> Dialect {
        use Engine::*;
        match self {
            MySql | MariaDb | Percona | TiDb | AuroraMySql | RdsMySql => Dialect::MySql,
            PostgreSql | CockroachDb | YugabyteDb | AuroraPostgres | RdsPostgres => Dialect::Postgres,
            Redshift => Dialect::Redshift,
            SqlServer | AzureSql => Dialect::MsSql,
            Sqlite | LibSql | D1 => Dialect::Sqlite,
            DuckDb => Dialect::DuckDb,
            Oracle => Dialect::Oracle,
            ClickHouse => Dialect::ClickHouse,
            Snowflake => Dialect::Snowflake,
            Odbc => Dialect::Ansi,
        }
    }

    /// Capabilities claimed for the engine (PRD section 10); a driver may narrow them after connecting.
    pub fn capabilities(self) -> Capabilities {
        use Engine::*;
        let server = Capabilities {
            has_users: true,
            has_server_status: true,
            has_index_stats: true,
            has_query_stats: true,
            has_explain: true,
            has_tunnel: true,
            enforced_fks: true,
            has_ddl: true,
            ..Capabilities::default()
        };
        let file = Capabilities {
            has_explain: true,
            transactional_ddl: true,
            enforced_fks: true,
            has_ddl: true,
            ..Capabilities::default()
        };
        match self {
            MySql | MariaDb | Percona | TiDb | AuroraMySql | RdsMySql => server,
            PostgreSql | CockroachDb | YugabyteDb | AuroraPostgres | RdsPostgres | SqlServer | AzureSql => {
                Capabilities { transactional_ddl: true, has_schemas: true, ..server }
            }
            Redshift => Capabilities {
                transactional_ddl: true,
                has_schemas: true,
                has_index_stats: false,
                enforced_fks: false,
                ..server
            },
            Oracle => Capabilities { has_schemas: true, ..server },
            ClickHouse => Capabilities { has_index_stats: false, enforced_fks: false, ..server },
            Snowflake => Capabilities {
                has_index_stats: false,
                has_tunnel: false,
                enforced_fks: false,
                has_schemas: true,
                ..server
            },
            Sqlite => Capabilities { file_based: true, ..file },
            DuckDb => Capabilities { file_based: true, has_schemas: true, ..file },
            LibSql => file,
            D1 => Capabilities { transactional_ddl: false, ..file },
            Odbc => Capabilities { enforced_fks: true, has_schemas: true, ..Capabilities::default() },
        }
    }
}

impl Dialect {
    /// Quotes an identifier so that any name is safe to splice into SQL.
    pub fn quote(self, ident: &str) -> String {
        match self {
            Dialect::MySql => format!("`{}`", ident.replace('`', "``")),
            Dialect::ClickHouse => format!("`{}`", ident.replace('\\', "\\\\").replace('`', "``")),
            Dialect::MsSql => format!("[{}]", ident.replace(']', "]]")),
            _ => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// The placeholder of the `n`th bound value, counting from 1. ClickHouse names the value's type.
    pub fn placeholder(self, n: usize, value: &crate::Value) -> String {
        use crate::Value as V;
        match self {
            Dialect::Postgres | Dialect::Redshift => format!("${n}"),
            Dialect::MsSql => format!("@P{n}"),
            Dialect::Oracle => format!(":{n}"),
            Dialect::ClickHouse => {
                let kind = match value {
                    V::Bool(_) => "Bool",
                    V::Int(_) => "Int64",
                    V::UInt(_) => "UInt64",
                    V::Float(_) => "Float64",
                    _ => "String",
                };
                format!("{{p{n}:{kind}}}")
            }
            _ => "?".into(),
        }
    }

    pub fn qualify(self, schema: Option<&str>, name: &str) -> String {
        match schema {
            Some(schema) => format!("{}.{}", self.quote(schema), self.quote(name)),
            None => self.quote(name),
        }
    }

    /// `database.schema.table` on PostgreSQL and SQL Server, when the database is known; else
    /// `qualify`. MySQL calls its databases schemas, so there the schema already names it.
    pub fn qualify_in(self, database: &str, schema: Option<&str>, name: &str) -> String {
        let named = self.qualify(schema, name);
        match self {
            Dialect::Postgres | Dialect::MsSql if !database.is_empty() && schema.is_some() => {
                format!("{}.{named}", self.quote(database))
            }
            _ => named,
        }
    }

    /// A string literal. MySQL, ClickHouse and Snowflake also treat backslash as an escape.
    pub fn literal(self, text: &str) -> String {
        let text = match self {
            Dialect::MySql | Dialect::ClickHouse | Dialect::Snowflake => text.replace('\\', "\\\\"),
            _ => text.to_owned(),
        };
        let prefix = if self == Dialect::MsSql { "N" } else { "" };
        format!("{prefix}'{}'", text.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_cannot_be_broken_out_of() {
        assert_eq!(Dialect::MySql.quote("a`b"), "`a``b`");
        assert_eq!(Dialect::Postgres.quote("a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::MsSql.quote("a]b"), "[a]]b]");
        assert_eq!(Dialect::ClickHouse.quote("a\\`b"), "`a\\\\``b`");
        assert_eq!(Dialect::MySql.literal("a\\'b"), "'a\\\\''b'");
        assert_eq!(Dialect::Postgres.literal("a\\'b"), "'a\\''b'");
        assert_eq!(Dialect::MsSql.qualify(Some("dbo"), "t"), "[dbo].[t]");
        assert_eq!(Dialect::Postgres.qualify_in("d", Some("public"), "t"), "\"d\".\"public\".\"t\"");
        assert_eq!(Dialect::MySql.qualify_in("d", Some("d"), "t"), "`d`.`t`");
    }

    #[test]
    fn capabilities_follow_the_engine_matrix() {
        for engine in Engine::ALL {
            let c = engine.capabilities();
            assert_eq!(c.file_based, matches!(engine, Engine::Sqlite | Engine::DuckDb), "{engine:?}");
            if c.file_based {
                assert!(!c.has_users && !c.has_tunnel && !c.has_server_status, "{engine:?}");
            }
        }
        assert!(!Engine::Odbc.capabilities().has_explain && !Engine::Odbc.capabilities().has_ddl);
        assert!(Engine::Snowflake.is_untested() && !Engine::PostgreSql.is_untested());
    }
}
