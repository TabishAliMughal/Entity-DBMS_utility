//! Export, import and dump/restore. Everything streams, so size is not limited by memory.

use std::collections::HashMap;
use std::fs::File;
use std::future::poll_fn;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use serde::de::{DeserializeSeed, SeqAccess, Visitor};

use crate::{
    Catalog, DbError, Dialect, Driver, ObjectKind, ObjectRef, QueryOpts, QueryResult, Result, ResultColumn, Row,
    SchemaChange, Scope, Value, ddl, sql,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Tsv,
    Json,
    SqlInsert,
    Xlsx,
    /// A table for documents; written only.
    Markdown,
}

#[derive(Clone, Debug, Default)]
pub struct TextOptions {
    /// How NULL is written and read in CSV and TSV. The default, empty, cannot tell NULL from "".
    pub null: String,
}

/// Target of `Format::SqlInsert`.
#[derive(Clone, Debug)]
pub struct InsertTarget {
    pub dialect: Dialect,
    pub schema: Option<String>,
    pub table: String,
}

const XLSX_ROWS: u64 = 1_048_575;
const BATCH: usize = 500;

fn io(e: impl std::fmt::Display) -> DbError {
    DbError::Other(e.to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The text of a value in CSV, TSV and XLSX; `None` is NULL.
pub fn plain(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(v) => v.to_string(),
        Value::Int(v) => v.to_string(),
        Value::UInt(v) => v.to_string(),
        Value::Float(v) => v.to_string(),
        Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => v.clone(),
        Value::Bytes(v) => format!("0x{}", hex(v)),
    })
}

fn is_number(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
        && s.parse::<f64>().is_ok()
}

fn bytes_literal(d: Dialect, bytes: &[u8]) -> String {
    use Dialect::*;
    let h = hex(bytes);
    match d {
        MySql | Sqlite | Snowflake | Ansi => format!("X'{h}'"),
        Postgres | Redshift => format!("'\\x{h}'"),
        MsSql => format!("0x{h}"),
        Oracle => format!("HEXTORAW('{h}')"),
        DuckDb => format!("from_hex('{h}')"),
        ClickHouse => format!("unhex('{h}')"),
    }
}

/// A value as a literal of the dialect.
pub fn literal(d: Dialect, value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(v) => match d {
            Dialect::MsSql | Dialect::Sqlite | Dialect::Oracle => u8::from(*v).to_string(),
            _ => v.to_string().to_uppercase(),
        },
        Value::Int(v) => v.to_string(),
        Value::UInt(v) => v.to_string(),
        Value::Float(v) if v.is_finite() => format!("{v:?}"),
        Value::Float(v) => d.literal(&v.to_string()),
        Value::Decimal(v) if is_number(v) => v.clone(),
        Value::Decimal(v) | Value::Text(v) | Value::Json(v) | Value::Temporal(v) => d.literal(v),
        Value::Bytes(v) => bytes_literal(d, v),
    }
}

fn json(value: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        Value::Null => J::Null,
        Value::Bool(v) => J::from(*v),
        Value::Int(v) => J::from(*v),
        Value::UInt(v) => J::from(*v),
        Value::Float(v) => serde_json::Number::from_f64(*v).map_or_else(|| J::from(v.to_string()), J::Number),
        Value::Json(v) => serde_json::from_str(v).unwrap_or_else(|_| J::from(v.as_str())),
        // Exact numbers stay text so that no reader rounds them.
        Value::Decimal(v) | Value::Text(v) | Value::Temporal(v) => J::from(v.as_str()),
        Value::Bytes(v) => J::from(format!("0x{}", hex(v))),
    }
}

/// Column names made unique, so that no JSON key overwrites another.
fn unique_names(columns: &[ResultColumn]) -> Vec<String> {
    let mut seen: HashMap<&str, u32> = HashMap::new();
    columns
        .iter()
        .map(|c| {
            let n = seen.entry(&c.name).or_insert(0);
            *n += 1;
            if *n == 1 { c.name.clone() } else { format!("{}_{n}", c.name) }
        })
        .collect()
}

