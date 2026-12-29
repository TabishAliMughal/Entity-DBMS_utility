//! The plan of a statement, as a tree of steps and as a table.

use dbms_core::{Plan, ResultColumn, Value};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::*;

use crate::grid::Data;

pub struct Step {
    pub depth: usize,
    pub operation: String,
    pub detail: String,
    pub rows: Option<f64>,
    pub cost: Option<f64>,
    /// The step that costs most by itself.
    pub hot: bool,
}

/// The steps below the root, in reading order.
pub fn steps(plan: &Plan) -> Vec<Step> {
    fn walk(plan: &Plan, depth: usize, out: &mut Vec<Step>, own: &mut Vec<f64>) {
        // shortcut: servers report estimates only, so "slowest" is the largest cost of the step without
        // its inputs; use measured times once EXPLAIN ANALYZE is offered.
        let inputs: f64 = plan.children.iter().filter_map(|c| c.cost).sum();
        own.push(plan.cost.map_or(0.0, |cost| (cost - inputs).max(0.0)));
        out.push(Step {
            depth,
            operation: plan.operation.clone(),
            detail: plan.detail.clone(),
            rows: plan.rows,
            cost: plan.cost,
            hot: false,
        });
        for child in &plan.children {
            walk(child, depth + 1, out, own);
        }
    }
    let (mut out, mut own) = (Vec::new(), Vec::new());
    for child in &plan.children {
        walk(child, 0, &mut out, &mut own);
    }
    let top = own.iter().copied().fold(0.0, f64::max);
    if top > 0.0
        && let Some(i) = own.iter().position(|c| *c == top)
    {
        out[i].hot = true;
    }
    out
}

pub fn table(steps: &[Step]) -> Data {
    let column = |name: &str, data_type: &str| ResultColumn { name: name.into(), data_type: data_type.into() };
    let number = |n: Option<f64>| n.map_or(Value::Null, Value::Float);
    Data {
        columns: vec![
            column("step", "text"),
            column("detail", "text"),
            column("rows", "float"),
            column("cost", "float"),
        ],
        rows: steps
            .iter()
            .map(|s| {
                vec![
                    Value::Text(format!("{}{}", "  ".repeat(s.depth), s.operation)),
                    Value::Text(s.detail.clone()),
                    number(s.rows),
                    number(s.cost),
                ]
            })
            .collect(),
    }
}

pub fn tree(steps: &[Step], cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let figures = |s: &Step| {
        let rows = s.rows.map(|r| format!("{r:.0} rows"));
        let cost = s.cost.map(|c| format!("cost {c:.2}"));
        [rows, cost].into_iter().flatten().collect::<Vec<_>>().join("  ·  ")
    };
    div()
        .id("plan")
        .size_full()
        .p_3()
        .child(v_flex().gap_1().children(steps.iter().map(|s| {
            // One indent guide per level.
            h_flex()
                .items_stretch()
                .children((0..s.depth).map(|_| div().ml_2().w_4().border_l_1().border_color(theme.border)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .border_1()
                        .rounded_md()
                        .border_color(if s.hot { theme.danger } else { theme.border })
                        .child(
                            h_flex()
                                .gap_3()
                                .text_sm()
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(s.operation.clone()))
                                .child(div().text_color(theme.muted_foreground).child(figures(s)))
                                .children(s.hot.then(|| div().text_color(theme.danger).child("Costliest step"))),
                        )
                        .children(
                            (!s.detail.is_empty())
                                .then(|| div().text_xs().text_color(theme.muted_foreground).child(s.detail.clone())),
                        ),
                )
        })))
        .overflow_y_scrollbar()
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use dbms_core::Plan;

    use super::steps;

    #[test]
    fn the_step_with_the_largest_own_cost_is_marked() {
        let node = |cost, children| Plan { cost: Some(cost), children, ..Default::default() };
        let plan =
            Plan { children: vec![node(100.0, vec![node(90.0, vec![node(5.0, Vec::new())])])], ..Default::default() };
        let found: Vec<(usize, bool)> = steps(&plan).iter().map(|s| (s.depth, s.hot)).collect();
        assert_eq!(found, [(0, false), (1, true), (2, false)]);
        assert!(steps(&Plan::default()).is_empty());
    }
}
