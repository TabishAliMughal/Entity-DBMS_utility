//! SQLite over HTTP: libSQL / Turso (the Hrana pipeline) and Cloudflare D1 (REST). Both read their
//! schema as SQLite does. A result arrives whole, so very large ones need a LIMIT.
// shortcut: no row streaming; use Hrana's cursor endpoint if large libSQL results matter.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use dbms_core::*;
use serde_json::{Value as Json, json};
use tokio::sync::{Mutex, mpsc};

use crate::common::{opt, text};
use crate::http::{self, Remote, RemoteSession, cancellable, map_err};
use crate::sqlite::{self, Fetch, plan_tree};

const D1_API: &str = "https://api.cloudflare.com/client/v4";

/// The server side of a libSQL session.
#[derive(Default)]
struct Stream {
    baton: Option<String>,
    base_url: Option<String>,
}

#[derive(Clone)]
pub struct SqliteHttpDriver {
    client: reqwest::Client,
    engine: Engine,
    /// The libSQL server, or the D1 database's endpoint.
    url: Arc<str>,
    token: Option<Arc<str>>,
    stream: Option<Arc<Mutex<Stream>>>,
    read_only: bool,
    /// Values of the statement's placeholders; set on the copy that runs it.
    args: Arc<[Value]>,
}

struct Answer {
    columns: Vec<ResultColumn>,
    rows: Vec<Row>,
    affected: u64,
}

fn statement_error(message: String) -> DbError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("syntax error") || lower.contains("incomplete input") || lower.contains("parse error") {
        DbError::Syntax { message, line: None, column: None }
    } else if lower.contains("not authorized") || lower.contains("sqlite_auth") || lower.contains("readonly") {
        DbError::Permission(message)
    } else {
        DbError::Other(message)
    }
}

fn hrana_value(cell: &Json) -> Value {
    let string = || cell["value"].as_str().unwrap_or_default();
    match cell["type"].as_str() {
        Some("integer") => string().parse().map_or_else(|_| Value::Decimal(string().to_owned()), Value::Int),
        Some("float") => cell["value"].as_f64().map_or(Value::Null, Value::Float),
        Some("text") => Value::Text(string().to_owned()),
        Some("blob") => {
            let data = cell["base64"].as_str().unwrap_or_default().trim_end_matches('=');
            Value::Bytes(STANDARD_NO_PAD.decode(data).unwrap_or_default())
        }
        _ => Value::Null,
    }
}

fn hrana_argument(value: &Value) -> Json {
    match value {
        Value::Null => json!({ "type": "null" }),
        Value::Bool(v) => json!({ "type": "integer", "value": u8::from(*v).to_string() }),
        Value::Int(v) => json!({ "type": "integer", "value": v.to_string() }),
        Value::Float(v) if v.is_finite() => json!({ "type": "float", "value": v }),
        Value::Bytes(v) => json!({ "type": "blob", "base64": STANDARD_NO_PAD.encode(v) }),
        other => json!({ "type": "text", "value": dbms_core::transfer::plain(other) }),
    }
}

/// D1 takes its parameters as strings and converts them by the column.
fn d1_argument(value: &Value) -> Result<Json> {
    match value {
        Value::Null => Ok(Json::Null),
        Value::Bool(v) => Ok(json!(u8::from(*v).to_string())),
        Value::Bytes(_) => Err(DbError::Unsupported("binding binary values on D1".into())),
        other => Ok(json!(dbms_core::transfer::plain(other))),
    }
}

fn hrana_answer(result: &Json) -> Answer {
    let list = |key: &str| result[key].as_array().map(Vec::as_slice).unwrap_or_default();
    let columns = list("cols")
        .iter()
        .map(|c| ResultColumn {
            name: c["name"].as_str().unwrap_or_default().to_owned(),
            data_type: c["decltype"].as_str().unwrap_or_default().to_owned(),
        })
        .collect();
    let rows = list("rows").iter().map(|r| r.as_array().into_iter().flatten().map(hrana_value).collect()).collect();
    Answer { columns, rows, affected: result["affected_row_count"].as_u64().unwrap_or(0) }
}

fn d1_value(cell: &Json) -> Value {
    match cell {
        Json::Null => Value::Null,
        Json::Bool(v) => Value::Bool(*v),
        Json::Number(n) => n.as_i64().map_or_else(|| n.as_f64().map_or(Value::Null, Value::Float), Value::Int),
        Json::String(s) => Value::Text(s.clone()),
        // A blob arrives as an array of bytes.
        Json::Array(bytes) => {
            Value::Bytes(bytes.iter().filter_map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok())).collect())
        }
        Json::Object(_) => Value::Json(cell.to_string()),
    }
}

