use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

/// Kind of code entity extracted from source.
/// Serializes to match Python's EntityInfo.type: "class", "function", "module", "interface", etc.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum EntityKind {
    Class,
    Function,
    Module,
    Method,
    Interface,
    Struct,
    Trait,
    Enum,
}

/// An entity's `metadata`: the free-form map, and Python's parameter
/// details held typed beside it.
///
/// A report writes the details as `metadata.parameters`, an array of
/// `{"name", "type"?, "default"?, "splat"?}` objects, and reads them back into
/// this field, so the wire form is what it always was. In memory each object
/// was a JSON map of its own: about 600 bytes a parameter, and the largest
/// single cost of analysing a Python tree.
///
/// Everything else reads the map through `Deref`, as before. A reader that
/// wants the parameters as JSON asks [`Metadata::value`] or
/// [`Metadata::to_map`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    map: BTreeMap<String, serde_json::Value>,
    /// Python's parameters, in order. Empty when the map holds them as JSON
    /// instead — a report whose objects this type could not write back
    /// byte for byte.
    pub parameters: Vec<ParameterDetail>,
}

/// One Python parameter as `metadata.parameters` lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParameterDetail {
    /// Its name, `*args` and `**kwargs` included.
    pub name: String,
    /// The annotation written for it, `type` on the wire.
    pub annotation: Option<String>,
    /// The default value as written.
    pub default: Option<String>,
    /// Whether it is `*args` or `**kwargs`.
    pub splat: bool,
}

/// The key the parameters are written under.
const PARAMETERS_KEY: &str = "parameters";

impl Metadata {
    /// Whether there is nothing in it, parameters included.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty() && self.parameters.is_empty()
    }

    /// The value under `key` as the report writes it: the parameters as
    /// their JSON array, everything else as stored.
    pub fn value(&self, key: &str) -> Option<std::borrow::Cow<'_, serde_json::Value>> {
        if key == PARAMETERS_KEY && !self.parameters.is_empty() {
            return Some(std::borrow::Cow::Owned(self.parameters_json()));
        }
        self.map.get(key).map(std::borrow::Cow::Borrowed)
    }

    /// The whole map as the report writes it, parameters included.
    pub fn to_map(&self) -> BTreeMap<String, serde_json::Value> {
        let mut map = self.map.clone();
        if !self.parameters.is_empty() {
            map.insert(PARAMETERS_KEY.to_string(), self.parameters_json());
        }
        map
    }

    /// Every text the parameters hold, to rewrite in place: what redacting
    /// the analysed root does to every string of the map.
    pub fn parameter_texts_mut(&mut self) -> impl Iterator<Item = &mut String> {
        self.parameters.iter_mut().flat_map(|p| {
            std::iter::once(&mut p.name)
                .chain(p.annotation.as_mut())
                .chain(p.default.as_mut())
        })
    }

    /// The parameters as their JSON array.
    fn parameters_json(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.parameters
                .iter()
                .map(ParameterDetail::to_json)
                .collect(),
        )
    }
}

impl From<BTreeMap<String, serde_json::Value>> for Metadata {
    /// Take a map, moving `parameters` into the typed field when every object
    /// in it would be written back exactly as it reads.
    fn from(mut map: BTreeMap<String, serde_json::Value>) -> Self {
        let parameters = map
            .get(PARAMETERS_KEY)
            .and_then(|v| v.as_array())
            .and_then(|list| {
                list.iter()
                    .map(ParameterDetail::from_json)
                    .collect::<Option<Vec<_>>>()
            })
            .filter(|list| !list.is_empty());
        match parameters {
            Some(parameters) => {
                map.remove(PARAMETERS_KEY);
                Self { map, parameters }
            }
            None => Self {
                map,
                parameters: Vec::new(),
            },
        }
    }
}

impl std::ops::Deref for Metadata {
    type Target = BTreeMap<String, serde_json::Value>;
    /// The free-form map.
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl std::ops::DerefMut for Metadata {
    /// The free-form map, to change.
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

impl Serialize for Metadata {
    /// The map in key order, with the parameters at their place in it.
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let typed = !self.parameters.is_empty();
        let mut out = serializer.serialize_map(Some(self.map.len() + usize::from(typed)))?;
        let mut pending = typed;
        for (key, value) in &self.map {
            if pending && key.as_str() > PARAMETERS_KEY {
                out.serialize_entry(PARAMETERS_KEY, &self.parameters)?;
                pending = false;
            }
            out.serialize_entry(key, value)?;
        }
        if pending {
            out.serialize_entry(PARAMETERS_KEY, &self.parameters)?;
        }
        out.end()
    }
}

impl ParameterDetail {
    /// The JSON object a report writes, built as the parser built it: in
    /// `serde_json`'s own map, whose key order depends on the build — sorted,
    /// or in insertion order where a dependency asks for `preserve_order`.
    fn to_json(&self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("name".into(), self.name.clone().into());
        if let Some(annotation) = &self.annotation {
            object.insert("type".into(), annotation.clone().into());
        }
        if let Some(default) = &self.default {
            object.insert("default".into(), default.clone().into());
        }
        if self.splat {
            object.insert("splat".into(), true.into());
        }
        serde_json::Value::Object(object)
    }

    /// The detail an object describes, when writing it back gives the same
    /// bytes: a string `name`, string `type` and `default`, `splat` only as
    /// `true`, and nothing else.
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let object = value.as_object()?;
        let text = |key: &str| match object.get(key) {
            None => Some(None),
            Some(serde_json::Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        };
        let splat = match object.get("splat") {
            None => false,
            Some(serde_json::Value::Bool(true)) => true,
            Some(_) => return None,
        };
        let detail = Self {
            name: text("name")??,
            annotation: text("type")?,
            default: text("default")?,
            splat,
        };
        let same =
            serde_json::to_string(&detail.to_json()).ok()? == serde_json::to_string(value).ok()?;
        same.then_some(detail)
    }
}

impl Serialize for ParameterDetail {
    /// The object `Self::to_json` builds, so the bytes are the parser's.
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

/// [`bounded_metadata`], read into an entity's [`Metadata`].
fn bounded_entity_metadata<'de, D>(deserializer: D) -> std::result::Result<Metadata, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_metadata(deserializer).map(Metadata::from)
}

/// Visibility of a code entity.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Visibility {
    #[default]
    Public,
    Private,
    Protected,
}

/// Kind of entry point a code entity represents in the taint-reachability
/// analysis. Entry points are the roots from which data-flow
/// analyses treat inputs as attacker-controlled.
///
/// Serialised as snake_case strings so Python consumers can compare against
/// plain literals without importing the enum type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EntryPointKind {
    /// HTTP route handler: `@app.route`, `@router.get`, `#[get(...)]`,
    /// `router.get("/...", ...)`, `fastify.post(...)`, etc.
    HttpRoute,
    /// Top-level parser / deserialiser that accepts external input: any
    /// function named `parse*`, `load*`, `loads`, `deserialize*`, `tokenize`,
    /// `decode`, `render(user_input)`, `compile(user_input)`, etc.
    Parser,
    /// CLI entry: `main`, `cli`, `run_cli`, argv handlers.
    Cli,
    /// Event handler: subscribers, message consumers, webhook listeners.
    EventHandler,
}

/// Why an entity is not production code. Absent on an entity that is.
///
/// Published so a score over production code can be recomputed by a reader:
/// they see which entities were left out, and by which rule.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NonProductionReason {
    /// The file sits where tests, specs, fixtures or examples live: a `tests/`
    /// or `examples/` directory, `*.test.ts`, `*_test.go`, `test_*.py`,
    /// `conftest.py`, and the other shapes the entry-point classifier skips.
    Path,
    /// A test marker in the source itself: Rust's `#[test]`, or an item inside
    /// a `#[cfg(test)]` module of an otherwise production file.
    TestAttribute,
}

/// A code entity (function, class, module, etc.) extracted via tree-sitter.
///
/// Field names match Python's `EntityInfo` contract:
/// - `type` (serialized from `entity_type`) maps to Python's `type`
/// - `visibility`, `description`, `dependencies` match Python fields
///
/// `returns_args: Vec<u32>` records EVERY directly-returned parameter index (not
/// just the first). Serde derives the wire form directly from the fields below —
/// `#[serde(rename = "type")]`, the `default`/`skip_serializing_if` attributes —
/// and borrows `&self` on serialize, so writing a report never clones an entity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Entity {
    #[serde(deserialize_with = "bounded_string")]
    pub name: String,
    /// Fully-qualified identifier: `file_path::scope::name` for graph/metric keying.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_string")]
    pub qualified_name: String,
    /// Serialized as `"type"` to match Python's `EntityInfo.type`.
    #[serde(rename = "type")]
    pub entity_type: EntityKind,
    #[serde(deserialize_with = "bounded_string")]
    pub file_path: String,
    pub line_number: u32,
    /// Line number of the last line of the entity's source range (1-indexed).
    /// `None` when the extractor cannot cheaply determine it (e.g. some YAML mappings).
    #[serde(default)]
    pub end_line: Option<u32>,
    /// Source snippet of the entity, sliced from the original file bytes via the
    /// tree-sitter node's byte range. Capped at 500 chars with `...` suffix when
    /// truncated. `None` when the extractor cannot produce one cheaply.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_option_string")]
    pub source_snippet: Option<String>,
    /// BLAKE3 of the declaration's exact source bytes, in hex.
    ///
    /// THE ONLY COMPLETE RECORD OF A BODY. `source_snippet` stops at 500
    /// characters, and `body_features` records a handful of signals; past
    /// that, a change inside a declaration left no trace at all. Measured on
    /// `pallets/click`, `dtolnay/anyhow` and `sindresorhus/ky`: an edit deep
    /// in a long function came back as "the file changed" and no declaration
    /// named, with nothing reported as unexplained. 42 % of muundo's own
    /// `core/` declarations are long enough to hit it.
    ///
    /// It covers the same bytes the snippet slices. Identical bytes give an
    /// identical digest, so a declaration that only MOVED keeps it — which is
    /// what lets a diff go on telling a move from a change.
    ///
    /// `None` on a report from a build that did not compute one, and on a
    /// declaration whose extractor has no node to point at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub content_digest: Option<String>,
    #[serde(default)]
    pub visibility: Visibility,
    /// Whether this entity carries documentation — a docstring, a doc comment.
    ///
    /// The engine decided this for every entity and published only its effect
    /// on one composite score: `doc_coverage` is made of these answers, and the
    /// answers themselves were dropped. A consumer asking the obvious question
    /// a coverage figure raises — WHICH ones are undocumented — had to re-parse
    /// every file and re-implement the rule.
    ///
    /// `None` means not assessed: the analysis ran without doc coverage, or the
    /// entity's file was not among the files read. It never means "no".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documented: Option<bool>,
    /// Why this entity is not production code — see [`NonProductionReason`].
    ///
    /// Absent means production code. Every entity of an analysis is assessed,
    /// so absence never stands for "nobody looked".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_production: Option<NonProductionReason>,
    #[serde(default)]
    #[serde(deserialize_with = "bounded_entity_metadata")]
    pub metadata: Metadata,
    /// Per-function intra-body features extracted from the function's
    /// tree-sitter subtree. `None` when the entity is not a function/method
    /// or when the extractor for this language has not been wired yet.
    /// See `docs/design/body-features.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_features: Option<BodyFeatures>,
    /// Entry-point classification for taint-reachability analysis. `Some` when
    /// the entity is a root from which external input enters the system
    /// (HTTP handler, top-level parser, CLI main, event subscriber). Populated
    /// by the reachability pass in the analyzer, not by the language
    /// extractors directly — extractors provide the attributes / names /
    /// signatures that the pass inspects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_point: Option<EntryPointKind>,
    /// The function's declared parameters, in source order.
    ///
    /// The map used to record what a call site PASSES (`argument_flows`) and
    /// never what a function ACCEPTS, while `returns_args` below indexed
    /// parameters by position — so a reader saw "parameter 1" with no way to
    /// learn its name, or even how many there are. Every extractor already
    /// walked the parameter list to compute `returns_args` and threw the names
    /// away; this keeps them.
    ///
    /// Names only, as written: no types, no defaults, no `...`.
    ///
    /// **A receiver is never in the list.** Python drops `self`/`cls`, Rust
    /// drops `&self`, Go drops the method receiver, and Java/C#/TypeScript
    /// never declared one — so index 0 is the first argument a CALLER passes,
    /// in every language. `returns_args` indexes against this same list.
    ///
    /// **An EMPTY STRING is a parameter that occupies a position and has no
    /// usable name**: a blank (`_` in Rust and Go), or a destructuring pattern
    /// (`({x, y}) => …`). It is not an extraction failure — the slot is real
    /// and dropping it would shift every index after it. A caller that wants
    /// named parameters filters them out; one that maps `returns_args` must
    /// not.
    ///
    /// **A variadic keeps its name** where the language gives it one (`*args`,
    /// `...rest`, `params int[]`, `vararg`). C's bare `...` has no name and no
    /// slot, because nothing can refer to it.
    ///
    /// Empty for non-function entities, and for a language whose extractor does
    /// not fill it — an absent list means "not recorded", never "takes
    /// nothing".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_strings")]
    pub parameters: Vec<String>,
    /// Function-summary. EVERY 0-indexed parameter position the
    /// function DIRECTLY returns (a bare parameter identifier as a return value),
    /// sorted and deduplicated. A function with alternate returns — e.g.
    /// `if c { return a } return b` — records BOTH indices, so taint propagation
    /// across the call boundary is not silently narrowed to a single argument.
    /// Empty for non-function entities, functions with no matching `return`, or
    /// returns whose value is an expression (transformation) rather than a bare
    /// parameter identifier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub returns_args: Vec<u32>,
    // NOTE: no `is_sanitizer` field. Sanitiser classification is DOMAIN
    // knowledge applied at the taint-tracking call site (which sink family a
    // name clears), which is the consumer's job — muundo emits only syntactic
    // facts. A context-free producer bool could only guess from the name and,
    // read downstream, would clear taint it cannot justify. See the consumer's
    // sink-family capability map, which is where the context lives.
}

impl Entity {
    /// An entity declared at `line_number` of `file_path`, public, with
    /// nothing else recorded: no end line, no snippet, no digest, not
    /// assessed for documentation.
    ///
    /// The type is `#[non_exhaustive]`, so code outside this crate builds one
    /// here — or with `languages::entity`, which also reads the position, the
    /// snippet and the digest off a syntax node — and sets the other public
    /// fields after. A field added later then has its default, and nothing
    /// that built one stops compiling.
    pub fn new(
        name: impl Into<String>,
        qualified_name: impl Into<String>,
        kind: EntityKind,
        file_path: impl Into<String>,
        line_number: u32,
    ) -> Self {
        Self {
            name: name.into(),
            qualified_name: qualified_name.into(),
            entity_type: kind,
            file_path: file_path.into(),
            line_number,
            end_line: None,
            source_snippet: None,
            content_digest: None,
            visibility: Visibility::Public,
            documented: None,
            non_production: None,
            metadata: Metadata::default(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: Vec::new(),
        }
    }

    /// Give back the room every list of this entity reserved and does not use.
    ///
    /// A `Vec` that receives one element reserves four, so an argument flow
    /// with one argument held four flows' worth of room, and the same again at
    /// each level of nesting. On 4 000 small Python files the lists of the
    /// entities held twice what they stored — 220 MiB of a 424 MiB report.
    /// Called once, when a file's entities are complete; nothing it touches is
    /// read for its capacity.
    pub fn shrink_to_fit(&mut self) {
        self.parameters.shrink_to_fit();
        self.returns_args.shrink_to_fit();
        self.metadata.parameters.shrink_to_fit();
        if let Some(features) = &mut self.body_features {
            features.shrink_to_fit();
        }
    }
}

impl BodyFeatures {
    /// See [`Entity::shrink_to_fit`].
    fn shrink_to_fit(&mut self) {
        self.regex_literals.shrink_to_fit();
        self.loop_spans.shrink_to_fit();
        for chain in self
            .use_def_chains
            .iter_mut()
            .chain(&mut self.parameter_uses)
        {
            chain.use_lines.shrink_to_fit();
            chain.def_contains.shrink_to_fit();
        }
        self.use_def_chains.shrink_to_fit();
        self.parameter_uses.shrink_to_fit();
        for flow in &mut self.argument_flows {
            flow.positional.shrink_to_fit();
            for contained in &mut flow.positional_contained {
                contained.shrink_to_fit();
            }
            flow.positional_contained.shrink_to_fit();
        }
        self.argument_flows.shrink_to_fit();
    }
}

/// Per-function body features. Tactical, additive, opt-in by language.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct BodyFeatures {
    /// Regex literals appearing in the body, with source flags + line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub regex_literals: Vec<RegexLiteral>,

    /// Count of `for`/`while`/`loop` constructs inside the body.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub loop_count: u32,

    /// Line ranges of every `for`/`while`/`loop` statement in the body,
    /// in source order. Each entry is the whole loop statement span
    /// (header + body). Consumers wanting body-only can filter out the
    /// first line. Populated opt-in per language; parallel-maintained
    /// with `loop_count` (i.e. `loop_spans.len() == loop_count` once the
    /// extractor is wired). Empty when the extractor has not been
    /// wired for this language.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub loop_spans: Vec<LoopSpan>,

    /// True when the function is declared `async` (Python `async def`,
    /// JS/TS `async function`, Rust `async fn`, TS async methods).
    /// Languages with no language-level async (Go, Java, C, …) always
    /// return `false`. Populated opt-in per language — treat `false` as
    /// "not async OR extractor not wired" and check the entity's
    /// language before drawing conclusions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_async: bool,

    /// True if the function calls a callee whose unqualified name matches
    /// the function's own name in the same file (direct self-recursion).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recursive: bool,

    /// Count of `<ident> <op> <numeric_literal>` comparisons.
    /// Used as a "has at least one upper-bound check" signal.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub numeric_comparisons: u32,

    /// Count of try/except (or try/catch) blocks whose handler body is
    /// empty or only `pass` / `continue` / `return None` — swallowed.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub swallowed_exceptions: u32,

    /// Use-def chains for local variables within the function body.
    /// For each named variable, records its first
    /// definition line and every subsequent use line within the same
    /// function. Populated opt-in by language (Python shipped first;
    /// JS/TS + Go + Rust to follow). Empty when the extractor for the
    /// language has not been wired yet — consumers must treat empty as
    /// "unknown", never as "no uses".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub use_def_chains: Vec<UseDefChain>,

    /// Argument-flow records for call sites in the function body.
    /// One entry per call expression, capturing the
    /// callee name + positional / keyword args that are plain
    /// identifiers. Same opt-in rule as `use_def_chains` — empty means "unknown",
    /// not "no calls".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub argument_flows: Vec<ArgumentFlow>,
    /// Where each declared parameter is READ in the body, one entry per named
    /// parameter, in declaration order.
    ///
    /// The companion of [`Entity::parameters`]: that says what a function
    /// accepts, this says whether it looked at it. An entry with no
    /// `use_lines` is a parameter the body never reads — which is what a scope
    /// or a filter silently dropped looks like, and what no amount of call-graph
    /// shape can show.
    ///
    /// Separate from `use_def_chains` on purpose. Those key on the whole access
    /// path — `p.count` is the variable, not `p` — so a parameter reached only
    /// through a field has no chain of its own there. Here a member or index
    /// access counts as a read, because it is one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub parameter_uses: Vec<UseDefChain>,
}

/// A simple intra-function use-def chain.
///
/// Records the first definition line and every use line of a single
/// local variable. Scopes are NOT tracked — a variable redefined inside
/// a nested block is still recorded as one chain keyed by the outer
/// name. Good enough for the pattern-matching rules that motivated
/// them (proto-pollution: "was the key variable ever checked against
/// `'__proto__'` before it was used as an index?") without paying
/// the cost of full AST-level scope resolution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct UseDefChain {
    /// The variable's unqualified name.
    #[serde(deserialize_with = "bounded_string")]
    pub variable: String,
    /// Line of the first definition (assignment or declaration).
    pub def_line: u32,
    /// Lines where the variable is used. Ordered ascending. May be
    /// empty if the variable is declared but never read.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub use_lines: Vec<u32>,
    /// Every identifier appearing in the expression the variable was
    /// defined FROM, at any depth.
    ///
    /// `def_line` and `use_lines` say WHERE a value is written and read.
    /// They never say what it was made OF. A value assembled from several
    /// sources — a format string, a concatenation, a member access, a
    /// call — records only its own name, so the question "what feeds
    /// this value?" has no answer in the graph and a reader has to open
    /// the file.
    ///
    /// The collection rule is the one `ArgumentFlow::positional_contained`
    /// already uses for call arguments, applied to the right-hand side of
    /// a definition: every identifier at any depth, sorted and
    /// deduplicated, including the full access path of a member access
    /// (`self.limit`) BESIDE its base (`self`) — the base answers "does
    /// this touch the object?", the path answers "which part of it?", and
    /// a caller needing one should not have to reconstruct the other.
    ///
    /// Empty means either the extractor has not wired it for this
    /// language or the defining expression contains no identifier (a
    /// literal). Those two are indistinguishable here, as everywhere else
    /// in this model — see `positional_contained`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_strings")]
    pub def_contains: Vec<String>,
}

impl UseDefChain {
    /// The chain of `variable`, first defined on `def_line`, with no use and
    /// nothing it was made of recorded yet: push them on `use_lines` and
    /// `def_contains`.
    pub fn new(variable: impl Into<String>, def_line: u32) -> Self {
        Self {
            variable: variable.into(),
            def_line,
            use_lines: Vec::new(),
            def_contains: Vec::new(),
        }
    }
}

impl ArgumentFlow {
    /// The call to `callee` on `line`, with no argument recorded yet.
    pub fn new(callee: impl Into<String>, line: u32) -> Self {
        Self {
            callee: callee.into(),
            line,
            positional: Vec::new(),
            positional_contained: Vec::new(),
            keyword: BTreeMap::new(),
        }
    }
}

