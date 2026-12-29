//! Turns each server's plan output (JSON, XML, rows or indented text) into one tree.

use std::collections::HashMap;

use dbms_core::{DbError, Plan, Result};
use serde_json::Value as Json;

fn parse_json(text: &str) -> Result<Json> {
    serde_json::from_str(text).map_err(|e| DbError::Other(format!("cannot read the plan: {e}")))
}

fn root(children: Vec<Plan>) -> Plan {
    Plan { operation: "QUERY".into(), children, ..Default::default() }
}

fn string(value: &Json) -> Option<String> {
    match value {
        Json::String(s) => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        Json::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn number(value: &Json) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok())
}

/// PostgreSQL's and ClickHouse's `[{"Plan": {"Node Type": .., "Plans": [..]}}]`.
pub(crate) fn node_type_json(text: &str) -> Result<Plan> {
    fn node(value: &Json) -> Plan {
        let fields = value.as_object();
        let detail = fields
            .into_iter()
            .flatten()
            .filter(|(k, _)| !matches!(k.as_str(), "Node Type" | "Plans" | "Plan Rows" | "Total Cost"))
            .filter(|(k, _)| {
                [
                    "Relation Name",
                    "Index Name",
                    "Description",
                    "Join Type",
                    "Filter",
                    "Index Cond",
                    "Hash Cond",
                    "Sort Key",
                    "Group Key",
                ]
                .contains(&k.as_str())
            })
            .map(|(k, v)| format!("{k}: {}", string(v).unwrap_or_else(|| v.to_string())))
            .collect::<Vec<_>>()
            .join("; ");
        Plan {
            operation: value["Node Type"].as_str().unwrap_or_default().to_owned(),
            detail,
            rows: number(&value["Plan Rows"]),
            cost: number(&value["Total Cost"]),
            children: value["Plans"].as_array().into_iter().flatten().map(node).collect(),
        }
    }
    let json = parse_json(text)?;
    Ok(root(json.as_array().into_iter().flatten().map(|s| node(&s["Plan"])).collect()))
}

/// MySQL's and MariaDB's `EXPLAIN FORMAT=JSON`: every nested object is a step.
pub(crate) fn mysql_json(text: &str) -> Result<Plan> {
    const SKIP: [&str; 2] = ["cost_info", "used_columns"];
    fn steps(name: &str, value: &Json) -> Vec<Plan> {
        match value {
            Json::Array(items) => {
                let children: Vec<Plan> = items.iter().flat_map(|i| steps("", i)).collect();
                if name.is_empty() || children.is_empty() {
                    children
                } else {
                    vec![Plan { operation: name.replace('_', " "), children, ..Default::default() }]
                }
            }
            Json::Object(fields) => {
                let children: Vec<Plan> = fields
                    .iter()
                    .filter(|(k, v)| (v.is_object() || v.is_array()) && !SKIP.contains(&k.as_str()))
                    .flat_map(|(k, v)| steps(k, v))
                    .collect();
                // An array element only wraps what is in it.
                if name.is_empty() {
                    return children;
                }
                let get = |k: &str| fields.get(k).and_then(string);
                let (operation, detail) = match get("table_name") {
                    Some(table) => {
                        let mut detail = table;
                        for key in ["key", "attached_condition"] {
                            if let Some(v) = get(key) {
                                detail = format!("{detail}; {key}: {v}");
                            }
                        }
                        (get("access_type").unwrap_or_else(|| name.to_owned()), detail)
                    }
                    None => (name.replace('_', " "), String::new()),
                };
                let cost = fields.get("cost_info").and_then(|c| {
                    number(&c["query_cost"]).or_else(|| number(&c["prefix_cost"])).or_else(|| number(&c["sort_cost"]))
                });
                let rows = ["rows_examined_per_scan", "rows"].iter().find_map(|k| fields.get(*k).and_then(number));
                vec![Plan {
                    operation,
                    detail,
                    rows,
                    cost: cost.or_else(|| fields.get("cost").and_then(number)),
                    children,
                }]
            }
            _ => Vec::new(),
        }
    }
    let json = parse_json(text)?;
    Ok(root(json.as_object().into_iter().flatten().flat_map(|(k, v)| steps(k, v)).collect()))
}

