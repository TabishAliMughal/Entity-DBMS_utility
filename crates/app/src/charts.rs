//! Sizes, counts, usage and live status of a server as tables and charts.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbms_core::diagram::svg_png;
use dbms_core::transfer::{Format, TextOptions, export, plain};
use dbms_core::{DataSet, DbError, QueryResult, StatKind, Value};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::query::home;
use crate::tool::{self, Ctx, ToolEvent, button};
use crate::{data, rt};

const HISTORY: &str = "size_history.toml";
const KEPT_SECS: u64 = 30 * 24 * 3600;
const BARS: usize = 20;
const POINTS: usize = 120;

/// Total size of a connection's tables, sampled when the sizes are read: (seconds, bytes).
type History = BTreeMap<String, Vec<(u64, u64)>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Stat(StatKind),
    Growth,
}

pub struct Charts {
    ctx: Ctx,
    view: View,
    data: DataSet,
    grid: tool::DataView,
    /// Column of `data` the bars show.
    value: usize,
    /// Row of the live status that the line shows.
    metric: usize,
    samples: VecDeque<f64>,
    interval: u64,
    paused: bool,
    /// Show the change per second, for counters that only grow.
    rate: bool,
    busy: bool,
    message: String,
    failed: bool,
    /// Ends the sampling loop of an earlier view.
    generation: u64,
}

impl EventEmitter<ToolEvent> for Charts {}

fn number(value: &Value) -> Option<f64> {
    plain(value)?.parse().ok()
}

fn label(row: &[Value], value: usize) -> String {
    let parts: Vec<String> = row
        .iter()
        .enumerate()
        .filter(|(i, v)| *i != value && number(v).is_none() && !matches!(v, Value::Bool(_)))
        .filter_map(|(_, v)| plain(v))
        .collect();
    parts.join(".").chars().take(48).collect()
}

/// Columns whose values are numbers.
fn numeric(data: &DataSet) -> Vec<usize> {
    (0..data.columns.len())
        .filter(|&i| {
            let mut found = data.rows.iter().filter_map(|r| r.get(i)).filter(|v| !matches!(v, Value::Null)).peekable();
            found.peek().is_some() && found.all(|v| number(v).is_some())
        })
        .collect()
}

/// (label, value) pairs, largest first.
fn bars(data: &DataSet, value: usize) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> =
        data.rows.iter().filter_map(|r| Some((label(r, value), number(r.get(value)?)?))).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out.truncate(BARS);
    out
}