/// Argument-flow record for a single call site (extended
/// with expression-level taint).
///
/// For each call expression in a function body, records the callee's
/// textual name, the line, and:
///
/// * `positional` — one entry per positional arg; `Some(name)`
///   when the argument is a plain identifier, `None` otherwise. Kept
///   for backwards compatibility and for the "does var X flow here
///   directly?" query.
///
/// * `positional_contained` — one entry per positional arg,
///   parallel-indexed with `positional`. Each entry is the list of
///   every identifier that appears inside the argument expression
///   at any depth (f-string interpolation, template literal
///   substitution, string concat, member access, function call with
///   nested identifier). Includes the plain-identifier name when
///   `positional[i]` is `Some(...)`. Empty for literal / self-
///   contained expressions with no identifiers.
///
///   This is the minimum needed to catch `db.execute(f"… {x}")` —
///   `positional` records the arg as `None`, but `positional_contained` records
///   `[["x"]]` so the sink rule can still answer "is tainted `x`
///   reachable into this call?".
///
/// The per-language extractor is responsible for walking the argument
/// sub-tree and collecting identifiers. Empty `positional_contained`
/// means the extractor didn't wire it for this language — consumers
/// should fall back to the old `positional`-only check.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ArgumentFlow {
    /// Unqualified callee name as written in the source
    /// (e.g. `parse`, `execute`, `res.redirect`). The dotted form is
    /// kept so callers can distinguish `foo(x)` from `obj.foo(x)`.
    #[serde(deserialize_with = "bounded_string")]
    pub callee: String,
    /// 1-indexed line of the call expression.
    pub line: u32,
    /// Positional args. Each entry is `Some(name)` when the argument
    /// is a plain identifier, `None` otherwise.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_option_strings")]
    pub positional: Vec<Option<String>>,
    /// Per-arg deep identifier list. Parallel-indexed with
    /// `positional`. Empty outer vec means the extractor didn't wire
    /// it for this language; empty inner vec means the arg contains
    /// no identifiers (a literal / self-contained expression).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_nested_strings")]
    pub positional_contained: Vec<Vec<String>>,
    /// Keyword args: `{parameter_name: identifier_name}` for named
    /// arguments whose value is a plain identifier. Empty when the
    /// language or call shape doesn't use keyword args.
    /// A `BTreeMap` like every other map a report carries: `serde_json` is
    /// built here with `preserve_order`, so a hash map serializes in its own
    /// randomised iteration order and two runs of the same analysis produce
    /// different bytes. This one hid inside `entities → body_features →
    /// argument_flows`, which is why a reproducibility check whose fixture had
    /// no keyword arguments saw nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "bounded_string_map")]
    pub keyword: BTreeMap<String, String>,
}

impl AnalysisReport {
    /// Every claim this report makes, as (field, file, qualified name).
    ///
    /// `file_hashes` is the manifest — what the report says it read. Everything
    /// here is a finding attributed to source, and a finding the manifest does
    /// not cover is one nothing can check.
    ///
    /// An attribution field that is EMPTY is a claim too, and the worst kind:
    /// it names no file, so dropping it made a report full of findings look
    /// like a report making none — which verified. Empty is carried through and
    /// refused, never filtered out.
    /// Walk every claim this report makes, WITHOUT building a list of them.
    ///
    /// `claims()` used to collect the lot into a `Vec` before anything looked
    /// at one. On a large report that is a second copy of every attribution in
    /// the document — after the document itself has already been parsed — and
    /// it was paid in full even for a report about to be refused on its first
    /// claim.
    ///
    /// The visitor returns `false` to stop early.
    fn for_each_claim(&self, mut visit: impl FnMut(&Claim<'_>) -> bool) {
        // A `Break` only says the visitor asked to stop; there is nothing to
        // hand back.
        let _ = self.walk_claims(&mut visit);
    }

    /// Every claim, in the order a refusal samples them: attributed records,
    /// module chains, dependencies, then the figures and sets keyed by entity.
    fn walk_claims(&self, visit: &mut impl FnMut(&Claim<'_>) -> bool) -> ControlFlow<()> {
        self.record_claims(visit)?;
        for k in self.module_use_def_chains.keys() {
            offer(visit, Claim::path("module_use_def_chains", k))?;
        }
        self.dependency_claims(visit)?;
        self.entity_keyed_claims(visit)
    }

    /// The records that name their file AND their entity: entities, call
    /// edges, bridge nodes and state-flow points.
    fn record_claims(&self, visit: &mut impl FnMut(&Claim<'_>) -> bool) -> ControlFlow<()> {
        for e in &self.entities {
            offer(
                visit,
                Claim::both("entities", &e.file_path, &e.qualified_name),
            )?;
        }
        for c in &self.call_edges {
            offer(visit, Claim::both("call_edges", &c.file_path, &c.caller))?;
            // The far end. A RESOLVED callee names a file this report read and
            // is a claim about it; an unresolved one (`range`, `Flask`,
            // `std::mem::take`) names something outside and is not.
            offer(visit, Claim::destination("call_edges.callee", &c.callee))?;
        }
        for b in &self.bridge_nodes {
            offer(
                visit,
                Claim::both("bridge_nodes", &b.file_path, &b.rust_qualified_name),
            )?;
        }
        for p in self
            .state_flow_points
            .iter()
            .chain(self.advisory_points.iter())
        {
            offer(
                visit,
                Claim::both("state_flow_points", &p.file_path, &p.enclosing_function),
            )?;
        }
        ControlFlow::Continue(())
    }

    /// Each dependency's source, its resolved target, and its raw target where
    /// the edge's meaning makes that a claim about source.
    fn dependency_claims(&self, visit: &mut impl FnMut(&Claim<'_>) -> bool) -> ControlFlow<()> {
        // A dependency's SOURCE is a file, or a qualified name inside one. Its
        // TARGET is a module (`flask`, `pkg.helper`, `header::X-Token`) and is
        // deliberately absent: it names something the report never read.
        for d in &self.dependencies {
            offer(visit, Claim::path_or_qualified("dependencies", &d.source))?;
            // The RESOLVED target, when there is one, says "this specifier means
            // that file, in this report" — a claim about source, checkable like
            // any other. The raw target below is not one: a module specifier was
            // never read and cannot be hashed.
            if let Some(resolved) = &d.resolved_target {
                offer(visit, Claim::path("dependencies.resolved_target", resolved))?;
            }
            if let Some(target) = dependency_target_claim(d) {
                offer(visit, target)?;
            }
        }
        ControlFlow::Continue(())
    }

    /// The figures and sets keyed by entity or file: metrics, hotspots, the
    /// reachable set and the members of each import cycle.
    fn entity_keyed_claims(&self, visit: &mut impl FnMut(&Claim<'_>) -> bool) -> ControlFlow<()> {
        for k in self.metrics_by_entity.keys() {
            offer(visit, Claim::qualified("metrics_by_entity", k))?;
        }
        for h in &self.hotspots {
            offer(visit, Claim::qualified("hotspots", &h.entity))?;
        }
        for q in &self.reachable_from_entry {
            offer(visit, Claim::qualified("reachable_from_entry", q))?;
        }
        // A cycle names FILES, and saying two files import each other is a
        // claim about both of them. Publishing the members rather than a count
        // is what made this one reachable: a count claims nothing, a file name
        // claims everything an entity's `file_path` does.
        for cycle in &self.dependency_cycles {
            for file in cycle {
                offer(visit, Claim::path("dependency_cycles", file))?;
            }
        }
        ControlFlow::Continue(())
    }

    /// Whether this report claims anything at all, deciding on the FIRST claim.
    fn has_no_claims(&self) -> bool {
        let mut any = false;
        self.for_each_claim(|_| {
            any = true;
            false
        });
        !any
    }

    /// Does the manifest cover this claim — by EVERY attribution it carries?
    ///
    /// Stopping at the first field that matched is what let a contradiction
    /// through: `file_path: "a.py"` with `qualified_name: "b.py::f"` passed on
    /// the hashed path while the claim was really about an unhashed `b.py`.
    /// A record that says two things must have both of them true.
    ///
    /// An EMPTY qualified name is refused rather than waved through. Muundo
    /// never emits one — 31 of 31 records in a measured report carry both
    /// fields, agreeing — and the schema is unpublished, so there is no older
    /// producer to be compatible with.
    fn covers(&self, claim: &Claim<'_>) -> bool {
        // `analyzed_file_of` is the shared shape rule — see its doc comment.
        match &claim.how {
            Attribution::Both { file, qualified } => {
                // Both present, the path hashed, and the name about that very
                // path. Any of the three failing is a claim nothing can check.
                self.is_hashed(file) && analyzed_file_of(qualified) == Some(*file)
            }
            Attribution::Path(p) => self.is_hashed(p),
            Attribution::PathOrQualified(name) => self.covers_path_or_qualified(name),
            // Never tried as a bare manifest key: an entry literally named
            // `a.py::f` must not satisfy a claim about the entity `f`.
            Attribution::Qualified(name) => {
                analyzed_file_of(name).is_some_and(|file| self.is_hashed(file))
            }
            Attribution::Destination(name) => self.covers_destination(name),
        }
    }

    /// Whether `path` is a non-empty key of the `file_hashes` manifest.
    fn is_hashed(&self, path: &str) -> bool {
        !path.is_empty() && self.file_hashes.contains_key(path)
    }

    /// A dependency source is covered by the file it names: the head of a
    /// qualified name, or the plain path itself.
    fn covers_path_or_qualified(&self, name: &str) -> bool {
        match analyzed_file_of(name) {
            Some(file) => self.is_hashed(file),
            None => self.is_hashed(name),
        }
    }

    /// The far end of an edge is covered when it names an analyzed file that
    /// was hashed, and needs no cover when it names no file at all.
    fn covers_destination(&self, name: &str) -> bool {
        match analyzed_file_of(name) {
            Some(file) => self.is_hashed(file),
            // Inside the tree, it must be covered; outside it, there is
            // nothing to cover. `range` and `app.route` are not claims about
            // source, and refusing them would refuse every honest report.
            None => true,
        }
    }

    /// Is this report the legitimate EMPTY one — a tree with no supported
    /// source files?
    ///
    /// Defined positively, because "no claims I happened to look at" is what
    /// let a stripped report through twice. An empty report has an empty
    /// manifest, makes no claim in any field, carries no finding, no
    /// diagnostic, no metadata, and a neutral fragility. Anything else is a
    /// report about something, and something needs covering.
    fn is_genuinely_empty(&self) -> bool {
        self.read_nothing()
            && self.claims_nothing()
            && self.recorded_nothing()
            && self.fragility_is_neutral()
    }

    /// An empty manifest, and no configuration read or looked for.
    fn read_nothing(&self) -> bool {
        self.file_hashes.is_empty()
            // A report that read a configuration, or recorded where it looked
            // for one, is not a report of nothing: it describes an analysis
            // that happened. Letting it through as "genuinely empty" skips
            // every structural check below — which is the one path where the
            // evidence a verdict rests on is not looked at.
            && self.config_inputs.is_empty()
            && self.config_selections.is_empty()
            && self.module_selections.is_empty()
            && self.composer_selections.is_empty()
    }

    /// No claim in any field, no coverage figure and no hotspot.
    fn claims_nothing(&self) -> bool {
        self.has_no_claims()
            // A COVERAGE FIGURE IS A CLAIM ABOUT SOURCE. "90 % of this code is
            // documented" is a statement about files, and a report making it
            // with an empty manifest has nothing behind it. An honest empty
            // report never carries one: nothing was assessed, so the field is
            // absent — which is what this requires.
            && self.doc_coverage.is_none()
            && self.hotspots.is_empty()
            // A RISK INDEX AND A PRODUCTION SUMMARY ARE CLAIMS TOO. Both weigh
            // the tree's complexity, coupling, cycles and documentation into a
            // number; a report carrying either measured source. Left out here,
            // an otherwise-empty report with a populated `risk_index` or
            // `production` skipped every structural check and verified against
            // an empty manifest — a score with nothing behind it, waved past.
            && self.risk_index.is_none()
            && self.production.is_none()
    }

    /// No skipped file, no partial-analysis note and no metadata.
    fn recorded_nothing(&self) -> bool {
        self.skipped_files.is_empty()
            && self.partial_analysis.is_empty()
            && self.metadata.is_empty()
    }

    /// The fixed neutral fragility of a tree with nothing to score.
    fn fragility_is_neutral(&self) -> bool {
        self.fragility.score == 0.0
            && matches!(self.fragility.level, FragilityLevel::Low)
            && self.fragility.risk_factors.is_empty()
    }

    /// The options this analysis ran with, or `None` if the report did not say.
    ///
    /// Short way to `analyzer_provenance.configuration`, which is where the
    /// single copy lives. Read it before concluding that an empty field means
    /// an empty codebase: a language filter, a disabled include flag or the
    /// fragility plan all produce the same emptiness for a different reason.
    ///
    /// `None` is a report from before this field existed. It is not a set of
    /// defaults, and treating it as one would answer a question nobody
    /// answered.
    pub fn configuration(&self) -> Option<&AnalysisConfiguration> {
        self.analyzer_provenance.configuration.as_ref()
    }

    /// Read a report from an untrusted source, under the cumulative budget.
    ///
    /// This is the entry point `verify` uses, and the difference from
    /// `serde_json::from_reader::<AnalysisReport>` is [`ReportNodeBudget`]:
    /// every element, map entry, string and metadata node is charged against
    /// ONE allowance for the whole tree, and crossing it stops the parse
    /// instead of finishing the structure and rejecting it afterwards.
    ///
    /// Without it, only the per-collection caps apply — which is what a
    /// consumer parsing its own report gets, and it is what existed before.
    /// The caps bound each list and nothing underneath: one entity whose
    /// `dependencies` holds ten million strings passes every one of them.
    pub fn from_reader<R: std::io::Read>(reader: R) -> serde_json::Result<Self> {
        Self::from_reader_with_budget(reader, MAX_REPORT_NODE_BUDGET)
    }

    /// The same, with the allowance an operator configured — and the document
    /// ceiling tied to it.
    ///
    /// The budget is a bound on what an untrusted document may cost, and like
    /// every other bound on this path it is the operator's to set: a genuinely
    /// enormous report of a genuinely enormous tree is a real thing, and a
    /// limit that cannot be raised is a limit that gets removed.
    ///
    /// One number for both is the right default for a consumer that has only
    /// one to give. A caller with TWO — a document size and an expansion
    /// allowance, which is what `verify` has — wants
    /// [`from_reader_with_limits`](Self::from_reader_with_limits): tying them
    /// together makes the smaller one govern both, and the smaller one is the
    /// structural allowance.
    pub fn from_reader_with_budget<R: std::io::Read>(
        reader: R,
        allowance: u64,
    ) -> serde_json::Result<Self> {
        Self::from_reader_with_limits(reader, allowance, allowance)
    }

    /// Read a report under BOTH of its limits, which are two different numbers
    /// about two different things.
    ///
    /// * `max_bytes` — how long the DOCUMENT may be. `MUUNDO_MAX_REPORT_BYTES`.
    /// * `node_allowance` — what the document may EXPAND INTO, charged per
    ///   node and per byte of every string kept. `MUUNDO_MAX_REPORT_NODES`.
    ///
    /// They used to be one: the raw input was capped at the structural
    /// allowance, so the smaller number governed both and raising the byte cap
    /// did nothing. With the defaults that refused every report over 64 MiB
    /// while the documented byte ceiling was 512 MiB — and the reports it
    /// refused included ones muundo had just written, because the CLI's own
    /// output is INDENTED: whitespace is document and costs nothing to build,
    /// so a report well inside the structural allowance can be far past it in
    /// bytes.
    ///
    /// WHY THE RAW CAP IS STILL NEEDED. A charge lands in `visit_str`, which
    /// serde calls AFTER it has built the value — for a reader-backed parse,
    /// after serde_json has grown its scratch buffer to hold the whole token.
    /// Refusing there refuses something that already exists, so the peak
    /// transient allocation is bounded by whatever bounds ONE token. That is
    /// `max_bytes`: no token can be longer than the document, and the document
    /// is exactly what the operator sized when they set it.
    pub fn from_reader_with_limits<R: std::io::Read>(
        reader: R,
        max_bytes: u64,
        node_allowance: u64,
    ) -> serde_json::Result<Self> {
        let _budget = ReportNodeBudget::with_allowance(node_allowance);
        serde_json::from_reader(ByteCapped {
            inner: buffered(reader),
            remaining: max_bytes,
            allowance: max_bytes,
        })
    }

    /// The same, accepting EITHER what `muundo analyze` writes or a bare
    /// report.
    ///
    /// `analyze` answers in the CLI's envelope — `{"ok": true, "data": {…}}` —
    /// and `verify` read the bare report, so the two published commands did not
    /// compose:
    ///
    /// ```sh
    /// muundo analyze --root ./src > report.json
    /// muundo verify --report report.json --root ./src   # unknown field `ok`
    /// ```
    ///
    /// That is the round trip the product is for, printed in its own quick
    /// start, and it failed on the first try. The HTTP server answers a BARE
    /// report, so both shapes are real and both are accepted.
    ///
    /// Streaming is preserved: only the leading bytes are buffered, to read the
    /// first key, and they are handed back to the parser in front of the rest.
    /// The byte cap and the structural budget bound the whole document exactly
    /// as before.
    pub fn from_any_reader_with_limits<R: std::io::Read>(
        mut reader: R,
        max_bytes: u64,
        node_allowance: u64,
    ) -> serde_json::Result<Self> {
        // Enough for `{ "ok" :` however it is spaced, and small enough that a
        // report which is not one is refused on its own terms further down.
        let mut head = [0u8; 64];
        let filled = read_head(&mut reader, &mut head)?;
        let head = &head[..filled];
        let enveloped = first_object_key(head).is_some_and(|k| k == b"ok" || k == b"data");
        let joined = std::io::Read::chain(std::io::Cursor::new(head.to_vec()), reader);

        if !enveloped {
            return Self::from_reader_with_limits(joined, max_bytes, node_allowance);
        }

        let _budget = ReportNodeBudget::with_allowance(node_allowance);
        let envelope: Envelope = serde_json::from_reader(ByteCapped {
            inner: buffered(joined),
            remaining: max_bytes,
            allowance: max_bytes,
        })?;
        envelope.into_report()
    }

    /// Whether every file was read and every stage ran to completion.
    ///
    /// TWO fields say a report is partial, and a consumer that checks one is
    /// misled by the other. `partial_analysis` names a stage that stopped early
    /// on files that WERE read; `skipped_files` names whole files that were
    /// never read at all — no entity, no call edge, no hash. Neither implies
    /// the other, and the published guidance named only the first, so a report
    /// that silently dropped a file it could not decode read as complete.
    ///
    /// This exists so the invariant lives in ONE place. A consumer reproducing
    /// it by hand is a consumer who will reproduce half of it.
    pub fn is_complete(&self) -> bool {
        self.skipped_files.is_empty() && self.partial_analysis.is_empty()
    }

    /// Is this report checkable at all, BEFORE anything is hashed?
    ///
    /// Verification hashes `file_hashes` and reports what matched. That answers
    /// "are the files it listed unchanged" — not "is what this report says
    /// about the code checkable". A report with five hundred entities and an
    /// EMPTY manifest hashed zero files and came back `ok`, so any claim at all
    /// could be made about any code and pass, in the one command whose whole
    /// purpose is to prove otherwise.
    ///
    /// Two narrower versions of that bypass were found after the first fix, and
    /// both are why this is now written as "every claim must resolve" rather
    /// than as a list of fields to look at: deleting the entities left the
    /// dependencies, metrics, hotspots and reachable set claiming just as much;
    /// and blanking a `file_path` made an entity claim nothing at all while its
    /// qualified name still said which file it was about.
    pub fn check_verifiable(&self) -> Result<(), String> {
        self.check_schema_version()?;
        self.check_snapshot_id()?;
        self.check_completeness()?;

        if self.is_genuinely_empty() {
            // Even "I found nothing" must carry the configuration to reproduce
            // it. Without it, an empty report cannot be checked against the
            // current root — a provenance-free empty report would otherwise
            // verify against a tree full of code, which is the original
            // report-integrity bypass this closes.
            return self.check_reproducible();
        }

        self.check_manifest_present()?;

        // THE CONFIGURATION DECISION, DERIVED RATHER THAN TRUSTED.
        //
        // `config_selections` is the evidence that the configs this report
        // hashed are still the ones that would be chosen. A document is free to
        // arrive without it — so what must be checked is not that the list is
        // well-formed, but that it COVERS what the report claims to have read.
        // Deleting the records, or emptying them, has to be a refusal and not a
        // quieter success.
        //
        // Three rules, all derived from things the report says elsewhere:
        //   1. every directory holding source a configuration can re-point has
        //      a record — derived from `file_hashes`;
        //   2. each record's candidate chain is the one the walk rule produces
        //      for that directory, cut at the config it selected;
        //   3. a selected config is one this report also hashed, or its hash
        //      cannot be checked at all.
        self.check_config_selections()?;
        // The same three rules for Go's `go.mod`, over the Go source, and
        // for Composer's `composer.json`, over the PHP source.
        self.check_module_selections()?;
        self.check_composer_selections()?;

        // INTERNALLY CONSISTENT. A claim about an entity the report does not
        // contain cannot be reproduced from the report and is a tell of tampering
        // on its own: a hotspot that ranks a phantom, a metrics row for a name
        // that is nowhere in `entities`.
        self.check_internal_consistency()?;

        self.check_claims_covered()?;

        // ENOUGH PROVENANCE TO REPRODUCE. Hashing the manifest proves the listed
        // files are unchanged; it cannot reproduce what the report SAYS about
        // them. A verifier that re-runs the analysis needs the options the report
        // ran with, and a report that did not record them cannot be reproduced —
        // so refusing here is honest, where a "verified" that only re-hashed
        // would overstate what was checked. Last, so the structural refusals
        // above keep naming the structural gap.
        self.check_reproducible()
    }

    /// The id a report carries is the id of ITS OWN inputs.
    ///
    /// The digest is computed from the manifest, the configurations, the
    /// recorded absences and the provenance — all of them in the document. So
    /// an edited manifest and an untouched id no longer agree, and that
    /// disagreement is free to detect: it needs no file on disk, and it happens
    /// before anything is opened.
    ///
    /// Absent is not a failure. A report from a build that computed no id
    /// simply says nothing here, and the rest of verification is unchanged.
    fn check_snapshot_id(&self) -> Result<(), String> {
        let Some(claimed) = &self.snapshot_id else {
            return Ok(());
        };
        let computed = crate::snapshot::snapshot_id(self);
        if claimed != &computed {
            return Err(format!(
                "snapshot_id {claimed} is not the id of this report's own inputs \
                 (they hash to {computed}): the manifest, the configuration or the \
                 provenance was changed after the report was written",
            ));
        }
        Ok(())
    }

    /// Every report — empty or not — must carry the configuration its analysis
    /// ran with, so a verifier can rebuild the options and reproduce it. Absent,
    /// only the file hashes can be checked, which is not verification of what
    /// the report claims: for a non-empty report it leaves the metrics, scores
    /// and hotspots unchecked, and for an EMPTY one it leaves "I found nothing"
    /// unchecked against the current root.
    fn check_reproducible(&self) -> Result<(), String> {
        if self.configuration().is_none() {
            return Err(
                "report carries no analyzer_provenance.configuration: it cannot be reproduced, \
                 so the report cannot be verified — its source-derived fields (or, for an empty \
                 report, its emptiness) cannot be checked against the current root, and only its \
                 file hashes could be re-checked, which is a narrower question"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Fields the report derives from other fields it carries must agree with
    /// them. Every entity a hotspot ranks, and every entity a metrics row
    /// describes, must appear in `entities`: a report cannot rank or measure an
    /// entity it does not contain, and a report that does has been edited since
    /// it was produced.
    fn check_internal_consistency(&self) -> Result<(), String> {
        let names: std::collections::HashSet<&str> = self
            .entities
            .iter()
            .map(|entity| entity.qualified_name.as_str())
            .collect();
        for hotspot in &self.hotspots {
            if !names.contains(hotspot.entity.as_str()) {
                return Err(format!(
                    "a hotspot ranks entity `{}`, which is not among the report's entities: \
                     a report cannot rank an entity it does not contain",
                    hotspot.entity,
                ));
            }
        }
        for key in self.metrics_by_entity.keys() {
            if !names.contains(key.as_str()) {
                return Err(format!(
                    "metrics_by_entity has a row for `{key}`, which is not among the report's \
                     entities"
                ));
            }
        }
        Ok(())
    }

    /// The completeness summary says what the two gap lists say. A summary
    /// reading `complete` over a skipped file is the one lie a CI gate would
    /// believe, so it is refused before anything else is read.
    fn check_completeness(&self) -> Result<(), String> {
        let derived = Completeness::of(&self.skipped_files, &self.partial_analysis);
        match &self.completeness {
            Some(claimed) if *claimed != derived => Err(format!(
                "report's `completeness` says {:?} with {} skipped and {} partial, but its \
                 lists hold {} skipped file(s) and {} partial note(s)",
                claimed.state,
                claimed.skipped_files.values().sum::<usize>(),
                claimed.partial_analysis.values().sum::<usize>(),
                self.skipped_files.len(),
                self.partial_analysis.len(),
            )),
            _ => Ok(()),
        }
    }

    /// The report says which schema it is written in, and this build reads
    /// it: its own, or an older one.
    ///
    /// AN OLDER REPORT IS STILL EVIDENCE. Its file hashes say which code it
    /// was taken of whatever the schema, and a report travels in evidence
    /// bundles that outlive the build that wrote them: refusing every older
    /// schema made each one unverifiable at the next upgrade. A NEWER schema
    /// is refused — it may carry claims this build cannot read, and so cannot
    /// check.
    fn check_schema_version(&self) -> Result<(), String> {
        if self.version.is_empty() {
            return Err(
                "report has no `version` field: refusing to verify a report whose schema is \
                 unknown"
                    .to_string(),
            );
        }
        match (
            schema_number(&self.version),
            schema_number(crate::REPORT_SCHEMA_VERSION),
        ) {
            (Some(written), Some(read)) if written <= read => Ok(()),
            _ => Err(format!(
                "report schema version {} is not one this build reads (it reads {} and older)",
                self.version,
                crate::REPORT_SCHEMA_VERSION,
            )),
        }
    }

    /// Whether the report is written in a schema older than this build's: its
    /// files can be checked, and a fresh analysis, written in this build's
    /// schema, cannot be compared with it field by field.
    pub fn is_of_an_older_schema(&self) -> bool {
        matches!(
            (schema_number(&self.version), schema_number(crate::REPORT_SCHEMA_VERSION)),
            (Some(written), Some(read)) if written < read
        )
    }

    /// A report that is not empty has a manifest to verify against.
    fn check_manifest_present(&self) -> Result<(), String> {
        if self.file_hashes.is_empty() {
            let mut claims = 0usize;
            self.for_each_claim(|_| {
                claims += 1;
                true
            });
            return Err(format!(
                "report carries {claims} claim(s) about source and other non-empty findings, \
                 but its `file_hashes` manifest is empty: there is nothing to verify against",
            ));
        }
        Ok(())
    }

    /// The three configuration rules, for every source file a configuration
    /// can re-point, in manifest order.
    fn check_config_selections(&self) -> Result<(), String> {
        let selections = selections_by_context(&self.config_selections)?;
        for path in self.file_hashes.keys() {
            let Some(context) = config_governed_context(path) else {
                continue;
            };
            let Some(selection) = selections.get(context) else {
                return Err(format!(
                    "report lists `{path}` but says nothing about which configuration \
                     governed `{context}`: without that record, a `tsconfig.json` added \
                     since cannot be told from one that was always there"
                ));
            };
            self.check_config_record(selection, context, &config_candidate_chain(context))?;
        }
        Ok(())
    }

    /// The same rules for every directory of Go source: a record for each,
    /// walking `go.mod` alone.
    fn check_module_selections(&self) -> Result<(), String> {
        let selections = selections_by_context(&self.module_selections)?;
        for path in self.file_hashes.keys() {
            let Some(context) = go_source_context(path) else {
                continue;
            };
            let Some(selection) = selections.get(context) else {
                return Err(format!(
                    "report lists `{path}` but says nothing about which `go.mod` governed \
                     `{context}`: without that record, a `go.mod` added since cannot be told \
                     from one that was always there"
                ));
            };
            self.check_config_record(selection, context, &module_candidate_chain(context))?;
        }
        Ok(())
    }

    /// The same rules for every directory of PHP source, walking
    /// `composer.json` alone.
    fn check_composer_selections(&self) -> Result<(), String> {
        let selections = selections_by_context(&self.composer_selections)?;
        for path in self.file_hashes.keys() {
            let Some(context) = source_context(path, ".php") else {
                continue;
            };
            let Some(selection) = selections.get(context) else {
                return Err(format!(
                    "report lists `{path}` but says nothing about which `composer.json` \
                     governed `{context}`: without that record, a `composer.json` added since \
                     cannot be told from one that was always there"
                ));
            };
            self.check_config_record(selection, context, &composer_candidate_chain(context))?;
        }
        Ok(())
    }
}

/// The records of one kind keyed by the directory each one governs.
fn selections_by_context(
    records: &[ConfigSelection],
) -> Result<BTreeMap<&str, &ConfigSelection>, String> {
    let mut selections: BTreeMap<&str, &ConfigSelection> = BTreeMap::new();
    for selection in records {
        // TWO records for one directory is two answers to one question, and
        // whichever a reader picks the other one said something else.
        if selections
            .insert(selection.context.as_str(), selection)
            .is_some()
        {
            return Err(format!(
                "report carries two configuration records for `{}`",
                selection.context,
            ));
        }
    }
    Ok(selections)
}

impl AnalysisReport {
    /// One directory's record: the candidates are the walk that produced the
    /// selection, the decision was made inside the root, and a selected config
    /// is hashed.
    fn check_config_record(
        &self,
        selection: &ConfigSelection,
        context: &str,
        chain: &[String],
    ) -> Result<(), String> {
        let expected = expected_candidates(selection, context, chain)?;
        if selection.candidates != expected {
            return Err(format!(
                "the configuration record for `{context}` does not list the places that \
                 decide it: {} path(s) recorded, {} in the walk that produced the \
                 selection",
                selection.candidates.len(),
                expected.len(),
            ));
        }
        // A DECISION MADE OUT OF REACH IS NOT A DECISION THIS ROOT CAN
        // CHECK. The report says so itself, and answering `ok` anyway would
        // be answering a narrower question than the one asked: the
        // configuration that governs this directory is not under `--root`,
        // so nothing here can tell whether it still says what it said. A
        // report made against a wider containment boundary — which is what
        // the HTTP server does — is verifiable from the root that
        // CONTAINS that configuration, and from no other.
        if selection.decided_outside_root {
            return Err(format!(
                "the configuration governing `{context}` sits outside the analysed root, \
                 so this report cannot be verified from it: nothing under `--root` says \
                 whether that configuration still resolves imports the way it did. \
                 Analyse and verify from a root that contains it."
            ));
        }
        self.check_selected_is_hashed(selection, context)
    }

    /// A selected configuration is one this report also hashed.
    fn check_selected_is_hashed(
        &self,
        selection: &ConfigSelection,
        context: &str,
    ) -> Result<(), String> {
        if let Some(selected) = &selection.selected {
            if !self.config_inputs.iter().any(|c| &c.path == selected) {
                return Err(format!(
                    "report says `{selected}` governed `{context}` but carries no hash \
                     for it, so that claim cannot be checked"
                ));
            }
        }
        Ok(())
    }

    /// Every claim resolves to the manifest.
    fn check_claims_covered(&self) -> Result<(), String> {
        // Counted while walking, and only a bounded SAMPLE is kept. Collecting
        // every uncovered claim to describe it is a second copy of the
        // document's attributions, sized by the untrusted report — and the
        // message only ever showed five of them.
        const SHOWN: usize = 5;
        let mut uncovered = 0usize;
        let mut sample: BTreeSet<String> = BTreeSet::new();
        self.for_each_claim(|claim| {
            if !self.covers(claim) {
                uncovered += 1;
                if sample.len() < SHOWN {
                    sample.insert(claim.describe());
                }
            }
            true
        });

        if uncovered > 0 {
            let shown: Vec<&str> = sample.iter().map(String::as_str).collect();
            return Err(format!(
                "report makes {} claim(s) about source absent from its `file_hashes` manifest, \
                 so those claims cannot be checked: {}{}",
                uncovered,
                shown.join(", "),
                if uncovered > shown.len() {
                    format!(" (and {} more)", uncovered - shown.len())
                } else {
                    String::new()
                },
            ));
        }
        Ok(())
    }
}

/// Line range of a single loop statement (for/while/loop), 1-indexed
/// inclusive. Span covers header + body. Consumers filtering for
/// "call inside loop body" can approximate by testing
/// `start_line < call_line <= end_line`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LoopSpan {
    pub start_line: u32,
    pub end_line: u32,
}

impl LoopSpan {
    /// The loop from `start_line` to `end_line`, both included.
    pub fn new(start_line: u32, end_line: u32) -> Self {
        Self {
            start_line,
            end_line,
        }
    }
}

impl RegexLiteral {
    /// `pattern`, written on `line` the way `origin` says, with no flags.
    pub fn new(pattern: impl Into<String>, line: u32, origin: RegexOrigin) -> Self {
        Self {
            pattern: pattern.into(),
            flags: String::new(),
            line,
            origin,
        }
    }
}

/// A regex found in a function body: its pattern, flags, line and how it was written.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RegexLiteral {
    /// Pattern source, capped at 200 chars.
    #[serde(deserialize_with = "bounded_string")]
    pub pattern: String,
    /// Flags string (`gimsuy`-style for JS/TS, `re.IGNORECASE`-style or
    /// flags arg for Python). Empty when no flags.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[serde(deserialize_with = "bounded_string")]
    pub flags: String,
    pub line: u32,
    pub origin: RegexOrigin,
}

/// How a regex was written in the source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RegexOrigin {
    /// `/.../<flags>` literal in JS/TS.
    Literal,
    /// `re.compile("...")` / `regexp.MustCompile("...")` call.
    CompileCall,
    /// `new RegExp("...")` call.
    NewRegexp,
}

/// `skip_serializing_if` for a count: zero is left out of the wire form.
fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// Strength of a dependency relationship.
/// Matches Python's DependencyInfo.strength: "strong", "weak", "circular".
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DependencyStrength {
    #[default]
    Strong,
    Weak,
    Circular,
}

/// Type of dependency relationship between entities.
/// Serialized as `"type"` to match Python's `DependencyInfo.type`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DependencyType {
    Imports,
    Calls,
    Extends,
    Implements,
    /// Cross-language FFI bridge (e.g. PyO3 `#[pyclass]` Rust → Python).
    #[serde(rename = "ffi")]
    Ffi,
    /// Middleware injects typed state into request context (e.g. extensions_mut().insert(T)).
    StateInject,
    /// Handler extracts typed state from request context (e.g. `extensions().get::<T>()`).
    StateExtract,
    /// Code reads an HTTP header by name (e.g. headers().get("X-Tenant-ID")).
    HeaderRead,
}

/// A dependency edge between two entities.
///
/// Field names match Python's `DependencyInfo` contract:
/// - `type` (serialized from `dep_type`) maps to Python's `type`
/// - `strength` is a string enum, not a float
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Dependency {
    #[serde(deserialize_with = "bounded_string")]
    pub source: String,
    /// What the SOURCE wrote: `./near`, `@app/db`, `express`. Never rewritten —
    /// a report says what the code says.
    #[serde(deserialize_with = "bounded_string")]
    pub target: String,
    /// Serialized as `"type"` to match Python's `DependencyInfo.type`.
    #[serde(rename = "type")]
    pub dep_type: DependencyType,
    #[serde(default)]
    pub strength: DependencyStrength,
    /// The file `target` names, when this analysis found it. Absent when it did
    /// not — `resolution` says which of the two reasons.
    ///
    /// The engine RESOLVED this and threw it away: the answer fed the internal
    /// metric graph (cycles, fan-in, fan-out) and the report published the raw
    /// specifier, so a consumer had to re-implement TypeScript's `paths` rules,
    /// Python's package walk and Rust's `pub use` hops to learn something
    /// already computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub resolved_target: Option<String>,
    /// What became of `target`. Absent on a report from a build that did not
    /// classify — a reader must treat that as "not said", never as "outside".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<DependencyResolution>,
    /// The line (1-based) of `source` the import statement starts on: `import`,
    /// `from … import`, `use`, `#include`, `with`, `using`, `require(…)`.
    ///
    /// The parser held the node and dropped its position, so an architecture
    /// rule broken by an import could name the file and not the line — the
    /// one place a reader had to go looking. Absent on an edge no statement
    /// wrote (a base type, a state-flow or bridge edge) and on a report from
    /// a build that did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// Optional extractor-supplied evidence about this edge, as structured
    /// JSON. The keys describe what the source wrote, not how the resolver
    /// placed it; the resolver never changes them. Empty means not recorded.
    #[serde(default, skip_serializing_if = "Metadata::is_empty")]
    #[serde(deserialize_with = "bounded_entity_metadata")]
    pub metadata: Metadata,
}

impl Dependency {
    /// An edge as an EXTRACTOR sees it: what the source wrote, and nothing
    /// about where it points.
    ///
    /// Resolution is decided later, when every file in the analysis is known —
    /// a per-file parse cannot say whether `./near` is in this tree. The two
    /// fields it leaves unset are filled once, in one place, rather than by
    /// twelve language extractors each guessing.
    pub fn declared(
        source: impl Into<String>,
        target: impl Into<String>,
        dep_type: DependencyType,
        strength: DependencyStrength,
    ) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            dep_type,
            strength,
            resolved_target: None,
            resolution: None,
            line: None,
            metadata: Metadata::default(),
        }
    }

    /// The same edge, written on `line` (1-based) of its source.
    #[must_use]
    pub fn at_line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self
    }
}

impl CallEdge {
    /// A call `caller` makes to `callee` as written, on `line_number` of
    /// `file_path`, with nothing decided about where it lands: the engine
    /// resolves it. `languages::call_edge` builds the same from a syntax
    /// node, column included.
    pub fn new(
        caller: impl Into<String>,
        callee: impl Into<String>,
        file_path: impl Into<String>,
        line_number: u32,
    ) -> Self {
        Self {
            caller: caller.into(),
            callee: callee.into(),
            file_path: file_path.into(),
            line_number,
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: None,
            declaration_line: None,
            open_reason: None,
        }
    }
}

/// What became of an import's target — the three things a raw specifier in a
/// report can mean, which used to share one shape.
///
/// `express`, `@app/db` and `./near` came back identical: the string the source
/// wrote. One was a package this analysis declines to follow, one was an alias
/// nothing here answered to, and one had been resolved to a file in this very
/// report. A reader could not tell a deliberate refusal from a gap — and an
/// unresolved import is indistinguishable from a bug when nothing says which.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DependencyResolution {
    /// It names a file in this analysis, and `resolved_target` is that file.
    InTree,
    /// It names THIS tree — a relative path, a crate-local route, an alias the
    /// project's own configuration claims — and nothing here answers to it. A
    /// gap in this report: the file is missing from the analysis, or the
    /// resolver could not follow the form.
    Unresolved,
    /// It names something this analysis does not follow: a package, a standard
    /// library, another module path. Out of scope by design — muundo reads the
    /// files it was given and resolves no registry.
    Outside,
}

