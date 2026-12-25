//! The diagram model: tables and relations from a [`Catalog`], an automatic layout, SVG and PNG
//! output and join paths. Views draw the same [`Scene`], so every output shows the same relations.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use crate::{Catalog, DbError, Dialect, FkAction, Result, Table};

pub const HEADER: f32 = 30.0;
pub const ROW: f32 = 20.0;
const GAP_X: f32 = 90.0;
const GAP_Y: f32 = 30.0;
const MARGIN: f32 = 40.0;
/// Largest picture `png` will render.
const MAX_PIXELS: f64 = 100_000_000.0;

#[derive(Clone, Debug, PartialEq)]
pub struct NodeColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary: bool,
    pub foreign: bool,
    pub unique: bool,
    pub indexed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// Schema to qualify the name with, where the engine has schemas.
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<NodeColumn>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Card {
    One,
    ZeroOrOne,
    ZeroOrMany,
}

/// A relation from the referencing (child) node to the referenced (parent) node.
#[derive(Clone, Debug, PartialEq)]
pub struct Edge {
    pub name: String,
    pub child: usize,
    pub parent: usize,
    pub child_columns: Vec<String>,
    pub parent_columns: Vec<String>,
    /// How many child rows one parent row can have.
    pub child_card: Card,
    /// How many parent rows one child row has.
    pub parent_card: Card,
    /// The key columns are part of the child's primary key.
    pub identifying: bool,
    pub on_delete: FkAction,
    pub on_update: FkAction,
    /// Guessed from a `<table>_id` column name, not declared in the database.
    pub inferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Notation {
    #[default]
    CrowsFoot,
    Idef1x,
}

impl Scene {
    /// Every table of the catalog and an edge for every foreign key whose target is in it.
    /// With `infer`, columns named `<table>_id` also link to that table's single-column key.
    pub fn from_catalog(catalog: &Catalog, infer: bool) -> Scene {
        let tables: Vec<(&str, &Table)> =
            catalog.schemas.iter().flat_map(|s| s.tables.iter().map(move |t| (s.name.as_str(), t))).collect();
        let exact: HashMap<(&str, &str), usize> =
            tables.iter().enumerate().map(|(i, (s, t))| ((*s, t.name.as_str()), i)).collect();
        let lower: HashMap<(String, String), usize> =
            tables.iter().enumerate().map(|(i, (s, t))| ((s.to_lowercase(), t.name.to_lowercase()), i)).collect();
        let find = |schema: &str, name: &str| {
            exact.get(&(schema, name)).or_else(|| lower.get(&(schema.to_lowercase(), name.to_lowercase()))).copied()
        };

        let mut edges = Vec::new();
        for (child, (schema, table)) in tables.iter().enumerate() {
            for fk in &table.foreign_keys {
                let target = fk.ref_schema.as_deref().unwrap_or(schema);
                let Some(parent) = find(target, &fk.ref_table) else { continue };
                edges.push(edge(
                    fk.name.clone(),
                    child,
                    parent,
                    table,
                    &fk.columns,
                    &fk.ref_columns,
                    fk.on_delete,
                    fk.on_update,
                    false,
                ));
            }
            if !infer {
                continue;
            }
            let declared: HashSet<&str> =
                table.foreign_keys.iter().flat_map(|f| f.columns.iter().map(String::as_str)).collect();
            for column in &table.columns {
                if declared.contains(column.name.as_str()) {
                    continue;
                }
                let lowered = column.name.to_lowercase();
                let Some(stem) = lowered.strip_suffix("_id") else { continue };
                let parent = find(schema, stem).or_else(|| find(schema, &format!("{stem}s")));
                let Some(parent) = parent.filter(|&p| p != child) else { continue };
                let key = &tables[parent].1.primary_key;
                if key.len() != 1 {
                    continue;
                }
                let columns = std::slice::from_ref(&column.name);
                edges.push(edge(
                    String::new(),
                    child,
                    parent,
                    table,
                    columns,
                    key,
                    FkAction::NoAction,
                    FkAction::NoAction,
                    true,
                ));
            }
        }

        let nodes = tables.iter().map(|(_, t)| node(t)).collect();
        let mut scene = Scene { nodes, edges };
        scene.layout();
        scene
    }

