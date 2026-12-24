/// Engine-neutral schema snapshot of one database.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalog {
    pub schemas: Vec<Schema>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Schema {
    pub name: String,
    pub tables: Vec<Table>,
    pub views: Vec<View>,
    pub routines: Vec<Routine>,
    pub sequences: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<Column>,
    pub primary_key: Vec<String>,
    /// Constraint name, needed by some engines to drop the key.
    pub primary_key_name: Option<String>,
    /// Secondary indexes, including unique constraints.
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    /// CHECK expressions.
    pub checks: Vec<String>,
    /// Constraint names in the order of `checks`, where the catalog gives them.
    pub check_names: Vec<String>,
    /// `CREATE TRIGGER` scripts, needed to rebuild a SQLite table.
    pub triggers: Vec<String>,
    pub comment: Option<String>,
    /// MySQL storage engine or ClickHouse table engine.
    pub engine: Option<String>,
    /// Clauses after the column list: SQLite's `WITHOUT ROWID`, partitioning, tablespace.
    pub options: Option<String>,
    /// Parts of the definition this model cannot express; engines that rebuild a table refuse if any.
    pub rebuild_blockers: Vec<String>,
    pub row_estimate: Option<u64>,
    pub size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    /// Type as the engine spells it, for example `varchar(80)`.
    pub data_type: String,
    pub nullable: bool,
    /// SQL expression, already quoted if it is a string.
    pub default: Option<String>,
    pub auto_increment: bool,
    /// SQL expression of a generated column.
    pub generated: Option<String>,
    pub collation: Option<String>,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    pub name: String,
    pub columns: Vec<IndexColumn>,
    pub unique: bool,
    /// Index method or type, for example `btree` or `CLUSTERED`.
    pub kind: Option<String>,
    /// Partial index condition.
    pub predicate: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexColumn {
    pub name: String,
    pub descending: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: Option<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: FkAction,
    pub on_update: FkAction,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FkAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub name: String,
    pub columns: Vec<Column>,
    pub definition: String,
    pub materialized: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Routine {
    pub name: String,
    pub function: bool,
}

/// One result cell. Types without a variant arrive as `Text` or `Bytes`.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    /// Exact numeric kept as text so no precision is lost.
    Decimal(String),
    Text(String),
    Bytes(Vec<u8>),
    Json(String),
    /// Date, time, timestamp or interval as the server prints it.
    Temporal(String),
}
