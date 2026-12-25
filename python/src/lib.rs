use std::collections::BTreeMap;

use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyFrozenSet, PyList, PyModule, PySet, PyTuple};
use pyo3::IntoPyObjectExt;

use muundo_core as core;

/// `(stage, detail)` for one discovery failure, as handed to Python.
type DiscoveryNote = (String, String);

/// Return shape of `source_files_with_status`: the discovered files, the
/// `(stage, detail)` notes for a walk that errored, the files skipped (each a
/// `SkippedFile` with its reason code), and whether the listing is complete.
/// Named so the signature stays readable — a bare nested tuple-of-vecs is what
/// `clippy::type_complexity` flags.
type SourceFilesWithStatus = (Vec<String>, Vec<DiscoveryNote>, Vec<PySkippedFile>, bool);

/// Recursively convert a `serde_json::Value` into a Python object, preserving
/// structure (nested maps → `dict`, arrays → `list`, primitives → native
/// Python types). This replaces the previous `.to_string()` coercion that
/// flattened metadata into opaque JSON strings.
fn json_to_py(py: Python<'_>, value: &serde_json::Value) -> PyResult<Py<PyAny>> {
    use serde_json::Value;
    match value {
        Value::Null => Ok(py.None()),
        Value::Bool(b) => b.into_py_any(py),
        Value::Number(n) => number_to_py(py, n),
        Value::String(s) => s.as_str().into_py_any(py),
        Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(json_to_py(py, item)?)?;
            }
            Ok(list.into())
        }
        Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_to_py(py, v)?)?;
            }
            Ok(dict.into())
        }
    }
}

/// A JSON number as a Python `int` when it fits `i64` or `u64`, a `float`
/// otherwise, and its text as the last resort.
fn number_to_py(py: Python<'_>, n: &serde_json::Number) -> PyResult<Py<PyAny>> {
    if let Some(i) = n.as_i64() {
        i.into_py_any(py)
    } else if let Some(u) = n.as_u64() {
        u.into_py_any(py)
    } else if let Some(f) = n.as_f64() {
        f.into_py_any(py)
    } else {
        n.to_string().into_py_any(py)
    }
}

/// Convert a metadata map (`BTreeMap<String, serde_json::Value>`) into a
/// Python dict with structured values.
fn metadata_to_py(
    py: Python<'_>,
    metadata: &BTreeMap<String, serde_json::Value>,
) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);
    for (k, v) in metadata {
        dict.set_item(k, json_to_py(py, v)?)?;
    }
    Ok(dict.into())
}

pyo3::create_exception!(muundo, MuundoError, PyException);

/// An engine error as the `MuundoError` Python raises, carrying the engine's
/// message.
fn map_core_error(err: core::Error) -> PyErr {
    MuundoError::new_err(err.to_string())
}

// -----------------------------------------------------------------------------
// PyO3 wrapper types matching Python's EntityInfo / DependencyInfo contracts
// -----------------------------------------------------------------------------

/// Maps to `core::RegexLiteral` — a single regex literal found inside a
/// function body, together with its flags, source line, and origin form.
#[pyclass(name = "RegexLiteral", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyRegexLiteral {
    #[pyo3(get)]
    pub pattern: String,
    #[pyo3(get)]
    pub flags: String,
    #[pyo3(get)]
    pub line: u32,
    /// "literal" | "compile_call" | "new_regexp".
    #[pyo3(get)]
    pub origin: String,
}

impl From<core::RegexLiteral> for PyRegexLiteral {
    /// Copy the literal; `origin` becomes the spelling the JSON report uses.
    fn from(r: core::RegexLiteral) -> Self {
        let origin = serde_json::to_value(&r.origin)
            .ok()
            .and_then(|v| v.as_str().map(|x| x.to_string()))
            .unwrap_or_else(|| format!("{:?}", r.origin).to_lowercase());
        Self {
            pattern: r.pattern,
            flags: r.flags,
            line: r.line,
            origin,
        }
    }
}

/// Maps to `core::LoopSpan` — line range of a single loop construct
/// (for / while / loop). Span covers header + body, 1-indexed
/// inclusive.
#[pyclass(name = "LoopSpan", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyLoopSpan {
    #[pyo3(get)]
    pub start_line: u32,
    #[pyo3(get)]
    pub end_line: u32,
}

impl From<core::LoopSpan> for PyLoopSpan {
    /// Copy the span's first and last line.
    fn from(s: core::LoopSpan) -> Self {
        Self {
            start_line: s.start_line,
            end_line: s.end_line,
        }
    }
}

/// Maps to `core::UseDefChain` (Tranche 3 §M2). One chain per local
/// variable in a function body: first def line + every use line.
#[pyclass(name = "UseDefChain", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyUseDefChain {
    #[pyo3(get)]
    pub variable: String,
    #[pyo3(get)]
    pub def_line: u32,
    #[pyo3(get)]
    pub use_lines: Vec<u32>,
}

impl From<core::UseDefChain> for PyUseDefChain {
    /// Copy the chain: the variable, its definition line and every use.
    fn from(c: core::UseDefChain) -> Self {
        Self {
            variable: c.variable,
            def_line: c.def_line,
            use_lines: c.use_lines,
        }
    }
}

/// Maps to `core::ArgumentFlow` (Tranche 3 §M3 + §M4). Per-call-site:
/// callee, line, `positional` (plain-identifier view), keyword args,
/// and `positional_contained` (§M4 deep-identifier view for each arg).
#[pyclass(name = "ArgumentFlow", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyArgumentFlow {
    #[pyo3(get)]
    pub callee: String,
    #[pyo3(get)]
    pub line: u32,
    /// Each entry is the identifier name passed (str) or None for
    /// complex / literal arguments. Length = call's positional arity.
    #[pyo3(get)]
    pub positional: Vec<Option<String>>,
    /// §M4 — per-arg list of identifiers reached at any depth inside
    /// the argument expression. Parallel-indexed with `positional`.
    /// Empty outer list = extractor didn't wire §M4 for this language;
    /// empty inner list = arg has no identifiers (literal / self-
    /// contained expression). Use to answer "does tainted var X flow
    /// into this arg, even wrapped in an f-string / template literal?"
    #[pyo3(get)]
    pub positional_contained: Vec<Vec<String>>,
    /// Keyword args. Empty when the language has no keyword-arg
    /// concept (JS / TS) or when none of the keyword args are
    /// plain identifiers.
    #[pyo3(get)]
    pub keyword: BTreeMap<String, String>,
}

impl From<core::ArgumentFlow> for PyArgumentFlow {
    /// Copy the call site's argument flow.
    fn from(a: core::ArgumentFlow) -> Self {
        Self {
            callee: a.callee,
            line: a.line,
            positional: a.positional,
            positional_contained: a.positional_contained,
            keyword: a.keyword,
        }
    }
}

/// Maps to `core::BodyFeatures` — per-function intra-body features extracted
/// from the tree-sitter subtree. `None` when the entity is not a function or
/// when the extractor for the language is not wired yet.
#[pyclass(name = "BodyFeatures", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyBodyFeatures {
    #[pyo3(get)]
    pub regex_literals: Vec<PyRegexLiteral>,
    #[pyo3(get)]
    pub loop_count: u32,
    /// Line ranges of every loop statement (for/while/loop) in source
    /// order. Parallel with `loop_count` once the extractor is wired.
    /// Empty list means the extractor has not been wired for this
    /// language (not "no loops").
    #[pyo3(get)]
    pub loop_spans: Vec<PyLoopSpan>,
    /// True when the function is declared `async`. Always `false` for
    /// languages with no language-level async (Go, Java, C, …) or when
    /// the extractor has not been wired.
    #[pyo3(get)]
    pub is_async: bool,
    #[pyo3(get)]
    pub recursive: bool,
    #[pyo3(get)]
    pub numeric_comparisons: u32,
    #[pyo3(get)]
    pub swallowed_exceptions: u32,
    /// Use-def chains for local variables within the function body
    /// (Tranche 3 §M2). Empty for languages whose extractor has not
    /// been wired yet (Go, Rust, Java, …).
    #[pyo3(get)]
    pub use_def_chains: Vec<PyUseDefChain>,
    /// Argument-flow records for call sites in the function body
    /// (Tranche 3 §M3). Empty when the extractor has not been wired.
    #[pyo3(get)]
    pub argument_flows: Vec<PyArgumentFlow>,
    /// Where each declared parameter is READ, one entry per named parameter in
    /// declaration order. The companion of `EntityInfo.parameters`: that says
    /// what the function accepts, this says whether it looked at it. An entry
    /// with no `use_lines` is a parameter the body never reads.
    ///
    /// A member or index access counts as a read — unlike `use_def_chains`,
    /// which keys on the whole path and so has no chain for the receiver.
    #[pyo3(get)]
    pub parameter_uses: Vec<PyUseDefChain>,
}

impl From<core::BodyFeatures> for PyBodyFeatures {
    /// Convert the features, each nested record into its Python class.
    fn from(b: core::BodyFeatures) -> Self {
        Self {
            regex_literals: b
                .regex_literals
                .into_iter()
                .map(PyRegexLiteral::from)
                .collect(),
            loop_count: b.loop_count,
            loop_spans: b.loop_spans.into_iter().map(PyLoopSpan::from).collect(),
            is_async: b.is_async,
            recursive: b.recursive,
            numeric_comparisons: b.numeric_comparisons,
            swallowed_exceptions: b.swallowed_exceptions,
            use_def_chains: b
                .use_def_chains
                .into_iter()
                .map(PyUseDefChain::from)
                .collect(),
            argument_flows: b
                .argument_flows
                .into_iter()
                .map(PyArgumentFlow::from)
                .collect(),
            parameter_uses: b
                .parameter_uses
                .into_iter()
                .map(PyUseDefChain::from)
                .collect(),
        }
    }
}

/// Maps to Python's `EntityInfo` dataclass.
/// Field names match: name, type, file_path, line_number, visibility, metadata.
#[pyclass(name = "EntityInfo", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyEntity {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub qualified_name: String,
    /// Matches Python's `EntityInfo.type` field.
    #[pyo3(get, name = "type")]
    pub entity_type: String,
    #[pyo3(get)]
    pub file_path: String,
    #[pyo3(get)]
    pub line_number: u32,
    #[pyo3(get)]
    pub end_line: Option<u32>,
    #[pyo3(get)]
    pub source_snippet: Option<String>,
    #[pyo3(get)]
    /// Whether this entity carries documentation — a docstring, a doc comment.
    /// `None` when the analysis did not assess it (doc coverage off, or the
    /// file was not read). Never "no" by omission.
    pub documented: Option<bool>,
    /// Why this entity is not production code: `"path"` or `"test_attribute"`.
    /// `None` means production code; every entity is assessed.
    #[pyo3(get)]
    pub non_production: Option<String>,
    #[pyo3(get)]
    pub visibility: String,
    /// Raw structured metadata; exposed to Python via the `metadata` getter
    /// as a dict with nested maps/lists/primitives preserved.
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Per-function body features; `None` when the entity is not a function or
    /// when the language's extractor has not been wired yet (Go, Rust, ...).
    #[pyo3(get)]
    pub body_features: Option<PyBodyFeatures>,
    /// Taint-reachability entry-point classification (Tranche 3 §M1).
    /// Serialised as a snake_case string: `"http_route"`, `"parser"`,
    /// `"cli"`, `"event_handler"`. `None` when the entity is not itself
    /// an entry point (it may still be reachable via the call graph —
    /// check `AnalysisReport.reachable_from_entry` for that).
    #[pyo3(get)]
    pub entry_point: Option<String>,
    /// The function's declared parameters, in source order — what it ACCEPTS,
    /// as opposed to `body_features.argument_flows`, which is what its call
    /// sites PASS. `returns_args` below indexes against this list.
    ///
    /// Empty for a non-callable, and for a language whose extractor does not
    /// fill it: absent means "not recorded", never "takes nothing".
    #[pyo3(get)]
    pub parameters: Vec<String>,
    /// Function-summary (Tranche 3 §M5). EVERY 0-indexed parameter position the
    /// function directly returns (pass-through), sorted and deduplicated.
    /// Consumers use this to propagate taint across call boundaries:
    /// `wrap(user_input)` is tainted iff any returned parameter is.
    #[pyo3(get)]
    pub returns_args: Vec<u32>,
}

