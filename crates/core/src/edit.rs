//! SQL for the data editor, the table designer, schema comparison and data search.

use crate::transfer::{literal, plain};
use crate::{Column, DbError, Dialect, ForeignKey, Index, SchemaChange, Session, Table, TableAction, Value};

/// A cell to write; `None` asks for the column default.
pub type Cell = Option<Value>;

/// A data change with the values bound to its placeholders, in order.
#[derive(Debug, PartialEq)]
pub struct Statement {
    pub sql: String,
    pub params: Vec<Value>,
}

impl Statement {
    /// The statement with its values written out, for the user to read or run by hand.
    pub fn script(&self, d: Dialect) -> String {
        let mut out = String::new();
        let mut params = self.params.iter().enumerate().peekable();
        let mut rest = self.sql.as_str();
        // The only quotes in these statements are around names, and a name may look like a placeholder.
        let mut close = None;
        while let Some(c) = rest.chars().next() {
            if close.is_none()
                && let Some(&(i, value)) = params.peek()
                && let Some(after) = rest.strip_prefix(&d.placeholder(i + 1, value))
            {
                out.push_str(&literal(d, value));
                params.next();
                rest = after;
                continue;
            }
            match close {
                Some(end) if c == end => close = None,
                None if matches!(c, '"' | '`') => close = Some(c),
                None if c == '[' => close = Some(']'),
                _ => {}
            }
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
        out
    }
}

struct Binder<'a> {
    d: Dialect,
    columns: &'a [Column],
    params: Vec<Value>,
}

impl Binder<'_> {
    /// The expression for one value. NULL is written out: it carries no data, and engines differ
    /// in what type a bound NULL may have.
    fn value(&mut self, column: &str, value: &Value) -> String {
        if *value == Value::Null {
            return "NULL".into();
        }
        let data_type = self.columns.iter().find(|c| c.name == column).map_or("", |c| c.data_type.as_str());
        let mut value = value.clone();
        let mut cast = None;
        match self.d {
            // PostgreSQL does not convert a bound text by itself, so everything but bytes is sent
            // as text and cast to the column's type.
            Dialect::Postgres | Dialect::Redshift if !data_type.is_empty() && !matches!(value, Value::Bytes(_)) => {
                value = Value::Text(plain(&value).unwrap_or_default());
                cast = Some(pg_cast(data_type));
            }
            // A decimal compared with a string is compared as a double.
            Dialect::MySql if matches!(value, Value::Decimal(_)) => {
                let size = data_type.find('(').zip(data_type.find(')')).map(|(a, b)| &data_type[a..=b]);
                cast = Some(format!("DECIMAL{}", size.unwrap_or("(65,30)")));
            }
            // A bound double does not equal the `real` it was read from.
            Dialect::MsSql if matches!(value, Value::Float(_)) && data_type == "real" => cast = Some("real".into()),
            _ => {}
        }
        let placeholder = self.d.placeholder(self.params.len() + 1, &value);
        self.params.push(value);
        match cast {
            Some(to) => format!("CAST({placeholder} AS {to})"),
            None => placeholder,
        }
    }

    fn cell(&mut self, column: &str, cell: &Cell) -> String {
        cell.as_ref().map_or_else(|| "DEFAULT".into(), |v| self.value(column, v))
    }

    /// `WHERE` text matching the row by the given (column, original value) pairs.
    fn condition(&mut self, key: &[(&str, &Value)]) -> String {
        let parts: Vec<String> = key
            .iter()
            .map(|(name, value)| match value {
                Value::Null => format!("{} IS NULL", self.d.quote(name)),
                value => format!("{} = {}", self.d.quote(name), self.value(name, value)),
            })
            .collect();
        parts.join(" AND ")
    }

    fn finish(self, sql: String) -> Statement {
        Statement { sql, params: self.params }
    }
}