impl DependencyResolution {
    /// The wire spelling, so a log line or a metric label uses the same token
    /// the report carries.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InTree => "in_tree",
            Self::Unresolved => "unresolved",
            Self::Outside => "outside",
        }
    }
}

/// An edge in the call graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CallEdge {
    #[serde(deserialize_with = "bounded_string")]
    pub caller: String,
    #[serde(deserialize_with = "bounded_string")]
    pub callee: String,
    #[serde(deserialize_with = "bounded_string")]
    pub file_path: String,
    pub line_number: u32,
    /// What became of `callee`. Absent on a report from a build that did not
    /// classify — a reader must treat that as "not said", never as "outside".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<CallResolution>,
    /// The LANGUAGE SERVER that placed this edge, when one did.
    ///
    /// Absent on an edge this crate resolved by reading the source, which is
    /// almost all of them. Present, it names what proved the binding, so a
    /// reader can tell a grammar's answer from a compiler's — and the server's
    /// version travels in `analyzer_provenance.resolvers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub resolved_by: Option<String>,
    /// WHICH RULE placed this edge — see [`Placement`]. Absent on an edge
    /// nothing placed, and on a report from a build that did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placed_by: Option<Placement>,
    /// THE NAME THE SOURCE WROTE, when resolution replaced it with another.
    ///
    /// `var express = require('..')` and then `express()` reaches a
    /// declaration called `createApplication`: the callee published is the
    /// declaration, and the token on that line is gone. Anything that reads a
    /// report back against the source — a reviewer, a diff, a harness keyed on
    /// the line — needs both. Absent where the two are the same, which is
    /// almost every edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub wrote: Option<String>,
    /// THE COLUMN the call's own name starts at, 1-based, paired with
    /// `line_number` on the same token.
    ///
    /// A line is not an occurrence: `d["k"](); d["k"] = b; d["k"]()` is two calls
    /// on one line reaching two different functions, and a report keyed on the
    /// line alone can only refuse to say which is which. Anything that reads a
    /// report back against the source — a reviewer, a per-site harness — needs
    /// the column for the same reason it needs `wrote`.
    ///
    /// Absent where the extractor does not record one: a synthetic edge, and a
    /// site whose line was computed rather than read off a node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    /// THE LINE OF THE ONE DECLARATION this edge reaches, where several share
    /// the callee's qualified name: an overload set.
    ///
    /// `JsonConvert.cs::JsonConvert::SerializeObject` is eight declarations,
    /// and a `callee` cannot say which. Where what the call passes — how many
    /// arguments, and the types the source writes for them — fits exactly one
    /// of them, that one's line is here, and `callee` with it names a
    /// declaration. Absent where the name is one declaration, and where the
    /// overload could not be told: a reader must then take the set, not a
    /// guess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_line: Option<u32>,
    /// WHY THE CALL STAYED OPEN, on an `undetermined` edge — see
    /// [`OpenReason`]. Absent on every other edge.
    ///
    /// `undetermined` alone says nothing was decided. A reader asking what
    /// would decide it — a type annotation, an import written out, a name the
    /// tree stops sharing with a built-in — needs to know which of those was
    /// missing, and a count per reason is what tells them where the open calls
    /// of a tree come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_reason: Option<OpenReason>,
}

/// What a call left `undetermined` was missing, read off what the source
/// writes for it.
///
/// Two endings carry the two families: `_unknown` where muundo does not know
/// a type, `_not_declared` where no file of the tree declares a name. The
/// rest name a construct. Each is a fact about the call site, never a guess
/// about where the call lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OpenReason {
    /// A method on a variable, a parameter or a literal whose type this
    /// analysis does not know: `res.end()`.
    ReceiverTypeUnknown,
    /// A method on what another call returned, and that return's type is not
    /// known: `request(app).get('/')`.
    ReturnTypeUnknown,
    /// A method on a field of `self` or `this` whose type is not known:
    /// `self.scope_manager.get_scope()`.
    FieldTypeUnknown,
    /// A bare name inside a type, or in Kotlin a script or a lambda with a
    /// receiver, that may be a member of the receiver the language supplies:
    /// `add(x)` in a Kotlin class.
    ImplicitReceiver,
    /// `self.x()` or `this.x()`, and no class of the caller's line declares
    /// `x`: `self.assertEqual` on a base this tree does not hold.
    SelfMemberNotDeclared,
    /// `T.f()` or `T::f()`, and the tree neither declares nor imports `T`:
    /// `Convert.ToInt64()`.
    QualifierNotDeclared,
    /// A bare name nothing in the tree declares or imports.
    NameNotDeclared,
    /// A name the language provides — `len`, `describe` — that the tree also
    /// declares, so the call may be either.
    BuiltinShadowed,
    /// A bare name the file may receive through an import of a whole module:
    /// `from m import *`, `import java.util.*`, `using System;`, Ada's `use`.
    WildcardImport,
    /// A call the source does not write: `for x in y` calls `__iter__`.
    ImplicitCall,
    /// Several declarations of the tree fit, and nothing written tells them
    /// apart: a method of a Rust trait several types implement.
    SeveralCandidates,
    /// The name is computed when the code runs: `obj['m']()`, `$this->$f()`.
    ComputedName,
    /// Code run from a string: `eval`, `exec`, `new Function`, `__import__`.
    Eval,
}

/// The wire spelling of each reason, IN THE ORDER THEY ARE DECLARED — a table
/// for the reason [`PLACEMENT_CODES`] is one.
const OPEN_REASON_CODES: [&str; 13] = [
    "receiver_type_unknown",
    "return_type_unknown",
    "field_type_unknown",
    "implicit_receiver",
    "self_member_not_declared",
    "qualifier_not_declared",
    "name_not_declared",
    "builtin_shadowed",
    "wildcard_import",
    "implicit_call",
    "several_candidates",
    "computed_name",
    "eval",
];

impl OpenReason {
    /// Every reason, in declaration order.
    pub const ALL: [OpenReason; 13] = [
        Self::ReceiverTypeUnknown,
        Self::ReturnTypeUnknown,
        Self::FieldTypeUnknown,
        Self::ImplicitReceiver,
        Self::SelfMemberNotDeclared,
        Self::QualifierNotDeclared,
        Self::NameNotDeclared,
        Self::BuiltinShadowed,
        Self::WildcardImport,
        Self::ImplicitCall,
        Self::SeveralCandidates,
        Self::ComputedName,
        Self::Eval,
    ];

    /// The wire spelling, so a log line or a metric label uses the same token
    /// the report carries.
    pub const fn code(self) -> &'static str {
        OPEN_REASON_CODES[self as usize]
    }
}

/// What became of a call's callee.
///
/// WITHOUT IT, A REFUSAL AND A GAP LOOK THE SAME. `Vec::new`, `unwrap` and a
/// call to a function this analysis never found all arrived as a bare string,
/// so "who calls this" could not say whether the silence was a decision or a
/// miss — and an impact claim built on it inherited the ambiguity. Imports were
/// given the same three-way answer for the same reason; see
/// [`DependencyResolution`].
///
/// The four are evidence, never a guess. A callee is only `Outside` when an
/// import this file writes says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CallResolution {
    /// `callee` is the qualified name of an entity in this analysis. This is
    /// the same membership the metric graph uses, so fan-in, fan-out, depth
    /// and hotspots are computed over exactly the edges marked this way.
    InTree,
    /// It arrives through an import that names something this analysis does not
    /// follow: a package, a standard library, another module path. Out of scope
    /// by design.
    Outside,
    /// It arrives through an import that names THIS tree — a relative path, an
    /// alias the project's own configuration claims — and nothing here answers
    /// to it. A gap in this report.
    Unresolved,
    /// No evidence either way. A method on a receiver whose type this analysis
    /// does not track, a language builtin, a macro: the call is real and where
    /// it lands is not established. The honest answer, and the one a caller
    /// must not read as "external".
    Undetermined,
    /// `callee` is a PARAMETER of the function around the call, and
    /// `declaration_line` is where that parameter is declared. The code that
    /// runs is whatever each caller passes, which no declaration in this
    /// tree need name: `onChange()` inside a component reaches the handler
    /// its parent handed it. It is not an entity and draws no edge in the
    /// metric graph; it is what the TypeScript checker answers for the same
    /// call, and more than `undetermined` says.
    Parameter,
    /// `callee` is a LOCAL of the scope around the call that holds a value
    /// this file does not write as a function: the result of a call, a value
    /// from elsewhere, a `let` typed with a function type. `declaration_line`
    /// is where the local is declared. `const api = ky.create(); api(url)`
    /// reaches whatever `api` holds, and the local is the one place the
    /// source names for it.
    Local,
    /// `callee` is a C or C++ function-like MACRO the tree defines: the
    /// preprocessor replaces the call with the macro's body before anything
    /// is compiled. Where the tree defines it once, `callee` is
    /// `<file>::<name>` and `declaration_line` the line of its `#define`;
    /// defined more than once, `callee` is the name alone. It is not an
    /// entity and draws no edge in the metric graph. `EXPECT_EQ(a, b)` and
    /// `JSON_THROW(e)` are calls the source writes and a compiler never sees.
    Macro,
}

