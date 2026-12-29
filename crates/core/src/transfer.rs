//! Writing results to files and reading records from files. Everything streams, so size is not
//! limited by memory. Tables and whole databases are moved by `bulk`.

use std::collections::HashMap;
use std::fs::File;
use std::future::poll_fn;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use encoding_rs::{Decoder, DecoderResult};

use serde::de::{DeserializeSeed, SeqAccess, Visitor};

use crate::{CancelToken, DbError, Dialect, QueryResult, Result, ResultColumn, Row, Value};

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

pub use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};

/// How CSV and TSV files are written and read.
#[derive(Clone, Debug)]
pub struct TextOptions {
    /// How NULL is written and read in CSV and TSV. The default, empty, cannot tell NULL from "".
    pub null: String,
    /// `None`: a comma, or a tab for TSV.
    pub delimiter: Option<u8>,
    /// Quote character when reading; `None` takes quotes as ordinary characters.
    pub quote: Option<u8>,
    /// The first record names the columns.
    pub header: bool,
    /// Of a file being read; a byte order mark overrides it.
    pub encoding: &'static Encoding,
}

impl Default for TextOptions {
    fn default() -> Self {
        Self { null: String::new(), delimiter: None, quote: Some(b'"'), header: true, encoding: UTF_8 }
    }
}

/// A file as UTF-8, whatever it is stored as. Bytes that do not fit the encoding are an error, not
/// replacement characters.
pub struct TextReader<R> {
    inner: R,
    decoder: Decoder,
    raw: Box<[u8]>,
    /// Unread part of `raw`.
    pending: std::ops::Range<usize>,
    text: Box<[u8]>,
    ready: std::ops::Range<usize>,
    ended: bool,
    /// The decoder has had its last call and may not be called again.
    finished: bool,
}

impl<R: Read> TextReader<R> {
    pub fn new(inner: R, encoding: &'static Encoding) -> Self {
        let buffer = |size| vec![0; size].into_boxed_slice();
        let (raw, text) = (buffer(32 * 1024), buffer(64 * 1024));
        Self {
            inner,
            decoder: encoding.new_decoder(),
            raw,
            pending: 0..0,
            text,
            ready: 0..0,
            ended: false,
            finished: false,
        }
    }
}

impl<R: Read> Read for TextReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.ready.is_empty() {
            if self.finished {
                return Ok(0);
            }
            if self.pending.is_empty() && !self.ended {
                let n = self.inner.read(&mut self.raw)?;
                (self.pending, self.ended) = (0..n, n == 0);
            }
            let input = &self.raw[self.pending.clone()];
            let (result, read, written) =
                self.decoder.decode_to_utf8_without_replacement(input, &mut self.text, self.ended);
            self.pending.start += read;
            self.ready = 0..written;
            if let DecoderResult::Malformed(..) = result {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("the file is not valid {}; choose its encoding", self.decoder.encoding().name()),
                ));
            }
            self.finished = self.ended && result == DecoderResult::InputEmpty;
        }
        let n = out.len().min(self.ready.len());
        out[..n].copy_from_slice(&self.text[self.ready.start..self.ready.start + n]);
        self.ready.start += n;
        Ok(n)
    }
}

/// Counts the bytes read from a file, for progress.
pub(crate) struct Counted<R>(pub R, pub Arc<AtomicU64>);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(out)?;
        self.1.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Target of `Format::SqlInsert`.
#[derive(Clone, Debug)]
pub struct InsertTarget {
    pub dialect: Dialect,
    pub schema: Option<String>,
    pub table: String,
}

const XLSX_ROWS: u64 = 1_048_575;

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

pub(crate) fn is_number(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
        && s.parse::<f64>().is_ok()
}

pub(crate) fn bytes_literal(d: Dialect, bytes: &[u8]) -> String {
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
                let delimiter = options.delimiter.unwrap_or(if format == Format::Tsv { b'\t' } else { b',' });
                let mut out = csv::WriterBuilder::new().delimiter(delimiter).from_writer(file()?);
                if options.header {
                    out.write_record(columns.iter().map(|c| &c.name)).map_err(io)?;
                }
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
    result: QueryResult,
    format: Format,
    path: &Path,
    options: &TextOptions,
    target: Option<&InsertTarget>,
    progress: impl FnMut(u64) + Send,
) -> Result<u64> {
    export_until(result, format, path, options, target, &CancelToken::new(), progress).await
}

