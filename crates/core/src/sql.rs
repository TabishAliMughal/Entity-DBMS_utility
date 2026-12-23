//! Splitting a script into statements.

use crate::Dialect;

/// The statements of `script` without their terminators. Understands quotes, comments,
/// PostgreSQL dollar quotes, `DELIMITER` (MySQL), `GO` (SQL Server) and SQLite trigger bodies.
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
        if rest.starts_with(delimiter.as_str()) && depth == 0 {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
