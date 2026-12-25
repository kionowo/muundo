//! Python calls into Rust through PyO3, placed on the Rust they run.
//!
//! `from fastmath._core import add` then `add(1, 2)`: the module is a
//! `#[pymodule] fn _core` of the tree and `add` one of its `#[pyfunction]`s,
//! yet the call was said to leave the tree — the Python resolver looks for a
//! Python declaration and finds none. The bridge nodes already say what each
//! Rust module exposes and under which Python name; a Python call left open
//! or outside that names one, through a module its file imports, reaches it.

use std::collections::{HashMap, HashSet};

use crate::models::{
    BridgeNode, BridgeType, CallEdge, CallResolution, Dependency, DependencyType, Placement,
};
use crate::parser::{Language, ParsedFile};

/// What the tree's PyO3 modules expose.
struct Exposed<'b> {
    /// `(module, Python name) -> Rust qualified name`, for functions and
    /// classes: `("_core", "add") -> "src/lib.rs::add"`.
    names: HashMap<(&'b str, &'b str), &'b str>,
    /// `(Python class name, Python method name) -> Rust qualified name`.
    methods: HashMap<(&'b str, &'b str), String>,
}

/// Place each open or outside Python call that names something a PyO3
/// module of the tree exposes, through a module its file imports, on the
/// Rust declaration behind it.
pub(crate) fn place_python_calls_on_pyo3(
    edges: &mut [CallEdge],
    files: &[ParsedFile],
    dependencies: &[Dependency],
) {
    let bridges: Vec<&BridgeNode> = files.iter().flat_map(|pf| pf.bridge_nodes.iter()).collect();
    if bridges.is_empty() {
        return;
    }
    let exposed = exposed_by(&bridges);
    let modules: HashSet<&str> = exposed.names.keys().map(|(module, _)| *module).collect();
    let imported = bridged_imports(dependencies, &modules);
    let python: HashMap<&str, &ParsedFile> = files
        .iter()
        .filter(|pf| pf.language == Language::Python)
        .map(|pf| (pf.file_path.as_str(), pf))
        .collect();
    for edge in edges.iter_mut() {
        if edge.resolution == Some(CallResolution::InTree) || !edge.file_path.ends_with(".py") {
            continue;
        }
        let Some(modules) = imported.get(edge.file_path.as_str()) else {
            continue;
        };
        let Some(pf) = python.get(edge.file_path.as_str()) else {
            continue;
        };
        if let Some(rust) = the_rust_called(edge, modules, pf, &exposed) {
            edge.callee = rust;
            edge.resolution = Some(CallResolution::InTree);
            edge.placed_by = Some(Placement::Import);
        }
    }
}

/// The names and methods the bridges expose, by Python spelling.
fn exposed_by<'b>(bridges: &[&'b BridgeNode]) -> Exposed<'b> {
    let mut names = HashMap::new();
    let mut methods = HashMap::new();
    for b in bridges
        .iter()
        .filter(|b| matches!(b.bridge_type, BridgeType::PyFunction | BridgeType::PyClass))
    {
        names.insert(
            (b.python_module.as_str(), b.python_name.as_str()),
            b.rust_qualified_name.as_str(),
        );
        for m in &b.methods {
            methods.insert(
                (b.python_name.as_str(), m.python_name.as_str()),
                format!("{}::{}", b.rust_qualified_name, m.rust_name),
            );
        }
    }
    Exposed { names, methods }
}

/// Each Python file's imports of a PyO3 module of the tree, as `(the module
/// path written, the PyO3 module it is)`: `fastmath._core` is `_core`.
fn bridged_imports<'d>(
    dependencies: &'d [Dependency],
    modules: &HashSet<&str>,
) -> HashMap<&'d str, Vec<(&'d str, String)>> {
    let mut found: HashMap<&str, Vec<(&str, String)>> = HashMap::new();
    for d in dependencies
        .iter()
        .filter(|d| d.dep_type == DependencyType::Imports && d.source.ends_with(".py"))
    {
        let last = d.target.rsplit('.').next().unwrap_or(&d.target);
        if let Some(module) = modules.get(last) {
            found
                .entry(d.source.as_str())
                .or_default()
                .push((d.target.as_str(), (*module).to_string()));
        }
    }
    found
}

/// The Rust a Python call reaches, where it names an exposed function or
/// class directly (`add`), through the module (`_core.add`,
/// `fastmath._core::add`), or a method of an exposed class on a name built
/// from it (`c.bump` after `c = Counter()`).
fn the_rust_called(
    edge: &CallEdge,
    modules: &[(&str, String)],
    pf: &ParsedFile,
    exposed: &Exposed<'_>,
) -> Option<String> {
    let written = edge
        .wrote
        .as_deref()
        .unwrap_or(&edge.callee)
        .replace("::", ".");
    let (receiver, name) = match written.rsplit_once('.') {
        Some((receiver, name)) => (Some(receiver), name),
        None => (None, written.as_str()),
    };
    for (path, module) in modules {
        let through_the_module =
            receiver.is_none_or(|r| r == *path || r == path.rsplit('.').next().unwrap_or(path));
        if through_the_module {
            if let Some(rust) = exposed.names.get(&(module.as_str(), name)) {
                return Some((*rust).to_string());
            }
        }
    }
    let receiver = receiver?;
    let class = pf
        .facts
        .typed_names
        .iter()
        .filter(|(from, to, bound, _)| {
            bound == receiver && *from <= edge.line_number && edge.line_number <= *to
        })
        .min_by_key(|(from, to, _, _)| to - from)
        .map(|(_, _, _, written)| written.rsplit('.').next().unwrap_or(written).to_string())
        .or_else(|| built_above(&pf.source_text, receiver, edge.line_number))?;
    exposed.methods.get(&(class.as_str(), name)).cloned()
}

/// The class the nearest `name = Class(…)` above a line builds, within forty
/// lines: `c = Counter()` makes `c` a `Counter`.
fn built_above(source: &str, name: &str, line: u32) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    let to = (line as usize).saturating_sub(1).min(lines.len());
    lines[to.saturating_sub(40)..to]
        .iter()
        .rev()
        .find_map(|text| {
            let (target, value) = text.trim().split_once('=')?;
            if target.trim() != name || value.starts_with('=') {
                return None;
            }
            // THE WHOLE VALUE IS ONE CONSTRUCTION: `MuundoAnalyzer(root).analyze()`
            // is what `analyze` returns, not a `MuundoAnalyzer`.
            let value = value.split('#').next().unwrap_or(value).trim();
            let open = value.find('(')?;
            let one_call = value.ends_with(')') && closing(value, open) == Some(value.len() - 1);
            let called = value[..open].trim();
            let class = called.rsplit('.').next().unwrap_or(called);
            (one_call && class.starts_with(|c: char| c.is_ascii_uppercase()))
                .then(|| class.to_string())
        })
}

/// Where the parenthesis opened at `open` closes.
fn closing(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (at, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
}