#[pymethods]
impl PyEntity {
    /// The entity's metadata as a `dict` of native Python values (nested maps,
    /// lists and scalars), not JSON strings.
    #[getter]
    fn metadata(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        metadata_to_py(py, &self.metadata)
    }
}

impl From<core::Entity> for PyEntity {
    /// Convert the entity; its enum fields become the strings the JSON report carries.
    fn from(e: core::Entity) -> Self {
        let entity_type = serde_json::to_value(&e.entity_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", e.entity_type).to_lowercase());
        let visibility = serde_json::to_value(&e.visibility)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "public".to_string());
        let non_production = e.non_production.and_then(|reason| {
            serde_json::to_value(reason)
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_string()))
        });
        let entry_point = e.entry_point.as_ref().and_then(|ep| {
            serde_json::to_value(ep)
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_string()))
        });
        Self {
            name: e.name,
            qualified_name: e.qualified_name,
            entity_type,
            file_path: e.file_path,
            line_number: e.line_number,
            end_line: e.end_line,
            source_snippet: e.source_snippet,
            documented: e.documented,
            non_production,
            visibility,
            metadata: e.metadata.to_map(),
            body_features: e.body_features.map(PyBodyFeatures::from),
            entry_point,
            parameters: e.parameters,
            returns_args: e.returns_args,
        }
    }
}

/// Maps to Python's `DependencyInfo` dataclass.
/// Field names match: source, target, type, strength.
#[pyclass(name = "DependencyInfo", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyDependency {
    #[pyo3(get)]
    pub source: String,
    #[pyo3(get)]
    pub target: String,
    /// Matches Python's `DependencyInfo.type` field.
    #[pyo3(get, name = "type")]
    pub dep_type: String,
    /// Matches Python's `DependencyInfo.strength`: "strong", "weak", "circular".
    #[pyo3(get)]
    pub strength: String,
    /// The file `target` names, when this analysis found it.
    #[pyo3(get)]
    pub resolved_target: Option<String>,
    /// What became of `target`: `"in_tree"` (and `resolved_target` says which
    /// file), `"unresolved"` (this tree claims the name and nothing answers to
    /// it), or `"outside"` (a package this analysis does not follow). `None`
    /// on an edge that points at an entity rather than a module.
    #[pyo3(get)]
    pub resolution: Option<String>,
    /// The line (1-based) the import statement starts on; `None` on an edge
    /// no statement wrote.
    #[pyo3(get)]
    pub line: Option<u32>,
}

impl From<core::Dependency> for PyDependency {
    /// Convert the edge; its type, strength and resolution become the strings the
    /// JSON report carries.
    fn from(d: core::Dependency) -> Self {
        let dep_type = serde_json::to_value(&d.dep_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", d.dep_type).to_lowercase());
        let strength = serde_json::to_value(&d.strength)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "strong".to_string());
        Self {
            source: d.source,
            target: d.target,
            dep_type,
            strength,
            resolved_target: d.resolved_target,
            resolution: d.resolution.map(|r| r.code().to_string()),
            line: d.line,
        }
    }
}

/// Maps to `core::CallEdge` — one call from `caller` to `callee`, at
/// `line_number` in `file_path`.
#[pyclass(name = "CallEdge", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyCallEdge {
    #[pyo3(get)]
    pub caller: String,
    #[pyo3(get)]
    pub callee: String,
    #[pyo3(get)]
    pub file_path: String,
    #[pyo3(get)]
    pub line_number: u32,
    /// What became of `callee`: `"in_tree"` (it names an entity of this
    /// report), `"outside"` (it arrives through an import this analysis does
    /// not follow), `"unresolved"` (through one that names this tree and is
    /// not answered), or `"undetermined"` (no evidence either way — the common
    /// case, and never to be read as external). `None` on a report from a
    /// build that did not classify.
    #[pyo3(get)]
    pub resolution: Option<String>,
}

impl From<core::CallEdge> for PyCallEdge {
    /// Copy the call edge; its resolution becomes the same token the report
    /// carries.
    fn from(e: core::CallEdge) -> Self {
        Self {
            caller: e.caller,
            callee: e.callee,
            file_path: e.file_path,
            line_number: e.line_number,
            resolution: e.resolution.map(|r| r.code().to_string()),
        }
    }
}

/// A file discovered during the walk but not analyzed (parse failure or
/// containment rejection). Lets Python consumers detect partial analysis.
#[pyclass(name = "SkippedFile", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PySkippedFile {
    #[pyo3(get)]
    pub path: String,
    #[pyo3(get)]
    pub reason: String,
    /// The stable code for that reason (`"containment_escape"`,
    /// `"file_too_large"`, …). `reason` is prose and may be reworded; this is
    /// what a caller compares. `None` only where the engine has no code for a
    /// skip — never a reason to assume the skip was harmless.
    #[pyo3(get)]
    pub reason_code: Option<String>,
}

impl From<core::SkippedFile> for PySkippedFile {
    /// Copy the skip, with its reason code as a string.
    fn from(s: core::SkippedFile) -> Self {
        Self {
            path: s.path,
            reason: s.reason,
            reason_code: s.reason_code.map(|c| c.code().to_string()),
        }
    }
}

/// A configuration file the analysis read: the `tsconfig.json` /
/// `jsconfig.json` that decided how imports resolved, with the digest of the
/// bytes that were used.
///
/// It is an INPUT, not source: no entity, no call edge and no claim is
/// attributed to it. It is here because it changes what the source MEANS —
/// repoint a path alias and every edge that crossed it is different while every
/// source byte is identical, which is what `verify` re-reads these for.
#[pyclass(name = "ConfigInput", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyConfigInput {
    /// Path relative to the analysed root, in the report's one alphabet.
    #[pyo3(get)]
    pub path: String,
    /// BLAKE3 hex digest of the bytes that were consumed.
    #[pyo3(get)]
    pub hash: String,
    /// `"ts_config"`, `"js_config"`, `"extended"`, `"go_mod"`, `"package_json"`
    /// or `"composer_json"` — the same spelling the JSON report carries, so a
    /// consumer that reads one recognises the other.
    #[pyo3(get)]
    pub kind: String,
}

impl From<core::ConfigInput> for PyConfigInput {
    /// Copy the input, with its kind spelled as the JSON report spells it.
    fn from(c: core::ConfigInput) -> Self {
        Self {
            path: c.path,
            hash: c.hash,
            kind: c.kind.code().to_string(),
        }
    }
}

/// How the nearest configuration was decided for one directory of source.
///
/// The other half of `config_inputs`, and the half that makes it mean something
/// a day later: the configs that were read say what the aliases meant, and this
/// says why THOSE were the ones consulted. A `tsconfig.json` that did not exist
/// when the report was made becomes the nearest one for everything under its
/// directory the moment somebody adds it — every alias below resolves
/// elsewhere, with every recorded byte untouched.
#[pyclass(name = "ConfigSelection", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyConfigSelection {
    /// The directory this decision governs, relative to the analysed root.
    /// The empty string is the root itself.
    #[pyo3(get)]
    pub context: String,
    /// The paths examined that held NO directory entry, in the order the walk
    /// asked. A path holding something unusable is not here — it is named in
    /// `partial_analysis` instead.
    #[pyo3(get)]
    pub candidates: Vec<String>,
    /// The configuration that governs this directory, or `None`.
    #[pyo3(get)]
    pub selected: Option<String>,
    /// The decision was reached above the analysed root: this report cannot
    /// name what governs the directory, and verification cannot check it.
    #[pyo3(get)]
    pub decided_outside_root: bool,
}

impl From<core::ConfigSelection> for PyConfigSelection {
    /// Copy the selection record.
    fn from(c: core::ConfigSelection) -> Self {
        Self {
            context: c.context,
            candidates: c.candidates,
            selected: c.selected,
            decided_outside_root: c.decided_outside_root,
        }
    }
}

/// A stage a configured limit prevented from completing. A non-empty
/// `partial_analysis` list on the report means the result is partial.
#[pyclass(name = "PartialAnalysisNote", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyPartialAnalysisNote {
    #[pyo3(get)]
    pub stage: String,
    #[pyo3(get)]
    pub detail: String,
    /// The one file the note is about, when it is about one.
    #[pyo3(get)]
    pub file: Option<String>,
}

impl From<core::PartialAnalysisNote> for PyPartialAnalysisNote {
    /// Copy the note.
    fn from(n: core::PartialAnalysisNote) -> Self {
        Self {
            stage: n.stage,
            detail: n.detail,
            file: n.file,
        }
    }
}

/// Maps to `core::GraphMetrics` — an entity's fan-in, fan-out, cyclomatic
/// complexity and depth.
#[pyclass(name = "GraphMetrics", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyGraphMetrics {
    #[pyo3(get)]
    pub fan_in: u32,
    #[pyo3(get)]
    pub fan_out: u32,
    #[pyo3(get)]
    pub cyclomatic_complexity: u32,
    #[pyo3(get)]
    pub depth: u32,
}

impl From<core::GraphMetrics> for PyGraphMetrics {
    /// Copy the four metrics.
    fn from(m: core::GraphMetrics) -> Self {
        Self {
            fan_in: m.fan_in,
            fan_out: m.fan_out,
            cyclomatic_complexity: m.cyclomatic_complexity,
            depth: m.depth,
        }
    }
}

/// Maps to `core::FragilityScore` — the codebase's fragility score, its level,
/// and the factors behind it.
#[pyclass(name = "FragilityScore", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyFragilityScore {
    #[pyo3(get)]
    pub score: f32,
    #[pyo3(get)]
    pub level: String,
    #[pyo3(get)]
    pub risk_factors: Vec<String>,
}

impl From<core::FragilityScore> for PyFragilityScore {
    /// Convert the score; `level` becomes the string the JSON report carries.
    fn from(f: core::FragilityScore) -> Self {
        let level = serde_json::to_value(&f.level)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", f.level).to_lowercase());
        Self {
            score: f.score,
            level,
            risk_factors: f.risk_factors,
        }
    }
}

