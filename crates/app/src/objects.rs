//! The object browser: the sidebar tree of one connection, built from its catalog.

use std::collections::{HashMap, HashSet};

use sqv_core::{Catalog, ObjectKind, ObjectRef, Table};

/// What a tree row stands for.
#[derive(Clone, Debug)]
pub enum Node {
    Connection(String),
    /// A heading with no actions.
    Group,
    Schema {
        connection: String,
        name: String,
        loaded: bool,
    },
    Object {
        connection: String,
        object: ObjectRef,
    },
    Column {
        connection: String,
        table: ObjectRef,
        name: String,
    },
    /// An index, key or foreign key of a table.
    Part {
        connection: String,
        table: ObjectRef,
        name: String,
    },
}

/// A tree row before it becomes a widget item, so that the building is testable.
#[derive(Debug, Default)]
pub struct Item {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub expanded: bool,
    pub folder: bool,
    pub children: Vec<Item>,
}

/// Children of a connection row. `filter` keeps objects whose name contains it, ignoring case.
/// A table's columns and keys are built only when its id is in `open`, so that big schemas stay fast.
pub fn build(
    connection: &str,
    catalog: &Catalog,
    filter: &str,
    open: &HashSet<String>,
    unloaded: &[String],
    nodes: &mut HashMap<String, Node>,
) -> Vec<Item> {
    let filter = filter.to_lowercase();
    let matches = |name: &str| filter.is_empty() || name.to_lowercase().contains(&filter);
    let single = catalog.schemas.len() == 1 && unloaded.is_empty();
    let mut schemas = Vec::new();
    for schema in &catalog.schemas {
        let base = format!("{connection}/{}", schema.name);
        let mut groups = Vec::new();
        let object = |name: &str, kind| ObjectRef { schema: Some(schema.name.clone()), name: name.to_owned(), kind };

        let tables = schema.tables.iter().filter(|t| matches(&t.name)).map(|table| {
            let reference = object(&table.name, ObjectKind::Table);
            let id = format!("{base}/table/{}", table.name);
            let children = if open.contains(&id) {
                columns(connection, &id, &reference, table, nodes)
            } else {
                // Stands in until the table is opened, so that it can be.
                vec![Item { id: format!("{id}//"), label: "…".into(), ..Default::default() }]
            };
            nodes.insert(id.clone(), Node::Object { connection: connection.into(), object: reference });
            let detail = table.row_estimate.map(|n| format!("~{n}")).unwrap_or_default();
            Item { id, label: table.name.clone(), detail, folder: true, children, ..Default::default() }
        });
        let tables: Vec<Item> = tables.collect();
        let views = schema.views.iter().filter(|v| matches(&v.name)).map(|view| (view.name.as_str(), ObjectKind::View));
        let routines =
            schema.routines.iter().filter(|r| matches(&r.name)).map(|r| (r.name.as_str(), ObjectKind::Routine));
        let sequences = schema.sequences.iter().filter(|s| matches(s)).map(|s| (s.as_str(), ObjectKind::Sequence));
        let lists: [(&str, Vec<(&str, ObjectKind)>); 3] =
            [("Views", views.collect()), ("Routines", routines.collect()), ("Sequences", sequences.collect())];

        let mut group = |name: &str, open: bool, children: Vec<Item>, nodes: &mut HashMap<String, Node>| {
            if !children.is_empty() {
                let id = format!("{base}/{name}");
                nodes.insert(id.clone(), Node::Group);
                let detail = children.len().to_string();
                let expanded = open || !filter.is_empty();
                groups.push(Item { id, label: name.into(), detail, expanded, folder: true, children });
            }
        };
        group("Tables", true, tables, nodes);
        for (name, list) in lists {
            let children = list
                .into_iter()
                .enumerate()
                .map(|(i, (label, kind))| {
                    // Overloaded routines share a name.
                    let id = format!("{base}/{name}/{i}/{label}");
                    nodes.insert(
                        id.clone(),
                        Node::Object { connection: connection.into(), object: object(label, kind) },
                    );
                    Item { id, label: label.into(), ..Default::default() }
                })
                .collect();
            group(name, false, children, nodes);
        }

        if single {
            return groups;
        }
        if !groups.is_empty() || !unloaded.is_empty() {
            let node = Node::Schema { connection: connection.into(), name: schema.name.clone(), loaded: true };
            nodes.insert(base.clone(), node);
            let expanded = !filter.is_empty() || matches!(schema.name.as_str(), "main" | "public" | "dbo");
            schemas.push(Item {
                id: base,
                label: schema.name.clone(),
                expanded,
                folder: true,
                children: groups,
                ..Default::default()
            });
        }
    }
    for name in unloaded {
        let id = format!("{connection}/{name}");
        nodes.insert(id.clone(), Node::Schema { connection: connection.into(), name: name.clone(), loaded: false });
        // Stands in until the schema is opened and read.
        let children = vec![Item { id: format!("{id}//"), label: "Loading…".into(), ..Default::default() }];
        schemas.push(Item { id, label: name.clone(), folder: true, children, ..Default::default() });
    }
    schemas.sort_by(|a, b| a.label.cmp(&b.label));
    schemas
}

