//! The one-statement changes the object tree offers: create, rename, drop and empty.

use crate::{DbError, Dialect, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    Table,
    View,
    Function,
    Procedure,
    Sequence,
    Schema,
    Database,
}

impl Object {
    pub fn word(self) -> &'static str {
        match self {
            Object::Table => "TABLE",
            Object::View => "VIEW",
            Object::Function => "FUNCTION",
            Object::Procedure => "PROCEDURE",
            Object::Sequence => "SEQUENCE",
            Object::Schema => "SCHEMA",
            Object::Database => "DATABASE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Create,
    Rename,
    Drop,
    Truncate,
}

/// The statement for `action` on `name`; `new` is the name a rename gives. `name` is the new
/// object's for `Create`.
pub fn statement(
    d: Dialect,
    action: Action,
    object: Object,
    schema: Option<&str>,
    name: &str,
    new: &str,
) -> Result<String> {
    let unsupported = || {
        let verb = format!("{action:?} {}", object.word()).to_ascii_lowercase();
        DbError::Unsupported(format!("{verb} on this engine"))
    };
    let full = d.qualify(schema, name);
    let word = object.word();
    Ok(match (action, object) {
        (Action::Create, Object::Schema) if matches!(d, Dialect::Sqlite | Dialect::Oracle | Dialect::ClickHouse) => {
            return Err(unsupported());
        }
        (Action::Create, Object::Database) if matches!(d, Dialect::Sqlite | Dialect::DuckDb | Dialect::Oracle) => {
            return Err(unsupported());
        }
        (Action::Create, Object::Schema | Object::Database) => format!("CREATE {word} {}", d.quote(name)),
        (Action::Create, _) => return Err(unsupported()),
        (Action::Drop, Object::Schema | Object::Database) => format!("DROP {word} {}", d.quote(name)),
        (Action::Drop, _) => format!("DROP {word} {full}"),
        (Action::Truncate, Object::Table) if d == Dialect::Sqlite => format!("DELETE FROM {full}"),
        (Action::Truncate, Object::Table) => format!("TRUNCATE TABLE {full}"),
        (Action::Truncate, _) => return Err(unsupported()),
        (Action::Rename, Object::Table | Object::View) => match d {
            Dialect::MySql => format!("RENAME TABLE {full} TO {}", d.qualify(schema, new)),
            Dialect::MsSql => format!("EXEC sp_rename {}, {}", d.literal(&full), d.literal(new)),
            Dialect::Sqlite if object == Object::View => return Err(unsupported()),
            Dialect::ClickHouse => format!("RENAME TABLE {full} TO {}", d.qualify(schema, new)),
            Dialect::Oracle if object == Object::View => format!("RENAME {} TO {}", d.quote(name), d.quote(new)),
            _ => format!("ALTER {word} {full} RENAME TO {}", d.quote(new)),
        },
        (Action::Rename, Object::Sequence) if matches!(d, Dialect::Postgres | Dialect::DuckDb) => {
            format!("ALTER SEQUENCE {full} RENAME TO {}", d.quote(new))
        }
        (Action::Rename, _) => return Err(unsupported()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_are_quoted_per_dialect() {
        let s = |d, action, object| statement(d, action, object, Some("s"), "a b", "c");
        assert_eq!(s(Dialect::Postgres, Action::Drop, Object::Table).unwrap(), r#"DROP TABLE "s"."a b""#);
        assert_eq!(s(Dialect::MySql, Action::Rename, Object::View).unwrap(), "RENAME TABLE `s`.`a b` TO `s`.`c`");
        assert_eq!(s(Dialect::MsSql, Action::Rename, Object::Table).unwrap(), "EXEC sp_rename N'[s].[a b]', N'c'");
        assert_eq!(s(Dialect::Sqlite, Action::Truncate, Object::Table).unwrap(), r#"DELETE FROM "s"."a b""#);
        assert_eq!(s(Dialect::Postgres, Action::Create, Object::Database).unwrap(), r#"CREATE DATABASE "a b""#);
        assert!(s(Dialect::Sqlite, Action::Create, Object::Schema).is_err());
    }
}