enum Writer {
    Delimited(Box<csv::Writer<BufWriter<File>>>, String),
    Json(BufWriter<File>, Vec<String>, bool),
    Insert(BufWriter<File>, Dialect, String),
    Xlsx(Box<rust_xlsxwriter::Workbook>, u32),
    Markdown(BufWriter<File>),
}

/// Text as a table cell that cannot end the cell, the row, or become HTML.
fn cell(text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('\\', "\\\\").replace('|', "\\|");
    text.replace("\r\n", "<br>").replace(['\r', '\n'], "<br>")
}

impl Writer {
    fn new(
        format: Format,
        path: &Path,
        columns: &[ResultColumn],
        options: &TextOptions,
        target: Option<&InsertTarget>,
    ) -> Result<Self> {
        let file = || File::create(path).map(BufWriter::new).map_err(io);
        Ok(match format {
            Format::Csv | Format::Tsv => {
                let delimiter = if format == Format::Tsv { b'\t' } else { b',' };
                let mut out = csv::WriterBuilder::new().delimiter(delimiter).from_writer(file()?);
                out.write_record(columns.iter().map(|c| &c.name)).map_err(io)?;
                Self::Delimited(Box::new(out), options.null.clone())
            }
            Format::Json => {
                let mut out = file()?;
                out.write_all(b"[").map_err(io)?;
                Self::Json(out, unique_names(columns), true)
            }
            Format::SqlInsert => {
                let target = target.ok_or_else(|| DbError::Other("SQL export needs a table name".into()))?;
                let d = target.dialect;
                let names: Vec<String> = columns.iter().map(|c| d.quote(&c.name)).collect();
                let head = format!(
                    "INSERT INTO {} ({}) VALUES",
                    d.qualify(target.schema.as_deref(), &target.table),
                    names.join(", ")
                );
                Self::Insert(file()?, d, head)
            }
            Format::Xlsx => {
                let mut book = rust_xlsxwriter::Workbook::new();
                let sheet = book.add_worksheet_with_constant_memory().map_err(io)?;
                for (i, column) in columns.iter().enumerate() {
                    sheet.write_string(0, u16::try_from(i).map_err(io)?, &column.name).map_err(io)?;
                }
                Self::Xlsx(Box::new(book), 0)
            }
            Format::Markdown => {
                let mut out = file()?;
                let names: Vec<String> = columns.iter().map(|c| cell(&c.name)).collect();
                writeln!(out, "| {} |", names.join(" | ")).map_err(io)?;
                writeln!(out, "|{}", " --- |".repeat(columns.len())).map_err(io)?;
                Self::Markdown(out)
            }
        })
    }

    fn row(&mut self, row: &Row) -> Result<()> {
        match self {
            Self::Delimited(out, null) => {
                out.write_record(row.iter().map(|v| plain(v).unwrap_or_else(|| null.clone()))).map_err(io)
            }
            Self::Json(out, names, first) => {
                out.write_all(if std::mem::take(first) { b"\n{" } else { b",\n{" }).map_err(io)?;
                for (i, (name, value)) in names.iter().zip(row).enumerate() {
                    if i > 0 {
                        out.write_all(b",").map_err(io)?;
                    }
                    serde_json::to_writer(&mut *out, name).map_err(io)?;
                    out.write_all(b":").map_err(io)?;
                    serde_json::to_writer(&mut *out, &json(value)).map_err(io)?;
                }
                out.write_all(b"}").map_err(io)
            }
            Self::Insert(out, d, head) => {
                let values: Vec<String> = row.iter().map(|v| literal(*d, v)).collect();
                writeln!(out, "{head} ({});", values.join(", ")).map_err(io)
            }
            Self::Xlsx(book, rows) => {
                if u64::from(*rows) >= XLSX_ROWS {
                    return Err(DbError::Unsupported("more than 1,048,575 rows in one XLSX sheet".into()));
                }
                *rows += 1;
                let sheet = book.worksheet_from_index(0).map_err(io)?;
                for (i, value) in row.iter().enumerate() {
                    let column = u16::try_from(i).map_err(io)?;
                    match value {
                        Value::Null => continue,
                        Value::Bool(v) => sheet.write_boolean(*rows, column, *v),
                        // Excel keeps 15 digits, so larger integers stay text.
                        Value::Int(v) if v.unsigned_abs() < 1_000_000_000_000_000 => {
                            sheet.write_number(*rows, column, *v as f64)
                        }
                        Value::Float(v) if v.is_finite() => sheet.write_number(*rows, column, *v),
                        // A cell holds 32,767 characters.
                        other => {
                            let text = plain(other).unwrap_or_default();
                            let end = text.char_indices().nth(32_767).map_or(text.len(), |(i, _)| i);
                            sheet.write_string(*rows, column, &text[..end])
                        }
                    }
                    .map_err(io)?;
                }
                Ok(())
            }
            Self::Markdown(out) => {
                let cells: Vec<String> =
                    row.iter().map(|v| plain(v).map_or_else(|| "NULL".into(), |t| cell(&t))).collect();
                writeln!(out, "| {} |", cells.join(" | ")).map_err(io)
            }
        }
    }

