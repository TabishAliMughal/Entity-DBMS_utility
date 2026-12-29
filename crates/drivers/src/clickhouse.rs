//! ClickHouse over its HTTP interface. Rows arrive one JSON array per line and are streamed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use dbms_core::*;
use tokio::sync::mpsc;

use crate::common::{number, opt, text};
use crate::explain;
use crate::http::{self, Remote, RemoteSession, cancellable, map_err};

const D: Dialect = Dialect::ClickHouse;

#[derive(Clone, Debug, Default)]
pub struct ClickHouseOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: Option<String>,
    pub tls: TlsMode,
    pub ca_file: Option<PathBuf>,
    pub client_cert_file: Option<PathBuf>,
    pub client_key_file: Option<PathBuf>,
    pub read_only: bool,
}

#[derive(Clone)]
pub struct ClickHouseDriver {
    client: reqwest::Client,
    url: Arc<str>,
    options: Arc<ClickHouseOptions>,
    /// Set for a session: `USE` and temporary tables then carry over.
    session: Option<Arc<str>>,
    /// `param_pN` query parameters; set on the copy that runs a bound statement.
    params: Arc<[(String, String)]>,
}

/// Unique across the processes that share a server.
fn unique(prefix: &str, n: u64) -> String {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{prefix}-{}-{time}-{n}", std::process::id())
}

fn server_error(status: reqwest::StatusCode, message: String) -> DbError {
    let message = message.trim().to_owned();
    let has = |name: &str| message.contains(name);
    if has("(SYNTAX_ERROR)") {
        DbError::Syntax { message, line: None, column: None }
    } else if has("(AUTHENTICATION_FAILED)") || has("(REQUIRED_PASSWORD)") {
        DbError::Auth(message)
    } else if has("(ACCESS_DENIED)") || has("(READONLY)") {
        DbError::Permission(message)
    } else if has("(QUERY_WAS_CANCELLED)") {
        DbError::Cancelled
    } else {
        http::status_error(status, message)
    }
}

/// The type inside `Nullable(..)` and `LowCardinality(..)`.
fn inner(mut kind: &str) -> &str {
    while let Some(rest) = ["Nullable(", "LowCardinality("].iter().find_map(|w| kind.strip_prefix(w)) {
        kind = rest.strip_suffix(')').unwrap_or(rest);
    }
    kind
}

fn value(cell: serde_json::Value, kind: &str) -> Value {
    use serde_json::Value as J;
    let kind = inner(kind);
    let text = match cell {
        J::Null => return Value::Null,
        J::Bool(v) => return Value::Bool(v),
        J::String(s) => s,
        J::Number(n) => n.to_string(),
        other => return Value::Json(other.to_string()),
    };
    if kind.starts_with("UInt") {
        // 128 and 256 bit integers do not fit and stay exact as text.
        text.parse().map_or_else(|_| Value::Decimal(text), Value::UInt)
    } else if kind.starts_with("Int") {
        text.parse().map_or_else(|_| Value::Decimal(text), Value::Int)
    } else if kind.starts_with("Float") || kind.starts_with("BFloat") {
        text.parse().map_or_else(|_| Value::Text(text), Value::Float)
    } else if kind.starts_with("Decimal") {
        Value::Decimal(text)
    } else if kind.starts_with("Date") || kind.starts_with("Time") {
        Value::Temporal(text)
    } else {
        Value::Text(text)
    }
}

/// Splits the lines of `JSONCompactEachRowWithNamesAndTypes`.
#[derive(Default)]
struct Lines {
    names: Option<Vec<String>>,
    types: Vec<String>,
    rows: Vec<Row>,
}

impl Lines {
    /// Returns the columns when the type line completes the header. A line that is not an array
    /// is the server's error text, written after rows were already sent.
    fn push(&mut self, line: &[u8]) -> Result<Option<Vec<ResultColumn>>> {
        let line = String::from_utf8_lossy(line);
        let bad = || DbError::Other(line.trim().to_owned());
        if !line.starts_with('[') {
            return Err(bad());
        }
        if self.types.is_empty() {
            let header: Vec<String> = serde_json::from_str(&line).map_err(|_| bad())?;
            let Some(names) = &self.names else {
                self.names = Some(header);
                return Ok(None);
            };
            let columns =
                names.iter().zip(&header).map(|(n, t)| ResultColumn { name: n.clone(), data_type: t.clone() });
            let columns = columns.collect();
            self.types = header;
            return Ok(Some(columns));
        }
        let cells: Vec<serde_json::Value> = serde_json::from_str(&line).map_err(|_| bad())?;
        self.rows.push(cells.into_iter().zip(&self.types).map(|(c, t)| value(c, t)).collect());
        Ok(None)
    }
}