/// Borrowing conversion: lets `fragility()` build a `PyFragilityScore` from
/// the cached report without cloning the whole report first.
impl From<&core::FragilityScore> for PyFragilityScore {
    /// Same as the owned conversion, cloning only the risk factors.
    fn from(f: &core::FragilityScore) -> Self {
        let level = serde_json::to_value(&f.level)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", f.level).to_lowercase());
        Self {
            score: f.score,
            level,
            risk_factors: f.risk_factors.clone(),
        }
    }
}

/// Maps to `core::RiskComponents` — the four measurements the risk index
/// combines.
#[pyclass(name = "RiskComponents", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyRiskComponents {
    #[pyo3(get)]
    pub complexity: f32,
    #[pyo3(get)]
    pub coupling: f32,
    #[pyo3(get)]
    pub cycles: f32,
    #[pyo3(get)]
    pub documentation: f32,
}

impl From<&core::RiskComponents> for PyRiskComponents {
    /// Copy the four measurements.
    fn from(c: &core::RiskComponents) -> Self {
        Self {
            complexity: c.complexity,
            coupling: c.coupling,
            cycles: c.cycles,
            documentation: c.documentation,
        }
    }
}

/// The combined risk index. Published beside `fragility`, which keeps its
/// meaning — see `docs/DESIGN-DECISIONS.md`.
#[pyclass(name = "RiskIndex", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyRiskIndex {
    #[pyo3(get)]
    pub score: f32,
    #[pyo3(get)]
    pub level: String,
    /// The four measurements behind `score`, so it can be taken apart.
    #[pyo3(get)]
    pub components: PyRiskComponents,
    #[pyo3(get)]
    pub risk_factors: Vec<String>,
}

impl From<&core::RiskIndex> for PyRiskIndex {
    /// Convert the index; `level` becomes the string the JSON report carries.
    fn from(r: &core::RiskIndex) -> Self {
        let level = serde_json::to_value(&r.level)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", r.level).to_lowercase());
        Self {
            score: r.score,
            level,
            components: PyRiskComponents::from(&r.components),
            risk_factors: r.risk_factors.clone(),
        }
    }
}

/// `doc_coverage` and `risk_index` again, over production code only — the
/// entities whose `non_production` is `None`.
#[pyclass(name = "ProductionScores", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyProductionScores {
    #[pyo3(get)]
    pub entities: u32,
    #[pyo3(get)]
    pub doc_coverage: Option<f32>,
    #[pyo3(get)]
    pub risk_index: Option<PyRiskIndex>,
}

impl From<&core::ProductionScores> for PyProductionScores {
    /// Copy the production-only scores.
    fn from(p: &core::ProductionScores) -> Self {
        Self {
            entities: p.entities,
            doc_coverage: p.doc_coverage,
            risk_index: p.risk_index.as_ref().map(PyRiskIndex::from),
        }
    }
}

/// Maps to `core::Hotspot` — an entity ranked as a hotspot, its score, and the
/// reasons for it.
#[pyclass(name = "Hotspot", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyHotspot {
    #[pyo3(get)]
    pub entity: String,
    #[pyo3(get)]
    pub score: f32,
    #[pyo3(get)]
    pub reasons: Vec<String>,
}

impl From<core::Hotspot> for PyHotspot {
    /// Copy the hotspot.
    fn from(h: core::Hotspot) -> Self {
        Self {
            entity: h.entity,
            score: h.score,
            reasons: h.reasons,
        }
    }
}

/// Borrowing conversion: lets `hotspots()` map over the cached report's
/// hotspots by reference without cloning each `core::Hotspot` first.
impl From<&core::Hotspot> for PyHotspot {
    /// Same as the owned conversion, cloning the name and the reasons.
    fn from(h: &core::Hotspot) -> Self {
        Self {
            entity: h.entity.clone(),
            score: h.score,
            reasons: h.reasons.clone(),
        }
    }
}

/// Maps to a cross-language FFI bridge node.
#[pyclass(name = "BridgeNode", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyBridgeNode {
    #[pyo3(get)]
    pub rust_qualified_name: String,
    #[pyo3(get)]
    pub python_name: String,
    #[pyo3(get)]
    pub python_module: String,
    #[pyo3(get)]
    pub bridge_type: String,
    #[pyo3(get)]
    pub file_path: String,
    #[pyo3(get)]
    pub line_number: u32,
    #[pyo3(get)]
    pub methods: Vec<PyBridgeMethod>,
}

impl From<core::BridgeNode> for PyBridgeNode {
    /// Convert the node and its methods; `bridge_type` becomes the string the JSON
    /// report carries.
    fn from(b: core::BridgeNode) -> Self {
        let bridge_type = serde_json::to_value(&b.bridge_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", b.bridge_type).to_lowercase());
        Self {
            rust_qualified_name: b.rust_qualified_name,
            python_name: b.python_name,
            python_module: b.python_module,
            bridge_type,
            file_path: b.file_path,
            line_number: b.line_number,
            methods: b.methods.into_iter().map(PyBridgeMethod::from).collect(),
        }
    }
}

/// Maps to a single method exposed across the FFI boundary.
#[pyclass(name = "BridgeMethod", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyBridgeMethod {
    #[pyo3(get)]
    pub rust_name: String,
    #[pyo3(get)]
    pub python_name: String,
    #[pyo3(get)]
    pub line_number: u32,
}

impl From<core::BridgeMethod> for PyBridgeMethod {
    /// Copy the bridged method.
    fn from(m: core::BridgeMethod) -> Self {
        Self {
            rust_name: m.rust_name,
            python_name: m.python_name,
            line_number: m.line_number,
        }
    }
}

/// Maps to `core::StateFlowSignals` — exposes the full 7-field signal bundle
/// attached to each state-flow point.
#[pyclass(name = "StateFlowSignals", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyStateFlowSignals {
    #[pyo3(get)]
    pub has_explicit_type: bool,
    #[pyo3(get)]
    pub key_is_string_literal: bool,
    #[pyo3(get)]
    pub inside_typed_framework: bool,
    #[pyo3(get)]
    pub matched_to_counterpart: bool,
    #[pyo3(get)]
    pub escapes_via_any_cast: bool,
    /// "Evidence" or "Inversion".
    #[pyo3(get)]
    pub strategy: String,
    /// "None", "High", "Medium", "Low".
    #[pyo3(get)]
    pub match_tier: String,
}

impl From<core::StateFlowSignals> for PyStateFlowSignals {
    /// Convert the signals; `match_tier` is title-cased (`High`, …) for Python
    /// consumers.
    fn from(s: core::StateFlowSignals) -> Self {
        let strategy = serde_json::to_value(&s.strategy)
            .ok()
            .and_then(|v| v.as_str().map(|x| x.to_string()))
            .unwrap_or_else(|| format!("{:?}", s.strategy));
        // Core serializes MatchTier as snake_case; normalize to TitleCase for Python consumers.
        let raw_tier = serde_json::to_value(s.match_tier)
            .ok()
            .and_then(|v| v.as_str().map(|x| x.to_string()))
            .unwrap_or_else(|| format!("{:?}", s.match_tier));
        let match_tier = match raw_tier.as_str() {
            "none" => "None".to_string(),
            "high" => "High".to_string(),
            "medium" => "Medium".to_string(),
            "low" => "Low".to_string(),
            other => other.to_string(),
        };
        Self {
            has_explicit_type: s.has_explicit_type,
            key_is_string_literal: s.key_is_string_literal,
            inside_typed_framework: s.inside_typed_framework,
            matched_to_counterpart: s.matched_to_counterpart,
            escapes_via_any_cast: s.escapes_via_any_cast,
            strategy,
            match_tier,
        }
    }
}

/// Maps to an HTTP state-flow point.
#[pyclass(name = "StateFlowPoint", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyStateFlowPoint {
    #[pyo3(get)]
    pub flow_type: String,
    #[pyo3(get)]
    pub type_name: String,
    #[pyo3(get)]
    pub file_path: String,
    #[pyo3(get)]
    pub line_number: u32,
    #[pyo3(get)]
    pub enclosing_function: String,
    /// Full 7-field signal bundle; nested to mirror `core::StateFlowPoint.signals`.
    #[pyo3(get)]
    pub signals: PyStateFlowSignals,
}

impl From<core::StateFlowPoint> for PyStateFlowPoint {
    /// Convert the point and its signals; `flow_type` becomes the string the JSON
    /// report carries.
    fn from(s: core::StateFlowPoint) -> Self {
        let flow_type = serde_json::to_value(&s.flow_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("{:?}", s.flow_type).to_lowercase());
        Self {
            flow_type,
            type_name: s.type_name,
            file_path: s.file_path,
            line_number: s.line_number,
            enclosing_function: s.enclosing_function,
            signals: PyStateFlowSignals::from(s.signals),
        }
    }
}

/// Maps to `core::AnalyzerProvenance` — records muundo/tree-sitter/grammar
/// versions and analysis timestamp.
#[pyclass(name = "AnalyzerProvenance", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyAnalyzerProvenance {
    #[pyo3(get)]
    pub muundo_version: String,
    #[pyo3(get)]
    pub tree_sitter_version: String,
    #[pyo3(get)]
    pub grammar_versions: BTreeMap<String, String>,
    #[pyo3(get)]
    pub analyzed_at: String,
    /// The options this analysis ran with, or `None` if the report did not say.
    ///
    /// `None` is a report from before this field existed. It is NOT a set of
    /// defaults: answering "no language filter, call graph on" for a run
    /// nobody described would be inventing the answer.
    #[pyo3(get)]
    pub configuration: Option<PyAnalysisConfiguration>,
    /// The program built on muundo that made the report, or `None`.
    ///
    /// `None` for a report made by `muundo`, `muundo-server`, `muundo-mcp`,
    /// this module or a library call: only a program that links the engine
    /// and names itself records one. Not in the snapshot id.
    #[pyo3(get)]
    pub program: Option<PyProgramIdentity>,
}

/// Maps to `core::ProgramIdentity`: the program that made a report, when it
/// is not `muundo` itself.
#[pyclass(name = "ProgramIdentity", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyProgramIdentity {
    /// What the program is called: `my-analyzer`.
    #[pyo3(get)]
    pub name: String,
    /// Its version.
    #[pyo3(get)]
    pub version: String,
    /// What else the program records about the run, by key; empty when it
    /// records nothing.
    #[pyo3(get)]
    pub details: BTreeMap<String, String>,
}

impl From<core::ProgramIdentity> for PyProgramIdentity {
    /// Copy the identity.
    fn from(p: core::ProgramIdentity) -> Self {
        Self {
            name: p.name,
            version: p.version,
            details: p.details,
        }
    }
}

/// Maps to `AnalysisConfiguration`: what the analysis was actually told to do.
///
/// Without it, `--languages rust` on a Python project and an empty directory
/// produce the same report. The containment root is deliberately absent — it is
/// an absolute path on the analysing machine, which the report exists to keep
/// out.
#[pyclass(name = "AnalysisConfiguration", skip_from_py_object)]
#[derive(Debug, Clone)]
pub struct PyAnalysisConfiguration {
    #[pyo3(get)]
    pub languages: Vec<String>,
    #[pyo3(get)]
    pub include_call_graph: bool,
    #[pyo3(get)]
    pub include_doc_coverage: bool,
    #[pyo3(get)]
    pub ts_stateflow_strategy: String,
    #[pyo3(get)]
    pub plan: String,
    #[pyo3(get)]
    pub max_file_size: u64,
    #[pyo3(get)]
    pub max_total_bytes: u64,
    #[pyo3(get)]
    pub max_file_count: usize,
    #[pyo3(get)]
    pub max_call_text_bytes: u64,
    #[pyo3(get)]
    pub containment_root_supplied: bool,
    #[pyo3(get)]
    pub cross_filesystem: bool,
}

