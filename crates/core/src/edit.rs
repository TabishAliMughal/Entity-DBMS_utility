//! SQL for the data editor, the table designer, schema comparison and data search.

use crate::transfer::literal;
use crate::{Column, Dialect, ForeignKey, Index, SchemaChange, Table, TableAction, Value};

/// A cell to write; `None` asks for the column default.
pub type Cell = Option<Value>;

fn assigned(d: Dialect, cell: &Cell) -> String {
    cell.as_ref().map_or_else(|| "DEFAULT".into(), |v| literal(d, v))
}

/// `WHERE` text matching the row by the given (column, original value) pairs.
pub fn condition(d: Dialect, key: &[(&str, &Value)]) -> String {
    let parts: Vec<String> = key
        .iter()
        .map(|(name, value)| match value {
            Value::Null => format!("{} IS NULL", d.quote(name)),
            value => format!("{} = {}", d.quote(name), literal(d, value)),
        })
        .collect();
    parts.join(" AND ")
}

pub fn update(d: Dialect, table: &str, set: &[(&str, &Cell)], key: &[(&str, &Value)]) -> String {
    let set: Vec<String> = set.iter().map(|(c, v)| format!("{} = {}", d.quote(c), assigned(d, v))).collect();
    format!("UPDATE {table} SET {} WHERE {}", set.join(", "), condition(d, key))
}

/// Columns left at their default are not named.
pub fn insert(d: Dialect, table: &str, cells: &[(&str, &Cell)]) -> String {
    let given: Vec<(&str, &Value)> = cells.iter().filter_map(|(c, v)| Some((*c, v.as_ref()?))).collect();
    if given.is_empty() {
        return match d {
            Dialect::MySql => format!("INSERT INTO {table} () VALUES ()"),
            _ => format!("INSERT INTO {table} DEFAULT VALUES"),
        };
    }
    let columns: Vec<String> = given.iter().map(|(c, _)| d.quote(c)).collect();
    let values: Vec<String> = given.iter().map(|(_, v)| literal(d, v)).collect();
    format!("INSERT INTO {table} ({}) VALUES ({})", columns.join(", "), values.join(", "))
}

pub fn delete(d: Dialect, table: &str, key: &[(&str, &Value)]) -> String {
    format!("DELETE FROM {table} WHERE {}", condition(d, key))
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
    fn statements_quote_and_escape() {
        let id = Value::Int(1);
        let name = Some(Value::Text("O'Hara".into()));
        assert_eq!(
            update(Dialect::MySql, "`t`", &[("name", &name), ("n", &None)], &[("id", &id), ("x", &Value::Null)]),
            "UPDATE `t` SET `name` = 'O''Hara', `n` = DEFAULT WHERE `id` = 1 AND `x` IS NULL"
        );
        assert_eq!(insert(Dialect::Sqlite, "t", &[("a", &None)]), "INSERT INTO t DEFAULT VALUES");
        assert_eq!(delete(Dialect::MsSql, "t", &[("id", &id)]), "DELETE FROM t WHERE [id] = 1");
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