    fn finish(self, path: &Path) -> Result<()> {
        match self {
            Self::Delimited(mut out, _) => out.flush().map_err(io),
            Self::Json(mut out, ..) => out.write_all(b"\n]\n").and_then(|()| out.flush()).map_err(io),
            Self::Insert(mut out, ..) | Self::Markdown(mut out) => out.flush().map_err(io),
            Self::Xlsx(mut book, _) => book.save(path).map_err(io),
        }
    }
}

/// Writes a result to a file and returns the number of rows. `progress` gets the rows so far.
pub async fn export(
    mut result: QueryResult,
    format: Format,
    path: &Path,
    options: &TextOptions,
    target: Option<&InsertTarget>,
    mut progress: impl FnMut(u64) + Send,
) -> Result<u64> {
    let mut writer = Writer::new(format, path, &result.columns, options, target)?;
    let mut count = 0;
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        for row in chunk? {
            writer.row(&row)?;
            count += 1;
        }
        progress(count);
    }
    writer.finish(path)?;
    Ok(count)
}

/// Calls `each` with every record of a CSV, TSV or JSON file, preceded by the column names.
/// `each` returns false to stop early. JSON must be an array of objects; its columns are the keys
/// of the first object.
pub fn read_records(
    format: Format,
    path: &Path,
    options: &TextOptions,
    mut each: impl FnMut(&[String], Vec<Option<String>>) -> Result<bool>,
) -> Result<()> {
    let file = BufReader::new(File::open(path).map_err(|e| io(format!("{}: {e}", path.display())))?);
    match format {
        Format::Csv | Format::Tsv => {
            let delimiter = if format == Format::Tsv { b'\t' } else { b',' };
            let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).from_reader(file);
            let names: Vec<String> =
                reader.headers().map_err(io)?.iter().map(|h| h.trim_start_matches('\u{feff}').to_owned()).collect();
            for record in reader.records() {
                let record = record.map_err(io)?;
                let values = record.iter().map(|f| (f != options.null).then(|| f.to_owned())).collect();
                if !each(&names, values)? {
                    break;
                }
            }
            Ok(())
        }
        Format::Json => {
            let mut stop = None;
            let mut reader = serde_json::Deserializer::from_reader(file);
            let outcome = Records { each: &mut each, stop: &mut stop }.deserialize(&mut reader);
            match stop {
                Some(result) => result,
                None => outcome.map_err(io).and_then(|()| reader.end().map_err(io)),
            }
        }
        _ => Err(DbError::Unsupported(format!("importing {format:?}"))),
    }
}

/// Visits the objects of a JSON array one at a time.
struct Records<'a, F> {
    each: &'a mut F,
    /// Set when the callback ends the read, with its outcome.
    stop: &'a mut Option<Result<()>>,
}

type Object = serde_json::Map<String, serde_json::Value>;