/// A column type without its size, so that the cast cannot cut a value that is too long: the
/// assignment to the column then reports it.
fn pg_cast(data_type: &str) -> String {
    let mut name = String::new();
    let mut depth = 0;
    let mut quoted = false;
    for c in data_type.chars() {
        quoted ^= c == '"';
        match c {
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            c if depth == 0 => name.push(c),
            _ => {}
        }
    }
    // A bare `character` or `bit` means a length of 1.
    match name.strip_suffix("[]").unwrap_or(&name) {
        "character" => name.replacen("character", "bpchar", 1),
        "bit" => name.replacen("bit", "bit varying", 1),
        _ => name,
    }
}

pub fn update(d: Dialect, table: &str, columns: &[Column], set: &[(&str, &Cell)], key: &[(&str, &Value)]) -> Statement {
    let mut bind = Binder { d, columns, params: Vec::new() };
    let set: Vec<String> = set.iter().map(|(c, v)| format!("{} = {}", d.quote(c), bind.cell(c, v))).collect();
    let condition = bind.condition(key);
    bind.finish(format!("UPDATE {table} SET {} WHERE {condition}", set.join(", ")))
}

/// Columns left at their default are not named.
pub fn insert(d: Dialect, table: &str, columns: &[Column], cells: &[(&str, &Cell)]) -> Statement {
    let mut bind = Binder { d, columns, params: Vec::new() };
    let given: Vec<(&str, &Value)> = cells.iter().filter_map(|(c, v)| Some((*c, v.as_ref()?))).collect();
    if given.is_empty() {
        return bind.finish(match d {
            Dialect::MySql => format!("INSERT INTO {table} () VALUES ()"),
            _ => format!("INSERT INTO {table} DEFAULT VALUES"),
        });
    }
    let names: Vec<String> = given.iter().map(|(c, _)| d.quote(c)).collect();
    let values: Vec<String> = given.iter().map(|(c, v)| bind.value(c, v)).collect();
    bind.finish(format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), values.join(", ")))
}

/// One `INSERT` of many rows; `head` is everything before the row list.
pub fn insert_rows(d: Dialect, head: &str, columns: &[Column], rows: &[Vec<Value>]) -> Statement {
    let mut bind = Binder { d, columns, params: Vec::new() };
    let rows: Vec<String> = rows
        .iter()
        .map(|row| {
            let values: Vec<String> = columns.iter().zip(row).map(|(c, v)| bind.value(&c.name, v)).collect();
            format!("({})", values.join(", "))
        })
        .collect();
    bind.finish(format!("{head} VALUES {}", rows.join(", ")))
}

pub fn delete(d: Dialect, table: &str, columns: &[Column], key: &[(&str, &Value)]) -> Statement {
    let mut bind = Binder { d, columns, params: Vec::new() };
    let condition = bind.condition(key);
    bind.finish(format!("DELETE FROM {table} WHERE {condition}"))
}

/// The statement that reads one row again by its key.
pub fn row(d: Dialect, table: &str, columns: &[Column], key: &[(&str, &Value)]) -> Statement {
    let mut bind = Binder { d, columns, params: Vec::new() };
    let condition = bind.condition(key);
    bind.finish(format!("SELECT * FROM {table} WHERE {condition}"))
}

/// How a transaction is opened; `None` where the first statement opens it by itself.
pub fn begin(d: Dialect) -> Option<&'static str> {
    match d {
        // Oracle opens one by itself; ClickHouse has none, and ODBC no common statement for it.
        Dialect::Oracle | Dialect::ClickHouse | Dialect::Ansi => None,
        Dialect::MsSql => Some("BEGIN TRANSACTION"),
        _ => Some("BEGIN"),
    }
}