    /// Layered layout: referenced tables left of the tables that reference them. Tables without
    /// relations are set out as a grid below.
    pub fn layout(&mut self) {
        let n = self.nodes.len();
        let mut parents = vec![Vec::new(); n];
        let mut neighbours = vec![Vec::new(); n];
        for e in &self.edges {
            if e.child != e.parent {
                parents[e.child].push(e.parent);
                neighbours[e.child].push(e.parent);
                neighbours[e.parent].push(e.child);
            }
        }

        // Longest path to a root, ignoring the edges that close a cycle. Iterative: chains can be long.
        let mut layer = vec![0usize; n];
        let mut state = vec![0u8; n];
        for root in 0..n {
            let mut stack = vec![(root, 0)];
            while let Some(&(node, next)) = stack.last() {
                if state[node] == 2 {
                    stack.pop();
                    continue;
                }
                state[node] = 1;
                if let Some(&p) = parents[node].get(next) {
                    stack.last_mut().expect("just read").1 += 1;
                    if state[p] == 0 {
                        stack.push((p, 0));
                    }
                } else {
                    layer[node] =
                        parents[node].iter().filter(|&&p| state[p] == 2).map(|&p| layer[p] + 1).max().unwrap_or(0);
                    state[node] = 2;
                    stack.pop();
                }
            }
        }

        let mut layers: Vec<Vec<usize>> = Vec::new();
        let (linked, alone): (Vec<usize>, Vec<usize>) = (0..n).partition(|&i| !neighbours[i].is_empty());
        for &i in &linked {
            if layers.len() <= layer[i] {
                layers.resize(layer[i] + 1, Vec::new());
            }
            layers[layer[i]].push(i);
        }

        // Barycentre ordering: put each table near the middle of its neighbours.
        let mut position = vec![0.0f32; n];
        for l in &layers {
            for (at, &i) in l.iter().enumerate() {
                position[i] = at as f32;
            }
        }
        for sweep in 0..6 {
            let order: Vec<usize> =
                if sweep % 2 == 0 { (0..layers.len()).collect() } else { (0..layers.len()).rev().collect() };
            for l in order {
                let mut keyed: Vec<(f32, usize)> = layers[l]
                    .iter()
                    .map(|&i| {
                        let sum: f32 = neighbours[i].iter().map(|&j| position[j]).sum();
                        (sum / neighbours[i].len() as f32, i)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
                for (at, &(_, i)) in keyed.iter().enumerate() {
                    position[i] = at as f32;
                }
                layers[l] = keyed.into_iter().map(|(_, i)| i).collect();
            }
        }

        // A very tall layer wraps into several columns so that the picture stays roughly square.
        let area: f32 = self.nodes.iter().map(|n| (n.width + GAP_X) * (n.height + GAP_Y)).sum();
        let tallest = area.sqrt().max(900.0);
        let mut x = MARGIN;
        let mut bottom = MARGIN;
        for l in &layers {
            let (mut y, mut width) = (MARGIN, 0.0f32);
            for &i in l {
                let node = &mut self.nodes[i];
                if y > MARGIN && y + node.height > tallest {
                    x += width + GAP_X;
                    (y, width) = (MARGIN, 0.0);
                }
                (node.x, node.y) = (x, y);
                y += node.height + GAP_Y;
                width = width.max(node.width);
                bottom = bottom.max(y);
            }
            if !l.is_empty() {
                x += width + GAP_X;
            }
        }

        let wide = (x - GAP_X).max(area.sqrt() * 1.4).max(1200.0);
        let (mut x, mut y, mut height) = (MARGIN, if linked.is_empty() { MARGIN } else { bottom + GAP_Y }, 0.0f32);
        for i in alone {
            let node = &mut self.nodes[i];
            if x > MARGIN && x + node.width > wide {
                x = MARGIN;
                y += height + GAP_Y;
                height = 0.0;
            }
            (node.x, node.y) = (x, y);
            x += node.width + GAP_Y;
            height = height.max(node.height);
        }
    }

    /// Width and height that hold every table and line.
    pub fn size(&self) -> (f32, f32) {
        let (w, h) =
            self.nodes.iter().fold((0.0f32, 0.0f32), |(w, h), n| (w.max(n.x + n.width), h.max(n.y + n.height)));
        (w + MARGIN, h + MARGIN)
    }

    /// The line of an edge as a cubic curve: start on the child, two control points, end on the parent.
    pub fn route(&self, edge: &Edge) -> [(f32, f32); 4] {
        let child = &self.nodes[edge.child];
        let parent = &self.nodes[edge.parent];
        let cy = row_y(child, edge.child_columns.first());
        let py = row_y(parent, edge.parent_columns.first());
        if child.x >= parent.x + parent.width {
            let (a, b) = (child.x, parent.x + parent.width);
            let bend = ((a - b) / 2.0).max(30.0);
            [(a, cy), (a - bend, cy), (b + bend, py), (b, py)]
        } else if parent.x >= child.x + child.width {
            let (a, b) = (child.x + child.width, parent.x);
            let bend = ((b - a) / 2.0).max(30.0);
            [(a, cy), (a + bend, cy), (b - bend, py), (b, py)]
        } else {
            // Same column, or the table itself: loop out of the right side.
            let (a, b) = (child.x + child.width, parent.x + parent.width);
            let out = a.max(b) + 50.0;
            let py = if edge.child == edge.parent && (py - cy).abs() < 1.0 { cy + ROW } else { py };
            [(a, cy), (out, cy), (out, py), (b, py)]
        }
    }

    /// The tables of `keep` and the relations among them, laid out again.
    pub fn subset(&self, keep: &[usize]) -> Scene {
        let index: HashMap<usize, usize> = keep.iter().enumerate().map(|(new, &old)| (old, new)).collect();
        let nodes = keep.iter().map(|&i| self.nodes[i].clone()).collect();
        let edges = self
            .edges
            .iter()
            .filter_map(|e| {
                let (&child, &parent) = (index.get(&e.child)?, index.get(&e.parent)?);
                Some(Edge { child, parent, ..e.clone() })
            })
            .collect();
        let mut scene = Scene { nodes, edges };
        scene.layout();
        scene
    }

    /// `node` and the tables directly related to it.
    pub fn neighbourhood(&self, node: usize) -> Vec<usize> {
        let mut found = vec![node];
        for e in &self.edges {
            for (from, to) in [(e.child, e.parent), (e.parent, e.child)] {
                if from == node && !found.contains(&to) {
                    found.push(to);
                }
            }
        }
        found
    }

    pub fn svg(&self, notation: Notation, dark: bool) -> String {
        let [back, card, head, border, text, muted, accent] = if dark {
            ["#1b1b1b", "#262626", "#2d2d2d", "#4a4a4a", "#eeeeee", "#9a9a9a", "#4cc2ff"]
        } else {
            ["#f9f9f9", "#ffffff", "#f0f0f0", "#d0d0d0", "#171717", "#6b6b6b", "#0067c0"]
        };
        let (width, height) = self.size();
        let mut out = String::new();
        let _ = write!(
            out,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" font-family=\"Segoe UI, sans-serif\" font-size=\"12\">\n<rect width=\"100%\" height=\"100%\" fill=\"{back}\"/>\n"
        );
        for e in &self.edges {
            let [a, b, c, d] = self.route(e);
            let dash = match (e.inferred, notation, e.identifying) {
                (true, ..) => " stroke-dasharray=\"2 4\"",
                (false, Notation::Idef1x, false) => " stroke-dasharray=\"8 4\"",
                _ => "",
            };
            let stroke = if e.inferred { muted } else { accent };
            let _ = write!(
                out,
                "<g class=\"relation\" fill=\"none\" stroke=\"{stroke}\" stroke-width=\"1.5\">\n<title>{}</title>\n<path d=\"M{} {}C{} {} {} {} {} {}\"{dash}/>\n",
                xml(&self.describe(e)),
                a.0,
                a.1,
                b.0,
                b.1,
                c.0,
                c.1,
                d.0,
                d.1
            );
            let child_side = (b.0 - a.0).signum();
            let parent_side = (c.0 - d.0).signum();
            match notation {
                Notation::CrowsFoot => {
                    marker(&mut out, a, child_side, e.child_card, back);
                    marker(&mut out, d, parent_side, e.parent_card, back);
                }
                Notation::Idef1x => {
                    let _ = writeln!(
                        out,
                        "<circle cx=\"{}\" cy=\"{}\" r=\"4\" fill=\"{stroke}\"/>",
                        a.0 + 5.0 * child_side,
                        a.1
                    );
                    if e.child_card == Card::ZeroOrOne {
                        let _ = writeln!(
                            out,
                            "<text x=\"{}\" y=\"{}\" fill=\"{stroke}\" stroke=\"none\">Z</text>",
                            a.0 + 10.0 * child_side - 3.0,
                            a.1 - 6.0
                        );
                    }
                    if e.parent_card == Card::ZeroOrOne {
                        let (x, y) = (d.0, d.1);
                        let _ = writeln!(
                            out,
                            "<path d=\"M{x} {y}L{} {}L{} {y}L{} {}Z\" fill=\"{back}\"/>",
                            x + 6.0 * parent_side,
                            y - 4.0,
                            x + 12.0 * parent_side,
                            x + 6.0 * parent_side,
                            y + 4.0
                        );
                    }
                }
            }
            let actions = action_label(e);
            if !actions.is_empty() {
                let _ = writeln!(
                    out,
                    "<text x=\"{}\" y=\"{}\" fill=\"{muted}\" stroke=\"none\" font-size=\"10\" text-anchor=\"middle\">{actions}</text>",
                    (a.0 + 3.0 * b.0 + 3.0 * c.0 + d.0) / 8.0,
                    (a.1 + 3.0 * b.1 + 3.0 * c.1 + d.1) / 8.0 - 4.0
                );
            }
            out.push_str("</g>\n");
        }
        for n in &self.nodes {
            let Node { x, y, width: w, height: h, .. } = *n;
            let title = match &n.schema {
                Some(s) => format!("{s}.{}", n.name),
                None => n.name.clone(),
            };
            let _ = write!(
                out,
                "<g class=\"table\">\n<rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" rx=\"6\" fill=\"{card}\" stroke=\"{border}\"/>\n<rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{HEADER}\" rx=\"6\" fill=\"{head}\"/>\n<text x=\"{}\" y=\"{}\" fill=\"{text}\" font-weight=\"600\" font-size=\"13\">{}</text>\n",
                x + 10.0,
                y + 20.0,
                xml(&title)
            );
            for (i, c) in n.columns.iter().enumerate() {
                let line = y + HEADER + ROW * i as f32 + 14.0;
                let mark = match (c.primary, c.foreign, c.unique, c.indexed) {
                    (true, true, ..) => "PF",
                    (true, ..) => "PK",
                    (_, true, ..) => "FK",
                    (_, _, true, _) => "U",
                    (_, _, _, true) => "I",
                    _ => "",
                };
                let weight = if c.nullable { "" } else { " font-weight=\"600\"" };
                let _ = writeln!(
                    out,
                    "<text x=\"{}\" y=\"{line}\" fill=\"{accent}\" font-size=\"10\">{mark}</text><text x=\"{}\" y=\"{line}\" fill=\"{text}\"{weight}>{}</text><text x=\"{}\" y=\"{line}\" fill=\"{muted}\" text-anchor=\"end\">{}</text>",
                    x + 8.0,
                    x + 30.0,
                    xml(&c.name),
                    x + w - 8.0,
                    xml(&c.data_type)
                );
            }
            out.push_str("</g>\n");
        }
        out.push_str("</svg>\n");
        out
    }

    /// The SVG drawn `scale` times its size.
    pub fn png(&self, notation: Notation, dark: bool, scale: f32) -> Result<Vec<u8>> {
        let (width, height) = self.size();
        svg_png(&self.svg(notation, dark), width, height, scale)
    }

    /// A one page PDF of the light theme picture, for printing.
    /// shortcut: the page holds a picture, so its text cannot be selected; draw PDF text if asked.
    pub fn pdf(&self, notation: Notation) -> Result<Vec<u8>> {
        let (width, height) = self.size();
        let scale = ((MAX_PIXELS / f64::from(width * height)).sqrt() * 0.99).min(2.0) as f32;
        let pixels = raster(&self.svg(notation, false), width, height, scale)?;
        Ok(pdf_page(pixels.width(), pixels.height(), pixels.data(), (width, height)))
    }

    fn describe(&self, e: &Edge) -> String {
        format!(
            "{}({}) -> {}({}){}",
            self.nodes[e.child].name,
            e.child_columns.join(", "),
            self.nodes[e.parent].name,
            e.parent_columns.join(", "),
            if e.inferred { " (inferred)" } else { "" }
        )
    }

    /// Ways of getting from one table to another along relations (either direction), shortest first.
    /// Each path lists edge indexes; no table is visited twice.
    pub fn join_paths(&self, from: usize, to: usize, limit: usize) -> Vec<Vec<usize>> {
        let adjacent = self.adjacent();
        let mut found = Vec::new();
        let mut queue = VecDeque::from([(from, Vec::new(), vec![from])]);
        // Breadth first gives the shortest paths first; the step cap bounds dense schemas.
        let mut steps = 0;
        while let Some((at, path, seen)) = queue.pop_front() {
            steps += 1;
            if found.len() >= limit || steps > 20_000 {
                break;
            }
            if at == to {
                found.push(path);
                continue;
            }
            for &(edge, next) in &adjacent[at] {
                if !seen.contains(&next) {
                    let mut path = path.clone();
                    path.push(edge);
                    let mut seen = seen.clone();
                    seen.push(next);
                    queue.push_back((next, path, seen));
                }
            }
        }
        found
    }

    /// The joins that bring all `tables` into one query, starting at the first and taking the
    /// shortest way to each next one. Intermediate tables are included. `None` if one is unrelated.
    pub fn connect(&self, tables: &[usize]) -> Option<Vec<Join>> {
        let adjacent = self.adjacent();
        let mut joined: HashSet<usize> = tables.first().copied().into_iter().collect();
        let mut joins = Vec::new();
        for &target in tables {
            if joined.contains(&target) {
                continue;
            }
            let mut back: HashMap<usize, (usize, usize)> = HashMap::new();
            // Sorted, so that the same request always gives the same SQL.
            let mut start: Vec<usize> = joined.iter().copied().collect();
            start.sort_unstable();
            let mut queue = VecDeque::from(start);
            while let Some(at) = queue.pop_front() {
                for &(edge, next) in &adjacent[at] {
                    if !joined.contains(&next) && !back.contains_key(&next) {
                        back.insert(next, (edge, at));
                        queue.push_back(next);
                    }
                }
            }
            let mut path = Vec::new();
            let mut at = target;
            while !joined.contains(&at) {
                let &(edge, previous) = back.get(&at)?;
                path.push(Join { edge, table: at, kind: JoinKind::Inner });
                at = previous;
            }
            path.reverse();
            joined.extend(path.iter().map(|j| j.table));
            joins.extend(path);
        }
        Some(joins)
    }

    fn adjacent(&self) -> Vec<Vec<(usize, usize)>> {
        let mut adjacent = vec![Vec::new(); self.nodes.len()];
        for (i, e) in self.edges.iter().enumerate() {
            if e.child != e.parent {
                adjacent[e.child].push((i, e.parent));
                adjacent[e.parent].push((i, e.child));
            }
        }
        adjacent
    }

    /// `SELECT` over `from` and `joins`. `columns` are (node, column); none selects everything.
    pub fn select(&self, dialect: Dialect, from: usize, joins: &[Join], columns: &[(usize, &str)]) -> String {
        let order: Vec<usize> = std::iter::once(from).chain(joins.iter().map(|j| j.table)).collect();
        let alias = |node: usize| format!("t{}", order.iter().position(|&n| n == node).map_or(0, |p| p + 1));
        let table = |node: usize| {
            let n = &self.nodes[node];
            // Oracle does not allow AS before a table alias, and no dialect needs it.
            format!("{} {}", dialect.qualify(n.schema.as_deref(), &n.name), alias(node))
        };
        let list = if columns.is_empty() {
            "*".to_owned()
        } else {
            columns
                .iter()
                .map(|&(n, c)| format!("{}.{}", alias(n), dialect.quote(c)))
                .collect::<Vec<_>>()
                .join(",\n       ")
        };
        let mut sql = format!("SELECT {list}\nFROM {}", table(from));
        for join in joins {
            let e = &self.edges[join.edge];
            let on: Vec<String> = e
                .child_columns
                .iter()
                .zip(&e.parent_columns)
                .map(|(c, p)| {
                    format!("{}.{} = {}.{}", alias(e.child), dialect.quote(c), alias(e.parent), dialect.quote(p))
                })
                .collect();
            let kind = match join.kind {
                JoinKind::Inner => "INNER",
                JoinKind::Left => "LEFT",
                JoinKind::Right => "RIGHT",
                JoinKind::Full => "FULL",
            };
            let _ = write!(sql, "\n{kind} JOIN {} ON {}", table(join.table), on.join(" AND "));
        }
        sql
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JoinKind {
    #[default]
    Inner,
    Left,
    Right,
    Full,
}

/// One step of a join: `table` joins the query through `edge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Join {
    pub edge: usize,
    pub table: usize,
    pub kind: JoinKind,
}

fn node(table: &Table) -> Node {
    let columns: Vec<NodeColumn> = table
        .columns
        .iter()
        .map(|c| {
            let has = |names: &[String]| names.contains(&c.name);
            NodeColumn {
                name: c.name.clone(),
                data_type: c.data_type.clone(),
                nullable: c.nullable,
                primary: has(&table.primary_key),
                foreign: table.foreign_keys.iter().any(|f| has(&f.columns)),
                unique: table.indexes.iter().any(|i| i.unique && i.columns.len() == 1 && i.columns[0].name == c.name),
                indexed: table.indexes.iter().any(|i| i.columns.iter().any(|x| x.name == c.name)),
            }
        })
        .collect();
    let chars = |s: &str| s.chars().count() as f32;
    let width = columns
        .iter()
        .map(|c| 30.0 + 7.0 * chars(&c.name) + 24.0 + 6.5 * chars(&c.data_type) + 8.0)
        .fold(20.0 + 8.0 * (chars(&table.name) + table.schema.as_deref().map_or(0.0, |s| chars(s) + 1.0)), f32::max)
        .max(160.0);
    Node {
        schema: table.schema.clone(),
        name: table.name.clone(),
        height: HEADER + ROW * columns.len() as f32 + 6.0,
        width,
        columns,
        x: 0.0,
        y: 0.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn edge(
    name: String,
    child: usize,
    parent: usize,
    table: &Table,
    columns: &[String],
    parent_columns: &[String],
    on_delete: FkAction,
    on_update: FkAction,
    inferred: bool,
) -> Edge {
    let same = |other: Vec<&String>| other.len() == columns.len() && other.iter().all(|c| columns.contains(c));
    let unique = (!table.primary_key.is_empty() && same(table.primary_key.iter().collect()))
        || table
            .indexes
            .iter()
            .any(|i| i.unique && i.predicate.is_none() && same(i.columns.iter().map(|c| &c.name).collect()));
    let optional = columns.iter().any(|c| table.columns.iter().any(|t| &t.name == c && t.nullable));
    Edge {
        name,
        child,
        parent,
        child_columns: columns.to_vec(),
        parent_columns: parent_columns.to_vec(),
        child_card: if unique { Card::ZeroOrOne } else { Card::ZeroOrMany },
        parent_card: if optional { Card::ZeroOrOne } else { Card::One },
        identifying: columns.iter().all(|c| table.primary_key.contains(c)),
        on_delete,
        on_update,
        inferred,
    }
}

/// An SVG picture of `width` by `height` drawn `scale` times as large.
pub fn svg_png(svg: &str, width: f32, height: f32, scale: f32) -> Result<Vec<u8>> {
    raster(svg, width, height, scale)?.encode_png().map_err(|e| DbError::Other(e.to_string()))
}

fn raster(svg: &str, width: f32, height: f32, scale: f32) -> Result<resvg::tiny_skia::Pixmap> {
    use resvg::{tiny_skia, usvg};

    let (w, h) = ((width * scale).ceil(), (height * scale).ceil());
    if scale.is_nan() || scale <= 0.0 || f64::from(w) * f64::from(h) > MAX_PIXELS {
        return Err(DbError::Other(format!("a {w} by {h} pixel picture is too large; choose a smaller scale")));
    }
    let mut options = usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_str(svg, &options).map_err(|e| DbError::Other(e.to_string()))?;
    let mut pixels =
        tiny_skia::Pixmap::new(w as u32, h as u32).ok_or_else(|| DbError::Other("the picture is empty".into()))?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixels.as_mut());
    Ok(pixels)
}

/// An RGBA picture filling one page of `size` in pixels of 1/96 inch.
fn pdf_page(width: u32, height: u32, rgba: &[u8], size: (f32, f32)) -> Vec<u8> {
    let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect();
    let image = miniz_oxide::deflate::compress_to_vec_zlib(&rgb, 6);
    // In points; PDF readers stop at 14400.
    let fit = (14_400.0 / size.0.max(size.1)).min(0.75);
    let (w, h) = (size.0 * fit, size.1 * fit);
    let draw = format!("q {w:.2} 0 0 {h:.2} 0 0 cm /I Do Q");

    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let mut object = |head: String, stream: Option<&[u8]>| {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{head}\n", offsets.len()).bytes());
        if let Some(stream) = stream {
            out.extend(b"stream\n");
            out.extend(stream);
            out.extend(b"\nendstream\n");
        }
        out.extend(b"endobj\n");
    };
    object("<< /Type /Catalog /Pages 2 0 R >>".into(), None);
    object("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(), None);
    object(
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Contents 4 0 R \
             /Resources << /XObject << /I 5 0 R >> >> >>"
        ),
        None,
    );
    object(format!("<< /Length {} >>", draw.len()), Some(draw.as_bytes()));
    object(
        format!(
            "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
            image.len()
        ),
        Some(&image),
    );
    let table = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).bytes());
    for offset in &offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n", offsets.len() + 1).bytes());
    out
}

/// Middle of the row of `column`, or of the header.
fn row_y(node: &Node, column: Option<&String>) -> f32 {
    column
        .and_then(|name| node.columns.iter().position(|c| &c.name == name))
        .map_or(node.y + HEADER / 2.0, |i| node.y + HEADER + ROW * i as f32 + ROW / 2.0)
}

/// Crow's foot end of a line that leaves its table at `at` towards `side` (1 right, -1 left).
fn marker(out: &mut String, at: (f32, f32), side: f32, card: Card, back: &str) {
    let (x, y) = at;
    let to = |d: f32| x + d * side;
    let bar = |out: &mut String, d: f32| {
        let _ = writeln!(out, "<path d=\"M{} {}V{}\"/>", to(d), y - 6.0, y + 6.0);
    };
    let ring = |out: &mut String, d: f32| {
        let _ = writeln!(out, "<circle cx=\"{}\" cy=\"{y}\" r=\"4\" fill=\"{back}\"/>", to(d));
    };
    match card {
        Card::One => {
            bar(out, 6.0);
            bar(out, 11.0);
        }
        Card::ZeroOrOne => {
            bar(out, 6.0);
            ring(out, 14.0);
        }
        Card::ZeroOrMany => {
            let _ = writeln!(out, "<path d=\"M{x} {}L{} {y}L{x} {}\"/>", y - 6.0, to(10.0), y + 6.0);
            ring(out, 15.0);
        }
    }
}

fn action_label(e: &Edge) -> String {
    let word = |a: FkAction| match a {
        FkAction::NoAction => None,
        FkAction::Restrict => Some("restrict"),
        FkAction::Cascade => Some("cascade"),
        FkAction::SetNull => Some("set null"),
        FkAction::SetDefault => Some("set default"),
    };
    let delete = word(e.on_delete).map(|w| format!("delete: {w}"));
    let update = word(e.on_update).map(|w| format!("update: {w}"));
    delete.into_iter().chain(update).collect::<Vec<_>>().join(", ")
}

/// Text safe inside an XML element; characters XML cannot hold are dropped.
fn xml(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() && !matches!(c, '\u{fffe}' | '\u{ffff}'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, ForeignKey, Schema};

    fn table(name: &str, columns: &[&str], references: &[(&str, &str)]) -> Table {
        Table {
            name: name.into(),
            columns: columns
                .iter()
                .map(|c| Column {
                    name: c.trim_end_matches('?').into(),
                    data_type: "int".into(),
                    nullable: c.ends_with('?'),
                    ..Default::default()
                })
                .collect(),
            primary_key: vec!["id".into()],
            foreign_keys: references
                .iter()
                .map(|(column, target)| ForeignKey {
                    name: format!("fk_{name}_{column}"),
                    columns: vec![(*column).into()],
                    ref_table: (*target).into(),
                    ref_columns: vec!["id".into()],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn catalog(tables: Vec<Table>) -> Catalog {
        Catalog { schemas: vec![Schema { name: "main".into(), tables, ..Default::default() }] }
    }

    fn sample() -> Scene {
        Scene::from_catalog(
            &catalog(vec![
                table("department", &["id"], &[]),
                table(
                    "employee",
                    &["id", "department_id", "manager_id?"],
                    &[("department_id", "department"), ("manager_id", "employee")],
                ),
                table("badge", &["id", "employee_id"], &[]),
                table("log<&>", &["id"], &[]),
            ]),
            true,
        )
    }

    fn overlaps(s: &Scene) -> bool {
        s.nodes.iter().enumerate().any(|(i, a)| {
            s.nodes[i + 1..]
                .iter()
                .any(|b| a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height)
        })
    }

    #[test]
    fn relations_cardinality_and_inference() {
        let s = sample();
        assert_eq!(s.edges.len(), 3);
        let department = &s.edges[0];
        assert_eq!(
            (department.child, department.parent, department.child_card, department.parent_card),
            (1, 0, Card::ZeroOrMany, Card::One)
        );
        let manager = &s.edges[1];
        assert_eq!((manager.child, manager.parent, manager.parent_card), (1, 1, Card::ZeroOrOne));
        assert!(s.edges[2].inferred && s.edges[2].parent == 1);
        assert_eq!(
            Scene::from_catalog(&catalog(vec![table("badge", &["id", "employee_id"], &[])]), true).edges.len(),
            0
        );
        assert!(s.nodes[0].x < s.nodes[1].x && s.nodes[1].x < s.nodes[2].x);
        assert!(!overlaps(&s));
        assert_eq!(s.neighbourhood(0), [0, 1]);
        assert_eq!(s.subset(&[0, 1]).edges.len(), 2);
    }

    #[test]
    fn svg_holds_every_relation_and_escapes_names() {
        let s = sample();
        for notation in [Notation::CrowsFoot, Notation::Idef1x] {
            let svg = s.svg(notation, true);
            assert_eq!(svg.matches("class=\"relation\"").count(), 3);
            assert_eq!(svg.matches("class=\"table\"").count(), 4);
            assert!(svg.contains("log&lt;&amp;&gt;"));
            resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default()).unwrap();
        }
        assert!(s.png(Notation::CrowsFoot, false, 1.0).unwrap().starts_with(b"\x89PNG"));
        assert!(s.png(Notation::CrowsFoot, false, 1e6).is_err());
    }

    #[test]
    fn joins_follow_the_relations() {
        let s = sample();
        assert_eq!(s.join_paths(0, 2, 5), [vec![0, 2]]);
        assert!(s.join_paths(0, 3, 5).is_empty() && s.connect(&[0, 3]).is_none());
        let mut joins = s.connect(&[0, 2]).unwrap();
        joins[1].kind = JoinKind::Left;
        assert_eq!(
            s.select(Dialect::Postgres, 0, &joins, &[(0, "id"), (2, "id")]),
            "SELECT t1.\"id\",\n       t3.\"id\"\nFROM \"department\" t1\nINNER JOIN \"employee\" t2 ON t2.\"department_id\" = t1.\"id\"\nLEFT JOIN \"badge\" t3 ON t3.\"employee_id\" = t2.\"id\""
        );
    }

    #[test]
    fn two_hundred_tables_lay_out_quickly_without_overlap() {
        let columns: Vec<String> = std::iter::once("id".to_owned()).chain((0..20).map(|i| format!("c{i}"))).collect();
        let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
        let tables = (0..200)
            .map(|i| {
                let near = format!("t{}", i / 3);
                let far = format!("t{}", (i * 7) % 200);
                // Cycles and self references included.
                let refs: &[(&str, &str)] = &[("c0", &near), ("c1", &far)];
                table(&format!("t{i}"), &columns, if i < 180 { refs } else { &[] })
            })
            .collect();
        let catalog = catalog(tables);
        let started = std::time::Instant::now();
        let scene = Scene::from_catalog(&catalog, true);
        let took = started.elapsed();
        assert!(took.as_secs_f32() < 2.0, "{took:?}");
        assert_eq!(scene.edges.len(), 360);
        assert!(!overlaps(&scene));
    }

    #[test]
    fn the_pdf_is_one_page_with_a_white_picture() {
        let catalog = Catalog {
            schemas: vec![Schema { name: "s".into(), tables: vec![table("a", &["id"], &[])], ..Default::default() }],
        };
        let pdf = Scene::from_catalog(&catalog, false).pdf(Notation::CrowsFoot).unwrap();
        assert!(pdf.starts_with(b"%PDF-1.4") && pdf.ends_with(b"%%EOF\n"));
        // The cross reference points at each object.
        let text = String::from_utf8_lossy(&pdf);
        assert_eq!(text.matches(" 00000 n ").count(), 5);
        let at: usize = text.rsplit("startxref\n").next().unwrap().lines().next().unwrap().parse().unwrap();
        assert!(pdf[at..].starts_with(b"xref"));
    }
}