impl<'de, F: FnMut(&[String], Vec<Option<String>>) -> Result<bool>> DeserializeSeed<'de> for Records<'_, F> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, F: FnMut(&[String], Vec<Option<String>>) -> Result<bool>> Visitor<'de> for Records<'_, F> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an array of objects")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        let mut names: Vec<String> = Vec::new();
        while let Some(object) = seq.next_element::<Object>()? {
            if names.is_empty() {
                names = object.keys().cloned().collect();
            }
            if let Some(extra) = object.keys().find(|k| !names.contains(k)) {
                *self.stop = Some(Err(DbError::Other(format!("key {extra} is not in the first object"))));
                return Err(serde::de::Error::custom("stopped"));
            }
            let values = names
                .iter()
                .map(|n| match object.get(n) {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(other) => Some(other.to_string()),
                })
                .collect();
            match (self.each)(&names, values) {
                Ok(true) => {}
                outcome => {
                    *self.stop = Some(outcome.map(drop));
                    return Err(serde::de::Error::custom("stopped"));
                }
            }
        }
        Ok(())
    }
}

/// First rows of a file, for the import preview, and a column type guessed from them.
#[derive(Debug, Default)]
pub struct Preview {
    pub names: Vec<String>,
    pub types: Vec<GuessedType>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuessedType {
    Integer,
    Decimal,
    Boolean,
    Date,
    Timestamp,
    Text,
}

fn guess(value: &str) -> GuessedType {
    let shape: String = value.chars().map(|c| if c.is_ascii_digit() { '9' } else { c }).collect();
    let leading_zero = value.trim_start_matches('-').len() > 1
        && value.trim_start_matches('-').starts_with('0')
        && !value.trim_start_matches('-').starts_with("0.");
    if value.parse::<i64>().is_ok() && !leading_zero {
        GuessedType::Integer
    } else if is_number(value) && !leading_zero && value.parse::<i64>().is_err() {
        GuessedType::Decimal
    } else if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false") {
        GuessedType::Boolean
    } else if shape == "9999-99-99" {
        GuessedType::Date
    } else if shape.starts_with("9999-99-99 99:99") || shape.starts_with("9999-99-99T99:99") {
        GuessedType::Timestamp
    } else {
        GuessedType::Text
    }
}

fn widen(a: Option<GuessedType>, b: GuessedType) -> GuessedType {
    use GuessedType::*;
    match a {
        None => b,
        Some(a) if a == b => a,
        Some(Integer) if b == Decimal => Decimal,
        Some(Decimal) if b == Integer => Decimal,
        _ => Text,
    }
}

pub fn preview(format: Format, path: &Path, options: &TextOptions, limit: usize) -> Result<Preview> {
    let mut preview = Preview::default();
    let mut types: Vec<Option<GuessedType>> = Vec::new();
    read_records(format, path, options, |names, values| {
        if preview.names.is_empty() {
            preview.names = names.to_vec();
            types = vec![None; names.len()];
        }
        for (kind, value) in types.iter_mut().zip(&values) {
            if let Some(value) = value {
                *kind = Some(widen(*kind, guess(value)));
            }
        }
        preview.rows.push(values);
        Ok(preview.rows.len() < limit)
    })?;
    preview.types = types.into_iter().map(|t| t.unwrap_or(GuessedType::Text)).collect();
    Ok(preview)
}

/// Where an import goes: `columns` pairs a column of the file with a column of the table.
#[derive(Clone, Debug)]
pub struct ImportPlan {
    pub schema: Option<String>,
    pub table: String,
    /// Index in the file, name and type of the table column.
    pub columns: Vec<(usize, String, String)>,
    /// Continue past rows the server rejects.
    pub skip_errors: bool,
}

#[derive(Debug, Default)]
pub struct ImportReport {
    pub inserted: u64,
    pub failed: u64,
    /// The first rejected rows: number in the file (from 1) and the server's message.
    pub errors: Vec<(u64, String)>,
}