fn d1_answer(result: &Json) -> Answer {
    let results = &result["results"];
    let columns: Vec<ResultColumn> = results["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| ResultColumn { name: c.as_str().unwrap_or_default().to_owned(), data_type: String::new() })
        .collect();
    let rows = results["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r.as_array().into_iter().flatten().map(d1_value).collect())
        .collect();
    Answer { columns, rows, affected: result["meta"]["changes"].as_u64().unwrap_or(0) }
}

impl SqliteHttpDriver {
    /// `url` is `libsql://`, `https://` or `http://`.
    pub async fn libsql(url: &str, token: Option<String>, read_only: bool, timeout: Duration) -> Result<Self> {
        let url = url.trim().trim_end_matches('/');
        let url = match url.split_once("://") {
            Some(("libsql", rest)) => format!("https://{rest}"),
            Some(("http" | "https", _)) => url.to_owned(),
            _ => return Err(DbError::Connect("the URL must start with libsql://, https:// or http://".into())),
        };
        Self::open(Engine::LibSql, url, token, read_only, timeout).await
    }

    /// `api` empty means Cloudflare's own address.
    pub async fn d1(
        api: &str,
        account: &str,
        database: &str,
        token: Option<String>,
        read_only: bool,
        timeout: Duration,
    ) -> Result<Self> {
        let api = Some(api.trim().trim_end_matches('/')).filter(|a| !a.is_empty()).unwrap_or(D1_API);
        // Both are ids; anything else would change the address the token is sent to.
        let id = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !id(account) || !id(database) {
            return Err(DbError::Connect("enter the account id and the database id".into()));
        }
        let url = format!("{api}/accounts/{account}/d1/database/{database}/raw");
        Self::open(Engine::D1, url, token, read_only, timeout).await
    }

    async fn open(
        engine: Engine,
        url: String,
        token: Option<String>,
        read_only: bool,
        timeout: Duration,
    ) -> Result<Self> {
        let client = http::build(http::client(timeout))?;
        let args = Arc::default();
        let driver =
            Self { client, engine, url: url.into(), token: token.map(Into::into), stream: None, read_only, args };
        tokio::time::timeout(timeout, driver.fetch("SELECT 1"))
            .await
            .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))??;
        Ok(driver)
    }

    async fn post(&self, url: &str, body: &Json) -> Result<Json> {
        let mut request = self.client.post(url).header("Content-Type", "application/json").body(body.to_string());
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(map_err)?;
        let status = response.status();
        let text = response.text().await.map_err(map_err)?;
        let answer: Option<Json> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            let message = answer
                .as_ref()
                .and_then(|a| a["errors"][0]["message"].as_str().or(a["error"].as_str()).or(a["message"].as_str()))
                .map_or_else(|| format!("{status}: {text}"), str::to_owned);
            return Err(http::status_error(status, message));
        }
        answer.ok_or_else(|| DbError::Other(format!("the server did not answer with JSON: {text}")))
    }

    async fn answer(&self, sql: &str) -> Result<Answer> {
        if self.engine == Engine::D1 {
            let params = self.args.iter().map(d1_argument).collect::<Result<Vec<_>>>()?;
            let body = self.post(&self.url, &json!({ "sql": sql, "params": params })).await?;
            if body["success"] != true {
                return Err(statement_error(body["errors"][0]["message"].as_str().unwrap_or("failed").to_owned()));
            }
            return Ok(body["result"]
                .as_array()
                .and_then(|r| r.last())
                .map_or_else(|| Answer { columns: Vec::new(), rows: Vec::new(), affected: 0 }, d1_answer));
        }
        let execute = json!({ "type": "execute", "stmt": {
            "sql": sql, "want_rows": true, "args": self.args.iter().map(hrana_argument).collect::<Vec<_>>()
        } });
        let mut stream = match &self.stream {
            Some(stream) => Some(stream.lock().await),
            None => None,
        };
        let request = match &stream {
            Some(stream) => json!({ "baton": stream.baton, "requests": [execute] }),
            None => json!({ "requests": [execute, { "type": "close" }] }),
        };
        let base = stream.as_ref().and_then(|s| s.base_url.clone()).unwrap_or_else(|| self.url.to_string());
        let body = self.post(&format!("{base}/v2/pipeline"), &request).await?;
        if let Some(stream) = &mut stream {
            stream.baton = body["baton"].as_str().map(str::to_owned);
            if let Some(url) = body["base_url"].as_str() {
                stream.base_url = Some(url.to_owned());
            }
        }
        let result = &body["results"][0];
        if result["type"] != "ok" {
            return Err(statement_error(result["error"]["message"].as_str().unwrap_or("failed").to_owned()));
        }
        Ok(hrana_answer(&result["response"]["result"]))
    }

    /// Neither service has a read-only mode, so only statements that start like a read pass.
    fn check_read_only(&self, sql: &str) -> Result<()> {
        let word = dbms_core::sql::first_word(sql);
        // A PRAGMA with `=` sets a value.
        let reads =
            matches!(word.as_str(), "SELECT" | "EXPLAIN" | "VALUES") || (word == "PRAGMA" && !sql.contains('='));
        if self.read_only && !reads {
            return Err(DbError::Permission("this connection is read-only".into()));
        }
        Ok(())
    }

    fn session_clone(&self) -> Self {
        let mut session = self.clone();
        session.stream = (self.engine == Engine::LibSql).then(Arc::default);
        session
    }
}