impl CallResolution {
    /// The wire spelling, so a log line or a metric label uses the same token
    /// the report carries.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InTree => "in_tree",
            Self::Outside => "outside",
            Self::Unresolved => "unresolved",
            Self::Undetermined => "undetermined",
            Self::Parameter => "parameter",
            Self::Local => "local",
            Self::Macro => "macro",
        }
    }
}

/// WHICH RULE placed a call, so a reader can weigh the answer.
///
/// [`CallResolution`] says what became of a callee; this says how that was
/// decided. The two are different questions and the second one is what tells a
/// reader whether to trust the first: `in_tree` read off an `import` the file
/// writes is not the same evidence as `in_tree` chosen because the name was
/// unique, and a report that says only `in_tree` cannot be filtered.
///
/// Each rule's measured precision, against each language's own compiler, is
/// published in `docs/MEASUREMENTS.md`. That is the point of the field: a
/// consumer who needs certainty keeps the families measured at 1.000 and
/// treats the rest as leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Placement {
    /// A declaration in the caller's OWN FILE.
    CallersFile,
    /// A scope the callee writes, resolved inside this file.
    LocalScope,
    /// Followed an import, a `with`, a `using`, a module binding.
    Import,
    /// A namespace or package path the call writes out.
    Package,
    /// `self`, `this`, or a named enclosing instance.
    SelfReceiver,
    /// A base class, an implemented interface, a supertype.
    Inheritance,
    /// The type the source WRITES for the receiver.
    WrittenType,
    /// What the previous call in a chain declares it returns.
    ReturnType,
    /// The only declaration of that name the caller can SEE.
    VisibleUnique,
    /// The only declaration of that name in the whole tree — the weakest
    /// family, and off unless `--bind-unique-names` asks for it.
    UniqueName,
    /// An Ada bare name judged to BE a call rather than a variable read.
    BareName,
    /// Nothing in this tree declares the name, nor the receiver it is written
    /// on, so the call left. A claim, and the one measured wrong most often.
    NothingDeclaresIt,
    /// The function a caller PASSES for this parameter. `is_binary(stream)`
    /// inside a function whose callers all pass `_is_binary_reader` for that
    /// position reaches it — evidence written at the call site rather than at
    /// the call.
    Argument,
    /// The scope around the call binds the name to a PARAMETER, and nothing
    /// in this file says what that parameter holds. The edge's resolution is
    /// then [`CallResolution::Parameter`], with the parameter's line.
    Parameter,
    /// The scope around the call binds the name to a LOCAL holding a value
    /// no declaration in this file names. The edge's resolution is then
    /// [`CallResolution::Local`], with the local's line.
    Local,
    /// The one entity of the tree exported under the symbol the call names,
    /// as a language module declares both: a linker's answer.
    Linked,
}

/// The wire spelling of each family, IN THE ORDER THEY ARE DECLARED.
///
/// A table and not a `match`: sixteen arms is a list, and the complexity
/// ceiling this repository holds itself to counts arms as decisions. The
/// order is the contract, and `every_edge_says_how_it_was_placed` pins every
/// spelling against it.
const PLACEMENT_CODES: [&str; 16] = [
    "callers_file",
    "local_scope",
    "import",
    "package",
    "self_receiver",
    "inheritance",
    "written_type",
    "return_type",
    "visible_unique",
    "unique_name",
    "bare_name",
    "nothing_declares_it",
    "argument",
    "parameter",
    "local",
    "linked",
];

impl Placement {
    /// The wire spelling, so a log line or a metric label uses the same token
    /// the report carries.
    pub const fn code(self) -> &'static str {
        PLACEMENT_CODES[self as usize]
    }
}

/// Per-entity graph metrics.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct GraphMetrics {
    pub fan_in: u32,
    pub fan_out: u32,
    pub cyclomatic_complexity: u32,
    pub depth: u32,
}

/// Fragility level classification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum FragilityLevel {
    Low,
    Medium,
    High,
    Critical,
}

/// Fragility score for the analyzed codebase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FragilityScore {
    pub score: f32,
    pub level: FragilityLevel,
    #[serde(deserialize_with = "bounded_strings")]
    pub risk_factors: Vec<String>,
}

/// The four measurements behind [`RiskIndex`], each `0.0`–`1.0` and each
/// published so the combined number can be taken apart.
///
/// This is the half [`FragilityScore`] never had: it publishes one figure whose
/// terms are invisible, so "0.20" cannot be read as "0.185 of undocumented code
/// and 0.017 of everything structural" — which is what it was on one real Rust workspace.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RiskComponents {
    /// Cyclomatic complexity: the worst function and how many are difficult.
    pub complexity: f32,
    /// Average file-to-file fan-out.
    pub coupling: f32,
    /// Import cycles between files.
    pub cycles: f32,
    /// `1.0 - doc_coverage`.
    pub documentation: f32,
}

/// A combined maintenance-risk index — higher is worse, `0.0`–`1.0`.
///
/// Published BESIDE [`FragilityScore`], not instead of it. Fragility keeps its
/// meaning and its consumers; this weighs the same coupling and cycles against
/// two things fragility does not balance — cyclomatic complexity, which it
/// ignores entirely, and documentation, which in practice supplies almost all
/// of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RiskIndex {
    pub score: f32,
    /// The same four bands as fragility, so there is one vocabulary.
    pub level: FragilityLevel,
    pub components: RiskComponents,
    /// The components that drove the score, named.
    #[serde(deserialize_with = "bounded_strings")]
    pub risk_factors: Vec<String>,
}

/// `doc_coverage` and `risk_index` again, over production code only.
///
/// Measured on muundo itself, most entities were tests, and a test named as a
/// sentence carries no doc comment: the whole tree read 47 % documented where
/// its production code was 72 %. Both figures are true of the tree, so both are
/// published.
///
/// Production code is every entity without `non_production`. `complexity` and
/// `documentation` are computed over it alone. `coupling` and `cycles` stay the
/// whole tree's: they are measured between FILES, and an import cycle through a
/// test file is still a cycle in the tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ProductionScores {
    /// How many entities carry no `non_production`.
    pub entities: u32,
    /// Share of the assessed production entities that carry documentation.
    /// `None` when none was assessed, as for the whole-tree `doc_coverage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_coverage: Option<f32>,
    /// [`RiskIndex`] over production code. `None` when its inputs were not
    /// measured, as for the whole-tree index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_index: Option<RiskIndex>,
}

/// A detected hotspot in the codebase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Hotspot {
    #[serde(deserialize_with = "bounded_string")]
    pub entity: String,
    pub score: f32,
    #[serde(deserialize_with = "bounded_strings")]
    pub reasons: Vec<String>,
}

impl Hotspot {
    /// `entity`, scored `score` for `reasons`.
    pub fn new(entity: impl Into<String>, score: f32, reasons: Vec<String>) -> Self {
        Self {
            entity: entity.into(),
            score,
            reasons,
        }
    }
}

/// A source file that was discovered during the walk and is NOT in the report.
///
/// It failed to parse, could not be decoded, or was refused by the containment
/// check. Nothing about it reached `entities`, `call_edges` or `file_hashes`,
/// so every count in the report is a count over the files that are left.
///
/// This is the sibling of [`PartialAnalysisNote`] and the two are not
/// interchangeable: a skipped file is a WHOLE FILE that is absent, a note is a
/// STAGE that stopped early on files that were read. A report can have one and
/// not the other, which is why completeness means both are empty — see
/// [`AnalysisReport::is_complete`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SkippedFile {
    /// Path of the file that could not be analyzed.
    #[serde(deserialize_with = "bounded_string")]
    pub path: String,
    /// Human-readable reason the file was skipped (parse error, containment
    /// violation, etc.). PROSE: it may be reworded, and nothing branches on it.
    #[serde(deserialize_with = "bounded_string")]
    pub reason: String,
    /// The machine code for that reason — what a caller branches on.
    ///
    /// Absent only on a report from a build that had no code for this skip; a
    /// reader must treat absence as "unclassified", never as "harmless".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<SkipReason>,
}

impl SkippedFile {
    /// `path`, left out for `code`, with `reason` as the sentence.
    pub fn new(path: impl Into<String>, code: SkipReason, reason: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            reason: reason.into(),
            reason_code: Some(code),
        }
    }
}

/// A file the analysis READ that is not source: the configuration that decided
/// how imports resolve.
///
/// WHY IT IS IN THE MANIFEST. `verify` re-reads what the report says it read and
/// answers "unchanged" or "changed". It read source files only — and a
/// TypeScript `tsconfig.json` decides what `@app/db` points at. Repoint one
/// alias, or edit a config an analysed one inherits with `extends`, and every
/// dependency and call edge that crossed that alias is different while every
/// source byte is identical: the old report still verified, with a clean
/// verdict, describing a graph that no longer exists.
///
/// SOURCE AND CONFIGURATION ARE KEPT APART on purpose. A config is not a file
/// the report has entities for; it never appears in `file_hashes`, no claim is
/// attributed to it, and `check_verifiable` does not ask claims to resolve to
/// one. It is an INPUT: hashed, re-read, and compared, and nothing more.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConfigInput {
    /// Path relative to the analysis anchor, in the report's one alphabet —
    /// the same spelling rule as a `file_hashes` key, so a verifier resolves it
    /// against `--root` exactly as it resolves a source file.
    ///
    /// A configuration ABOVE the analysis root has no such spelling and is
    /// never listed here; the report says so in `partial_analysis` instead. An
    /// absolute path would be a path only the analysing machine can resolve —
    /// unverifiable anywhere else, and a disclosure of that machine's layout.
    #[serde(deserialize_with = "bounded_string")]
    pub path: String,
    /// BLAKE3 hex digest of the bytes that were consumed.
    #[serde(deserialize_with = "bounded_string")]
    pub hash: String,
    /// What the file is to resolution.
    pub kind: ConfigInputKind,
}

/// The paths a nearest-configuration walk examines for `context`, in order,
/// from the directory itself up to the analysed root.
///
/// ONE definition of the rule. The engine walks it; a verifier re-derives it to
/// check that a report did not shorten a record — a hostile document that lists
/// no candidates and names a config at the root would otherwise pass while a
/// nearer one, added since, quietly governs everything below it.
///
/// `context` is a report path (`/`-separated, relative to the analysed root);
/// the empty string is the root itself.
pub fn config_candidate_chain(context: &str) -> Vec<String> {
    // `tsconfig.json` before `jsconfig.json`, in each directory, walking up.
    // The order matters: it is what decides which of two present files wins.
    candidate_chain(context, &["tsconfig.json", "jsconfig.json"])
}

/// The paths the nearest-`go.mod` walk examines for `context`: `go.mod` in
/// the directory, then in each parent, up to the analysed root — Go's own
/// rule for which module a package belongs to.
pub fn module_candidate_chain(context: &str) -> Vec<String> {
    candidate_chain(context, &["go.mod"])
}

/// The paths the nearest-`composer.json` walk examines for `context`, the
/// same walk: the `composer.json` nearest a PHP file is the project it
/// belongs to, and its `autoload` map says which file holds a class.
pub fn composer_candidate_chain(context: &str) -> Vec<String> {
    candidate_chain(context, &["composer.json"])
}

/// `names` in `context` and in each of its parents, up to the analysed root.
fn candidate_chain(context: &str, names: &[&str]) -> Vec<String> {
    let mut chain = Vec::new();
    let mut dir = context.trim_end_matches('/');
    loop {
        for name in names {
            chain.push(if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            });
        }
        if dir.is_empty() {
            break;
        }
        dir = match dir.rsplit_once('/') {
            Some((parent, _)) => parent,
            None => "",
        };
    }
    chain
}

/// How the nearest configuration was decided for ONE directory of source.
///
/// The configs in `config_inputs` say what the aliases meant. This says why
/// THOSE were the ones consulted — and it is the half that makes a verdict
/// mean something a day later. A `tsconfig.json` that did not exist when the
/// report was made becomes the nearest one for everything under its directory
/// the moment somebody adds it: every alias below resolves elsewhere, and every
/// file and config the report listed is still byte for byte what it was.
///
/// A verifier checks both halves: the places that were empty are still empty,
/// and the chosen file still hashes to what the report says. It does not have
/// to TRUST this list either — [`AnalysisReport::check_verifiable`] derives
/// which directories must have a record from the source the report claims to
/// have read, and re-derives the candidate chain from the fixed rule, so a
/// record that was deleted or shortened is refused rather than believed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConfigSelection {
    /// The directory this decision governs, relative to the analysis anchor.
    /// The empty string is the analysed root itself.
    #[serde(deserialize_with = "bounded_string")]
    pub context: String,
    /// The paths examined and found to hold NO directory entry, in the order
    /// they were examined: `<dir>/tsconfig.json`, `<dir>/jsconfig.json`, then
    /// the same two in each parent, up to the analysed root.
    ///
    /// A path that held something unusable is NOT here — an entry that exists
    /// is not an absence, and a verifier asserting it is still missing would be
    /// asserting something that was never true. Those are named in
    /// `partial_analysis`, and a report carrying one is not complete.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_strings")]
    pub candidates: Vec<String>,
    /// The configuration that governs this directory. `None` means none does,
    /// as far as this analysis was allowed to look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub selected: Option<String>,
    /// The decision reached above the analysed root — possible only when the
    /// containment boundary is wider than the root, which is what a server
    /// does. This report cannot name what governs the directory and
    /// verification cannot check it; the report says so in `partial_analysis`
    /// and does not call itself complete.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub decided_outside_root: bool,
}

/// Which resolution configuration a [`ConfigInput`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigInputKind {
    /// A `tsconfig.json`.
    TsConfig,
    /// A `jsconfig.json`.
    JsConfig,
    /// A file reached through an `extends` chain under another name.
    Extended,
    /// A Go `go.mod`: the module path it names is what makes an import path
    /// a package of this tree.
    GoMod,
    /// A `package.json`: the `main` it names is the file a `require` of its
    /// directory loads.
    PackageJson,
    /// A Composer `composer.json`: the PSR-4 prefixes of its `autoload` and
    /// `autoload-dev` say which file holds a class.
    ComposerJson,
}

impl ConfigInputKind {
    /// The wire spelling, so a binding or a log line uses the token the
    /// report carries.
    pub const fn code(self) -> &'static str {
        match self {
            Self::TsConfig => "ts_config",
            Self::JsConfig => "js_config",
            Self::Extended => "extended",
            Self::GoMod => "go_mod",
            Self::PackageJson => "package_json",
            Self::ComposerJson => "composer_json",
        }
    }
}

/// WHY a discovered file is not in the report, as a stable machine code.
///
/// The prose beside it is for a person and is free to be reworded; this is what
/// a caller compares. The HTTP server used to decide whether a skip was a
/// SECURITY refusal by searching the sentence for the word "containment", so
/// rewording one sentence silently downgraded an escape to a routine skip, and
/// the sentence had to keep naming the boundary — a path on the server — for
/// the match to work. One value now carries the decision, and the sentence
/// carries no path.
///
/// A code is never re-spelled once published — a consumer compares it, and a
/// rename is a silent behaviour change on their side. New ones may be added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SkipReason {
    /// The path resolved OUTSIDE the containment boundary.
    ContainmentEscape,
    /// The file that was opened is not the in-tree file it was admitted as —
    /// something replaced it between the check and the read.
    ContainmentSwap,
    /// The open itself was refused under containment (no symlink is followed at
    /// the final component, and the handle is re-checked before any read).
    ContainmentOpenRefused,
    /// The path could not be resolved at all: a symlink with no target, or a
    /// component that cannot be read.
    UnresolvablePath,
    /// The entry is not a regular file (a directory, FIFO, device or socket).
    NotARegularFile,
    /// The path has no spelling muundo can carry in a report — see
    /// [`crate::source_path::PathRejection`].
    UnnamablePath,
    /// It resolves outside the ANALYSIS root while staying inside the
    /// containment boundary — a link out of the requested directory, admitted
    /// by a broader sandbox. Not a sandbox escape: the file is inside what the
    /// caller was authorised to read, and it is skipped because the report has
    /// no name for it, not because reading it was forbidden.
    OutsideAnalysisRoot,
    /// Larger than the per-file size limit.
    FileTooLarge,
    /// Metadata or content could not be read.
    Unreadable,
    /// A second in-tree name for a file already admitted under its real path.
    DuplicateAlias,
    /// The directory walk failed on this path, so part of the tree was never
    /// enumerated.
    DiscoveryError,
    /// Discovery stopped here: the directory is on a different filesystem.
    MountBoundary,
    /// The file was read but could not be decoded or parsed.
    ParseError,
    /// The file parsed, but its code nests deeper than the per-file limit:
    /// every pass that climbs or descends the tree would grow with that depth.
    NestedTooDeep,
}

impl SkipReason {
    /// Whether this skip is a CONTAINMENT refusal — a path in the analysed tree
    /// escaping the sandbox, or being swapped under the reader. A server treats
    /// these as a security event; every other code is ordinary partiality.
    ///
    /// A path that merely cannot be resolved (a dangling symlink) is NOT one:
    /// nothing was reached, and refusing a whole analysis for a broken link in
    /// a checkout would be a denial dressed as a security answer.
    pub const fn is_containment(self) -> bool {
        matches!(
            self,
            Self::ContainmentEscape | Self::ContainmentSwap | Self::ContainmentOpenRefused
        )
    }

    /// The sentence published for this code. PATH-FREE by construction: it names
    /// no file, no boundary and no machine, so it can be returned to a caller
    /// that is not entitled to know the server's layout.
    pub const fn public_reason(self) -> &'static str {
        self.row().public_reason
    }

    /// This code's row of [`SKIP_REASON_ROWS`].
    const fn row(self) -> &'static SkipReasonRow {
        &SKIP_REASON_ROWS[self as usize]
    }

    /// Every code there is.
    ///
    /// The published list is a test: a code a report can carry and the
    /// reference does not explain is a code a reader cannot act on. The match inside is exhaustive on purpose — add a
    /// variant and this stops compiling, naming the one that was forgotten,
    /// instead of quietly returning a short list that makes the guard pass.
    pub fn all() -> &'static [SkipReason] {
        /// Compile-time guard: exhaustive, so a new variant does not compile until
        /// it is added to the list below.
        fn _every_variant_is_listed_below(s: SkipReason) {
            match s {
                SkipReason::ContainmentEscape
                | SkipReason::ContainmentSwap
                | SkipReason::ContainmentOpenRefused
                | SkipReason::UnresolvablePath
                | SkipReason::NotARegularFile
                | SkipReason::UnnamablePath
                | SkipReason::OutsideAnalysisRoot
                | SkipReason::FileTooLarge
                | SkipReason::Unreadable
                | SkipReason::DuplicateAlias
                | SkipReason::DiscoveryError
                | SkipReason::MountBoundary
                | SkipReason::ParseError
                | SkipReason::NestedTooDeep => (),
            }
        }
        &[
            SkipReason::ContainmentEscape,
            SkipReason::ContainmentSwap,
            SkipReason::ContainmentOpenRefused,
            SkipReason::UnresolvablePath,
            SkipReason::NotARegularFile,
            SkipReason::UnnamablePath,
            SkipReason::OutsideAnalysisRoot,
            SkipReason::FileTooLarge,
            SkipReason::Unreadable,
            SkipReason::DuplicateAlias,
            SkipReason::DiscoveryError,
            SkipReason::MountBoundary,
            SkipReason::ParseError,
            SkipReason::NestedTooDeep,
        ]
    }

    /// The wire spelling, so a log line or a metric label uses the SAME token a
    /// report carries instead of a second, drifting copy.
    pub const fn code(self) -> &'static str {
        self.row().code
    }
}

/// The code and the published sentence of one [`SkipReason`].
struct SkipReasonRow {
    /// The variant this row describes. Read only by the compile-time check
    /// below, which refuses a row that is not at its variant's position.
    reason: SkipReason,
    /// The wire spelling — see [`SkipReason::code`].
    code: &'static str,
    /// The path-free sentence — see [`SkipReason::public_reason`].
    public_reason: &'static str,
}

/// One row per [`SkipReason`], IN DECLARATION ORDER: [`SkipReason::row`]
/// indexes this table by the variant's position.
///
/// One table rather than two `match`es, so a code and its sentence are written
/// side by side and read from one place.
const SKIP_REASON_ROWS: &[SkipReasonRow] = &[
    SkipReasonRow {
        reason: SkipReason::ContainmentEscape,
        code: "containment_escape",
        public_reason: "path resolves outside the containment boundary",
    },
    SkipReasonRow {
        reason: SkipReason::ContainmentSwap,
        code: "containment_swap",
        public_reason: "the opened file is not the in-tree file it was admitted as —                  possible symlink swap; refusing to read",
    },
    SkipReasonRow {
        reason: SkipReason::ContainmentOpenRefused,
        code: "containment_open_refused",
        public_reason: "refused to open under containment: the final path component is a                  symlink, or the file could not be opened",
    },
    SkipReasonRow {
        reason: SkipReason::UnresolvablePath,
        code: "unresolvable_path",
        public_reason: "path cannot be resolved (a symlink with no target, or an unreadable component)",
    },
    SkipReasonRow {
        reason: SkipReason::NotARegularFile,
        code: "not_a_regular_file",
        public_reason: "not a regular file",
    },
    SkipReasonRow {
        reason: SkipReason::UnnamablePath,
        code: "unnamable_path",
        public_reason: "the path has no spelling this report can carry",
    },
    SkipReasonRow {
        reason: SkipReason::OutsideAnalysisRoot,
        code: "outside_analysis_root",
        public_reason: "path resolves outside the analysis root",
    },
    SkipReasonRow {
        reason: SkipReason::FileTooLarge,
        code: "file_too_large",
        public_reason: "file exceeds the per-file size limit",
    },
    SkipReasonRow {
        reason: SkipReason::Unreadable,
        code: "unreadable",
        public_reason: "the file could not be read",
    },
    SkipReasonRow {
        reason: SkipReason::DuplicateAlias,
        code: "duplicate_alias",
        public_reason: "a second name for a file already analysed under its real path",
    },
    SkipReasonRow {
        reason: SkipReason::DiscoveryError,
        code: "discovery_error",
        public_reason: "the directory walk failed here",
    },
    SkipReasonRow {
        reason: SkipReason::MountBoundary,
        code: "mount_boundary",
        public_reason: "discovery stops at a mount boundary",
    },
    SkipReasonRow {
        reason: SkipReason::ParseError,
        code: "parse_error",
        public_reason: "the file could not be decoded or parsed",
    },
    SkipReasonRow {
        reason: SkipReason::NestedTooDeep,
        code: "nested_too_deep",
        public_reason: "the code nests deeper than the per-file limit",
    },
];