impl From<core::AnalysisConfiguration> for PyAnalysisConfiguration {
    /// Copy the configuration.
    fn from(c: core::AnalysisConfiguration) -> Self {
        Self {
            languages: c.languages,
            include_call_graph: c.include_call_graph,
            include_doc_coverage: c.include_doc_coverage,
            ts_stateflow_strategy: c.ts_stateflow_strategy,
            plan: c.plan,
            max_file_size: c.max_file_size,
            max_total_bytes: c.max_total_bytes,
            max_file_count: c.max_file_count,
            max_call_text_bytes: c.max_call_text_bytes,
            containment_root_supplied: c.containment_root_supplied,
            cross_filesystem: c.cross_filesystem,
        }
    }
}

impl From<core::AnalyzerProvenance> for PyAnalyzerProvenance {
    /// Copy the provenance, converting its configuration and its program
    /// when there is one.
    fn from(p: core::AnalyzerProvenance) -> Self {
        Self {
            muundo_version: p.muundo_version,
            tree_sitter_version: p.tree_sitter_version,
            grammar_versions: p.grammar_versions,
            analyzed_at: p.analyzed_at,
            configuration: p.configuration.map(PyAnalysisConfiguration::from),
            program: p.program.map(PyProgramIdentity::from),
        }
    }
}

/// Per-field memoised Python objects for the large report collections.
///
/// Each cell holds the MASTER materialisation, built on first access and reused
/// thereafter — so the expensive part (walking the core report and constructing
/// the element wrappers) is paid ONCE.
///
/// What a caller observes depends on which accessor is used, and the difference
/// is not cosmetic:
///
/// * the mutable `#[getter]`s (`report.entities`, …) hand back a FRESH mutable
///   container each access, recursively isolated from the master so a caller can
///   mutate the result without corrupting the cache. That copy is O(N) in the
///   collection's size EVERY TIME, and each access returns a DIFFERENT object.
///   (This doc previously claimed later accesses were "a refcount bump returning
///   the SAME object" — true of the master cell, never of what the getter
///   returns.)
/// * the `*_view()` accessors return a deeply-IMMUTABLE snapshot, itself cached,
///   so they are O(1) after the first call and return the SAME object every
///   time. They are the read path to prefer for large reports.
///
/// Cheap scalar getters (strings, single objects) are not cached. Memory note:
/// this retains the Python materialisation of ACCESSED fields on demand (never
/// eagerly, never per-access) alongside the shared `Arc<core>`.
struct ReportCaches {
    entities: PyOnceLock<Py<PyAny>>,
    dependencies: PyOnceLock<Py<PyAny>>,
    call_edges: PyOnceLock<Py<PyAny>>,
    metrics_by_entity: PyOnceLock<Py<PyAny>>,
    hotspots: PyOnceLock<Py<PyAny>>,
    bridge_nodes: PyOnceLock<Py<PyAny>>,
    state_flow_points: PyOnceLock<Py<PyAny>>,
    advisory_points: PyOnceLock<Py<PyAny>>,
    metadata: PyOnceLock<Py<PyAny>>,
    file_hashes: PyOnceLock<Py<PyAny>>,
    reachable_from_entry: PyOnceLock<Py<PyAny>>,
    module_use_def_chains: PyOnceLock<Py<PyAny>>,
    skipped_files: PyOnceLock<Py<PyAny>>,
    partial_analysis: PyOnceLock<Py<PyAny>>,
    config_inputs: PyOnceLock<Py<PyAny>>,
    config_selections: PyOnceLock<Py<PyAny>>,
    module_selections: PyOnceLock<Py<PyAny>>,
    composer_selections: PyOnceLock<Py<PyAny>>,
    dependency_cycles: PyOnceLock<Py<PyAny>>,
}

// `Default` is written out rather than derived: `PyOnceLock<T>` DERIVES
// `Default`, so it only has one when `T: Default` — and `Py<PyAny>` has none
// (there is no meaningful "default Python object"). The empty cell is what we
// want anyway, and `PyOnceLock::new()` is `const`.
impl Default for ReportCaches {
    /// Every cell empty: nothing is materialised until it is first read.
    fn default() -> Self {
        Self {
            entities: PyOnceLock::new(),
            dependencies: PyOnceLock::new(),
            call_edges: PyOnceLock::new(),
            metrics_by_entity: PyOnceLock::new(),
            hotspots: PyOnceLock::new(),
            bridge_nodes: PyOnceLock::new(),
            state_flow_points: PyOnceLock::new(),
            advisory_points: PyOnceLock::new(),
            metadata: PyOnceLock::new(),
            file_hashes: PyOnceLock::new(),
            reachable_from_entry: PyOnceLock::new(),
            module_use_def_chains: PyOnceLock::new(),
            skipped_files: PyOnceLock::new(),
            partial_analysis: PyOnceLock::new(),
            config_inputs: PyOnceLock::new(),
            config_selections: PyOnceLock::new(),
            module_selections: PyOnceLock::new(),
            composer_selections: PyOnceLock::new(),
            dependency_cycles: PyOnceLock::new(),
        }
    }
}

/// Recursively copy every MUTABLE native container so the returned object is a
/// fully isolated `list` / `dict` / `set`: a caller cannot mutate the outer
/// container OR any nested one (an inner metadata list, a `module_use_def_chains`
/// value list, …) and corrupt the cached master or another reader's view.
///
/// Only mutable containers are rebuilt; immutable scalars (`int`, `str`, `bool`,
/// `None`, …) and read-only PyO3 model objects (`PyEntity`, `PyUseDefChain`, …)
/// are REUSED, not copied — so the expensive converted elements are still shared
/// from the cache. `set` elements are hashable (immutable), so a fresh set sharing
/// them is already isolated.
fn isolate_containers<'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Ok(list) = obj.cast::<PyList>() {
        let items = list
            .iter()
            .map(|e| isolate_containers(py, &e))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(PyList::new(py, items)?.into_any())
    } else if let Ok(dict) = obj.cast::<PyDict>() {
        let out = PyDict::new(py);
        for (k, v) in dict.iter() {
            // Keys are hashable/immutable; only values can be mutable containers.
            out.set_item(k, isolate_containers(py, &v)?)?;
        }
        Ok(out.into_any())
    } else if let Ok(set) = obj.cast::<PySet>() {
        Ok(PySet::new(py, set.iter())?.into_any())
    } else {
        // Scalar or read-only model object → reuse (shared from the cache).
        Ok(obj.clone())
    }
}

/// Cache the MASTER converted container once (via `build`, on first access), then
/// return a fresh, RECURSIVELY-isolated copy of it on every call. This keeps the
/// public Python contract intact (native `list`/`dict`/`set`), never rebuilds the
/// expensive element/value objects (they are reused from the cached master), and
/// isolates the caller at EVERY nesting level: mutating the returned container —
/// or any nested container within it — cannot corrupt the cache or another
/// reader's view. The master itself is never handed out, so it stays pristine.
fn cached_pyobj<'py>(
    cell: &PyOnceLock<Py<PyAny>>,
    py: Python<'py>,
    build: impl FnOnce() -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let master = cell.get_or_try_init(py, || Ok::<_, PyErr>(build()?.unbind()))?;
    Ok(isolate_containers(py, master.bind(py))?.unbind())
}

/// Recursively convert a container to a DEEPLY IMMUTABLE view: list → tuple,
/// set → frozenset, dict → read-only `types.MappingProxyType` (over a dict whose
/// values are themselves frozen). Read-only element objects and scalars pass
/// through. An immutable view is safe to CACHE and share, so the `*_view()`
/// getters can return the same object on every call (constant-time), unlike the
/// copying getters which must isolate a fresh mutable container each time.
fn freeze_immutable<'py>(py: Python<'py>, obj: Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if let Ok(list) = obj.cast::<PyList>() {
        let items = list
            .iter()
            .map(|e| freeze_immutable(py, e))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(PyTuple::new(py, items)?.into_any())
    } else if let Ok(set) = obj.cast::<PySet>() {
        Ok(PyFrozenSet::new(py, set.iter())?.into_any())
    } else if let Ok(dict) = obj.cast::<PyDict>() {
        let out = PyDict::new(py);
        for (k, v) in dict.iter() {
            out.set_item(k, freeze_immutable(py, v)?)?;
        }
        Ok(py
            .import("types")?
            .getattr("MappingProxyType")?
            .call1((out,))?)
    } else {
        Ok(obj)
    }
}

/// Build the immutable view DERIVED FROM the already-cached MUTABLE MASTER
/// container: `master_cell` holds the shared container of model wrappers (the
/// same one the copying getter isolates from), built once via `build`; the
/// view is `freeze_immutable` over THAT master, so it only swaps the container
/// shells (list→tuple, dict→MappingProxyType) and REUSES every element/value
/// object. The previous version rebuilt an INDEPENDENT set of wrappers into
/// the view cache, doubling every model object of a large report. Cached, so
/// later calls are an O(1) refcount bump.
fn cached_view_from_master<'py>(
    master_cell: &PyOnceLock<Py<PyAny>>,
    view_cell: &PyOnceLock<Py<PyAny>>,
    py: Python<'py>,
    build: impl FnOnce() -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Py<PyAny>> {
    let master = master_cell.get_or_try_init(py, || Ok::<_, PyErr>(build()?.unbind()))?;
    view_cell
        .get_or_try_init(py, || {
            Ok::<_, PyErr>(freeze_immutable(py, master.bind(py).clone())?.unbind())
        })
        .map(|o| o.clone_ref(py))
}

/// Maps to Python's `ArchitectureContext`-compatible analysis report.
///
/// Holds a single refcounted `Arc<core::AnalysisReport>` shared with the
/// owning `MuundoAnalyzer` cache — the report data is stored EXACTLY ONCE.
/// Previously this wrapper eagerly deep-cloned every leaf collection into
/// Python-owned Vecs, so an analyzer that had run `analyze()` retained the
/// whole report TWICE (the core report for `to_json`/`fragility`/`hotspots`
/// plus this full Python copy). Now each `#[getter]` projects lazily from the
/// shared `Arc` on access; attribute access from Python is unchanged.
#[pyclass(name = "AnalysisReport")]
pub struct PyAnalysisReport {
    inner: std::sync::Arc<core::AnalysisReport>,
    caches: ReportCaches,
    /// Separate cache for the opt-in immutable `*_view()` getters.
    view_caches: ReportCaches,
}

