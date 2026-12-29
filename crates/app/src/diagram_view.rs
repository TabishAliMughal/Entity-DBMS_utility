//! The ER diagram of one schema, and the query builder that works on it. It draws the same
//! `Scene` as the SVG and PNG export, so they cannot show different relations.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use dbms_core::diagram::{Card, HEADER, Join, JoinKind, Notation, ROW, Scene};
use dbms_core::{Catalog, Schema, Scope, Table};
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::query::home;
use crate::tool::{self, Ctx, ToolEvent, button, icon_button};
use crate::{data, rt};

/// Table positions the user arranged, by connection and schema.
type Layouts = BTreeMap<String, BTreeMap<String, (f32, f32)>>;

const LAYOUTS: &str = "diagrams.toml";

enum Drag {
    Pan(Point<Pixels>),
    Node(usize, Point<Pixels>),
}

/// How a table differs from what was shown before the last reload.
#[derive(Clone, Copy, PartialEq)]
enum Change {
    Added,
    Changed,
}

pub struct DiagramView {
    ctx: Ctx,
    schema: String,
    tables: Vec<Table>,
    scene: Scene,
    notation: Notation,
    infer: bool,
    keys_only: bool,
    zoom: f32,
    offset: (f32, f32),
    drag: Option<Drag>,
    search: Entity<InputState>,
    /// The table whose neighbourhood alone is shown.
    focused: Option<String>,
    selected: Option<String>,
    changes: HashMap<String, Change>,
    building: bool,
    picked: Vec<String>,
    wanted: Vec<(String, String)>,
    kinds: HashMap<String, JoinKind>,
    message: String,
    failed: bool,
    bounds: Bounds<Pixels>,
    _events: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for DiagramView {}

fn schema_tables(catalog: &Catalog, schema: &str) -> Vec<Table> {
    catalog.schemas.iter().filter(|s| s.name == schema).flat_map(|s| s.tables.clone()).collect()
}

fn next_kind(kind: JoinKind) -> JoinKind {
    match kind {
        JoinKind::Inner => JoinKind::Left,
        JoinKind::Left => JoinKind::Right,
        JoinKind::Right => JoinKind::Full,
        JoinKind::Full => JoinKind::Inner,
    }
}

impl DiagramView {
    pub fn new(ctx: Ctx, schema: String, focus: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = tool::input(window, cx, "Find a table", "");
        let events = vec![cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.find(cx);
            }
        })];
        let tables = schema_tables(&ctx.catalog, &schema);
        let mut view = Self {
            ctx,
            schema,
            tables,
            scene: Scene { nodes: Vec::new(), edges: Vec::new() },
            notation: Notation::CrowsFoot,
            infer: false,
            keys_only: false,
            zoom: 1.0,
            offset: (20.0, 20.0),
            drag: None,
            search,
            focused: focus,
            selected: None,
            changes: HashMap::new(),
            building: false,
            picked: Vec::new(),
            wanted: Vec::new(),
            kinds: HashMap::new(),
            message: String::new(),
            failed: false,
            bounds: Bounds::default(),
            _events: events,
        };
        view.rebuild();
        view
    }

    fn key(&self) -> String {
        format!("{}/{}", self.ctx.id, self.schema)
    }

    fn rebuild(&mut self) {
        let mut tables = self.tables.clone();
        if self.keys_only {
            for table in &mut tables {
                let keys: Vec<String> = table
                    .primary_key
                    .iter()
                    .chain(table.foreign_keys.iter().flat_map(|f| &f.columns))
                    .cloned()
                    .collect();
                table.columns.retain(|c| keys.contains(&c.name));
            }
        }
        let catalog = Catalog { schemas: vec![Schema { name: self.schema.clone(), tables, ..Default::default() }] };
        let mut scene = Scene::from_catalog(&catalog, self.infer);
        if let Some(name) = &self.focused
            && let Some(node) = scene.nodes.iter().position(|n| n.name == *name)
        {
            scene = scene.subset(&scene.neighbourhood(node));
        } else if let Some(saved) = data::load::<Layouts>(LAYOUTS).get(&self.key()) {
            for node in &mut scene.nodes {
                if let Some(&(x, y)) = saved.get(&node.name) {
                    (node.x, node.y) = (x, y);
                }
            }
        }
        self.scene = scene;
    }

    fn save_layout(&mut self) {
        // A neighbourhood has its own arrangement, which is not the schema's.
        if self.focused.is_some() {
            return;
        }
        let mut layouts: Layouts = data::load(LAYOUTS);
        layouts.insert(self.key(), self.scene.nodes.iter().map(|n| (n.name.clone(), (n.x, n.y))).collect());
        data::save(LAYOUTS, &layouts);
        (self.message, self.failed) = ("Layout saved.".into(), false);
    }

    fn arrange(&mut self) {
        let mut layouts: Layouts = data::load(LAYOUTS);
        if self.focused.is_none() && layouts.remove(&self.key()).is_some() {
            data::save(LAYOUTS, &layouts);
        }
        self.rebuild();
        self.offset = (20.0, 20.0);
    }

    /// Puts the middle of a node in the middle of the view.
    fn centre(&mut self, x: f32, y: f32) {
        let width: f32 = self.bounds.size.width.into();
        let height: f32 = self.bounds.size.height.into();
        self.offset = (width / 2.0 - x * self.zoom, height / 2.0 - y * self.zoom);
    }

    fn find(&mut self, cx: &mut Context<Self>) {
        let wanted = tool::text(&self.search, cx).to_lowercase();
        let found = self
            .scene
            .nodes
            .iter()
            .find(|n| n.name.to_lowercase() == wanted)
            .or_else(|| self.scene.nodes.iter().find(|n| n.name.to_lowercase().contains(&wanted)));
        match found.map(|n| (n.name.clone(), n.x + n.width / 2.0, n.y + n.height / 2.0)) {
            Some((name, x, y)) => {
                self.centre(x, y);
                self.selected = Some(name);
                self.message.clear();
            }
            None => (self.message, self.failed) = (format!("No table matches {wanted}"), true),
        }
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, around: (f32, f32)) {
        let zoom = (self.zoom * factor).clamp(0.1, 2.5);
        let scale = zoom / self.zoom;
        self.offset = (around.0 - (around.0 - self.offset.0) * scale, around.1 - (around.1 - self.offset.1) * scale);
        self.zoom = zoom;
    }

    fn fit(&mut self) {
        let (width, height) = self.scene.size();
        let w: f32 = self.bounds.size.width.into();
        let h: f32 = self.bounds.size.height.into();
        self.zoom = (w / width.max(1.0)).min(h / height.max(1.0)).clamp(0.1, 1.0);
        self.offset = (0.0, 0.0);
    }

    /// Reads the schema again and marks what is new or different.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let connection = self.ctx.connection.clone();
        let scope = Scope { database: None, schema: (!self.schema.is_empty()).then(|| self.schema.clone()) };
        tool::run(cx, async move { connection.driver.catalog(&scope).await }, |this, result, cx| match result {
            Ok(catalog) => {
                let tables = schema_tables(&catalog, &this.schema);
                let shape =
                    |t: &Table| (t.columns.clone(), t.primary_key.clone(), t.foreign_keys.clone(), t.indexes.clone());
                this.changes = tables
                    .iter()
                    .filter_map(|t| match this.tables.iter().find(|o| o.name == t.name) {
                        None => Some((t.name.clone(), Change::Added)),
                        Some(old) if shape(old) != shape(t) => Some((t.name.clone(), Change::Changed)),
                        Some(_) => None,
                    })
                    .collect();
                let gone: Vec<&str> = this
                    .tables
                    .iter()
                    .filter(|o| !tables.iter().any(|t| t.name == o.name))
                    .map(|t| t.name.as_str())
                    .collect();
                let added = this.changes.values().filter(|c| **c == Change::Added).count();
                this.message = format!(
                    "Synchronised: {added} new, {} changed, {} removed{}",
                    this.changes.len() - added,
                    gone.len(),
                    if gone.is_empty() { String::new() } else { format!(" ({})", gone.join(", ")) }
                );
                this.failed = false;
                this.tables = tables;
                this.rebuild();
                cx.emit(ToolEvent::SchemaChanged);
            }
            Err(e) => (this.message, this.failed) = (e.to_string(), true),
        });
    }

    /// Writes the picture as `svg`, `png` or `pdf`.
    fn export(&mut self, kind: &'static str, scale: f32, cx: &mut Context<Self>) {
        let scene = self.scene.clone();
        let (notation, dark) = (self.notation, cx.theme().mode.is_dark());
        let name = format!("{}.{kind}", if self.schema.is_empty() { "diagram" } else { &self.schema });
        let chosen = cx.prompt_for_new_path(&home(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let file: PathBuf = path.clone();
            let done = rt()
                .spawn_blocking(move || {
                    let bytes = match kind {
                        "png" => scene.png(notation, dark, scale)?,
                        "pdf" => scene.pdf(notation)?,
                        _ => scene.svg(notation, dark).into_bytes(),
                    };
                    std::fs::write(file, bytes).map_err(|e| dbms_core::DbError::Other(e.to_string()))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                (this.message, this.failed) = match done {
                    Ok(Ok(())) => (format!("Saved {}", path.display()), false),
                    Ok(Err(e)) => (e.to_string(), true),
                    Err(e) => (e.to_string(), true),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// The joins and the `SELECT` of the picked tables.
    fn query(&self) -> (Vec<Join>, String) {
        let index = |name: &str| self.scene.nodes.iter().position(|n| n.name == name);
        let tables: Vec<usize> = self.picked.iter().filter_map(|n| index(n)).collect();
        let Some(&first) = tables.first() else {
            return (Vec::new(), "-- Click the header of each table to join, then columns to select.".into());
        };
        let Some(mut joins) = self.scene.connect(&tables) else {
            return (Vec::new(), "-- These tables are not related. Try inferred relations.".into());
        };
        for join in &mut joins {
            if let Some(kind) = self.kinds.get(&self.scene.nodes[join.table].name) {
                join.kind = *kind;
            }
        }
        let columns: Vec<(usize, &str)> =
            self.wanted.iter().filter_map(|(t, c)| Some((index(t)?, c.as_str()))).collect();
        let sql = self.scene.select(self.ctx.dialect, first, &joins, &columns);
        (joins, sql)
    }

    fn lines(&self, cx: &Context<Self>) -> impl IntoElement {
        let (scene, zoom, offset, notation) = (self.scene.clone(), self.zoom, self.offset, self.notation);
        let (accent, muted) = (cx.theme().primary, cx.theme().muted_foreground);
        let view = cx.entity();
        canvas(
            move |bounds, _, cx| view.update(cx, |this, _| this.bounds = bounds),
            move |bounds, _, window, _| {
                let place =
                    |(x, y): (f32, f32)| bounds.origin + point(px(offset.0 + x * zoom), px(offset.1 + y * zoom));
                for edge in &scene.edges {
                    let [a, b, c, d] = scene.route(edge);
                    let color = if edge.inferred { muted } else { accent };
                    let dashed = edge.inferred || (notation == Notation::Idef1x && !edge.identifying);
                    let mut path = PathBuilder::stroke(px(1.5));
                    if dashed {
                        path = path.dash_array(&[px(6.), px(4.)]);
                    }
                    path.move_to(place(a));
                    path.cubic_bezier_to(place(d), place(b), place(c));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                    // Cardinality at both ends.
                    let ends = [(a, b.0 - a.0, edge.child_card), (d, c.0 - d.0, edge.parent_card)];
                    for (at, towards, card) in ends {
                        let side = if towards < 0.0 { -1.0 } else { 1.0 };
                        let at_x = |d: f32| at.0 + d * side;
                        let mut mark = PathBuilder::stroke(px(1.5));
                        let mut line = |from: (f32, f32), to: (f32, f32)| {
                            mark.move_to(place(from));
                            mark.line_to(place(to));
                        };
                        let bar = |d: f32| ((at_x(d), at.1 - 6.0), (at_x(d), at.1 + 6.0));
                        match (notation, card) {
                            // IDEF1X marks only the child end, with a dot.
                            (Notation::Idef1x, _) if at == a => {
                                line((at_x(2.0), at.1 - 3.0), (at_x(8.0), at.1 + 3.0));
                                line((at_x(2.0), at.1 + 3.0), (at_x(8.0), at.1 - 3.0));
                            }
                            (Notation::Idef1x, _) => {}
                            (_, Card::One) => {
                                for d in [6.0, 11.0] {
                                    let (from, to) = bar(d);
                                    line(from, to);
                                }
                            }
                            (_, Card::ZeroOrOne) => {
                                let (from, to) = bar(6.0);
                                line(from, to);
                                line((at_x(11.0), at.1), (at_x(14.0), at.1 - 4.0));
                                line((at_x(14.0), at.1 - 4.0), (at_x(17.0), at.1));
                                line((at_x(17.0), at.1), (at_x(14.0), at.1 + 4.0));
                                line((at_x(14.0), at.1 + 4.0), (at_x(11.0), at.1));
                            }
                            (_, Card::ZeroOrMany) => {
                                line((at.0, at.1 - 6.0), (at_x(10.0), at.1));
                                line((at_x(10.0), at.1), (at.0, at.1 + 6.0));
                                let (from, to) = bar(14.0);
                                line(from, to);
                            }
                        }
                        if let Ok(mark) = mark.build() {
                            window.paint_path(mark, color);
                        }
                    }
                }
            },
        )
        .absolute()
        .size_full()
    }

    fn tables(&self, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        let zoom = self.zoom;
        let theme = cx.theme().clone();
        let width: f32 = self.bounds.size.width.into();
        let height: f32 = self.bounds.size.height.into();
        let unknown = width <= 0.0;
        let mut out = Vec::new();
        for (i, node) in self.scene.nodes.iter().enumerate() {
            let (x, y) = (self.offset.0 + node.x * zoom, self.offset.1 + node.y * zoom);
            let (w, h) = (node.width * zoom, node.height * zoom);
            // Only what is on screen is built, so that big schemas stay smooth.
            if !unknown && (x > width || y > height || x + w < 0.0 || y + h < 0.0) {
                continue;
            }
            let name = node.name.clone();
            let marked = self.picked.contains(&name) || self.selected.as_ref() == Some(&name);
            let change = self.changes.get(&name);
            let header = div()
                .id(("head", i))
                .h(px(HEADER * zoom))
                .flex_none()
                .px(px(8.0 * zoom))
                .flex()
                .items_center()
                .bg(if marked { theme.primary.opacity(0.35) } else { theme.muted })
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(node.name.clone())
                .children(change.map(|c| {
                    div().ml_2().text_color(theme.warning).child(if *c == Change::Added { "new" } else { "changed" })
                }));
            // Columns are unreadable when small, so they are not drawn.
            let rows = (zoom >= 0.4).then(|| {
                node.columns.iter().enumerate().map(|(c, column)| {
                    let mark = if column.primary {
                        "PK"
                    } else if column.foreign {
                        "FK"
                    } else if column.unique {
                        "U"
                    } else if column.indexed {
                        "I"
                    } else {
                        ""
                    };
                    let (table, field) = (name.clone(), column.name.clone());
                    let wanted = self.building && self.wanted.iter().any(|w| w.0 == table && w.1 == field);
                    h_flex()
                        .id(("column", i * 1000 + c))
                        .h(px(ROW * zoom))
                        .flex_none()
                        .px(px(6.0 * zoom))
                        .gap(px(6.0 * zoom))
                        .when(wanted, |d| d.bg(theme.primary.opacity(0.3)))
                        .child(div().w(px(22.0 * zoom)).flex_none().text_color(theme.primary).child(mark))
                        .child(div().flex_1().truncate().child(column.name.clone()))
                        .child(div().text_color(theme.muted_foreground).child(format!(
                            "{}{}",
                            column.data_type,
                            if column.nullable { "?" } else { "" }
                        )))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.building {
                                let item = (table.clone(), field.clone());
                                match this.wanted.iter().position(|w| *w == item) {
                                    Some(at) => _ = this.wanted.remove(at),
                                    None => {
                                        if !this.picked.contains(&item.0) {
                                            this.picked.push(item.0.clone());
                                        }
                                        this.wanted.push(item);
                                    }
                                }
                                cx.notify();
                            }
                        }))
                })
            });
            let table = name.clone();
            let box_ = v_flex()
                .id(("table", i))
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .overflow_hidden()
                .occlude()
                .rounded(px(6.0 * zoom))
                .border_1()
                .border_color(if marked || change.is_some() { theme.primary } else { theme.border })
                .bg(theme.popover)
                .text_size(px(12.0 * zoom))
                .child(header)
                .children(rows.into_iter().flatten())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.drag = Some(Drag::Node(i, event.position));
                    }),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.selected = Some(table.clone());
                    if this.building {
                        // Only the header picks or drops a table; rows choose columns.
                        let top: f32 = event.position().y.into();
                        let node_top: f32 =
                            f32::from(this.bounds.origin.y) + this.offset.1 + this.scene.nodes[i].y * this.zoom;
                        if top - node_top <= HEADER * this.zoom {
                            match this.picked.iter().position(|p| *p == table) {
                                Some(at) => {
                                    this.picked.remove(at);
                                    this.wanted.retain(|w| w.0 != table);
                                }
                                None => this.picked.push(table.clone()),
                            }
                        }
                    } else if event.click_count() == 2 {
                        cx.emit(ToolEvent::Design(this.schema.clone(), table.clone()));
                    }
                    cx.notify();
                }));
            out.push(box_);
        }
        out
    }

    fn minimap(&self, cx: &mut Context<Self>) -> impl IntoElement {
        const W: f32 = 180.0;
        const H: f32 = 120.0;
        let (width, height) = self.scene.size();
        let scale = (W / width.max(1.0)).min(H / height.max(1.0));
        let view_w: f32 = self.bounds.size.width.into();
        let view_h: f32 = self.bounds.size.height.into();
        let theme = cx.theme().clone();
        let boxes: Vec<(f32, f32, f32, f32)> =
            self.scene.nodes.iter().map(|n| (n.x * scale, n.y * scale, n.width * scale, n.height * scale)).collect();
        div()
            .id("minimap")
            .absolute()
            .right_2()
            .bottom_2()
            .w(px(W))
            .h(px(H))
            .overflow_hidden()
            .occlude()
            .border_1()
            .border_color(theme.border)
            .rounded(px(6.))
            .bg(theme.popover.opacity(0.92))
            .children(boxes.into_iter().map(|(x, y, w, h)| {
                div().absolute().left(px(x)).top(px(y)).w(px(w.max(2.0))).h(px(h.max(2.0))).bg(theme.muted_foreground)
            }))
            .child(
                div()
                    .absolute()
                    .left(px(-self.offset.0 / self.zoom * scale))
                    .top(px(-self.offset.1 / self.zoom * scale))
                    .w(px(view_w / self.zoom * scale))
                    .h(px(view_h / self.zoom * scale))
                    .border_1()
                    .border_color(theme.primary),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                // The map sits in the bottom right corner of the view.
                let left: f32 = (this.bounds.right() - px(W + 8.0)).into();
                let top: f32 = (this.bounds.bottom() - px(H + 8.0)).into();
                let x = (f32::from(event.position().x) - left) / scale;
                let y = (f32::from(event.position().y) - top) / scale;
                this.centre(x, y);
                cx.notify();
            }))
    }
}