// A row out of place would give a code another code's sentence and still
// compile, so the build refuses it.
const _: () = {
    let mut i = 0;
    while i < SKIP_REASON_ROWS.len() {
        assert!(SKIP_REASON_ROWS[i].reason as usize == i);
        i += 1;
    }
};

/// A structured record that some analysis stage did NOT run to completion — a
/// configured limit truncated it. Lets a consumer distinguish a genuinely empty
/// result from one that only LOOKS complete because it was cut short, instead of
/// that signal living solely in a stderr log line.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PartialAnalysisNote {
    /// Machine-readable stage identifier, e.g. `"state_flow_pairs"`.
    #[serde(deserialize_with = "bounded_string")]
    pub stage: String,
    /// Human-readable explanation of what was truncated and how to raise the cap.
    #[serde(deserialize_with = "bounded_string")]
    pub detail: String,
    /// The one file the note is about, when it is about one: a file the
    /// parser had to recover is partial, the rest of the tree is not. Absent
    /// when the stage spans the analysis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub file: Option<String>,
}

/// Type of FFI bridge binding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum BridgeType {
    PyClass,
    PyFunction,
    PyModule,
}

/// A cross-language binding point discovered via FFI macro analysis.
///
/// Connects a Rust symbol to its Python-visible name/module, enabling
/// cross-language dependency edges in the graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct BridgeNode {
    /// Rust-side qualified name (e.g. "lib.rs::PyChunker").
    #[serde(deserialize_with = "bounded_string")]
    pub rust_qualified_name: String,
    /// Python-visible name (e.g. "Chunker") — from `#[pyclass(name = "...")]`.
    #[serde(deserialize_with = "bounded_string")]
    pub python_name: String,
    /// Python module this symbol is registered in (e.g. "acme_rag").
    #[serde(deserialize_with = "bounded_string")]
    pub python_module: String,
    pub bridge_type: BridgeType,
    #[serde(deserialize_with = "bounded_string")]
    pub file_path: String,
    pub line_number: u32,
    /// Methods exposed via `#[pymethods]` on this class.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub methods: Vec<BridgeMethod>,
}

/// A single method exposed across the FFI boundary via `#[pymethods]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct BridgeMethod {
    /// Rust method name (e.g. "chunk").
    #[serde(deserialize_with = "bounded_string")]
    pub rust_name: String,
    /// Python-visible method name (may differ if `#[pyo3(name = "...")]`).
    #[serde(deserialize_with = "bounded_string")]
    pub python_name: String,
    pub line_number: u32,
}

/// Type of state-flow point in HTTP middleware/handler chains.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StateFlowType {
    /// `extensions_mut().insert(T)` — state injection.
    Inject,
    /// `extensions().get::<T>()` or typed extractor — state extraction.
    Extract,
    /// `headers().get("Name")` — header read.
    HeaderRead,
}

/// Which state-flow extraction strategy produced a given point.
///
/// - `Evidence`: principle-based extraction, requires explicit signals (type annotations,
///   framework markers, decorators) before emitting a point. Low false-positive rate.
/// - `Inversion`: heuristic extraction, emits candidates broadly then downgrades on counter-
///   evidence. Higher recall, higher false-positive rate. TypeScript-only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StateFlowStrategy {
    #[default]
    Evidence,
    Inversion,
}

/// Confidence tier assigned by the resolver when matching an inject/extract pair.
///
/// - `None`: resolver has not yet classified this point (default for freshly-extracted points).
/// - `High`: there is a call-graph path from the injector to the extractor.
/// - `Medium`: no call-graph path, but the two points are in the same file or same
///   immediate parent directory (module-proximate).
/// - `Low`: neither reachable nor proximate — only matching key/type name. Advisory only,
///   never becomes a main-graph dependency edge.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MatchTier {
    #[default]
    None,
    High,
    Medium,
    Low,
}

/// Signal bundle attached to every `StateFlowPoint`.
///
/// Signals record *why* an extractor believed a given code location is a state-flow
/// point. Downstream consumers (CodeReview, blast-radius, etc.) use these to rank
/// findings and surface `escapes_via_any_cast` as a deliberate anti-pattern warning.
///
/// All languages populate signals; most languages have a fixed set of signal values
/// that reflect their language/framework reality (e.g. Rust is always typed).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct StateFlowSignals {
    /// The target (request, ctx, etc.) has an explicit non-`any` type annotation.
    pub has_explicit_type: bool,
    /// The state key is a string literal (Hono `c.set('user', …)`, Koa `ctx.state.user`).
    pub key_is_string_literal: bool,
    /// The point is detected inside a typed framework (NestJS, Actix, Axum, ASP.NET, etc.).
    pub inside_typed_framework: bool,
    /// Filled by the resolver: true when this point matched an inject↔extract counterpart.
    pub matched_to_counterpart: bool,
    /// The target expression contains an `as any` cast (TypeScript escape hatch).
    pub escapes_via_any_cast: bool,
    /// Which strategy produced this point.
    pub strategy: StateFlowStrategy,
    /// Filled by the resolver: the confidence tier assigned to this point's match.
    /// `None` when the resolver has not yet run, or when no match exists.
    #[serde(default)]
    pub match_tier: MatchTier,
}

impl StateFlowSignals {
    /// Signals for typed-framework languages (Rust, Java, C#) where the type is always
    /// explicit and the framework is always typed.
    pub fn typed_framework() -> Self {
        Self {
            has_explicit_type: true,
            key_is_string_literal: false,
            inside_typed_framework: true,
            matched_to_counterpart: false,
            escapes_via_any_cast: false,
            strategy: StateFlowStrategy::Evidence,
            match_tier: MatchTier::None,
        }
    }

    /// Signals for Go: typed framework, but `context.WithValue` with a string-literal key
    /// is idiomatic. Caller sets `key_is_string_literal` per-call.
    pub fn go_context(key_is_string_literal: bool) -> Self {
        Self {
            has_explicit_type: true,
            key_is_string_literal,
            inside_typed_framework: true,
            matched_to_counterpart: false,
            escapes_via_any_cast: false,
            strategy: StateFlowStrategy::Evidence,
            match_tier: MatchTier::None,
        }
    }
}

impl Default for StateFlowSignals {
    /// No signal set: the blank bundle a dynamic-language extractor starts from.
    fn default() -> Self {
        Self {
            has_explicit_type: false,
            key_is_string_literal: false,
            inside_typed_framework: false,
            matched_to_counterpart: false,
            escapes_via_any_cast: false,
            strategy: StateFlowStrategy::Evidence,
            match_tier: MatchTier::None,
        }
    }
}

/// What kind of agreement with the outside world a literal states.
///
/// Two today: an HTTP route and a database table. The question generalises —
/// a queue, a preference key are the same kind of fact — and the enum is
/// `#[non_exhaustive]`, so a consumer that matches on it with a `_` arm will
/// not break when the next one lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BoundaryKind {
    /// An HTTP route: the path both ends of a wire agree on.
    HttpRoute,
    /// A database table: the name the schema and every query agree on.
    DatabaseTable,
}

/// A contract this code names with something outside it.
///
/// The one thing in a codebase that survives being rewritten in another
/// language. Measured on a real Android application and its HarmonyOS port,
/// 9 % of class names and 16 % of method names survived; the routes matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BoundaryContract {
    pub kind: BoundaryKind,
    /// The HTTP method of a route, when the call site names one. `None` for a
    /// generic client — `request(…)`, `fetch(…)` — where it is genuinely
    /// unknown, and saying so is better than picking one; always `None`
    /// (`null`) for a database table, which has no method.
    #[serde(default)]
    pub method: Option<String>,
    /// What both sides would have to write. For an `http_route`, the route:
    /// no scheme, no host, no query, every placeholder reduced to `{}`. For a
    /// `database_table`, the table's name in lower case.
    #[serde(deserialize_with = "bounded_string")]
    pub value: String,
    #[serde(deserialize_with = "bounded_string")]
    pub file_path: String,
    pub line_number: u32,
}

/// A state injection/extraction point in an HTTP request flow.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct StateFlowPoint {
    pub flow_type: StateFlowType,
    /// The type being injected/extracted (e.g. "TenantContext") or header name.
    #[serde(deserialize_with = "bounded_string")]
    pub type_name: String,
    #[serde(deserialize_with = "bounded_string")]
    pub file_path: String,
    pub line_number: u32,
    /// Enclosing function's qualified name.
    #[serde(deserialize_with = "bounded_string")]
    pub enclosing_function: String,
    /// Signal bundle — why this point was identified and how it should be ranked.
    #[serde(default)]
    pub signals: StateFlowSignals,
}

/// Provenance metadata recorded at analysis time.
///
/// Captures the analyzer version, the tree-sitter runtime and the grammar
/// versions, so a consumer can determine exactly which parser stack produced a
/// given report.
///
/// The versions are the ones `Cargo.lock` RESOLVED — full semver, patch level
/// included — not the major.minor compatibility pins the build checks against.
/// They used to be the pins, so 0.25.10 and 0.25.11 both read as `0.25`: a
/// grammar patch changes what the parser sees, and two analyses that disagreed
/// carried byte-identical provenance. Distinguishing them is the whole purpose
/// of this record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AnalyzerProvenance {
    #[serde(deserialize_with = "bounded_string")]
    pub muundo_version: String,
    #[serde(deserialize_with = "bounded_string")]
    pub tree_sitter_version: String,
    #[serde(deserialize_with = "bounded_string_map")]
    pub grammar_versions: BTreeMap<String, String>,
    /// Any LANGUAGE SERVER this analysis asked, by name and version.
    ///
    /// A server's answer is a function of the tree, the toolchain and the
    /// project configuration — reproducible, unlike a language model's, but
    /// only while the server's identity travels with the report. Two runs
    /// under different toolchains would otherwise carry the same snapshot id
    /// and different content, and `verify` would pass on a report it should
    /// refuse. Empty on an analysis that asked nobody.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "bounded_string_map")]
    pub resolvers: BTreeMap<String, String>,
    /// Every LANGUAGE MODULE the binary registered, by language name and the
    /// module's build identity.
    ///
    /// A module is engine code that does not ship in this crate, so two
    /// binaries with the same `muundo_version` can read the same tree two ways.
    /// Its grammar's version is in `grammar_versions`, under the same name.
    /// Empty for a binary that registered none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "bounded_string_map")]
    pub language_modules: BTreeMap<String, String>,
    /// The PROGRAM that made the report, when it is not `muundo` itself: a
    /// binary built on the engine names itself here — see [`ProgramIdentity`].
    ///
    /// Absent on a report made by `muundo`, by the server, by MCP, by the
    /// Python module or by a library call. It is not an input of the analysis
    /// and is not in the snapshot id: the same tree, read by the same engine
    /// with the same language modules, is the same analysis whichever binary
    /// ran it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<ProgramIdentity>,
    #[serde(deserialize_with = "bounded_string")]
    pub analyzed_at: String,
    /// The options this analysis actually ran with — see [`AnalysisConfiguration`].
    ///
    /// It lives HERE and not beside it on the report, because a value written
    /// in two places is a value that will disagree with itself. Provenance is
    /// already "what produced this report", and the options are part of that.
    /// [`AnalysisReport::configuration`] is the short way to reach it.
    ///
    /// `None` means the report did not record it — a report from a version
    /// that pre-dates the field. It does NOT mean "every option at its
    /// default", and this must not be defaulted into one: a derived `Default`
    /// answers `include_call_graph: false`, `max_file_size: 0` and `plan: ""`,
    /// none of which any analysis ever ran with. `AnalyzeOptions::default()`
    /// would be a different lie — a report made with `--languages rust` and one
    /// made with no filter would both come back saying no filter.
    ///
    /// Absent is what happened. A consumer that needs to know can see that
    /// nobody said.
    #[serde(default)]
    pub configuration: Option<AnalysisConfiguration>,
}

/// The program that made a report: its name, its version, and what it chose
/// to record beside them — an application built on the engine.
///
/// Recorded once per process with [`crate::program::record`], before the first
/// analysis, by the binary that links the engine; `muundo_cli::run_with` does
/// it for a `Program`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ProgramIdentity {
    /// What the program is called: `my-analyzer`.
    #[serde(deserialize_with = "bounded_string")]
    pub name: String,
    /// Its version.
    #[serde(deserialize_with = "bounded_string")]
    pub version: String,
    /// What else the program records about the run, by key. Empty when it
    /// records nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "bounded_string_map")]
    pub details: BTreeMap<String, String>,
}

impl ProgramIdentity {
    /// The program `name`, at `version`, recording nothing else.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            details: BTreeMap::new(),
        }
    }

    /// The same program, also recording `value` under `key`.
    #[must_use]
    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.details.insert(key.into(), value.into());
        self
    }
}

/// The options an analysis actually ran with.
///
/// A report used to be silent about this, and two reports of the same tree that
/// say completely different things were indistinguishable. `--languages rust`
/// on a Python project yields no entities; so does a tree with no code in it.
/// `include_call_graph: false` yields no call edges; so does a project where
/// nothing calls anything. A consumer looking at the numbers could not tell
/// "muundo was told not to look" from "there is nothing there", and neither
/// could a reviewer reading the report six months later.
///
/// The containment root is deliberately NOT here. It is an absolute path on the
/// machine that ran the analysis, and the whole report is relativised precisely
/// so that path does not travel. Whether one was supplied is recorded instead —
/// that is the part a reader can act on.
///
/// There is deliberately no `Default`. Every field here is a FACT about a run
/// that happened, and there is no sensible value for "a run nobody described".
/// A report that did not record its options carries `None`; see
/// [`AnalyzerProvenance::configuration`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AnalysisConfiguration {
    /// Language filter as the engine resolved it: sorted, de-duplicated, and
    /// expanded from whatever the caller typed. Empty means every grammar was
    /// tried, which is the default and NOT the same as "no language matched".
    #[serde(default)]
    #[serde(deserialize_with = "bounded_strings")]
    pub languages: Vec<String>,
    /// Whether the resolved call-edge list was included in the report. The
    /// call graph is always BUILT; this only says whether it was serialized,
    /// so `false` explains an empty `call_edges` that is not an absence.
    pub include_call_graph: bool,
    /// Whether documentation coverage was computed.
    pub include_doc_coverage: bool,
    /// Whether boundary contracts were collected.
    ///
    /// Recorded because an empty `boundary_contracts` otherwise has two
    /// meanings — "this codebase names no routes" and "nobody asked" — and a
    /// consumer cannot tell them apart. A replay reads it so `verify` does not
    /// fail on a difference the original analysis never had.
    #[serde(default)]
    pub boundary_contracts: bool,
    /// Whether `x.m()` was allowed to bind to the only declaration named `m`
    /// in the tree.
    ///
    /// Recorded because it changes what an `in_tree` edge MEANS. Every other
    /// one is proved by evidence the source writes; one bound this way is
    /// proved by the absence of an alternative, and a file added tomorrow can
    /// remove that proof without touching either end of the edge.
    #[serde(default)]
    pub bind_unique_names: bool,
    /// Which TypeScript state-flow extractor ran, spelled as the CLI spells it.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_string")]
    pub ts_stateflow_strategy: String,
    /// `full` or `fragility`. The fast plan skips call edges, metrics, hotspots
    /// and reachability, so their absence is a plan and not a finding.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_string")]
    pub plan: String,
    /// Per-file size cap in bytes. A file over it is in `skipped_files`.
    pub max_file_size: u64,
    /// Aggregate size cap in bytes across every admitted file.
    pub max_total_bytes: u64,
    /// Cap on how many files may be admitted.
    pub max_file_count: usize,
    /// Per-file cap on call text, in bytes. A file that reached it is in
    /// `partial_analysis` under `call_text_budget`.
    ///
    /// Written only when it differs from the default, so a report made with
    /// the default reads exactly as before; a report without it ran with the
    /// default.
    #[serde(
        default = "default_max_call_text_bytes",
        skip_serializing_if = "is_default_max_call_text_bytes"
    )]
    pub max_call_text_bytes: u64,
    /// Whether a containment root was supplied by the caller. The path itself
    /// is not recorded; see the type comment.
    pub containment_root_supplied: bool,
    /// Whether the walk descended THROUGH filesystem boundaries nested in the
    /// tree (the `--cross-filesystem` switch). It changes which files are
    /// considered — a nested mount is analysed rather than skipped — so a report
    /// cannot be faithfully reproduced without it. `#[serde(default)]` so a
    /// report from before this field was recorded reads as `false`, which is the
    /// setting almost every analysis ran with.
    #[serde(default)]
    pub cross_filesystem: bool,
}

/// The call-text cap a report that does not name one ran with.
fn default_max_call_text_bytes() -> u64 {
    crate::analyzer::DEFAULT_MAX_CALL_TEXT_BYTES
}

/// Whether `bytes` is that default, and so left out of the report.
fn is_default_max_call_text_bytes(bytes: &u64) -> bool {
    *bytes == crate::analyzer::DEFAULT_MAX_CALL_TEXT_BYTES
}

/// The name of the first key of a JSON object, read from its leading bytes.
///
/// Bytes rather than a parse, because this runs before the document is parsed
/// and must not consume it. `None` when the head does not start an object or
/// the key does not finish inside it — both of which mean "not an envelope",
/// and the ordinary parse then gives the ordinary error.
fn first_object_key(head: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i < head.len() && head[i].is_ascii_whitespace() {
        i += 1;
    }
    if head.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    while i < head.len() && head[i].is_ascii_whitespace() {
        i += 1;
    }
    if head.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let start = i;
    // No escape handling: a key spelled with one is not a key this looks for,
    // and stopping at the first backslash keeps it from running past the end.
    while i < head.len() && head[i] != b'"' && head[i] != b'\\' {
        i += 1;
    }
    (head.get(i) == Some(&b'"')).then(|| &head[start..i])
}

/// The analyzed file a name is about, or `None` when the name is not about one.
///
/// ONE rule for every caller, because the two that had their own disagreed. A
/// reported path is root-relative with `/` separators and a source file ends in
/// an extension THIS ENGINE ANALYSES, so `pkg/helper.py::helper` names a file
/// this report read. `pyo3::prelude`, `std::mem::take` and `header::X-Token`
/// name a crate, a namespace and a pseudo-node — none of which it read, and
/// none of which it can be asked to hash.
///
/// **"Has an extension" was not the test, and any dotted module name passed
/// it.** A Python module path is dotted, so `importlib.util::find_spec` was
/// read as the file `importlib.util` — extension `util` — and demanded a hash
/// for a file that does not exist. `verify` then refused the report, in the one
/// command whose whole purpose is to say a report is sound. Measured on four
/// codebases: 665 such claims in one, 407 in another, and in a third a single
/// call of this shape was enough to refuse the whole report.
/// Only an extension in [`is_supported_extension`](crate::parser::is_supported_extension)
/// makes a head file-shaped, which is the same list that decided what was read.
///
/// **Splitting at the FIRST `::` is only correct because a path can never
/// contain one.** `source_path::to_report_path` is the single place a native
/// path becomes a report path, and it refuses `::` precisely so this split
/// cannot land in the middle of a filename: `a::b.py::f` would otherwise be
/// read as the file `a`, which was never analysed and cannot be hashed, and the
/// finding would be attributed to it. The analyzer records such a file as
/// skipped at discovery, so it never reaches a name here.
fn analyzed_file_of(name: &str) -> Option<&str> {
    let (head, _) = name.split_once("::")?;
    if head.is_empty() {
        return None;
    }
    // A `/` is decisive: a report path uses it and a module name never does.
    // Otherwise the head is a bare filename only if what follows its last dot
    // is a language this engine reads.
    let looks_like_a_file = head.contains('/')
        || std::path::Path::new(head)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(crate::parser::is_supported_extension);
    looks_like_a_file.then_some(head)
}

/// A schema version as numbers, `0.1.0` as `[0, 1, 0]`; `None` for anything
/// that is not three numbers.
fn schema_number(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|p| p.parse::<u64>().ok());
    let number = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(number)
}

#[cfg(test)]
mod file_shape_tests {
    use super::analyzed_file_of;

    /// A dotted module name is not a file, however much its tail looks like an
    /// extension.
    ///
    /// This is the rule `verify` decides a claim by: a head it reads as a file
    /// must be in the manifest or the report is refused. Python module paths
    /// are dotted, so `importlib.util::find_spec` was read as a file named
    /// `importlib.util` with the extension `util` — a file that exists nowhere
    /// and can never be hashed. Every Python report carrying such a call was
    /// refused; one measured codebase was refused over a SINGLE edge.
    #[test]
    fn a_dotted_module_is_not_a_file_and_a_source_path_still_is() {
        for module in [
            "importlib.util::find_spec",
            "urllib.request::urlopen",
            "xml.etree::parse",
            "concurrent.futures.thread::submit",
            "os.path::join",
        ] {
            assert_eq!(
                analyzed_file_of(module),
                None,
                "{module} names a module, and nothing hashed it",
            );
        }

        // Unchanged: a real report path, with or without a directory.
        assert_eq!(
            analyzed_file_of("pkg/helper.py::helper"),
            Some("pkg/helper.py")
        );
        assert_eq!(analyzed_file_of("main.rs::main"), Some("main.rs"));
        assert_eq!(
            analyzed_file_of("app/routes.ts::get"),
            Some("app/routes.ts")
        );
        // A directory in the path decides on its own — an unreadable extension
        // there means a file that was skipped, not a module.
        assert_eq!(
            analyzed_file_of("docs/notes.txt::x"),
            Some("docs/notes.txt")
        );

        // Unchanged: namespaces and pseudo-nodes.
        assert_eq!(analyzed_file_of("std::mem::take"), None);
        assert_eq!(analyzed_file_of("pyo3::prelude"), None);
        assert_eq!(analyzed_file_of("header::X-Token"), None);
        assert_eq!(analyzed_file_of("range"), None);
    }
}

/// Fill `head` from the start of `reader`, stopping early only at the end of
/// the input. Returns how many bytes were read.
fn read_head<R: std::io::Read>(reader: &mut R, head: &mut [u8]) -> serde_json::Result<usize> {
    use serde::de::Error as _;

    let mut filled = 0usize;
    while filled < head.len() {
        match reader.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(serde_json::Error::custom(e)),
        }
    }
    Ok(filled)
}

/// Exactly the envelope the CLI writes (`JsonResponse`): `ok`, then `data` on a
/// success, or `error` and `reason` on a refusal.
///
/// A key it never writes is refused, and so is a document saying both things at
/// once. This used to read `data` whenever it was there, so a refusal carrying
/// a report — or `{"data": …}` with no `ok` at all — was taken as the report.
///
/// The diagnostics are charged like every string a report keeps. Read as plain
/// `String`s they escaped the structural budget, so a document inside
/// `MUUNDO_MAX_REPORT_BYTES` could hold a message hundreds of MiB past
/// `MUUNDO_MAX_REPORT_NODES` — and the refusal it spelled out was built before
/// anyone looked at it.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    data: Option<AnalysisReport>,
    #[serde(default, deserialize_with = "bounded_option_string")]
    error: Option<String>,
    #[serde(default, deserialize_with = "bounded_option_string")]
    reason: Option<String>,
}