#[pymethods]
impl PyAnalysisReport {
    /// Name of the analysed repository.
    #[getter]
    fn repository_name(&self) -> String {
        self.inner.repository_name.clone()
    }
    /// Schema version the report was written under.
    #[getter]
    fn version(&self) -> String {
        self.inner.version.clone()
    }
    /// When the report was extracted, as the report's timestamp string.
    #[getter]
    fn extracted_at(&self) -> String {
        self.inner.extracted_at.clone()
    }
    /// Every entity found, as a new `list` on each access; `entities_view()` is the
    /// cached read-only form.
    #[getter]
    fn entities(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.entities, py, || {
            Ok(
                PyList::new(py, self.inner.entities.iter().cloned().map(PyEntity::from))?
                    .into_any(),
            )
        })
    }

    // ---- IMMUTABLE views: the PREFERRED read path for large collections -----
    //
    // Each `*_view()` returns a deeply-immutable snapshot (tuple / frozenset /
    // read-only mapping) built ONCE and reused on every call: O(1) to obtain and
    // the SAME object each time.
    //
    // The mutable `#[getter]`s remain for API compatibility, but they are NOT
    // constant-time — each access recursively copies the collection so the
    // caller may mutate it safely, which is O(N) per access. Prefer a view
    // whenever the result is only read; reach for the getter only when the
    // returned container really must be mutable.
    //
    // Every large collection has a view; scalars and single objects do not need
    // one.

    /// Immutable, cached tuple view of `entities` (constant-time to obtain).
    fn entities_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.entities,
            &self.view_caches.entities,
            py,
            || {
                Ok(
                    PyList::new(py, self.inner.entities.iter().cloned().map(PyEntity::from))?
                        .into_any(),
                )
            },
        )
    }
    /// Immutable, cached tuple view of `dependencies` (constant-time to obtain).
    fn dependencies_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.dependencies,
            &self.view_caches.dependencies,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .dependencies
                        .iter()
                        .cloned()
                        .map(PyDependency::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `call_edges` (constant-time to obtain).
    fn call_edges_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.call_edges,
            &self.view_caches.call_edges,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner.call_edges.iter().cloned().map(PyCallEdge::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached read-only mapping view of `metrics_by_entity`.
    fn metrics_by_entity_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.metrics_by_entity,
            &self.view_caches.metrics_by_entity,
            py,
            || {
                let d = PyDict::new(py);
                for (k, v) in &self.inner.metrics_by_entity {
                    d.set_item(k, PyGraphMetrics::from(v.clone()))?;
                }
                Ok(d.into_any())
            },
        )
    }
    /// Immutable, cached read-only mapping view of `module_use_def_chains`.
    fn module_use_def_chains_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.module_use_def_chains,
            &self.view_caches.module_use_def_chains,
            py,
            || {
                let d = PyDict::new(py);
                for (path, chains) in &self.inner.module_use_def_chains {
                    let list = PyList::new(py, chains.iter().cloned().map(PyUseDefChain::from))?;
                    d.set_item(path, list)?;
                }
                Ok(d.into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `hotspots`.
    fn hotspots_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.hotspots,
            &self.view_caches.hotspots,
            py,
            || Ok(PyList::new(py, self.inner.hotspots.iter().map(PyHotspot::from))?.into_any()),
        )
    }
    /// Immutable, cached tuple view of `bridge_nodes`.
    fn bridge_nodes_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.bridge_nodes,
            &self.view_caches.bridge_nodes,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .bridge_nodes
                        .iter()
                        .cloned()
                        .map(PyBridgeNode::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `state_flow_points`.
    fn state_flow_points_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.state_flow_points,
            &self.view_caches.state_flow_points,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .state_flow_points
                        .iter()
                        .cloned()
                        .map(PyStateFlowPoint::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `advisory_points`.
    fn advisory_points_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.advisory_points,
            &self.view_caches.advisory_points,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .advisory_points
                        .iter()
                        .cloned()
                        .map(PyStateFlowPoint::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached read-only mapping view of `metadata`.
    fn metadata_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.metadata,
            &self.view_caches.metadata,
            py,
            || {
                Ok(metadata_to_py(py, &self.inner.metadata)?
                    .into_bound(py)
                    .into_any())
            },
        )
    }
    /// Immutable, cached read-only mapping view of `file_hashes`.
    fn file_hashes_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.file_hashes,
            &self.view_caches.file_hashes,
            py,
            || {
                let d = PyDict::new(py);
                for (k, v) in &self.inner.file_hashes {
                    d.set_item(k, v)?;
                }
                Ok(d.into_any())
            },
        )
    }
    /// Immutable, cached frozenset view of `reachable_from_entry`.
    fn reachable_from_entry_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.reachable_from_entry,
            &self.view_caches.reachable_from_entry,
            py,
            || Ok(PySet::new(py, self.inner.reachable_from_entry.iter())?.into_any()),
        )
    }
    /// Immutable, cached tuple view of `skipped_files`.
    fn skipped_files_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.skipped_files,
            &self.view_caches.skipped_files,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .skipped_files
                        .iter()
                        .cloned()
                        .map(PySkippedFile::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `config_inputs`.
    fn config_inputs_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.config_inputs,
            &self.view_caches.config_inputs,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .config_inputs
                        .iter()
                        .cloned()
                        .map(PyConfigInput::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `config_selections`.
    fn config_selections_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.config_selections,
            &self.view_caches.config_selections,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .config_selections
                        .iter()
                        .cloned()
                        .map(PyConfigSelection::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `module_selections`.
    fn module_selections_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.module_selections,
            &self.view_caches.module_selections,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .module_selections
                        .iter()
                        .cloned()
                        .map(PyConfigSelection::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `composer_selections`.
    fn composer_selections_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.composer_selections,
            &self.view_caches.composer_selections,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .composer_selections
                        .iter()
                        .cloned()
                        .map(PyConfigSelection::from),
                )?
                .into_any())
            },
        )
    }
    /// Immutable, cached tuple view of `partial_analysis`.
    fn partial_analysis_view(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_view_from_master(
            &self.caches.partial_analysis,
            &self.view_caches.partial_analysis,
            py,
            || {
                Ok(PyList::new(
                    py,
                    self.inner
                        .partial_analysis
                        .iter()
                        .cloned()
                        .map(PyPartialAnalysisNote::from),
                )?
                .into_any())
            },
        )
    }
    /// Every dependency edge, as a new `list` on each access; `dependencies_view()`
    /// is the cached read-only form.
    #[getter]
    fn dependencies(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.dependencies, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .dependencies
                    .iter()
                    .cloned()
                    .map(PyDependency::from),
            )?
            .into_any())
        })
    }
    /// Every call edge, as a new `list` on each access; `call_edges_view()` is the
    /// cached read-only form.
    #[getter]
    fn call_edges(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.call_edges, py, || {
            Ok(PyList::new(
                py,
                self.inner.call_edges.iter().cloned().map(PyCallEdge::from),
            )?
            .into_any())
        })
    }
    /// Metrics per entity, keyed by qualified name, as a new `dict` on each access;
    /// `metrics_by_entity_view()` is the cached read-only form.
    #[getter]
    fn metrics_by_entity(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.metrics_by_entity, py, || {
            let d = PyDict::new(py);
            for (k, v) in &self.inner.metrics_by_entity {
                d.set_item(k, PyGraphMetrics::from(v.clone()))?;
            }
            Ok(d.into_any())
        })
    }
    /// The codebase's fragility score.
    #[getter]
    fn fragility(&self) -> PyFragilityScore {
        PyFragilityScore::from(&self.inner.fragility)
    }
    /// `None` when the analysis did not measure complexity or documentation —
    /// the `fragility` fast plan skips the first, and the second can be off.
    #[getter]
    fn risk_index(&self) -> Option<PyRiskIndex> {
        self.inner.risk_index.as_ref().map(PyRiskIndex::from)
    }
    /// `doc_coverage` and `risk_index` over production code only. `None` on a
    /// report with no analysis behind it.
    #[getter]
    fn production(&self) -> Option<PyProductionScores> {
        self.inner.production.as_ref().map(PyProductionScores::from)
    }
    /// Every hotspot, as a new `list` on each access; `hotspots_view()` is the
    /// cached read-only form.
    #[getter]
    fn hotspots(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.hotspots, py, || {
            Ok(PyList::new(py, self.inner.hotspots.iter().map(PyHotspot::from))?.into_any())
        })
    }
    /// Every FFI bridge node, as a new `list` on each access; `bridge_nodes_view()`
    /// is the cached read-only form.
    #[getter]
    fn bridge_nodes(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.bridge_nodes, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .bridge_nodes
                    .iter()
                    .cloned()
                    .map(PyBridgeNode::from),
            )?
            .into_any())
        })
    }
    /// Every HTTP state-flow point, as a new `list` on each access;
    /// `state_flow_points_view()` is the cached read-only form.
    #[getter]
    fn state_flow_points(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.state_flow_points, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .state_flow_points
                    .iter()
                    .cloned()
                    .map(PyStateFlowPoint::from),
            )?
            .into_any())
        })
    }
    /// Advisory state-flow points (Inversion strategy + Evidence tier-Low).
    /// Heuristic findings that never contribute to the main dep graph.
    #[getter]
    fn advisory_points(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.advisory_points, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .advisory_points
                    .iter()
                    .cloned()
                    .map(PyStateFlowPoint::from),
            )?
            .into_any())
        })
    }
    /// Raw structured metadata as a dict with nested maps/lists/primitives.
    #[getter]
    fn metadata(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.metadata, py, || {
            Ok(metadata_to_py(py, &self.inner.metadata)?
                .into_bound(py)
                .into_any())
        })
    }
    /// BLAKE3 hex digests of source files (keyed by file path).
    #[getter]
    fn file_hashes(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.file_hashes, py, || {
            let d = PyDict::new(py);
            for (k, v) in &self.inner.file_hashes {
                d.set_item(k, v)?;
            }
            Ok(d.into_any())
        })
    }
    /// Provenance metadata block.
    #[getter]
    fn provenance(&self) -> PyAnalyzerProvenance {
        PyAnalyzerProvenance::from(self.inner.analyzer_provenance.clone())
    }
    /// Set of entity qualified names reachable from any entry point via the
    /// call graph (Tranche 3 §M1). Empty on pre-M1 reports — consumers should
    /// treat emptiness as "unknown", not "no reachability".
    #[getter]
    fn reachable_from_entry(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.reachable_from_entry, py, || {
            Ok(PySet::new(py, self.inner.reachable_from_entry.iter())?.into_any())
        })
    }
    /// Module-scope use-def chains (Tranche 3 §M7): file path → top-level
    /// variable chains. Use-lines may cross function-body boundaries.
    #[getter]
    fn module_use_def_chains(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.module_use_def_chains, py, || {
            let d = PyDict::new(py);
            for (path, chains) in &self.inner.module_use_def_chains {
                let list = PyList::new(py, chains.iter().cloned().map(PyUseDefChain::from))?;
                d.set_item(path, list)?;
            }
            Ok(d.into_any())
        })
    }
    /// Whether every file was read and every stage ran to completion.
    ///
    /// TWO fields say a report is partial. `partial_analysis` names a stage
    /// that stopped early on files that were read; `skipped_files` names whole
    /// files that were never read — no entity, no call edge, no hash. Checking
    /// one and not the other is how a report that dropped a file it could not
    /// decode reads as complete, so the invariant is here and not in your code.
    ///
    /// ```python
    /// if not report.is_complete:
    ///     print("incomplete:", report.skipped_files, report.partial_analysis)
    /// ```
    #[getter]
    fn is_complete(&self) -> bool {
        self.inner.is_complete()
    }
    /// The same answer for a program: `{"state": "complete" | "incomplete",
    /// "skipped_files": {code: count}, "partial_analysis": {stage: count}}`,
    /// derived from the two lists.
    #[getter]
    fn completeness(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let summary = muundo_core::models::Completeness::of(
            &self.inner.skipped_files,
            &self.inner.partial_analysis,
        );
        let value = serde_json::to_value(summary)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        json_to_py(py, &value)
    }
    /// Files discovered but not analyzed (parse failure / containment
    /// rejection). Non-empty means whole files are missing from every count.
    #[getter]
    fn skipped_files(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.skipped_files, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .skipped_files
                    .iter()
                    .cloned()
                    .map(PySkippedFile::from),
            )?
            .into_any())
        })
    }
    /// The configuration that decided how imports resolved — the
    /// `tsconfig.json` / `jsconfig.json` files that were read, each with its
    /// own hash.
    ///
    /// Empty means none was read, not that none exists: one the read limits
    /// refused, or one above the analysed root, is named in `partial_analysis`
    /// instead. The places the walk looked and found nothing are in the JSON
    /// report's `config_absences`.
    #[getter]
    fn config_inputs(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.config_inputs, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .config_inputs
                    .iter()
                    .cloned()
                    .map(PyConfigInput::from),
            )?
            .into_any())
        })
    }
    /// Share of assessed entities that carry documentation, `0.0`–`1.0`.
    /// `None` when nothing was assessed — the analysis ran with doc coverage
    /// off, or there was nothing to assess. Absent is not zero.
    #[getter]
    fn doc_coverage(&self) -> Option<f32> {
        self.inner.doc_coverage
    }
    /// Import cycles between files, each the files that form one. The count
    /// used to be the only thing said about them.
    #[getter]
    fn dependency_cycles(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.dependency_cycles, py, || {
            let out = PyList::empty(py);
            for cycle in &self.inner.dependency_cycles {
                out.append(PyList::new(py, cycle.iter())?)?;
            }
            Ok(out.into_any())
        })
    }
    /// How the nearest configuration was decided, one record per directory of
    /// TypeScript/JavaScript source: the places that held nothing, and the file
    /// that won.
    ///
    /// This is what makes `config_inputs` mean something later. `verify` checks
    /// both halves — the files that were read are unchanged, and the places
    /// that were empty are still empty — because a configuration added since
    /// changes what every alias under it resolves to while leaving every
    /// recorded byte untouched.
    #[getter]
    fn config_selections(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.config_selections, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .config_selections
                    .iter()
                    .cloned()
                    .map(PyConfigSelection::from),
            )?
            .into_any())
        })
    }
    /// The walk to the `go.mod` that governs each directory of Go source:
    /// the same record as `config_selections`, with `go.mod` its only
    /// candidate. `verify` re-checks both halves, because a `go.mod` dropped
    /// into a package makes it a module of its own and re-points every import
    /// of it. Empty for a tree with no Go.
    #[getter]
    fn module_selections(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.module_selections, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .module_selections
                    .iter()
                    .cloned()
                    .map(PyConfigSelection::from),
            )?
            .into_any())
        })
    }
    /// The walk to the `composer.json` that governs each directory of PHP
    /// source, the same record with `composer.json` its only candidate: its
    /// `autoload` map says which file holds a class. Empty for a tree with no
    /// PHP.
    #[getter]
    fn composer_selections(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.composer_selections, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .composer_selections
                    .iter()
                    .cloned()
                    .map(PyConfigSelection::from),
            )?
            .into_any())
        })
    }
    /// The report as JSON — the document `verify`, `diff` and the command
    /// line read. Serialised with the GIL released.
    fn to_json(&self, py: Python<'_>) -> PyResult<String> {
        let inner = std::sync::Arc::clone(&self.inner);
        py.detach(|| serde_json::to_string(inner.as_ref()))
            .map_err(|e| MuundoError::new_err(e.to_string()))
    }
    /// Analysis stages a configured limit prevented from completing on files
    /// that WERE read. Empty here does not mean the report is complete: a file
    /// that could not be read at all is in `skipped_files` instead. Use
    /// `is_complete`.
    #[getter]
    fn partial_analysis(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        cached_pyobj(&self.caches.partial_analysis, py, || {
            Ok(PyList::new(
                py,
                self.inner
                    .partial_analysis
                    .iter()
                    .cloned()
                    .map(PyPartialAnalysisNote::from),
            )?
            .into_any())
        })
    }
}

