//! The shape of a schema: table cards with their columns and indexes, and a treemap by size.

use gpui_kit::component::{ActiveTheme as _, Selectable as _, h_flex, v_flex};
use gpui_kit::*;
use sqv_core::Table;

use crate::tool::{self, Ctx, ToolEvent, button};

pub struct Structure {
    ctx: Ctx,
    schema: String,
    treemap: bool,
    bounds: Bounds<Pixels>,
}

impl EventEmitter<ToolEvent> for Structure {}

/// Rectangles (x, y, width, height) with areas in proportion to `weights`, which are sorted
/// largest first: the list is halved by weight and the longer side split the same way.
pub fn treemap(weights: &[f64], area: (f32, f32, f32, f32)) -> Vec<(f32, f32, f32, f32)> {
    match weights.len() {
        0 => Vec::new(),
        1 => vec![area],
        _ => {
            let total: f64 = weights.iter().sum();
            let mut first = 0.0;
            let mut at = 0;
            while at < weights.len() - 1 && (at == 0 || first + weights[at] / 2.0 < total / 2.0) {
                first += weights[at];
                at += 1;
            }
            let share = if total > 0.0 { (first / total) as f32 } else { 0.5 };
            let (x, y, w, h) = area;
            let (a, b) = if w >= h {
                ((x, y, w * share, h), (x + w * share, y, w * (1.0 - share), h))
            } else {
                ((x, y, w, h * share), (x, y + h * share, w, h * (1.0 - share)))
            };
            let mut out = treemap(&weights[..at], a);
            out.extend(treemap(&weights[at..], b));
            out
        }
    }
}

pub fn size_text(bytes: u64) -> String {
    match bytes {
        0..1_048_576 => format!("{:.0} KB", bytes as f64 / 1024.),
        1_048_576..1_073_741_824 => format!("{:.1} MB", bytes as f64 / 1_048_576.),
        _ => format!("{:.1} GB", bytes as f64 / 1_073_741_824.),
    }
}

impl Structure {
    pub fn new(ctx: Ctx, schema: String) -> Self {
        Self { ctx, schema, treemap: false, bounds: Bounds::default() }
    }

    fn tables(&self) -> Vec<&Table> {
        let mut tables: Vec<&Table> =
            self.ctx.catalog.schemas.iter().filter(|s| s.name == self.schema).flat_map(|s| &s.tables).collect();
        tables.sort_by(|a, b| {
            (b.size_bytes, b.row_estimate).cmp(&(a.size_bytes, a.row_estimate)).then(a.name.cmp(&b.name))
        });
        tables
    }

    fn cards(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme().clone();
        let cards = self.tables().into_iter().take(300).enumerate().map(|(i, table)| {
            let name = table.name.clone();
            let size = table.size_bytes.map_or_else(|| "size not reported".into(), size_text);
            let rows = table.row_estimate.map_or_else(String::new, |r| format!("  ·  about {r} rows"));
            v_flex()
                .id(("card", i))
                .w(px(300.))
                .p_3()
                .gap_1()
                .rounded(px(8.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted)
                .cursor_pointer()
                .child(tool::heading(table.name.clone()))
                .child(div().text_xs().text_color(theme.muted_foreground).child(format!("{size}{rows}")))
                .children(table.columns.iter().map(|c| {
                    let key = table.primary_key.contains(&c.name);
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .justify_between()
                        .child(div().truncate().child(format!("{}{}", if key { "PK " } else { "" }, c.name)))
                        .child(div().flex_none().text_color(theme.muted_foreground).child(c.data_type.clone()))
                }))
                .children(table.indexes.iter().map(|x| {
                    let columns: Vec<&str> = x.columns.iter().map(|c| c.name.as_str()).collect();
                    let unique = if x.unique { "unique " } else { "" };
                    div().text_xs().text_color(theme.primary).truncate().child(format!(
                        "{unique}index {} ({})",
                        x.name,
                        columns.join(", ")
                    ))
                }))
                .on_click(
                    cx.listener(move |this, _, _, cx| cx.emit(ToolEvent::Design(this.schema.clone(), name.clone()))),
                )
        });
        div()
            .id("cards")
            .size_full()
            .overflow_y_scroll()
            .p_3()
            .child(h_flex().flex_wrap().items_start().gap_3().children(cards.collect::<Vec<_>>()))
    }

    fn map(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let tables = self.tables();
        let sized = tables.iter().any(|t| t.size_bytes.is_some_and(|s| s > 0));
        // Without sizes the rows, or else the columns, give the areas.
        let weight = |t: &Table| {
            if sized {
                t.size_bytes.unwrap_or(0) as f64
            } else {
                t.row_estimate.filter(|r| *r > 0).map_or(t.columns.len() as f64, |r| r as f64)
            }
        };
        let mut shown: Vec<&Table> = tables.into_iter().take(150).collect();
        shown.sort_by(|a, b| weight(b).total_cmp(&weight(a)));
        let weights: Vec<f64> = shown.iter().map(|t| weight(t).max(1.0)).collect();
        let view = cx.entity();
        let area = (0.0, 0.0, f32::from(self.bounds.size.width), f32::from(self.bounds.size.height));
        let boxes = treemap(&weights, area).into_iter().zip(shown).enumerate().map(|(i, ((x, y, w, h), table))| {
            let detail = table
                .size_bytes
                .map(size_text)
                .or_else(|| table.row_estimate.map(|r| format!("{r} rows")))
                .unwrap_or_default();
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .overflow_hidden()
                .border_1()
                .border_color(theme.background)
                .bg(theme.primary.opacity(0.25 + 0.5 / (i as f32 + 1.0).sqrt()))
                .p_1()
                .text_xs()
                .child(div().truncate().child(table.name.clone()))
                .child(div().truncate().child(detail))
        });
        let boxes: Vec<_> = boxes.collect();
        div().size_full().p_3().child(
            div()
                .relative()
                .size_full()
                .child(
                    canvas(
                        move |bounds, _, cx| {
                            view.update(cx, |this, cx| {
                                if this.bounds.size != bounds.size {
                                    this.bounds = bounds;
                                    cx.notify();
                                }
                            });
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .children(boxes),
        )
    }
}

impl Render for Structure {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let choice = |id: &'static str, label: &'static str, map: bool, this: &Self, cx: &mut Context<Self>| {
            button(id, label).selected(this.treemap == map).on_click(cx.listener(move |this, _, _, cx| {
                this.treemap = map;
                cx.notify();
            }))
        };
        let bar = tool::bar(cx)
            .child(tool::heading(format!("Structure of {}", self.schema)))
            .child(choice("table-cards", "Tables", false, self, cx))
            .child(choice("size-map", "Size map", true, self, cx))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{} tables", self.tables().len())),
            );
        let body = if self.treemap { self.map(cx).into_any_element() } else { self.cards(cx).into_any_element() };
        v_flex().size_full().child(bar).child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use super::treemap;

    #[test]
    fn areas_follow_the_weights() {
        let boxes = treemap(&[6.0, 3.0, 2.0, 1.0], (0.0, 0.0, 40.0, 30.0));
        let areas: Vec<f32> = boxes.iter().map(|b| (b.2 * b.3).round()).collect();
        assert_eq!(areas, [600.0, 300.0, 200.0, 100.0]);
    }
}