#[async_trait]
impl Remote for SqliteHttpDriver {
    async fn run(&self, sql: &str, opts: &QueryOpts, out: &mpsc::Sender<Batch>) -> Result<()> {
        self.check_read_only(sql)?;
        let answer = cancellable(&opts.cancel, self.answer(sql)).await?;
        http::deliver(out, answer.columns, answer.rows, answer.affected, opts.chunk_rows).await;
        Ok(())
    }

    async fn close(&self) -> Result<()> {
        let Some(stream) = &self.stream else { return Ok(()) };
        let stream = stream.lock().await;
        if stream.baton.is_some() {
            // Closing the stream rolls back an open transaction.
            let base = stream.base_url.clone().unwrap_or_else(|| self.url.to_string());
            let request = json!({ "baton": stream.baton, "requests": [{ "type": "close" }] });
            self.post(&format!("{base}/v2/pipeline"), &request).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Fetch for SqliteHttpDriver {
    async fn fetch(&self, sql: &str) -> Result<DataSet> {
        http::fetch(self, sql).await
    }
}

#[async_trait]
impl Driver for SqliteHttpDriver {
    fn kind(&self) -> Engine {
        self.engine
    }

    async fn ping(&self) -> Result<ServerInfo> {
        // D1 does not let a statement call sqlite_version().
        let version = self.fetch("SELECT sqlite_version()").await.map(|s| s.rows.first().map(|r| text(r, 0)));
        let version = match version {
            Ok(Some(version)) => version,
            _ => {
                self.fetch("SELECT 1").await?;
                self.engine.name().to_owned()
            }
        };
        Ok(ServerInfo { version, flavour: None })
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        sqlite::catalog(self, scope).await
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        http::query(self, sql, opts).await
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        http::execute(self, sql).await
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let mut bound = self.clone();
        bound.args = params.into();
        http::execute(&bound, sql).await
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        Ok(Box::new(RemoteSession(self.session_clone())))
    }

    /// libSQL: one stream in a transaction. D1 has none, so a change that needs one is refused.
    async fn apply(&self, statements: &[String]) -> Result<()> {
        let own = statements.iter().any(|s| s == "BEGIN");
        if self.engine == Engine::D1 {
            if own {
                return Err(DbError::Unsupported("rebuilding a table on D1, which has no transactions".into()));
            }
            for statement in statements {
                self.execute(statement).await?;
            }
            return Ok(());
        }
        let session = self.session_clone();
        let done = async {
            if !own {
                http::execute(&session, "BEGIN").await?;
            }
            for statement in statements {
                if statement == "PRAGMA foreign_key_check" {
                    let broken = http::fetch(&session, statement).await?.rows;
                    if !broken.is_empty() {
                        let table = broken.first().and_then(|r| opt(r, 0)).unwrap_or_default();
                        return Err(DbError::Other(format!(
                            "nothing was changed: {} rows would break a foreign key (first table: {table})",
                            broken.len()
                        )));
                    }
                } else if !statement.starts_with("PRAGMA legacy_alter_table") {
                    // The libSQL server refuses that pragma. Without it a view on a rebuilt table
                    // fails the rename, which rolls everything back.
                    http::execute(&session, statement).await?;
                }
            }
            if !own {
                http::execute(&session, "COMMIT").await?;
            }
            Ok(())
        }
        .await;
        // Closing the stream discards anything not committed.
        let closed = session.close().await;
        done.and(closed)
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(Dialect::Sqlite, sql)?;
        Ok(plan_tree(&self.fetch(&format!("EXPLAIN QUERY PLAN {sql}")).await?.rows))
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        sqlite::ddl(self, object).await
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        sqlite::stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Err(DbError::Unsupported("user administration on this engine".into()))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        token.mark_cancelled();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_of_both_services() {
        assert_eq!(hrana_value(&json!({"type": "integer", "value": "-5"})), Value::Int(-5));
        assert_eq!(hrana_value(&json!({"type": "blob", "base64": "AP8"})), Value::Bytes(vec![0, 255]));
        assert_eq!(hrana_value(&json!({"type": "blob", "base64": "AP8="})), Value::Bytes(vec![0, 255]));
        assert_eq!(hrana_value(&json!({"type": "null"})), Value::Null);
        assert_eq!(d1_value(&json!([0, 255])), Value::Bytes(vec![0, 255]));
        assert_eq!(d1_value(&json!(1.5)), Value::Float(1.5));
    }
}