/// Wrap a shared `Arc<core::AnalysisReport>` — no data copy, just a refcount
/// bump. The analyzer's cache and this Python wrapper then point at the SAME
/// underlying report allocation.
impl From<std::sync::Arc<core::AnalysisReport>> for PyAnalysisReport {
    /// Share `inner` without copying it; both caches start empty.
    fn from(inner: std::sync::Arc<core::AnalysisReport>) -> Self {
        Self {
            inner,
            caches: ReportCaches::default(),
            view_caches: ReportCaches::default(),
        }
    }
}

// -----------------------------------------------------------------------------
// Main analyzer class
// -----------------------------------------------------------------------------

/// The form a full report of this binding is kept in between analyses.
const KEPT_FORM: &str = "python-report-json";

/// Python-facing analyzer handle.
///
/// The analysis is expensive (full tree-sitter parse of every source file),
/// so the report is computed lazily on the first method call and cached
/// for the lifetime of the instance. Callers that need a fresh analysis
/// should construct a new `MuundoAnalyzer`. `options` is set at
/// construction and never mutated, so cache invalidation is trivial: tied
/// to the instance itself. Between instances, analyses go through the
/// parse cache unless `cache=False`; see `new`.
#[pyclass(name = "MuundoAnalyzer")]
pub struct PyMuundoAnalyzer {
    options: core::AnalyzeOptions,
    /// Whether analyses go through the parse cache; see `new`.
    cache: bool,
    /// The computed report, stored behind an `Arc` so the Python-facing
    /// `AnalysisReport` wrapper can share the SAME allocation instead of
    /// deep-cloning a second full copy (see `PyAnalysisReport`).
    cached_report: std::sync::OnceLock<std::sync::Arc<core::AnalysisReport>>,
    /// The FRAGILITY-plan report, cached SEPARATELY from the full one. The fast
    /// plan skips call edges, state-flow, per-entity metrics, hotspots and
    /// reachability, so its report is intentionally PARTIAL — it must never
    /// populate `cached_report`, or a later `analyze()` would return an
    /// incomplete document. A prior `fragility_fast()` and a later `analyze()`
    /// each run their own plan into their own cache.
    cached_fragility: std::sync::OnceLock<std::sync::Arc<core::AnalysisReport>>,
    /// The plan the fast path ACTUALLY ran under, recorded where the analysis
    /// is launched rather than derived from the report — the report carries no
    /// plan, and adding one would change the serialized contract every
    /// generated SDK reads. This is what `cache_info()` reports, and it is the
    /// only thing that can tell a full pipeline wearing the fast path's name
    /// from the real one.
    fragility_plan_used: std::sync::OnceLock<&'static str>,
    /// The built Python report, memoised as a refcounted `Py` handle. The
    /// borrowing `From<&core::AnalysisReport>` still deep-clones every leaf
    /// collection (entities, deps, edges, metrics …) into Python-owned Vecs;
    /// doing that on EVERY `analyze()` call was O(N) per call. Since the wrapper
    /// is get-only (immutable from Python), the first build is shared and every
    /// later call just bumps the refcount (`clone_ref`) instead of rebuilding.
    cached_py_report: std::sync::OnceLock<Py<PyAnalysisReport>>,
    /// Serialises the one-time initialisation so concurrent first-callers do
    /// NOT each run a full `core::analyze()`. `OnceLock` alone only makes the
    /// stored value unique, not the (expensive) computation — every racing
    /// thread would still analyse the whole codebase before one `set()` wins.
    init_lock: std::sync::Mutex<()>,
}

impl PyMuundoAnalyzer {
    /// Compute the analysis exactly once per instance and return a reference
    /// to the cached `AnalysisReport`. All Python-facing methods go through
    /// this helper so repeated calls do not re-parse the codebase.
    ///
    /// The heavy `core::analyze()` (codebase walk + tree-sitter parsing) runs
    /// with the GIL RELEASED via `py.detach`, so when Python offloads this
    /// call to a worker thread (`asyncio.to_thread`) the event loop and other
    /// Python threads keep making progress during the scan instead of being
    /// blocked on the held GIL.
    ///
    /// Returns a cheap `Arc` clone (a refcount bump, not a data copy) so callers
    /// — including the `AnalysisReport` wrapper — share the one report allocation.
    fn cached_report(&self, py: Python<'_>) -> PyResult<std::sync::Arc<core::AnalysisReport>> {
        self.cached_report_with_plan(py, core::AnalysisPlan::Full, false)
    }

    /// The fragility fast path: run (and cache) a FRAGILITY-plan report in the
    /// separate `cached_fragility` slot, never touching the full-report cache.
    fn cached_fragility_report(
        &self,
        py: Python<'_>,
    ) -> PyResult<std::sync::Arc<core::AnalysisReport>> {
        self.cached_report_with_plan(py, core::AnalysisPlan::Fragility, true)
    }

    /// Run and cache a report under `plan`, in the fast or full cache slot.
    /// The two slots are independent, so the intentionally-partial fragility
    /// report can never satisfy a full `analyze()`.
    fn cached_report_with_plan(
        &self,
        py: Python<'_>,
        plan: core::AnalysisPlan,
        fast: bool,
    ) -> PyResult<std::sync::Arc<core::AnalysisReport>> {
        let slot = if fast {
            &self.cached_fragility
        } else {
            &self.cached_report
        };
        if let Some(r) = slot.get() {
            return Ok(r.clone());
        }
        // Single-flight: run the whole critical section (acquire the init lock,
        // re-check, analyse, store) with the GIL RELEASED, so exactly one thread
        // computes `core::analyze()` while concurrent first-callers block on the
        // lock and then observe the cached result. The entire section is inside
        // `py.detach` for two reasons: (1) a thread waiting on the mutex must not
        // hold the GIL, or it would deadlock the thread that released the GIL to
        // analyse and now needs it back; (2) the `MutexGuard` is `!Send`, so it
        // must be created AND dropped inside the closure, never crossing the
        // detach boundary. The core error (Send) is returned and mapped to a
        // PyErr OUTSIDE the closure, where the GIL is held again.
        let outcome: Result<(), core::Error> = py.detach(|| {
            let _guard = self
                .init_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Re-check under the lock: another thread may have populated the
            // cache while we waited.
            if slot.get().is_none() {
                // `plan` is what makes the fast path fast. Drop it and
                // `..self.options` supplies the default — Full — so
                // `fragility()` would silently run the whole pipeline: same
                // verdict, same caching, only the cost changes. `cache_info()`
                // is what makes that visible, and its test is what catches it.
                let opts = core::AnalyzeOptions {
                    plan,
                    ..self.options.clone()
                };
                let report = core::analyze_reusing(
                    &opts,
                    &core::CancellationToken::new(),
                    self.cache.then(core::ParseCache::shared).flatten(),
                    KEPT_FORM,
                )?;
                // First (and only) writer wins; a redundant set can't happen
                // because we hold `init_lock`.
                let _ = slot.set(report);
                // AFTER the report exists, never before. Recorded on the way in,
                // a failed analysis left a plan behind with no report to go with
                // it, and `cache_info()` then reported which plan had run for an
                // analysis that produced nothing.
                if fast {
                    let _ = self.fragility_plan_used.set(match opts.plan {
                        core::AnalysisPlan::Fragility => "fragility",
                        core::AnalysisPlan::Full => "full",
                    });
                }
            }
            Ok(())
        });
        // A failed analysis is NOT cached (the OnceLock stays empty) — a later
        // call retries, which is the right policy for transient I/O failures.
        outcome.map_err(map_core_error)?;
        Ok(slot
            .get()
            .expect("OnceLock populated under init_lock above")
            .clone())
    }
}