fn import_literal(d: Dialect, data_type: &str, value: Option<&str>) -> String {
    let Some(value) = value else { return "NULL".into() };
    let kind = data_type.to_ascii_lowercase();
    let binary = ["blob", "binary", "bytea", "raw"].iter().any(|t| kind.contains(t));
    if binary
        && let Some(digits) = value.strip_prefix("0x")
        && digits.len() % 2 == 0
        && digits.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let bytes: Vec<u8> =
            (0..digits.len()).step_by(2).filter_map(|i| u8::from_str_radix(&digits[i..i + 2], 16).ok()).collect();
        return bytes_literal(d, &bytes);
    }
    if kind.starts_with("bool") {
        if value.eq_ignore_ascii_case("true") {
            return literal(d, &Value::Bool(true));
        }
        if value.eq_ignore_ascii_case("false") {
            return literal(d, &Value::Bool(false));
        }
    }
    let numeric = ["int", "dec", "numeric", "float", "double", "real", "number", "money", "serial"];
    if numeric.iter().any(|t| kind.contains(t)) && !kind.contains("interval") && is_number(value) {
        return value.to_owned();
    }
    d.literal(value)
}

/// Inserts the records of a file. Rows go in batches that each succeed or fail as a whole; without
/// `skip_errors` the import stops at the first rejected row and earlier batches stay.
pub async fn import(
    driver: &dyn Driver,
    format: Format,
    path: &Path,
    options: &TextOptions,
    plan: &ImportPlan,
    mut progress: impl FnMut(u64) + Send,
) -> Result<ImportReport> {
    let d = driver.kind().dialect();
    let names: Vec<String> = plan.columns.iter().map(|(_, name, _)| d.quote(name)).collect();
    let head = format!("INSERT INTO {} ({}) VALUES ", d.qualify(plan.schema.as_deref(), &plan.table), names.join(", "));
    // Oracle has no multi-row VALUES.
    let size = if d == Dialect::Oracle { 1 } else { BATCH };

    // The file is read on a blocking thread and hands over batches of value lists.
    let (send, mut receive) = tokio::sync::mpsc::channel::<Vec<String>>(4);
    let (file, options, columns) = (path.to_owned(), options.clone(), plan.columns.clone());
    let reader = tokio::task::spawn_blocking(move || {
        let mut batch = Vec::with_capacity(size);
        read_records(format, &file, &options, |_, values| {
            let row: Vec<String> = columns
                .iter()
                .map(|(i, _, kind)| import_literal(d, kind, values.get(*i).and_then(|v| v.as_deref())))
                .collect();
            batch.push(format!("({})", row.join(", ")));
            Ok(batch.len() < size
                || send.blocking_send(std::mem::replace(&mut batch, Vec::with_capacity(size))).is_ok())
        })?;
        if !batch.is_empty() {
            let _ = send.blocking_send(batch);
        }
        Ok::<_, DbError>(())
    });

    let mut report = ImportReport::default();
    let mut number = 0;
    while let Some(batch) = receive.recv().await {
        if let Err(error) = driver.execute(&format!("{head}{}", batch.join(", "))).await {
            // Find the rows at fault, one at a time.
            for row in &batch {
                number += 1;
                match driver.execute(&format!("{head}{row}")).await {
                    Ok(_) => report.inserted += 1,
                    Err(e) => {
                        report.failed += 1;
                        if report.errors.len() < 100 {
                            report.errors.push((number, e.to_string()));
                        }
                        if !plan.skip_errors {
                            return Ok(report);
                        }
                    }
                }
            }
            // The batch failed as a whole although every row went in.
            if report.errors.is_empty() {
                report.errors.push((number, error.to_string()));
            }
        } else {
            number += batch.len() as u64;
            report.inserted += batch.len() as u64;
        }
        progress(report.inserted);
    }
    reader.await.map_err(io)??;
    Ok(report)
}