/// Runs data changes on `session` as one unit: in a transaction of its own, or under a savepoint
/// when `open` says the user's transaction is running, which is then left open either way.
/// The error names the statement that failed, counted from 0.
pub async fn save(
    session: &mut dyn Session,
    d: Dialect,
    statements: &[Statement],
    open: bool,
) -> std::result::Result<(), (usize, DbError)> {
    let at = |i| move |e| (i, e);
    let (start, keep, undo) = match (open, d) {
        (false, _) => (begin(d), Some("COMMIT"), Some("ROLLBACK")),
        // DuckDB has no savepoints: a failed statement aborts the whole transaction there.
        (true, Dialect::DuckDb | Dialect::Ansi) => (None, None, None),
        (true, Dialect::MsSql) => (Some("SAVE TRANSACTION sqv_save"), None, Some("ROLLBACK TRANSACTION sqv_save")),
        (true, Dialect::Oracle) => (Some("SAVEPOINT sqv_save"), None, Some("ROLLBACK TO SAVEPOINT sqv_save")),
        (true, _) => {
            (Some("SAVEPOINT sqv_save"), Some("RELEASE SAVEPOINT sqv_save"), Some("ROLLBACK TO SAVEPOINT sqv_save"))
        }
    };
    if let Some(start) = start {
        session.execute(start).await.map_err(at(0))?;
    }
    let mut outcome = Ok(());
    for (i, statement) in statements.iter().enumerate() {
        outcome = match session.execute_bound(&statement.sql, &statement.params).await {
            Ok(done) if done.rows_affected == 0 && !statement.sql.starts_with("INSERT") => Err((i, missed())),
            Ok(_) => Ok(()),
            Err(e) => Err((i, e)),
        };
        if outcome.is_err() {
            break;
        }
    }
    match (&outcome, keep, undo) {
        (Ok(()), Some(keep), _) => outcome = session.execute(keep).await.map(drop).map_err(at(0)),
        (Err(_), _, Some(undo)) => {
            // The statement's error says more than a failing rollback would.
            let _ = session.execute(undo).await;
        }
        _ => {}
    }
    outcome
}

/// An update or delete that found nothing.
pub fn missed() -> DbError {
    DbError::Other("no row matched; it was changed or removed meanwhile".into())
}

/// One page of a table. `filter` is a condition the user wrote; `order` is already quoted.
/// `Ansi` (ODBC) has no common paging syntax, so the caller cuts the rows itself.
pub fn page(d: Dialect, table: &str, filter: &str, order: &str, offset: usize, limit: usize) -> String {
    let mut sql = format!("SELECT * FROM {table}");
    let filter = filter.trim();
    if !filter.is_empty() {
        sql.push_str(&format!(" WHERE {filter}"));
    }
    if !order.is_empty() {
        sql.push_str(&format!(" ORDER BY {order}"));
    }
    match d {
        Dialect::MsSql => {
            if order.is_empty() {
                sql.push_str(" ORDER BY (SELECT NULL)");
            }
            sql.push_str(&format!(" OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"));
        }
        Dialect::Oracle => sql.push_str(&format!(" OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY")),
        Dialect::Ansi => {}
        _ => sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}")),
    }
    sql
}

/// The statement that finds `needle` in any column of the table, ignoring case.
pub fn search(d: Dialect, table: &Table, needle: &str, limit: usize) -> Option<String> {
    let pattern = d.literal(&format!("%{}%", needle.to_lowercase()));
    let cast = match d {
        Dialect::MySql => "CHAR",
        Dialect::MsSql => "NVARCHAR(MAX)",
        Dialect::Oracle => "VARCHAR2(4000)",
        Dialect::ClickHouse => "String",
        _ => "TEXT",
    };
    let parts: Vec<String> =
        table.columns.iter().map(|c| format!("LOWER(CAST({} AS {cast})) LIKE {pattern}", d.quote(&c.name))).collect();
    if parts.is_empty() {
        return None;
    }
    let name = d.qualify(table.schema.as_deref(), &table.name);
    let condition = parts.join(" OR ");
    Some(match d {
        Dialect::MsSql => format!("SELECT TOP {limit} * FROM {name} WHERE {condition}"),
        Dialect::Oracle => format!("SELECT * FROM {name} WHERE {condition} FETCH FIRST {limit} ROWS ONLY"),
        _ => format!("SELECT * FROM {name} WHERE {condition} LIMIT {limit}"),
    })
}