impl Envelope {
    /// The report inside, or why this envelope does not carry one.
    fn into_report(self) -> serde_json::Result<AnalysisReport> {
        use serde::de::Error as _;

        let says_failure = self.error.is_some() || self.reason.is_some();
        match (self.ok, self.data) {
            (true, Some(_)) if says_failure => Err(serde_json::Error::custom(
                "the envelope reports success and carries `error` or `reason`: \
                 it cannot be both, so it is not taken as a report",
            )),
            (true, Some(report)) => Ok(report),
            (true, None) => Err(serde_json::Error::custom(
                "the envelope reports success but carries no `data` report",
            )),
            (false, Some(_)) => Err(serde_json::Error::custom(
                "this is a refusal from muundo, not a report: `ok` is false, \
                 and the `data` beside it is not taken as one",
            )),
            // A refusal envelope carries `error` and `reason` and no report.
            // Saying so beats "missing field `data`", which reads as a
            // malformed document rather than as the wrong document.
            (false, None) => Err(serde_json::Error::custom(
                "this is a refusal from muundo, not a report: it carries no `data`",
            )),
        }
    }
}

/// Hand one claim to the visitor, turning its "stop" into a `Break`.
fn offer(visit: &mut impl FnMut(&Claim<'_>) -> bool, claim: Claim<'_>) -> ControlFlow<()> {
    if visit(&claim) {
        ControlFlow::Continue(())
    } else {
        ControlFlow::Break(())
    }
}

/// The claim a dependency's raw TARGET makes, by what the edge means.
///
/// An import points at a module (`flask`, `pkg.helper`) and a header read at a
/// pseudo-node (`header::X-Token`) — neither was read, and neither can be
/// hashed. An FFI edge points at a Rust FILE, and a state-flow edge at a
/// function inside one; both are source this report claims about, and both
/// used to go unchecked.
fn dependency_target_claim(d: &Dependency) -> Option<Claim<'_>> {
    match d.dep_type {
        DependencyType::Imports | DependencyType::HeaderRead => None,
        DependencyType::Ffi => Some(Claim::path("dependencies.target(ffi)", &d.target)),
        DependencyType::StateInject | DependencyType::StateExtract => {
            Some(Claim::qualified("dependencies.target(state)", &d.target))
        }
        DependencyType::Calls | DependencyType::Extends | DependencyType::Implements => {
            Some(Claim::destination("dependencies.target", &d.target))
        }
    }
}

/// The directory whose configuration governs the source file `path`, or `None`
/// when no configuration can re-point it.
fn config_governed_context(path: &str) -> Option<&str> {
    // An ABSOLUTE key is a file whose relative name collided with
    // another's: `relativise_report_paths` keeps the second under its
    // original key and says so in `partial_analysis`. There is no
    // directory to derive a context from, so there is nothing to
    // require. (Windows drive form included — a report is read on
    // machines other than the one that wrote it.)
    let windows_absolute = path
        .as_bytes()
        .get(1)
        .is_some_and(|c| *c == b':' && path.as_bytes()[0].is_ascii_alphabetic());
    if path.starts_with('/') || windows_absolute {
        return None;
    }
    let (_, ext) = path.rsplit_once('.')?;
    if !crate::parser::is_config_governed_extension(ext) {
        return None;
    }
    Some(path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or(""))
}

/// The directory a Go source file sits in, which must carry a `go.mod`
/// record; nothing for any other file, or for one with no directory to name.
fn go_source_context(path: &str) -> Option<&str> {
    source_context(path, ".go")
}

/// The directory a relative source file ending in `extension` sits in.
fn source_context<'p>(path: &'p str, extension: &str) -> Option<&'p str> {
    let relative = !path.starts_with('/') && path.as_bytes().get(1) != Some(&b':');
    (relative && path.ends_with(extension))
        .then(|| path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or(""))
}

/// The candidates a record for `context` must list: the walk's chain cut at the
/// config it selected, or the whole chain when it selected none.
fn expected_candidates<'c>(
    selection: &ConfigSelection,
    context: &str,
    chain: &'c [String],
) -> Result<&'c [String], String> {
    match &selection.selected {
        Some(selected) => {
            let Some(at) = chain.iter().position(|c| c == selected) else {
                return Err(format!(
                    "report says `{selected}` governed `{context}`, which is not a \
                     path that directory's configuration walk can reach"
                ));
            };
            Ok(&chain[..at])
        }
        // Nothing was selected, so the walk examined every step of it.
        None => Ok(chain),
    }
}

/// One finding, and HOW it says which source it is about.
///
/// The shapes differ, and treating them alike is what let a contradiction
/// through: a record whose `file_path` was hashed passed even though its
/// qualified name pointed at a different, unhashed file. Measured on a real
/// report, the four record types that carry both always agree — 31 of 31, no
/// empty field, no mismatch — so disagreement is not a shape muundo produces
/// and is refused rather than tolerated.
enum Attribution<'a> {
    /// Carries a file path AND a qualified name. Both must be present, the
    /// path must be hashed, and the name's file prefix must BE that path.
    Both { file: &'a str, qualified: &'a str },
    /// A plain file path, and nothing else — module-chain keys.
    Path(&'a str),
    /// A dependency source: a file path (`bridge.rs`) or a qualified name
    /// inside one (`web.ts::handle`). Both spellings are real; 6 of 8 in the
    /// measured report were plain paths.
    PathOrQualified(&'a str),
    /// An entity-qualified name, always `file::…`. Never accepted as a bare
    /// manifest key: a manifest entry literally called `a.py::f` would
    /// otherwise satisfy a claim about the entity `f` in `a.py`.
    Qualified(&'a str),
    /// The far end of an edge, which may lie inside the tree or outside it.
    /// Covered when it names an analyzed file; allowed unchecked when it does
    /// not — an unresolved callee like `range` or `app.route` is not a claim
    /// about source this report read, and demanding a hash for it would refuse
    /// every honest report.
    Destination(&'a str),
}

/// One finding, named by the report field it came from and by how it says
/// which source it is about.
struct Claim<'a> {
    field: &'static str,
    how: Attribution<'a>,
}

impl<'a> Claim<'a> {
    /// A record that names its file AND its entity.
    fn both(field: &'static str, file: &'a str, qualified: &'a str) -> Self {
        Self {
            field,
            how: Attribution::Both { file, qualified },
        }
    }

    /// A plain file path.
    fn path(field: &'static str, path: &'a str) -> Self {
        Self {
            field,
            how: Attribution::Path(path),
        }
    }

    /// A dependency source: a file path or a qualified name inside one.
    fn path_or_qualified(field: &'static str, name: &'a str) -> Self {
        Self {
            field,
            how: Attribution::PathOrQualified(name),
        }
    }

    /// An entity-qualified name, always `file::…`.
    fn qualified(field: &'static str, name: &'a str) -> Self {
        Self {
            field,
            how: Attribution::Qualified(name),
        }
    }

    /// The far end of an edge, inside the tree or outside it.
    fn destination(field: &'static str, name: &'a str) -> Self {
        Self {
            field,
            how: Attribution::Destination(name),
        }
    }

    /// What a refusal says about this claim. An empty attribution is named as
    /// such rather than printed as nothing, which reads as a formatting bug.
    fn describe(&self) -> String {
        match self.shown_attribution() {
            Some(name) => format!("{}: {name}", self.field),
            None => format!("{}: <no file or name given>", self.field),
        }
    }

    /// The attribution as a refusal prints it, or `None` when it gives nothing.
    fn shown_attribution(&self) -> Option<String> {
        match &self.how {
            Attribution::Both { file, qualified } => shown_both(file, qualified),
            Attribution::Path(p)
            | Attribution::PathOrQualified(p)
            | Attribution::Qualified(p)
            | Attribution::Destination(p) => shown_name(p),
        }
    }
}

/// A two-field attribution as a refusal prints it: the file alone when the two
/// agree, both when one is missing or they contradict each other.
fn shown_both(file: &str, qualified: &str) -> Option<String> {
    if file.is_empty() && qualified.is_empty() {
        None
    } else if file.is_empty() || qualified.is_empty() {
        Some(format!("{file}|{qualified}"))
    } else if qualified.split_once("::").map(|(f, _)| f) != Some(file) {
        Some(format!("{file} contradicted by {qualified}"))
    } else {
        Some(file.to_string())
    }
}

/// A one-field attribution as a refusal prints it, or `None` when it is empty.
fn shown_name(name: &str) -> Option<String> {
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// The most entries any one collection in a report may carry.
///
/// A structural cap, not a size one. `MUUNDO_MAX_REPORT_BYTES` already bounds
/// the DOCUMENT, but a document within that limit still expands: `{"name":"",
/// "qualified_name":"","type":"function","file_path":"","line_number":1}` is
/// eighty bytes of JSON and several times that as an `Entity`, and a report is
/// untrusted input on the `verify` path.
///
/// A million entries in one collection is far past anything muundo produces —
/// a very large repository yields entities in the low hundreds of thousands —
/// so a report that crosses it is not one this build made.
pub const MAX_REPORT_COLLECTION_LEN: usize = 1_000_000;

/// The most a WHOLE report may cost to build, counted while it is built.
///
/// A per-collection cap bounds each list and nothing else. A report with one
/// entity whose `dependencies` holds ten million strings is inside every
/// top-level cap and still costs whatever it asks; so is a `metadata` value
/// that is one shallow object with ten million keys, and so is
/// `module_use_def_chains` with a modest number of keys and enormous values.
/// The caps were on the outermost layer, and the expansion happens underneath
/// it.
///
/// This is one allowance for the entire tree: every element, every map entry,
/// every string's bytes and every node inside a metadata value is charged as
/// it is visited, wherever in the document it appears. Crossing it stops the
/// parse — the next value is refused before it is deserialized, so the
/// structure never finishes being built.
///
/// The unit is "one node plus its bytes", so the number is roughly a byte
/// budget with a floor per node. 64 MiB of it is far past any report muundo
/// produces of a real tree and far below what an untrusted document can ask an
/// unbounded parser for.
pub const MAX_REPORT_NODE_BUDGET: u64 = 64 * 1024 * 1024;

/// The installed budget: what the operator ALLOWED, and what is left of it.
///
/// Both in one cell, because a refusal has to name the allowance and a charge
/// has to spend from the remainder. Held apart, the message printed the default
/// while the parse spent the operator's number — and an operator who raised the
/// limit then read an error quoting the limit they had just replaced.
#[derive(Clone, Copy)]
struct BudgetState {
    /// What was configured. Never spent from; only reported.
    allowance: u64,
    /// What is left of it.
    left: u64,
}

thread_local! {
    /// The current report's node budget, or `None` when none is installed.
    static REPORT_NODE_BUDGET: std::cell::Cell<Option<BudgetState>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the cumulative budget for as long as it is held.
///
/// RAII rather than a bare setter: a deserialization that fails part-way must
/// not leave a half-spent budget behind for the next one, and the `verify` path
/// reads reports in a loop.
///
/// Deserializing WITHOUT one installed still applies the per-collection caps —
/// that is what a library consumer parsing its own report gets, and it is the
/// behaviour that existed before. The cumulative bound is for untrusted input,
/// and [`AnalysisReport::from_reader`] is the entry point that installs it.
#[non_exhaustive]
pub struct ReportNodeBudget {
    previous: Option<BudgetState>,
}

impl ReportNodeBudget {
    /// Start a fresh allowance of [`MAX_REPORT_NODE_BUDGET`].
    pub fn install() -> Self {
        Self::with_allowance(MAX_REPORT_NODE_BUDGET)
    }

    /// Start a fresh allowance of `allowance` units. Tests use this to reach
    /// the refusal without building a 64 MiB document.
    pub fn with_allowance(allowance: u64) -> Self {
        let previous = REPORT_NODE_BUDGET.with(|c| {
            c.replace(Some(BudgetState {
                allowance,
                left: allowance,
            }))
        });
        Self { previous }
    }

    /// What is left, for a test that wants to see the charge happen.
    pub fn remaining() -> Option<u64> {
        REPORT_NODE_BUDGET.with(|c| c.get()).map(|s| s.left)
    }

    /// The allowance CURRENTLY installed, which is what a refusal must name.
    pub fn allowance() -> Option<u64> {
        REPORT_NODE_BUDGET.with(|c| c.get()).map(|s| s.allowance)
    }
}

impl Drop for ReportNodeBudget {
    /// Restore the budget that was installed before this one, if any.
    fn drop(&mut self) {
        REPORT_NODE_BUDGET.with(|c| c.set(self.previous));
    }
}

/// Charge `units` against the installed budget, if there is one.
///
/// `Err` means the budget is spent. The caller turns it into a deserialization
/// error, which stops the parse where it stands.
fn charge_nodes(units: u64) -> std::result::Result<(), ()> {
    REPORT_NODE_BUDGET.with(|cell| match cell.get() {
        None => Ok(()),
        Some(state) => match state.left.checked_sub(units) {
            Some(rest) => {
                cell.set(Some(BudgetState {
                    left: rest,
                    ..state
                }));
                Ok(())
            }
            None => {
                cell.set(Some(BudgetState { left: 0, ..state }));
                Err(())
            }
        },
    })
}

/// The message every cumulative refusal carries, so one string says it.
///
/// It names the allowance ACTUALLY in force, not the default. An operator who
/// raised the limit and then read an error quoting the compiled-in number has
/// been told about a limit that is not the one they hit; the first thing they
/// do with that number is check a setting that was never the cause.
fn node_budget_exhausted<E: serde::de::Error>() -> E {
    let allowance = ReportNodeBudget::allowance().unwrap_or(MAX_REPORT_NODE_BUDGET);
    E::custom(format!(
        "report exceeds the {allowance}-unit structural budget: refusing to \
         finish building a structure this large from an untrusted report"
    ))
}

/// One visited item: the node itself plus whatever payload it carries.
fn charge_item<E: serde::de::Error>(payload_bytes: usize) -> std::result::Result<(), E> {
    charge_nodes(1 + payload_bytes as u64).map_err(|()| node_budget_exhausted())
}

/// Deserialize a sequence, refusing it the moment it grows past the cap.
///
/// The refusal happens DURING the visit, so an oversized collection stops the
/// parse instead of being allocated in full and rejected afterwards. That is
/// the whole difference: checking `len()` after the fact means the memory was
/// already taken.
fn bounded_seq<'de, D, T>(deserializer: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    use serde::de::{Error as _, SeqAccess, Visitor};

    /// Visitor that builds the vector, charging each element before it is read.
    struct Bounded<T>(std::marker::PhantomData<T>);

    impl<'de, T: serde::Deserialize<'de>> Visitor<'de> for Bounded<T> {
        type Value = Vec<T>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX_REPORT_COLLECTION_LEN} elements")
        }

        /// Read elements until the end, the budget or the collection cap.
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            // NOT `with_capacity(size_hint)`: the hint comes from the untrusted
            // document, and honouring it allocates what the document asked for
            // before a single element has been read.
            let mut out = Vec::new();
            loop {
                // CHARGED BEFORE THE NEXT VALUE IS READ. Charging after would
                // mean the element is already built when the budget says stop,
                // which is the whole thing this exists to prevent.
                charge_item::<A::Error>(0)?;
                let Some(item) = seq.next_element()? else {
                    break;
                };
                if out.len() == MAX_REPORT_COLLECTION_LEN {
                    return Err(A::Error::custom(format!(
                        "collection exceeds {MAX_REPORT_COLLECTION_LEN} entries: refusing to \
                         build a structure this large from an untrusted report"
                    )));
                }
                out.push(item);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(Bounded(std::marker::PhantomData))
}

/// Read a report through a buffer, whatever the caller handed us.
///
/// `serde_json::from_reader` pulls ONE BYTE AT A TIME. Handed a file directly,
/// that is one `read` syscall per byte: reading a 5.9 MB report took **9.2 s of
/// the 10.8 s** a `verify` of muundo's own `core/` spent — against 0.8 s for the
/// re-analysis that verification exists to perform. Measured 2026-09-20, and
/// invisible to every test here, because a test parses a small document already
/// in memory, where a syscall per byte is only a function call per byte.
///
/// The buffer sits UNDER the cap, so [`ByteCapped`] still counts exactly the
/// bytes the parser consumed and an oversized document still stops the parse
/// exactly where it did before.
fn buffered<R: std::io::Read>(reader: R) -> std::io::BufReader<R> {
    std::io::BufReader::with_capacity(64 * 1024, reader)
}

/// A reader that stops at `remaining` bytes — see
/// [`AnalysisReport::from_reader_with_budget`].
struct ByteCapped<R> {
    inner: R,
    remaining: u64,
    /// The allowance this cap was built from, kept so the refusal can name it.
    /// `remaining` is zero by the time the message is written, which is why it
    /// cannot be recovered from there.
    allowance: u64,
}

impl<R: std::io::Read> std::io::Read for ByteCapped<R> {
    /// Read at most what is left of the document limit, and refuse a byte past it.
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // PROBE, do not assume. A document of exactly `remaining` bytes has
            // been delivered whole and there is nothing left to read; refusing
            // here rejected the largest report the allowance admits, which is
            // the one an operator sets the number for.
            //
            // The probe reads onto the stack, so finding out costs nothing. A
            // byte that actually exists is the proof of an overrun.
            let mut probe = [0u8; 1];
            let allowance = self.allowance;
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(std::io::Error::other(format!(
                    "report is longer than the {allowance}-byte document limit \
                     (raise MUUNDO_MAX_REPORT_BYTES)"
                ))),
            };
        }
        // In u64, converted only once the result is known to fit: `remaining as
        // usize` truncates on a 32-bit target, which is the same defect the
        // CLI's `CappedReader` carried.
        let want = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..want])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// One string field, charged for its bytes.
///
/// The collections were charged and the SCALARS were not, so a report with one
/// entity whose `description` is ten megabytes passed every bound: no list was
/// long, no map was wide, and the budget never heard about the string.
///
/// The charge lands in `visit_str` / `visit_string`, which is where serde hands
/// the value over — and for a reader-backed parse that is AFTER serde_json has
/// built it in its scratch buffer. So this alone cannot refuse a huge string
/// before it exists; what makes it safe is that
/// [`AnalysisReport::from_reader_with_budget`] also caps the RAW BYTES at the
/// allowance. No single token can be larger than the whole budget, and the
/// charge then refuses it before anything else is built on top.
fn bounded_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Visitor;

    /// Visitor that charges a string for its bytes.
    struct Bounded;
    impl Visitor<'_> for Bounded {
        type Value = String;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string within the report's structural budget")
        }

        /// A borrowed string: charged, then copied.
        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(v.len())?;
            Ok(v.to_string())
        }

        /// An owned string: charged, then kept.
        fn visit_string<E: serde::de::Error>(
            self,
            v: String,
        ) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(v.len())?;
            Ok(v)
        }
    }

    deserializer.deserialize_string(Bounded)
}

/// The same, for a field that may be absent.
fn bounded_option_string<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Visitor;

    /// Visitor for an optional string, charging a present one.
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = Option<String>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional string within the report's structural budget")
        }

        /// An absent value.
        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        /// A JSON `null`, read as absent.
        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        /// A present value, read through [`bounded_string`].
        fn visit_some<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            bounded_string(d).map(Some)
        }
    }

    deserializer.deserialize_option(Bounded)
}

/// A map of strings, charged on BOTH sides.
///
/// `bounded_map` charges the key and leaves the value to `V`'s own
/// deserializer, which for a plain `String` charges nothing. `file_hashes` is
/// the shape that matters: short keys, and a value the document chooses the
/// length of.
fn bounded_string_map<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{DeserializeSeed, MapAccess, Visitor};

    /// Seed that reads a map value through [`bounded_string`].
    struct Str;
    impl<'de> DeserializeSeed<'de> for Str {
        type Value = String;
        /// Read one charged string.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            bounded_string(d)
        }
    }

    /// Visitor that builds the map, charging keys and values.
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = BTreeMap<String, String>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string map within the report's structural budget")
        }

        /// Read entries until the end, the budget or the entry cap.
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(k) = map.next_key::<String>()? else {
                    break;
                };
                charge_item::<A::Error>(k.len())?;
                let v = map.next_value_seed(Str)?;
                if out.len() == MAX_REPORT_COLLECTION_LEN && !out.contains_key(&k) {
                    return Err(serde::de::Error::custom(format!(
                        "map exceeds {MAX_REPORT_COLLECTION_LEN} entries"
                    )));
                }
                out.insert(k, v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(Bounded)
}

/// A sequence of strings, charged for its BYTES as well as its length.
///
/// `bounded_seq` charges one unit per element, because it cannot know what `T`
/// costs. For a list of strings it can: two thousand entries of five hundred
/// bytes each is two thousand nodes and a megabyte of memory, and only the
/// second number is the one that hurts.
fn bounded_strings<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error as _, SeqAccess, Visitor};

    /// Visitor that builds the list, charging each string for its bytes.
    struct Bounded;

    impl<'de> Visitor<'de> for Bounded {
        type Value = Vec<String>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of strings within the report's structural budget")
        }

        /// Read strings until the end, the budget or the collection cap.
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(item) = seq.next_element::<String>()? else {
                    break;
                };
                charge_item::<A::Error>(item.len())?;
                if out.len() == MAX_REPORT_COLLECTION_LEN {
                    return Err(A::Error::custom(format!(
                        "collection exceeds {MAX_REPORT_COLLECTION_LEN} entries: refusing to \
                         build a structure this large from an untrusted report"
                    )));
                }
                out.push(item);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(Bounded)
}

/// The same rule for a map, and for the same reason.
fn bounded_map<'de, D, V>(deserializer: D) -> std::result::Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: serde::Deserialize<'de>,
{
    use serde::de::{Error as _, MapAccess, Visitor};

    /// Visitor that builds the map, charging every key whether or not it survives.
    struct Bounded<V>(std::marker::PhantomData<V>);

    impl<'de, V: serde::Deserialize<'de>> Visitor<'de> for Bounded<V> {
        type Value = BTreeMap<String, V>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX_REPORT_COLLECTION_LEN} entries")
        }

        /// Read entries until the end, the budget or the entry cap.
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(k) = map.next_key::<String>()? else {
                    break;
                };
                // The KEY is charged whether or not it survives. A document
                // repeating one key ten million times pays for each: the parse
                // did the work, and `insert` overwriting the last one does not
                // give the bytes back.
                charge_item::<A::Error>(k.len())?;
                let v = map.next_value::<V>()?;
                if out.len() == MAX_REPORT_COLLECTION_LEN && !out.contains_key(&k) {
                    return Err(A::Error::custom(format!(
                        "map exceeds {MAX_REPORT_COLLECTION_LEN} entries: refusing to build a \
                         structure this large from an untrusted report"
                    )));
                }
                out.insert(k, v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(Bounded(std::marker::PhantomData))
}