/// Writes schema and, if `data`, rows of the catalog in `scope` as a script that `restore` can run.
/// Foreign keys and triggers follow the data, so table order does not matter.
pub async fn dump(
    driver: &dyn Driver,
    scope: &Scope,
    path: &Path,
    data: bool,
    mut progress: impl FnMut(&str, u64) + Send,
) -> Result<()> {
    let d = driver.kind().dialect();
    if matches!(d, Dialect::MsSql | Dialect::Oracle | Dialect::DuckDb) {
        return Err(DbError::Unsupported(format!("dumping {d:?} yet")));
    }
    let catalog: Catalog = driver.catalog(scope).await?;
    let mut out = BufWriter::new(File::create(path).map_err(io)?);
    let mut after = Vec::new();
    let statement =
        |out: &mut BufWriter<File>, sql: &str| writeln!(out, "{};", sql.trim_end().trim_end_matches(';')).map_err(io);
    // SQLite cannot add foreign keys later, so they stay in the table and are not enforced meanwhile.
    let inline_keys = d == Dialect::Sqlite;
    if inline_keys {
        statement(&mut out, "PRAGMA foreign_keys = OFF")?;
    }
    if d == Dialect::MySql {
        statement(&mut out, "SET FOREIGN_KEY_CHECKS = 0")?;
    }

    for schema in &catalog.schemas {
        if d == Dialect::Postgres && schema.name != "public" {
            statement(&mut out, &format!("CREATE SCHEMA IF NOT EXISTS {}", d.quote(&schema.name)))?;
        }
        if d == Dialect::Postgres {
            for sequence in &schema.sequences {
                let name = d.qualify(Some(&schema.name), sequence);
                statement(&mut out, &format!("CREATE SEQUENCE IF NOT EXISTS {name}"))?;
            }
        }
    }
    for schema in &catalog.schemas {
        for table in &schema.tables {
            let mut bare = table.clone();
            // A MySQL dump restores into whatever database is selected.
            if d == Dialect::MySql {
                bare.schema = None;
            }
            let keys = if inline_keys { Vec::new() } else { std::mem::take(&mut bare.foreign_keys) };
            // Identity columns create their own sequence.
            for sql in ddl::render(d, &SchemaChange::CreateTable(Box::new(bare.clone())))? {
                statement(&mut out, &sql)?;
            }
            if !keys.is_empty() {
                let actions = keys
                    .into_iter()
                    .map(|mut fk| {
                        if d == Dialect::MySql {
                            fk.ref_schema = None;
                        }
                        crate::TableAction::AddForeignKey(fk)
                    })
                    .collect();
                after.extend(ddl::render(d, &SchemaChange::AlterTable { table: Box::new(bare.clone()), actions })?);
            }
            if data {
                let writable: Vec<String> =
                    table.columns.iter().filter(|c| c.generated.is_none()).map(|c| d.quote(&c.name)).collect();
                if writable.is_empty() {
                    continue;
                }
                let source = d.qualify(table.schema.as_deref(), &table.name);
                let target = d.qualify(bare.schema.as_deref(), &table.name);
                // Explicit ids must be accepted by identity columns.
                let identity = if d == Dialect::Postgres && table.columns.iter().any(|c| c.auto_increment) {
                    " OVERRIDING SYSTEM VALUE"
                } else {
                    ""
                };
                let head = format!("INSERT INTO {target} ({}){identity} VALUES", writable.join(", "));
                let query = format!("SELECT {} FROM {source}", writable.join(", "));
                let mut result = driver.query(&query, QueryOpts { chunk_rows: BATCH, ..Default::default() }).await?;
                let mut count = 0u64;
                while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
                    let rows: Vec<String> = chunk?
                        .iter()
                        .map(|row| format!("({})", row.iter().map(|v| literal(d, v)).collect::<Vec<_>>().join(", ")))
                        .collect();
                    count += rows.len() as u64;
                    statement(&mut out, &format!("{head}\n{}", rows.join(",\n")))?;
                    progress(&table.name, count);
                }
            }
            if d == Dialect::Postgres {
                for column in table.columns.iter().filter(|c| c.auto_increment) {
                    after.push(format!(
                        "SELECT setval(pg_get_serial_sequence({}, {}), COALESCE(MAX({}), 0) + 1, false) FROM {}",
                        d.literal(&d.qualify(table.schema.as_deref(), &table.name)),
                        d.literal(&column.name),
                        d.quote(&column.name),
                        d.qualify(table.schema.as_deref(), &table.name),
                    ));
                }
                // Serial columns: carry the sequence position over.
                for column in &table.columns {
                    if let Some(name) = column.default.as_deref().and_then(|x| x.strip_prefix("nextval('"))
                        && let Some((name, _)) = name.split_once('\'')
                    {
                        after.push(format!(
                            "SELECT setval({}, COALESCE(MAX({}), 0) + 1, false) FROM {}",
                            d.literal(name),
                            d.quote(&column.name),
                            d.qualify(table.schema.as_deref(), &table.name),
                        ));
                    }
                }
            }
        }
    }
    for sql in after {
        statement(&mut out, &sql)?;
    }
    // shortcut: views are written in catalog order; a view on a later view needs a second restore.
    for schema in &catalog.schemas {
        let owner = if d == Dialect::Postgres { Some(schema.name.clone()) } else { None };
        for view in &schema.views {
            let object = ObjectRef { schema: owner.clone(), name: view.name.clone(), kind: ObjectKind::View };
            statement(&mut out, &driver.ddl(&object).await?)?;
        }
    }
    let mut programs = Vec::new();
    for schema in &catalog.schemas {
        for routine in &schema.routines {
            let object =
                ObjectRef { schema: Some(schema.name.clone()), name: routine.name.clone(), kind: ObjectKind::Routine };
            programs.push(driver.ddl(&object).await?);
        }
        programs.extend(schema.tables.iter().flat_map(|t| t.triggers.iter().cloned()));
    }
    for program in programs {
        let program = program.trim_end().trim_end_matches(';');
        if d == Dialect::MySql {
            writeln!(out, "DELIMITER $$\n{program}$$\nDELIMITER ;").map_err(io)?;
        } else {
            statement(&mut out, program)?;
        }
    }
    if inline_keys {
        statement(&mut out, "PRAGMA foreign_keys = ON")?;
    }
    if d == Dialect::MySql {
        statement(&mut out, "SET FOREIGN_KEY_CHECKS = 1")?;
    }
    out.flush().map_err(io)
}