/// `export` that stops with `DbError::Cancelled` when `cancel` is marked.
pub async fn export_until(
    mut result: QueryResult,
    format: Format,
    path: &Path,
    options: &TextOptions,
    target: Option<&InsertTarget>,
    cancel: &CancelToken,
    mut progress: impl FnMut(u64) + Send,
) -> Result<u64> {
    let mut writer = Writer::new(format, path, &result.columns, options, target)?;
    let mut count = 0;
    while let Some(chunk) = poll_fn(|cx| result.rows.as_mut().poll_next(cx)).await {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        for row in chunk? {
            writer.row(&row)?;
            count += 1;
        }
        progress(count);
    }
    writer.finish(path)?;
    Ok(count)
}

/// A record's values, or why it cannot be read.
pub type Record = std::result::Result<Vec<Option<String>>, String>;

/// Calls `each` with every record of a CSV, TSV or JSON file, preceded by the column names, and stops
/// at the first one that cannot be read. `each` returns false to stop early. JSON must be an array of
/// objects; its columns are the keys of the first object.
pub fn read_records(
    format: Format,
    path: &Path,
    options: &TextOptions,
    mut each: impl FnMut(&[String], Vec<Option<String>>) -> Result<bool>,
) -> Result<()> {
    read_each(format, path, options, Arc::default(), |names, record| each(names, record.map_err(DbError::Other)?))
}

/// `read_records` that hands over broken records too and counts the bytes read into `read`.
pub(crate) fn read_each(
    format: Format,
    path: &Path,
    options: &TextOptions,
    read: Arc<AtomicU64>,
    mut each: impl FnMut(&[String], Record) -> Result<bool>,
) -> Result<()> {
    let file = File::open(path).map_err(|e| io(format!("{}: {e}", path.display())))?;
    let file = Counted(file, read);
    match format {
        Format::Csv | Format::Tsv => {
            let delimiter = options.delimiter.unwrap_or(if format == Format::Tsv { b'\t' } else { b',' });
            let mut reader = csv::ReaderBuilder::new()
                .delimiter(delimiter)
                .quoting(options.quote.is_some())
                .quote(options.quote.unwrap_or(b'"'))
                .has_headers(false)
                .flexible(true)
                .from_reader(TextReader::new(file, options.encoding));
            let mut names: Vec<String> = Vec::new();
            for record in reader.records() {
                let record = record.map_err(io)?;
                if names.is_empty() {
                    names = if options.header {
                        record.iter().map(str::to_owned).collect()
                    } else {
                        (1..=record.len()).map(|i| format!("column_{i}")).collect()
                    };
                    if options.header {
                        continue;
                    }
                }
                let values = if record.len() == names.len() {
                    Ok(record.iter().map(|f| (f != options.null).then(|| f.to_owned())).collect())
                } else {
                    let line = record.position().map_or(0, csv::Position::line);
                    Err(format!("line {line} has {} fields, not {}", record.len(), names.len()))
                };
                if !each(&names, values)? {
                    break;
                }
            }
            Ok(())
        }
        Format::Json => {
            let mut stop = None;
            let mut each = |names: &[String], values| each(names, Ok(values));
            let mut reader =
                serde_json::Deserializer::from_reader(BufReader::new(TextReader::new(file, options.encoding)));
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
    } else if (shape.starts_with("9999-99-99 99:99") || shape.starts_with("9999-99-99T99:99"))
        && !shape[11..].contains(['Z', '+', '-'])
    {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_type_guesses() {
        assert_eq!(literal(Dialect::Postgres, &Value::Bytes(vec![0, 255])), "'\\x00ff'");
        assert_eq!(literal(Dialect::MySql, &Value::Text("a'\\".into())), "'a''\\\\'");
        assert_eq!(literal(Dialect::Sqlite, &Value::Decimal("NaN".into())), "'NaN'");
        let types: Vec<_> = ["1", "1.5", "007", "2024-01-02", "2024-01-02 03:04:05", "TRUE"].map(guess).into();
        use GuessedType::*;
        assert_eq!(types, [Integer, Decimal, Text, Date, Timestamp, Boolean]);
    }
}