/// A metadata value, with every node inside it charged.
///
/// `serde_json::Value` is where a report carries whatever a producer wanted to
/// attach, and its shape is unbounded by construction. serde_json stops at 128
/// levels of NESTING, which is the depth attack; nothing stopped the BREADTH
/// one. `{"k": {"a":1, "b":1, ... ten million keys}}` is one shallow object,
/// well inside every collection cap, and it costs whatever it asks.
///
/// Every scalar, every array element and every object entry is charged as it is
/// visited — so a wide value and a deep one are refused by the same allowance,
/// wherever they sit in the document.
fn bounded_json<'de, D>(deserializer: D) -> std::result::Result<serde_json::Value, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};

    /// One JSON value, charged node by node.
    struct Node;

    impl<'de> DeserializeSeed<'de> for Node {
        type Value = serde_json::Value;
        /// Read a nested value through this same visitor.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            d.deserialize_any(Node)
        }
    }

    impl<'de> Visitor<'de> for Node {
        type Value = serde_json::Value;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("any JSON value within the report's structural budget")
        }

        /// A `null`, charged as one node.
        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(0)?;
            Ok(serde_json::Value::Null)
        }
        /// An absent value, read as `null`.
        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            self.visit_unit()
        }
        /// A present value, read through this same visitor.
        fn visit_some<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            d.deserialize_any(Node)
        }
        /// A boolean, charged as one node.
        fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(0)?;
            Ok(serde_json::Value::Bool(v))
        }
        /// A signed integer, charged as one node.
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(0)?;
            Ok(serde_json::Value::from(v))
        }
        /// An unsigned integer, charged as one node.
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(0)?;
            Ok(serde_json::Value::from(v))
        }
        /// A float, charged as one node.
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(0)?;
            Ok(serde_json::Value::from(v))
        }
        /// A borrowed string, charged for its bytes.
        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            // The BYTES, not just the node: a single ten-megabyte string is one
            // node and ten megabytes of memory.
            charge_item::<E>(v.len())?;
            Ok(serde_json::Value::String(v.to_string()))
        }
        /// An owned string, charged for its bytes.
        fn visit_string<E: serde::de::Error>(
            self,
            v: String,
        ) -> std::result::Result<Self::Value, E> {
            charge_item::<E>(v.len())?;
            Ok(serde_json::Value::String(v))
        }

        /// An array, charging each element before it is read.
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            loop {
                charge_item::<A::Error>(0)?;
                match seq.next_element_seed(Node)? {
                    Some(v) => out.push(v),
                    None => break,
                }
            }
            Ok(serde_json::Value::Array(out))
        }

        /// An object, charging each entry and key before its value is read.
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = serde_json::Map::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(k) = map.next_key::<String>()? else {
                    break;
                };
                // Charged whether or not it survives — see `bounded_map`.
                charge_item::<A::Error>(k.len())?;
                let v = map.next_value_seed(Node)?;
                out.insert(k, v);
            }
            Ok(serde_json::Value::Object(out))
        }
    }

    deserializer.deserialize_any(Node)
}

/// A map of metadata values, bounded on both axes: the map by `bounded_map`,
/// each value by [`bounded_json`].
fn bounded_metadata<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{DeserializeSeed, MapAccess, Visitor};

    /// Seed that reads one metadata value through [`bounded_json`].
    struct Value;
    impl<'de> DeserializeSeed<'de> for Value {
        type Value = serde_json::Value;
        /// Read one charged JSON value.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            bounded_json(d)
        }
    }

    /// Visitor that builds the metadata map.
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = BTreeMap<String, serde_json::Value>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a metadata map within the report's structural budget")
        }

        /// Read entries until the end, the budget or the entry cap.
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(k) = map.next_key::<String>()? else {
                    break;
                };
                charge_item::<A::Error>(k.len())?;
                let v = map.next_value_seed(Value)?;
                if out.len() == MAX_REPORT_COLLECTION_LEN && !out.contains_key(&k) {
                    return Err(serde::de::Error::custom(format!(
                        "metadata exceeds {MAX_REPORT_COLLECTION_LEN} entries"
                    )));
                }
                out.insert(k, v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(Bounded)
}

/// A map whose VALUES are sequences, both bounded.
///
/// `module_use_def_chains` is the shape this exists for: a modest number of
/// keys, each holding a list that is not modest. Bounding the map alone leaves
/// the values free, which is the same defect one level down.
fn bounded_map_of_seq<'de, D, T>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    use serde::de::{DeserializeSeed, MapAccess, Visitor};

    /// Seed that reads one map value through [`bounded_seq`].
    struct Seq<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> DeserializeSeed<'de> for Seq<T> {
        type Value = Vec<T>;
        /// Read one bounded sequence.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            bounded_seq(d)
        }
    }

    /// Visitor that builds the map of sequences.
    struct Bounded<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> Visitor<'de> for Bounded<T> {
        type Value = BTreeMap<String, Vec<T>>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of sequences within the report's structural budget")
        }

        /// Read entries until the end, the budget or the entry cap.
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(k) = map.next_key::<String>()? else {
                    break;
                };
                charge_item::<A::Error>(k.len())?;
                let v = map.next_value_seed(Seq(std::marker::PhantomData))?;
                if out.len() == MAX_REPORT_COLLECTION_LEN && !out.contains_key(&k) {
                    return Err(serde::de::Error::custom(format!(
                        "map exceeds {MAX_REPORT_COLLECTION_LEN} entries"
                    )));
                }
                out.insert(k, v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(Bounded(std::marker::PhantomData))
}

/// And for the sorted set.
fn bounded_set<'de, D>(deserializer: D) -> std::result::Result<BTreeSet<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Through `bounded_strings`, not `bounded_seq`: the elements are strings,
    // so their BYTES are the cost. `bounded_seq` charges one unit per element
    // whatever the element is, which for a set of qualified names counts the
    // names and not what they weigh.
    Ok(bounded_strings(deserializer)?.into_iter().collect())
}

/// A sequence of OPTIONAL strings, charged for its bytes.
///
/// `positional` is a call's arguments, and an argument the parser could not
/// name is `None`. The present ones are strings the document chooses the length
/// of, exactly like any other list of strings.
fn bounded_option_strings<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{DeserializeSeed, Error as _, SeqAccess, Visitor};

    /// Seed that reads one element through [`bounded_option_string`].
    struct Item;
    impl<'de> DeserializeSeed<'de> for Item {
        type Value = Option<String>;
        /// Read one charged optional string.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            bounded_option_string(d)
        }
    }

    /// Visitor that builds the list of optional strings.
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = Vec<Option<String>>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of optional strings within the report's structural budget")
        }

        /// Read elements until the end, the budget or the collection cap.
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(item) = seq.next_element_seed(Item)? else {
                    break;
                };
                if out.len() == MAX_REPORT_COLLECTION_LEN {
                    return Err(A::Error::custom(format!(
                        "collection exceeds {MAX_REPORT_COLLECTION_LEN} entries"
                    )));
                }
                out.push(item);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(Bounded)
}

/// A sequence of sequences of strings, charged all the way down.
///
/// `positional_contained` is one list per argument, so bounding the outer list
/// alone bounds the number of arguments and nothing about what each carries —
/// which is the same defect as bounding a report's collections and not what is
/// underneath them, one level further in.
fn bounded_nested_strings<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{DeserializeSeed, Error as _, SeqAccess, Visitor};

    /// Seed that reads one inner list through [`bounded_strings`].
    struct Inner;
    impl<'de> DeserializeSeed<'de> for Inner {
        type Value = Vec<String>;
        /// Read one charged list of strings.
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            bounded_strings(d)
        }
    }

    /// Visitor that builds the outer list.
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = Vec<Vec<String>>;

        /// What a refusal says was expected.
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("nested lists of strings within the report's structural budget")
        }

        /// Read inner lists until the end, the budget or the collection cap.
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            loop {
                charge_item::<A::Error>(0)?;
                let Some(item) = seq.next_element_seed(Inner)? else {
                    break;
                };
                if out.len() == MAX_REPORT_COLLECTION_LEN {
                    return Err(A::Error::custom(format!(
                        "collection exceeds {MAX_REPORT_COLLECTION_LEN} entries"
                    )));
                }
                out.push(item);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(Bounded)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Full analysis report for a codebase.
///
/// Top-level structure matches Python's `ArchitectureContext` fields where applicable,
/// with additional analysis-specific fields (call_edges, metrics, fragility, hotspots).
///
/// Every map a REPORT carries is a `BTreeMap`, never a `HashMap`.
///
/// `serde_json` is built here with `preserve_order` (pulled in transitively), so
/// it serializes a map in INSERTION order — and a hash map's insertion order is
/// its iteration order, which Rust randomises per process. Two runs of the same
/// analysis on the same machine produced byte-different reports with identical
/// content. Sorted maps make the bytes reproducible: that is what lets two
/// reports be diffed, and what lets an evidence engine seal one.
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AnalysisReport {
    #[serde(deserialize_with = "bounded_string")]
    pub repository_name: String,
    #[serde(default)]
    #[serde(deserialize_with = "bounded_string")]
    pub version: String,
    /// ONE NAME FOR EVERYTHING THAT DECIDED THIS REPORT: a BLAKE3 digest over
    /// the source digests, the configurations read, the absences recorded, the
    /// options, and the engine and grammars that ran — and over nothing else.
    /// See [`crate::snapshot::snapshot_id`] for what is in it and what is
    /// deliberately not.
    ///
    /// Two runs of one build over one tree carry the same id, at any path and
    /// at any hour, so a report can be referred to, cached and compared without
    /// carrying the document. `None` on a report from a build that did not
    /// compute one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "bounded_option_string")]
    pub snapshot_id: Option<String>,
    #[serde(deserialize_with = "bounded_string")]
    pub extracted_at: String,
    #[serde(deserialize_with = "bounded_seq")]
    pub entities: Vec<Entity>,
    #[serde(deserialize_with = "bounded_seq")]
    pub dependencies: Vec<Dependency>,
    #[serde(deserialize_with = "bounded_seq")]
    pub call_edges: Vec<CallEdge>,
    #[serde(deserialize_with = "bounded_map")]
    pub metrics_by_entity: BTreeMap<String, GraphMetrics>,
    pub fragility: FragilityScore,
    #[serde(deserialize_with = "bounded_seq")]
    pub hotspots: Vec<Hotspot>,
    /// Cross-language FFI bridge nodes discovered via PyO3 macro analysis.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub bridge_nodes: Vec<BridgeNode>,
    /// The contracts this codebase names with the world outside it — HTTP
    /// routes and database tables.
    ///
    /// Empty unless the analysis was asked for them
    /// (`AnalyzeOptions::extract_boundary_contracts`). An absent field and an
    /// empty one therefore mean the same thing here: nobody asked. A consumer
    /// that needs the difference must ask and then read.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub boundary_contracts: Vec<BoundaryContract>,
    /// HTTP state-flow points (inject/extract/header-read) for data-flow tracing.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub state_flow_points: Vec<StateFlowPoint>,
    /// Advisory state-flow points: Inversion strategy + low-confidence Evidence
    /// matches. These never flow into the main dependency graph but are surfaced
    /// for heuristic analysis (CodeReview, blast-radius ranking, etc.).
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub advisory_points: Vec<StateFlowPoint>,
    #[serde(default)]
    #[serde(deserialize_with = "bounded_metadata")]
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// BLAKE3 hex digests of source files (keyed by file path) parsed into this report.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_string_map")]
    pub file_hashes: BTreeMap<String, String>,
    /// Share of assessed entities that carry documentation, `0.0`–`1.0`.
    ///
    /// `None` when nothing was assessed — the analysis ran with doc coverage
    /// off, or there was no entity to assess. Absent is not zero: a report of an
    /// undocumented codebase and a report that never looked both used to be the
    /// same document, because this number lived only inside the fragility score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_coverage: Option<f32>,
    /// The combined maintenance-risk index and its four components — see
    /// [`RiskIndex`].
    ///
    /// `None` when its inputs were not measured, never a fabricated number: the
    /// `fragility` fast plan skips cyclomatic metrics on purpose, and doc
    /// coverage can be switched off. Absent says nobody looked, the same
    /// distinction `doc_coverage` makes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_index: Option<RiskIndex>,
    /// `doc_coverage` and `risk_index` again, over production code only — see
    /// [`ProductionScores`]. `None` on a report with no analysis behind it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production: Option<ProductionScores>,
    /// Import cycles between FILES, each the files that form one, in the order
    /// the detector found them.
    ///
    /// The detector returns the members and the report used to publish the
    /// COUNT: "2 dependency cycle(s) detected", with no way to learn which two.
    /// A count is not something anybody can act on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_nested_strings")]
    pub dependency_cycles: Vec<Vec<String>>,
    /// The resolution configuration this analysis consumed — see
    /// [`ConfigInput`]. Sorted by path, so two runs of the same analysis write
    /// the same document.
    ///
    /// Empty means no `tsconfig.json`/`jsconfig.json` was read, which is the
    /// normal case for a tree with no TypeScript in it. It does NOT mean none
    /// existed: a config the read limits refused is named in `partial_analysis`
    /// instead, and so is one that sits above the analysis root.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub config_inputs: Vec<ConfigInput>,
    /// How the nearest configuration was decided, one record per directory of
    /// TypeScript/JavaScript source — see [`ConfigSelection`]. Sorted by
    /// context.
    ///
    /// This is not a list a reader has to take on trust:
    /// [`AnalysisReport::check_verifiable`] derives which directories must have
    /// a record from the source in `file_hashes`, so a record that was deleted
    /// is a refusal rather than a silent gap, and it re-derives each candidate
    /// chain from the fixed walk rule, so a record that was shortened is one
    /// too.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub config_selections: Vec<ConfigSelection>,
    /// How the nearest `go.mod` was decided for each directory of Go source:
    /// the same record as [`Self::config_selections`], walking `go.mod`
    /// alone. Left out of a report that read no Go.
    ///
    /// The module path in that `go.mod` is what makes
    /// `example.com/depot/service/store` a package of this tree rather than
    /// somebody else's, so a `go.mod` added, moved or edited re-points every
    /// import under it — and is checked like any configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub module_selections: Vec<ConfigSelection>,
    /// How the nearest `composer.json` was decided for each directory of PHP
    /// source: the same record, walking `composer.json` alone. Left out of a
    /// report that read no PHP.
    ///
    /// The `autoload` map in that `composer.json` says which file holds
    /// `Ramsey\Uuid\Uuid`, so one added, moved or edited re-points every class
    /// name under it — and is checked like any configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(deserialize_with = "bounded_seq")]
    pub composer_selections: Vec<ConfigSelection>,
    /// Provenance metadata: muundo/tree-sitter/grammar versions and timestamp.
    #[serde(default = "default_provenance")]
    pub analyzer_provenance: AnalyzerProvenance,
    /// Set of entity qualified names reachable from any entry point via the
    /// call graph. An entity is reachable when there exists
    /// a path in `call_edges` from some `entities[i]` with
    /// `entry_point.is_some()` to this entity. Consumers (CodeReview rules)
    /// use this to gate "DoS via deep recursion" / "user input reaches sink"
    /// findings on whether the flagged code is actually exposed to
    /// attacker-controlled input.
    ///
    /// Empty when the report was produced by a version of muundo that
    /// pre-dates it, or when reachability analysis was skipped. Consumers
    /// should treat emptiness as "unknown", not "nothing is reachable".
    #[serde(default)]
    /// A `BTreeSet`, not a `HashSet`: a hash set serializes in ITERATION order,
    /// which Rust randomises per process, so two runs of the same analysis on
    /// the same machine produced different reports. Sorted order makes a report
    /// reproducible — which is what lets two of them be diffed, and what lets
    /// an evidence engine seal one and have the seal mean something.
    #[serde(deserialize_with = "bounded_set")]
    pub reachable_from_entry: BTreeSet<String>,
    /// Module-scope use-def chains. Keyed by file path.
    /// Each value is the set of chains for variables defined at the
    /// top level of that module (`X = …` at indent zero in Python;
    /// `const X = …` outside any function in JS/TS; package-level
    /// `var X = …` in Go; etc.). Chains are structurally identical to
    /// per-function `UseDefChain` but their *def_line* lives outside
    /// any function body, and their `use_lines` may cross function
    /// bodies (uses from inside an enclosed function DO count —
    /// that's the whole point: catching `X = request.headers`
    /// at import time and `sink(X)` inside a handler).
    ///
    /// Empty when the report was produced by a version of muundo
    /// that pre-dates it, or when the extractor for the file's
    /// language has not been wired yet. Consumers should treat
    /// emptiness as "unknown", not "no module-level state".
    #[serde(default)]
    #[serde(deserialize_with = "bounded_map_of_seq")]
    pub module_use_def_chains: BTreeMap<String, Vec<UseDefChain>>,
    /// Files discovered during the walk but not present in `entities` because
    /// they failed to parse or were rejected by the containment check.
    ///
    /// A non-empty list means whole files are MISSING from every count in the
    /// report, `file_hashes` included. This is not the same thing as
    /// `partial_analysis`, and neither implies the other — use
    /// [`AnalysisReport::is_complete`] rather than checking one of them.
    ///
    /// Empty on reports produced by pre-diagnostics muundo versions.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub skipped_files: Vec<SkippedFile>,
    /// Analysis stages that a configured limit prevented from completing on
    /// files that WERE read. Empty means every stage ran to completion (NOT
    /// that nothing was found). A non-empty list means the report is partial —
    /// consumers must treat the affected results as incomplete, never as
    /// authoritative-and-complete.
    ///
    /// It says nothing about files that never reached a stage at all: those
    /// are in `skipped_files`, and a report can be empty here and still be
    /// missing whole files. Use [`AnalysisReport::is_complete`] rather than
    /// checking this field alone.
    ///
    /// Empty on reports produced by muundo versions that pre-date this field.
    #[serde(default)]
    #[serde(deserialize_with = "bounded_seq")]
    pub partial_analysis: Vec<PartialAnalysisNote>,
    /// `skipped_files` and `partial_analysis` read for a program: one state,
    /// and every gap counted under its code. Derived from those two lists and
    /// from nothing else — a report whose summary says otherwise is refused
    /// by `verify`. Present on every report of schema 0.1.0, the first published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness: Option<Completeness>,
}

/// Whether an analysis read everything — the one field a CI gate reads.
///
/// A gate that had to check two arrays checked one of them. This is both,
/// with each gap counted under the code a program branches on: a skipped
/// file under its `reason_code`, a stage that stopped early under its
/// `stage`. "Unable to answer" is not a state of a report: an analysis that
/// could not answer returns no report, and its refusal carries the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Completeness {
    /// `complete` when both lists are empty, `incomplete` otherwise.
    pub state: CompletenessState,
    /// Files never read, counted by `reason_code`; `unclassified` for a skip
    /// that carries none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "bounded_map")]
    pub skipped_files: BTreeMap<String, usize>,
    /// Stages that stopped early, counted by `stage`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "bounded_map")]
    pub partial_analysis: BTreeMap<String, usize>,
}

/// The two states a report can be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CompletenessState {
    /// Every file was read and every stage ran to its end.
    Complete,
    /// Something was left out; the counts say what.
    Incomplete,
}

impl Completeness {
    /// The summary of two gap lists.
    pub fn of(skipped: &[SkippedFile], partial: &[PartialAnalysisNote]) -> Completeness {
        let mut skipped_files: BTreeMap<String, usize> = BTreeMap::new();
        for skip in skipped {
            let code = skip.reason_code.map_or("unclassified", SkipReason::code);
            *skipped_files.entry(code.to_string()).or_default() += 1;
        }
        let mut partial_analysis: BTreeMap<String, usize> = BTreeMap::new();
        for note in partial {
            *partial_analysis.entry(note.stage.clone()).or_default() += 1;
        }
        Completeness {
            state: if skipped.is_empty() && partial.is_empty() {
                CompletenessState::Complete
            } else {
                CompletenessState::Incomplete
            },
            skipped_files,
            partial_analysis,
        }
    }
}

/// The provenance of a report that recorded none: every field empty, and no
/// configuration — nothing described the options.
fn default_provenance() -> AnalyzerProvenance {
    AnalyzerProvenance {
        resolvers: Default::default(),
        language_modules: BTreeMap::new(),
        program: None,
        muundo_version: String::new(),
        tree_sitter_version: String::new(),
        grammar_versions: BTreeMap::new(),
        analyzed_at: String::new(),
        // Nothing produced this provenance, so nothing described the options.
        configuration: None,
    }
}

#[cfg(test)]
mod entity_serde_tests {
    use super::*;

    /// A report's parameter objects, read back and written again, are the
    /// same bytes: typed where writing them back is exact, kept as JSON where
    /// it is not, and written at their place among the other keys.
    #[test]
    fn metadata_parameters_are_written_back_as_they_were_read() {
        let map =
            |json: &str| serde_json::from_str::<BTreeMap<String, serde_json::Value>>(json).unwrap();
        let mut typed = Metadata::from(BTreeMap::from([
            (
                "decorators".to_string(),
                serde_json::json!([{"name": "get"}]),
            ),
            ("zeta".to_string(), serde_json::json!(1)),
        ]));
        typed.parameters = vec![
            ParameterDetail {
                name: "a".into(),
                ..ParameterDetail::default()
            },
            ParameterDetail {
                name: "b".into(),
                annotation: Some("int".into()),
                default: Some("1".into()),
                splat: false,
            },
            ParameterDetail {
                name: "*args".into(),
                splat: true,
                ..ParameterDetail::default()
            },
        ];
        let written = serde_json::to_string(&typed).unwrap();
        let at = |key: &str| written.find(&format!("\"{key}\":")).unwrap();
        assert!(at("decorators") < at("parameters") && at("parameters") < at("zeta"));

        let read = Metadata::from(map(&written));
        assert_eq!(read, typed, "read back into the typed field");
        assert!(!read.contains_key("parameters"));
        assert_eq!(serde_json::to_string(&read).unwrap(), written);
        assert_eq!(
            read.value("parameters").unwrap().as_array().unwrap().len(),
            3
        );

        // An object this type cannot write back exactly stays JSON.
        let foreign = r#"{"parameters":[{"kind":"x","name":"a"}]}"#;
        let kept = Metadata::from(map(foreign));
        assert!(kept.parameters.is_empty());
        assert_eq!(serde_json::to_string(&kept).unwrap(), foreign);
    }

    fn base_entity_json(returns_field: &str) -> String {
        format!(
            r#"{{"name":"f","type":"function","file_path":"a.rs","line_number":1{returns_field}}}"#
        )
    }