impl ClickHouseDriver {
    pub async fn connect(options: ClickHouseOptions, timeout: Duration) -> Result<Self> {
        let https = match options.tls {
            TlsMode::Disable => false,
            TlsMode::Prefer => matches!(options.port, 443 | 8443),
            _ => true,
        };
        let mut builder = http::client(timeout);
        if matches!(options.tls, TlsMode::Prefer | TlsMode::Require) {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let read = |path: &PathBuf| {
            std::fs::read(path).map_err(|e| DbError::Tls(format!("cannot read {}: {e}", path.display())))
        };
        if let Some(file) = &options.ca_file {
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&read(file)?).map_err(map_err)?);
        }
        if let (Some(cert), Some(key)) = (&options.client_cert_file, &options.client_key_file) {
            let mut pem = read(cert)?;
            pem.push(b'\n');
            pem.extend(read(key)?);
            builder = builder.identity(reqwest::Identity::from_pem(&pem).map_err(map_err)?);
        }
        let scheme = if https { "https" } else { "http" };
        // An IPv6 address needs brackets in a URL.
        let host = if options.host.contains(':') { format!("[{}]", options.host) } else { options.host.clone() };
        let url = format!("{scheme}://{host}:{}/", options.port).into();
        let driver = Self {
            client: http::build(builder)?,
            url,
            options: Arc::new(options),
            session: None,
            params: Arc::default(),
        };
        tokio::time::timeout(timeout, http::fetch(&driver, "SELECT 1"))
            .await
            .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))??;
        Ok(driver)
    }

    fn request(&self, sql: &str, query_id: &str) -> reqwest::RequestBuilder {
        let mut params = vec![
            ("query_id", query_id),
            ("default_format", "JSONCompactEachRowWithNamesAndTypes"),
            ("output_format_json_quote_64bit_integers", "1"),
            ("output_format_json_quote_decimals", "1"),
            ("output_format_json_quote_denormals", "1"),
        ];
        if let Some(database) = &self.options.database {
            params.push(("database", database));
        }
        // The server refuses writes and does not let a statement switch this back.
        if self.options.read_only {
            params.push(("readonly", "2"));
        }
        if let Some(session) = &self.session {
            params.push(("session_id", session));
        }
        params.extend(self.params.iter().map(|(name, value)| (name.as_str(), value.as_str())));
        // The written row count is only complete once the statement has ended.
        if dbms_core::sql::first_word(sql) == "INSERT" {
            params.push(("wait_end_of_query", "1"));
        }
        let mut request = self.client.post(&*self.url).query(&params).body(sql.to_owned());
        if !self.options.user.is_empty() {
            request = request.header("X-ClickHouse-User", &self.options.user);
        }
        if let Some(password) = &self.options.password {
            request = request.header("X-ClickHouse-Key", password);
        }
        request
    }

    async fn stream(&self, sql: &str, query_id: &str, size: usize, out: &mpsc::Sender<Batch>) -> Result<()> {
        let mut response = self.request(sql, query_id).send().await.map_err(map_err)?;
        let status = response.status();
        if !status.is_success() {
            return Err(server_error(status, response.text().await.map_err(map_err)?));
        }
        let written = response
            .headers()
            .get("x-clickhouse-summary")
            .and_then(|v| serde_json::from_slice::<serde_json::Value>(v.as_bytes()).ok())
            .and_then(|v| v["written_rows"].as_str()?.parse().ok())
            .unwrap_or(0);
        let (mut lines, mut pending, mut header) = (Lines::default(), Vec::new(), false);
        loop {
            let chunk = response.chunk().await.map_err(map_err)?;
            let end = chunk.is_none();
            pending.extend_from_slice(chunk.as_deref().unwrap_or_default());
            let complete =
                if end { pending.len() } else { pending.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1) };
            let text: Vec<u8> = pending.drain(..complete).collect();
            let mut at = 0;
            for line in text.split(|&b| b == b'\n') {
                if !line.is_empty() {
                    match lines.push(line) {
                        Ok(Some(columns)) => {
                            header = true;
                            if out.send(Batch::Columns(columns)).await.is_err() {
                                return Ok(());
                            }
                        }
                        Ok(None) => {}
                        // The rest of the message follows on the next lines.
                        Err(_) => {
                            let mut message = String::from_utf8_lossy(&text[at..]).into_owned();
                            while let Some(more) = response.chunk().await.map_err(map_err)? {
                                message.push_str(&String::from_utf8_lossy(&more));
                            }
                            return Err(server_error(status, message));
                        }
                    }
                }
                at += line.len() + 1;
                while lines.rows.len() >= size {
                    let rest = lines.rows.split_off(size);
                    if out.send(Batch::Rows(std::mem::replace(&mut lines.rows, rest))).await.is_err() {
                        return Ok(());
                    }
                }
            }
            if end {
                break;
            }
        }
        if !lines.rows.is_empty() {
            let _ = out.send(Batch::Rows(lines.rows)).await;
        } else if !header {
            let _ = out.send(Batch::Affected(written)).await;
        }
        Ok(())
    }

    async fn rows(&self, sql: &str) -> Result<Vec<Row>> {
        Ok(http::fetch(self, sql).await?.rows)
    }
}