impl Render for DiagramView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toggle = |id: &'static str, label: &'static str, on: bool| button(id, label).selected(on);
        let bar = tool::bar(cx)
            .child(tool::heading(if self.schema.is_empty() { "Diagram".into() } else { self.schema.clone() }))
            .child(div().w(px(180.)).child(Input::new(&self.search).small()))
            .child(
                button("focus", if self.focused.is_some() { "Show all" } else { "Focus" })
                    .disabled(self.focused.is_none() && self.selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.focused = match this.focused {
                            Some(_) => None,
                            None => this.selected.clone(),
                        };
                        this.rebuild();
                        this.offset = (20.0, 20.0);
                        cx.notify();
                    })),
            )
            .child(icon_button("zoom-out", "minus", "Zoom out").on_click(cx.listener(|this, _, _, cx| {
                this.zoom_by(0.8, (0.0, 0.0));
                cx.notify();
            })))
            .child(div().text_xs().child(format!("{:.0}%", self.zoom * 100.0)))
            .child(icon_button("zoom-in", "plus", "Zoom in").on_click(cx.listener(|this, _, _, cx| {
                this.zoom_by(1.25, (0.0, 0.0));
                cx.notify();
            })))
            .child(button("fit", "Fit").on_click(cx.listener(|this, _, _, cx| {
                this.fit();
                cx.notify();
            })))
            .child(toggle("notation", "IDEF1X", self.notation == Notation::Idef1x).on_click(cx.listener(
                |this, _, _, cx| {
                    this.notation =
                        if this.notation == Notation::CrowsFoot { Notation::Idef1x } else { Notation::CrowsFoot };
                    cx.notify();
                },
            )))
            .child(toggle("infer", "Inferred", self.infer).on_click(cx.listener(|this, _, _, cx| {
                this.infer = !this.infer;
                this.rebuild();
                cx.notify();
            })))
            .child(toggle("keys", "Keys only", self.keys_only).on_click(cx.listener(|this, _, _, cx| {
                this.keys_only = !this.keys_only;
                this.rebuild();
                cx.notify();
            })))
            .child(toggle("build", "Query builder", self.building).on_click(cx.listener(|this, _, _, cx| {
                this.building = !this.building;
                this.picked.clear();
                this.wanted.clear();
                cx.notify();
            })));
        let actions = tool::bar(cx)
            .child(button("save-layout", "Save layout").disabled(self.focused.is_some()).on_click(cx.listener(
                |this, _, _, cx| {
                    this.save_layout();
                    cx.notify();
                },
            )))
            .child(button("arrange", "Auto layout").on_click(cx.listener(|this, _, _, cx| {
                this.arrange();
                cx.notify();
            })))
            .child(button("sync", "Synchronise").on_click(cx.listener(|this, _, _, cx| this.reload(cx))))
            .child(button("new-table", "New table").disabled(self.ctx.read_only).on_click(cx.listener(
                |this, _, _, cx| {
                    cx.emit(ToolEvent::Design(this.schema.clone(), String::new()));
                },
            )))
            .child(button("design", "Design table").disabled(self.selected.is_none()).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(table) = this.selected.clone() {
                        cx.emit(ToolEvent::Design(this.schema.clone(), table));
                    }
                },
            )))
            .child(div().flex_1())
            .child(button("svg", "Export SVG").on_click(cx.listener(|this, _, _, cx| this.export("svg", 1.0, cx))))
            .child(button("png1", "PNG 1x").on_click(cx.listener(|this, _, _, cx| this.export("png", 1.0, cx))))
            .child(button("png2", "PNG 2x").on_click(cx.listener(|this, _, _, cx| this.export("png", 2.0, cx))))
            .child(button("png4", "PNG 4x").on_click(cx.listener(|this, _, _, cx| this.export("png", 4.0, cx))))
            .child(button("pdf", "Print to PDF").on_click(cx.listener(|this, _, _, cx| this.export("pdf", 1.0, cx))));

        let tables = self.tables(cx);
        let canvas_area = div()
            .id("canvas")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(self.lines(cx))
            .children(tables)
            .child(self.minimap(cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| this.drag = Some(Drag::Pan(event.position))),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    this.drag = None;
                    return;
                }
                let delta =
                    |last: Point<Pixels>| (f32::from(event.position.x - last.x), f32::from(event.position.y - last.y));
                match &mut this.drag {
                    Some(Drag::Pan(last)) => {
                        let (dx, dy) = delta(*last);
                        *last = event.position;
                        this.offset = (this.offset.0 + dx, this.offset.1 + dy);
                    }
                    Some(Drag::Node(i, last)) => {
                        let (dx, dy) = delta(*last);
                        *last = event.position;
                        if let Some(node) = this.scene.nodes.get_mut(*i) {
                            node.x += dx / this.zoom;
                            node.y += dy / this.zoom;
                        }
                    }
                    None => return,
                }
                cx.notify();
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(20.));
                let y: f32 = delta.y.into();
                let around = event.position - this.bounds.origin;
                this.zoom_by(if y > 0.0 { 1.1 } else { 0.9 }, (around.x.into(), around.y.into()));
                cx.notify();
            }));

        let builder = self.building.then(|| {
            let (joins, sql) = self.query();
            let ready = !joins.is_empty() || (self.picked.len() == 1);
            let run = sql.clone();
            v_flex()
                .h(px(200.))
                .flex_none()
                .border_t_1()
                .border_color(cx.theme().border)
                .child(
                    tool::bar(cx)
                        .children(joins.iter().enumerate().map(|(i, join)| {
                            let table = self.scene.nodes[join.table].name.clone();
                            let kind = join.kind;
                            button(("join", i), &format!("{kind:?} join {table}")).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.kinds.insert(table.clone(), next_kind(kind));
                                    cx.notify();
                                },
                            ))
                        }))
                        .child(div().flex_1())
                        .child(
                            button("run-join", "Run")
                                .primary()
                                .disabled(!ready)
                                .on_click(cx.listener(move |_, _, _, cx| cx.emit(ToolEvent::Run(run.clone())))),
                        ),
                )
                .child(div().flex_1().min_h_0().child(tool::preview(&sql, cx)))
        });
        let count = format!("{} tables, {} relations", self.scene.nodes.len(), self.scene.edges.len());
        let message = if self.message.is_empty() { count } else { format!("{count}. {}", self.message) };
        v_flex().size_full().child(bar).child(actions).child(canvas_area).children(builder).child(tool::status(
            &message,
            self.failed,
            cx,
        ))
    }
}
