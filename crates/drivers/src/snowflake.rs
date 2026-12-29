//! Snowflake over its SQL REST API v2. Not run against the real service: see `Engine::is_untested`.
//! The API keeps no session, so `USE` and transactions do not carry over between statements.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use aws_lc_rs::encoding::{AsDer, PublicKeyX509Der};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use aws_lc_rs::{digest, rand};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use dbms_core::*;
use serde_json::{Value as Json, json};
use tokio::sync::mpsc;

use crate::common::{number, opt, text};
use crate::explain;
use crate::http::{self, Remote, RemoteSession, cancellable, map_err};

const D: Dialect = Dialect::Snowflake;
const POLL: Duration = Duration::from_millis(500);

/// How to sign in.
pub enum SnowflakeAuth {
    /// An OAuth or programmatic access token.
    Token(String),
    /// Key-pair authentication: an unencrypted PKCS#8 PEM file.
    KeyPair(std::path::PathBuf),
}

#[derive(Default)]
pub struct SnowflakeOptions {
    /// Empty: `https://<account>.snowflakecomputing.com`.
    pub url: String,
    pub account: String,
    pub user: String,
    pub database: Option<String>,
    pub warehouse: Option<String>,
    pub role: Option<String>,
}

struct Key {
    pair: RsaKeyPair,
    account: String,
    user: String,
    fingerprint: String,
}

enum Signer {
    Token(String),
    Key(Box<Key>),
}

#[derive(Clone)]
pub struct SnowflakeDriver {
    client: reqwest::Client,
    url: Arc<str>,
    signer: Arc<Signer>,
    options: Arc<SnowflakeOptions>,
    read_only: bool,
    /// Values of the statement's placeholders; set on the copy that runs it.
    bindings: Option<Arc<Json>>,
}

fn key(path: &Path, account: &str, user: &str) -> Result<Key> {
    let fail = |why: &str| DbError::Auth(format!("{}: {why}", path.display()));
    let pem = std::fs::read_to_string(path).map_err(|e| fail(&e.to_string()))?;
    if pem.contains("ENCRYPTED") {
        return Err(DbError::Unsupported("encrypted private keys; use an unencrypted PKCS#8 file".into()));
    }
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).map(str::trim).collect();
    let der = STANDARD.decode(body).map_err(|_| fail("not a PEM file"))?;
    let pair = RsaKeyPair::from_pkcs8(&der).map_err(|_| fail("not an RSA key in PKCS#8 form"))?;
    let public: PublicKeyX509Der = pair.public_key().as_der().map_err(|_| fail("the public key cannot be read"))?;
    let fingerprint = format!("SHA256:{}", STANDARD.encode(digest::digest(&digest::SHA256, public.as_ref())));
    // The token names the account without its region.
    let account = account.split('.').next().unwrap_or_default().to_ascii_uppercase();
    Ok(Key { pair, account, user: user.to_ascii_uppercase(), fingerprint })
}

/// The `bindings` object of the SQL API: a type and the value as text for each `?`.
fn bindings(params: &[Value]) -> Json {
    let one = |value: &Value| {
        let (kind, text) = match value {
            Value::Null => ("TEXT", None),
            Value::Bool(v) => ("BOOLEAN", Some(v.to_string())),
            Value::Int(v) => ("FIXED", Some(v.to_string())),
            Value::UInt(v) => ("FIXED", Some(v.to_string())),
            Value::Float(v) => ("REAL", Some(v.to_string())),
            Value::Bytes(v) => ("BINARY", Some(v.iter().map(|b| format!("{b:02x}")).collect())),
            Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => ("TEXT", Some(v.clone())),
        };
        json!({ "type": kind, "value": text })
    };
    Json::Object(params.iter().enumerate().map(|(i, v)| ((i + 1).to_string(), one(v))).collect())
}