/// What turns `old` into `new`. `renamed` lists (old, new) column names.
pub fn table_diff(old: &Table, new: &Table, renamed: &[(String, String)]) -> Vec<TableAction> {
    let now = |name: &str| renamed.iter().find(|r| r.0 == name).map_or_else(|| name.to_owned(), |r| r.1.clone());
    let mut actions = Vec::new();

    // Keys and indexes follow a column rename by themselves.
    let index = |i: &Index| {
        let mut i = i.clone();
        i.columns.iter_mut().for_each(|c| c.name = now(&c.name));
        i
    };
    let foreign = |f: &ForeignKey| {
        let mut f = f.clone();
        f.columns.iter_mut().for_each(|c| *c = now(c));
        f
    };
    let old_indexes: Vec<Index> = old.indexes.iter().map(index).collect();
    let old_keys: Vec<ForeignKey> = old.foreign_keys.iter().map(foreign).collect();

    for key in old_keys.iter().filter(|k| !new.foreign_keys.contains(k)) {
        actions.push(TableAction::DropForeignKey(key.name.clone()));
    }
    for check in old.checks.iter().filter(|c| !new.checks.contains(c)) {
        actions.push(TableAction::DropCheck(check.clone()));
    }
    for i in old_indexes.iter().filter(|i| !new.indexes.contains(i)) {
        actions.push(TableAction::DropIndex(i.name.clone()));
    }
    for column in &old.columns {
        if !new.columns.iter().any(|c| c.name == now(&column.name)) {
            actions.push(TableAction::DropColumn(column.name.clone()));
        }
    }
    for (from, to) in renamed {
        if from != to && new.columns.iter().any(|c| c.name == *to) {
            actions.push(TableAction::RenameColumn { from: from.clone(), to: to.clone() });
        }
    }
    for column in &new.columns {
        match old.columns.iter().find(|c| now(&c.name) == column.name) {
            None => actions.push(TableAction::AddColumn(column.clone())),
            Some(before) => {
                let before = Column { name: column.name.clone(), ..before.clone() };
                if before != *column {
                    actions.push(TableAction::AlterColumn(column.clone()));
                }
            }
        }
    }
    let key: Vec<String> = old.primary_key.iter().map(|c| now(c)).collect();
    if key != new.primary_key {
        actions.push(TableAction::SetPrimaryKey(new.primary_key.clone()));
    }
    for i in new.indexes.iter().filter(|i| !old_indexes.contains(i)) {
        actions.push(TableAction::AddIndex(i.clone()));
    }
    for key in new.foreign_keys.iter().filter(|k| !old_keys.contains(k)) {
        actions.push(TableAction::AddForeignKey(key.clone()));
    }
    for check in new.checks.iter().filter(|c| !old.checks.contains(c)) {
        actions.push(TableAction::AddCheck(check.clone()));
    }
    if old.name != new.name {
        actions.push(TableAction::RenameTable(new.name.clone()));
    }
    actions
}