fn rates(samples: &VecDeque<f64>, seconds: u64) -> Vec<f64> {
    samples.iter().zip(samples.iter().skip(1)).map(|(a, b)| (b - a) / seconds.max(1) as f64).collect()
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn svg(title: &str, bars: &[(String, f64)]) -> (String, f32, f32) {
    let (width, height) = (900.0, 50.0 + 24.0 * bars.len() as f32);
    let most = bars.iter().map(|b| b.1).fold(1.0, f64::max);
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" font-family=\"Segoe UI\" font-size=\"12\">\
         <rect width=\"100%\" height=\"100%\" fill=\"#ffffff\"/><text x=\"10\" y=\"24\" font-size=\"16\">{}</text>",
        xml(title)
    );
    for (i, (name, value)) in bars.iter().enumerate() {
        let y = 40.0 + 24.0 * i as f32;
        let w = (value / most).max(0.0) as f32 * 440.0;
        out.push_str(&format!(
            "<text x=\"10\" y=\"{t}\">{}</text><rect x=\"320\" y=\"{y}\" width=\"{w}\" height=\"16\" fill=\"#0067c0\"/>\
             <text x=\"{x}\" y=\"{t}\">{value}</text>",
            xml(name),
            t = y + 12.0,
            x = 328.0 + w,
        ));
    }
    out.push_str("</svg>");
    (out, width, height)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Charts {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut charts = Self {
            ctx,
            view: View::Stat(StatKind::Sizes),
            data: DataSet::default(),
            grid: tool::data_view(window, cx),
            value: 0,
            metric: 0,
            samples: VecDeque::new(),
            interval: 5,
            paused: false,
            rate: false,
            busy: false,
            message: String::new(),
            failed: false,
            generation: 0,
        };
        charts.open(View::Stat(StatKind::Sizes), cx);
        charts
    }

    fn open(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        self.generation += 1;
        self.data = DataSet::default();
        self.samples.clear();
        tool::show(&self.grid, &self.data, cx);
        (self.message, self.failed) = (String::new(), false);
        if view == View::Growth {
            cx.notify();
            return;
        }
        self.load(cx);
        if view == View::Stat(StatKind::ServerStatus) {
            let generation = self.generation;
            cx.spawn(async move |this, cx| {
                let mut waited = 0;
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    waited += 1;
                    let alive = this.update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        if !this.paused && !this.busy && waited >= this.interval {
                            waited = 0;
                            this.load(cx);
                        }
                        true
                    });
                    if !matches!(alive, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let View::Stat(kind) = self.view else { return };
        let (connection, generation) = (self.ctx.connection.clone(), self.generation);
        self.busy = true;
        tool::run(cx, async move { connection.driver.stats(kind).await }, move |this, result, cx| {
            this.busy = false;
            if this.generation != generation {
                return;
            }
            match result {
                Ok(data) => this.loaded(kind, data, cx),
                Err(e) => {
                    let how = match e {
                        DbError::PrerequisiteMissing(what) => format!("Not available yet. This needs {what}."),
                        e => e.to_string(),
                    };
                    (this.message, this.failed) = (how, true);
                }
            }
        });
        cx.notify();
    }

    fn loaded(&mut self, kind: StatKind, data: DataSet, cx: &mut Context<Self>) {
        let columns = numeric(&data);
        let first = self.data.columns.is_empty();
        if first {
            // Totals say more than the first number, which is often an id.
            let total = columns.iter().find(|&&i| data.columns[i].name.to_lowercase().contains("total"));
            self.value = total.or_else(|| columns.first()).copied().unwrap_or(0);
        }
        if kind == StatKind::ServerStatus
            && let Some(sample) = data.rows.get(self.metric).and_then(|r| r.get(1)).and_then(number)
        {
            self.samples.push_back(sample);
            if self.samples.len() > POINTS {
                self.samples.pop_front();
            }
        }
        if kind == StatKind::Sizes
            && let Some(column) = columns.iter().find(|&&i| {
                let name = data.columns[i].name.to_lowercase();
                name.contains("total") || name == "bytes"
            })
        {
            let total: f64 = data.rows.iter().filter_map(|r| r.get(*column).and_then(number)).sum();
            let mut history: History = data::load(HISTORY);
            let entries = history.entry(self.ctx.id.clone()).or_default();
            entries.retain(|e| e.0 + KEPT_SECS > now());
            entries.push((now(), total as u64));
            data::save(HISTORY, &history);
        }
        if first || kind != StatKind::ServerStatus {
            tool::show(&self.grid, &data, cx);
        }
        self.message = format!("{} rows", data.rows.len());
        self.failed = false;
        self.data = data;
    }

    fn export_csv(&mut self, cx: &mut Context<Self>) {
        let data = self.data.clone();
        let chosen = cx.prompt_for_new_path(&home(), Some("chart.csv"));
        cx.spawn(async move |_, _| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let result =
                QueryResult { columns: data.columns, rows: Box::pin(futures_util::stream::iter([Ok(data.rows)])) };
            let _ = rt()
                .spawn(async move { export(result, Format::Csv, &path, &TextOptions::default(), None, |_| {}).await })
                .await;
        })
        .detach();
    }

    fn export_png(&mut self, cx: &mut Context<Self>) {
        let title = self.data.columns.get(self.value).map(|c| c.name.clone()).unwrap_or_default();
        let (picture, width, height) = svg(&title, &bars(&self.data, self.value));
        let chosen = cx.prompt_for_new_path(&home(), Some("chart.png"));
        cx.background_spawn(async move {
            let Ok(Ok(Some(path))) = chosen.await else { return Ok(()) };
            let bytes = svg_png(&picture, width, height, 2.0).map_err(std::io::Error::other)?;
            std::fs::write(path, bytes)
        })
        .detach_and_log_err(cx);
    }

    fn bar_chart(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let bars = bars(&self.data, self.value);
        let most = bars.iter().map(|b| b.1).fold(1.0, f64::max);
        div()
            .id("bars")
            .size_full()
            .p_3()
            .child(v_flex().gap_1().children(bars.into_iter().map(|(name, value)| {
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(div().w(px(260.)).flex_none().truncate().child(name))
                    .child(div().flex_1().min_w_0().child(
                        div().h(px(14.)).rounded(px(3.)).bg(theme.primary).w(relative((value / most).max(0.0) as f32)),
                    ))
                    .child(div().w(px(110.)).flex_none().text_color(theme.muted_foreground).child(value.to_string()))
            })))
            .overflow_y_scrollbar()
    }
}

/// A line over evenly spaced points, with its lowest and highest value.
fn line_chart(points: Vec<f64>, cx: &App) -> Div {
    let color = cx.theme().primary;
    let low = points.iter().copied().fold(f64::INFINITY, f64::min);
    let high = points.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let note = match points.last() {
        Some(last) => format!("now {last:.2}   low {low:.2}   high {high:.2}"),
        None => "Waiting for samples…".into(),
    };
    let chart = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            if points.len() < 2 {
                return;
            }
            let span = if high > low { high - low } else { 1.0 };
            let step = bounds.size.width / (points.len() - 1) as f32;
            let mut path = PathBuilder::stroke(px(2.));
            for (i, value) in points.iter().enumerate() {
                let up = ((value - low) / span) as f32;
                let at = point(bounds.left() + step * i as f32, bounds.bottom() - bounds.size.height * up);
                if i == 0 {
                    path.move_to(at);
                } else {
                    path.line_to(at);
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size_full();
    v_flex().size_full().p_3().gap_1().child(div().text_xs().child(note)).child(div().flex_1().min_h_0().child(chart))
}

impl Render for Charts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let capabilities = self.ctx.driver().capabilities();
        let mut kinds = vec![(StatKind::Sizes, "Sizes"), (StatKind::RowCounts, "Row counts")];
        if capabilities.has_index_stats {
            kinds.push((StatKind::IndexUsage, "Index usage"));
        }
        if capabilities.has_query_stats {
            kinds.push((StatKind::TopQueries, "Top queries"));
        }
        if capabilities.has_server_status {
            kinds.extend([
                (StatKind::ServerStatus, "Live status"),
                (StatKind::Sessions, "Sessions"),
                (StatKind::Locks, "Locks"),
            ]);
        }
        let view = self.view;
        let tabs = tool::bar(cx)
            .children(kinds.into_iter().enumerate().map(|(i, (kind, name))| {
                button(("kind", i), name)
                    .selected(view == View::Stat(kind))
                    .on_click(cx.listener(move |this, _, _, cx| this.open(View::Stat(kind), cx)))
            }))
            .child(
                button("growth", "Growth")
                    .selected(view == View::Growth)
                    .on_click(cx.listener(|this, _, _, cx| this.open(View::Growth, cx))),
            );
        let live = view == View::Stat(StatKind::ServerStatus);
        // Sessions and locks are lists: a bar per id would compare nothing.
        let listing = matches!(view, View::Stat(StatKind::Sessions | StatKind::Locks));
        let columns = numeric(&self.data);
        let value_name = self.data.columns.get(self.value).map(|c| c.name.clone()).unwrap_or_default();
        let mut controls = tool::bar(cx).child(
            button("refresh", "Refresh")
                .disabled(self.busy || view == View::Growth)
                .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
        );
        if live {
            controls = controls
                .child(button("pause", if self.paused { "Resume" } else { "Pause" }).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.paused = !this.paused;
                        cx.notify();
                    },
                )))
                .children([1_u64, 5, 15].map(|seconds| {
                    button(("every", seconds as usize), &format!("{seconds} s"))
                        .selected(self.interval == seconds)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.interval = seconds;
                            this.samples.clear();
                            cx.notify();
                        }))
                }))
                .child(button("rate", "Per second").selected(self.rate).on_click(cx.listener(|this, _, _, cx| {
                    this.rate = !this.rate;
                    cx.notify();
                })));
        } else if view != View::Growth && !listing {
            controls = controls
                .child(button("value", &format!("Bars: {value_name}")).disabled(columns.len() < 2).on_click(
                    cx.listener(move |this, _, _, cx| {
                        let columns = numeric(&this.data);
                        let at = columns.iter().position(|&c| c == this.value).unwrap_or(0);
                        if let Some(&next) = columns.get((at + 1) % columns.len().max(1)) {
                            this.value = next;
                        }
                        cx.notify();
                    }),
                ))
                .child(
                    button("png", "Export PNG")
                        .disabled(columns.is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.export_png(cx))),
                );
        }
        controls = controls.child(
            button("csv", "Export CSV")
                .disabled(self.data.columns.is_empty())
                .on_click(cx.listener(|this, _, _, cx| this.export_csv(cx))),
        );

        let chart: AnyElement = if view == View::Growth {
            let history: History = data::load(HISTORY);
            let points: Vec<f64> =
                history.get(&self.ctx.id).into_iter().flatten().map(|e| e.1 as f64 / 1_048_576.0).collect();
            v_flex()
                .size_full()
                .child(div().px_3().pt_2().text_xs().child(format!(
                    "Total table size in MB, one point each time Sizes was read, kept 30 days ({} points).",
                    points.len()
                )))
                .child(line_chart(points, cx))
                .into_any_element()
        } else if live {
            let points: Vec<f64> =
                if self.rate { rates(&self.samples, self.interval) } else { self.samples.iter().copied().collect() };
            let metrics = self.data.rows.iter().enumerate().map(|(i, row)| {
                let name = row.first().and_then(plain).unwrap_or_default();
                let value = row.get(1).and_then(plain).unwrap_or_default();
                button(("metric", i), &format!("{name}: {value}")).selected(i == self.metric).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.metric = i;
                        this.samples.clear();
                        cx.notify();
                    },
                ))
            });
            v_flex()
                .size_full()
                .child(h_flex().flex_wrap().gap_1().p_2().children(metrics))
                .child(div().flex_1().min_h_0().child(line_chart(points, cx)))
                .into_any_element()
        } else if listing {
            Empty.into_any_element()
        } else {
            self.bar_chart(cx).into_any_element()
        };
        let grid = (!live && view != View::Growth).then(|| tool::grid(&self.grid));
        v_flex()
            .size_full()
            .child(tabs)
            .child(controls)
            .child(div().when(!listing, |d| d.flex_1()).min_h_0().child(chart))
            .children(grid)
            .child(tool::status(&self.message, self.failed, cx))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use std::collections::VecDeque;

    use dbms_core::{DataSet, ResultColumn, Value};

    use super::{bars, numeric, rates, svg};

    #[test]
    fn numbers_become_bars_and_rates() {
        let column = |name: &str| ResultColumn { name: name.into(), data_type: String::new() };
        let data = DataSet {
            columns: vec![column("table"), column("bytes")],
            rows: vec![
                vec![Value::Text("a".into()), Value::Int(1)],
                vec![Value::Text("b<".into()), Value::Decimal("5".into())],
            ],
        };
        assert_eq!(numeric(&data), [1]);
        let found = bars(&data, 1);
        assert_eq!(found, [("b<".to_owned(), 5.0), ("a".to_owned(), 1.0)]);
        assert!(svg("t", &found).0.contains("b&lt;"));
        assert_eq!(rates(&VecDeque::from([1.0, 11.0, 11.0]), 5), [2.0, 0.0]);
    }
}
