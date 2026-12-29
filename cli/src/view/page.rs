//! The page of `muundo view`, and the graph in the shape the viewer reads.

use muundo_core::viz::describe::{Describer, EvidenceSection};
use muundo_core::viz::graph::{project_with_options, ProjectionOptions};
use muundo_core::AnalysisReport;
use serde_json::{json, Map, Value};

/// The embedded viewer.
const VIEWER: &str = include_str!("../../assets/elili-view/elili-view.min.js");
/// What the viewer holds and under which licences; travels with every page.
const NOTICES: &str = include_str!("../../assets/elili-view/THIRD_PARTY.md");
/// The page around the viewer.
const PAGE: &str = include_str!("../../assets/view/page.html");
/// What answers the viewer's questions, from embedded data or from the server.
const PROVIDER: &str = include_str!("../../assets/view/provider.js");

/// Provenance facts the viewer's banner reads.
const BANNER_FACTS: [&str; 4] = [
    "complete",
    "skippedFileCount",
    "partialAnalysisCount",
    "callCoverage",
];

/// The page, with `data` as what its script starts from.
pub(super) fn page(data: &Value) -> String {
    // `<` only occurs inside JSON strings, where the escape means the same: no
    // text of the analysed tree can close the script that carries it.
    let data = data.to_string().replace('<', "\\u003c");
    let viewer = VIEWER.replace("</script", "<\\/script");
    let notices = NOTICES.replace("--", "- -");
    // The data goes in last, so that nothing it holds is read as a marker.
    PAGE.replace("/*NOTICES*/", &notices)
        .replace("/*PROVIDER*/", PROVIDER)
        .replace("/*VIEWER*/", &viewer)
        .replace("/*DATA*/null", &data)
}

/// One page holding the graph and the evidence of every element it draws.
pub(super) fn standalone(report: &AnalysisReport, options: &ProjectionOptions) -> String {
    let graph = leveled(report, options);
    let describer = Describer::new(report, options);
    let evidence: Map<String, Value> = element_ids(&graph)
        .map(|id| (id.to_owned(), sections(describer.describe(id), None)))
        .collect();
    page(&json!({ "graph": graph, "evidence": evidence }))
}

/// The identifiers of every node and edge of every level.
fn element_ids(graph: &Value) -> impl Iterator<Item = &str> {
    graph["levels"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|level| {
            let elements = |kind: &str| level["model"][kind].as_array().into_iter().flatten();
            elements("nodes").chain(elements("edges"))
        })
        .filter_map(|element| element["id"].as_str())
}

/// The report's graph as a leveled graph, coarse to fine.
pub(super) fn leveled(report: &AnalysisReport, options: &ProjectionOptions) -> Value {
    let graph = json!(project_with_options(report, options));
    let entities = model("entity", &graph);
    let levels: Vec<Value> = graph["levels"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|level| {
            let id = level["id"].as_str().unwrap_or_default();
            let model = if id == "entity" {
                entities.clone()
            } else {
                model(id, level)
            };
            json!({ "id": id, "label": level["label"], "model": model, "partial": level["partial"] })
        })
        .collect();
    let facts: Map<String, Value> = BANNER_FACTS
        .iter()
        .map(|&key| {
            (
                key.to_owned(),
                graph["provenance"]["attributes"][key].clone(),
            )
        })
        .collect();
    json!({
        "id": graph["id"],
        "provenance": { "producer": "muundo", "attributes": facts },
        "levels": levels,
    })
}

/// The nodes and edges of one level, or of a slice, keeping only what the
/// viewer draws: the evidence carries the rest.
pub(super) fn model(id: &str, graph: &Value) -> Value {
    let elements = |kind: &str| graph[kind].as_array().cloned().unwrap_or_default();
    // Two definitions of one name in one file share an identifier, which a
    // graph cannot hold twice: they are drawn as one node.
    let mut seen = std::collections::HashSet::new();
    let nodes: Vec<Value> = elements("nodes")
        .iter()
        .filter(|found| seen.insert(found["id"].as_str().unwrap_or_default().to_owned()))
        .map(node)
        .collect();
    let edges: Vec<Value> = elements("edges").iter().map(edge).collect();
    json!({ "id": id, "nodes": nodes, "edges": edges })
}

