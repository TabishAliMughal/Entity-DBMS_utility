//! Splitting a script into statements.

use crate::Dialect;

/// The statements of `script` without their terminators. Understands quotes, comments,
/// PostgreSQL dollar quotes, `DELIMITER` (MySQL), `GO` (SQL Server), PL/SQL blocks ended by `/` (Oracle)
/// and SQLite trigger bodies.
pub fn split(d: Dialect, script: &str) -> Vec<String> {
    scan(d, script, &mut ";".to_owned(), true).0
}

/// `split` for a script that arrives in pieces of whole lines: the statements that are complete and
/// the number of bytes they take. `delimiter` starts as `;` and is kept between calls. With `last`
/// the unterminated end is a statement too.
pub fn scan(d: Dialect, script: &str, delimiter: &mut String, last: bool) -> (Vec<String>, usize) {
    use Dialect::*;
    let mut out = Vec::new();
    let bytes = script.as_bytes();
    let (mut i, mut start) = (0, 0);
    // First words of the statement, to recognise a trigger, and the BEGIN/CASE nesting inside it.
    let mut words: Vec<String> = Vec::new();
    let mut depth = 0u32;
    // Whether the statement has anything but comments.
    let mut code = false;

    let skip_to =
        |from: usize, needle: &str| script[from..].find(needle).map_or(script.len(), |n| from + n + needle.len());

    while i < bytes.len() {
        let c = bytes[i];
        let rest = &script[i..];
        // Only called where cheap tests passed: it scans back to the previous line break.
        let line_start = || script[..i].rsplit('\n').next().is_some_and(|l| l.trim().is_empty());
        if d == MySql && !code && rest.get(..10).is_some_and(|w| w.eq_ignore_ascii_case("DELIMITER ")) && line_start() {
            let end = skip_to(i, "\n");
            *delimiter = script[i + 10..end].trim().to_owned();
            if delimiter.is_empty() {
                *delimiter = ";".into();
            }
            i = end;
            start = end;
            continue;
        }
        if d == MsSql && rest.get(..2).is_some_and(|w| w.eq_ignore_ascii_case("GO")) && line_start() {
            let end = skip_to(i, "\n");
            if script[i..end].trim().eq_ignore_ascii_case("GO") {
                if code {
                    out.push(script[start..i].trim().to_owned());
                }
                (i, start, code) = (end, end, false);
                words.clear();
                continue;
            }
        }
        if d == Oracle && c == b'/' && rest.split('\n').next().is_some_and(|l| l.trim_end() == "/") && line_start() {
            if code {
                out.push(script[start..i].trim().to_owned());
            }
            (i, start, code) = (i + 1, i + 1, false);
            words.clear();
            continue;
        }
        // A PL/SQL block holds `;` itself. `BEGIN;` alone is the editor's transaction start.
        let block = d == Oracle
            && words.first().is_some_and(|first| {
                first == "DECLARE"
                    || (first == "BEGIN" && words.len() > 1)
                    || (first == "CREATE"
                        && words.iter().any(|w| ["FUNCTION", "PROCEDURE", "TRIGGER", "PACKAGE"].contains(&w.as_str())))
            });
        // So does a T-SQL program, which runs to `GO` or the end.
        let block = block
            || (d == MsSql
                && words.first().is_some_and(|first| first == "CREATE" || first == "ALTER")
                && words.iter().any(|w| ["FUNCTION", "PROCEDURE", "PROC", "TRIGGER"].contains(&w.as_str())));
        if rest.starts_with(delimiter.as_str()) && depth == 0 && !block {
            if code {
                out.push(script[start..i].trim().to_owned());
            }
            i += delimiter.len();
            (start, code) = (i, false);
            words.clear();
            continue;
        }
        if rest.starts_with("--") || (d == MySql && c == b'#') {
            i = skip_to(i, "\n");
            continue;
        }
        if rest.starts_with("/*") {
            // MySQL runs the contents of `/*! ... */`.
            code |= d == MySql && rest.starts_with("/*!");
            i = skip_to(i + 2, "*/");
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        code = true;
        if matches!(c, b'\'' | b'"' | b'`') || (c == b'[' && matches!(d, MsSql | Sqlite)) {
            let close = if c == b'[' { b']' } else { c };
            // Backslash escapes: MySQL and friends, and PostgreSQL's E'...'.
            let escapes = c != b'`'
                && (matches!(d, MySql | ClickHouse | Snowflake)
                    || (d == Postgres && i > 0 && matches!(bytes[i - 1], b'e' | b'E')));
            i += 1;
            while i < bytes.len() {
                if escapes && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == close {
                    if bytes.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            continue;
        }
        if c == b'$' && matches!(d, Postgres | Redshift | Snowflake | DuckDb) {
            let tag_end = rest[1..].find(|ch: char| !(ch.is_alphanumeric() || ch == '_'));
            if let Some(n) = tag_end.filter(|&n| rest.as_bytes()[n + 1] == b'$') {
                let tag = &rest[..n + 2];
                i = skip_to(i + tag.len(), tag);
                continue;
            }
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let len = rest
                .find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || (ch == '$' && !delimiter.starts_with('$'))))
                .unwrap_or(rest.len());
            // A non-ASCII symbol is one character long.
            let len = len.max(rest.chars().next().map_or(1, char::len_utf8));
            let word = rest[..len].to_ascii_uppercase();
            if words.len() < 4 {
                words.push(word.clone());
            }
            if d == Sqlite && words.first().is_some_and(|w| w == "CREATE") && words.iter().any(|w| w == "TRIGGER") {
                match word.as_str() {
                    "BEGIN" | "CASE" => depth += 1,
                    "END" => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            i += len;
            continue;
        }
        i += 1;
    }
    if code && last {
        out.push(script[start..].trim().to_owned());
        start = script.len();
    }
    (out, start)
}

/// The statements of `script` with the byte offset at which each one starts.
/// The only statement of `script`, for callers that put text in front of it.
pub fn single(d: Dialect, script: &str) -> crate::Result<String> {
    let mut all = split(d, script);
    match (all.pop(), all.is_empty()) {
        (Some(statement), true) => Ok(statement),
        _ => Err(crate::DbError::Other("explain takes exactly one statement".into())),
    }
}

pub fn statements(d: Dialect, script: &str) -> Vec<(usize, String)> {
    let mut from = 0;
    split(d, script)
        .into_iter()
        .map(|statement| {
            // Statements are trimmed slices of the script, in order.
            let start = script[from..].find(&statement).map_or(from, |n| from + n);
            from = start + statement.len();
            (start, statement)
        })
        .collect()
}

/// The statement the cursor at byte `cursor` belongs to: the last one that starts before it, so that
/// the position after the terminator still counts. A following line starts the next statement.
pub fn statement_at(d: Dialect, script: &str, cursor: usize) -> Option<(usize, String)> {
    let all = statements(d, script);
    let line_of = |at: usize| script.as_bytes()[..at.min(script.len())].iter().filter(|&&b| b == b'\n').count();
    let next = all.iter().position(|(start, _)| *start > cursor).unwrap_or(all.len());
    if let (Some((start, _)), Some(previous)) = (all.get(next), next.checked_sub(1).and_then(|i| all.get(i))) {
        let previous_end = line_of(previous.0 + previous.1.len());
        if line_of(cursor) == line_of(*start) && line_of(cursor) != previous_end {
            return all.into_iter().nth(next);
        }
    }
    all.into_iter().nth(next.saturating_sub(1))
}

/// The first word of a statement, upper case, after comments and opening parentheses.
pub fn first_word(mut statement: &str) -> String {
    loop {
        statement = statement.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        statement = if let Some(rest) = statement.strip_prefix("--") {
            rest.split_once('\n').map_or("", |(_, rest)| rest)
        } else if let Some(rest) = statement.strip_prefix("/*") {
            rest.split_once("*/").map_or("", |(_, rest)| rest)
        } else {
            break;
        };
    }
    statement.chars().take_while(char::is_ascii_alphabetic).collect::<String>().to_ascii_uppercase()
}

/// Whether the editor may send this on a read-only connection. The session itself is read-only too;
/// this keeps a statement from switching that back.
pub fn read_only_allows(statement: &str) -> bool {
    let reads = ["SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "WITH", "VALUES", "TABLE", "PRAGMA", "USE"];
    let lower = statement.to_ascii_lowercase();
    reads.contains(&first_word(statement).as_str()) && !lower.contains("set_config")
}

/// Why a statement should be confirmed before it runs: an `UPDATE` or `DELETE` that reaches every
/// row, and on a production connection anything that drops or empties.
pub fn risk(statement: &str, production: bool) -> Option<&'static str> {
    let words = top_words(statement);
    let first = first_word(statement);
    let has = |word: &str| words.iter().any(|w| w == word);
    let writes = match first.as_str() {
        "UPDATE" | "DELETE" => true,
        "WITH" => has("UPDATE") || has("DELETE"),
        _ => false,
    };
    if writes && !has("WHERE") {
        Some("It has no WHERE clause, so it changes every row of the table.")
    } else if production && (first == "DROP" || first == "TRUNCATE" || (first == "ALTER" && has("DROP"))) {
        Some("It removes something from a production database.")
    } else {
        None
    }
}

/// Whether the statement says itself how many rows it wants.
pub fn has_limit(statement: &str) -> bool {
    top_words(statement).iter().any(|w| matches!(w.as_str(), "LIMIT" | "TOP" | "FETCH"))
}

/// The words of a statement outside quotes, comments and parentheses, upper case.
/// One name part of a statement, as written.
#[derive(Debug, Clone, PartialEq)]
pub struct Name {
    pub text: String,
    pub quoted: bool,
}

impl Name {
    /// Whether this names `other`: exactly when quoted, ignoring case when not.
    pub fn is(&self, other: &str) -> bool {
        if self.quoted { self.text == other } else { self.text.eq_ignore_ascii_case(other) }
    }
}

struct Token {
    /// `Some` for a word or a quoted name.
    name: Option<Name>,
    /// The punctuation character, `'` for a string literal, else `\0`.
    mark: char,
    start: usize,
    end: usize,
}

impl Token {
    fn keyword(&self, word: &str) -> bool {
        self.name.as_ref().is_some_and(|n| !n.quoted && n.text.eq_ignore_ascii_case(word))
    }
}

/// Names and punctuation of a statement; comments are left out.
fn tokens(d: Dialect, sql: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = sql.char_indices().peekable();
    let backslash = matches!(d, Dialect::MySql | Dialect::ClickHouse | Dialect::Snowflake);
    while let Some((start, c)) = chars.next() {
        let mut name = None;
        let mut mark = c;
        match c {
            c if c.is_whitespace() => continue,
            '-' if chars.peek().is_some_and(|&(_, n)| n == '-') => {
                chars.by_ref().find(|&(_, x)| x == '\n');
                continue;
            }
            '#' if d == Dialect::MySql => {
                chars.by_ref().find(|&(_, x)| x == '\n');
                continue;
            }
            '/' if chars.peek().is_some_and(|&(_, n)| n == '*') => {
                chars.next();
                let mut last = ' ';
                chars.by_ref().find(|&(_, x)| std::mem::replace(&mut last, x) == '*' && x == '/');
                continue;
            }
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                let mut text = String::new();
                while let Some((_, x)) = chars.next() {
                    if x == '\\' && backslash && c != '`' {
                        chars.next();
                    } else if x != close {
                        text.push(x);
                    } else if chars.peek().is_some_and(|&(_, n)| n == close) {
                        chars.next();
                        text.push(x);
                    } else {
                        break;
                    }
                }
                // A double quoted text is a string in MySQL.
                if c == '\'' || (c == '"' && d == Dialect::MySql) {
                    mark = '\'';
                } else {
                    name = Some(Name { text, quoted: true });
                    mark = '\0';
                }
            }
            c if c.is_alphanumeric() || c == '_' || c == '#' || c == '@' => {
                let mut text = c.to_string();
                while let Some(&(_, x)) = chars.peek()
                    && (x.is_alphanumeric() || matches!(x, '_' | '$' | '#'))
                {
                    text.push(x);
                    chars.next();
                }
                name = Some(Name { text, quoted: false });
                mark = '\0';
            }
            _ => {}
        }
        let end = chars.peek().map_or(sql.len(), |&(i, _)| i);
        out.push(Token { name, mark, start, end });
    }
    out
}

/// `a.b.c` at `at`; the parts and the index after them.
fn dotted(t: &[Token], mut at: usize) -> (Vec<Name>, usize) {
    let mut parts = Vec::new();
    while let Some(name) = t.get(at).and_then(|x| x.name.clone()) {
        parts.push(name);
        at += 1;
        if t.get(at).is_some_and(|x| x.mark == '.') && t.get(at + 1).is_some_and(|x| x.name.is_some()) {
            at += 1;
        } else {
            break;
        }
    }
    (parts, at)
}

/// The one table a result can be written back to.
#[derive(Debug, PartialEq)]
pub struct Source {
    /// The name as written: database, schema and table, or fewer.
    pub table: Vec<Name>,
    /// The columns selected by name; `None` for `*`.
    pub columns: Option<Vec<Name>>,
}

/// The table behind a plain `SELECT` of one table, or why its rows cannot be edited.
pub fn editable_source(d: Dialect, statement: &str) -> std::result::Result<Source, &'static str> {
    const COMPUTED: &str = "it has expressions, aggregates or renamed columns";
    let t = tokens(d, statement);
    let word = |i: usize, w: &str| t.get(i).is_some_and(|x| x.keyword(w));
    let mark = |i: usize| t.get(i).map_or('\0', |x| x.mark);
    if !word(0, "SELECT") {
        return Err("only a SELECT from one table can be edited");
    }
    let mut i = 1;
    if word(i, "ALL") {
        i += 1;
    }
    if word(i, "DISTINCT") {
        return Err("DISTINCT merges rows");
    }
    if word(i, "TOP") {
        i += if mark(i + 1) == '(' { 4 } else { 2 };
    }
    let mut columns = Some(Vec::new());
    loop {
        if mark(i) == '*' {
            columns = None;
            i += 1;
        } else {
            let (parts, next) = dotted(&t, i);
            let Some(last) = parts.last().cloned() else { return Err(COMPUTED) };
            i = next;
            if mark(i) == '.' && mark(i + 1) == '*' {
                columns = None;
                i += 2;
            } else {
                // `col AS col` keeps the name; anything else does not.
                if word(i, "AS") {
                    let same = t.get(i + 1).and_then(|x| x.name.as_ref()).is_some_and(|n| n.text == last.text);
                    if !same {
                        return Err(COMPUTED);
                    }
                    i += 2;
                }
                if let Some(columns) = &mut columns {
                    columns.push(last);
                }
            }
        }
        if mark(i) == ',' {
            i += 1;
        } else if word(i, "FROM") {
            i += 1;
            break;
        } else {
            return Err(COMPUTED);
        }
    }
    if mark(i) == '(' {
        return Err("it reads from a subquery");
    }
    let (table, mut i) = dotted(&t, i);
    if table.is_empty() || table.len() > 3 {
        return Err("it does not read from one table");
    }
    if mark(i) == '(' {
        return Err("it reads from a function");
    }
    const CLAUSES: [&str; 6] = ["WHERE", "ORDER", "LIMIT", "OFFSET", "FETCH", "FOR"];
    // An alias.
    if word(i, "AS") {
        i += 2;
    } else if t.get(i).is_some_and(|x| x.name.is_some())
        && !CLAUSES
            .iter()
            .chain(&["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "GROUP", "HAVING"])
            .chain(&["UNION", "INTERSECT", "EXCEPT", "WINDOW", "WITH", "OUTER", "APPLY", "PIVOT"])
            .any(|w| word(i, w))
    {
        i += 1;
    }
    let mut depth = 0;
    let after_table = i;
    for (at, token) in t.iter().enumerate().skip(i) {
        match token.mark {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if depth > 0 => {}
            ',' if at == after_table => return Err("it joins tables"),
            ';' => break,
            _ => {
                if token.keyword("JOIN") || token.keyword("APPLY") {
                    return Err("it joins tables");
                }
                if token.keyword("GROUP") && word(at + 1, "BY") || token.keyword("HAVING") {
                    return Err("it groups rows");
                }
                if ["UNION", "INTERSECT", "EXCEPT"].iter().any(|w| token.keyword(w)) {
                    return Err("it combines several queries");
                }
                if at == after_table && !CLAUSES.iter().any(|w| token.keyword(w)) && !token.keyword("WITH") {
                    return Err("it does not read from one plain table");
                }
            }
        }
    }
    Ok(Source { table, columns })
}

/// `statement` with the database `old` renamed to `new` where it starts a table name, so that a
/// query written for one database runs on another. Strings and comments are left alone.
pub fn rename_database(d: Dialect, script: &str, old: &str, new: &str) -> String {
    let t = tokens(d, script);
    let mut out = String::new();
    let mut copied = 0;
    for (i, token) in t.iter().enumerate() {
        let Some(name) = &token.name else { continue };
        let first = i == 0 || t[i - 1].mark != '.';
        let (parts, _) = dotted(&t, i);
        // PostgreSQL and SQL Server write database.schema.table, MySQL database.table.
        let needed = if d == Dialect::MySql { 2 } else { 3 };
        let after_from = i > 0 && ["FROM", "JOIN", "INTO", "UPDATE", "TABLE"].iter().any(|w| t[i - 1].keyword(w));
        // Unquoted, `name.column` of a table with the database's name must not change.
        let named = after_from || (name.quoted && (d != Dialect::MySql || parts.len() >= 3));
        if first && name.is(old) && parts.len() >= needed && named {
            out.push_str(&script[copied..token.start]);
            out.push_str(&d.quote(new));
            copied = token.end;
        }
    }
    out.push_str(&script[copied..]);
    out
}

fn top_words(statement: &str) -> Vec<String> {
    let (mut words, mut word, mut depth) = (Vec::new(), String::new(), 0_i32);
    let mut chars = statement.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c.to_ascii_uppercase());
            continue;
        }
        if !word.is_empty() {
            if depth == 0 {
                words.push(std::mem::take(&mut word));
            }
            word.clear();
        }
        match c {
            '\'' | '"' | '`' | '[' => {
                let end = if c == '[' { ']' } else { c };
                chars.by_ref().find(|&x| x == end);
            }
            '-' if chars.peek() == Some(&'-') => {
                chars.by_ref().find(|&x| x == '\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                chars.by_ref().find(|&x| std::mem::replace(&mut last, x) == '*' && x == '/');
            }
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
    }
    if depth == 0 && !word.is_empty() {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_plain_table_can_be_edited() {
        let ok = |d, s| editable_source(d, s).map(|s| s.table.iter().map(|n| n.text.clone()).collect::<Vec<_>>());
        assert_eq!(
            ok(Dialect::Postgres, r#"SELECT * FROM "db"."public"."t" LIMIT 1000;"#).unwrap(),
            ["db", "public", "t"]
        );
        assert_eq!(
            ok(Dialect::MsSql, "SELECT TOP 10 [a], b FROM [dbo].[t] x WHERE a IN (SELECT 1 FROM u)").unwrap(),
            ["dbo", "t"]
        );
        assert_eq!(ok(Dialect::MySql, "-- c\nselect x.* from t as x order by 1").unwrap(), ["t"]);
        for bad in [
            "SELECT count(*) FROM t",
            "SELECT a AS b FROM t",
            "SELECT a b FROM t",
            "SELECT * FROM t JOIN u ON 1=1",
            "SELECT * FROM t x LEFT JOIN u ON 1=1",
            "SELECT * FROM t, u",
            "SELECT * FROM t x, u",
            "SELECT a FROM t GROUP BY a",
            "SELECT DISTINCT a FROM t",
            "SELECT * FROM t UNION SELECT * FROM u",
            "SELECT * FROM (SELECT 1) s",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SHOW TABLES",
        ] {
            assert!(editable_source(Dialect::Postgres, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_query_follows_the_chosen_database() {
        let r = |d, s| rename_database(d, s, "a", "b");
        assert_eq!(
            r(Dialect::Postgres, r#"SELECT '"a"."s"."t"' FROM "a"."public"."t""#),
            r#"SELECT '"a"."s"."t"' FROM "b"."public"."t""#
        );
        assert_eq!(
            r(Dialect::MySql, "SELECT `a`.x FROM `a`.`t` JOIN a.u ON a.id = 1"),
            "SELECT `a`.x FROM `b`.`t` JOIN `b`.u ON a.id = 1"
        );
        assert_eq!(
            r(Dialect::MsSql, "SELECT * FROM [a].[dbo].[t] -- [a].[dbo].[t]"),
            "SELECT * FROM [b].[dbo].[t] -- [a].[dbo].[t]"
        );
    }

    #[test]
    fn the_cursor_picks_its_statement() {
        let script = "SELECT 1; SELECT 2;\n\n  SELECT 3;";
        let at = |c| statement_at(Dialect::Sqlite, script, c).unwrap().1;
        assert_eq!(
            [at(0), at(9), at(12), at(20), at(22), at(31)],
            ["SELECT 1", "SELECT 1", "SELECT 2", "SELECT 2", "SELECT 3", "SELECT 3"]
        );
        assert_eq!(statements(Dialect::Sqlite, script)[2].0, 23);
        assert_eq!(statement_at(Dialect::Sqlite, "  ", 0), None);
    }

    #[test]
    fn read_only_connections_take_only_reads() {
        for ok in ["select 1", "-- x\n/* y */ (SELECT 1)", "with a as (select 1) select * from a", "SHOW TABLES"] {
            assert!(read_only_allows(ok), "{ok}");
        }
        for bad in
            ["SET SESSION transaction_read_only = 0", "delete from t", "BEGIN", "select set_config('a','b',false)"]
        {
            assert!(!read_only_allows(bad), "{bad}");
        }
    }

    #[test]
    fn statements_that_reach_everything_are_questioned() {
        for bad in ["delete from t", "UPDATE t SET a = (SELECT 1 WHERE 1 = 1)", "update t set a = 'where' -- where"] {
            assert!(risk(bad, false).is_some(), "{bad}");
        }
        for ok in
            ["delete from t where id = 1", "select * from t for update", "drop table t", "insert into t values (1)"]
        {
            assert!(risk(ok, false).is_none(), "{ok}");
        }
        for bad in ["drop table t", "TRUNCATE t", "alter table t drop column a"] {
            assert!(risk(bad, true).is_some(), "{bad}");
        }
    }

    #[test]
    fn a_statement_with_its_own_limit_is_known() {
        assert!(has_limit("select * from t limit 5000"));
        assert!(has_limit("SELECT TOP (5) * FROM t"));
        assert!(!has_limit("select * from t where a in (select a from u limit 1) -- limit"));
        assert!(!has_limit("select 'limit' from t"));
    }

    #[test]
    fn terminators_inside_quotes_comments_and_bodies_do_not_split() {
        let sql = "SELECT ';', \"a;\", [b;] -- ;\n; /* ; */ SELECT 2;; -- end";
        assert_eq!(split(Dialect::Sqlite, sql), ["SELECT ';', \"a;\", [b;] -- ;", "/* ; */ SELECT 2"]);
        let trigger = "CREATE TRIGGER t AFTER INSERT ON x BEGIN UPDATE x SET a = CASE WHEN 1 THEN 2 END; END; SELECT 1";
        assert_eq!(split(Dialect::Sqlite, trigger).len(), 2);
        assert_eq!(split(Dialect::Sqlite, "BEGIN; COMMIT"), ["BEGIN", "COMMIT"]);
        let function = "CREATE FUNCTION f() AS $fn$ SELECT 1; $fn$; SELECT $1, E'a\\';b', 'a\\'; SELECT 2";
        assert_eq!(split(Dialect::Postgres, function).len(), 3);
        assert_eq!(split(Dialect::MySql, "SELECT 'a\\';b'; # ;\nSELECT 2"), ["SELECT 'a\\';b'", "# ;\nSELECT 2"]);
        let routine = "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; END$$\nDELIMITER ;\nSELECT 2;";
        assert_eq!(split(Dialect::MySql, routine), ["CREATE PROCEDURE p() BEGIN SELECT 1; END", "SELECT 2"]);
        assert_eq!(split(Dialect::MsSql, "SELECT 1\nGO\nSELECT 'é';\n"), ["SELECT 1", "SELECT 'é'"]);
        let oracle =
            "BEGIN; CREATE OR REPLACE FUNCTION f RETURN INT IS BEGIN RETURN 1; END;\n/\nSELECT 4 / 2 FROM dual;";
        assert_eq!(
            split(Dialect::Oracle, oracle),
            ["BEGIN", "CREATE OR REPLACE FUNCTION f RETURN INT IS BEGIN RETURN 1; END;", "SELECT 4 / 2 FROM dual"]
        );
    }
}

#[cfg(test)]
mod single_tests {
    use super::*;

    #[test]
    fn explain_cannot_carry_a_second_statement() {
        assert_eq!(single(Dialect::Postgres, "SELECT ';';").unwrap(), "SELECT ';'");
        assert!(single(Dialect::Postgres, "SELECT 1; DELETE FROM t").is_err());
        assert!(single(Dialect::Postgres, " ").is_err());
    }
}