/// Changes that make the tables of `from` look like those of `to`, in an order that keeps
/// referenced tables ahead of the tables that reference them. `schema` qualifies new tables.
pub fn schema_diff(from: &[Table], to: &[Table], schema: Option<&str>) -> Vec<SchemaChange> {
    let mut changes = Vec::new();
    let mut new: Vec<&Table> = to.iter().filter(|t| !from.iter().any(|f| f.name == t.name)).collect();
    let mut ordered = Vec::new();
    while !new.is_empty() {
        let ready = new.iter().position(|t| {
            t.foreign_keys.iter().all(|k| k.ref_table == t.name || !new.iter().any(|o| o.name == k.ref_table))
        });
        // A cycle has no valid order; take any and let the server say so.
        ordered.push(new.remove(ready.unwrap_or(0)));
    }
    for table in ordered {
        let mut table = table.clone();
        table.schema = schema.map(str::to_owned);
        table.foreign_keys.iter_mut().for_each(|k| k.ref_schema = table.schema.clone());
        changes.push(SchemaChange::CreateTable(Box::new(table)));
    }
    for old in from {
        match to.iter().find(|t| t.name == old.name) {
            None => changes.push(SchemaChange::DropTable { schema: old.schema.clone(), name: old.name.clone() }),
            Some(target) => {
                let mut target = target.clone();
                target.foreign_keys.iter_mut().for_each(|k| {
                    k.ref_schema =
                        old.foreign_keys.iter().find(|o| o.name == k.name).and_then(|o| o.ref_schema.clone());
                });
                let actions = table_diff(old, &target, &[]);
                if !actions.is_empty() {
                    changes.push(SchemaChange::AlterTable { table: Box::new(old.clone()), actions });
                }
            }
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str) -> Column {
        Column { name: name.into(), data_type: data_type.into(), nullable: true, ..Default::default() }
    }

    #[test]
    fn values_are_bound_not_written() {
        let id = Value::Int(1);
        let name = Some(Value::Text("O'Hara'; DROP TABLE t --".into()));
        let s =
            update(Dialect::MySql, "`t`", &[], &[("name", &name), ("n", &None)], &[("id", &id), ("x", &Value::Null)]);
        assert_eq!(s.sql, "UPDATE `t` SET `name` = ?, `n` = DEFAULT WHERE `id` = ? AND `x` IS NULL");
        assert_eq!(s.params, [name.clone().unwrap(), id.clone()]);
        let odd = delete(Dialect::Sqlite, "\"a?\"", &[], &[("?", &id)]);
        assert_eq!(odd.script(Dialect::Sqlite), "DELETE FROM \"a?\" WHERE \"?\" = 1");
        assert_eq!(insert(Dialect::Sqlite, "t", &[], &[("a", &None)]).sql, "INSERT INTO t DEFAULT VALUES");
        assert_eq!(delete(Dialect::MsSql, "t", &[], &[("id", &id)]).sql, "DELETE FROM t WHERE [id] = @P1");

        let columns =
            [column("id", "integer"), column("code", "character(3)"), column("at", "timestamp(3) without time zone")];
        let at = Some(Value::Text("2024-01-02".into()));
        let s = update(Dialect::Postgres, "t", &columns, &[("code", &name), ("at", &at)], &[("id", &id)]);
        assert_eq!(
            s.sql,
            "UPDATE t SET \"code\" = CAST($1 AS bpchar), \"at\" = CAST($2 AS timestamp without time zone) \
             WHERE \"id\" = CAST($3 AS integer)"
        );
        assert_eq!(s.params[2], Value::Text("1".into()));
        assert_eq!(pg_cast("character varying(40)[]"), "character varying[]");
        assert_eq!(pg_cast("bit(4)"), "bit varying");

        let price = Value::Decimal("12345678901234567.01".into());
        let s = delete(Dialect::MySql, "t", &[column("p", "decimal(20,2)")], &[("p", &price)]);
        assert_eq!(s.sql, "DELETE FROM t WHERE `p` = CAST(? AS DECIMAL(20,2))");
        assert_eq!(Dialect::ClickHouse.placeholder(2, &id), "{p2:Int64}");
    }

    #[test]
    fn pages_per_dialect() {
        assert!(
            page(Dialect::MsSql, "t", "", "", 200, 100)
                .ends_with("(SELECT NULL) OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY")
        );
        assert_eq!(
            page(Dialect::Postgres, "t", "a>1", "a", 0, 5),
            "SELECT * FROM t WHERE a>1 ORDER BY a LIMIT 5 OFFSET 0"
        );
    }

    #[test]
    fn diff_of_a_table() {
        let old = Table {
            name: "t".into(),
            columns: vec![column("id", "int"), column("a", "text"), column("b", "text")],
            primary_key: vec!["id".into()],
            ..Default::default()
        };
        assert!(table_diff(&old, &old.clone(), &[]).is_empty());
        let mut new = old.clone();
        new.columns = vec![column("id", "int"), column("renamed", "text"), column("c", "int")];
        let actions = table_diff(&old, &new, &[("a".into(), "renamed".into())]);
        assert_eq!(
            actions,
            [
                TableAction::DropColumn("b".into()),
                TableAction::RenameColumn { from: "a".into(), to: "renamed".into() },
                TableAction::AddColumn(column("c", "int")),
            ]
        );
    }

    #[test]
    fn new_tables_come_after_what_they_reference() {
        let parent = Table { name: "p".into(), ..Default::default() };
        let child = Table {
            name: "c".into(),
            foreign_keys: vec![ForeignKey { ref_table: "p".into(), ..Default::default() }],
            ..Default::default()
        };
        let changes = schema_diff(&[], &[child, parent], None);
        assert!(matches!(&changes[0], SchemaChange::CreateTable(t) if t.name == "p"));
    }
}
