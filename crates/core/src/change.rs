use crate::{Column, ForeignKey, Index, Table};

/// A schema edit produced by a designer. Rendered to SQL for preview before anything runs.
#[derive(Clone, Debug, PartialEq)]
pub enum SchemaChange {
    CreateSchema(String),
    DropSchema(String),
    CreateTable(Box<Table>),
    DropTable {
        schema: Option<String>,
        name: String,
    },
    /// `table` is the definition before the change. All edits to one table belong in one change,
    /// so that engines which rebuild the table (SQLite) do it once.
    AlterTable {
        table: Box<Table>,
        actions: Vec<TableAction>,
    },
    CreateView {
        schema: Option<String>,
        name: String,
        query: String,
    },
    DropView {
        schema: Option<String>,
        name: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableAction {
    AddColumn(Column),
    DropColumn(String),
    /// New definition of the column with the same name; rename with `RenameColumn`.
    AlterColumn(Column),
    RenameColumn {
        from: String,
        to: String,
    },
    /// An empty list drops the primary key.
    SetPrimaryKey(Vec<String>),
    AddIndex(Index),
    DropIndex(String),
    AddForeignKey(ForeignKey),
    DropForeignKey(String),
    AddCheck(String),
    /// The expression of the check to drop.
    DropCheck(String),
    /// Applied after every other action.
    RenameTable(String),
}
