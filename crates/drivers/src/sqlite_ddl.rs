//! Reads from `CREATE TABLE` scripts what SQLite's PRAGMAs do not report: CHECK and generated
//! expressions, collations, constraint names, and clauses that a table rebuild would lose.

#[derive(Debug, PartialEq)]
struct Token<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    depth: u32,
}

impl Token<'_> {
    fn is(&self, word: &str) -> bool {
        self.text.eq_ignore_ascii_case(word)
    }
}

/// Words, quoted names, strings and single punctuation. `depth` counts the enclosing parentheses.
fn tokens(sql: &str) -> Vec<Token<'_>> {
    let bytes = sql.as_bytes();
    let (mut out, mut i, mut depth) = (Vec::new(), 0, 0u32);
    while i < bytes.len() {
        let start = i;
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if sql[i..].starts_with("--") {
            i = sql[i..].find('\n').map_or(sql.len(), |n| i + n);
            continue;
        }
        if sql[i..].starts_with("/*") {
            i = sql[i + 2..].find("*/").map_or(sql.len(), |n| i + n + 4);
            continue;
        }
        if matches!(c, b'\'' | b'"' | b'`' | b'[') {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            while i < bytes.len() {
                if bytes[i] == close {
                    // A doubled quote stays inside.
                    if c != b'[' && bytes.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
        } else if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] >= 0x80) {
                i += 1;
            }
        } else {
            i += 1;
        }
        if c == b')' {
            depth = depth.saturating_sub(1);
        }
        out.push(Token { text: &sql[start..i], start, end: i, depth });
        if c == b'(' {
            depth += 1;
        }
    }
    out
}

pub(crate) fn unquote(name: &str) -> String {
    let mut chars = name.chars();
    match (chars.next(), chars.next_back()) {
        (Some(q @ ('"' | '`' | '\'')), Some(_)) => chars.as_str().replace(&format!("{q}{q}"), &q.to_string()),
        (Some('['), Some(']')) => chars.as_str().to_owned(),
        _ => name.to_owned(),
    }
}

/// Index of the parenthesis closing the one at `open`.
fn close_of(tokens: &[Token], open: usize) -> usize {
    let depth = tokens[open].depth;
    tokens.iter().skip(open + 1).position(|t| t.text == ")" && t.depth == depth).map_or(tokens.len(), |p| open + 1 + p)
}

fn inner<'a>(sql: &'a str, tokens: &[Token], open: usize) -> &'a str {
    let end = tokens.get(close_of(tokens, open)).map_or(sql.len(), |t| t.start);
    sql[tokens[open].end..end].trim()
}

#[derive(Debug, Default)]
pub(crate) struct ColumnExtra {
    pub name: String,
    pub collation: Option<String>,
    pub generated: Option<String>,
    pub auto_increment: bool,
}

#[derive(Debug, Default)]
pub(crate) struct TableExtra {
    pub columns: Vec<ColumnExtra>,
    pub checks: Vec<String>,
    pub primary_key_name: Option<String>,
    /// Referencing columns and constraint name of each named foreign key.
    pub foreign_key_names: Vec<(Vec<String>, String)>,
    /// `WITHOUT ROWID`, `STRICT`.
    pub options: Option<String>,
    pub blockers: Vec<String>,
}