/// Builds a tree from steps in print order, each with its indentation.
fn nest(steps: Vec<(usize, Plan)>) -> Plan {
    let mut stack: Vec<(usize, Plan)> = Vec::new();
    let mut top = Vec::new();
    let close = |stack: &mut Vec<(usize, Plan)>, top: &mut Vec<Plan>, depth: usize| {
        while stack.last().is_some_and(|(d, _)| *d >= depth) {
            let Some((_, done)) = stack.pop() else { break };
            match stack.last_mut() {
                Some((_, parent)) => parent.children.push(done),
                None => top.push(done),
            }
        }
    };
    for (depth, step) in steps {
        close(&mut stack, &mut top, depth);
        stack.push((depth, step));
    }
    close(&mut stack, &mut top, 0);
    root(top)
}

/// Indented text plans: CockroachDB marks steps with `•`, Redshift and old servers with `->`.
pub(crate) fn text_plan(lines: &[String]) -> Plan {
    let bullets = lines.iter().any(|l| l.contains('•'));
    let mut steps: Vec<(usize, Plan)> = Vec::new();
    for line in lines {
        let marker = if bullets { line.find('•') } else { line.find("->") };
        let first = !bullets && steps.is_empty() && !line.trim().is_empty();
        let body = line.trim_start_matches(|c: char| c.is_whitespace() || "│├└─->•".contains(c)).trim_end();
        if marker.is_some() || first {
            let depth = marker.map_or(0, |at| line[..at].chars().count() + 1);
            let (operation, detail) = body.split_once("  ").unwrap_or((body, ""));
            let stat =
                |name: &str| detail.split_once(name)?.1.split([' ', ')']).next()?.rsplit("..").next()?.parse().ok();
            steps.push((
                depth,
                Plan {
                    operation: operation.to_owned(),
                    detail: detail.trim().to_owned(),
                    rows: stat("rows="),
                    cost: stat("cost="),
                    ..Default::default()
                },
            ));
        } else if let Some((_, step)) = steps.last_mut()
            && !body.is_empty()
        {
            if !step.detail.is_empty() {
                step.detail.push_str("; ");
            }
            step.detail.push_str(body);
        }
    }
    nest(steps)
}

/// TiDB's rows: `id` (drawn as a tree), `estRows`, `task`, `access object`, `operator info`.
pub(crate) fn tidb_rows(rows: &[Vec<String>]) -> Plan {
    let steps = rows
        .iter()
        .filter_map(|r| {
            let id = r.first()?;
            let name = id.trim_start_matches(|c: char| c.is_whitespace() || "│├└─".contains(c));
            let detail: Vec<&str> = r.iter().skip(2).map(String::as_str).filter(|s| !s.is_empty()).collect();
            let step = Plan {
                operation: name.to_owned(),
                detail: detail.join("; "),
                rows: r.get(1).and_then(|n| n.parse().ok()),
                ..Default::default()
            };
            Some((id.chars().count() - name.chars().count() + 1, step))
        })
        .collect();
    nest(steps)
}

/// SQL Server's showplan XML: the `RelOp` elements nest as the plan does.
pub(crate) fn showplan_xml(text: &str) -> Result<Plan> {
    fn rel_ops<'a, 'i>(node: roxmltree::Node<'a, 'i>, out: &mut Vec<Plan>) {
        for child in node.children().filter(roxmltree::Node::is_element) {
            if child.tag_name().name() != "RelOp" {
                rel_ops(child, out);
                continue;
            }
            let attribute = |k: &str| child.attribute(k).unwrap_or_default().to_owned();
            // The first object below this step and above the next one.
            let object = child
                .descendants()
                .skip(1)
                .filter(|n| n.tag_name().name() == "Object")
                .find(|n| n.ancestors().find(|a| a.tag_name().name() == "RelOp") == Some(child))
                .map(|o| ["Table", "Index"].iter().filter_map(|k| o.attribute(*k)).collect::<Vec<_>>().join(" "));
            let mut children = Vec::new();
            rel_ops(child, &mut children);
            let logical = attribute("LogicalOp");
            out.push(Plan {
                operation: attribute("PhysicalOp"),
                detail: object.map_or(logical.clone(), |o| format!("{logical}; {o}")),
                rows: attribute("EstimateRows").parse().ok(),
                cost: attribute("EstimatedTotalSubtreeCost").parse().ok(),
                children,
            });
        }
    }
    let document =
        roxmltree::Document::parse(text).map_err(|e| DbError::Other(format!("cannot read the plan: {e}")))?;
    let mut top = Vec::new();
    rel_ops(document.root(), &mut top);
    Ok(root(top))
}