#[pymethods]
impl PyMuundoAnalyzer {
    #[pyo3(signature = (
        root,
        languages = vec![],
        ts_stateflow_strategy = None,
        max_total_bytes = None,
        max_file_count = None,
        max_file_size = None,
        include_doc_coverage = None,
        max_call_text_bytes = None,
        cache = true,
    ))]
    /// Configure an analyzer for `root`. Nothing is analysed until a method needs
    /// the report; an unknown `ts_stateflow_strategy` raises `ValueError`.
    ///
    /// `cache` (on by default) keeps, between analyses, what each file says
    /// about itself and what each call was resolved to, where the command
    /// line keeps them; and a full report whose every input is unchanged —
    /// every file of the tree byte for byte, every configuration it read — is
    /// given again rather than analysed. The report is the one a fresh
    /// analysis gives, but for the time it was made. `cache=False` analyses
    /// from nothing.
    #[new]
    #[allow(clippy::too_many_arguments)]
    fn new(
        root: &str,
        languages: Vec<String>,
        ts_stateflow_strategy: Option<String>,
        max_total_bytes: Option<u64>,
        max_file_count: Option<usize>,
        max_file_size: Option<u64>,
        // The pass every other surface can turn off. Hardcoded to `true` here,
        // so a Python caller could not say "do not assess documentation" — and
        // with the verdict now published per entity, the difference between
        // "undocumented" and "not looked at" is one this caller has to be able
        // to make.
        include_doc_coverage: Option<bool>,
        // Per file, a soft limit: a file that reaches it is read in part and
        // says so in `partial_analysis`.
        max_call_text_bytes: Option<u64>,
        cache: bool,
    ) -> PyResult<Self> {
        // Reject an unknown strategy with ValueError instead of silently
        // defaulting to Evidence (shared parser, same contract as CLI/HTTP).
        let ts_strat = core::TsStateflowStrategy::parse_opt(ts_stateflow_strategy.as_deref())
            .map_err(PyValueError::new_err)?;
        Ok(Self {
            options: core::AnalyzeOptions {
                root: std::path::PathBuf::from(root),
                languages,
                include_call_graph: true,
                include_doc_coverage: include_doc_coverage.unwrap_or(true),
                ts_stateflow_strategy: ts_strat,
                // No external sandbox base from the Python binding; the engine
                // uses the canonical root as the containment boundary.
                containment_root: None,
                // Resource limits: honour caller overrides (so a host can raise
                // the ceiling for a large monorepo, or lower it to fail fast in
                // CI); otherwise fall back to the engine defaults. Crossing the
                // byte/file-count ceiling remains a hard LimitExceeded error —
                // a global resource breach truncates to a NON-deterministic
                // subset, so it is refused (fail-closed), not served partial.
                max_total_bytes: max_total_bytes.unwrap_or(core::DEFAULT_MAX_TOTAL_BYTES),
                max_file_count: max_file_count.unwrap_or(core::DEFAULT_MAX_FILE_COUNT),
                max_file_size: max_file_size.unwrap_or(core::DEFAULT_MAX_FILE_SIZE),
                max_call_text_bytes: max_call_text_bytes
                    .unwrap_or(core::DEFAULT_MAX_CALL_TEXT_BYTES),
                ..core::AnalyzeOptions::default()
            },
            cache,
            cached_report: std::sync::OnceLock::new(),
            cached_fragility: std::sync::OnceLock::new(),
            fragility_plan_used: std::sync::OnceLock::new(),
            cached_py_report: std::sync::OnceLock::new(),
            init_lock: std::sync::Mutex::new(()),
        })
    }

    /// True once the underlying analysis has been run and its report cached.
    /// Exposed so callers can confirm the caching behaviour described in
    /// `cached_report`.
    fn is_analyzed(&self) -> bool {
        self.cached_report.get().is_some()
    }

    /// What work this analyzer has actually done, as a dict.
    ///
    /// `functools.lru_cache.cache_info()` is the precedent: a promise about
    /// work avoided is worth nothing to a caller who cannot check it. Two
    /// things here are promises of exactly that kind, and neither was visible
    /// from Python:
    ///
    ///  - `full_cached` — whether a FULL analysis has run. `analyze()` is
    ///    expensive and cached for the instance's lifetime; a caller building
    ///    a tool on top wants to know whether the next call pays for it.
    ///  - `fragility_cached` / `fragility_plan` — whether the FAST path ran,
    ///    and under which plan. `fragility()` advertises a partial pipeline
    ///    that skips call edges, state flow, per-entity metrics, hotspots and
    ///    reachability. If it silently ran the full one instead, every answer
    ///    would still be correct and only the cost would change — the failure
    ///    that no verdict can reveal and no test could catch.
    ///
    /// `fragility_plan` is `None` until the fast path has run, then the name of
    /// the plan that produced the cached partial report.
    fn cache_info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        d.set_item("full_cached", self.cached_report.get().is_some())?;
        let fast = self.cached_fragility.get();
        d.set_item("fragility_cached", fast.is_some())?;
        d.set_item("fragility_plan", self.fragility_plan_used.get().copied())?;
        Ok(d)
    }

    /// Run full analysis and return an AnalysisReport.
    ///
    /// The wrapper is memoised as a refcounted handle: the first call wraps the
    /// shared `Arc<core::AnalysisReport>` (no data copy — the same allocation the
    /// analyzer already holds), and every later call returns a `clone_ref` of that
    /// same object. So repeated `analyze()` calls are refcount bumps, and the
    /// report data is never retained twice. Safe to share: the wrapper is
    /// immutable from Python.
    fn analyze(&self, py: Python<'_>) -> PyResult<Py<PyAnalysisReport>> {
        if let Some(cached) = self.cached_py_report.get() {
            return Ok(cached.clone_ref(py));
        }
        let report = self.cached_report(py)?;
        let built = Py::new(py, PyAnalysisReport::from(report))?;
        // First writer wins; a racing thread's redundant build is dropped. Then
        // return whatever is actually stored, so all callers share one identity.
        let _ = self.cached_py_report.set(built);
        Ok(self
            .cached_py_report
            .get()
            .expect("cached_py_report populated above")
            .clone_ref(py))
    }

    /// Compute and return just the fragility score.
    ///
    /// By default this takes the FAST plan (`AnalysisPlan::Fragility`), which
    /// skips call-edge resolution, state-flow, per-entity metrics, hotspots and
    /// reachability — none of which feed the fragility score. The verdict is
    /// identical to the full plan, computed for a fraction of the work. The
    /// fast-plan report is cached SEPARATELY, so it never turns a later
    /// `analyze()` into a partial document.
    ///
    /// Pass `full=True` to compute fragility from the FULL analysis instead
    /// (e.g. when a full report is going to be built anyway and reusing its
    /// cache avoids a second pass).
    #[pyo3(signature = (full = false))]
    fn fragility(&self, py: Python<'_>, full: bool) -> PyResult<PyFragilityScore> {
        // Reuse an already-computed FULL report when there is one: its fragility
        // is identical, so running the fast plan on top would just re-parse the
        // workspace for nothing. Only a fragility-FIRST caller (no full report
        // yet) pays the fast plan — and it is cached separately, so it still
        // cannot turn a later analyze() into a partial document.
        if full {
            let report = self.cached_report(py)?;
            return Ok(PyFragilityScore::from(&report.fragility));
        }
        if let Some(full_report) = self.cached_report.get() {
            return Ok(PyFragilityScore::from(&full_report.fragility));
        }
        let report = self.cached_fragility_report(py)?;
        Ok(PyFragilityScore::from(&report.fragility))
    }

    /// Return the top-N hotspots.
    #[pyo3(signature = (top_n = 10))]
    fn hotspots(&self, py: Python<'_>, top_n: usize) -> PyResult<Vec<PyHotspot>> {
        let report = self.cached_report(py)?;
        let hotspots: Vec<PyHotspot> = report
            .hotspots
            .iter()
            .take(top_n)
            .map(PyHotspot::from)
            .collect();
        Ok(hotspots)
    }

    /// Return the analysis result as a JSON string.
    ///
    /// Both the analysis (via `cached_report`) and the potentially large JSON
    /// serialization run with the GIL released, so serializing a big report
    /// does not block other Python threads.
    fn to_json(&self, py: Python<'_>) -> PyResult<String> {
        let report = self.cached_report(py)?;
        py.detach(|| serde_json::to_string_pretty(report.as_ref()))
            .map_err(|e| MuundoError::new_err(e.to_string()))
    }

    /// List the source files the engine would admit (relative paths, forward
    /// slash, sorted), applying the SAME rules as analysis — WITHOUT parsing.
    /// Exposed so callers (a snapshot-cache digest, say) key a cache on
    /// exactly the file set the engine reads, from one implementation. Runs the
    /// walk with the GIL released.
    ///
    /// Only ignore rules that travel with the analysed tree are applied;
    /// machine-local git rules are not.
    ///
    /// The rules that apply are `.gitignore` and
    /// `.ignore` files inside the analysed root, hidden files, containment and
    /// the resource limits.
    ///
    /// Machine-local git rules are deliberately NOT applied: the user's global
    /// gitignore, `.git/info/exclude` (per clone, never committed) and
    /// `.gitignore` files above the analysed root. They used to be, and that
    /// made this list — and the digest keyed on it — depend on whose machine
    /// ran it. Two developers on the same commit got different file sets, and
    /// a report built on one was "complete" while missing files the other saw.
    ///
    /// **Raises `MuundoError` when the listing is incomplete** — a file was
    /// too large, unreadable, unnamable, or a duplicate alias, so the returned
    /// set is a subset of the tree. A bare list gives the caller no way to see
    /// that, and a digest keyed on a silent subset matches a stale cache entry.
    /// A caller that WANTS the partial set plus the reasons calls
    /// `source_files_with_status()`, which never raises.
    fn source_files(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        let discovery = py
            .detach(|| core::discover_source_files(&self.options))
            .map_err(map_core_error)?;
        if !discovery.is_complete {
            return Err(MuundoError::new_err(format!(
                "the source-file listing is incomplete: {} file(s) were skipped \
                 (too large, unreadable, unnamable, or a duplicate alias). Call \
                 source_files_with_status() for the partial set and the per-file \
                 reasons, or raise the resource limits so every file is admitted.",
                discovery.skipped.len(),
            )));
        }
        Ok(discovery.files)
    }

    /// Like `source_files()`, but ALSO returns the discovery status:
    /// `(files, notes, skipped, is_complete)`: the discovered files, the
    /// `(stage, detail)` notes for a walk that errored, the files SKIPPED (each
    /// a `SkippedFile` carrying its reason code — too large, unreadable,
    /// unnamable, a duplicate), and whether the listing is the whole tree.
    ///
    /// A cache consumer keying a digest on the file set MUST treat
    /// `is_complete == false` as "the walk left files out" — digesting a subset
    /// as if whole would let a stale cache entry match an incomplete view. The
    /// skips used to be dropped, so a listing said "these are the files" while
    /// silently omitting some.
    fn source_files_with_status(&self, py: Python<'_>) -> PyResult<SourceFilesWithStatus> {
        let discovery = py
            .detach(|| core::discover_source_files(&self.options))
            .map_err(map_core_error)?;
        let notes = discovery
            .notes
            .into_iter()
            .map(|n| (n.stage, n.detail))
            .collect();
        let skipped = discovery
            .skipped
            .into_iter()
            .map(PySkippedFile::from)
            .collect();
        Ok((discovery.files, notes, skipped, discovery.is_complete))
    }
}