pub(crate) fn table_extra(sql: &str) -> TableExtra {
    let tokens = tokens(sql);
    let mut extra = TableExtra::default();
    let Some(open) = tokens.iter().position(|t| t.text == "(") else { return extra };
    let close = close_of(&tokens, open);
    let tail = tokens.get(close).map_or("", |t| sql[t.end..].trim().trim_end_matches(';').trim());
    extra.options = (!tail.is_empty()).then(|| tail.to_owned());

    let body = &tokens[open + 1..close];
    for item in body.split(|t| t.text == "," && t.depth == 1) {
        let Some(first) = item.first() else { continue };
        let table_level = ["constraint", "primary", "unique", "check", "foreign"].iter().any(|w| first.is(w));
        let mut column = ColumnExtra::default();
        if !table_level {
            column.name = unquote(first.text);
        }
        let mut pending_name = None;
        let mut key_columns = Vec::new();
        let top: Vec<usize> = (0..item.len()).filter(|&i| item[i].depth == 1).collect();
        for (at, &i) in top.iter().enumerate() {
            let next = |n: usize| top.get(at + n).map(|&j| &item[j]);
            let token = &item[i];
            let open_next = next(1).filter(|t| t.text == "(").map(|_| top[at + 1]);
            if token.is("constraint") {
                pending_name = next(1).map(|t| unquote(t.text));
            } else if token.is("check") {
                if let Some(j) = open_next {
                    extra.checks.push(inner(sql, item, j).to_owned());
                }
            } else if token.is("collate") && !table_level {
                column.collation = next(1).map(|t| unquote(t.text));
            } else if token.is("as") && !table_level {
                if let Some(j) = open_next {
                    column.generated = Some(inner(sql, item, j).to_owned());
                    // After `(` and `)` comes the storage keyword.
                    if !next(3).is_some_and(|t| t.is("stored")) {
                        extra.blockers.push("virtual generated column".into());
                    }
                }
            } else if token.is("autoincrement") {
                column.auto_increment = true;
            } else if token.is("primary") {
                extra.primary_key_name = pending_name.take().or(extra.primary_key_name.take());
                let list = if table_level { next(2).filter(|t| t.text == "(").map(|_| top[at + 2]) } else { None };
                let desc = match list {
                    Some(j) => item[j..close_of(item, j)].iter().any(|t| t.is("desc") || t.is("collate")),
                    None => next(2).is_some_and(|t| t.is("desc")),
                };
                if desc {
                    extra.blockers.push("primary key with DESC or COLLATE".into());
                }
            } else if token.is("foreign") {
                if let Some(j) = next(2).filter(|t| t.text == "(").map(|_| top[at + 2]) {
                    let names = item[j + 1..close_of(item, j)].iter().filter(|t| t.text != ",");
                    key_columns = names.map(|t| unquote(t.text)).collect();
                }
            } else if token.is("references") {
                if !table_level {
                    key_columns = vec![column.name.clone()];
                }
                if let Some(name) = pending_name.take() {
                    extra.foreign_key_names.push((key_columns.clone(), name));
                }
            } else if token.is("deferrable") && !(at > 0 && item[top[at - 1]].is("not")) {
                extra.blockers.push("deferrable foreign key".into());
            } else if token.is("conflict") {
                extra.blockers.push("ON CONFLICT clause".into());
            }
        }
        if !table_level {
            extra.columns.push(column);
        }
    }
    extra
}

/// The condition of a partial index.
pub(crate) fn index_predicate(sql: &str) -> Option<String> {
    let tokens = tokens(sql);
    let at = tokens.iter().find(|t| t.depth == 0 && t.is("where"))?;
    Some(sql[at.end..].trim().trim_end_matches(';').trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_pragmas_hide() {
        let extra = table_extra(
            "CREATE TABLE \"t(\" (\n  id INTEGER CONSTRAINT pk PRIMARY KEY AUTOINCREMENT, -- ) ,\n  \
             [a b] TEXT COLLATE NOCASE CHECK (length([a b]) > 0 AND [a b] <> ')'),\n  \
             g INT AS (cast(id AS int) + 1) STORED,\n  p INT,\n  \
             CONSTRAINT fk_p FOREIGN KEY (p) REFERENCES u (id) ON DELETE SET DEFAULT,\n  \
             CHECK (p > 0)\n) WITHOUT ROWID",
        );
        assert_eq!(extra.primary_key_name.as_deref(), Some("pk"));
        assert!(extra.columns[0].auto_increment);
        assert_eq!(extra.columns[1].name, "a b");
        assert_eq!(extra.columns[1].collation.as_deref(), Some("NOCASE"));
        assert_eq!(extra.columns[2].generated.as_deref(), Some("cast(id AS int) + 1"));
        assert_eq!(extra.checks, ["length([a b]) > 0 AND [a b] <> ')'", "p > 0"]);
        assert_eq!(extra.foreign_key_names, [(vec!["p".to_owned()], "fk_p".to_owned())]);
        assert_eq!(extra.options.as_deref(), Some("WITHOUT ROWID"));
        assert!(extra.blockers.is_empty(), "{:?}", extra.blockers);
    }

    #[test]
    fn flags_what_a_rebuild_would_lose() {
        let extra = table_extra(
            "CREATE TABLE t (a INTEGER PRIMARY KEY DESC, b UNIQUE ON CONFLICT IGNORE, \
             c REFERENCES t DEFERRABLE INITIALLY DEFERRED, d AS (a), e REFERENCES t NOT DEFERRABLE)",
        );
        assert_eq!(extra.blockers.len(), 4, "{:?}", extra.blockers);
        assert_eq!(index_predicate("CREATE INDEX i ON t (a) WHERE a > 1;").as_deref(), Some("a > 1"));
        assert_eq!(index_predicate("CREATE INDEX i ON t (a)"), None);
    }
}
