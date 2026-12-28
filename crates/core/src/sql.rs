//! Splitting a script into statements.

use crate::Dialect;

/// The statements of `script` without their terminators. Understands quotes, comments,
/// PostgreSQL dollar quotes, `DELIMITER` (MySQL), `GO` (SQL Server), PL/SQL blocks ended by `/` (Oracle)
/// and SQLite trigger bodies.
pub fn split(d: Dialect, script: &str) -> Vec<String> {
    use Dialect::*;
    let mut out = Vec::new();
    let mut delimiter = ";".to_owned();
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
            delimiter = script[i + 10..end].trim().to_owned();
            if delimiter.is_empty() {
                delimiter = ";".into();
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
    if code {
        out.push(script[start..].trim().to_owned());
    }
    out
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