/// Snowflake's `EXPLAIN USING JSON`: flat operations that name their parents.
pub(crate) fn snowflake_json(text: &str) -> Result<Plan> {
    let json = parse_json(text)?;
    let mut below: HashMap<Option<u64>, Vec<&Json>> = HashMap::new();
    for step in json["Operations"].as_array().into_iter().flatten().flat_map(|a| a.as_array().into_iter().flatten()) {
        let parent = step["parentOperators"][0].as_u64().or_else(|| step["parent"].as_u64());
        below.entry(parent).or_default().push(step);
    }
    fn build(below: &HashMap<Option<u64>, Vec<&Json>>, parent: Option<u64>, depth: u32) -> Vec<Plan> {
        // The depth limit ends a plan whose parents form a cycle.
        let Some(steps) = below.get(&parent).filter(|_| depth < 200) else { return Vec::new() };
        steps
            .iter()
            .map(|s| {
                let list =
                    |k: &str| s[k].as_array().into_iter().flatten().filter_map(string).collect::<Vec<_>>().join(", ");
                let detail = [list("objects"), list("expressions")];
                Plan {
                    operation: s["operation"].as_str().unwrap_or_default().to_owned(),
                    detail: detail.into_iter().filter(|d| !d.is_empty()).collect::<Vec<_>>().join("; "),
                    children: s["id"].as_u64().map_or_else(Vec::new, |id| build(below, Some(id), depth + 1)),
                    ..Default::default()
                }
            })
            .collect()
    }
    Ok(root(build(&below, None, 0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(plan: &Plan) -> String {
        let children: Vec<String> = plan.children.iter().map(outline).collect();
        if children.is_empty() { plan.operation.clone() } else { format!("{}({})", plan.operation, children.join(",")) }
    }

    #[test]
    fn every_format_gives_the_same_tree() {
        let pg = r#"[{"Plan":{"Node Type":"Sort","Total Cost":2.5,"Plans":[{"Node Type":"Seq Scan","Plan Rows":3}]}}]"#;
        assert_eq!(outline(&node_type_json(pg).unwrap()), "QUERY(Sort(Seq Scan))");
        let mysql = r#"{"query_block":{"cost_info":{"query_cost":"1.5"},"nested_loop":[
            {"table":{"table_name":"a","access_type":"ALL","rows_examined_per_scan":4}},
            {"table":{"table_name":"b","access_type":"ref","used_columns":["x"]}}]}}"#;
        let plan = mysql_json(mysql).unwrap();
        assert_eq!(outline(&plan), "QUERY(query block(nested loop(ALL,ref)))");
        assert_eq!(plan.children[0].cost, Some(1.5));
        let cockroach: Vec<String> =
            ["distribution: local", "• sort", "│ order: +id", "│", "└── • scan", "      table: t"]
                .map(String::from)
                .to_vec();
        let plan = text_plan(&cockroach);
        assert_eq!(outline(&plan), "QUERY(sort(scan))");
        assert_eq!(plan.children[0].detail, "order: +id");
        let redshift: Vec<String> = [
            "XN Limit  (cost=0.00..1.00 rows=3 width=4)",
            "  ->  XN Sort  (cost=1.00..2.00 rows=10 width=4)",
            "        Sort Key: id",
            "        ->  XN Seq Scan on t  (cost=0.00..1.00 rows=10 width=4)",
        ]
        .map(String::from)
        .to_vec();
        let plan = text_plan(&redshift);
        assert_eq!(outline(&plan), "QUERY(XN Limit(XN Sort(XN Seq Scan on t)))");
        assert_eq!((plan.children[0].rows, plan.children[0].cost), (Some(3.0), Some(1.0)));
        let tidb = [["Sort_4", "3"], ["└─TableReader_8", "3"], ["  └─TableFullScan_7", "3"]]
            .map(|r| r.map(String::from).to_vec());
        assert_eq!(outline(&tidb_rows(&tidb)), "QUERY(Sort_4(TableReader_8(TableFullScan_7)))");
        let xml = r#"<S xmlns="x"><Q><RelOp PhysicalOp="Sort" LogicalOp="Sort"><Sort><RelOp PhysicalOp="Scan"
            LogicalOp="Scan" EstimateRows="3"><I><Object Table="[t]"/></I></RelOp></Sort></RelOp></Q></S>"#;
        let plan = showplan_xml(xml).unwrap();
        assert_eq!(outline(&plan), "QUERY(Sort(Scan))");
        assert_eq!(plan.children[0].detail, "Sort");
        assert_eq!(plan.children[0].children[0].detail, "Scan; [t]");
        let snowflake = r#"{"Operations":[[{"id":0,"operation":"Result"},
            {"id":1,"operation":"TableScan","parentOperators":[0],"objects":["t"]}]]}"#;
        assert_eq!(outline(&snowflake_json(snowflake).unwrap()), "QUERY(Result(TableScan))");
    }
}