fn columns(
    connection: &str,
    table_id: &str,
    reference: &ObjectRef,
    table: &Table,
    nodes: &mut HashMap<String, Node>,
) -> Vec<Item> {
    let columns = table.columns.iter().map(|column| {
        let id = format!("{table_id}/{}", column.name);
        let node = Node::Column { connection: connection.into(), table: reference.clone(), name: column.name.clone() };
        nodes.insert(id.clone(), node);
        let mut detail = column.data_type.clone();
        if table.primary_key.contains(&column.name) {
            detail.push_str("  PK");
        } else if table.foreign_keys.iter().any(|f| f.columns.contains(&column.name)) {
            detail.push_str("  FK");
        }
        Item { id, label: column.name.clone(), detail, ..Default::default() }
    });
    let mut children: Vec<Item> = columns.collect();

    let mut keys = Vec::new();
    if !table.primary_key.is_empty() {
        let name = table.primary_key_name.clone().unwrap_or_else(|| "primary key".into());
        keys.push((name, table.primary_key.join(", ")));
    }
    keys.extend(table.foreign_keys.iter().map(|f| (f.name.clone(), format!("-> {}", f.ref_table))));
    let indexes = table.indexes.iter().map(|i| {
        let columns: Vec<&str> = i.columns.iter().map(|c| c.name.as_str()).collect();
        (i.name.clone(), columns.join(", "))
    });
    for (title, parts) in [("Keys", keys), ("Indexes", indexes.collect())] {
        if parts.is_empty() {
            continue;
        }
        let group = format!("{table_id}//{title}");
        nodes.insert(group.clone(), Node::Group);
        let parts: Vec<Item> = parts
            .into_iter()
            .enumerate()
            .map(|(i, (name, detail))| {
                let id = format!("{group}/{i}");
                let node = Node::Part { connection: connection.into(), table: reference.clone(), name: name.clone() };
                nodes.insert(id.clone(), node);
                Item { id, label: name, detail, ..Default::default() }
            })
            .collect();
        let detail = parts.len().to_string();
        children.push(Item { id: group, label: title.into(), detail, folder: true, children: parts, expanded: false });
    }
    children
}

/// Lines describing a table for the inspector: keys, indexes, references.
pub fn describe(table: &Table) -> Vec<(String, Vec<String>)> {
    let columns = table
        .columns
        .iter()
        .map(|c| format!("{}  {}{}", c.name, c.data_type, if c.nullable { "" } else { "  not null" }))
        .collect();
    let mut sections = vec![("Columns".to_owned(), columns)];
    if !table.primary_key.is_empty() {
        sections.push(("Primary key".into(), vec![table.primary_key.join(", ")]));
    }
    let indexes: Vec<String> = table
        .indexes
        .iter()
        .map(|i| {
            let columns: Vec<&str> = i.columns.iter().map(|c| c.name.as_str()).collect();
            format!("{}{}  ({})", i.name, if i.unique { "  unique" } else { "" }, columns.join(", "))
        })
        .collect();
    let keys: Vec<String> = table
        .foreign_keys
        .iter()
        .map(|f| format!("{} -> {} ({})", f.columns.join(", "), f.ref_table, f.ref_columns.join(", ")))
        .collect();
    for (title, lines) in [("Indexes", indexes), ("Foreign keys", keys)] {
        if !lines.is_empty() {
            sections.push((title.into(), lines));
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use sqv_core::{Column, Schema, View};

    use super::*;

    #[test]
    fn one_schema_is_flattened_and_the_filter_hides_the_rest() {
        let table = |name: &str| Table {
            name: name.into(),
            columns: vec![Column { name: "id".into(), data_type: "int".into(), ..Default::default() }],
            primary_key: vec!["id".into()],
            ..Default::default()
        };
        let schema = Schema {
            name: "main".into(),
            tables: vec![table("Employee"), table("project")],
            views: vec![View { name: "employee_view".into(), ..Default::default() }],
            ..Default::default()
        };
        let mut nodes = HashMap::new();
        let mut open = HashSet::new();
        let tree = build("c", &Catalog { schemas: vec![schema.clone()] }, "", &open, &[], &mut nodes);
        assert_eq!(tree[0].children[0].children[0].label, "…");
        open.insert("c/main/table/Employee".to_owned());
        let tree = build("c", &Catalog { schemas: vec![schema.clone()] }, "", &open, &[], &mut nodes);
        assert_eq!(tree.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), ["Tables", "Views"]);
        assert_eq!(tree[0].children[0].children[0].detail, "int  PK");
        assert!(matches!(&nodes[&tree[0].children[1].id], Node::Object { object, .. } if object.name == "project"));

        let lazy = build("c", &Catalog { schemas: vec![schema.clone()] }, "", &open, &["audit".into()], &mut nodes);
        assert_eq!(lazy.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), ["audit", "main"]);
        assert!(matches!(nodes["c/audit"], Node::Schema { loaded: false, .. }));

        let tree = build("c", &Catalog { schemas: vec![schema] }, "EMPLOY", &open, &[], &mut nodes);
        assert_eq!(tree[0].children.len(), 1);
        assert!(tree[1].expanded);
    }
}
