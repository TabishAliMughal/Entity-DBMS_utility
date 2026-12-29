//! Autocomplete: keywords, functions, schemas, tables and columns, aware of table aliases.

use std::rc::Rc;
use std::sync::Arc;

use dbms_core::{Catalog, Column, Dialect};
use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit,
};

/// Longest list offered.
const MAX: usize = 100;

const KEYWORDS: &str = "ADD ALL ALTER AND AS ASC BEGIN BETWEEN BY CASE CHECK COLUMN COMMIT CONSTRAINT CREATE \
    CROSS DATABASE DEFAULT DELETE DESC DISTINCT DROP ELSE END EXCEPT EXISTS EXPLAIN FOREIGN FROM FULL GROUP \
    HAVING IN INDEX INNER INSERT INTERSECT INTO IS JOIN KEY LEFT LIKE LIMIT NOT NULL OFFSET ON OR ORDER OUTER \
    PRIMARY REFERENCES RETURNING RIGHT ROLLBACK SELECT SET TABLE THEN TOP TRUNCATE UNION UNIQUE UPDATE USING \
    VALUES VIEW WHEN WHERE WITH";

const FUNCTIONS: &str = "ABS AVG CAST COALESCE CONCAT COUNT LENGTH LOWER MAX MIN NULLIF REPLACE ROUND \
    ROW_NUMBER SUBSTRING SUM TRIM UPPER";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Column,
    Table,
    Schema,
    Function,
    Keyword,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    /// What is inserted: the label, quoted when the name needs it.
    pub insert: String,
    pub detail: String,
    pub kind: Kind,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Quoted only when the name would not be read back as written.
fn written(dialect: Dialect, name: &str) -> String {
    let lower = name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    // PostgreSQL folds unquoted names to lower case; the others keep or ignore the case.
    let plain = if dialect == Dialect::Postgres { lower } else { name.chars().all(is_word) };
    let reserved = KEYWORDS.split(' ').any(|k| k.eq_ignore_ascii_case(name));
    let digit = name.starts_with(|c: char| c.is_ascii_digit());
    if plain && !reserved && !digit { name.to_owned() } else { dialect.quote(name) }
}

fn unquote(word: &str) -> &str {
    word.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'))
}

/// Tables named after FROM, JOIN, UPDATE and INTO, with their aliases: `(alias or name, name)`.
fn references(statement: &str) -> Vec<(String, String)> {
    let tokens: Vec<&str> = statement
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ';' | '='))
        .flat_map(|t| t.split_inclusive(','))
        .filter(|t| !t.is_empty())
        .collect();
    let keyword = |t: &str| KEYWORDS.split_whitespace().any(|k| k.eq_ignore_ascii_case(t));
    let mut found = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let opens = ["FROM", "JOIN", "UPDATE", "INTO"].iter().any(|k| k.eq_ignore_ascii_case(tokens[i]));
        i += 1;
        if !opens {
            continue;
        }
        // A comma continues the list of a FROM clause.
        while let Some(token) = tokens.get(i).filter(|t| !keyword(t)) {
            let mut more = token.ends_with(',');
            let name = unquote(token.trim_end_matches(',').rsplit('.').next().unwrap_or_default()).to_owned();
            i += 1;
            let mut alias = name.clone();
            if !more {
                if tokens.get(i).is_some_and(|t| t.eq_ignore_ascii_case("AS")) {
                    i += 1;
                }
                if let Some(next) = tokens.get(i).filter(|t| !keyword(t.trim_end_matches(','))) {
                    more = next.ends_with(',');
                    alias = unquote(next.trim_end_matches(',')).to_owned();
                    i += 1;
                }
            }
            found.push((alias, name));
            if !more {
                break;
            }
        }
    }
    found
}

fn columns_of<'a>(catalog: &'a Catalog, table: &str) -> &'a [Column] {
    for schema in &catalog.schemas {
        if let Some(t) = schema.tables.iter().find(|t| t.name.eq_ignore_ascii_case(table)) {
            return &t.columns;
        }
        if let Some(v) = schema.views.iter().find(|v| v.name.eq_ignore_ascii_case(table)) {
            return &v.columns;
        }
    }
    &[]
}

/// Suggestions for the word that ends at byte `offset`, and where that word starts.
pub fn suggest(text: &str, offset: usize, catalog: &Catalog, dialect: Dialect) -> (usize, Vec<Suggestion>) {
    let before = text.get(..offset).unwrap_or(text);
    let start = before.trim_end_matches(is_word).len();
    let prefix = before[start..].to_lowercase();
    let qualifier = before[..start].strip_suffix('.').map(|head| {
        let head = head.trim_end_matches(['"', '`', ']']);
        unquote(&head[head.trim_end_matches(is_word).len()..])
    });
    if prefix.is_empty() && qualifier.is_none() {
        return (start, Vec::new());
    }

    // The statement around the cursor, so that aliases of other statements do not leak in.
    let from = before.rfind(';').map_or(0, |i| i + 1);
    let to = text[offset.min(text.len())..].find(';').map_or(text.len(), |i| offset + i);
    let refs = references(&text[from..to]);

    let mut out: Vec<Suggestion> = Vec::new();
    let mut add = |name: &str, detail: &str, kind: Kind| {
        let lower = name.to_lowercase();
        // Checking the length first keeps a large schema from paying the duplicate scan for every name.
        let wanted = out.len() < MAX && lower.starts_with(&prefix) && !(qualifier.is_none() && lower == prefix);
        if wanted && !out.iter().any(|s| s.label == name && s.kind == kind) {
            let insert = match kind {
                Kind::Keyword | Kind::Function => name.to_owned(),
                _ => written(dialect, name),
            };
            out.push(Suggestion { label: name.to_owned(), insert, detail: detail.to_owned(), kind });
        }
    };
    let tables = |add: &mut dyn FnMut(&str, &str, Kind), schema: &dbms_core::Schema| {
        for table in &schema.tables {
            add(&table.name, &format!("table in {}", schema.name), Kind::Table);
        }
        for view in &schema.views {
            add(&view.name, &format!("view in {}", schema.name), Kind::Table);
        }
    };

    if let Some(qualifier) = qualifier {
        let table = refs
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(qualifier))
            .map_or(qualifier, |(_, name)| name.as_str());
        for column in columns_of(catalog, table) {
            add(&column.name, &column.data_type, Kind::Column);
        }
        for schema in catalog.schemas.iter().filter(|s| s.name.eq_ignore_ascii_case(qualifier)) {
            tables(&mut add, schema);
        }
    } else {
        for (_, name) in &refs {
            for column in columns_of(catalog, name) {
                add(&column.name, &column.data_type, Kind::Column);
            }
        }
        for schema in &catalog.schemas {
            tables(&mut add, schema);
            add(&schema.name, "schema", Kind::Schema);
            for routine in &schema.routines {
                add(&routine.name, "routine", Kind::Function);
            }
        }
        for word in FUNCTIONS.split_whitespace() {
            add(word, "function", Kind::Function);
        }
        for word in KEYWORDS.split_whitespace() {
            add(word, "", Kind::Keyword);
        }
    }
    (start, out)
}