// The cache semantics are covered by the Python-level pytest in
// `python/muundo/tests/test_analyzer_cache.py`. A native Rust unit test is
// not feasible here because the `pyo3/extension-module` feature is forced on
// at the workspace level, which omits libpython symbols required to link a
// test binary.

// -----------------------------------------------------------------------------
// What the engine answers about reports: read one back, verify it, compare
// two, check one against an architecture. The same functions the command line,
// the HTTP server and MCP call — none is reimplemented here.
// -----------------------------------------------------------------------------

/// A report as given: an `AnalysisReport` from this module, shared without a
/// copy, or the JSON of one, read under the engine's structural budget.
fn report_of(value: &Bound<'_, PyAny>) -> PyResult<std::sync::Arc<core::AnalysisReport>> {
    if let Ok(report) = value.cast::<PyAnalysisReport>() {
        return Ok(std::sync::Arc::clone(&report.borrow().inner));
    }
    let text: String = value.extract().map_err(|_| {
        PyValueError::new_err("a report is an AnalysisReport or the JSON text of one")
    })?;
    core::AnalysisReport::from_any_reader_with_limits(
        text.as_bytes(),
        text.len() as u64,
        core::MAX_REPORT_NODE_BUDGET,
    )
    .map(std::sync::Arc::new)
    .map_err(|e| MuundoError::new_err(format!("the report does not parse: {e} (invalid_report)")))
}

/// An answer's JSON as the Python value it is.
fn answer_to_py(
    py: Python<'_>,
    value: serde_json::Result<serde_json::Value>,
) -> PyResult<Py<PyAny>> {
    json_to_py(py, &value.map_err(|e| MuundoError::new_err(e.to_string()))?)
}

/// The declaration language a caller names.
fn declaration_format(name: &str) -> PyResult<core::architecture::Format> {
    core::architecture::Format::named(name).ok_or_else(|| {
        PyValueError::new_err(format!(
            "`{name}` is no declaration format; one of {}",
            core::architecture::Format::names().join(", ")
        ))
    })
}

/// Read a report back from its JSON, as `analyze()` would have returned it.
#[pyfunction]
fn load_report(py: Python<'_>, json: &Bound<'_, PyAny>) -> PyResult<Py<PyAnalysisReport>> {
    let report = report_of(json)?;
    Py::new(py, PyAnalysisReport::from(report))
}

/// Check that `report` still describes the tree at `root`: every file and
/// configuration it lists is re-read, the places a nearer configuration could
/// appear are still empty, and the analysis re-run gives the same report.
///
/// Answers the verdict as a `dict`; `verified` is `False` when the tree moved —
/// an answer, not an error. `MuundoError` (with its code in parentheses) means
/// nothing was checked. `workspace_base` re-supplies a boundary wider than the
/// root, for a report produced with one.
#[pyfunction]
#[pyo3(signature = (report, root, workspace_base = None))]
fn verify(
    py: Python<'_>,
    report: &Bound<'_, PyAny>,
    root: std::path::PathBuf,
    workspace_base: Option<std::path::PathBuf>,
) -> PyResult<Py<PyAny>> {
    let report = report_of(report)?;
    let verdict = py
        .detach(|| {
            core::verify::verify(
                &report,
                &root,
                workspace_base.as_deref(),
                core::verify::VerifyLimits::default(),
                &core::CancellationToken::new(),
            )
        })
        .map_err(|r| MuundoError::new_err(format!("{} ({})", r.message(), r.code())))?;
    answer_to_py(py, serde_json::to_value(&verdict))
}

/// What changed between two reports, and what to look at again.
///
/// With `declaration` and `format`, the answer also carries `architecture`:
/// the edges the change adds and takes away between the declared elements,
/// and the verdicts it moves. With `max_bytes`, the answer is the largest
/// whose JSON fits, cut to the most items per list that do, and names that
/// bound in `fitted_to_bytes`; `MuundoError` ending `(answer_too_large)`
/// when even one with every list emptied is larger.
#[pyfunction]
#[pyo3(signature = (before, after, depth = 1, max_items = None, declaration = None, format = None, max_bytes = None))]
#[allow(clippy::too_many_arguments)]
fn diff(
    py: Python<'_>,
    before: &Bound<'_, PyAny>,
    after: &Bound<'_, PyAny>,
    depth: usize,
    max_items: Option<usize>,
    declaration: Option<String>,
    format: Option<String>,
    max_bytes: Option<u64>,
) -> PyResult<Py<PyAny>> {
    let (before, after) = (report_of(before)?, report_of(after)?);
    let declared = match (declaration, format) {
        (Some(text), Some(format)) => Some(
            core::architecture::read(&text, declaration_format(&format)?)
                .map_err(|p| declaration_refused(&p))?,
        ),
        (None, None) => None,
        _ => {
            return Err(PyValueError::new_err(
                "`declaration` and `format` go together",
            ))
        }
    };
    let fitted = py.detach(|| {
        // ONE comparison, cut as many times as `max_bytes` needs.
        let whole = core::diff::diff(
            &before,
            &after,
            &core::diff::DiffSpec {
                depth,
                max_items: None,
            },
        );
        core::bounded::largest_within(max_bytes, max_items, |max_items, fit| {
            let mut report = match max_items {
                Some(max) => whole.cut_to(max),
                None => whole.clone(),
            };
            if let Some(declared) = &declared {
                let kept = max_items.unwrap_or(core::architecture::check::KEPT);
                report.architecture = Some(
                    core::architecture::change::compare(&before, &after, declared, kept)
                        .map_err(|p| declaration_refused(&p))?,
                );
            }
            let mut value =
                serde_json::to_value(&report).map_err(|e| MuundoError::new_err(e.to_string()))?;
            core::bounded::declare_the_fit(&mut value, fit);
            serde_json::to_vec(&value).map_err(|e| MuundoError::new_err(e.to_string()))
        })
    });
    let fitted = fitted.map_err(|refused| {
        refused.unwrap_or_else(|| {
            MuundoError::new_err(format!(
                "even with every list emptied the answer is larger than {} bytes (answer_too_large)",
                max_bytes.unwrap_or_default()
            ))
        })
    })?;
    answer_to_py(py, serde_json::from_slice(&fitted))
}

/// Check `report` against a declared architecture, given as text in `format`
/// (`toml`, `json`, `yaml`, `structurizr`, `plantuml`, `mermaid`, `markdown`).
///
/// Answers the verdict as a `dict`: each forbidding rule `violated`,
/// `not_excluded` or `held`, each required one `held`, `violated` or
/// `not_excluded`, every pair of elements the code connects, and — with
/// `draw` (`mermaid`, `plantuml`, `structurizr`, `markdown`) — `diagram`. A
/// violated rule is an answer; `MuundoError` ending `(invalid_declaration)` or
/// `(not_drawable)` means nothing was checked.
#[pyfunction]
#[pyo3(signature = (report, declaration, format, max_items = 20, draw = None))]
fn check_architecture(
    py: Python<'_>,
    report: &Bound<'_, PyAny>,
    declaration: &str,
    format: &str,
    max_items: usize,
    draw: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let report = report_of(report)?;
    let format = declaration_format(format)?;
    let draw = draw.map(declaration_format).transpose()?;
    let answer = py
        .detach(|| core::architecture::answer(declaration, format, &report, max_items, draw))
        .map_err(|r| MuundoError::new_err(format!("{} ({})", r.message, r.code)))?;
    json_to_py(py, &answer)
}

/// A declaration refused, every problem in one sentence with its code.
fn declaration_refused(problems: &[core::architecture::Problem]) -> PyErr {
    let each: Vec<String> = problems.iter().map(ToString::to_string).collect();
    MuundoError::new_err(format!("{} (invalid_declaration)", each.join("; ")))
}

// -----------------------------------------------------------------------------
// Module registration
// -----------------------------------------------------------------------------

/// The native `muundo.muundo` module: the report classes, `MuundoAnalyzer`,
/// `MuundoError`, `__version__`, `REPORT_SCHEMA_VERSION`, and the functions
/// over reports — `load_report`, `verify`, `diff`, `check_architecture`.
#[pymodule]
fn muundo(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    // The report schema version, so cache/snapshot consumers can invalidate on
    // a schema bump without instantiating a report just to read its `.version`.
    m.add("REPORT_SCHEMA_VERSION", core::REPORT_SCHEMA_VERSION)?;

    m.add_class::<PyRegexLiteral>()?;
    m.add_class::<PyLoopSpan>()?;
    m.add_class::<PyUseDefChain>()?;
    m.add_class::<PyArgumentFlow>()?;
    m.add_class::<PyBodyFeatures>()?;
    m.add_class::<PyEntity>()?;
    m.add_class::<PyDependency>()?;
    m.add_class::<PyCallEdge>()?;
    m.add_class::<PySkippedFile>()?;
    m.add_class::<PyConfigInput>()?;
    m.add_class::<PyConfigSelection>()?;
    m.add_class::<PyPartialAnalysisNote>()?;
    m.add_class::<PyGraphMetrics>()?;
    m.add_class::<PyFragilityScore>()?;
    m.add_class::<PyRiskComponents>()?;
    m.add_class::<PyRiskIndex>()?;
    m.add_class::<PyProductionScores>()?;
    m.add_class::<PyHotspot>()?;
    m.add_class::<PyBridgeNode>()?;
    m.add_class::<PyBridgeMethod>()?;
    m.add_class::<PyStateFlowSignals>()?;
    m.add_class::<PyStateFlowPoint>()?;
    m.add_class::<PyAnalyzerProvenance>()?;
    m.add_class::<PyAnalysisConfiguration>()?;
    m.add_class::<PyProgramIdentity>()?;
    m.add_class::<PyAnalysisReport>()?;
    m.add_class::<PyMuundoAnalyzer>()?;

    m.add("MuundoError", py.get_type::<MuundoError>())?;
    m.add_function(wrap_pyfunction!(load_report, m)?)?;
    m.add_function(wrap_pyfunction!(verify, m)?)?;
    m.add_function(wrap_pyfunction!(diff, m)?)?;
    m.add_function(wrap_pyfunction!(check_architecture, m)?)?;

    Ok(())
}