#[derive(Debug, Default)]
pub struct ScriptReport {
    pub executed: usize,
    /// Number of the statement (from 1) and the server's message.
    pub errors: Vec<(usize, String)>,
}

/// Runs a script on one connection. `progress` gets the statement number and the total.
pub async fn restore(
    driver: &dyn Driver,
    script: &str,
    stop_on_error: bool,
    mut progress: impl FnMut(usize, usize) + Send,
) -> Result<ScriptReport> {
    let statements = sql::split(driver.kind().dialect(), script);
    let mut session = driver.session().await?;
    let mut report = ScriptReport::default();
    for (i, statement) in statements.iter().enumerate() {
        match session.execute(statement).await {
            Ok(_) => report.executed += 1,
            Err(e) => {
                report.errors.push((i + 1, e.to_string()));
                if stop_on_error {
                    break;
                }
            }
        }
        progress(i + 1, statements.len());
    }
    session.finish().await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_type_guesses() {
        assert_eq!(literal(Dialect::Postgres, &Value::Bytes(vec![0, 255])), "'\\x00ff'");
        assert_eq!(literal(Dialect::MySql, &Value::Text("a'\\".into())), "'a''\\\\'");
        assert_eq!(literal(Dialect::Sqlite, &Value::Decimal("NaN".into())), "'NaN'");
        assert_eq!(import_literal(Dialect::Sqlite, "BLOB", Some("0x0a")), "X'0a'");
        assert_eq!(import_literal(Dialect::Sqlite, "TEXT", Some("0x0a")), "'0x0a'");
        assert_eq!(import_literal(Dialect::MySql, "int", Some("1); DROP")), "'1); DROP'");
        assert_eq!(import_literal(Dialect::MySql, "int", None), "NULL");
        let types: Vec<_> = ["1", "1.5", "007", "2024-01-02", "2024-01-02 03:04:05", "TRUE"].map(guess).into();
        use GuessedType::*;
        assert_eq!(types, [Integer, Decimal, Text, Date, Timestamp, Boolean]);
    }
}