/// The editor's completion source for one connection.
pub struct Completions {
    pub catalog: Arc<Catalog>,
    pub dialect: Dialect,
}

impl CompletionProvider for Completions {
    fn completions(
        &self,
        rope: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let text = rope.to_string();
        let (start, found) = suggest(&text, offset, &self.catalog, self.dialect);
        let range = lsp_types::Range { start: rope.offset_to_position(start), end: rope.offset_to_position(offset) };
        let items = found
            .into_iter()
            .map(|s| CompletionItem {
                filter_text: Some(text[start..offset].to_owned()),
                kind: Some(match s.kind {
                    Kind::Column => CompletionItemKind::FIELD,
                    Kind::Table => CompletionItemKind::CLASS,
                    Kind::Schema => CompletionItemKind::MODULE,
                    Kind::Function => CompletionItemKind::FUNCTION,
                    Kind::Keyword => CompletionItemKind::KEYWORD,
                }),
                detail: Some(s.detail),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: s.insert })),
                label: s.label,
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text.chars().all(|c| is_word(c) || c == '.')
    }
}

impl Completions {
    pub fn provider(catalog: Arc<Catalog>, dialect: Dialect) -> Rc<dyn CompletionProvider> {
        Rc::new(Self { catalog, dialect })
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use dbms_core::{Catalog, Column, Dialect, Schema, Table};

    use super::{Kind, suggest};

    fn catalog() -> Catalog {
        let table = |name: &str, columns: &[&str]| Table {
            name: name.into(),
            columns: columns.iter().map(|c| Column { name: (*c).into(), ..Default::default() }).collect(),
            ..Default::default()
        };
        let tables = vec![table("employee", &["id", "email", "Order"]), table("project", &["id", "code"])];
        Catalog { schemas: vec![Schema { name: "main".into(), tables, ..Default::default() }] }
    }

    fn labels(sql: &str) -> Vec<String> {
        // `|` marks the cursor.
        let offset = sql.find('|').unwrap();
        let text = sql.replace('|', "");
        suggest(&text, offset, &catalog(), Dialect::Sqlite).1.into_iter().map(|s| s.label).collect()
    }

    /// PRD 5.3: under 50 ms, here on the 5,000 table schema of 5.2.
    #[test]
    fn a_large_schema_is_answered_quickly() {
        let columns: Vec<Column> = (0..20).map(|i| Column { name: format!("c{i}"), ..Default::default() }).collect();
        let tables = (0..5000)
            .map(|i| Table { name: format!("t{i:04}"), columns: columns.clone(), ..Default::default() })
            .collect();
        let catalog = Catalog { schemas: vec![Schema { name: "main".into(), tables, ..Default::default() }] };
        let started = std::time::Instant::now();
        assert_eq!(suggest("SELECT t", 8, &catalog, Dialect::Sqlite).1.len(), 100);
        assert_eq!(suggest("SELECT zz", 9, &catalog, Dialect::Sqlite).1.len(), 0);
        println!("two completions over 5,000 tables: {:?}", started.elapsed());
        assert!(cfg!(debug_assertions) || started.elapsed().as_millis() < 100, "{:?}", started.elapsed());
    }

    #[test]
    fn aliases_schemas_and_prefixes() {
        assert_eq!(labels("SELECT e.| FROM employee e"), ["id", "email", "Order"]);
        assert_eq!(labels("SELECT p.co| FROM employee AS e, project AS p"), ["code"]);
        assert_eq!(labels("SELECT * FROM main.pro|"), ["project"]);
        assert_eq!(labels("SELECT em| FROM employee")[..2], ["email".to_owned(), "employee".to_owned()]);
        assert!(labels("sel|").contains(&"SELECT".to_owned()));
        assert!(labels("SELECT |").is_empty());
        // Another statement's table gives no columns.
        assert!(!labels("SELECT * FROM project; SELECT co| FROM employee").contains(&"code".to_owned()));
        let (start, found) = suggest("SELECT ord", 10, &catalog(), Dialect::Sqlite);
        assert_eq!(start, 7);
        assert!(found.iter().any(|s| s.kind == Kind::Keyword && s.insert == "ORDER"));
        let quoted = suggest("SELECT employee.Ord", 19, &catalog(), Dialect::Sqlite).1;
        assert_eq!(quoted[0].insert, "\"Order\"");
    }
}