    #[test]
    fn deserializes_returns_args_collection() {
        let json = base_entity_json(r#","returns_args":[0,2]"#);
        let e: Entity = serde_json::from_str(&json).unwrap();
        assert_eq!(e.returns_args, vec![0, 2]);
    }

    #[test]
    fn missing_returns_args_defaults_to_empty() {
        let e: Entity = serde_json::from_str(&base_entity_json("")).unwrap();
        assert!(e.returns_args.is_empty());
    }

    #[test]
    fn serializes_returns_args_collection() {
        let e = Entity {
            name: "f".into(),
            qualified_name: "a.rs::f".into(),
            entity_type: EntityKind::Function,
            file_path: "a.rs".into(),
            line_number: 1,
            end_line: None,
            source_snippet: None,
            content_digest: None,
            visibility: Visibility::Public,
            documented: None,
            non_production: None,
            metadata: BTreeMap::new().into(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: vec![0, 2],
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(
            v["returns_args"],
            serde_json::json!([0, 2]),
            "collection emitted"
        );
        // `type` rename is honoured.
        assert_eq!(v["type"], serde_json::json!("function"));
    }

    #[test]
    fn empty_returns_args_is_omitted() {
        let e = Entity {
            name: "f".into(),
            qualified_name: String::new(),
            entity_type: EntityKind::Function,
            file_path: "a.rs".into(),
            line_number: 1,
            end_line: None,
            source_snippet: None,
            content_digest: None,
            visibility: Visibility::Public,
            documented: None,
            non_production: None,
            metadata: BTreeMap::new().into(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: Vec::new(),
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert!(v.get("returns_args").is_none(), "empty collection omitted");
    }

    #[test]
    fn round_trips_through_json() {
        let json = base_entity_json(r#","returns_args":[1,4]"#);
        let e: Entity = serde_json::from_str(&json).unwrap();
        let back: Entity = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back.returns_args, vec![1, 4]);
    }

    /// A fully-populated entity round-trips losslessly through JSON, and the
    /// borrowing (derived) serializer never clones — the `type` rename,
    /// `skip_serializing_if` conditions and all fields survive.
    #[test]
    fn full_entity_round_trips_losslessly() {
        let mut metadata = BTreeMap::new();
        metadata.insert("linkage".to_string(), serde_json::json!("internal"));
        let e = Entity {
            name: "f".into(),
            qualified_name: "a.rs::N::f".into(),
            entity_type: EntityKind::Method,
            file_path: "a.rs".into(),
            line_number: 7,
            end_line: Some(20),
            source_snippet: Some("fn f() {}".into()),
            content_digest: None,
            visibility: Visibility::Private,
            documented: Some(true),
            non_production: None,
            metadata: metadata.into(),
            body_features: Some(BodyFeatures {
                loop_count: 2,
                is_async: true,
                ..Default::default()
            }),
            entry_point: Some(EntryPointKind::HttpRoute),
            parameters: Vec::new(),
            returns_args: vec![0, 2],
        };
        let back: Entity = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back.returns_args, vec![0, 2]);
        assert_eq!(back.entry_point, Some(EntryPointKind::HttpRoute));
        assert_eq!(back.end_line, Some(20));
        assert_eq!(back.source_snippet.as_deref(), Some("fn f() {}"));
        assert_eq!(back.visibility, Visibility::Private);
        assert_eq!(back.documented, Some(true));
        assert_eq!(
            back.metadata.get("linkage").and_then(|v| v.as_str()),
            Some("internal"),
        );
        assert_eq!(back.body_features.unwrap().loop_count, 2);
    }
}

#[cfg(test)]
mod wire_contract_tests {
    use super::*;

    #[test]
    fn a_count_of_zero_is_absent_from_the_wire_and_a_real_one_is_present() {
        // The serialized shape IS the contract with every consumer: the ten
        // generated SDKs, the Python layer, anything reading the JSON. A
        // count of zero is omitted so a body with nothing to report stays
        // small; emit it always and every payload grows, omit a REAL count
        // and the finding disappears with nothing to show it ever existed.
        let empty = BodyFeatures::default();
        let json = serde_json::to_value(&empty).expect("serialises");
        for absent in ["loop_count", "numeric_comparisons", "swallowed_exceptions"] {
            assert!(
                json.get(absent).is_none(),
                "a zero {absent} is not worth a field: {json}",
            );
        }

        let busy = BodyFeatures {
            loop_count: 2,
            numeric_comparisons: 1,
            swallowed_exceptions: 3,
            ..Default::default()
        };
        let json = serde_json::to_value(&busy).expect("serialises");
        assert_eq!(json.get("loop_count").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(
            json.get("numeric_comparisons").and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            json.get("swallowed_exceptions").and_then(|v| v.as_u64()),
            Some(3)
        );

        // And a payload without the field reads back as zero, so an older
        // producer and a newer reader still agree.
        let back: BodyFeatures = serde_json::from_value(serde_json::json!({}))
            .expect("an empty object is a valid BodyFeatures");
        assert_eq!(back.loop_count, 0);
        assert_eq!(back.swallowed_exceptions, 0);
    }

    #[test]
    fn a_typed_framework_point_says_it_is_typed() {
        // Rust, Java and C# always know the type of what they put into request
        // state, so a point found there is stronger evidence than one from a
        // dynamic language. A consumer ranks on exactly these flags — hand it
        // the blank default and every typed finding is demoted to the weakest
        // possible reading.
        let s = StateFlowSignals::typed_framework();
        assert!(s.has_explicit_type, "the type is right there in the source");
        assert!(s.inside_typed_framework);
        assert!(
            !s.escapes_via_any_cast,
            "nothing escaped: there is no cast to escape through"
        );
        assert!(
            !s.matched_to_counterpart,
            "pairing is the resolver's job, not the reader's"
        );
        assert!(matches!(s.strategy, StateFlowStrategy::Evidence));
        assert!(matches!(s.match_tier, MatchTier::None));

        assert_ne!(
            s.inside_typed_framework,
            StateFlowSignals::default().inside_typed_framework,
            "the typed signals are not the blank ones",
        );
    }
}

#[cfg(test)]
mod skip_reason_tests {
    use super::{CallResolution, OpenReason, SkipReason};

    /// Every reason a call stayed open is published, spelled as a plain
    /// token, spelled once, and serialized as it is spelled.
    #[test]
    fn every_open_reason_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut seen = std::collections::HashSet::new();
        for reason in OpenReason::ALL {
            assert!(
                flat.contains(&format!("`{}`", reason.code())),
                "the reference does not explain the open reason `{}`",
                reason.code(),
            );
            assert!(
                reason
                    .code()
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'),
                "a code must stay comparable as a plain token: {}",
                reason.code(),
            );
            assert!(
                seen.insert(reason.code()),
                "two reasons spell themselves `{}`",
                reason.code()
            );
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::Value::String(reason.code().to_string()),
            );
        }
    }

    /// Every code a report can carry is explained in the published reference.
    ///
    /// A code is a promise to a reader: they compare it, branch on it, put it
    /// in a CI gate. One that appears in a report and nowhere in the
    /// documentation is a promise nobody can keep. This fails the build the day
    /// a variant is added without a line beside it.
    #[test]
    fn every_code_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        // Flattened: a phrase that wraps across two lines is one phrase to a
        // reader and two to a naive `contains`.
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        for code in SkipReason::all() {
            assert!(
                flat.contains(&format!("`{}`", code.code())),
                "the reference does not explain the skip code `{}`",
                code.code(),
            );
            // And the code and its sentence are the same shape everywhere: the
            // spelling is lowercase with underscores, so it can be a JSON key,
            // a metric label or a shell comparison.
            assert!(
                code.code()
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'),
                "a code must stay comparable as a plain token: {}",
                code.code(),
            );
            assert!(
                !code.public_reason().is_empty(),
                "every code has a sentence: {}",
                code.code(),
            );
        }
    }

    /// Every call resolution is published, spelled as a plain token, and
    /// spelled once.
    ///
    /// `undetermined` is the one that matters here: a reader who has not been
    /// told it exists reads its absence from the documentation as "every call
    /// is classified" and treats `outside` as the complement of `in_tree`.
    #[test]
    fn every_call_resolution_is_in_the_published_reference() {
        let reference = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("the published reference is beside this crate");
        let flat = reference.split_whitespace().collect::<Vec<_>>().join(" ");

        let all = [
            CallResolution::InTree,
            CallResolution::Outside,
            CallResolution::Unresolved,
            CallResolution::Undetermined,
            CallResolution::Parameter,
            CallResolution::Local,
            CallResolution::Macro,
        ];
        let mut seen = std::collections::HashSet::new();
        for resolution in all {
            assert!(
                flat.contains(&format!("`{}`", resolution.code())),
                "the reference does not explain the call resolution `{}`",
                resolution.code(),
            );
            assert!(
                resolution
                    .code()
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'),
                "a code must stay comparable as a plain token: {}",
                resolution.code(),
            );
            assert!(
                seen.insert(resolution.code()),
                "two resolutions spell themselves `{}`",
                resolution.code(),
            );
            // The wire spelling IS the serialized one — one value, two views.
            assert_eq!(
                serde_json::to_value(resolution).unwrap(),
                serde_json::Value::String(resolution.code().to_string()),
            );
        }
    }
}

#[cfg(test)]
mod buffered_reader_tests {
    use super::*;

    /// A reader that counts how many times it is asked for bytes.
    struct Counting<'a> {
        bytes: &'a [u8],
        at: usize,
        reads: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl std::io::Read for Counting<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.reads.set(self.reads.get() + 1);
            let n = out.len().min(self.bytes.len() - self.at);
            out[..n].copy_from_slice(&self.bytes[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }

    /// PARSING A REPORT MUST NOT COST ONE READ PER BYTE.
    ///
    /// `serde_json::from_reader` asks for a single byte at a time. Against a
    /// file that is one syscall per byte, and it dominated everything:
    /// `verify` of muundo's own `core/` spent 9.2 s of 10.8 s reading the
    /// report and 0.8 s re-analysing the tree. A unit test cannot see the
    /// syscall, so it counts the reads instead — the thing that became a
    /// syscall.
    #[test]
    fn the_report_parser_reads_in_blocks_not_bytes() {
        let document = format!(
            r#"{{"ok":true,"data":{{"repository_name":"t","extracted_at":"t","version":"{}",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}}}"#,
            crate::REPORT_SCHEMA_VERSION,
        );
        let padded = document.replace(
            "\"entities\":[]",
            &format!(
                "\"entities\":[],\"skipped_files\":[{}]",
                (0..200)
                    .map(|i| format!(
                        r#"{{"path":"{}{i}.py","reason":"too_large"}}"#,
                        "d/".repeat(30)
                    ))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        );
        let bytes = padded.as_bytes();
        assert!(bytes.len() > 16_000, "the document is worth buffering");

        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let counting = Counting {
            bytes,
            at: 0,
            reads: std::rc::Rc::clone(&reads),
        };
        let parsed = AnalysisReport::from_any_reader_with_limits(
            counting,
            8 * 1024 * 1024,
            64 * 1024 * 1024,
        );
        assert!(parsed.is_ok(), "the document parses: {parsed:?}");
        let per_read = bytes.len() / reads.get().max(1);
        assert!(
            per_read > 1000,
            "the parser pulled {} bytes in {} reads ({per_read} bytes each): it is reading \
             byte by byte again",
            bytes.len(),
            reads.get(),
        );
    }
}

#[cfg(test)]
mod envelope_budget_tests {
    use super::*;

    const ALLOWANCE: u64 = 4096;
    const MAX_BYTES: u64 = 1024 * 1024;

    fn read(document: &str) -> serde_json::Result<AnalysisReport> {
        AnalysisReport::from_any_reader_with_limits(document.as_bytes(), MAX_BYTES, ALLOWANCE)
    }

    fn report() -> String {
        format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"{}",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#,
            crate::REPORT_SCHEMA_VERSION,
        )
    }

    /// `error` and `reason` are strings the parser KEEPS, so they are charged
    /// like every other one. Held as plain `String`s they were not: well inside
    /// the byte cap, a diagnostic sixteen times the allowance was built and
    /// kept. Each oversized document below must stop on the budget — before
    /// the envelope is judged, which is why the same shape with a short
    /// message is shown answering something else.
    #[test]
    fn oversized_diagnostics_stop_on_the_structural_budget() {
        let big = "x".repeat(16 * ALLOWANCE as usize);
        let data = report();
        for (label, document, judged) in [
            (
                "a refusal's error",
                format!(r#"{{"ok":false,"error":"{big}","reason":"r"}}"#),
                r#"{"ok":false,"error":"e","reason":"r"}"#.to_string(),
            ),
            (
                "a refusal's reason",
                format!(r#"{{"ok":false,"error":"e","reason":"{big}"}}"#),
                r#"{"ok":false,"error":"e","reason":"r"}"#.to_string(),
            ),
            (
                "an error beside a report",
                format!(r#"{{"ok":true,"data":{data},"error":"{big}"}}"#),
                format!(r#"{{"ok":true,"data":{data},"error":"e"}}"#),
            ),
        ] {
            let refused = read(&document).expect_err(label).to_string();
            assert!(
                refused.contains("structural budget"),
                "{label}: refused on the budget, not on anything else: {refused}",
            );
            let answered = read(&judged).expect_err(label).to_string();
            assert!(
                !answered.contains("structural budget"),
                "{label}: with a short message the envelope itself is judged: {answered}",
            );
        }
        // The control: a well-formed success is still read under this allowance,
        // so the refusals above are the diagnostics' doing.
        read(&format!(r#"{{"ok":true,"data":{data}}}"#)).expect("a small envelope reads");
    }
}

#[cfg(test)]
mod config_evidence_tests {
    use super::*;

    /// A provenance block carrying a (default) configuration, as a trailing JSON
    /// fragment (leading comma) for the report builders below. A non-empty
    /// report now needs recorded configuration to be verifiable (so it can be
    /// reproduced), so the hand-built reports that must pass carry one.
    const PROVENANCE_WITH_CONFIG: &str = r#","analyzer_provenance":{"muundo_version":"t","tree_sitter_version":"t","grammar_versions":{},"analyzed_at":"t","configuration":{"languages":[],"include_call_graph":true,"include_doc_coverage":true,"ts_stateflow_strategy":"","plan":"","max_file_size":0,"max_total_bytes":0,"max_file_count":0,"containment_root_supplied":false}}"#;

    /// The minimal document, with one field filled in by the caller.
    fn report_json(extra: &str) -> String {
        format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"{}",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}{extra}{PROVENANCE_WITH_CONFIG}}}"#,
            crate::REPORT_SCHEMA_VERSION,
        )
    }

    /// A report that read a configuration is not a report of nothing.
    ///
    /// `is_genuinely_empty` is the one path that skips every structural check:
    /// a document that qualifies is accepted without its claims being looked
    /// at. A report carrying configuration evidence describes an analysis that
    /// happened, so letting it through there would be waving past the very
    /// evidence a verdict rests on.
    /// An empty report is verifiable only if it can be REPRODUCED — that is,
    /// only if it carries the configuration. A provenance-free empty report is
    /// refused, so it can never "verify" against a tree full of code (the
    /// original report-integrity bypass); an analyzer-produced empty report,
    /// which records its configuration, still verifies vacuously.
    #[test]
    fn a_provenance_free_empty_report_is_refused_but_a_configured_one_verifies() {
        // With configuration (as the analyzer always writes it): verifiable.
        let configured: AnalysisReport = serde_json::from_str(&report_json("")).expect("parses");
        assert!(
            configured.configuration().is_some(),
            "the helper carries config"
        );
        assert!(
            configured.check_verifiable().is_ok(),
            "an empty report that records its configuration verifies vacuously",
        );

        // Without any provenance: refused, because its emptiness cannot be
        // checked against the current root.
        let provenance_free: AnalysisReport = serde_json::from_str(&format!(
            r#"{{"repository_name":"t","extracted_at":"t","version":"{}",
                 "entities":[],"dependencies":[],"call_edges":[],"metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},"file_hashes":{{}}}}"#,
            crate::REPORT_SCHEMA_VERSION,
        ))
        .expect("parses");
        assert!(
            provenance_free.configuration().is_none(),
            "no config recorded"
        );
        let refusal = provenance_free
            .check_verifiable()
            .expect_err("a provenance-free empty report must be refused");
        assert!(
            refusal.contains("configuration"),
            "the refusal names the missing configuration: {refusal}",
        );
    }

    #[test]
    fn an_otherwise_empty_report_carrying_config_evidence_is_not_empty() {
        // The control: nothing at all really is nothing, and passes.
        let nothing: AnalysisReport = serde_json::from_str(&report_json("")).expect("parses");
        assert!(
            nothing.check_verifiable().is_ok(),
            "a report of an empty tree verifies vacuously",
        );

        // A hash with nothing to attribute it to.
        let with_input: AnalysisReport = serde_json::from_str(&report_json(
            r#","config_inputs":[{"path":"tsconfig.json","hash":"ab","kind":"ts_config"}]"#,
        ))
        .expect("parses");
        assert!(
            with_input.check_verifiable().is_err(),
            "a report that read a configuration is not genuinely empty",
        );

        // A decision about a directory whose source the report does not list.
        let with_selection: AnalysisReport = serde_json::from_str(&report_json(
            r#","config_selections":[{"context":"src","candidates":["src/tsconfig.json"]}]"#,
        ))
        .expect("parses");
        assert!(
            with_selection.check_verifiable().is_err(),
            "a report that recorded where it looked is not genuinely empty",
        );
    }

    /// Naming the files in a cycle is a claim about those files.
    ///
    /// The report used to publish a COUNT — "2 dependency cycle(s) detected" —
    /// which claims nothing about any file and so needed no manifest entry.
    /// Publishing the MEMBERS is what a reader asked for, and it puts two file
    /// names in the document; a name is a claim, and a claim with no hash
    /// behind it is exactly the bypass `check_verifiable` exists to close.
    #[test]
    fn a_cycle_names_files_and_those_names_have_to_be_in_the_manifest() {
        let unbacked: AnalysisReport =
            serde_json::from_str(&report_json(r#","dependency_cycles":[["a.py","b.py"]]"#))
                .expect("parses");
        let refusal = unbacked
            .check_verifiable()
            .expect_err("a cycle over files nothing hashed is not verifiable");
        assert!(
            refusal.contains("file_hashes"),
            "the refusal says what is missing: {refusal}",
        );

        // One member hashed and the other not is the same gap, half hidden.
        let with_hashes = |hashes: &str, cycles: &str| -> AnalysisReport {
            serde_json::from_str(&format!(
                r#"{{"repository_name":"t","extracted_at":"t","version":"{}",
                     "entities":[],"dependencies":[],"call_edges":[],
                     "metrics_by_entity":{{}},"hotspots":[],"metadata":{{}},
                     "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                     "file_hashes":{hashes},"dependency_cycles":{cycles}{PROVENANCE_WITH_CONFIG}}}"#,
                crate::REPORT_SCHEMA_VERSION,
            ))
            .expect("parses")
        };
        let half = with_hashes(r#"{"a.py":"ab"}"#, r#"[["a.py","b.py"]]"#);
        let refusal = half
            .check_verifiable()
            .expect_err("the unhashed member is still a claim");
        assert!(
            refusal.contains("b.py"),
            "the refusal names the member with nothing behind it: {refusal}",
        );

        // Both hashed: there is something to check against, so it is checkable.
        let backed = with_hashes(r#"{"a.py":"ab","b.py":"cd"}"#, r#"[["a.py","b.py"]]"#);
        backed
            .check_verifiable()
            .expect("both members are in the manifest");
    }

    /// A risk index or a production summary is a claim about source too.
    ///
    /// Both weigh the tree's complexity, coupling, cycles and documentation
    /// into a score. An otherwise-empty report carrying either measured source
    /// it does not list, so it must not pass through `is_genuinely_empty` and
    /// verify against an empty manifest. Checked independently and together.
    #[test]
    fn an_otherwise_empty_report_carrying_risk_or_production_is_not_empty() {
        let risk = r#","risk_index":{"score":0.4,"level":"medium",
            "components":{"complexity":0.4,"coupling":0.1,"cycles":0.0,"documentation":0.3},
            "risk_factors":["complexity"]}"#;
        let production = r#","production":{"entities":5,"doc_coverage":0.72}"#;

        for (label, extra) in [
            ("risk_index alone", risk.to_string()),
            ("production alone", production.to_string()),
            ("both", format!("{risk}{production}")),
        ] {
            let report: AnalysisReport =
                serde_json::from_str(&report_json(&extra)).expect("parses");
            assert!(
                report.check_verifiable().is_err(),
                "a report carrying {label} measured source and is not genuinely empty",
            );
        }

        // The control: with neither, an empty tree still verifies vacuously.
        let nothing: AnalysisReport = serde_json::from_str(&report_json("")).expect("parses");
        assert!(nothing.risk_index.is_none() && nothing.production.is_none());
        assert!(nothing.check_verifiable().is_ok());
    }

    /// A documentation figure is a claim about source, so it needs a manifest.
    ///
    /// `is_genuinely_empty` is the one path that skips every structural check,
    /// and it asks whether the report says anything at all. A coverage ratio
    /// says something: that a share of this codebase carries documentation.
    /// With no hashes behind it there is nothing to check it against, and
    /// answering `ok` would be certifying a number nobody can dispute.
    #[test]
    fn an_otherwise_empty_report_claiming_documentation_is_not_empty() {
        let with_coverage: AnalysisReport =
            serde_json::from_str(&report_json(r#","doc_coverage":0.9"#)).expect("parses");
        assert!(
            with_coverage.check_verifiable().is_err(),
            "a report that measured documentation is not a report of nothing",
        );

        // An honest report of an empty tree carries no figure, and still passes.
        let nothing: AnalysisReport = serde_json::from_str(&report_json("")).expect("parses");
        assert_eq!(nothing.doc_coverage, None);
        assert!(nothing.check_verifiable().is_ok());
    }

    /// The candidate chain is one rule, and it is the rule the walk follows.
    #[test]
    fn the_candidate_chain_is_the_walk_that_produced_it() {
        assert_eq!(
            config_candidate_chain(""),
            vec!["tsconfig.json", "jsconfig.json"],
            "at the root there is nowhere further up to look",
        );
        assert_eq!(
            config_candidate_chain("src/lib"),
            vec![
                "src/lib/tsconfig.json",
                "src/lib/jsconfig.json",
                "src/tsconfig.json",
                "src/jsconfig.json",
                "tsconfig.json",
                "jsconfig.json",
            ],
            "own directory first, then upwards, `tsconfig` before `jsconfig`",
        );
    }
}

/// `boundary_contracts` is a published contract: consumers pair two ports on
/// its field and kind names, which freeze with the release. The reference names
/// every one of them, read from what the engine serializes, so a field renamed
/// or a kind added without a word in `docs/REFERENCE.md` fails here. Inside the
/// crate, where a literal and an exhaustive match still compile: the types are
/// `#[non_exhaustive]` everywhere else.
#[cfg(test)]
mod the_boundary_contract_is_published {
    use super::{BoundaryContract, BoundaryKind};

    fn reference() -> String {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/REFERENCE.md"),
        )
        .expect("docs/REFERENCE.md")
    }

    #[test]
    fn every_field_and_kind_of_a_boundary_contract_is_documented() {
        let reference = reference();
        assert!(
            reference.contains("| `boundary_contracts` |"),
            "the report table names the field"
        );
        let section = reference
            .split("### Boundary contracts: routes and tables")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("a section of its own");

        let row = serde_json::to_value(BoundaryContract {
            kind: BoundaryKind::HttpRoute,
            method: Some("GET".into()),
            value: "accounts/{}".into(),
            file_path: "A.kt".into(),
            line_number: 1,
        })
        .unwrap();
        for field in row.as_object().unwrap().keys() {
            assert!(
                section.contains(&format!("| `{field}` |")),
                "`{field}` has no row in the section"
            );
        }
        // A kind added to the enum stops this compiling until it is listed here,
        // and then fails until the reference describes it.
        let listed = |kind: BoundaryKind| match kind {
            BoundaryKind::HttpRoute | BoundaryKind::DatabaseTable => kind,
        };
        for kind in [BoundaryKind::HttpRoute, BoundaryKind::DatabaseTable].map(listed) {
            let name = serde_json::to_value(kind).unwrap();
            let name = name.as_str().unwrap();
            assert!(
                section.contains(&format!("`{name}`")),
                "kind `{name}` is not described"
            );
        }
        assert!(
            section.contains("analyzer_provenance.configuration.boundary_contracts"),
            "where a reader learns whether they were asked for"
        );
    }
}
