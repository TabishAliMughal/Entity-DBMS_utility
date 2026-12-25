//! Connection URLs such as `postgres://user:password@host:5432/database?sslmode=require`.

use percent_encoding::percent_decode_str;
use url::Url;

use crate::{DbError, Engine, HostTarget, HttpTarget, Result, Target, TlsMode};

/// What a connection URL says. The password is kept apart, as profiles never hold it.
#[derive(Debug, PartialEq)]
pub struct ParsedUrl {
    pub engine: Engine,
    pub target: Target,
    pub password: Option<String>,
}

// Errors never quote the text: it may hold a password.
fn wrong(why: &str) -> DbError {
    DbError::Other(format!("cannot read the URL: {why}"))
}

fn decoded(text: &str) -> Result<String> {
    percent_decode_str(text).decode_utf8().map(Into::into).map_err(|_| wrong("an escape is not UTF-8"))
}

fn tls(value: &str) -> Result<TlsMode> {
    Ok(match value.to_ascii_lowercase().replace('_', "-").as_str() {
        "disable" | "disabled" | "false" => TlsMode::Disable,
        "allow" | "prefer" | "preferred" => TlsMode::Prefer,
        "require" | "required" | "true" => TlsMode::Require,
        "verify-ca" => TlsMode::VerifyCa,
        "verify-full" | "verify-identity" => TlsMode::VerifyFull,
        // Guessing could connect with less protection than was asked for.
        _ => return Err(wrong("unknown TLS mode")),
    })
}

pub fn parse_url(text: &str) -> Result<ParsedUrl> {
    let text = text.trim().trim_matches(['"', '\'']);
    let text = text.strip_prefix("jdbc:").unwrap_or(text);
    let (scheme, rest) = text.split_once(':').ok_or_else(|| wrong("it has no scheme such as postgres://"))?;
    let (engine, port) = match scheme.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => (Engine::PostgreSql, 5432),
        "mysql" | "mariadb" => (Engine::MySql, 3306),
        "sqlserver" | "mssql" => (Engine::SqlServer, 1433),
        "oracle" => (Engine::Oracle, 1521),
        "clickhouse" => (Engine::ClickHouse, 8123),
        "libsql" => (Engine::LibSql, 0),
        "sqlite" | "file" => return file(Engine::Sqlite, rest),
        "duckdb" => return file(Engine::DuckDb, rest),
        _ => return Err(wrong("unknown scheme")),
    };
    let url = Url::parse(text).map_err(|e| wrong(&e.to_string()))?;
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    let mut user = decoded(url.username())?;
    let mut password = url.password().map(decoded).transpose()?;
    // An unescaped `#`, `?` or `/` in a password cuts the address short.
    if host.is_empty() || url.fragment().is_some() || (text.contains('@') && user.is_empty() && password.is_none()) {
        return Err(wrong("check the host, and write @ : / ? # in a user or password as %40 %3A %2F %3F %23"));
    }
    let database = Some(decoded(url.path().trim_matches('/'))?).filter(|d| !d.is_empty());
    let mut mode = TlsMode::Prefer;
    let (mut ca_file, mut token) = (None, None);
    for (key, value) in url.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "sslmode" | "ssl-mode" | "ssl_mode" => mode = tls(&value)?,
            "sslrootcert" | "ssl-ca" => ca_file = Some(value.into_owned().into()),
            "user" => user = value.into_owned(),
            "password" => password = Some(value.into_owned()),
            "authtoken" => token = Some(value.into_owned()),
            "database" | "databasename" if database.is_none() => return Err(wrong("put the database after the host")),
            _ => {}
        }
    }
    let target = if engine == Engine::LibSql {
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        let address = url.host_str().unwrap_or_default();
        password = token.or(password);
        Target::Http(HttpTarget { url: format!("libsql://{address}{port}{}", url.path()), ..Default::default() })
    } else {
        Target::Host(HostTarget {
            host: decoded(host)?,
            port: url.port().unwrap_or(port),
            user,
            database,
            tls: mode,
            ca_file,
            ..Default::default()
        })
    };
    Ok(ParsedUrl { engine, target, password })
}

fn file(engine: Engine, rest: &str) -> Result<ParsedUrl> {
    let rest = rest.split('?').next().unwrap_or_default();
    let mut path = rest.strip_prefix("//").unwrap_or(rest);
    // `sqlite:///C:/a.db` names a drive, `sqlite:///srv/a.db` a folder from the root.
    if path.starts_with('/') && path.as_bytes().get(2) == Some(&b':') {
        path = &path[1..];
    }
    if path.is_empty() {
        return Err(wrong("it names no file"));
    }
    Ok(ParsedUrl { engine, target: Target::File { path: decoded(path)?.into() }, password: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(text: &str) -> (Engine, HostTarget, Option<String>) {
        match parse_url(text).unwrap() {
            ParsedUrl { engine, target: Target::Host(h), password } => (engine, h, password),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn server_and_file_urls() {
        let (engine, h, password) = host("postgres://me:p%40ss%3A@db.example:6000/shop%20db?sslmode=verify-full");
        assert_eq!((engine, h.host.as_str(), h.port, h.user.as_str()), (Engine::PostgreSql, "db.example", 6000, "me"));
        assert_eq!(
            (h.database.as_deref(), h.tls, password.as_deref()),
            (Some("shop db"), TlsMode::VerifyFull, Some("p@ss:"))
        );
        let (engine, h, password) = host(" jdbc:mysql://[::1]/?user=root&ssl-mode=VERIFY_IDENTITY ");
        assert_eq!((engine, h.host.as_str(), h.port, h.user.as_str()), (Engine::MySql, "::1", 3306, "root"));
        assert_eq!((h.database, h.tls, password), (None, TlsMode::VerifyFull, None));

        let libsql = parse_url("libsql://db.turso.io?authToken=abc").unwrap();
        assert_eq!(libsql.password.as_deref(), Some("abc"));
        assert_eq!(
            libsql.target,
            Target::Http(HttpTarget { url: "libsql://db.turso.io".into(), ..Default::default() })
        );

        for (url, path) in
            [("sqlite:///C:/a%20b.db", "C:/a b.db"), ("sqlite:a.db", "a.db"), ("duckdb:///srv/x", "/srv/x")]
        {
            assert_eq!(parse_url(url).unwrap().target, Target::File { path: path.into() }, "{url}");
        }
    }

    #[test]
    fn bad_urls_are_refused_without_quoting_them() {
        for bad in [
            "db.example:5432",
            "ftp://h",
            "postgres:///db",
            "mysql://u:12#secret@h/d",
            "mysql://u:12?secret@h/d",
            "postgres://h?sslmode=secret",
            "sqlite://",
        ] {
            let error = parse_url(bad).unwrap_err().to_string();
            assert!(!error.contains("secret"), "{bad}: {error}");
        }
    }
}