/// A key-pair token valid for an hour.
fn jwt(key: &Key, now: u64) -> Result<String> {
    let encode = |v: Json| URL_SAFE_NO_PAD.encode(v.to_string());
    let subject = format!("{}.{}", key.account, key.user);
    let claims =
        json!({ "iss": format!("{subject}.{}", key.fingerprint), "sub": subject, "iat": now, "exp": now + 3600 });
    let body = format!("{}.{}", encode(json!({ "alg": "RS256", "typ": "JWT" })), encode(claims));
    let mut signature = vec![0; key.pair.public_modulus_len()];
    key.pair
        .sign(&RSA_PKCS1_SHA256, &rand::SystemRandom::new(), body.as_bytes(), &mut signature)
        .map_err(|_| DbError::Auth("the private key cannot sign".into()))?;
    Ok(format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// `name`, `type` and `scale` of a result column.
struct Kind {
    name: String,
    kind: String,
    scale: u64,
}

impl Kind {
    fn column(&self) -> ResultColumn {
        ResultColumn { name: self.name.clone(), data_type: self.kind.to_ascii_uppercase() }
    }

    /// The API sends every value as a string; dates and times as numbers since 1970.
    fn value(&self, cell: &Json) -> Value {
        let Some(text) = cell.as_str() else { return Value::Null };
        let owned = text.to_owned();
        match self.kind.as_str() {
            "fixed" if self.scale == 0 => text.parse().map_or_else(|_| Value::Decimal(owned), Value::Int),
            "fixed" => Value::Decimal(owned),
            "real" => text.parse().map_or_else(|_| Value::Text(owned), Value::Float),
            "boolean" => Value::Bool(matches!(text, "1" | "true" | "TRUE")),
            "date" => Value::Temporal(date(text).unwrap_or(owned)),
            "time" => Value::Temporal(timestamp(text, "%H:%M:%S%.f").unwrap_or(owned)),
            "timestamp_ntz" => Value::Temporal(timestamp(text, "%Y-%m-%d %H:%M:%S%.f").unwrap_or(owned)),
            "timestamp_ltz" => Value::Temporal(timestamp(text, "%Y-%m-%d %H:%M:%S%.f+00:00").unwrap_or(owned)),
            "timestamp_tz" => Value::Temporal(zoned(text).unwrap_or(owned)),
            "variant" | "object" | "array" => Value::Json(owned),
            // Binary values are hexadecimal text.
            "binary" => Value::Text(owned),
            _ => Value::Text(owned),
        }
    }
}

fn date(days: &str) -> Option<String> {
    let seconds = days.parse::<i64>().ok()?.checked_mul(86_400)?;
    Some(chrono::DateTime::from_timestamp(seconds, 0)?.date_naive().to_string())
}

/// `seconds.fraction` since the epoch.
fn timestamp(value: &str, format: &str) -> Option<String> {
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    let negative = seconds.starts_with('-');
    let mut seconds: i64 = seconds.parse().ok()?;
    let mut nanos: u32 = if fraction.is_empty() { 0 } else { format!("{fraction:0<9}").get(..9)?.parse().ok()? };
    if negative && nanos > 0 {
        seconds -= 1;
        nanos = 1_000_000_000 - nanos;
    }
    Some(chrono::DateTime::from_timestamp(seconds, nanos)?.naive_utc().format(format).to_string())
}

/// `seconds offset`, the offset in minutes plus 1440.
fn zoned(value: &str) -> Option<String> {
    let (instant, offset) = value.split_once(' ')?;
    let minutes: i64 = offset.parse::<i64>().ok()? - 1440;
    let (seconds, fraction) = instant.split_once('.').unwrap_or((instant, ""));
    let local = seconds.parse::<i64>().ok()?.checked_add(minutes * 60)?;
    let shifted = timestamp(&format!("{local}.{fraction}"), "%Y-%m-%d %H:%M:%S%.f")?;
    let sign = if minutes < 0 { '-' } else { '+' };
    Some(format!("{shifted}{sign}{:02}:{:02}", minutes.abs() / 60, minutes.abs() % 60))
}

fn kinds(body: &Json) -> Vec<Kind> {
    body["resultSetMetaData"]["rowType"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Kind {
            name: c["name"].as_str().unwrap_or_default().to_owned(),
            kind: c["type"].as_str().unwrap_or_default().to_ascii_lowercase(),
            scale: c["scale"].as_u64().unwrap_or(0),
        })
        .collect()
}

fn server_error(status: reqwest::StatusCode, body: &Json) -> DbError {
    let message = body["message"].as_str().map_or_else(|| format!("{status}: {body}"), str::to_owned);
    match body["sqlState"].as_str() {
        // 42000 is a syntax error or an access rule violation.
        Some("42000") if message.contains("syntax error") => DbError::Syntax { message, line: None, column: None },
        Some("57014") => DbError::Cancelled,
        _ => http::status_error(status, message),
    }
}

impl SnowflakeDriver {
    pub async fn connect(
        options: SnowflakeOptions,
        auth: SnowflakeAuth,
        read_only: bool,
        timeout: Duration,
    ) -> Result<Self> {
        let url = match options.url.trim().trim_end_matches('/') {
            "" => {
                let account = options.account.trim();
                if account.is_empty() || !account.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
                    return Err(DbError::Connect("enter the account identifier".into()));
                }
                format!("https://{account}.snowflakecomputing.com")
            }
            url if url.starts_with("http://") || url.starts_with("https://") => url.to_owned(),
            url => format!("https://{url}"),
        };
        let signer = match auth {
            SnowflakeAuth::Token(token) => Signer::Token(token),
            SnowflakeAuth::KeyPair(path) => Signer::Key(Box::new(key(&path, &options.account, &options.user)?)),
        };
        let driver = Self {
            client: http::build(http::client(timeout))?,
            url: url.into(),
            signer: Arc::new(signer),
            bindings: None,
            options: Arc::new(options),
            read_only,
        };
        tokio::time::timeout(timeout, http::fetch(&driver, "SELECT 1"))
            .await
            .map_err(|_| DbError::Timeout(format!("no answer within {} s", timeout.as_secs())))??;
        Ok(driver)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<(u16, Json)> {
        let token = match &*self.signer {
            Signer::Token(token) => token.clone(),
            Signer::Key(key) => jwt(key, SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()))?,
        };
        let response = request.bearer_auth(token).header("Accept", "application/json").send().await.map_err(map_err)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(map_err)?;
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "message": format!("{status}: {}", String::from_utf8_lossy(&bytes)) }));
        if !status.is_success() {
            return Err(server_error(status, &body));
        }
        Ok((status.as_u16(), body))
    }

    /// Submits without waiting, so that there is a handle to cancel.
    async fn submit(&self, sql: &str) -> Result<String> {
        let mut request = json!({ "statement": sql });
        if let Some(bindings) = &self.bindings {
            request["bindings"] = (**bindings).clone();
        }
        for (name, value) in
            [("database", &self.options.database), ("warehouse", &self.options.warehouse), ("role", &self.options.role)]
        {
            if let Some(value) = value {
                request[name] = json!(value);
            }
        }
        let post = self
            .client
            .post(format!("{}/api/v2/statements?async=true", self.url))
            .header("Content-Type", "application/json")
            .body(request.to_string());
        let (_, body) = self.send(post).await?;
        body["statementHandle"]
            .as_str()
            .filter(|h| h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
            .map(str::to_owned)
            .ok_or_else(|| DbError::Other("the server gave no statement handle".into()))
    }

    async fn results(&self, handle: &str, size: usize, out: &mpsc::Sender<Batch>) -> Result<()> {
        let url = format!("{}/api/v2/statements/{handle}", self.url);
        let body = loop {
            // 202 means still running.
            let (status, body) = self.send(self.client.get(&url)).await?;
            if status != 202 {
                break body;
            }
            tokio::time::sleep(POLL).await;
        };
        let stats = &body["stats"];
        let changed: u64 =
            ["numRowsInserted", "numRowsUpdated", "numRowsDeleted"].iter().filter_map(|k| stats[*k].as_u64()).sum();
        let kinds = kinds(&body);
        if stats.is_object() || kinds.is_empty() {
            let _ = out.send(Batch::Affected(changed)).await;
            return Ok(());
        }
        if out.send(Batch::Columns(kinds.iter().map(Kind::column).collect())).await.is_err() {
            return Ok(());
        }
        let partitions = body["resultSetMetaData"]["partitionInfo"].as_array().map_or(1, Vec::len);
        let mut data = body;
        for partition in 0..partitions.max(1) {
            if partition > 0 {
                data = self.send(self.client.get(format!("{url}?partition={partition}"))).await?.1;
            }
            let rows: Vec<Row> = data["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| row.as_array().into_iter().flatten().zip(&kinds).map(|(c, k)| k.value(c)).collect())
                .collect();
            for chunk in rows.chunks(size.max(1)) {
                if out.send(Batch::Rows(chunk.to_vec())).await.is_err() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    async fn rows(&self, sql: &str) -> Result<DataSet> {
        http::fetch(self, sql).await
    }
}

#[async_trait]
impl Remote for SnowflakeDriver {
    async fn run(&self, sql: &str, opts: &QueryOpts, out: &mpsc::Sender<Batch>) -> Result<()> {
        // No read-only mode on the server side, so only statements that start like a read pass.
        let word = dbms_core::sql::first_word(sql);
        if self.read_only && !matches!(word.as_str(), "SELECT" | "SHOW" | "DESC" | "DESCRIBE" | "EXPLAIN" | "WITH") {
            return Err(DbError::Permission("this connection is read-only".into()));
        }
        // Each request is its own session, so a transaction would silently not be one.
        if matches!(word.as_str(), "BEGIN" | "START" | "COMMIT" | "ROLLBACK") {
            return Err(DbError::Unsupported("transactions over the Snowflake SQL API".into()));
        }
        if opts.cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        // Not cancellable: the handle is needed to stop the statement on the server.
        let handle = self.submit(sql).await?;
        let done = cancellable(&opts.cancel, self.results(&handle, opts.chunk_rows, out)).await;
        if matches!(done, Err(DbError::Cancelled)) {
            let cancel = self.client.post(format!("{}/api/v2/statements/{handle}/cancel", self.url));
            let _ = self.send(cancel).await;
        }
        done
    }
}

#[async_trait]
impl Driver for SnowflakeDriver {
    fn kind(&self) -> Engine {
        Engine::Snowflake
    }

    async fn ping(&self) -> Result<ServerInfo> {
        let set = self.rows("SELECT CURRENT_VERSION()").await?;
        Ok(ServerInfo { version: set.rows.first().map(|r| text(r, 0)).unwrap_or_default(), flavour: None })
    }

    async fn catalog(&self, scope: &Scope) -> Result<Catalog> {
        let Some(database) = scope.database.clone().or_else(|| self.options.database.clone()) else {
            return Err(DbError::Other("name a database in the connection to browse its objects".into()));
        };
        // Unquoted names are stored in capitals.
        let db = D.quote(&database.to_ascii_uppercase());
        let wanted = |schema: &str| schema != "INFORMATION_SCHEMA" && scope.schema.as_ref().is_none_or(|s| s == schema);
        let mut catalog = Catalog::default();
        fn schema_of<'a>(catalog: &'a mut Catalog, name: &str) -> &'a mut Schema {
            let at = catalog.schemas.iter().position(|s| s.name == name).unwrap_or_else(|| {
                catalog.schemas.push(Schema { name: name.to_owned(), ..Default::default() });
                catalog.schemas.len() - 1
            });
            &mut catalog.schemas[at]
        }
        let tables = self
            .rows(&format!(
                "SELECT table_schema, table_name, table_type, row_count, bytes, comment \
                 FROM {db}.information_schema.tables ORDER BY 1, 2"
            ))
            .await?;
        for r in tables.rows.iter().filter(|r| wanted(&text(r, 0))) {
            let (schema, name) = (text(r, 0), text(r, 1));
            if text(r, 2).contains("VIEW") {
                let materialized = text(r, 2).starts_with("MATERIALIZED");
                schema_of(&mut catalog, &schema).views.push(View { name, materialized, ..Default::default() });
            } else {
                schema_of(&mut catalog, &schema).tables.push(Table {
                    schema: Some(schema),
                    name,
                    row_estimate: number(r, 3),
                    size_bytes: number(r, 4),
                    comment: opt(r, 5),
                    ..Default::default()
                });
            }
        }
        let columns = self
            .rows(&format!(
                "SELECT table_schema, table_name, column_name, data_type, is_nullable, column_default, comment, \
                 character_maximum_length, numeric_precision, numeric_scale \
                 FROM {db}.information_schema.columns ORDER BY 1, 2, ordinal_position"
            ))
            .await?;
        for r in columns.rows.iter().filter(|r| wanted(&text(r, 0))) {
            let kind = text(r, 3);
            let data_type = match (opt(r, 7), opt(r, 8), opt(r, 9)) {
                (Some(length), _, _) if kind == "TEXT" => format!("VARCHAR({length})"),
                (_, Some(precision), Some(scale)) if kind == "NUMBER" => format!("NUMBER({precision},{scale})"),
                _ => kind,
            };
            let column = Column {
                name: text(r, 2),
                data_type,
                nullable: text(r, 4) == "YES",
                default: opt(r, 5),
                comment: opt(r, 6),
                ..Default::default()
            };
            let (schema, table) = (schema_of(&mut catalog, &text(r, 0)), text(r, 1));
            if let Some(t) = schema.tables.iter_mut().find(|t| t.name == table) {
                t.columns.push(column);
            } else if let Some(v) = schema.views.iter_mut().find(|v| v.name == table) {
                v.columns.push(column);
            }
        }
        // `SHOW` results are read by column name; their order is not documented as stable.
        let named = |set: &DataSet, row: &Row, name: &str| {
            set.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)).map(|i| text(row, i)).unwrap_or_default()
        };
        let keys = self.rows(&format!("SHOW PRIMARY KEYS IN DATABASE {db}")).await?;
        let mut sorted: Vec<&Row> = keys.rows.iter().collect();
        sorted.sort_by_key(|r| named(&keys, r, "key_sequence").parse::<u32>().unwrap_or(0));
        for r in sorted {
            let (schema, table) = (named(&keys, r, "schema_name"), named(&keys, r, "table_name"));
            let tables = &mut schema_of(&mut catalog, &schema).tables;
            if let Some(t) = tables.iter_mut().find(|t| t.name == table) {
                t.primary_key.push(named(&keys, r, "column_name"));
                t.primary_key_name = Some(named(&keys, r, "constraint_name"));
            }
        }
        let foreign = self.rows(&format!("SHOW IMPORTED KEYS IN DATABASE {db}")).await?;
        let mut sorted: Vec<&Row> = foreign.rows.iter().collect();
        sorted.sort_by_key(|r| named(&foreign, r, "key_sequence").parse::<u32>().unwrap_or(0));
        for r in sorted {
            let get = |name: &str| named(&foreign, r, name);
            let (schema, table, name) = (get("fk_schema_name"), get("fk_table_name"), get("fk_name"));
            let tables = &mut schema_of(&mut catalog, &schema).tables;
            let Some(t) = tables.iter_mut().find(|t| t.name == table) else { continue };
            let at = t.foreign_keys.iter().position(|f| f.name == name).unwrap_or_else(|| {
                t.foreign_keys.push(ForeignKey {
                    name: name.clone(),
                    ref_schema: Some(get("pk_schema_name")),
                    ref_table: get("pk_table_name"),
                    ..Default::default()
                });
                t.foreign_keys.len() - 1
            });
            t.foreign_keys[at].columns.push(get("fk_column_name"));
            t.foreign_keys[at].ref_columns.push(get("pk_column_name"));
        }
        // A schema that only the key listings named is not wanted.
        catalog.schemas.retain(|s| wanted(&s.name));
        Ok(catalog)
    }

    async fn query(&self, sql: &str, opts: QueryOpts) -> Result<QueryResult> {
        http::query(self, sql, opts).await
    }

    async fn execute(&self, sql: &str) -> Result<ExecResult> {
        http::execute(self, sql).await
    }

    async fn execute_bound(&self, sql: &str, params: &[Value]) -> Result<ExecResult> {
        let mut bound = self.clone();
        bound.bindings = Some(Arc::new(bindings(params)));
        http::execute(&bound, sql).await
    }

    async fn session(&self) -> Result<Box<dyn Session>> {
        Ok(Box::new(RemoteSession(self.clone())))
    }

    async fn explain(&self, sql: &str) -> Result<Plan> {
        let sql = dbms_core::sql::single(D, sql)?;
        let set = self.rows(&format!("EXPLAIN USING JSON {sql}")).await?;
        explain::snowflake_json(&set.rows.first().map(|r| text(r, 0)).unwrap_or_default())
    }

    async fn ddl(&self, object: &ObjectRef) -> Result<String> {
        let kind = match object.kind {
            ObjectKind::Table => "TABLE",
            ObjectKind::View => "VIEW",
            ObjectKind::Sequence => "SEQUENCE",
            _ => return Err(DbError::Unsupported("this object kind in Snowflake".into())),
        };
        let name = D.literal(&D.qualify(object.schema.as_deref(), &object.name));
        let set = self.rows(&format!("SELECT GET_DDL('{kind}', {name})")).await?;
        set.rows
            .first()
            .and_then(|r| opt(r, 0))
            .ok_or_else(|| DbError::Other(format!("no object named {}", object.name)))
    }

    async fn stats(&self, kind: StatKind) -> Result<DataSet> {
        crate::admin::stats(self, kind).await
    }

    async fn admin<'a>(&'a self) -> Result<Box<dyn Admin + 'a>> {
        Ok(Box::new(crate::admin::SqlAdmin(self)))
    }

    async fn cancel(&self, token: &CancelToken) -> Result<()> {
        // The running statement watches the token and cancels itself on the server.
        token.mark_cancelled();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::rsa::KeySize;
    use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    use super::*;

    #[test]
    fn values_as_the_api_encodes_them() {
        let value =
            |kind: &str, scale, text: &str| Kind { name: String::new(), kind: kind.into(), scale }.value(&json!(text));
        assert_eq!(value("fixed", 0, "-7"), Value::Int(-7));
        assert_eq!(value("fixed", 2, "1.50"), Value::Decimal("1.50".into()));
        assert_eq!(value("date", 0, "19756"), Value::Temporal("2024-02-03".into()));
        assert_eq!(value("time", 0, "14706.5"), Value::Temporal("04:05:06.500".into()));
        assert_eq!(value("timestamp_ntz", 0, "1706933106.000000000"), Value::Temporal("2024-02-03 04:05:06".into()));
        assert_eq!(
            value("timestamp_tz", 0, "1706933106.000000000 1740"),
            Value::Temporal("2024-02-03 09:05:06+05:00".into())
        );
        assert_eq!(value("timestamp_ntz", 0, "-0.5"), Value::Temporal("1969-12-31 23:59:59.500".into()));
    }

    #[test]
    fn key_pair_tokens_verify() {
        let pair = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
        let der = pair.as_der().unwrap();
        let pem =
            format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", STANDARD.encode(der.as_ref()));
        let path = std::env::temp_dir().join(format!("sqv-{}-key.pem", std::process::id()));
        std::fs::write(&path, pem).unwrap();
        let key = key(&path, "org-acct.eu-west-1", "me").unwrap();
        std::fs::remove_file(&path).unwrap();
        let token = jwt(&key, 1000).unwrap();
        let (body, signature) = token.rsplit_once('.').unwrap();
        let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pair.public_key().as_ref())
            .verify(body.as_bytes(), &signature)
            .unwrap();
        let claims = URL_SAFE_NO_PAD.decode(body.split('.').nth(1).unwrap()).unwrap();
        let claims: Json = serde_json::from_slice(&claims).unwrap();
        assert_eq!(claims["sub"], "ORG-ACCT.ME");
        assert!(claims["iss"].as_str().unwrap().starts_with("ORG-ACCT.ME.SHA256:"));
    }
}