/// A node with a short label and the few attributes the viewer reads.
fn node(node: &Value) -> Value {
    let mut out = keep(node, &["id", "kind", "label", "parentId"]);
    // A file is labelled by its path; its name is what fits a drawing.
    if node["kind"] == "file" {
        if let Some(name) = node["label"].as_str().and_then(|l| l.rsplit('/').next()) {
            out.insert("label".into(), json!(name));
        }
    }
    // An entity is labelled by `path::name`; the name is what fits a drawing,
    // and the evidence gives the place.
    if node["id"]
        .as_str()
        .is_some_and(|id| id.starts_with("entity:"))
    {
        if let Some((path, name)) = node["label"].as_str().and_then(|l| l.split_once("::")) {
            if path.contains('.') {
                out.insert("label".into(), json!(name));
            }
        }
    }
    let mut attributes = Map::new();
    if node["attributes"]["nonProduction"] == true {
        attributes.insert("test".into(), json!(true));
    }
    if let Some(folder) = folder(node) {
        attributes.insert("group".into(), json!(folder));
    }
    if !attributes.is_empty() {
        out.insert("attributes".into(), Value::Object(attributes));
    }
    Value::Object(out)
}

/// The folder of a file or of an entity's file, cut to three levels: what the
/// viewer can colour by when one unit holds most of a tree.
fn folder(node: &Value) -> Option<String> {
    let id = node["id"].as_str()?;
    let path = id
        .strip_prefix("file:")
        .or_else(|| id.strip_prefix("entity:")?.split("::").next())?;
    let parts: Vec<&str> = path.split('/').collect();
    let folders = &parts[..parts.len().saturating_sub(1)];
    Some(match folders.len() {
        0 => ".".to_owned(),
        deep => folders[..deep.min(3)].join("/"),
    })
}

/// An edge with its weight and how it was resolved.
fn edge(edge: &Value) -> Value {
    let mut out = keep(edge, &["id", "source", "target", "kind", "weight"]);
    if let Some(resolution) = edge["attributes"]["resolution"].as_str() {
        out.insert("attributes".into(), json!({ "resolution": resolution }));
    }
    Value::Object(out)
}

/// The fields of `value` among `keys` that are there.
fn keep(value: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter(|&&key| !value[key].is_null())
        .map(|&key| (key.to_owned(), value[key].clone()))
        .collect()
}

/// Evidence in the viewer's shape. With `root`, a place in the source becomes
/// a link that opens it in an editor.
pub(super) fn sections(found: Vec<EvidenceSection>, root: Option<&std::path::Path>) -> Value {
    found
        .into_iter()
        .map(|section| {
            let hidden = section.total.saturating_sub(section.rows.len());
            let mut rows: Vec<Value> = section
                .rows
                .iter()
                .map(|row| {
                    let mut out = json!({ "label": row.label, "value": row.value });
                    if let Some(href) = root.and_then(|root| editor_link(root, &row.value)) {
                        out["href"] = json!(href);
                    }
                    out
                })
                .collect();
            if hidden > 0 {
                rows.push(json!({ "label": "not listed", "value": hidden.to_string() }));
            }
            json!({ "title": section.title, "rows": rows })
        })
        .collect()
}

/// `vscode://file/<root>/<path>:<line>` for a value that reads `path:line`.
fn editor_link(root: &std::path::Path, value: &str) -> Option<String> {
    let (path, span) = value.rsplit_once(':')?;
    let line = span.split('-').next()?.parse::<usize>().ok()?;
    let file = root.join(path);
    file.is_file().then(|| {
        let file = file.to_string_lossy().replace('\\', "/");
        format!("vscode://file/{}:{line}", file.trim_start_matches('/'))
    })
}