#[async_trait]
impl Remote for ClickHouseDriver {
    async fn run(&self, sql: &str, opts: &QueryOpts, out: &mpsc::Sender<Batch>) -> Result<()> {
        let query_id = unique("sqv", opts.cancel.id());
        let done = cancellable(&opts.cancel, self.stream(sql, &query_id, opts.chunk_rows.max(1), out)).await;
        if matches!(done, Err(DbError::Cancelled)) {
            // Closing the connection does not stop every statement.
            let mut other = self.clone();
            other.session = None;
            let kill = format!("KILL QUERY WHERE query_id = {}", D.literal(&query_id));
            let request = other.request(&kill, &unique("sqv-kill", opts.cancel.id()));
            let _ = request.send().await;
        }
        done
    }
}

#[async_trait]
impl Driver for ClickHouseDriver {
    fn kind(&self) -> Engine {
        Engine::ClickHouse
    }

    async fn ping(&self) -> Result<ServerInfo> {
        let rows = self.rows("SELECT version()").await?;
        Ok(ServerInfo { version: rows.first().map(|r| text(r, 0)).unwrap_or_default(), flavour: None })
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let database = match scope.schema.as_ref().or(scope.database.as_ref()) {
            Some(name) => name.clone(),
            None => self.rows("SELECT currentDatabase()").await?.first().map(|r| text(r, 0)).unwrap_or_default(),
        };
        let of = D.literal(&database);
        let tables = self
            .rows(&format!(
                "SELECT name, engine, total_rows, total_bytes, comment, as_select, primary_key FROM system.tables \
                 WHERE database = {of} AND NOT is_temporary ORDER BY name"
            ))
            .await?;
        let columns = self
            .rows(&format!(
                "SELECT table, name, type, default_kind, default_expression, comment FROM system.columns \
                 WHERE database = {of} ORDER BY table, position"
            ))
            .await?;
        let indexes = self
            .rows(&format!(
                "SELECT table, name, type, expr FROM system.data_skipping_indices WHERE database = {of} \
                 ORDER BY table, name"
            ))
            .await?;
        let mut schema = Schema { name: database.clone(), ..Default::default() };
        for t in &tables {
            let name = text(t, 0);
            let engine = text(t, 1);
            let own: Vec<Column> = columns
                .iter()
                .filter(|c| text(c, 0) == name)
                .map(|c| {
                    let data_type = text(c, 2);
                    let expression = opt(c, 4).filter(|e| !e.is_empty());
                    let generated = matches!(text(c, 3).as_str(), "MATERIALIZED" | "ALIAS");
                    Column {
                        name: text(c, 1),
                        nullable: data_type.starts_with("Nullable(")
                            || data_type.starts_with("LowCardinality(Nullable("),
                        default: expression.clone().filter(|_| !generated),
                        generated: expression.filter(|_| generated),
                        comment: opt(c, 5).filter(|c| !c.is_empty()),
                        data_type,
                        ..Default::default()
                    }
                })
                .collect();
            if engine.ends_with("View") {
                let materialized = engine == "MaterializedView";
                schema.views.push(View { name, columns: own, definition: text(t, 5), materialized });
                continue;
            }
            // Some versions report the key in parentheses, as it was written.
            let key = text(t, 6);
            let key = key.strip_prefix('(').and_then(|k| k.strip_suffix(')')).unwrap_or(&key);
            let primary_key =
                key.split(", ").filter(|part| own.iter().any(|c| c.name == *part)).map(str::to_owned).collect();
            let skipping = indexes
                .iter()
                .filter(|i| text(i, 0) == name)
                .map(|i| Index {
                    name: text(i, 1),
                    columns: vec![IndexColumn { name: text(i, 3), descending: false }],
                    kind: opt(i, 2),
                    ..Default::default()
                })
                .collect();
            schema.tables.push(Table {
                schema: Some(database.clone()),
                columns: own,
                primary_key,
                indexes: skipping,
                row_estimate: number(t, 2),
                size_bytes: number(t, 3),
                comment: opt(t, 4).filter(|c| !c.is_empty()),
                engine: Some(engine),
                name,
                ..Default::default()
            });
        }
        let functions =
            self.rows("SELECT name FROM system.functions WHERE origin = 'SQLUserDefined' ORDER BY name").await;
        schema.routines =
            functions.unwrap_or_default().iter().map(|r| Routine { name: text(r, 0), function: true }).collect();
        Ok(Catalog { schemas: vec![schema] })
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        http::query(self, sql, opts).await
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        http::execute(self, sql).await
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let params = params.iter().enumerate().map(|(i, value)| {
            let text = match value {
                Value::Null => "\\N".to_owned(),
                Value::Bytes(_) => return Err(DbError::Unsupported("binding binary values in ClickHouse".into())),
                // The server reads a parameter as one field of tab separated input.
                other => dbms_core::transfer::plain(other)
                    .unwrap_or_default()
                    .replace('\\', "\\\\")
                    .replace('\t', "\\t")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r"),
            };
            Ok((format!("param_p{}", i + 1), text))
        });
        let mut bound = self.clone();
        bound.params = params.collect::<Result<Vec<_>>>()?.into();
        http::execute(&bound, sql).await
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        let mut session = self.clone();
        session.session = Some(unique("sqv-session", CancelToken::new().id()).into());
        Ok(Box::new(RemoteSession(session)))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        let rows = self.rows(&format!("EXPLAIN json = 1, indexes = 1 {sql}")).await?;
        explain::node_type_json(&rows.iter().map(|r| text(r, 0)).collect::<String>())
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let sql = match object.kind {
            ObjectKind::Table | ObjectKind::View => {
                format!("SHOW CREATE TABLE {}", D.qualify(object.schema.as_deref(), &object.name))
            }
            ObjectKind::Routine => {
                format!("SELECT create_query FROM system.functions WHERE name = {}", D.literal(&object.name))
            }
            _ => return Err(DbError::Unsupported("this object kind in ClickHouse".into())),
        };
        let script = self.rows(&sql).await?.first().and_then(|r| opt(r, 0));
        script.map(|s| format!("{s};")).ok_or_else(|| DbError::Other(format!("no object named {}", object.name)))
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        crate::admin::stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Ok(Box::new(crate::admin::SqlAdmin(self)))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        // The running statement watches the token and kills itself on the server.
        token.mark_cancelled();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_become_typed_rows_and_late_errors() {
        let mut lines = Lines::default();
        assert!(lines.push(br#"["a","b","c"]"#).unwrap().is_none());
        let columns = lines.push(br#"["Nullable(UInt64)","Decimal(10, 2)","Array(Int8)"]"#).unwrap().unwrap();
        assert_eq!(columns.len(), 3);
        lines.push(br#"["18446744073709551615","1.50",[1,2]]"#).unwrap();
        lines.push(br#"[null,"0",[]]"#).unwrap();
        assert_eq!(lines.rows[0], [Value::UInt(u64::MAX), Value::Decimal("1.50".into()), Value::Json("[1,2]".into())]);
        assert_eq!(lines.rows[1][0], Value::Null);
        assert!(lines.push(b"Code: 395. DB::Exception: boom").is_err());
    }
}
