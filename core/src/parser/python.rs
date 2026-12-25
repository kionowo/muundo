//! Python-specific tree-sitter extraction: functions, classes, imports, calls.

use crate::parser::parents::Up;

use super::{
    find_enclosing_function_qualified, find_enclosing_scope, node_text, qualified_name, walk_tree,
    walk_tree_scoped, ScopeTracker,
};
use crate::models::{
    CallEdge, Dependency, DependencyStrength, DependencyType, Entity, EntityKind, MatchTier,
    Metadata, ParameterDetail, StateFlowPoint, StateFlowSignals, StateFlowStrategy, StateFlowType,
    Visibility,
};

/// Scope-qualifying ancestors for the lexical chain: classes AND enclosing
/// functions (nested `def`s), so two homonymous nested functions don't collide.
pub(crate) const SCOPE_KINDS: &[&str] = &["class_definition", "function_definition"];

/// Python builtin attributes on a `request`/`req` object that are framework
/// surface, not user-injected state. Reads of these don't count as Extract
/// (otherwise every handler that reads `request.body` would generate noise).
const PYTHON_REQUEST_BUILTIN_ATTRS: &[&str] = &[
    "headers",
    "body",
    "cookies",
    "url",
    "method",
    "query_params",
    "path_params",
    "client",
    "session",
    "form",
    "files",
    "json",
    "stream",
    "scope",
    "app",
    "auth",
    "base_url",
    "path",
    "query_string",
    "receive",
    "send",
];

/// Heuristic: does this parameter name suggest a Starlette/FastAPI Request?
/// Used to decide whether `<name>.state.X` / `<name>.headers[...]` reads
/// should be treated as state-flow.
fn is_python_request_param_name(name: &str) -> bool {
    matches!(name, "request" | "req")
}

/// Walk parameters of the enclosing function and check whether *root* is one
/// of them AND looks like a Request-shaped param (by name or annotation).
fn python_root_is_request_param(node: tree_sitter::Node, source: &str, root: &str) -> bool {
    if !is_python_request_param_name(root) {
        return false;
    }
    // Walk up to function_definition and verify *root* is a parameter name.
    let mut cur = node;
    while let Some(parent) = cur.up() {
        if parent.kind() == "function_definition" {
            if let Some(params) = parent.child_by_field_name("parameters") {
                let mut walker = params.walk();
                for child in params.named_children(&mut walker) {
                    let pname = match child.kind() {
                        "identifier" => node_text(child, source).to_string(),
                        "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
                            // First identifier child is the param name.
                            let mut w2 = child.walk();
                            let result = child
                                .named_children(&mut w2)
                                .find(|c| c.kind() == "identifier")
                                .map(|c| node_text(c, source).to_string())
                                .unwrap_or_default();
                            result
                        }
                        _ => String::new(),
                    };
                    if pname == root {
                        return true;
                    }
                }
            }
            return false;
        }
        cur = parent;
    }
    false
}

/// For an `attribute` node like `request.state.tenant_id`, return
/// `(root, leaf_attr)` = `("request", "tenant_id")` plus the
/// intermediate path segment (e.g. `"state"`). Returns None for shapes
/// we don't recognise.
fn split_request_attribute(
    node: tree_sitter::Node,
    source: &str,
) -> Option<(String, String, String)> {
    if node.kind() != "attribute" {
        return None;
    }
    // attribute = object . attribute
    let object = node.child_by_field_name("object")?;
    let leaf_attr = node.child_by_field_name("attribute")?;
    let leaf = node_text(leaf_attr, source).to_string();

    // Two-deep: request.state.X — object is itself attribute(request.state)
    if object.kind() == "attribute" {
        let inner_obj = object.child_by_field_name("object")?;
        let inner_attr = object.child_by_field_name("attribute")?;
        if inner_obj.kind() == "identifier" {
            let root = node_text(inner_obj, source).to_string();
            let mid = node_text(inner_attr, source).to_string();
            return Some((root, mid, leaf));
        }
    }
    // One-deep: request.X — root is identifier, mid is empty
    if object.kind() == "identifier" {
        let root = node_text(object, source).to_string();
        return Some((root, String::new(), leaf));
    }
    None
}

/// The `X` of `request.state.X` when *attr* is exactly that shape and its root
/// is a request parameter of the function around *anchor*.
fn python_request_state_leaf(
    attr: tree_sitter::Node,
    anchor: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    let (root, mid, leaf) = split_request_attribute(attr, source)?;
    if mid == "state" && python_root_is_request_param(anchor, source, &root) {
        Some(leaf)
    } else {
        None
    }
}

/// True when *attr* is `request.headers` (one-deep, leaf `headers`) on a
/// request parameter of the function around *anchor*.
fn python_is_request_headers(
    attr: tree_sitter::Node,
    anchor: tree_sitter::Node,
    source: &str,
) -> bool {
    let Some((root, mid, leaf)) = split_request_attribute(attr, source) else {
        return false;
    };
    mid.is_empty() && leaf == "headers" && python_root_is_request_param(anchor, source, &root)
}

/// FastAPI parameter scan: emit HeaderRead for `Header(...)` and Inject
/// for `Depends(...)`.
///
/// `name: T = Header(None, alias="X-Foo")` → HeaderRead("X-Foo")
///   covers declarative header pickup at the framework boundary.
///
/// `name: T = Depends(callee)` → Inject(name)
///   The rationale: `Depends(...)` is FastAPI's mechanism for injecting a
///   resolved value into the request lifecycle. The dependency function
///   itself does the upstream work (header read, DB lookup, license
///   resolution), and the resolved value gets bound to the parameter.
///   Marking the parameter site as Inject lets downstream rules treat
///   `def endpoint(tenant_id: str = Depends(get_tenant_id_from_header))`
///   as "auth state was injected" — the same way Rust/Axum
///   `extensions_mut().insert(T)` is treated. Without this, every
///   FastAPI gateway looks like a bunch of bare header reads with no
///   inject anywhere, and rules like `HeaderReadWithoutAuthInjectRule`
///   misfire.
fn python_extract_fastapi_header_params(
    func_node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    enclosing: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let Some(params) = func_node.child_by_field_name("parameters") else {
        return;
    };
    let mut walker = params.walk();
    for child in params.named_children(&mut walker) {
        // We care about `default_parameter` / `typed_default_parameter` —
        // the ones that carry `= Header(...)` or `= Depends(...)`.
        let Some(value_node) = python_default_call(child) else {
            continue;
        };
        let Some(callee) = value_node.child_by_field_name("function") else {
            continue;
        };
        let callee_text = node_text(callee, source);
        // `typed_default_parameter` carries an annotation (`x: T = ...`);
        // `default_parameter` does NOT (`x = ...`). Report the real typedness
        // instead of assuming every FastAPI param is annotated.
        let has_explicit_type = child.kind() == "typed_default_parameter";

        let mut w2 = child.walk();
        let pname = child
            .named_children(&mut w2)
            .find(|c| c.kind() == "identifier")
            .map(|c| node_text(c, source).to_string())
            .unwrap_or_default();
        let line = value_node.start_position().row as u32 + 1;

        // Header(...) → HeaderRead emission. `key_is_string_literal` is true ONLY
        // when the header key comes from an explicit STRING-LITERAL `alias="X-Foo"`
        // — not when it is derived from the parameter name (a syntactic guess, not
        // a literal the code actually wrote).
        if python_callee_is(callee_text, "Header") {
            let (header_name, key_is_string_literal) =
                python_header_param_key(value_node, source, &pname);
            state_flow_points.push(StateFlowPoint {
                flow_type: StateFlowType::HeaderRead,
                type_name: header_name,
                file_path: file_path.to_string(),
                line_number: line,
                enclosing_function: enclosing.to_string(),
                signals: python_evidence_signals(has_explicit_type, key_is_string_literal),
            });
            continue;
        }

        // Depends(...) → Inject emission. Use the parameter name as the
        // injected type — it's the most informative signal available
        // (e.g. `tenant_id`, `current_user`, `license_ctx`). Downstream
        // rules match on auth-flavored type-name hints. There is no string-literal
        // key here, so `key_is_string_literal` is always false.
        if python_callee_is(callee_text, "Depends") && !pname.is_empty() {
            state_flow_points.push(StateFlowPoint {
                flow_type: StateFlowType::Inject,
                type_name: pname,
                file_path: file_path.to_string(),
                line_number: line,
                enclosing_function: enclosing.to_string(),
                signals: python_evidence_signals(has_explicit_type, false),
            });
        }
    }
}

/// The call on the right of a parameter default (`x = Header(...)`,
/// `x: T = Depends(...)`) — the only parameter shapes that can carry a FastAPI
/// marker. Any other parameter, or a default that is not a call, yields `None`.
fn python_default_call(param: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let value = match param.kind() {
        "default_parameter" | "typed_default_parameter" => param.child_by_field_name("value")?,
        _ => return None,
    };
    if value.kind() != "call" {
        return None;
    }
    Some(value)
}

/// True when a callee is `name` itself or a dotted path ending in `.name`
/// (`Header`, `fastapi.Header`), but not a longer name that merely ends the
/// same way (`XHeader`).
fn python_callee_is(callee_text: &str, name: &str) -> bool {
    callee_text
        .strip_suffix(name)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// The header a `Header(...)` parameter reads, and whether that key is a
/// literal the code wrote: the string-literal `alias` when there is one,
/// otherwise FastAPI's name derived from the parameter.
fn python_header_param_key(call: tree_sitter::Node, source: &str, pname: &str) -> (String, bool) {
    match python_call_kwarg_string_literal(call, source, "alias") {
        Some(alias) => (alias, true),
        None => (python_param_to_header_name(pname), false),
    }
}

/// Return a call's keyword-argument value ONLY when it is a string LITERAL
/// (`kind == "string"`), stripped of its quotes. A non-literal alias
/// (`alias=SOME_CONST`) or an absent one yields `None`, so callers can set
/// `key_is_string_literal` truthfully rather than assuming any alias is a literal.
fn python_call_kwarg_string_literal(
    call_node: tree_sitter::Node,
    source: &str,
    key: &str,
) -> Option<String> {
    let args = call_node.child_by_field_name("arguments")?;
    let mut w = args.walk();
    for arg in args.named_children(&mut w) {
        if arg.kind() == "keyword_argument" {
            let kname = arg
                .child_by_field_name("name")
                .map(|n| node_text(n, source))
                .unwrap_or_default();
            if kname == key {
                let val = arg.child_by_field_name("value")?;
                if val.kind() != "string" {
                    return None;
                }
                let raw = node_text(val, source).trim().to_string();
                return Some(raw.trim_matches(|c| c == '"' || c == '\'').to_string());
            }
        }
    }
    None
}

/// Convert a Python parameter name (snake_case) to FastAPI's header-name
/// convention (Title-Hyphenated). e.g. `x_tenant_id` → `X-Tenant-Id`.
fn python_param_to_header_name(param: &str) -> String {
    param
        .split('_')
        .map(|seg| {
            let mut chars = seg.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().chain(chars).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// The evidence every Python state-flow point carries: found by syntax inside a
/// typed web framework, not yet matched to its counterpart. Only whether the
/// type was annotated and whether the key was a written literal vary.
fn python_evidence_signals(
    has_explicit_type: bool,
    key_is_string_literal: bool,
) -> StateFlowSignals {
    StateFlowSignals {
        has_explicit_type,
        key_is_string_literal,
        inside_typed_framework: true,
        matched_to_counterpart: false,
        escapes_via_any_cast: false,
        strategy: StateFlowStrategy::Evidence,
        match_tier: MatchTier::None,
    }
}

/// Return the node whose text span should be used as the entity's
/// source snippet. If *node* is inside a `decorated_definition`, return
/// the parent so decorators (e.g. `@app.route(...)`) are included;
/// otherwise return the node itself.
fn python_snippet_root(node: tree_sitter::Node) -> tree_sitter::Node {
    match node.up() {
        Some(p) if p.kind() == "decorated_definition" => p,
        _ => node,
    }
}

/// Extract decorators from a `decorated_definition` parent node.
///
/// Returns a JSON array value like:
/// `[{"name": "router.get", "args": ["/config/profile"]}, {"name": "require_admin", "args": []}]`
fn extract_decorators(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    // If this function/class is inside a decorated_definition, walk its decorator children
    let Some(parent) = node.up().filter(|p| p.kind() == "decorated_definition") else {
        return Vec::new();
    };

    let mut decorators = Vec::new();
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.kind() != "decorator" {
            continue;
        }
        // Decorator child structure: "@" expression
        // The expression is typically an identifier, attribute, or call
        let mut expr_cursor = child.walk();
        for deco_child in child.children(&mut expr_cursor) {
            if let Some(decorator) = python_decorator_entry(deco_child, source) {
                decorators.push(decorator);
            }
        }
    }
    decorators
}

/// One `{"name", "args"}` entry for the expression after a decorator's `@`.
/// The `@` token itself, a comment, and any expression that is not a call, a
/// name or a dotted name yield `None`.
fn python_decorator_entry(
    deco_child: tree_sitter::Node,
    source: &str,
) -> Option<serde_json::Value> {
    let (name, args) = match deco_child.kind() {
        "call" => {
            // e.g. @router.get("/path") or @Depends(verify_auth)
            let func = deco_child
                .child_by_field_name("function")
                .map(|n| node_text(n, source).to_string())
                .unwrap_or_default();
            let arguments = extract_call_args(deco_child, source);
            (func, arguments)
        }
        "identifier" | "attribute" => {
            // e.g. @require_admin or @router.middleware
            (node_text(deco_child, source).to_string(), Vec::new())
        }
        _ => return None,
    };
    Some(serde_json::json!({
        "name": name,
        "args": args,
    }))
}

/// Extract arguments from a call node as a list of string representations.
fn extract_call_args(call_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let args_node = match call_node.child_by_field_name("arguments") {
        Some(n) => n,
        None => return Vec::new(),
    };
    let mut args = Vec::new();
    let mut cursor = args_node.walk();
    for child in args_node.children(&mut cursor) {
        match child.kind() {
            "(" | ")" | "," => continue,
            _ => {
                let text = node_text(child, source).to_string();
                // Truncate very long arguments (e.g. lambda bodies) on a UTF-8
                // char boundary — a bare `&text[..197]` panics on multibyte input.
                args.push(super::truncate_chars(&text, 200));
            }
        }
    }
    args
}

/// Get the name from the first `identifier` child of a node.
fn first_identifier_child(node: tree_sitter::Node, source: &str) -> String {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "identifier" {
            return node_text(child, source).to_string();
        }
    }
    String::new()
}

/// The text of a node's named field, when the field is present.
fn python_field_text(node: tree_sitter::Node, field: &str, source: &str) -> Option<String> {
    node.child_by_field_name(field)
        .map(|n| node_text(n, source).to_string())
}

/// Extract function parameters from a `function_definition` node, as a
/// report writes them in `metadata.parameters`:
/// `[{"name": "_auth", "type": "str", "default": "Depends(verify_auth)"}]`.
fn extract_parameters(node: tree_sitter::Node, source: &str) -> Vec<ParameterDetail> {
    let Some(params_node) = node.child_by_field_name("parameters") else {
        return Vec::new();
    };

    let mut params = Vec::new();
    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        if let Some(param) = python_parameter_entry(child, source) {
            params.push(param);
        }
    }
    params
}

/// The metadata entry for one child of a `parameters` list, by parameter shape.
/// Punctuation, `self`/`cls` and shapes that are not parameters yield `None`.
fn python_parameter_entry(child: tree_sitter::Node, source: &str) -> Option<ParameterDetail> {
    match child.kind() {
        // Simple parameter: `x`
        "identifier" => python_named_parameter(node_text(child, source).to_string(), None, None),
        // `x: int` — name is first identifier child, type is in "type" field
        "typed_parameter" => python_named_parameter(
            first_identifier_child(child, source),
            python_field_text(child, "type", source),
            None,
        ),
        // `x=value`
        "default_parameter" => python_named_parameter(
            python_field_text(child, "name", source).unwrap_or_default(),
            None,
            python_field_text(child, "value", source),
        ),
        // `x: int = value`
        "typed_default_parameter" => python_named_parameter(
            python_field_text(child, "name", source).unwrap_or_default(),
            python_field_text(child, "type", source),
            python_field_text(child, "value", source),
        ),
        "list_splat_pattern" | "dictionary_splat_pattern" => {
            // *args, **kwargs
            Some(ParameterDetail {
                name: node_text(child, source).to_string(),
                splat: true,
                ..ParameterDetail::default()
            })
        }
        _ => None,
    }
}

/// `{"name", "type"?, "default"?}` for a named parameter; the receiver
/// (`self` / `cls`) is not a parameter a caller passes, so it yields `None`.
fn python_named_parameter(
    name: String,
    type_ann: Option<String>,
    default: Option<String>,
) -> Option<ParameterDetail> {
    if name == "self" || name == "cls" {
        return None;
    }
    Some(ParameterDetail {
        name,
        annotation: type_ann,
        default,
        splat: false,
    })
}

/// Extract per-function body features for Python (Tranche A of the
/// `body_features` proposal — see `docs/design/body-features.md`).
///
/// Walks the body subtree of a `function_definition` node and collects:
///   - `re.compile("...")` regex literals (origin = compile_call)
///   - direct self-recursion (function name appears as a `call` callee)
///   - `<ident> <op> <numeric_literal>` comparisons
///   - for/while loop count
///   - swallowed-exception handlers (except: pass / continue / return None)
fn extract_python_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> crate::models::BodyFeatures {
    use crate::models::BodyFeatures;

    let Some(body) = func_node.child_by_field_name("body") else {
        return BodyFeatures::default();
    };

    let mut walk = PyBodyWalk {
        features: BodyFeatures {
            // `async def foo():` — tree-sitter-python exposes the `async` keyword
            // as the first child of `function_definition`. `for_statement` inside
            // `async for` still lands here under the `for_statement` branch of the
            // loop walker.
            is_async: func_node
                .children(&mut func_node.walk())
                .any(|c| c.kind() == "async"),
            ..Default::default()
        },
        func_name,
        source,
        defs: Default::default(),
        def_sources: Default::default(),
        uses: Default::default(),
    };

    // Prune nested NAMED callables — a nested `def`/`class`'s loops, calls,
    // recursion, use-def chains and swallowed exceptions belong to it, not to the
    // enclosing function. (Lambdas are anonymous and stay attributed to the
    // parent.) Also removes the quadratic re-scan of nested bodies.
    crate::parser::walk_tree_pruned(
        body,
        &|n| matches!(n.kind(), "function_definition" | "class_definition"),
        &mut |n| walk.visit(n),
    );

    let PyBodyWalk {
        mut features,
        defs,
        def_sources,
        uses,
        ..
    } = walk;
    features.use_def_chains = python_use_def_chains(defs, uses, def_sources);

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses = crate::parser::parameter_use_lines(
        body,
        source,
        &extract_python_parameters(func_node, source),
    );

    features
}

/// What the single walk over a Python function body accumulates: the features
/// themselves, plus the use-def bookkeeping finalised into chains at the end.
struct PyBodyWalk<'a> {
    /// The features filled in as nodes are met.
    features: crate::models::BodyFeatures,
    /// The function's own name, to recognise a call to itself.
    func_name: &'a str,
    /// The file's text.
    source: &'a str,
    /// Use-def chain bookkeeping (§M2). Keyed by variable name → first
    /// def line / ordered set of use lines. Finalised into
    /// `features.use_def_chains` at the end of the walk.
    defs: PyDefs,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: PyDefSources,
    /// Ordered use lines per variable, keyed like `defs`.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl PyBodyWalk<'_> {
    /// Dispatch one body node to the fact it can carry.
    fn visit(&mut self, n: tree_sitter::Node) {
        match n.kind() {
            "for_statement" | "while_statement" => {
                self.features.loop_count += 1;
                self.features.loop_spans.push(crate::models::LoopSpan {
                    start_line: n.start_position().row as u32 + 1,
                    end_line: n.end_position().row as u32 + 1,
                });
            }
            "comparison_operator" => self.record_comparison(n),
            "call" => self.record_call(n),
            "except_clause" => self.record_except(n),
            // §M2 — Python use-def extraction. `(assignment left: …
            // right: …)` defines whatever identifiers live in `left`;
            // `(augmented_assignment …)` both defines and uses its
            // target. Plain `identifier` nodes elsewhere in the body
            // count as uses (when the variable was defined earlier).
            "assignment" | "augmented_assignment" => {
                python_record_assignment_defs(n, self.source, &mut self.defs, &mut self.def_sources)
            }
            "identifier" => self.record_identifier_use(n),
            "attribute" => self.record_attribute(n),
            _ => {}
        }
    }

    /// Count a comparison that sets a name against a number.
    fn record_comparison(&mut self, n: tree_sitter::Node) {
        if python_is_numeric_comparison(n) {
            self.features.numeric_comparisons += 1;
        }
    }

    /// A call: self-recursion, its argument flow, and a `re.compile` pattern.
    fn record_call(&mut self, n: tree_sitter::Node) {
        let Some(callee) = n.child_by_field_name("function") else {
            return;
        };
        let callee_text = node_text(callee, self.source);
        // Self-recursion: `func_name(...)` or `self.func_name(...)`.
        let tail = callee_text.rsplit('.').next().unwrap_or(callee_text);
        if tail == self.func_name {
            self.features.recursive = true;
        }
        // §M3 — argument-flow. Capture positional + keyword
        // args that are plain identifiers.
        if let Some(args) = n.child_by_field_name("arguments") {
            let flow = extract_py_arg_flow(callee_text, n, args, self.source);
            self.features.argument_flows.push(flow);
        }
        if let Some(regex) = python_compiled_regex(n, callee_text, self.source) {
            self.features.regex_literals.push(regex);
        }
    }

    /// Count an `except` whose body does nothing.
    fn record_except(&mut self, n: tree_sitter::Node) {
        if is_python_swallowed_handler(n, self.source) {
            self.features.swallowed_exceptions += 1;
        }
    }

    /// A bare name read: a use of a variable defined earlier in the function.
    fn record_identifier_use(&mut self, n: tree_sitter::Node) {
        if python_identifier_is_not_a_read(n) {
            return;
        }
        let text = node_text(n, self.source).to_string();
        if text.is_empty() || !is_identifier_like(&text) {
            return;
        }
        // Only record as a use if the variable was defined
        // earlier in the same function — keeps the signal local
        // and drops builtins / imports.
        if self.defs.contains_key(&text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text).or_default().push(line);
        }
    }

    /// §M8 — Python object-property tracking. `self.x = req.body`
    /// emits a def of the dotted path `self.x`; later references
    /// to `self.x` become uses of the same key. Enables tracking
    /// taint across object-shape mutations.
    fn record_attribute(&mut self, n: tree_sitter::Node) {
        // Only process the outermost attribute — the walker also
        // yields the inner `attribute` of `a.b.c` and we want one
        // entry per access, not three.
        if n.up().map(|p| p.kind() == "attribute").unwrap_or(false) {
            return;
        }
        let Some(path) = py_dotted_path(n, self.source) else {
            return;
        };
        let line = n.start_position().row as u32 + 1;
        // Distinguish def vs use by the enclosing node.
        if python_is_assignment_target(n) {
            self.record_attribute_def(n, path, line);
        } else if self.defs.contains_key(&path) {
            self.uses.entry(path).or_default().push(line);
        }
    }

    /// The dotted path on the left of an assignment: its first def (with what it
    /// was built from), and a use too when the assignment is augmented.
    fn record_attribute_def(&mut self, n: tree_sitter::Node, path: String, line: u32) {
        let is_new = !self.defs.contains_key(&path);
        self.defs.entry(path.clone()).or_insert(line);
        if is_new {
            if let Some(rhs) = n.up().and_then(|p| p.child_by_field_name("right")) {
                let sources = py_def_sources(rhs, self.source);
                if !sources.is_empty() {
                    self.def_sources.insert(path.clone(), sources);
                }
            }
        }
        // An augmented assignment is also a use (e.g. `self.x += ...`).
        if n.up()
            .map(|p| p.kind() == "augmented_assignment")
            .unwrap_or(false)
            && self.defs.contains_key(&path)
        {
            self.uses.entry(path).or_default().push(line);
        }
    }
}

/// ts grammar: (comparison_operator left:expr operators:* right:expr*)
/// We approximate: any comparison whose any-side is a literal integer and whose
/// other side is a name, attribute or subscript.
fn python_is_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_int = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        match child.kind() {
            "identifier" | "attribute" | "subscript" => has_ident = true,
            "integer" | "float" => has_int = true,
            _ => {}
        }
    }
    has_ident && has_int
}

/// The pattern of `re.compile("PATTERN", flags=...)`, when the call is that and
/// its first string argument is a literal.
fn python_compiled_regex(
    call: tree_sitter::Node,
    callee_text: &str,
    source: &str,
) -> Option<crate::models::RegexLiteral> {
    if callee_text != "re.compile" {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let lit = first_string_arg(args, source)?;
    Some(crate::models::RegexLiteral {
        pattern: cap200(&lit),
        flags: String::new(),
        line: call.start_position().row as u32 + 1,
        origin: crate::models::RegexOrigin::CompileCall,
    })
}

/// True when a body identifier is not a read of a variable: the target of an
/// assignment, the name a `def` / `class` declares, or a segment of an
/// `attribute` path (`attribute` handles the dotted use itself).
fn python_identifier_is_not_a_read(n: tree_sitter::Node) -> bool {
    let Some(parent) = n.up() else {
        return false;
    };
    let pk = parent.kind();
    if pk == "assignment" || pk == "augmented_assignment" {
        // The LHS identifier is a def, not a use.
        if parent
            .child_by_field_name("left")
            .map(|l| l.id() == n.id())
            .unwrap_or(false)
        {
            return true;
        }
    }
    // Skip the name field of `def` / `class` declarations.
    if matches!(pk, "function_definition" | "class_definition")
        && parent
            .child_by_field_name("name")
            .map(|name| name.id() == n.id())
            .unwrap_or(false)
    {
        return true;
    }
    // Skip identifiers that are part of an `attribute`
    // path — `attribute` handles the dotted use itself.
    pk == "attribute"
}

/// True when the node is the left side of an assignment or augmented assignment.
fn python_is_assignment_target(n: tree_sitter::Node) -> bool {
    n.up()
        .map(|p| {
            matches!(p.kind(), "assignment" | "augmented_assignment")
                && p.child_by_field_name("left")
                    .map(|l| l.id() == n.id())
                    .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// First def line of each variable, keyed by name.
type PyDefs = std::collections::HashMap<String, u32>;

/// What each definition was built FROM, keyed like [`PyDefs`].
type PyDefSources = std::collections::HashMap<String, Vec<String>>;

/// Record the names an `assignment` / `augmented_assignment` binds, each with
/// the identifiers its right-hand side was built from.
fn python_record_assignment_defs(
    assignment: tree_sitter::Node,
    source: &str,
    defs: &mut PyDefs,
    def_sources: &mut PyDefSources,
) {
    if let Some(lhs) = assignment.child_by_field_name("left") {
        // §M5 — the right-hand side, collected once and attached to
        // every target this assignment defines. A destructuring
        // target list shares one source expression, which is what
        // the source expression is.
        let sources = assignment
            .child_by_field_name("right")
            .map(|rhs| py_def_sources(rhs, source))
            .unwrap_or_default();
        let line = assignment.start_position().row as u32 + 1;
        crate::parser::define_with_sources(defs, def_sources, sources, |found| {
            collect_py_assignment_targets(lhs, source, line, found);
        });
    }
}

/// Finalise chains — one per defined variable, ordered by def line then name.
fn python_use_def_chains(
    defs: PyDefs,
    mut uses: std::collections::HashMap<String, Vec<u32>>,
    mut def_sources: PyDefSources,
) -> Vec<crate::models::UseDefChain> {
    let mut chains: Vec<crate::models::UseDefChain> = defs
        .into_iter()
        .map(|(variable, def_line)| {
            let mut use_lines = uses.remove(&variable).unwrap_or_default();
            use_lines.sort_unstable();
            use_lines.dedup();
            let def_contains = def_sources.remove(&variable).unwrap_or_default();
            crate::models::UseDefChain {
                variable,
                def_line,
                use_lines,
                def_contains,
            }
        })
        .collect();
    chains.sort_by(|a, b| {
        a.def_line
            .cmp(&b.def_line)
            .then(a.variable.cmp(&b.variable))
    });
    chains
}

/// Walk the LHS of an `assignment` / `augmented_assignment` node and
/// record every bound identifier as a def at *def_line*. Tuple /
/// list unpacking is handled; subscript / attribute targets
/// (`obj[k] = …`, `self.x = …`) mutate an existing binding and are
/// intentionally skipped.
fn collect_py_assignment_targets(
    node: tree_sitter::Node,
    source: &str,
    def_line: u32,
    defs: &mut std::collections::HashMap<String, u32>,
) {
    // Explicit stack — deeply-nested destructuring patterns (`(((x)))`, nested
    // tuple/list patterns) would otherwise recurse per level and overflow.
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => {
                let name = node_text(n, source).to_string();
                if !name.is_empty() && is_identifier_like(&name) {
                    defs.entry(name).or_insert(def_line);
                }
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" => {
                let mut cur = n.walk();
                for child in n.children(&mut cur) {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
}

/// §M8 — build a dotted path from an `attribute` / `identifier` chain
/// (Python). `self.x.y` → `"self.x.y"`. Returns `None` when the base
/// of the chain is not a plain identifier (subscript / call targets
/// aren't modelled because they don't correspond to a stable variable
/// name).
fn py_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent down the `object` chain — a deeply-nested `a.b.c.d…`
    // attribute chain (legal within DEFAULT_MAX_FILE_SIZE) would otherwise
    // recurse once per segment and overflow the blocking-worker stack.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" => {
                let text = node_text(cur, source);
                if !is_identifier_like(text) {
                    return None;
                }
                parts.push(text);
                break;
            }
            "attribute" => {
                let attr = cur.child_by_field_name("attribute")?;
                let attr_name = node_text(attr, source);
                if !is_identifier_like(attr_name) {
                    return None;
                }
                parts.push(attr_name);
                cur = cur.child_by_field_name("object")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// True when the text is a name Python would accept: a letter or `_`, then
/// letters, digits or `_`. Filters error-recovery fragments out of use-def facts.
fn is_identifier_like(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// §M3 — extract an `ArgumentFlow` from a Python `call` node.
///
/// Positional args become `Some(name)` when the arg is a plain
/// identifier, `None` otherwise. Keyword args (`foo(x=y)`) become a
/// `{parameter -> value_identifier}` entry in `keyword`.
///
/// §M4 — for every non-identifier positional arg, walks the sub-tree
/// and records every identifier reached (f-string interpolations,
/// string concat operands, attribute / call nested identifiers).
/// Parallel-indexed with `positional` so consumers can answer
/// "is tainted `x` reachable through this arg?" even when the arg
/// is a complex expression.
fn extract_py_arg_flow(
    callee_text: &str,
    call_node: tree_sitter::Node,
    args_node: tree_sitter::Node,
    source: &str,
) -> crate::models::ArgumentFlow {
    use crate::models::ArgumentFlow;
    use std::collections::BTreeMap;

    let mut positional: Vec<Option<String>> = Vec::new();
    let mut positional_contained: Vec<Vec<String>> = Vec::new();
    let mut keyword: BTreeMap<String, String> = BTreeMap::new();

    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        match child.kind() {
            // Surface punctuation we can skip cleanly.
            "(" | ")" | "," => continue,
            "keyword_argument" => {
                if let Some((kw, v)) = python_keyword_identifier_pair(child, source) {
                    keyword.insert(kw, v);
                }
            }
            _ => {
                let (direct, contained) = python_positional_argument(child, source);
                positional.push(direct);
                positional_contained.push(contained);
            }
        }
    }

    ArgumentFlow {
        callee: callee_text.to_string(),
        line: call_node.start_position().row as u32 + 1,
        positional,
        positional_contained,
        keyword,
    }
}

/// `(parameter, value)` for a keyword argument `foo(x=y)` whose value is a plain
/// identifier and whose both sides are valid names; anything else is `None`.
fn python_keyword_identifier_pair(
    kwarg: tree_sitter::Node,
    source: &str,
) -> Option<(String, String)> {
    let name_n = kwarg.child_by_field_name("name")?;
    let value_n = kwarg.child_by_field_name("value")?;
    if value_n.kind() != "identifier" {
        return None;
    }
    let kw = node_text(name_n, source);
    let v = node_text(value_n, source);
    if is_identifier_like(kw) && is_identifier_like(v) {
        Some((kw.to_string(), v.to_string()))
    } else {
        None
    }
}

/// One positional argument as `(direct name, identifiers it contains)`, the two
/// parallel entries of an `ArgumentFlow`.
fn python_positional_argument(
    child: tree_sitter::Node,
    source: &str,
) -> (Option<String>, Vec<String>) {
    match child.kind() {
        "identifier" => {
            let name = node_text(child, source).to_string();
            if is_identifier_like(&name) {
                (Some(name.clone()), vec![name])
            } else {
                (None, Vec::new())
            }
        }
        // Call-site splats: `foo(*args)` / `foo(**kw)`. The grammar
        // wraps the value in `list_splat` / `dictionary_splat` with
        // the inner expression as the only real child. When that
        // expression is a bare identifier, treat it as a direct
        // positional so §M9 and taint-reach see it plainly rather
        // than needing to walk `positional_contained`.
        "list_splat" | "dictionary_splat" => match python_splat_identifier(child, source) {
            Some(name) => (Some(name.clone()), vec![name]),
            None => (None, python_sorted_contained_identifiers(child, source)),
        },
        // Non-identifier positional arg — surface None + walk
        // the sub-tree to collect every identifier inside.
        _ => (None, python_sorted_contained_identifiers(child, source)),
    }
}

/// The name splatted by `*args` / `**kw`: the splat's first `identifier` child,
/// when it is a valid name.
fn python_splat_identifier(splat: tree_sitter::Node, source: &str) -> Option<String> {
    let mut sc = splat.walk();
    let sub = splat
        .children(&mut sc)
        .find(|sub| sub.kind() == "identifier")?;
    let t = node_text(sub, source);
    if is_identifier_like(t) {
        Some(t.to_string())
    } else {
        None
    }
}

/// Every identifier inside an argument, sorted and without repeats.
fn python_sorted_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut idents = collect_py_contained_identifiers(node, source);
    idents.sort();
    idents.dedup();
    idents
}

/// §M5 — the Python binding of [`crate::parser::contained_with_paths`].
fn py_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_py_contained_identifiers,
        py_dotted_path,
        &["attribute"],
    )
}

/// §M4 — walk an argument sub-tree and return every identifier found.
/// Skips identifiers that are the `function` of a nested call (those
/// are callee names, not data values) and attribute / subscript
/// targets whose tail is a keyword-only access (we want the *object*
/// being used, not the method name).
fn collect_py_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    crate::parser::walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        // Skip when this identifier is the `function` field of a
        // nested `call` — that's the callee name, not data.
        if let Some(parent) = n.up() {
            if parent.kind() == "call"
                && parent
                    .child_by_field_name("function")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            // Skip attribute `.x` tail — we keep the object (`obj.x`
            // contributes `obj`), not the attribute name.
            if parent.kind() == "attribute"
                && parent
                    .child_by_field_name("attribute")
                    .map(|a| a.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
        }
        let text = node_text(n, source).to_string();
        if is_identifier_like(&text) {
            out.push(text);
        }
    });
    out
}

/// The declared parameters of a Python function, in source order.
///
/// `extract_python_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_python_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(params_node) = func_node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut params: Vec<String> = Vec::new();
    let mut cur = params_node.walk();
    for child in params_node.children(&mut cur) {
        let Some(name) = python_parameter_name(child, source) else {
            continue;
        };
        if name == "self" || name == "cls" {
            continue;
        }
        if !name.is_empty() && is_identifier_like(&name) {
            params.push(name);
        }
    }
    params
}

/// The name one child of a `parameters` list declares, by parameter shape;
/// punctuation and anything else that declares nothing yields `None`.
fn python_parameter_name(child: tree_sitter::Node, source: &str) -> Option<String> {
    let name = match child.kind() {
        "identifier" => node_text(child, source).to_string(),
        "typed_parameter" => first_identifier_child(child, source),
        "default_parameter" | "typed_default_parameter" => {
            python_field_text(child, "name", source).unwrap_or_default()
        }
        // Positional splat (`*args`, `**kwargs`) also consume an index.
        "list_splat_pattern" | "dictionary_splat_pattern" => {
            let t = node_text(child, source);
            t.trim_start_matches('*').to_string()
        }
        _ => return None,
    };
    Some(name)
}

/// §M5 — Python: detect when a function directly returns one of its
/// parameters and return the 0-indexed parameter position. Ignores
/// `self` / `cls` when counting indices so the mapping matches what
/// `metadata.parameters` exposes (and what consumer taint-summaries
/// expect). Every directly-returned parameter is reported, sorted.
pub(crate) fn extract_python_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_python_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let Some(body) = func_node.child_by_field_name("body") else {
        return Vec::new();
    };
    // BTreeSet → sorted + deduplicated set of EVERY directly-returned param index.
    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    crate::parser::walk_tree_pruned(
        body,
        &|n| matches!(n.kind(), "function_definition" | "class_definition"),
        &mut |n| {
            if n.kind() != "return_statement" {
                return;
            }
            // Skip `return` inside nested functions.
            if python_return_is_nested(n, body) {
                return;
            }
            let Some(value) = python_returned_expression(n) else {
                return;
            };
            if value.kind() != "identifier" {
                return;
            }
            let text = node_text(value, source);
            if let Some(idx) = params.iter().position(|p| p == text) {
                matched.insert(idx as u32);
            }
        },
    );
    matched.into_iter().collect()
}

/// True when a `return` sits inside a function or lambda nested in *body*, so it
/// returns from that callable and not from the one being measured.
fn python_return_is_nested(ret: tree_sitter::Node, body: tree_sitter::Node) -> bool {
    let mut parent = ret.up();
    while let Some(p) = parent {
        if p.id() == body.id() {
            break;
        }
        if p.kind() == "function_definition" || p.kind() == "lambda" {
            return true;
        }
        parent = p.up();
    }
    false
}

/// Find the returned expression — first non-`return` / non-comment child.
fn python_returned_expression(ret: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut cur = ret.walk();
    let value = ret
        .children(&mut cur)
        .find(|child| child.kind() != "return" && child.kind() != "comment");
    value
}

/// The first string literal among a call's arguments, without its quotes.
fn first_string_arg(args_node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        if child.kind() == "string" {
            // Strip the wrapping quotes.
            let raw = node_text(child, source);
            return Some(strip_python_string_quotes(raw).to_string());
        }
    }
    None
}

/// The content of a string literal: its `r`/`b`/`f` prefix and its single or
/// triple quotes removed. Text that is not quoted comes back unchanged.
fn strip_python_string_quotes(s: &str) -> &str {
    // Handles plain "...", '...', and r"..."/b"..." prefixes.
    let trimmed = s.trim_start_matches(['r', 'R', 'b', 'B', 'f', 'F']);
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 6 && (&bytes[..3] == b"\"\"\"" || &bytes[..3] == b"'''") {
        return &trimmed[3..trimmed.len() - 3];
    }
    if bytes.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') {
        return &trimmed[1..trimmed.len() - 1];
    }
    trimmed
}

/// A regex pattern capped at 200 bytes on a character boundary, so one huge
/// literal cannot bloat the report.
fn cap200(s: &str) -> String {
    super::truncate_chars(s, 200)
}

/// True when an `except` clause swallows the exception: its body is empty of
/// statements, or is a lone `pass`, `continue`, `return` or `return None`.
fn is_python_swallowed_handler(except_node: tree_sitter::Node, source: &str) -> bool {
    // Find the body of the except clause; look at non-comment statements.
    let block = except_node
        .children(&mut except_node.walk())
        .find(|c| c.kind() == "block");
    let block = match block {
        Some(b) => b,
        None => return false,
    };
    let mut stmts: Vec<tree_sitter::Node> = Vec::new();
    let mut cur = block.walk();
    for child in block.children(&mut cur) {
        if child.kind() != "comment" {
            stmts.push(child);
        }
    }
    if stmts.is_empty() {
        return true;
    }
    if stmts.len() > 1 {
        return false;
    }
    let only = stmts[0];
    matches!(
        node_text(only, source).trim(),
        "pass" | "continue" | "return" | "return None"
    )
}

/// Python base classes that mark a class as an enum. The trailing
/// identifier is matched, so `enum.Enum` counts as `Enum`.
const PY_ENUM_BASES: &[&str] = &["Enum", "IntEnum", "StrEnum", "IntFlag", "Flag"];

/// Trailing identifier of a (possibly dotted) base-class expression:
/// `enum.Enum` -> `Enum`, `Enum` -> `Enum`.
fn python_trailing_ident(s: &str) -> &str {
    s.rsplit('.').next().unwrap_or(s).trim()
}

/// True when a `class_definition`'s base-class list (`superclasses`, an
/// `argument_list`) contains one of the standard library enum bases.
fn python_class_is_enum(class_node: tree_sitter::Node, source: &str) -> bool {
    let supers = match class_node.child_by_field_name("superclasses") {
        Some(s) => s,
        None => return false,
    };
    let mut cur = supers.walk();
    for child in supers.named_children(&mut cur) {
        let txt = node_text(child, source);
        if PY_ENUM_BASES.contains(&python_trailing_ident(txt)) {
            return true;
        }
    }
    false
}

/// Collect enum members: top-level plain assignments in the class `body`
/// (`block`) whose left side is a bare `identifier` (`RED = 1`). Dunder /
/// `_`-prefixed names are skipped. All variants are unit-arity in Python.
fn python_enum_variants(class_node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(body) = class_node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for stmt in body.named_children(&mut cur) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let mut sc = stmt.walk();
        for sub in stmt.named_children(&mut sc) {
            if let Some(name) = python_enum_member_name(sub, source) {
                out.push(serde_json::json!({ "name": name, "arity": "unit" }));
            }
        }
    }
    out
}

/// The member an enum class body statement declares: a plain `NAME = value`
/// whose name is a bare identifier not starting with `_`.
fn python_enum_member_name<'s>(sub: tree_sitter::Node, source: &'s str) -> Option<&'s str> {
    if sub.kind() != "assignment" {
        return None;
    }
    // Annotated assignments (`x: int = 1`) are fields, not members.
    if sub.child_by_field_name("type").is_some() {
        return None;
    }
    let left = sub.child_by_field_name("left")?;
    if left.kind() != "identifier" {
        return None;
    }
    let name = node_text(left, source);
    if name.starts_with('_') {
        return None;
    }
    Some(name)
}

/// Collect dataclass / `__annotations__` fields: top-level annotated
/// assignments in the class `body` (`x: int` / `x: str = 3`) whose left side
/// is a bare `identifier`.
fn python_class_fields(class_node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(body) = class_node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for stmt in body.named_children(&mut cur) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let mut sc = stmt.walk();
        for sub in stmt.named_children(&mut sc) {
            if let Some(name) = python_annotated_field_name(sub, source) {
                out.push(serde_json::Value::String(name.to_string()));
            }
        }
    }
    out
}

/// The field a class body statement annotates (`x: int`, `x: str = 3`), when its
/// left side is a bare identifier. In tree-sitter-python these surface either as
/// an `annotated_assignment` node or an `assignment` carrying a `type` field.
fn python_annotated_field_name<'s>(sub: tree_sitter::Node, source: &'s str) -> Option<&'s str> {
    let is_annotated = sub.kind() == "annotated_assignment"
        || (sub.kind() == "assignment" && sub.child_by_field_name("type").is_some());
    if !is_annotated {
        return None;
    }
    let left = sub.child_by_field_name("left")?;
    if left.kind() != "identifier" {
        return None;
    }
    Some(node_text(left, source))
}

/// Extract function and class definitions from a Python parse tree.
/// Single-pass composite extraction: entities, imports, inheritance edges and
/// call edges collected from ONE tree traversal instead of four. Each fact
/// family keeps its per-node visitor (shared with the focused `extract_*`
/// functions, which remain for subtree-specific use and tests) — this only
/// changes HOW MANY times the tree is walked, never what is extracted.
pub fn extract_core_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    dependencies: &mut Vec<Dependency>,
    call_edges: Option<&mut Vec<CallEdge>>,
) {
    // Two closures rather than a per-node branch: when the plan does not
    // read call edges, the call visitor is not dispatched at all. Scope
    // attribution comes from the walk-maintained tracker, not per-node
    // ancestor climbs.
    let mut scopes = python_scope_tracker(source, file_path);
    match call_edges {
        Some(calls) => walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
            entity_node(node, source, file_path, entities, scopes);
            import_node(node, source, file_path, dependencies);
            inheritance_node(node, source, file_path, dependencies);
            call_node(node, source, file_path, calls, scopes);
        }),
        None => walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
            entity_node(node, source, file_path, entities, scopes);
            import_node(node, source, file_path, dependencies);
            inheritance_node(node, source, file_path, dependencies);
        }),
    }
}

/// The tracker every Python extraction walk shares: `def`s are the callable
/// kinds, classes + `def`s the scope chain (nested functions qualify names),
/// and each lambda a caller of its own, `<lambdaN>`.
///
/// A COMPREHENSION IS NOT A FUNCTION a user names, though Python runs it in
/// a scope of its own: `[self.m() for _ in range(3)]` in `outer` is `outer`'s
/// call, as the reader of the source sees it, and no entity is made for it.
fn python_scope_tracker<'s>(source: &'s str, file_path: &'s str) -> ScopeTracker<'s> {
    ScopeTracker::new(
        source,
        file_path,
        &["function_definition"],
        "name",
        SCOPE_KINDS,
    )
    .naming_lambdas("lambda")
}

/// Every function, method, class and enum of a Python tree as entities, with
/// their decorators, parameters, fields or variants and body features.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut scopes = python_scope_tracker(source, file_path);
    walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        entity_node(node, source, file_path, entities, scopes);
    });
}

/// Per-node visitor behind [`extract_entities`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &ScopeTracker<'_>,
) {
    match node.kind() {
        "function_definition" => {
            python_function_entity(node, source, file_path, entities, scopes);
        }
        "class_definition" => python_class_entity(node, source, file_path, entities, scopes),
        // The NAMED node: the keyword `lambda` is a node of that kind too.
        "lambda" if node.is_named() => {
            python_lambda_entity(node, source, file_path, entities, scopes)
        }
        _ => {}
    }
}

/// `x = lambda n: n + 1` declares a function with no name. It is an entity
/// called `<lambdaN>`, N its place among the file's lambdas in source order
/// — the spelling PyCG's call graphs use — so a call on `x`, or on the
/// parameter a caller passed it to, has a declaration to reach.
fn python_lambda_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &ScopeTracker<'_>,
) {
    // The name the tracker opened it under, which its calls carry.
    let Some(qname) = scopes.opened_here(node).map(str::to_string) else {
        return;
    };
    let name = qname.rsplit("::").next().unwrap_or(&qname).to_string();
    let scope = scopes.enclosing_scope(node);
    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type: if scope.is_some() {
            EntityKind::Method
        } else {
            EntityKind::Function
        },
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: Visibility::Private,
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    });
}

/// `<lambdaN>`, the name of each lambda of a tree by its node: N its place
/// among the file's lambdas in source order, counted from one — the count
/// [`ScopeTracker::naming_lambdas`] keeps, for a reader walking without one.
/// One walk for the file, on the first name asked: ranking each lambda
/// walked the whole file again, and a file passing none walks nothing.
pub(crate) struct LambdaNames<'t> {
    root: tree_sitter::Node<'t>,
    ranks: std::cell::OnceCell<std::collections::HashMap<usize, u32>>,
}

impl<'t> LambdaNames<'t> {
    /// The lambdas under `root`, ranked when one is first asked for.
    pub(crate) fn of(root: tree_sitter::Node<'t>) -> Self {
        Self {
            root,
            ranks: std::cell::OnceCell::new(),
        }
    }

    /// The name of the lambda written at `node`.
    pub(crate) fn name_of(&self, node: tree_sitter::Node) -> String {
        let ranks = self.ranks.get_or_init(|| {
            let mut ranks = std::collections::HashMap::new();
            walk_tree(self.root, &mut |n| {
                if n.kind() == "lambda" && n.is_named() {
                    let rank = ranks.len() as u32 + 1;
                    ranks.insert(n.id(), rank);
                }
            });
            ranks
        });
        let rank = ranks.get(&node.id()).copied().unwrap_or(0);
        format!("<lambda{rank}>")
    }
}

/// The function a node is written in as a call's `caller` names it: the
/// lambda whose BODY holds it — a default is evaluated around the lambda —
/// else the named `def` around it, else the file's own code.
fn python_enclosing_function(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    lambdas: &LambdaNames<'_>,
) -> String {
    let lambda = std::iter::successors(node.up(), |n| n.up())
        .take_while(|n| n.kind() != "function_definition")
        .find(|n| {
            n.kind() == "lambda"
                && n.child_by_field_name("body")
                    .is_some_and(|body| node.start_byte() >= body.start_byte())
        });
    if let Some(lambda) = lambda {
        let scope = find_enclosing_scope(lambda, source, SCOPE_KINDS);
        return qualified_name(file_path, scope.as_deref(), &lambdas.name_of(lambda));
    }
    find_enclosing_function_qualified(
        node,
        source,
        file_path,
        &["function_definition"],
        "name",
        SCOPE_KINDS,
    )
    .unwrap_or_else(|| format!("{}::<module>", file_path))
}

/// Add `values` under `key` in an entity's metadata, unless there are none.
fn python_insert_non_empty(
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
    values: Vec<serde_json::Value>,
) {
    if !values.is_empty() {
        metadata.insert(key.to_string(), serde_json::Value::Array(values));
    }
}

/// A leading underscore marks a name private by convention; a dunder
/// (`__init__`) is Python's own protocol and stays public.
fn python_name_visibility(name: &str) -> Visibility {
    if name.starts_with('_') && !name.starts_with("__") {
        Visibility::Private
    } else {
        Visibility::Public
    }
}

/// The entity for a `def`: a method inside a class or function scope, a
/// function otherwise, with its decorators, parameters and body features.
fn python_function_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &ScopeTracker<'_>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let entity_type = if scope.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    let visibility = python_name_visibility(&name);
    let qname = qualified_name(file_path, scope.as_deref(), &name);

    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    python_insert_non_empty(
        &mut metadata,
        "decorators",
        extract_decorators(node, source),
    );
    let mut metadata = Metadata::from(metadata);
    metadata.parameters = extract_parameters(node, source);

    let body_features = Some(extract_python_body_features(node, &name, source));
    let returns_args = extract_python_returns_args(node, source);
    let parameters = extract_python_parameters(node, source);

    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(crate::parser::node_end_line(node)),
        // If the function / class is inside a
        // `decorated_definition`, use the DECORATED
        // node for the snippet so @app.route / @get /
        // etc. show up for the §M1 entry-point
        // classifier.
        source_snippet: crate::parser::node_snippet(python_snippet_root(node), source),
        content_digest: crate::parser::node_digest(python_snippet_root(node), source),
        visibility,
        documented: None,
        non_production: None,
        metadata,
        body_features,
        entry_point: None,
        parameters,
        returns_args,
    });
}

/// The entity for a `class`: an enum with its variants when it derives from a
/// standard enum base, a class with its annotated fields otherwise.
fn python_class_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &ScopeTracker<'_>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let qname = qualified_name(file_path, scope.as_deref(), &name);

    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    python_insert_non_empty(
        &mut metadata,
        "decorators",
        extract_decorators(node, source),
    );

    // Python enum idiom: `class Color(Enum): RED = 1` -> Enum
    // entity with unit-arity variants. Otherwise treat top-level
    // annotated assignments as dataclass / __annotations__ fields.
    let entity_type = if python_class_is_enum(node, source) {
        python_insert_non_empty(
            &mut metadata,
            "variants",
            python_enum_variants(node, source),
        );
        EntityKind::Enum
    } else {
        python_insert_non_empty(&mut metadata, "fields", python_class_fields(node, source));
        EntityKind::Class
    };

    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(crate::parser::node_end_line(node)),
        source_snippet: crate::parser::node_snippet(node, source),
        content_digest: crate::parser::node_digest(node, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: metadata.into(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    });
}

/// Emit class-inheritance edges (`DependencyType::Extends`): for
/// `class Sub(Base): …`, an edge from the subclass's qualified_name to each base
/// class's unqualified name. Python has no interface/implements distinction, so
/// every base is `Extends`. Skips `object`, metaclass kwargs, and generic
/// parameterisations. Identity-consistent with `extract_entities` (same
/// `find_enclosing_scope` / `qualified_name`) so the `source` equals the
/// subclass entity's key — which is how the consumer joins the hierarchy.
pub fn extract_inheritance(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        inheritance_node(node, source, file_path, dependencies);
    });
}

/// Per-node visitor behind [`extract_inheritance`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn inheritance_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    if node.kind() != "class_definition" {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let source_qn = qualified_name(file_path, scope.as_deref(), &name);
    let Some(supers) = node.child_by_field_name("superclasses") else {
        return;
    };
    let mut cur = supers.walk();
    for child in supers.named_children(&mut cur) {
        // `ParamType[bool]` and `t.Generic[T]` NAME THEIR CLASS before the
        // brackets: the parameters are types, the base is `ParamType`. Skipped,
        // they left click's eighteen parameter types with no base, and every
        // `self.fail(…)` they inherit unplaced.
        let named = match child.kind() {
            "subscript" => child.child_by_field_name("value"),
            _ => Some(child),
        };
        let base = match named.map(|n| (n, n.kind())) {
            // `Base` / `pkg.Base` / dotted — WRITTEN WHOLE, as a dependency's
            // target always is: `threading.Thread` is not the `Thread` some
            // module of the tree declares, and only the qualifier says so.
            // Whoever joins by name reads the tail. `keyword_argument`
            // (metaclass=…) is skipped.
            Some((n, "identifier" | "attribute" | "dotted_name")) => {
                node_text(n, source).split_whitespace().collect::<String>()
            }
            _ => continue,
        };
        let tail = python_trailing_ident(&base);
        if tail.is_empty() || tail == "object" {
            continue;
        }
        dependencies.push(Dependency::declared(
            source_qn.clone(),
            base,
            DependencyType::Extends,
            DependencyStrength::Strong,
        ));
    }
}

/// Extract import statements as dependency edges.
pub fn extract_imports(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        import_node(node, source, file_path, dependencies);
    });
}

/// The imported names of an `import_from_statement`, using the LOCAL binding
/// when aliased (`from . import mod as m` → `mod`, since the target path is
/// built from the exported name, not the alias).
fn import_from_names(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children_by_field_name("name", &mut cursor) {
        match child.kind() {
            "dotted_name" => out.push(node_text(child, source).to_string()),
            "aliased_import" => {
                if let Some(n) = child.child_by_field_name("name") {
                    out.push(node_text(n, source).to_string());
                }
            }
            _ => {}
        }
    }
    out
}

/// Per-node visitor behind [`extract_imports`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    match node.kind() {
        "import_statement" => python_import_statement_deps(node, source, file_path, dependencies),
        "import_from_statement" => {
            python_import_from_deps(node, source, file_path, dependencies);
        }
        _ => {}
    }
}

/// A strong `Imports` edge from the file to `target`.
fn python_push_import(
    dependencies: &mut Vec<Dependency>,
    file_path: &str,
    target: String,
    statement: tree_sitter::Node,
) {
    dependencies.push(
        Dependency::declared(
            file_path.to_string(),
            target,
            DependencyType::Imports,
            DependencyStrength::Strong,
        )
        .at_line(super::node_start_line(statement)),
    );
}

/// `import a.b [as x] [, c]`: one edge per imported module.
///
/// Every `name` of the statement, not the first: `import os, sys` imports
/// two modules. And an alias's module, not its text: the first `name` of
/// `import shop.api.store.orders as store` is the whole `aliased_import`,
/// and its text — `shop.api.store.orders as store` — named no module, so the
/// edge resolved nowhere and was published `outside`.
fn python_import_statement_deps(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    let mut cursor = node.walk();
    for name in node.children_by_field_name("name", &mut cursor) {
        let module = match name.kind() {
            "aliased_import" => name.child_by_field_name("name"),
            _ => Some(name),
        };
        if let Some(module) = module {
            python_push_import(
                dependencies,
                file_path,
                node_text(module, source).to_string(),
                node,
            );
        }
    }
}

/// `from M import …`: an edge to `M`, plus one per name when `M` is only a
/// relative prefix.
fn python_import_from_deps(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    let Some(module_node) = node.child_by_field_name("module_name") else {
        return;
    };
    let module = node_text(module_node, source).to_string();
    // `from . import helper` / `from .. import sib`: the module
    // name is only the RELATIVE PREFIX, and each imported name
    // may itself be a sibling SUBMODULE. Emitting just the
    // prefix loses the real target — the dependency pointed at
    // the package (`.`) and a later `helper.compute()` never
    // resolved. Emit `<prefix><name>` for each imported name so
    // the resolver can try the submodule file first; the bare
    // prefix is still emitted so a symbol re-exported by the
    // package initializer remains reachable.
    let is_relative_only = !module.is_empty() && module.chars().all(|c| c == '.');
    if is_relative_only {
        for name in import_from_names(node, source) {
            python_push_import(dependencies, file_path, format!("{module}{name}"), node);
        }
    }
    python_push_import(dependencies, file_path, module, node);
}

/// Start lines (1-indexed) of every Python `def` / `class` whose body's FIRST
/// statement is a docstring.
///
/// Decided from the TREE — the body's first statement, and whether it is a
/// constant string expression — not by scanning source lines for a trailing
/// colon and quote prefixes. The line heuristic this replaces could not see a
/// one-line body (`def f(): "doc"`), an ordinary single-quoted docstring
/// (`"doc"` rather than `"""doc"""`), a parenthesized one, or a signature whose
/// colon is followed by a comment — all of which are valid and were scored as
/// UNDOCUMENTED, inflating the fragility score.
///
/// The key is the definition node's start row + 1, exactly how
/// `extract_entities` sets [`Entity::line_number`], so the analyzer can look the
/// fact up per entity.
pub(crate) fn collect_documented_definitions(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashSet<u32> {
    let mut out = std::collections::HashSet::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(node.kind(), "function_definition" | "class_definition") {
            return;
        }
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        // The FIRST statement of the body — whatever line it sits on.
        let Some(first) = body.named_child(0) else {
            return;
        };
        if first.kind() == "expression_statement"
            && first
                .named_child(0)
                .is_some_and(|expr| python_expr_is_constant_string(expr, source))
        {
            out.insert(node.start_position().row as u32 + 1);
        }
    });
    out
}

/// Is this expression a CONSTANT string — the thing Python assigns to `__doc__`?
/// Accepts a plain literal, implicit concatenation (`"a" "b"`), and a
/// parenthesized form. Rejects bytes and f-strings, which never become a
/// docstring.
fn python_expr_is_constant_string(expr: tree_sitter::Node, source: &str) -> bool {
    python_expr_is_constant_string_at(expr, source, 0)
}

/// The depth-tracked worker behind [`python_expr_is_constant_string`]. A
/// docstring wrapped in `((("x")))` past `MAX_NESTING_DEPTH` is treated as "not
/// a constant string": the worst outcome is that a pathologically nested
/// docstring is not counted as documentation, never a stack overflow.
fn python_expr_is_constant_string_at(expr: tree_sitter::Node, source: &str, depth: usize) -> bool {
    if depth >= super::MAX_NESTING_DEPTH {
        return false;
    }
    match expr.kind() {
        "string" => python_string_prefix_is_plain(expr, source),
        // Implicit concatenation (`"a" "b"`) is one constant string ONLY if
        // EVERY component is itself a plain constant string. Python happily
        // concatenates a plain literal with an f-string (`"a" f"{x}"`), and the
        // result is an f-string — NOT a docstring. Inspecting only the first
        // child accepted `"a" f"{x}"` and rejected nothing about `f"{x}" "a"`
        // beyond its first element, so mixed runs were misclassified either way.
        // An empty run cannot be a constant string.
        "concatenated_string" => {
            let mut cur = expr.walk();
            let mut any = false;
            for child in expr.named_children(&mut cur) {
                any = true;
                if !python_expr_is_constant_string_at(child, source, depth + 1) {
                    return false;
                }
            }
            any
        }
        // Parentheses do not change the constant — but everything inside must
        // still qualify, including a nested concatenation.
        "parenthesized_expression" => expr
            .named_child(0)
            .is_some_and(|inner| python_expr_is_constant_string_at(inner, source, depth + 1)),
        // Anything else (interpolation nodes, calls, names, binary ops, …) is
        // not a constant string.
        _ => false,
    }
}

/// A string literal is a docstring unless its prefix makes it BYTES (`b`) or an
/// F-STRING (`f`). `r`/`R` (raw) and `u`/`U` (unicode) are ordinary `str`
/// literals and DO produce a docstring; case is irrelevant, and combinations
/// (`rb`, `Rb`, `fr`) are rejected via the `b`/`f` test.
fn python_string_prefix_is_plain(node: tree_sitter::Node, source: &str) -> bool {
    let text = &source[node.byte_range()];
    let prefix = text
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_lowercase();
    !prefix.contains('b') && !prefix.contains('f')
}

/// Per-file symbol import bindings for call resolution: `local name → (exported
/// name, module target)`. Covers `from M import name [as alias]` — the form that
/// makes `name(...)` a bare call. Plain `import M` yields qualified `M.x()` calls
/// handled by the receiver path, so it is not recorded here.
pub(crate) fn collect_python_import_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> super::ImportBindings {
    let mut out = super::ImportBindings::default();
    walk_tree(tree.root_node(), &mut |node| {
        match node.kind() {
            // `from M import x [as y]` → CALLABLE symbol bindings.
            "import_from_statement" => python_bind_from_import(node, source, &mut out),
            // `import M [as N]` / `import a.b.c [as x]` → RECEIVER bindings
            // (`M.foo()` / `x.foo()` resolve `foo` in that module's file).
            "import_statement" => python_bind_plain_import(node, source, &mut out),
            _ => {}
        }
    });
    // `import email.utils` binds `email` only. The leaf `utils` is kept as a
    // receiver for `email.utils.f()`, but a name the file really binds with
    // `from marshmallow import utils` is that one.
    out.receivers.retain(|name, module| {
        !(out.symbols.contains_key(name)
            && !module.starts_with('.')
            && module.ends_with(&format!(".{name}")))
    });
    out.exported_as = python_module_aliases(tree, source);
    out
}

/// Every attribute a class fills in its methods from a constructor, a
/// method of an annotated parameter or an annotated parameter itself, as
/// [`a_field_a_constructor_fills`] reads one.
pub(crate) fn collect_constructed_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        found.extend(a_field_a_constructor_fills(node, source));
    });
    found
}

/// `self.symbols = Symbols(…)` in a method of `Frame`: `(Frame, symbols,
/// Symbols)`, where the class called is written as a name starting with a
/// capital — a class, by the convention every Python project keeps.
fn a_field_a_constructor_fills(
    node: tree_sitter::Node,
    source: &str,
) -> Option<(String, String, String)> {
    if node.kind() != "assignment" {
        return None;
    }
    let target = node
        .child_by_field_name("left")
        .filter(|l| l.kind() == "attribute")?;
    let on_self = target
        .child_by_field_name("object")
        .is_some_and(|o| node_text(o, source) == "self");
    let field = target.child_by_field_name("attribute")?;
    if !on_self {
        return None;
    }
    let right = node.child_by_field_name("right")?;
    // `self.environment = environment`, the parameter annotated `Environment`.
    if right.kind() == "identifier" {
        let class = the_class_around(node, source)?;
        let annotated = the_annotation_of_a_parameter(node, node_text(right, source), source)?;
        return Some((class, node_text(field, source).to_string(), annotated));
    }
    let called = right
        .child_by_field_name("function")
        .filter(|f| right.kind() == "call" && matches!(f.kind(), "identifier" | "attribute"))?;
    let class_called = node_text(called, source).rsplit('.').next()?;
    // `self.stream = environment._tokenize(…)` WITH `environment:
    // "Environment"` A PARAMETER: what that method returns, `=Environment._tokenize`.
    let held = if class_called.starts_with(|c: char| c.is_ascii_uppercase()) {
        class_called.to_string()
    } else {
        format!(
            "={}",
            a_method_of_an_annotated_parameter(node, called, source)?
        )
    };
    Some((
        the_class_around(node, source)?,
        node_text(field, source).to_string(),
        held,
    ))
}

/// The name of the class a node is written in.
fn the_class_around(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut up = node.up();
    loop {
        let at = up?;
        if at.kind() == "class_definition" {
            return Some(node_text(at.child_by_field_name("name")?, source).to_string());
        }
        up = at.up();
    }
}

/// The class a parameter of the function around `at` is annotated with.
fn the_annotation_of_a_parameter(
    at: tree_sitter::Node,
    name: &str,
    source: &str,
) -> Option<String> {
    let mut up = at.up();
    let function = loop {
        let node = up?;
        if node.kind() == "function_definition" {
            break node;
        }
        up = node.up();
    };
    let parameters = function.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let annotated = parameters
        .named_children(&mut cursor)
        .filter(|p| matches!(p.kind(), "typed_parameter" | "typed_default_parameter"))
        .find(|p| {
            crate::parser::first_of_kind(*p, &["identifier"])
                .is_some_and(|found| node_text(found, source) == name)
        })?;
    crate::parser::bare_type_name(annotated.child_by_field_name("type")?, source)
}

/// `Environment._tokenize` for `environment._tokenize`, where `environment`
/// is a parameter of the function around `at` annotated `Environment`.
fn a_method_of_an_annotated_parameter(
    at: tree_sitter::Node,
    called: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    let object = called
        .child_by_field_name("object")
        .filter(|o| called.kind() == "attribute" && o.kind() == "identifier")?;
    let method = node_text(called.child_by_field_name("attribute")?, source);
    let class = the_annotation_of_a_parameter(at, node_text(object, source), source)?;
    Some(format!("{class}.{method}"))
}

/// The `@overload`s of a function, each with the annotations of its first
/// two arguments and the class it returns: `def item(value: int, _parent:
/// Item | None = ...) -> Integer: ...` gives `(item, int;Item | None,
/// Integer)`. `self` and `cls` are not arguments.
pub(crate) fn collect_overload_returns(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "decorated_definition" {
            return;
        }
        let overload = node.named_children(&mut node.walk()).any(|d| {
            d.kind() == "decorator"
                && node_text(d, source)
                    .trim_start_matches('@')
                    .trim()
                    .rsplit('.')
                    .next()
                    == Some("overload")
        });
        let Some(def) = node
            .child_by_field_name("definition")
            .filter(|d| overload && d.kind() == "function_definition")
        else {
            return;
        };
        let (Some(name), Some(parameters), Some(returned)) = (
            def.child_by_field_name("name"),
            def.child_by_field_name("parameters"),
            def.child_by_field_name("return_type")
                .and_then(|t| crate::parser::bare_type_name(t, source)),
        ) else {
            return;
        };
        let mut taken = parameters
            .named_children(&mut parameters.walk())
            .filter(|p| !matches!(node_text(*p, source), "self" | "cls"))
            .map(|p| {
                p.child_by_field_name("type")
                    .map_or(String::new(), |t| node_text(t, source).to_string())
            })
            .collect::<Vec<_>>()
            .into_iter();
        // The second argument's annotation rides along, after a `;`: `dict`
        // twice is told apart by `_parent: Array` against `Item | None`.
        if let Some(first) = taken.next().filter(|f| !f.is_empty()) {
            let second = taken.next().unwrap_or_default();
            found.push((
                node_text(name, source).to_string(),
                format!("{first};{second}"),
                returned,
            ));
        }
    });
    found
}

/// The literal a call passes first, by its Python type: `item(34)` on line 9
/// gives `(9, item, int)`.
pub(crate) fn collect_first_literal_arguments(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "call" {
            return;
        }
        let (Some(function), Some(first)) = (
            node.child_by_field_name("function"),
            node.child_by_field_name("arguments")
                .and_then(|a| a.named_child(0)),
        ) else {
            return;
        };
        let Some(kind) = the_python_type_of_an_argument(first, source) else {
            return;
        };
        let leaf = node_text(function, source)
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_string();
        found.push((node.start_position().row as u32 + 1, leaf, kind.to_string()));
    });
    found
}

/// The Python type an argument is written as: `int` for `34`, `list[dict`
/// for a list of dicts, `datetime` for `datetime(2018, 7, 22)`.
fn the_python_type_of_an_argument<'s>(
    first: tree_sitter::Node,
    source: &'s str,
) -> Option<&'s str> {
    const LITERALS: &[(&str, &str)] = &[
        ("integer", "int"),
        ("float", "float"),
        ("string", "str"),
        ("concatenated_string", "str"),
        ("true", "bool"),
        ("false", "bool"),
        ("list_comprehension", "list"),
        ("dictionary", "dict"),
        ("dictionary_comprehension", "dict"),
        ("tuple", "tuple"),
    ];
    match first.kind() {
        // A LIST OF DICTS is told apart: `item(value: list[dict[str, Any]])
        // -> AoT` beside `item(value: list) -> Array`. Every element a dict:
        // `[{"b": 2}, "s"]` is a plain list.
        "list"
            if first.named_child_count() > 0
                && first
                    .named_children(&mut first.walk())
                    .all(|e| e.kind() == "dictionary") =>
        {
            Some("list[dict")
        }
        "list" => Some("list"),
        // `item(datetime(2018, 7, 22))`: an instance of the class called.
        "call" => {
            let class = first
                .child_by_field_name("function")
                .filter(|f| matches!(f.kind(), "identifier" | "attribute"))?;
            node_text(class, source).rsplit('.').next()
        }
        kind => LITERALS
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, named)| *named),
    }
}

/// Whether a class of the file gives its instances attributes named at run
/// time: `setattr(self, key, value)` with a name that is not a literal, or
/// `self.__dict__.update(…)`. jinja's `Environment.extend` and its
/// `TemplateModule` do both.
pub(crate) fn writes_attributes_by_name(tree: &tree_sitter::Tree, source: &str) -> bool {
    let mut found = false;
    walk_tree(tree.root_node(), &mut |node| {
        if found || node.kind() != "call" {
            return;
        }
        let Some(called) = node.child_by_field_name("function") else {
            return;
        };
        let called = node_text(called, source);
        let first = node
            .child_by_field_name("arguments")
            .and_then(|a| a.named_child(0));
        let second = node
            .child_by_field_name("arguments")
            .and_then(|a| a.named_child(1));
        found = match called {
            "setattr" => {
                first.is_some_and(|f| node_text(f, source) == "self")
                    && second.is_some_and(|n| n.kind() != "string")
            }
            "self.__dict__.update" => true,
            _ => false,
        };
    });
    found
}

/// The functions that hand back a method of `self` found by name:
/// `return getattr(self, f"visit_{type(node).__name__}", None)` gives
/// `(get_visitor, visit_)` — the literal start every name it may find shares
/// — and the names filled that way, `f = getattr(self, f"parse_{…}")` on
/// line 172 giving `(@172, parse_)`.
pub(crate) fn collect_getattr_prefixes(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        // `f = getattr(self, f"parse_{…}")` FILLS A NAME the same way: the
        // row is keyed by the assignment's line, `@12`.
        if node.kind() == "assignment" {
            let prefix = node
                .child_by_field_name("right")
                .and_then(|value| a_getattr_on_self(value, source));
            if let Some(prefix) = prefix {
                found.push((format!("@{}", node.start_position().row + 1), prefix));
            }
            return;
        }
        if node.kind() != "function_definition" {
            return;
        }
        let (Some(name), Some(body)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let mut cursor = body.walk();
        for statement in body.named_children(&mut cursor) {
            let prefix = (statement.kind() == "return_statement")
                .then(|| statement.named_child(0))
                .flatten()
                .and_then(|value| a_getattr_on_self(value, source));
            if let Some(prefix) = prefix {
                found.push((node_text(name, source).to_string(), prefix));
            }
        }
    });
    found
}

/// The literal start of the name `getattr(self, f"visit_{…}")` looks up.
fn a_getattr_on_self(value: tree_sitter::Node, source: &str) -> Option<String> {
    if value.kind() != "call" {
        return None;
    }
    let called = value.child_by_field_name("function")?;
    let arguments = value.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let given: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let [object, looked_up, ..] = given.as_slice() else {
        return None;
    };
    if node_text(called, source) != "getattr" || node_text(*object, source) != "self" {
        return None;
    }
    if looked_up.kind() != "string" {
        return None;
    }
    let text = node_text(*looked_up, source);
    let inside = text
        .trim_start_matches(['f', 'F'])
        .trim_matches(['"', '\'']);
    let prefix: String = inside.chars().take_while(|c| *c != '{').collect();
    (prefix.len() >= 2 && prefix.len() < inside.len()).then_some(prefix)
}

/// The module-level names a module both defines and assigns: `def batched`
/// under `if sys.version_info >= (3, 13):` and `batched = _batched` under its
/// `else`. Which binding a call reaches is decided when the program runs.
pub(crate) fn collect_rebound_names(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut defined = std::collections::HashSet::new();
    let mut assigned = std::collections::HashSet::new();
    walk_tree(tree.root_node(), &mut |node| {
        let at_module_level = || {
            let mut up = node.up();
            while let Some(at) = up {
                if matches!(at.kind(), "function_definition" | "class_definition") {
                    return false;
                }
                up = at.up();
            }
            true
        };
        match node.kind() {
            "function_definition" | "class_definition" if at_module_level() => {
                if let Some(name) = node.child_by_field_name("name") {
                    defined.insert(node_text(name, source).to_string());
                }
            }
            "assignment" if at_module_level() => {
                if let Some(left) = node
                    .child_by_field_name("left")
                    .filter(|l| l.kind() == "identifier")
                {
                    assigned.insert(node_text(left, source).to_string());
                }
            }
            _ => {}
        }
    });
    let mut both: Vec<String> = defined.intersection(&assigned).cloned().collect();
    both.sort();
    both
}

/// `Str = String` at the top of a module: the module's `Str` is its own
/// `String`, so `fields.Str()` builds a `String`.
fn python_module_aliases(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashMap<String, String> {
    let mut aliases = std::collections::HashMap::new();
    let mut cursor = tree.root_node().walk();
    for statement in tree.root_node().named_children(&mut cursor) {
        let Some(assignment) = statement
            .named_child(0)
            .filter(|n| statement.kind() == "expression_statement" && n.kind() == "assignment")
        else {
            continue;
        };
        let (Some(left), Some(right)) = (
            assignment.child_by_field_name("left"),
            assignment.child_by_field_name("right"),
        ) else {
            continue;
        };
        if left.kind() == "identifier" && right.kind() == "identifier" {
            let (alias, name) = (node_text(left, source), node_text(right, source));
            if alias != name {
                aliases.insert(alias.to_string(), name.to_string());
            }
        }
    }
    aliases
}

/// A module's `__all__`, as [`super::PrematFacts::dunder_all`] describes it.
pub(crate) fn collect_dunder_all(tree: &tree_sitter::Tree, source: &str) -> Option<Vec<String>> {
    let mut found: Option<Vec<String>> = None;
    let mut cursor = tree.root_node().walk();
    for statement in tree.root_node().named_children(&mut cursor) {
        let Some(assignment) = statement
            .named_child(0)
            .filter(|n| statement.kind() == "expression_statement" && n.kind() == "assignment")
        else {
            continue;
        };
        let (Some(left), Some(right)) = (
            assignment.child_by_field_name("left"),
            assignment.child_by_field_name("right"),
        ) else {
            continue;
        };
        if node_text(left, source) != "__all__" {
            continue;
        }
        let literal = matches!(right.kind(), "list" | "tuple");
        let mut names = Vec::new();
        let mut items = right.walk();
        for item in right.named_children(&mut items) {
            match (literal, item.kind()) {
                (true, "string") => names.push(
                    node_text(item, source)
                        .trim_matches(|c| c == '"' || c == '\'')
                        .to_string(),
                ),
                _ => {
                    names.clear();
                    break;
                }
            }
        }
        found = Some(if literal { names } else { Vec::new() });
    }
    found
}

/// Bindings of `from M import x [as y]`: a symbol per name, and a receiver too
/// when `M` is only a relative prefix.
fn python_bind_from_import(node: tree_sitter::Node, source: &str, out: &mut super::ImportBindings) {
    let Some(module_node) = node.child_by_field_name("module_name") else {
        return;
    };
    let module = node_text(module_node, source).to_string();
    // `from . import helper` / `from .. import sib`: the "module"
    // is only the relative prefix and each imported name may be a
    // sibling SUBMODULE, not a symbol of the package initializer.
    // Such a name is a RECEIVER (`helper.compute()`), so bind it as
    // one against the combined path `<prefix><name>`; the resolver
    // tries that submodule file first and falls back to the package.
    let relative_only = !module.is_empty() && module.chars().all(|c| c == '.');
    // `from M import *`: the whole module, resolved when a bare name finds
    // nothing nearer (`star_imports`).
    let mut wildcard = node.walk();
    if node
        .named_children(&mut wildcard)
        .any(|c| c.kind() == "wildcard_import")
    {
        out.star_imports.push(module.clone());
    }
    let mut cursor = node.walk();
    for child in node.children_by_field_name("name", &mut cursor) {
        let Some((local, exported)) = python_from_import_name(child, source) else {
            continue;
        };
        if relative_only {
            out.receivers
                .insert(local.clone(), format!("{module}{exported}"));
        }
        out.symbols.insert(local, (exported, module.clone()));
    }
}

/// `(local name, exported name)` of one name in a `from … import` list: the
/// same name twice for `x`, the alias and the name for `x as y`.
fn python_from_import_name(child: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    match child.kind() {
        "dotted_name" => {
            let exported = node_text(child, source).to_string();
            Some((exported.clone(), exported))
        }
        "aliased_import" => {
            let name_node = child.child_by_field_name("name")?;
            let exported = node_text(name_node, source).to_string();
            let local = child
                .child_by_field_name("alias")
                .map(|a| node_text(a, source).to_string())
                .unwrap_or_else(|| exported.clone());
            Some((local, exported))
        }
        _ => None,
    }
}

/// Receiver bindings of `import M [as N]`.
fn python_bind_plain_import(
    node: tree_sitter::Node,
    source: &str,
    out: &mut super::ImportBindings,
) {
    let mut cursor = node.walk();
    for child in node.children_by_field_name("name", &mut cursor) {
        match child.kind() {
            "dotted_name" => {
                // `import M` → receiver M → module M. (For a dotted
                // `import a.b.c`, the last segment is the receiver seen
                // in `a.b.c.foo` via the scope hint.)
                let module = node_text(child, source).to_string();
                let recv = module.rsplit('.').next().unwrap_or(&module).to_string();
                // AND THE HEAD IS BOUND, which is what Python itself binds:
                // `import click.utils` makes `click` the package, so
                // `click.echo(…)` is the package's `echo`. click's tests
                // import that way and nothing placed those calls. Never over
                // a binding the file writes itself.
                if let Some((head, _)) = module.split_once('.') {
                    out.receivers
                        .entry(head.to_string())
                        .or_insert_with(|| head.to_string());
                }
                out.receivers.insert(recv, module);
            }
            "aliased_import" => {
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                let module = node_text(name_node, source).to_string();
                if let Some(alias) = child.child_by_field_name("alias") {
                    out.receivers
                        .insert(node_text(alias, source).to_string(), module);
                }
            }
            _ => {}
        }
    }
}

/// §M7 — Python: extract module-scope use-def chains.
///
/// Collects `X = …` and `X: T = …` at indent level 0 (direct children
/// of `module`), then walks the full tree to record every use of those
/// names. Uses inside nested functions / classes DO count — that's the
/// whole point: a module-level binding like `DB = request.args[...]`
/// defined at import time, and later consumed by a handler function,
/// is caught by this pass.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let module = tree.root_node();
    if module.kind() != "module" {
        return;
    }

    let (defs, def_sources) = python_module_defs(module, source);
    if defs.is_empty() {
        return;
    }
    let uses = python_module_uses(module, source, &defs);
    chains.extend(python_use_def_chains(defs, uses, def_sources));
}

/// First pass: module-scope defs only (direct children of `module`), with what
/// each was built from.
fn python_module_defs(module: tree_sitter::Node, source: &str) -> (PyDefs, PyDefSources) {
    let mut defs = std::collections::HashMap::new();
    // §M5 — what each definition was built FROM, keyed like `defs`.
    let mut def_sources = std::collections::HashMap::new();
    let mut cursor = module.walk();
    for child in module.children(&mut cursor) {
        match child.kind() {
            "expression_statement" => {
                // Walk one level into expression_statement for assignment.
                let mut inner = child.walk();
                for sub in child.children(&mut inner) {
                    if matches!(sub.kind(), "assignment" | "augmented_assignment") {
                        python_record_assignment_defs(sub, source, &mut defs, &mut def_sources);
                    }
                }
            }
            "assignment" | "augmented_assignment" => {
                python_record_assignment_defs(child, source, &mut defs, &mut def_sources);
            }
            _ => {}
        }
    }
    (defs, def_sources)
}

/// Second pass: every use of a defined name anywhere in the tree, except where a
/// function binds the same name for itself or the use sits on the def line.
fn python_module_uses(
    module: tree_sitter::Node,
    source: &str,
    defs: &PyDefs,
) -> std::collections::HashMap<String, Vec<u32>> {
    let mut uses: std::collections::HashMap<String, Vec<u32>> = std::collections::HashMap::new();
    walk_tree(module, &mut |n| {
        if n.kind() != "identifier" || python_module_identifier_is_not_a_read(n) {
            return;
        }
        let text = node_text(n, source).to_string();
        if !defs.contains_key(&text) || python_name_is_local_to_function(n, &text, source) {
            return;
        }
        let line = n.start_position().row as u32 + 1;
        // Exclude the def line itself from uses.
        if defs.get(&text) == Some(&line) {
            return;
        }
        uses.entry(text).or_default().push(line);
    });
    uses
}

/// True when a module-level identifier is not a read: an assignment target (def
/// site), the name a `def` / `class` declares, or an attribute tail.
fn python_module_identifier_is_not_a_read(n: tree_sitter::Node) -> bool {
    let Some(parent) = n.up() else {
        return false;
    };
    let pk = parent.kind();
    // Skip def sites.
    if (pk == "assignment" || pk == "augmented_assignment")
        && parent
            .child_by_field_name("left")
            .map(|l| l.id() == n.id())
            .unwrap_or(false)
    {
        return true;
    }
    // Skip declaration name positions.
    if matches!(pk, "function_definition" | "class_definition")
        && parent
            .child_by_field_name("name")
            .map(|name| name.id() == n.id())
            .unwrap_or(false)
    {
        return true;
    }
    // Skip attribute tails.
    pk == "attribute"
        && parent
            .child_by_field_name("attribute")
            .map(|a| a.id() == n.id())
            .unwrap_or(false)
}

/// A function that binds the same name — as a parameter or as its own
/// local — is talking about ITS variable, not the module's. Counting it
/// claims a read that never happens, and invents a coupling between two
/// parts of the file that never touch.
fn python_name_is_local_to_function(n: tree_sitter::Node, text: &str, source: &str) -> bool {
    super::name_is_shadowed_by_enclosing_fn(
        n,
        text,
        source,
        &["function_definition", "lambda"],
        &[
            "parameters",
            "lambda_parameters",
            "assignment",
            "augmented_assignment",
            "for_statement",
        ],
    )
}

/// Extract function/method call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut scopes = python_scope_tracker(source, file_path);
    walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        call_node(node, source, file_path, call_edges, scopes);
    });
}

/// Bind a `for` loop's target to what the iteration hands back.
fn bind_the_loop_variable(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<super::rust_lang::Binding>,
) {
    let Some(region) = crate::parser::enclosing_region(node, &["block", "module"]) else {
        return;
    };
    let Some(name) = node
        .child_by_field_name("left")
        .and_then(|t| plain_name(t, source))
    else {
        return;
    };
    found.push(super::rust_lang::Binding {
        from: region.0,
        to: region.1,
        name,
        line: node.start_position().row as u32 + 1,
        produced_by: "__next__".to_string(),
        from_a_call: true,
    });
}

/// A `def` its decorators wrap: `@a` then `@b` above `def f` binds `f` to
/// `a(b(f))`, so calling `f` calls what `a` hands back.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Decoration {
    /// The line of the `def`, as its entity records it.
    pub line: u32,
    /// The function's name.
    pub name: String,
    /// The decorators, top first: `(line, the name as written)`. Blank where
    /// the decorator is not a plain or dotted name — `@dec(x)` is the result
    /// of a call, which this does not follow.
    pub decorators: Vec<(u32, String)>,
    /// The top decorator, where it is a call of a plain or dotted name:
    /// `(line, the name called)` — `click.group` for `@click.group()`. What
    /// the name is bound to is what applying that call's result hands back.
    #[serde(default)]
    pub applied: Option<(u32, String)>,
}

impl Decoration {
    /// The argument rows the decorators' calls pass: `@dec` above `def f` is
    /// `dec(f)`. A decorator above another receives what the one below
    /// handed back, and its row names the function all the same: the
    /// resolver applies the decorators below it to what the row names.
    pub(crate) fn passes(&self) -> impl Iterator<Item = (u32, String, Vec<String>)> + '_ {
        self.decorators.iter().filter_map(|(line, written)| {
            let leaf = written.rsplit('.').next().filter(|leaf| !leaf.is_empty())?;
            Some((*line, leaf.to_string(), vec![self.name.clone()]))
        })
    }
}

/// Every decorated `def` in the file, with its decorators top first.
pub(crate) fn collect_decorations(tree: &tree_sitter::Tree, source: &str) -> Vec<Decoration> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "decorated_definition" {
            return;
        }
        let Some(def) = node
            .child_by_field_name("definition")
            .filter(|d| d.kind() == "function_definition")
        else {
            return;
        };
        let Some(name) = def.child_by_field_name("name") else {
            return;
        };
        let mut cursor = node.walk();
        let decorators = node
            .named_children(&mut cursor)
            .filter(|child| child.kind() == "decorator")
            .map(|decorator| {
                let written = decorator
                    .named_child(0)
                    .filter(|e| matches!(e.kind(), "identifier" | "attribute"))
                    .map_or(String::new(), |e| node_text(e, source).trim().to_string());
                (decorator.start_position().row as u32 + 1, written)
            })
            .collect();
        let applied = node
            .named_children(&mut node.walk())
            .find(|child| child.kind() == "decorator")
            .and_then(|top| {
                let called = top
                    .named_child(0)
                    .filter(|e| e.kind() == "call")?
                    .child_by_field_name("function")
                    .filter(|f| matches!(f.kind(), "identifier" | "attribute"))?;
                Some((
                    top.start_position().row as u32 + 1,
                    node_text(called, source).trim().to_string(),
                ))
            });
        found.push(Decoration {
            line: def.start_position().row as u32 + 1,
            name: node_text(name, source).to_string(),
            decorators,
            applied,
        });
    });
    found
}

/// The plain NAME each function hands back: `(line of the return, the
/// function's name, the name returned)`.
///
/// `def make(): return handler` is a factory, and Python declares no type to say
/// so. The line is the RETURN's, because the index that reads this matches a row
/// to the declaration whose span contains it.
///
/// A returned expression that is not a plain name says nothing: `return 1 + 1`
/// and `return make()` hand back a value, not a function this can name.
pub(crate) fn collect_returned_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "return_statement" {
            return;
        }
        let Some(returned) = node
            .named_child(0)
            .and_then(|v| a_name_handed_back(v, source))
            .and_then(|name| through_a_local_alias(node, name, source))
        else {
            return;
        };
        let Some(owner) = enclosing_function_name(node, source) else {
            return;
        };
        found.push((node.start_position().row as u32 + 1, owner, returned));
    });
    found
}

/// What each generator yields BY NAME: `(line, generator, name)` for every
/// `yield func2`, read as [`collect_returned_names`] reads a `return`.
pub(crate) fn collect_yielded_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "yield" {
            return;
        }
        let Some(yielded) = node
            .named_child(0)
            .filter(|v| v.kind() != "expression_list")
            .and_then(|v| a_name_handed_back(v, source))
            .and_then(|name| through_a_local_alias(node, name, source))
        else {
            return;
        };
        let Some(owner) = enclosing_function_name(node, source) else {
            return;
        };
        found.push((node.start_position().row as u32 + 1, owner, yielded));
    });
    found
}

/// The module's CONSTANTS: `KEY = "a"` at module level, the name assigned
/// nowhere else in the module's own scope and declared `global` nowhere.
/// `(name, the constant as a slot key)`.
pub(crate) fn collect_module_constants(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut written: std::collections::HashMap<String, Vec<Option<String>>> =
        std::collections::HashMap::new();
    walk_own_scope(tree.root_node(), &mut |n| {
        let target = match n.kind() {
            "assignment" | "augmented_assignment" | "for_statement" => {
                n.child_by_field_name("left")
            }
            "named_expression" => n.child_by_field_name("name"),
            "as_pattern" => n.child_by_field_name("alias"),
            "import_from_statement" | "import_statement" => Some(n),
            _ => None,
        };
        let Some(target) = target else {
            return;
        };
        let constant = (n.kind() == "assignment" && target.kind() == "identifier")
            .then(|| n.child_by_field_name("right"))
            .flatten()
            .filter(|_| n.child_by_field_name("type").is_none())
            .and_then(|right| slot_key(right, source));
        walk_tree(target, &mut |name| {
            if name.kind() == "identifier" {
                let name = node_text(name, source).to_string();
                written.entry(name).or_default().push(constant.clone());
            }
        });
    });
    let global = names_declared_global(tree.root_node(), source);
    written
        .into_iter()
        .filter(|(name, _)| !global.contains(name))
        .filter_map(|(name, writes)| match writes.as_slice() {
            [Some(constant)] => Some((name, constant.clone())),
            _ => None,
        })
        .collect()
}

/// Every name a `global` statement anywhere in the file declares.
fn names_declared_global(
    root: tree_sitter::Node,
    source: &str,
) -> std::collections::HashSet<String> {
    let mut found = std::collections::HashSet::new();
    walk_tree(root, &mut |n| {
        if n.kind() == "global_statement" {
            for name in named_children_of(n) {
                found.insert(node_text(name, source).to_string());
            }
        }
    });
    found
}

/// How a returned lambda is named among the names a function hands back:
/// this prefix, then the line the lambda is written on.
pub(crate) const LAMBDA_HANDED_BACK: &str = "<lambda>@";

/// The name a `return` hands back: a plain one, or a method of `self`.
///
/// `return self.func2` hands back a bound method, and that name is what the
/// caller ends up calling. Only `self`: any other object is a value this reader
/// does not follow, and the method is then looked for by name in the file that
/// declares the function — where two classes with a method of that name make it
/// ambiguous, and nothing is answered.
fn a_name_handed_back(value: tree_sitter::Node, source: &str) -> Option<String> {
    if let Some(name) = plain_name(value, source) {
        return Some(name);
    }
    // `return (lambda x: x + 1)` HANDS BACK THE LAMBDA, which has no name a
    // reader could look up: it is named by the line it is written on.
    let mut inner = value;
    while inner.kind() == "parenthesized_expression" {
        inner = inner.named_child(0)?;
    }
    if inner.kind() == "lambda" {
        return Some(format!(
            "{LAMBDA_HANDED_BACK}{}",
            inner.start_position().row + 1
        ));
    }
    if value.kind() != "attribute" {
        return None;
    }
    let object = value.child_by_field_name("object")?;
    if node_text(object, source).trim() != "self" {
        return None;
    }
    let member = value.child_by_field_name("attribute")?;
    let name = node_text(member, source).trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// `a = return_func` then `return a`: the function hands back
/// `return_func`. A name the function binds in any other way, or more than
/// once, hands back nothing a reader can name; one it does not bind — a
/// global, or a parameter — is kept as written.
fn through_a_local_alias(at: tree_sitter::Node, name: String, source: &str) -> Option<String> {
    if name.starts_with(LAMBDA_HANDED_BACK) {
        return Some(name);
    }
    let Some(function) =
        std::iter::successors(at.up(), |n| n.up()).find(|n| n.kind() == "function_definition")
    else {
        return Some(name);
    };
    let writes = what_binds_in_scope(function.child_by_field_name("body")?, &name, source);
    match writes.as_slice() {
        [] => Some(name),
        [one]
            if one.kind() == "assignment"
                && one
                    .child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier") =>
        {
            one.child_by_field_name("right")
                .and_then(|r| plain_name(r, source))
        }
        _ => None,
    }
}

/// Every node of a function's own scope that binds `name`: an assignment,
/// a loop, a walrus, an `as`.
fn what_binds_in_scope<'t>(
    body: tree_sitter::Node<'t>,
    name: &str,
    source: &str,
) -> Vec<tree_sitter::Node<'t>> {
    let mut writes = Vec::new();
    walk_own_scope(body, &mut |n| {
        let target = match n.kind() {
            "assignment" | "augmented_assignment" | "for_statement" => {
                n.child_by_field_name("left")
            }
            "named_expression" => n.child_by_field_name("name"),
            "as_pattern" => n.child_by_field_name("alias"),
            _ => None,
        };
        if target.is_some_and(|t| identifiers_named(t, name, source) > 0) {
            writes.push(n);
        }
    });
    writes
}

/// The name of the `def` a node sits inside, nearest first.
fn enclosing_function_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = node.up();
    while let Some(current) = at {
        if current.kind() == "function_definition" {
            let named = current.child_by_field_name("name")?;
            return Some(node_text(named, source).to_string());
        }
        at = current.up();
    }
    None
}

/// `raise A` and `raise pkg.A`: the class raised, written as a call. A
/// receiver of `self` or `cls` is an attribute holding an instance far more
/// often than a class, and is left alone.
fn the_construction_a_raise_makes(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    scopes: &ScopeTracker<'_>,
) {
    let Some(raised) = node
        .named_child(0)
        .filter(|r| matches!(r.kind(), "identifier" | "attribute"))
    else {
        return;
    };
    let written = node_text(raised, source).trim();
    let dotted = written
        .split('.')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_'));
    if !dotted || matches!(written.split('.').next(), Some("self" | "cls")) {
        return;
    }
    call_edges.push(CallEdge {
        caller: scopes
            .enclosing_function_qualified(node)
            .unwrap_or_else(|| format!("{file_path}::<module>")),
        callee: written.to_string(),
        file_path: file_path.to_string(),
        line_number: super::call_site_line(raised),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: Some(RAISED.to_string()),
        column: Some(super::call_site_column(raised)),
        declaration_line: None,
        open_reason: None,
    });
}

/// What [`CallEdge::wrote`] says for the construction a `raise` makes.
pub(crate) const RAISED: &str = "raise";

/// The two calls a `for` loop makes on the thing it iterates.
///
/// Written as `<the iterable>.__iter__` and `<the iterable>.__next__`, so every
/// rule that resolves a receiver already resolves these: a construction, a name
/// bound to one, a field whose type the source writes.
///
/// Only where the iterable is written on ONE line and holds no comma. A tuple of
/// iterables is not what the loop iterates, and a receiver spanning lines is a
/// text the resolver cannot read back.
fn the_iteration_protocol(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    scopes: &ScopeTracker<'_>,
) {
    let Some(iterable) = node.child_by_field_name("right") else {
        return;
    };
    let written = node_text(iterable, source).trim();
    if written.is_empty() || written.contains(['\n', ',']) {
        return;
    }
    let caller = scopes
        .enclosing_function_qualified(node)
        .unwrap_or_else(|| format!("{file_path}::<module>"));
    for member in ["__iter__", "__next__"] {
        call_edges.push(CallEdge {
            caller: caller.clone(),
            callee: format!("{written}.{member}"),
            file_path: file_path.to_string(),
            line_number: super::call_site_line(node),
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: Some(super::call_site_column(node)),
            declaration_line: None,
            open_reason: None,
        });
    }
}

/// Per-node visitor behind [`extract_calls`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    scopes: &ScopeTracker<'_>,
) {
    // A `for` LOOP IS TWO CALLS, and the source writes neither. `for i in c:`
    // runs `c.__iter__()` and then `c.__next__()` until it raises, both of which
    // a class may define — so a user's own `__iter__`, reached by a loop and
    // nothing else, looked dead to every reachability question.
    if node.kind() == "for_statement" {
        the_iteration_protocol(node, source, file_path, call_edges, scopes);
        return;
    }
    // `raise A` CONSTRUCTS `A` where `A` is a class: Python calls it with no
    // arguments. Written as a call marked `raise`, kept by the analysis only
    // where it reaches a class — `raise err` on an instance calls nothing.
    if node.kind() == "raise_statement" {
        the_construction_a_raise_makes(node, source, file_path, call_edges, scopes);
        return;
    }
    let called = match node.kind() {
        "call" => node.child_by_field_name("function"),
        // `@dec` IS A CALL, written in the source: applying a decorator
        // invokes it when the definition is evaluated. Measured against the
        // PyCG micro-benchmark, this was ten of the twenty-two places where
        // muundo saw no call at all — the only blind spot there that was not
        // a call the source declines to write.
        //
        // `@factory(1)` is already a `call` node, handled by the arm above —
        // and applying it is ANOTHER call: what `factory(1)` returned is
        // called with the function. Written as that call, `factory(1)`, so
        // the rule for calling a call's result reads it.
        "decorator" => node.named_child(0),
        _ => None,
    };
    if let Some(func_node) = called {
        let callee = super::called_expression_text(func_node, source);
        let applied = node.kind() == "decorator" && func_node.kind() == "call";
        let caller = scopes
            .enclosing_function_qualified(node)
            .unwrap_or_else(|| format!("{}::<module>", file_path));

        call_edges.push(CallEdge {
            caller: caller.clone(),
            callee: callee.clone(),
            file_path: file_path.to_string(),
            line_number: super::call_site_line(node),
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: applied.then(|| DECORATOR_APPLIED.to_string()),
            column: Some(super::call_site_column(node)),
            declaration_line: None,
            open_reason: None,
        });
        if let Some((passed, called)) = the_function_a_builtin_calls(node, &callee, source) {
            // A LAZY `map` CALLS NOTHING ON ITS LINE, and its function is a
            // reference: kept apart, for reachability alone.
            let marker = if called {
                CALLED_BY_A_BUILTIN
            } else {
                REFERENCED_BY_A_BUILTIN
            };
            call_edges.push(CallEdge {
                caller,
                callee: node_text(passed, source).to_string(),
                file_path: file_path.to_string(),
                line_number: super::call_site_line(passed),
                resolution: None,
                resolved_by: None,
                placed_by: None,
                wrote: Some(format!("{marker}{callee}")),
                column: Some(super::call_site_column(passed)),
                declaration_line: None,
                open_reason: None,
            });
        }
    }
}

/// What [`CallEdge::wrote`] says for `@factory(1)` applied to the function
/// below it: the call on what `factory(1)` returned.
pub(crate) const DECORATOR_APPLIED: &str = "decorator applied";

/// What [`CallEdge::wrote`] starts with for a function a built-in calls,
/// followed by the built-in's name.
pub(crate) const CALLED_BY_A_BUILTIN: &str = "called by ";

/// What [`CallEdge::wrote`] starts with for a function a LAZY built-in only
/// holds — `map(f, xs)` nothing iterates on its line — followed by the
/// built-in's name. Such an edge is no call: the analysis takes it out of the
/// report's calls and reachability alone follows it, since `f` runs wherever
/// the `map` is read.
pub(crate) const REFERENCED_BY_A_BUILTIN: &str = "referenced by ";

/// The function `map(f, xs)` or `filter(f, xs)` calls — its first argument —
/// or the `key=` that `sorted`, `min` and `max` call: a name, or a dotted one.
/// The analysis keeps the call only where the name of the built-in is not
/// bound in the file.
///
/// A `map` IS LAZY: `selected = chain(padding, map(predicate, i1), padding)`
/// calls nothing on its line, and `predicate` runs wherever `selected` is
/// read. `f` is called at the site only where the `map` is iterated there —
/// see [`iterated_where_it_is_built`]; elsewhere `f` is a reference, which
/// the second half of the answer says: `(node, called)`.
fn the_function_a_builtin_calls<'t>(
    node: tree_sitter::Node<'t>,
    callee: &str,
    source: &str,
) -> Option<(tree_sitter::Node<'t>, bool)> {
    let arguments = named_children_of(node.child_by_field_name("arguments")?);
    let mut called = true;
    let passed = match callee {
        "map" | "filter" => {
            called = iterated_where_it_is_built(node, source, 0);
            *arguments.first()?
        }
        "sorted" | "min" | "max" => arguments
            .into_iter()
            .filter(|a| a.kind() == "keyword_argument")
            .find(|a| {
                a.child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == "key")
            })?
            .child_by_field_name("value")?,
        _ => return None,
    };
    let written = node_text(passed, source);
    let dotted = written
        .split('.')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_'));
    (matches!(passed.kind(), "identifier" | "attribute") && dotted).then_some((passed, called))
}

/// What takes every item of an iterable on the spot, by the name it is
/// called by: `list(map(f, xs))`, `sum(map(len, xs))`. The built-ins only,
/// called bare; `", ".join(…)` on a string literal is read apart, and a
/// method named `update` or `extend` may be anybody's.
const ITERATES_ITS_ARGUMENT: &[&str] = &[
    "list",
    "tuple",
    "set",
    "frozenset",
    "dict",
    "sorted",
    "sum",
    "min",
    "max",
    "any",
    "all",
];

/// `", ".join` and `sep.join`: a `join` on a string literal.
fn a_string_join(function: tree_sitter::Node<'_>, source: &str) -> bool {
    function.kind() == "attribute"
        && function
            .child_by_field_name("object")
            .is_some_and(|o| matches!(o.kind(), "string" | "concatenated_string"))
        && function
            .child_by_field_name("attribute")
            .is_some_and(|a| node_text(a, source) == "join")
}

/// What hands its argument's items on as it is itself iterated.
const PASSES_ITS_ITEMS_ON: &[&str] = &["map", "filter", "zip", "enumerate"];

/// Whether the lazy call at `node` — a `map` or a `filter` — is iterated on
/// the line it is written on: passed to something that takes every item
/// there, or looped over by a `for` that starts on that line. A `map` passed
/// to another lazy one is iterated where that one is. Nothing else iterates
/// it there: `chain(padding, map(predicate, i1), padding)`, a `map` returned
/// or stored, or `join(` on the line above the one `map(` is written on,
/// which runs it from that other line.
fn iterated_where_it_is_built(node: tree_sitter::Node<'_>, source: &str, depth: u8) -> bool {
    let Some(parent) = node.parent().filter(|_| depth < 4) else {
        return false;
    };
    let row = node.start_position().row;
    match parent.kind() {
        // A GENERATOR EXPRESSION IS LAZY TOO: `(x for x in map(f, xs))`
        // iterates nothing where it is written.
        "for_in_clause"
            if parent
                .parent()
                .is_some_and(|g| g.kind() == "generator_expression") =>
        {
            false
        }
        "for_statement" | "for_in_clause" => {
            parent.child_by_field_name("right") == Some(node) && parent.start_position().row == row
        }
        "argument_list" => passed_to_what_iterates_it(parent, row, source, depth),
        _ => false,
    }
}

/// The argument half of [`iterated_where_it_is_built`]: the call the lazy
/// one is passed to, written on its row, takes every item there.
fn passed_to_what_iterates_it(
    arguments: tree_sitter::Node<'_>,
    row: usize,
    source: &str,
    depth: u8,
) -> bool {
    let Some(call) = arguments.parent().filter(|c| c.kind() == "call") else {
        return false;
    };
    let Some(function) = call.child_by_field_name("function") else {
        return false;
    };
    if call.start_position().row != row {
        return false;
    }
    let leaf = node_text(function, source);
    let bare = function.kind() == "identifier";
    (bare && ITERATES_ITS_ARGUMENT.contains(&leaf))
        || a_string_join(function, source)
        || (bare
            && PASSES_ITS_ITEMS_ON.contains(&leaf)
            && iterated_where_it_is_built(call, source, depth + 1))
}

/// Extract HTTP state-flow points (Inject / Extract / HeaderRead) from a
/// Python source tree.  Targets FastAPI / Starlette / Flask request
/// patterns:
///
/// - `request.state.X = ...` / `req.state.X = ...` → Inject
/// - `request.state.X` (read) / `req.state.X` (read) → Extract
/// - `request.headers["X-Foo"]` / `request.headers.get("X-Foo")` → HeaderRead
/// - FastAPI parameter `name: T = Header(..., alias="X-Foo")` → HeaderRead
///
/// The Inject/Extract pair lets a consumer (structural rules, or a
/// blast-radius context handed to a model) trace tenant/user/auth state
/// through a request's lifecycle the same way it already does for
/// Rust / Go / Java / TS / C#. Without this extractor, a Python web
/// service is invisible to that analysis.
pub fn extract_state_flow(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut seen: std::collections::HashSet<(u32, String, String)> =
        std::collections::HashSet::new();

    // Pass 1: per-function FastAPI Header(...) parameter scan.
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "function_definition" {
            python_handler_param_state_flow(node, source, file_path, state_flow_points);
        }
    });

    // Pass 2: assignment + attribute-read patterns. Uses walk_tree_with_parent
    // so the attribute handler reads the parent in O(1) — calling `node.up()`
    // per attribute node was O(depth), i.e. O(N²) on a deep member chain.
    let lambdas = LambdaNames::of(tree.root_node());
    crate::parser::walk_tree_with_parent(tree.root_node(), &mut |node, node_parent| {
        if let Some(hit) = python_state_flow_hit(node, node_parent, source) {
            python_record_state_flow_hit(
                node,
                hit,
                (source, file_path),
                &lambdas,
                &mut seen,
                state_flow_points,
            );
        }
    });

    // Suppress unused warning for the builtin attrs constant — it's
    // here as a documentation anchor and for future read-noise filtering.
    let _ = PYTHON_REQUEST_BUILTIN_ATTRS;
}

/// The FastAPI parameter points of one `def`, attributed to that handler.
fn python_handler_param_state_flow(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    // The parameters belong to THIS handler, so its qualified name is built
    // from its OWN name plus its enclosing SCOPE — exactly as the entity
    // extractor does (`find_enclosing_scope` + `qualified_name`). Asking for
    // the enclosing FUNCTION instead mis-attributes a NESTED route handler's
    // parameters to the outer function (and never matches the handler's own
    // entity qualified name for downstream call-graph joins).
    let own_name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_else(|| "<anon>".into());
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let enclosing = qualified_name(file_path, scope.as_deref(), &own_name);
    python_extract_fastapi_header_params(node, source, file_path, &enclosing, state_flow_points);
}

/// One request state-flow fact found at a node, before it is deduplicated.
struct PyStateFlowHit {
    /// Inject, Extract or HeaderRead.
    flow_type: StateFlowType,
    /// Which pattern found it; two patterns on one line never collapse together.
    dedup_tag: &'static str,
    /// The state key or header name.
    type_name: String,
}

/// The request state-flow fact a node carries, by node kind.
fn python_state_flow_hit(
    node: tree_sitter::Node,
    node_parent: Option<tree_sitter::Node>,
    source: &str,
) -> Option<PyStateFlowHit> {
    match node.kind() {
        "assignment" => python_state_inject_hit(node, source),
        "attribute" => python_state_extract_hit(node, node_parent, source),
        "subscript" => python_header_subscript_hit(node, source),
        "call" => python_header_get_hit(node, source),
        _ => None,
    }
}

/// Record a hit once per (line, pattern, key), attributed to the enclosing
/// function or to the module.
fn python_record_state_flow_hit(
    node: tree_sitter::Node,
    hit: PyStateFlowHit,
    (source, file_path): (&str, &str),
    lambdas: &LambdaNames<'_>,
    seen: &mut std::collections::HashSet<(u32, String, String)>,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let line = node.start_position().row as u32 + 1;
    let dkey = (line, hit.dedup_tag.to_string(), hit.type_name.clone());
    if seen.insert(dkey) {
        state_flow_points.push(StateFlowPoint {
            flow_type: hit.flow_type,
            type_name: hit.type_name,
            file_path: file_path.to_string(),
            line_number: line,
            // A read in `lambda: request.state.user` is the lambda's, as
            // the calls written there are.
            enclosing_function: python_enclosing_function(node, source, file_path, lambdas),
            signals: python_evidence_signals(true, true),
        });
    }
}

/// Inject: `request.state.X = ...` on a request parameter.
fn python_state_inject_hit(node: tree_sitter::Node, source: &str) -> Option<PyStateFlowHit> {
    let left = node.child_by_field_name("left")?;
    let leaf = python_request_state_leaf(left, node, source)?;
    Some(PyStateFlowHit {
        flow_type: StateFlowType::Inject,
        dedup_tag: "inject_state",
        type_name: leaf,
    })
}

/// Extract: a `request.state.X` read on a request parameter.
///
/// A bare `request.headers` read (rare, often followed by indexing) emits
/// nothing: the `[...]` / `.get()` forms handle the actual header name capture.
fn python_state_extract_hit(
    node: tree_sitter::Node,
    node_parent: Option<tree_sitter::Node>,
    source: &str,
) -> Option<PyStateFlowHit> {
    // Skip if this attribute is the LHS of an assignment — Inject path handled it.
    if let Some(parent) = node_parent {
        if parent.kind() == "assignment"
            && parent.child_by_field_name("left").map(|n| n.id()) == Some(node.id())
        {
            return None;
        }
    }
    let leaf = python_request_state_leaf(node, node, source)?;
    Some(PyStateFlowHit {
        flow_type: StateFlowType::Extract,
        dedup_tag: "extract_state",
        type_name: leaf,
    })
}

/// HeaderRead: `request.headers["X-Foo"]` on a request parameter.
fn python_header_subscript_hit(node: tree_sitter::Node, source: &str) -> Option<PyStateFlowHit> {
    // subscript = value [ subscript ]
    let value = node.child_by_field_name("value")?;
    // Need value to be `<root>.headers`
    if !python_is_request_headers(value, node, source) {
        return None;
    }
    // Extract the subscript key (string literal expected).
    let key = node.child_by_field_name("subscript")?;
    Some(PyStateFlowHit {
        flow_type: StateFlowType::HeaderRead,
        dedup_tag: "header_read_subscript",
        type_name: python_unquoted_key(key, source)?,
    })
}

/// HeaderRead: `request.headers.get("X-Foo")` on a request parameter.
fn python_header_get_hit(node: tree_sitter::Node, source: &str) -> Option<PyStateFlowHit> {
    let callee = node.child_by_field_name("function")?;
    if callee.kind() != "attribute" {
        return None;
    }
    let attr = callee.child_by_field_name("attribute")?;
    if node_text(attr, source) != "get" {
        return None;
    }
    let inner_obj = callee.child_by_field_name("object")?;
    if !python_is_request_headers(inner_obj, node, source) {
        return None;
    }
    // First positional argument is the header name.
    let args = node.child_by_field_name("arguments")?;
    let mut w = args.walk();
    let first_arg = args.named_children(&mut w).next()?;
    Some(PyStateFlowHit {
        flow_type: StateFlowType::HeaderRead,
        dedup_tag: "header_read_get",
        type_name: python_unquoted_key(first_arg, source)?,
    })
}

/// A header key as written, trimmed and stripped of its quotes; `None` when
/// nothing is left.
fn python_unquoted_key(key: tree_sitter::Node, source: &str) -> Option<String> {
    let header_name = node_text(key, source)
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_string();
    if header_name.is_empty() {
        None
    } else {
        Some(header_name)
    }
}

/// Every `x = f()` and `x = g` — the name, and what filled it.
///
/// Python writes no types, so the value a name holds is the only evidence there
/// is for a call on that name. `a = MyClass()` then `a.func()` is the most
/// ordinary pair of lines in the language, and nothing recorded the link: the
/// Python parser filled no bindings at all, while Rust, TypeScript and Kotlin
/// all did.
///
/// Both forms, because they answer different questions. A CALL says what type
/// the name holds, so a method on it can be found. A plain NAME says the name IS
/// that function, so calling it calls that function — `handler = do_thing` then
/// `handler()`.
pub(crate) fn collect_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<super::rust_lang::Binding> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        // THE LOOP VARIABLE HOLDS WHAT `__next__` HANDED BACK. `for i in Cls():
        // i()` calls whatever that class's `__next__` returns, and the two calls
        // the loop makes are already written down beside it.
        if node.kind() == "for_statement" {
            bind_the_loop_variable(node, source, &mut found);
            return;
        }
        if node.kind() != "assignment" {
            return;
        }
        let Some(region) = crate::parser::enclosing_region(node, &["block", "module"]) else {
            return;
        };
        for (name, value) in bound_pairs(node, source) {
            let Some((produced, line, from_a_call)) = filled_by(value, source) else {
                continue;
            };
            found.push(super::rust_lang::Binding {
                from: region.0,
                to: region.1,
                name,
                line,
                produced_by: produced,
                from_a_call,
            });
        }
        found.extend(the_parts_a_call_fills(node, region, source));
    });
    found
}

/// `_, table = parser._parse_table()`: each name holds its part of what the
/// call returns, `_parse_table[1]` for `table`, read off the call's
/// `-> tuple[Key, Table | AoT]`.
fn the_parts_a_call_fills(
    node: tree_sitter::Node,
    region: (u32, u32),
    source: &str,
) -> Vec<super::rust_lang::Binding> {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left")
            .filter(|l| matches!(l.kind(), "pattern_list" | "tuple_pattern")),
        node.child_by_field_name("right")
            .filter(|r| r.kind() == "call"),
    ) else {
        return Vec::new();
    };
    let Some((called, line, true)) = filled_by(right, source) else {
        return Vec::new();
    };
    named_children_of(left)
        .into_iter()
        .enumerate()
        .filter(|(_, part)| part.kind() == "identifier" && node_text(*part, source) != "_")
        .map(|(at, part)| super::rust_lang::Binding {
            from: region.0,
            to: region.1,
            name: node_text(part, source).to_string(),
            line,
            produced_by: format!("{called}[{at}]"),
            from_a_call: true,
        })
        .collect()
}

/// What each part of a returned `tuple[…]` is: `(line, name, "Key,Table|AoT")`
/// for `def _parse_table(…) -> tuple[Key, Table | AoT]`. A part naming no
/// class is left empty; `None` in a union is no class.
pub(crate) fn collect_tuple_returns(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_definition" {
            return;
        }
        let (Some(name), Some(returned)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("return_type"),
        ) else {
            return;
        };
        let written = node_text(returned, source).replace(' ', "");
        let inner = ["tuple[", "Tuple[", "t.Tuple[", "typing.Tuple["]
            .iter()
            .find_map(|start| written.strip_prefix(start))
            .and_then(|rest| rest.strip_suffix(']'));
        let Some(inner) = inner else {
            return;
        };
        let parts: Vec<String> = top_level_parts(inner)
            .into_iter()
            .map(|part| {
                let members: Vec<&str> = part
                    .split('|')
                    .filter(|m| *m != "None")
                    .filter(|m| {
                        m.chars()
                            .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
                    })
                    .map(|m| m.rsplit('.').next().unwrap_or(m))
                    .collect();
                members.join("|")
            })
            .collect();
        found.push((
            node.start_position().row as u32 + 1,
            node_text(name, source).to_string(),
            parts.join(","),
        ));
    });
    found
}

/// The comma-separated parts of a type's arguments, at the outer level.
fn top_level_parts(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (at, ch) in inner.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&inner[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[start..]);
    parts
}

/// Every write to an attribute: `self.x = …` inside a method, and `obj.x = …`
/// anywhere.
///
/// Python declares no field. What an instance attribute holds is what the
/// class writes into it — `self.handler = self.on_click` in `__init__`, then
/// `self.handler()` in another method — and that is the only evidence there is
/// for a call on it. A write on anything but `self` is kept too, as a write the
/// resolver cannot place: the attribute of that name is then not provably the
/// class's own.
pub(crate) fn collect_attribute_writes(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<super::AttributeWrite> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let augmented = match node.kind() {
            "assignment" => false,
            "augmented_assignment" => true,
            _ => return,
        };
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        // A NAME A CLASS BODY ASSIGNS is an attribute of the class:
        // `OPTIONS_CLASS: type = SchemaOpts`, then `klass.OPTIONS_CLASS(meta)`.
        if !augmented && left.kind() == "identifier" && in_a_class_body(node) {
            // `name: str` alone declares and writes nothing.
            let Some(value) = node.child_by_field_name("right") else {
                return;
            };
            let held = what_a_write_holds(value, source);
            found.push(super::AttributeWrite {
                attribute: node_text(left, source).to_string(),
                line: crate::parser::call_site_line(node),
                written_in: None,
                held,
            });
            return;
        }
        // ONE TARGET, ONE VALUE. `self.a, self.b = f, g` is a write each, and
        // what fills them is not paired here: both are writes nothing can read.
        let value = (!augmented && left.kind() == "attribute")
            .then(|| node.child_by_field_name("right"))
            .flatten()
            .map(past_the_chain);
        let held = value.map_or(super::AttributeValue::Unknown, |v| {
            what_a_write_holds(v, source)
        });
        for target in attribute_targets(left) {
            let Some(attr) = target.child_by_field_name("attribute") else {
                continue;
            };
            let on_self = target
                .child_by_field_name("object")
                .is_some_and(|o| o.kind() == "identifier" && node_text(o, source) == "self");
            found.push(super::AttributeWrite {
                attribute: node_text(attr, source).to_string(),
                line: crate::parser::call_site_line(node),
                written_in: on_self.then(|| the_method_around(node, source)).flatten(),
                held: held.clone(),
            });
        }
    });
    found
}

/// Is this assignment a statement of a class body, outside any method?
fn in_a_class_body(assignment: tree_sitter::Node) -> bool {
    assignment
        .up()
        .filter(|statement| statement.kind() == "expression_statement")
        .and_then(|statement| statement.up())
        .filter(|block| block.kind() == "block")
        .and_then(|block| block.up())
        .is_some_and(|owner| owner.kind() == "class_definition")
}

/// Every attribute an assignment's target writes: the target itself, or
/// each attribute inside a pattern — `self.a, (self.b, c) = …` writes two.
///
/// Only a pattern is opened. `d[x.lower()] = v` writes a slot of `d`, and
/// `self.cache[k] = v` a slot of `self.cache`: neither writes an attribute.
fn attribute_targets(left: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut targets = Vec::new();
    let mut pending = vec![left];
    while let Some(inner) = pending.pop() {
        match inner.kind() {
            "attribute" => targets.push(inner),
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "parenthesized_expression"
            | "tuple"
            | "list" => pending.extend(named_children_of(inner)),
            _ => {}
        }
    }
    targets
}

/// What one assigned value puts in an attribute.
fn what_a_write_holds(value: tree_sitter::Node, source: &str) -> super::AttributeValue {
    // `None` OR A LITERAL: calling either raises, so a call that runs reached
    // what another write put there.
    if matches!(
        value.kind(),
        "none"
            | "true"
            | "false"
            | "integer"
            | "float"
            | "string"
            | "concatenated_string"
            | "list"
            | "tuple"
            | "dictionary"
            | "set"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression"
    ) || a_parameter_that_cannot_be_called(value, source)
    {
        return super::AttributeValue::Nothing;
    }
    match filled_by(value, source) {
        Some((produced_by, _, from_a_call)) => super::AttributeValue::Filled {
            produced_by,
            from_a_call,
        },
        None => super::AttributeValue::Unknown,
    }
}

/// Built-in types whose values cannot be called. A parameter annotated with
/// one of them holds no function.
const NOT_CALLABLE: &[&str] = &[
    "str",
    "int",
    "float",
    "bool",
    "bytes",
    "bytearray",
    "complex",
    "list",
    "dict",
    "set",
    "frozenset",
    "tuple",
    "List",
    "Dict",
    "Set",
    "FrozenSet",
    "Tuple",
    "BaseException",
    "Exception",
];

/// `self.error = error` where the method declares `error: Optional[str]`:
/// the parameter's annotation names a type whose values cannot be called.
fn a_parameter_that_cannot_be_called(value: tree_sitter::Node, source: &str) -> bool {
    if value.kind() != "identifier" {
        return false;
    }
    let name = node_text(value, source);
    let mut current = value.up();
    while let Some(node) = current {
        if node.kind() == "function_definition" {
            return node
                .child_by_field_name("parameters")
                .map(named_children_of)
                .unwrap_or_default()
                .into_iter()
                .find(|parameter| the_parameters_name(*parameter, source) == Some(name))
                .and_then(|parameter| parameter.child_by_field_name("type"))
                .and_then(|written| super::python_returned_type(node_text(written, source)))
                .is_some_and(|named| NOT_CALLABLE.contains(&named.as_str()));
        }
        current = node.up();
    }
    false
}

/// The name a typed parameter declares: `error` in `error: str` and in
/// `error: str = ""`. An untyped one has no annotation to read.
fn the_parameters_name<'s>(parameter: tree_sitter::Node, source: &'s str) -> Option<&'s str> {
    let name = match parameter.kind() {
        "typed_default_parameter" => parameter.child_by_field_name("name")?,
        "typed_parameter" => parameter.named_child(0)?,
        _ => return None,
    };
    (name.kind() == "identifier").then(|| node_text(name, source))
}

/// The class a `self.x = …` writes on, and the method it is written in:
/// `(Outer::Cls, method)`, the method being the one declared directly in the
/// class even where the write sits in a function nested inside it.
fn the_method_around(node: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    let mut method = None;
    let mut current = node.up();
    while let Some(parent) = current {
        match parent.kind() {
            "function_definition" => method = Some(parent),
            "class_definition" => {
                let method = method?;
                let name = node_text(method.child_by_field_name("name")?, source);
                let class = node_text(parent.child_by_field_name("name")?, source);
                let path = match find_enclosing_scope(parent, source, SCOPE_KINDS) {
                    Some(outer) => format!("{outer}::{class}"),
                    None => class.to_string(),
                };
                return Some((path, name.to_string()));
            }
            _ => {}
        }
        current = parent.up();
    }
    None
}

pub(crate) mod dispatch;
pub(crate) use dispatch::collect_subscript_reads;
use dispatch::{named_children_of, plain_name, slot_key};

/// Each name this assignment binds, with the expression that fills it.
///
/// Python unpacks a target pattern against a value pattern, and it nests:
/// `a, (b, (c, d)) = func1, (func2, (func3, func4))` binds four names, which is
/// one line of the PyCG corpus and five of its expected edges. So the pairing is
/// recursive, and the two things it has to get right are written on the two
/// helpers below: where an assignment CHAIN ends, and what a starred target
/// takes.
fn bound_pairs<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Vec<(String, tree_sitter::Node<'t>)> {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    pair_up(left, past_the_chain(right), source, &mut found);
    found
}

/// The value an assignment chain ends at.
///
/// `a = b = f()` and `f, b = c, e = g, h` both put an assignment on the right,
/// and what fills the outer targets is what fills the inner ones. The inner
/// targets are bound when the tree walk reaches that assignment itself.
fn past_the_chain(mut right: tree_sitter::Node) -> tree_sitter::Node {
    for _ in 0..8 {
        if right.kind() != "assignment" {
            break;
        }
        let Some(inner) = right.child_by_field_name("right") else {
            break;
        };
        right = inner;
    }
    right
}

/// Pair every name a target pattern binds with the expression that fills it.
fn pair_up<'t>(
    left: tree_sitter::Node<'t>,
    right: tree_sitter::Node<'t>,
    source: &str,
    out: &mut Vec<(String, tree_sitter::Node<'t>)>,
) {
    if left.kind() == "identifier" {
        out.push((node_text(left, source).to_string(), right));
        return;
    }
    if !matches!(
        left.kind(),
        "pattern_list" | "tuple_pattern" | "list_pattern"
    ) {
        return;
    }
    if !matches!(right.kind(), "expression_list" | "tuple" | "list") {
        return;
    }
    let names = named_children_of(left);
    let values = named_children_of(right);
    match names.iter().position(|n| n.kind() == "list_splat_pattern") {
        None => pair_by_position(&names, &values, source, out),
        Some(at) => pair_around_the_star(&names, &values, at, source, out),
    }
}

/// One name per value, and nothing at all when the two lists differ in length.
///
/// A mismatch is a program that raises at run time, or a pattern this reader
/// does not understand; either way a guess would be an edge nobody wrote.
fn pair_by_position<'t>(
    names: &[tree_sitter::Node<'t>],
    values: &[tree_sitter::Node<'t>],
    source: &str,
    out: &mut Vec<(String, tree_sitter::Node<'t>)>,
) {
    if names.len() != values.len() {
        return;
    }
    for (name, value) in names.iter().zip(values) {
        pair_up(*name, *value, source, out);
    }
}

/// `a, *b, c = f1, f2, f3, f4` — the names AFTER a starred target are counted
/// from the end.
///
/// `*b` takes as many values as are left over, so `c` is the last one and not
/// the second. The starred name itself holds a list, which is not a name and is
/// left to the table of container slots.
fn pair_around_the_star<'t>(
    names: &[tree_sitter::Node<'t>],
    values: &[tree_sitter::Node<'t>],
    at: usize,
    source: &str,
    out: &mut Vec<(String, tree_sitter::Node<'t>)>,
) {
    let after = names.len() - at - 1;
    if values.len() + 1 < names.len() {
        return; // fewer values than fixed targets: the program raises
    }
    for (name, value) in names[..at].iter().zip(values) {
        pair_up(*name, *value, source, out);
    }
    for (name, value) in names[at + 1..].iter().zip(&values[values.len() - after..]) {
        pair_up(*name, *value, source, out);
    }
}

/// What an assigned expression ends at: a call's own name, or a plain name.
///
/// `MyClass()` ends at the call `MyClass`; `obj.method()` at `method`, which is
/// the name the resolver placed on that line. A plain `func1` is not a call and
/// says the name IS that function.
fn filled_by(value: tree_sitter::Node, source: &str) -> Option<(String, u32, bool)> {
    if value.kind() == "call" {
        let called = value.child_by_field_name("function")?;
        let leaf = match called.kind() {
            "attribute" => called.child_by_field_name("attribute")?,
            _ => called,
        };
        let name = node_text(leaf, source).trim().to_string();
        return (!name.is_empty()).then(|| (name, crate::parser::call_site_line(value), true));
    }
    if value.kind() == "identifier" {
        let name = node_text(value, source).trim().to_string();
        return (!name.is_empty()).then(|| (name, crate::parser::call_site_line(value), false));
    }
    // A BOUND METHOD. `b = a.func` then `b()` is the call on `a.func`, and the
    // whole expression is kept so the receiver rules can read it. Only where the
    // object is a plain name: anything else is an expression this does not
    // follow, and half of it would be worse than none.
    if value.kind() == "attribute" {
        let object = value.child_by_field_name("object")?;
        if object.kind() != "identifier" {
            return None;
        }
        let written = node_text(value, source).trim();
        return (!written.is_empty()).then(|| {
            (
                written.to_string(),
                crate::parser::call_site_line(value),
                false,
            )
        });
    }
    None
}

/// Every name whose TYPE the source writes, with the region it holds in.
///
/// Python 3 annotates: `def write(self, ctx: Context)` says what `ctx` is as
/// plainly as Java does, and 278 of click's 591 definitions carry at least one
/// annotation. Without reading them, 2 025 of click's calls were a receiver
/// muundo knew nothing about — 89 % of everything it missed there.
///
/// `self.file: BinaryIO = f` is recorded under the CLASS, because that is the
/// region every method of it can see the attribute from.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    let mut injected = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        match node.kind() {
            "typed_parameter" | "typed_default_parameter" => {
                push_annotated(node, source, &["function_definition"], &mut found);
                push_splat(node, source, &mut found);
            }
            "list_splat_pattern" | "dictionary_splat_pattern"
                if node.up().is_some_and(|p| p.kind() == "parameters") =>
            {
                push_splat(node, source, &mut found);
            }
            "assignment" => {
                push_assignment(node, source, &mut found);
                push_what_a_factory_makes(node, source, &mut found);
                push_field_element(node, source, &mut found);
                push_field_from_parameter(node, source, &mut injected);
            }
            "for_statement" => {
                push_loop_element(node, source, &mut found);
                push_loop_parts_over_a_field(node, source, &mut found);
            }
            "if_statement" => {
                push_isinstance_narrowing(node, source, &mut found);
                push_narrowing_by_exit(node, source, &mut found);
            }
            "boolean_operator" | "assert_statement" => {
                push_narrowing_after_a_test(node, source, &mut found);
            }
            kind if COMPREHENSIONS.contains(&kind) => {
                push_comprehension_element(node, source, &mut found);
            }
            _ => {}
        };
    });
    found.extend(agreeing(injected));
    without_disagreeing_elements(found)
}

/// `isinstance(item, Table) and item.is_super_table()`: right of the `and`,
/// `item` is a `Table`. `assert isinstance(table, InlineTable)`: below the
/// assertion, to the end of its block, `table` is one.
fn push_narrowing_after_a_test(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (test, region) = match node.kind() {
        "boolean_operator" => {
            let and = node
                .child_by_field_name("operator")
                .is_some_and(|op| node_text(op, source) == "and");
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return;
            };
            if !and {
                return;
            }
            (
                left,
                (
                    right.start_position().row as u32 + 1,
                    crate::parser::node_end_line(right),
                ),
            )
        }
        _ => {
            let (Some(test), Some(block)) = (node.named_child(0), node.up()) else {
                return;
            };
            (
                test,
                (
                    node.end_position().row as u32 + 2,
                    crate::parser::node_end_line(block),
                ),
            )
        }
    };
    if let Some((name, class)) = an_isinstance_test(test, source) {
        found.push((region.0, region.1, name, class));
    }
}

/// `(x, C)` for `isinstance(x, C)` on a plain name and one class.
fn an_isinstance_test(test: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    let called = test
        .child_by_field_name("function")
        .filter(|f| test.kind() == "call" && node_text(*f, source) == "isinstance")?;
    let arguments = called.up()?.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let given: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let [value, written] = given.as_slice() else {
        return None;
    };
    if value.kind() != "identifier" || !matches!(written.kind(), "identifier" | "attribute") {
        return None;
    }
    let class = node_text(*written, source).rsplit('.').next()?;
    Some((node_text(*value, source).to_string(), class.to_string()))
}

/// `if isinstance(value, Mapping):` — inside that branch, `value` is a
/// `Mapping`, whatever it was annotated before. The region is the branch, so
/// the row is narrower than any other the name has. One name and one type:
/// a tuple of types, or a condition with more in it, names none.
fn push_isinstance_narrowing(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(condition), Some(branch)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
    ) else {
        return;
    };
    let called = condition
        .child_by_field_name("function")
        .filter(|f| condition.kind() == "call" && node_text(*f, source) == "isinstance");
    let Some(arguments) = called.and(condition.child_by_field_name("arguments")) else {
        return;
    };
    let mut cursor = arguments.walk();
    let given: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let [value, written] = given.as_slice() else {
        return;
    };
    if value.kind() != "identifier" || !matches!(written.kind(), "identifier" | "attribute") {
        return;
    }
    let named = node_text(*written, source)
        .rsplit('.')
        .next()
        .unwrap_or_default();
    found.push((
        branch.start_position().row as u32 + 1,
        crate::parser::node_end_line(branch),
        node_text(*value, source).to_string(),
        named.to_string(),
    ));
}

/// `@property def registry(self) -> ProductPlanRegistry` read as a field:
/// `(the class, the property, its return type)`. `self._registry.registry.get`
/// then walks the property as it walks a field. A return type that names no
/// one type records nothing.
pub(crate) fn collect_property_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "decorated_definition" {
            return;
        }
        let mut cursor = node.walk();
        let a_property = node.named_children(&mut cursor).any(|d| {
            d.kind() == "decorator"
                && matches!(
                    node_text(d, source).trim_start_matches('@').trim(),
                    "property" | "cached_property" | "functools.cached_property"
                )
        });
        let Some(function) = node
            .child_by_field_name("definition")
            .filter(|f| a_property && f.kind() == "function_definition")
        else {
            return;
        };
        let class = node
            .up()
            .filter(|b| b.kind() == "block")
            .and_then(|b| b.up())
            .filter(|c| c.kind() == "class_definition")
            .and_then(|c| c.child_by_field_name("name"));
        let (Some(class), Some(name), Some(named)) = (
            class,
            function.child_by_field_name("name"),
            function
                .child_by_field_name("return_type")
                .and_then(unwrap_type)
                .and_then(|t| a_named_type(t, source)),
        ) else {
            return;
        };
        found.push((
            node_text(class, source).to_string(),
            node_text(name, source).to_string(),
            named,
        ));
    });
    found
}

/// Wrappers whose one type argument is not what calling the value makes.
const NOT_A_FACTORY: &[&str] = &[
    "Optional",
    "Union",
    "Annotated",
    "Final",
    "ClassVar",
    "Awaitable",
    "Coroutine",
    "Generator",
    "AsyncGenerator",
    "Iterator",
    "Iterable",
    "AsyncIterator",
    "AsyncIterable",
    "list",
    "List",
    "dict",
    "Dict",
    "set",
    "Set",
    "frozenset",
    "FrozenSet",
    "tuple",
    "Tuple",
    "Sequence",
    "Mapping",
    "MutableMapping",
    "MutableSequence",
    "Collection",
    "deque",
];

/// `session = app_sessionmaker()()` where the module declares `def
/// app_sessionmaker() -> async_sessionmaker[AsyncSession]`: calling what the
/// function returns makes its one type argument, an `AsyncSession`, from the
/// assignment to the end of the block. A factory typed `type[T]` or `G[T]`
/// makes a `T`; a container or a union makes nothing this way. `Any` and
/// `object` name no type, and a block assigning the name again gets no row.
fn push_what_a_factory_makes(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    let Some(factory) = right
        .child_by_field_name("function")
        .filter(|f| right.kind() == "call" && f.kind() == "call")
        .and_then(|f| f.child_by_field_name("function"))
        .filter(|f| f.kind() == "identifier" && left.kind() == "identifier")
    else {
        return;
    };
    let Some(made) = the_type_a_factory_makes(node, node_text(factory, source), source) else {
        return;
    };
    let Some(statement) = node.up().filter(|p| p.kind() == "expression_statement") else {
        return;
    };
    let Some(block) = statement.up() else {
        return;
    };
    let name = node_text(left, source);
    if assigned_after(block, statement, name, source) {
        return;
    }
    found.push((
        node.start_position().row as u32 + 1,
        crate::parser::node_end_line(block),
        name.to_string(),
        made,
    ));
}

/// The one type argument of the return type `G[T]` the module's own function
/// `name` declares, where `G` is no wrapper of [`NOT_A_FACTORY`].
fn the_type_a_factory_makes(node: tree_sitter::Node, name: &str, source: &str) -> Option<String> {
    let module = std::iter::successors(Some(node), |n| n.up()).last()?;
    let mut cursor = module.walk();
    let declared: Vec<tree_sitter::Node> = module
        .named_children(&mut cursor)
        .filter(|d| d.kind() == "function_definition")
        .filter(|d| {
            d.child_by_field_name("name")
                .is_some_and(|n| node_text(n, source) == name)
        })
        .collect();
    let [function] = declared.as_slice() else {
        return None;
    };
    let written = function.child_by_field_name("return_type")?;
    let (base, arguments) = container_and_arguments(unwrap_type(written)?)?;
    let base_name = node_text(base, source).rsplit('.').next()?;
    let [one] = arguments.as_slice() else {
        return None;
    };
    let made = a_named_type(unwrap_type(*one)?, source)?;
    (!NOT_A_FACTORY.contains(&base_name) && made != "Any" && made != "object").then_some(made)
}

/// `*names` is a `tuple` and `**values` a `dict` in the function that takes
/// them, whatever is annotated beside them: the annotation types each element
/// (`**values: Any`), and Python builds the container.
fn push_splat(node: tree_sitter::Node, source: &str, found: &mut Vec<(u32, u32, String, String)>) {
    let splat = if node.kind() == "typed_parameter" {
        node.named_child(0)
    } else {
        Some(node)
    };
    let Some(splat) =
        splat.filter(|s| matches!(s.kind(), "list_splat_pattern" | "dictionary_splat_pattern"))
    else {
        return;
    };
    let Some(name) = crate::parser::first_of_kind(splat, &["identifier"]) else {
        return;
    };
    let Some(region) = crate::parser::enclosing_region(node, &["function_definition"]) else {
        return;
    };
    let container = if splat.kind() == "list_splat_pattern" {
        "tuple"
    } else {
        "dict"
    };
    found.push((
        region.0,
        region.1,
        node_text(name, source).to_string(),
        container.to_string(),
    ));
}

/// `if not isinstance(state, dict): return {}` — after the `if`, `state` is a
/// `dict` to the end of the block the `if` is written in. The branch must
/// leave (`return`, `raise`, `continue`, `break`) and the condition must be
/// `not isinstance(name, T)`, alone or as one side of an `or`: whichever side
/// held, the branch left, so past it every side is false. A block that
/// assigns the name again after the `if` gets no row.
fn push_narrowing_by_exit(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(condition), Some(branch)) = (
        node.child_by_field_name("condition"),
        node.child_by_field_name("consequence"),
    ) else {
        return;
    };
    if node.child_by_field_name("alternative").is_some() || !the_block_leaves(branch) {
        return;
    }
    let Some(block) = node
        .up()
        .filter(|p| p.kind() == "block" || p.kind() == "module")
    else {
        return;
    };
    let after = node.end_position().row as u32 + 2;
    let end = crate::parser::node_end_line(block);
    let mut sides = Vec::new();
    the_sides_of_an_or(condition, &mut sides);
    for side in sides {
        let Some((value, named)) = a_negated_isinstance(side, source) else {
            continue;
        };
        if after > end || assigned_after(block, node, &value, source) {
            continue;
        }
        found.push((after, end, value, named));
    }
}

/// Whether the last statement of a block leaves it for good.
fn the_block_leaves(block: tree_sitter::Node) -> bool {
    let mut cursor = block.walk();
    let last = block.named_children(&mut cursor).last();
    last.is_some_and(|s| {
        matches!(
            s.kind(),
            "return_statement" | "raise_statement" | "continue_statement" | "break_statement"
        )
    })
}

/// The operands of `a or b or c`, parentheses looked through.
fn the_sides_of_an_or<'t>(node: tree_sitter::Node<'t>, out: &mut Vec<tree_sitter::Node<'t>>) {
    let node = if node.kind() == "parenthesized_expression" {
        node.named_child(0).unwrap_or(node)
    } else {
        node
    };
    let is_or = node.kind() == "boolean_operator"
        && node
            .child_by_field_name("operator")
            .is_some_and(|o| o.kind() == "or");
    match (
        is_or,
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) {
        (true, Some(left), Some(right)) => {
            the_sides_of_an_or(left, out);
            the_sides_of_an_or(right, out);
        }
        _ => out.push(node),
    }
}

/// `not isinstance(name, T)`: the name and the type's last segment.
fn a_negated_isinstance(node: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    if node.kind() != "not_operator" {
        return None;
    }
    let call = node
        .child_by_field_name("argument")
        .filter(|c| c.kind() == "call")?;
    call.child_by_field_name("function")
        .filter(|f| node_text(*f, source) == "isinstance")?;
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let given: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let [value, written] = given.as_slice() else {
        return None;
    };
    if value.kind() != "identifier" || !matches!(written.kind(), "identifier" | "attribute") {
        return None;
    }
    let named = node_text(*written, source).rsplit('.').next()?;
    Some((node_text(*value, source).to_string(), named.to_string()))
}

/// Whether a statement of `block` after `statement` binds `name` again.
fn assigned_after(
    block: tree_sitter::Node,
    statement: tree_sitter::Node,
    name: &str,
    source: &str,
) -> bool {
    let mut cursor = block.walk();
    let after: Vec<tree_sitter::Node> = block
        .named_children(&mut cursor)
        .filter(|s| s.start_byte() >= statement.end_byte())
        .collect();
    after
        .into_iter()
        .any(|s| assigns_in_scope(s, name, source) || bindings_of(s, name, source) > 0)
}

/// `self._stats = stats` in a method declaring `stats: StatisticsService`:
/// the field is a `StatisticsService` for the whole class.
///
/// A CONSTRUCTOR'S INJECTION IS WRITTEN DOWN. The parameter's annotation says
/// what the field receives, and every method then calls through the field —
/// `await self._stats.simple(…)` — on a receiver muundo knew nothing about.
/// A parameter assigned as it is, or with a default constructed beside it
/// (`stats or StatisticsService()`); see [`agreeing`] for a field assigned
/// twice.
fn push_field_from_parameter(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    if node.child_by_field_name("type").is_some() {
        return;
    }
    let Some((field, class)) = the_field_and_its_class(node, left, source) else {
        return;
    };
    let Some(method) =
        std::iter::successors(node.up(), |p| p.up()).find(|p| p.kind() == "function_definition")
    else {
        return;
    };
    let Some(parameters) = method.child_by_field_name("parameters") else {
        return;
    };
    let mut kinds = Vec::new();
    the_types_a_value_takes(right, parameters, source, &mut kinds);
    // A PARAMETER HAS TO BE ONE OF THE WAYS: `self.y = A()` alone is a write
    // the class makes, read by the rules that also see every other write.
    let injected = kinds.iter().any(|(_, from_a_parameter)| *from_a_parameter);
    let first = kinds.first().and_then(|(k, _)| k.clone());
    let written =
        first.filter(|f| injected && kinds.iter().all(|(k, _)| k.as_deref() == Some(f.as_str())));
    if let Some(named) = written {
        found.push((
            class.start_position().row as u32 + 1,
            crate::parser::node_end_line(class),
            field,
            named,
        ));
    }
}

/// The type each way a value can come out names: a parameter, by its
/// annotation; a construction, by the name called; `x or Make()` and `x if c
/// else Make()`, by both. `None` for a way that names none; `true` beside
/// the ways that are the method's parameter.
fn the_types_a_value_takes(
    value: tree_sitter::Node,
    parameters: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(Option<String>, bool)>,
) {
    match value.kind() {
        "identifier" => found.push((the_parameters_type(value, parameters, source), true)),
        "call" => found.push((
            Some(the_name_called(Some(value), source)).filter(|n| !n.is_empty()),
            false,
        )),
        "boolean_operator" | "conditional_expression" => {
            for part in the_ways_out(value) {
                match part {
                    Some(part) => the_types_a_value_takes(part, parameters, source, found),
                    None => found.push((None, false)),
                }
            }
        }
        _ => found.push((None, false)),
    }
}

/// The two values `x or y` and `x if c else y` can come out as.
fn the_ways_out(value: tree_sitter::Node) -> [Option<tree_sitter::Node>; 2] {
    if value.kind() == "boolean_operator" {
        return [
            value.child_by_field_name("left"),
            value.child_by_field_name("right"),
        ];
    }
    let mut cursor = value.walk();
    let parts: Vec<tree_sitter::Node> = value.named_children(&mut cursor).collect();
    match parts.as_slice() {
        [then, _condition, otherwise] => [Some(*then), Some(*otherwise)],
        _ => [None, None],
    }
}

/// The type a method's own parameter is annotated with, by its name.
fn the_parameters_type(
    name: tree_sitter::Node,
    parameters: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    let given = node_text(name, source);
    let mut cursor = parameters.walk();
    let found = parameters
        .named_children(&mut cursor)
        .filter(|p| matches!(p.kind(), "typed_parameter" | "typed_default_parameter"))
        .find(|p| {
            crate::parser::first_of_kind(*p, &["identifier"])
                .is_some_and(|n| node_text(n, source) == given)
        })
        .and_then(|p| p.child_by_field_name("type"))
        .and_then(|t| crate::parser::bare_type_name(t, source));
    found
}

/// The injected fields of [`push_field_from_parameter`], less any one a class
/// fills with two different types: then it holds neither for certain.
fn agreeing(injected: Vec<(u32, u32, String, String)>) -> Vec<(u32, u32, String, String)> {
    let mut kept: Vec<(u32, u32, String, String)> = Vec::new();
    let mut torn: Vec<(u32, String)> = Vec::new();
    for row in injected {
        match kept.iter().find(|k| k.0 == row.0 && k.2 == row.2) {
            Some(seen) if seen.3 != row.3 => torn.push((row.0, row.2.clone())),
            Some(_) => {}
            None => kept.push(row),
        }
    }
    kept.retain(|k| !torn.contains(&(k.0, k.2.clone())));
    kept
}

/// `self.items: list[Item]` in a method, or `items: list[Item]` in the class
/// body: what iterating the field yields, recorded for the whole class under
/// `items[]` — the spelling every rule here gives an element.
fn push_field_element(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(left), Some(written)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("type"),
    ) else {
        return;
    };
    let Some((field, class)) = the_field_and_its_class(node, left, source) else {
        return;
    };
    let Some(element) = element_of(written, source) else {
        return;
    };
    found.push((
        class.start_position().row as u32 + 1,
        crate::parser::node_end_line(class),
        format!("{field}[]"),
        element,
    ));
}

/// The field an annotated assignment declares, and the class it belongs to:
/// `self.items` in a method declared directly in the class, or a bare name in
/// the class body itself.
fn the_field_and_its_class<'t>(
    node: tree_sitter::Node<'t>,
    left: tree_sitter::Node,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let scope = |n: tree_sitter::Node<'t>| {
        std::iter::successors(n.up(), |p| p.up())
            .find(|p| matches!(p.kind(), "function_definition" | "class_definition"))
    };
    let around = scope(node)?;
    let (field, class) = match left.kind() {
        "identifier" if around.kind() == "class_definition" => {
            (node_text(left, source).to_string(), around)
        }
        "attribute" if around.kind() == "function_definition" => {
            let field = node_text(left, source).strip_prefix("self.")?;
            (field.to_string(), scope(around)?)
        }
        _ => return None,
    };
    let plain = !field.is_empty() && field.chars().all(|c| c.is_alphanumeric() || c == '_');
    (plain && class.kind() == "class_definition").then_some((field, class))
}

/// Two annotations of one field that name different elements name none.
fn without_disagreeing_elements(
    mut found: Vec<(u32, u32, String, String)>,
) -> Vec<(u32, u32, String, String)> {
    let disagreeing: Vec<(u32, String)> = found
        .iter()
        .filter(|(_, _, name, _)| name.ends_with("[]"))
        .filter(|(start, _, name, named)| {
            found
                .iter()
                .any(|(s, _, n, other)| s == start && n == name && other != named)
        })
        .map(|(start, _, name, _)| (*start, name.clone()))
        .collect();
    found.retain(|(start, _, name, _)| !disagreeing.contains(&(*start, name.clone())));
    found
}

/// The containers whose one type argument is what iterating them yields.
const ITERATED_CONTAINERS: &[&str] = &[
    "list",
    "List",
    "Sequence",
    "MutableSequence",
    "Iterable",
    "Iterator",
    "Collection",
    "set",
    "Set",
    "frozenset",
    "FrozenSet",
    "AbstractSet",
    "MutableSet",
    "tuple",
    "Tuple",
    "deque",
    "Deque",
    "AsyncIterable",
    "AsyncIterator",
];

/// `for k, v in self._body:` where the class annotates `self._body:
/// list[tuple[Key | None, Item]]`: in the loop, `k` is a `Key` and `v` an
/// `Item`. `None` in a part is the absence of a value, not a second type.
fn push_loop_parts_over_a_field(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(targets), Some(iterated)) = (
        node.child_by_field_name("left")
            .filter(|t| matches!(t.kind(), "pattern_list" | "tuple_pattern")),
        node.child_by_field_name("right")
            .filter(|r| r.kind() == "attribute"),
    ) else {
        return;
    };
    let on_self = iterated
        .child_by_field_name("object")
        .is_some_and(|o| node_text(o, source) == "self");
    let (Some(field), true) = (iterated.child_by_field_name("attribute"), on_self) else {
        return;
    };
    let Some(class) =
        std::iter::successors(node.up(), |n| n.up()).find(|n| n.kind() == "class_definition")
    else {
        return;
    };
    let Some(annotation) = an_annotation_of_self(class, node_text(field, source), source) else {
        return;
    };
    let Some(parts) = the_parts_a_list_of_tuples_holds(&annotation) else {
        return;
    };
    let mut cursor = targets.walk();
    let names: Vec<tree_sitter::Node> = targets.named_children(&mut cursor).collect();
    if names.len() != parts.len() {
        return;
    }
    for (name, part) in names.iter().zip(parts) {
        if name.kind() == "identifier" && !part.is_empty() {
            found.push((
                node.start_position().row as u32 + 1,
                crate::parser::node_end_line(node),
                node_text(*name, source).to_string(),
                part,
            ));
        }
    }
}

/// The annotation a class writes for `self.<field>` anywhere in its body.
fn an_annotation_of_self(class: tree_sitter::Node, field: &str, source: &str) -> Option<String> {
    let mut written = None;
    walk_tree(class, &mut |node| {
        if written.is_some() || node.kind() != "assignment" {
            return;
        }
        let target = node.child_by_field_name("left").filter(|l| {
            l.kind() == "attribute"
                && l.child_by_field_name("object")
                    .is_some_and(|o| node_text(o, source) == "self")
                && l.child_by_field_name("attribute")
                    .is_some_and(|a| node_text(a, source) == field)
        });
        if target.is_some() {
            written = node
                .child_by_field_name("type")
                .map(|t| node_text(t, source).to_string());
        }
    });
    written
}

/// `[Key, Item]` for `list[tuple[Key | None, Item]]`: each part's one class,
/// empty where a part names none or two. `None` for any other annotation.
fn the_parts_a_list_of_tuples_holds(annotation: &str) -> Option<Vec<String>> {
    let compact = annotation.replace(' ', "");
    let inner = ["list[tuple[", "List[Tuple[", "t.List[t.Tuple["]
        .iter()
        .find_map(|start| compact.strip_prefix(start))?
        .strip_suffix("]]")?;
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (at, ch) in inner.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&inner[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[start..]);
    Some(
        parts
            .into_iter()
            .map(|part| {
                let members: Vec<&str> = part.split('|').filter(|m| *m != "None").collect();
                match members.as_slice() {
                    [one]
                        if one
                            .chars()
                            .all(|c| c.is_alphanumeric() || c == '_' || c == '.') =>
                    {
                        one.rsplit('.').next().unwrap_or(one).to_string()
                    }
                    _ => String::new(),
                }
            })
            .collect(),
    )
}

/// `for x in items:` where the function writes `items: list[Item]`: inside the
/// loop, `x` is an `Item`.
///
/// Only a plain name iterated, annotated in the function that holds the loop
/// and nowhere annotated otherwise, and a loop variable the body does not
/// assign again. The region is the loop, so the row is narrower than any
/// other the name has.
fn push_loop_element(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(target), Some(iterated)) = (
        node.child_by_field_name("left")
            .and_then(|t| plain_name(t, source)),
        node.child_by_field_name("right")
            .and_then(|r| plain_name(r, source)),
    ) else {
        return;
    };
    let Some(scope) =
        std::iter::successors(node.up(), |n| n.up()).find(|n| n.kind() == "function_definition")
    else {
        return;
    };
    let Some(element) = the_element_annotated(scope, &iterated, source)
        .or_else(|| the_module_element_annotated(scope, &iterated, source))
    else {
        return;
    };
    if node.child_by_field_name("body").is_some_and(|body| {
        assigns_in_scope(body, &target, source) || bindings_of(body, &target, source) > 0
    }) {
        return;
    }
    found.push((
        node.start_position().row as u32 + 1,
        crate::parser::node_end_line(node),
        target,
        element,
    ));
}

/// `[f.get("k") for f in items]` where the function writes `items:
/// list[Item]`: inside the comprehension, `f` is an `Item`.
///
/// Only the FIRST `for` of the comprehension: its iterable is the one Python
/// evaluates in the function, where the annotation is. The variable must be
/// bound once in the whole comprehension, nested lambdas and comprehensions
/// included, and the name must appear nowhere else on its lines: the row is a
/// span of lines, and an `f` beside the comprehension is another `f`.
fn push_comprehension_element(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let Some((target, iterable, scope)) = a_comprehension_variable(node, source) else {
        return;
    };
    let Some(iterated) = plain_name(iterable, source) else {
        return;
    };
    if bound_on_the_way(node, scope, &iterated, source) {
        return;
    }
    let Some(element) = the_element_annotated(scope, &iterated, source) else {
        return;
    };
    found.push((
        node.start_position().row as u32 + 1,
        crate::parser::node_end_line(node),
        target,
        element,
    ));
}

/// The variable of a comprehension's FIRST `for`, what that `for` iterates,
/// and the function around it — where the variable is bound once in the whole
/// comprehension and its name appears nowhere else on its lines.
fn a_comprehension_variable<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>, tree_sitter::Node<'t>)> {
    let mut cursor = node.walk();
    let clause = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "for_in_clause")?;
    let target = plain_name(clause.child_by_field_name("left")?, source)?;
    let iterable = clause.child_by_field_name("right")?;
    let scope =
        std::iter::successors(node.up(), |n| n.up()).find(|n| n.kind() == "function_definition")?;
    (bindings_of(node, &target, source) == 1 && !used_beside(scope, node, &target, source))
        .then_some((target, iterable, scope))
}

/// What a comprehension's variable iterates, where the analysis can type it
/// and the parser cannot: a call, whose declaration says what iterating its
/// result yields, or a field of `self`, whose class says it.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ComprehensionSource {
    /// The comprehension's first and last lines.
    pub start: u32,
    pub end: u32,
    pub variable: String,
    /// The called expression as written, or the field's name.
    pub iterated: String,
    /// The line the call is placed on; `None` for a field.
    pub called_on: Option<u32>,
}

/// `[s.run() for s in self.steps]` and `[f.get() for f in parse(text)]`.
///
/// The same conditions as [`push_comprehension_element`], and one more: the
/// function annotates no name like the variable, because a type written for it
/// would be read before this.
pub(crate) fn collect_comprehension_sources(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<ComprehensionSource> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if !COMPREHENSIONS.contains(&node.kind()) {
            return;
        }
        let Some((variable, iterable, scope)) = a_comprehension_variable(node, source) else {
            return;
        };
        if !annotations_of(scope, &variable, source).is_empty()
            || bound_on_the_way(node, scope, "self", source)
        {
            return;
        }
        let Some((iterated, called_on)) = what_is_iterated(iterable, source) else {
            return;
        };
        found.push(ComprehensionSource {
            start: node.start_position().row as u32 + 1,
            end: crate::parser::node_end_line(node),
            variable,
            iterated,
            called_on,
        });
    });
    found
}

/// The names a file binds where its symbol table does not look: the
/// variables of a comprehension, the captures of a `match` pattern, and the
/// names a `global` or `nonlocal` declares. Whatever identifier such a node
/// holds is counted, which may count a class a pattern names: too many
/// refuses an answer, too few would give a wrong one.
pub(crate) fn collect_names_bound_beside_the_table(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let holder = match node.kind() {
            "for_in_clause" => node.child_by_field_name("left"),
            "case_pattern" | "global_statement" | "nonlocal_statement" => Some(node),
            _ => None,
        };
        if let Some(holder) = holder {
            crate::parser::walk_tree(holder, &mut |n| {
                if n.kind() == "identifier" {
                    found.insert(node_text(n, source).to_string());
                }
            });
        }
    });
    found.into_iter().collect()
}

/// A call as written with the line it is placed on, or the field of `self.x`.
fn what_is_iterated(iterable: tree_sitter::Node, source: &str) -> Option<(String, Option<u32>)> {
    match iterable.kind() {
        "call" => {
            let called = node_text(iterable.child_by_field_name("function")?, source);
            Some((
                called.to_string(),
                Some(crate::parser::call_site_line(iterable)),
            ))
        }
        "attribute" => {
            let field = node_text(iterable, source).strip_prefix("self.")?;
            let plain = !field.is_empty() && field.chars().all(|c| c.is_alphanumeric() || c == '_');
            plain.then(|| (field.to_string(), None))
        }
        _ => None,
    }
}

/// Is `name` bound by a comprehension or a lambda between `node` and the
/// function around it? Then `node` reads that binding, not the function's.
fn bound_on_the_way(
    node: tree_sitter::Node,
    scope: tree_sitter::Node,
    name: &str,
    source: &str,
) -> bool {
    std::iter::successors(node.up(), |n| n.up())
        .take_while(|n| n.id() != scope.id())
        .any(|n| {
            let mut cursor = n.walk();
            let binders: Vec<_> = match n.kind() {
                "lambda" => n.child_by_field_name("parameters").into_iter().collect(),
                kind if COMPREHENSIONS.contains(&kind) => n
                    .named_children(&mut cursor)
                    .filter(|c| c.kind() == "for_in_clause")
                    .filter_map(|c| c.child_by_field_name("left"))
                    .collect(),
                _ => Vec::new(),
            };
            binders
                .into_iter()
                .any(|b| identifiers_named(b, name, source) > 0)
        })
}

/// The expressions that bind their own variables with a `for`.
const COMPREHENSIONS: &[&str] = &[
    "list_comprehension",
    "set_comprehension",
    "generator_expression",
    "dictionary_comprehension",
];

/// How many times this node binds `name`, nested scopes included: as a
/// comprehension variable, a lambda's or a nested function's parameter, or a
/// walrus target.
fn bindings_of(node: tree_sitter::Node, name: &str, source: &str) -> usize {
    let mut found = 0;
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        let binders = match current.kind() {
            "for_in_clause" => current.child_by_field_name("left"),
            "lambda" | "function_definition" => current.child_by_field_name("parameters"),
            "named_expression" => current.child_by_field_name("name"),
            _ => None,
        };
        found += binders.map_or(0, |b| identifiers_named(b, name, source));
        let mut cursor = current.walk();
        pending.extend(current.named_children(&mut cursor));
    }
    found
}

/// How many identifiers below `node`, itself included, are spelled `name`.
fn identifiers_named(node: tree_sitter::Node, name: &str, source: &str) -> usize {
    let mut found = 0;
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        found += usize::from(current.kind() == "identifier" && node_text(current, source) == name);
        let mut cursor = current.walk();
        pending.extend(current.named_children(&mut cursor));
    }
    found
}

/// Is `name` written in `scope` outside `region`, on one of `region`'s lines?
fn used_beside(
    scope: tree_sitter::Node,
    region: tree_sitter::Node,
    name: &str,
    source: &str,
) -> bool {
    let (first, last) = (region.start_position().row, region.end_position().row);
    let mut beside = false;
    let mut stack = vec![scope];
    while let Some(n) = stack.pop() {
        if n.id() == region.id() || n.end_position().row < first || n.start_position().row > last {
            continue;
        }
        beside |= n.kind() == "identifier" && node_text(n, source) == name;
        let mut cursor = n.walk();
        stack.extend(n.named_children(&mut cursor));
    }
    beside
}

/// The one element type a function's annotations give `name`: its parameter
/// and every annotated assignment to it in the function's own scope. Two
/// annotations that disagree, or one that is not a container of a named type,
/// give none.
fn the_element_annotated(scope: tree_sitter::Node, name: &str, source: &str) -> Option<String> {
    let mut elements = annotations_of(scope, name, source)
        .into_iter()
        .map(|written| element_of(written, source));
    let first = elements.next()??;
    elements
        .all(|other| other.as_ref() == Some(&first))
        .then_some(first)
}

/// `_TABLES: tuple[Table, ...] = (…)` at the top of the module, iterated by a
/// function that binds no `_TABLES` of its own: the module's annotation is
/// the one that holds. Every annotated assignment of the module must agree.
fn the_module_element_annotated(
    function: tree_sitter::Node,
    name: &str,
    source: &str,
) -> Option<String> {
    let bound_here = !annotations_of(function, name, source).is_empty()
        || the_parameters_bind(function, name, source)
        || function.child_by_field_name("body").is_some_and(|body| {
            assigns_in_scope(body, name, source) || bindings_of(body, name, source) > 0
        });
    if bound_here {
        return None;
    }
    let module = std::iter::successors(Some(function), |n| n.up()).last()?;
    let mut cursor = module.walk();
    let mut elements = module
        .named_children(&mut cursor)
        .filter(|statement| statement.kind() == "expression_statement")
        .filter_map(|statement| statement.named_child(0))
        .filter(|assignment| {
            assignment.kind() == "assignment"
                && assignment
                    .child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && node_text(l, source) == name)
        })
        .filter_map(|assignment| assignment.child_by_field_name("type"))
        .map(|written| element_of(written, source))
        .collect::<Vec<_>>()
        .into_iter();
    let first = elements.next()??;
    elements
        .all(|other| other.as_ref() == Some(&first))
        .then_some(first)
}

/// Whether a function's own parameter list binds `name`.
fn the_parameters_bind(function: tree_sitter::Node, name: &str, source: &str) -> bool {
    function
        .child_by_field_name("parameters")
        .is_some_and(|parameters| identifiers_named(parameters, name, source) > 0)
}

/// Every annotation a function writes for `name`: on its parameter, and on
/// each assignment to it in the function's own scope.
fn annotations_of<'t>(
    scope: tree_sitter::Node<'t>,
    name: &str,
    source: &str,
) -> Vec<tree_sitter::Node<'t>> {
    let mut found = Vec::new();
    if let Some(parameters) = scope.child_by_field_name("parameters") {
        let mut cursor = parameters.walk();
        found.extend(
            parameters
                .named_children(&mut cursor)
                .filter(|p| matches!(p.kind(), "typed_parameter" | "typed_default_parameter"))
                .filter(|p| {
                    crate::parser::first_of_kind(*p, &["identifier"])
                        .is_some_and(|n| node_text(n, source) == name)
                })
                .filter_map(|p| p.child_by_field_name("type")),
        );
    }
    if let Some(body) = scope.child_by_field_name("body") {
        walk_own_scope(body, &mut |n| {
            let named = n.kind() == "assignment"
                && n.child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && node_text(l, source) == name);
            found.extend(n.child_by_field_name("type").filter(|_| named));
        });
    }
    found
}

/// What iterating each function's result yields: `(def line, name, type)`
/// for `-> list[Item]`, `-> Iterator[Item]` or `-> Generator[Item, None,
/// None]`. A return type of any other shape records nothing.
pub(crate) fn collect_returned_elements(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_definition" {
            return;
        }
        let (Some(name), Some(written)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("return_type"),
        ) else {
            return;
        };
        if let Some(element) = element_of(written, source).or_else(|| yielded_by(written, source)) {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                element,
            ));
        }
    });
    found
}

/// What a function with no return annotation hands back, where every `return`
/// writes the same construction: `def make(): return CliRunner()` returns a
/// `CliRunner`. `(def line, name, the name called)`, read as a written return
/// type. A generator returns a generator, and records nothing here.
pub(crate) fn collect_constructed_returns(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_definition" || node.child_by_field_name("return_type").is_some()
        {
            return;
        }
        let (Some(name), Some(body)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let (returned, yielded) = what_one_body_hands_back(body, source);
        if yielded.is_empty() {
            if let Some(made) = one_construction(&returned) {
                found.push((
                    node.start_position().row as u32 + 1,
                    node_text(name, source).to_string(),
                    made,
                ));
            }
        }
    });
    found
}

/// Every pytest fixture, with what it provides: `(def line, name, the name
/// called)` for `@pytest.fixture def runner(): return CliRunner()`. A
/// fixture that yields provides what it yields.
pub(crate) fn collect_pytest_fixtures(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_definition" || !a_fixture(node, source) {
            return;
        }
        let (Some(name), Some(body)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let (returned, yielded) = what_one_body_hands_back(body, source);
        let provided = if yielded.is_empty() {
            returned
        } else {
            yielded
        };
        if let Some(made) = one_construction(&provided) {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                made,
            ));
        } else if let Some(nested) = a_function_the_fixture_returns(body, source) {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                format!("{FIXTURE_FUNCTION}{nested}"),
            ));
        }
    });
    found
}

/// What a fixture's `provided` starts with where it hands back a function it
/// declares itself: `def:_example`.
pub(crate) const FIXTURE_FUNCTION: &str = "def:";

/// `def _example(name): …` then `return _example` in a fixture's body: the
/// test calling the fixture's name calls `_example`.
fn a_function_the_fixture_returns(body: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = body.walk();
    let statements: Vec<tree_sitter::Node> = body.named_children(&mut cursor).collect();
    let returned = statements
        .iter()
        .rev()
        .find(|s| s.kind() == "return_statement")?
        .named_child(0)
        .filter(|v| v.kind() == "identifier")?;
    let name = node_text(returned, source);
    statements
        .iter()
        .any(|s| {
            s.kind() == "function_definition"
                && s.child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == name)
        })
        .then(|| name.to_string())
}

/// Whether a `def` is decorated `@pytest.fixture`, with or without arguments.
fn a_fixture(def: tree_sitter::Node, source: &str) -> bool {
    let Some(decorated) = def.up().filter(|p| p.kind() == "decorated_definition") else {
        return false;
    };
    let mut cursor = decorated.walk();
    let found = decorated.named_children(&mut cursor).any(|d| {
        let Some(mut written) = d.named_child(0).filter(|_| d.kind() == "decorator") else {
            return false;
        };
        if written.kind() == "call" {
            match written.child_by_field_name("function") {
                Some(called) => written = called,
                None => return false,
            }
        }
        matches!(
            node_text(written, source),
            "fixture" | "pytest.fixture" | "pytest_asyncio.fixture"
        )
    });
    found
}

/// The called names of a body's own `return` and `yield` values, not those
/// of a function, a class or a lambda written inside it. A value that is
/// not a call is recorded as an empty name.
fn what_one_body_hands_back(body: tree_sitter::Node, source: &str) -> (Vec<String>, Vec<String>) {
    let (mut returned, mut yielded) = (Vec::new(), Vec::new());
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "function_definition" | "class_definition" | "lambda" => continue,
            "return_statement" => {
                returned.push(what_a_value_was_built_by(body, node.named_child(0), source))
            }
            "yield" => yielded.push(what_a_value_was_built_by(body, node.named_child(0), source)),
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    (returned, yielded)
}

/// The class a returned value was built by: the call itself, or — for
/// `env = Environment(…)` then `return env` — the call the body assigned to
/// that name, where it assigned it exactly once.
fn what_a_value_was_built_by(
    body: tree_sitter::Node,
    value: Option<tree_sitter::Node>,
    source: &str,
) -> String {
    let Some(name) = value.filter(|v| v.kind() == "identifier") else {
        return the_name_called(value, source);
    };
    let name = node_text(name, source);
    let mut built = Vec::new();
    let mut cursor = body.walk();
    for statement in body.named_children(&mut cursor) {
        let Some(assignment) = statement
            .named_child(0)
            .filter(|n| statement.kind() == "expression_statement" && n.kind() == "assignment")
        else {
            continue;
        };
        let assigns_it = assignment
            .child_by_field_name("left")
            .is_some_and(|left| left.kind() == "identifier" && node_text(left, source) == name);
        if assigns_it {
            built.push(the_name_called(
                assignment.child_by_field_name("right"),
                source,
            ));
        }
    }
    match built.as_slice() {
        [one] => one.clone(),
        _ => String::new(),
    }
}

/// `CliRunner` for `CliRunner()` and `testing.CliRunner(x)`; empty for
/// anything that is not a call of a plain or dotted name.
fn the_name_called(value: Option<tree_sitter::Node>, source: &str) -> String {
    value
        .filter(|v| v.kind() == "call")
        .and_then(|call| call.child_by_field_name("function"))
        .filter(|f| matches!(f.kind(), "identifier" | "attribute"))
        .map(|f| {
            node_text(f, source)
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default()
}

/// The one name every value constructs, when there is one.
fn one_construction(made: &[String]) -> Option<String> {
    let first = made.first()?;
    (!first.is_empty() && made.iter().all(|m| m == first)).then(|| first.clone())
}

/// What calling a function's RESULT hands back, read off its return
/// annotation: `def group(…) -> Group | t.Callable[[F], Group | GrpType]`
/// hands back a function whose result is a `Group`, where `GrpType` is a
/// `TypeVar` the file bounds to `Group`. `(def line, name, the class)`, only
/// where every type the `Callable` returns comes to the one class. This is
/// what a decorator factory is: `@click.group()` above `def cli` makes `cli`
/// a `Group`.
pub(crate) fn collect_applied_returns(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let bounds = type_var_bounds(tree, source);
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_definition" {
            return;
        }
        let (Some(name), Some(written)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("return_type"),
        ) else {
            return;
        };
        let mut returned = Vec::new();
        what_a_callable_returns(written, source, &mut returned);
        let mut classes: Vec<String> = returned
            .into_iter()
            .map(|t| bounds.get(&t).cloned().unwrap_or(t))
            .collect();
        classes.sort();
        classes.dedup();
        if let [one] = classes.as_slice() {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                one.clone(),
            ));
        }
    });
    found
}

/// The classes every `Callable[[…], R]` inside an annotation returns: the
/// members of `R`, a union taken apart.
fn what_a_callable_returns(node: tree_sitter::Node, source: &str, out: &mut Vec<String>) {
    let node = unwrap_type(node).unwrap_or(node);
    if let Some((base, arguments)) = container_and_arguments(node) {
        let base_name = node_text(base, source).rsplit('.').next().unwrap_or("");
        if base_name == "Callable" {
            if let [_, returned] = arguments.as_slice() {
                members_of_a_union(*returned, source, out);
            }
            return;
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        what_a_callable_returns(child, source, out);
    }
}

/// The named types of `A | B`, `Union[A, B]` or `Optional[A]`; one name for a
/// plain type, and an empty name for anything else, so that a member nobody
/// can name keeps the whole from reading as one class.
fn members_of_a_union(node: tree_sitter::Node, source: &str, out: &mut Vec<String>) {
    let node = unwrap_type(node).unwrap_or(node);
    if matches!(node.kind(), "binary_operator" | "union_type") {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            members_of_a_union(child, source, out);
        }
        return;
    }
    if let Some((base, arguments)) = container_and_arguments(node) {
        if matches!(
            node_text(base, source).rsplit('.').next(),
            Some("Union" | "Optional")
        ) {
            for argument in arguments {
                members_of_a_union(argument, source, out);
            }
            return;
        }
    }
    if node.kind() == "none" {
        return;
    }
    out.push(a_named_type(node, source).unwrap_or_default());
}

/// The classes the file builds inside a `cast`: `t.cast(t.BinaryIO,
/// EchoingStdin(…))` hands an `EchoingStdin` to whatever expects a
/// `BinaryIO`, which no base of `EchoingStdin` says.
pub(crate) fn collect_cast_classes(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let a_cast = node.kind() == "call"
            && node
                .child_by_field_name("function")
                .is_some_and(|f| node_text(f, source).rsplit('.').next() == Some("cast"));
        if !a_cast {
            return;
        }
        let arguments = node
            .child_by_field_name("arguments")
            .map(named_children_of)
            .unwrap_or_default();
        let built = arguments
            .get(1)
            .filter(|value| value.kind() == "call")
            .and_then(|value| value.child_by_field_name("function"))
            .and_then(|called| a_named_type(called, source));
        found.extend(built);
    });
    found
}

/// The module's `TypeVar`s with a bound: `GrpType = t.TypeVar("GrpType",
/// bound=Group)` maps `GrpType` to `Group`.
pub(crate) fn type_var_bounds(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashMap<String, String> {
    let mut found = std::collections::HashMap::new();
    let mut cursor = tree.root_node().walk();
    for statement in tree.root_node().named_children(&mut cursor) {
        let Some(assignment) = statement
            .named_child(0)
            .filter(|a| statement.kind() == "expression_statement" && a.kind() == "assignment")
        else {
            continue;
        };
        let (Some(left), Some(right)) = (
            assignment.child_by_field_name("left"),
            assignment.child_by_field_name("right"),
        ) else {
            continue;
        };
        let called = right
            .child_by_field_name("function")
            .filter(|_| right.kind() == "call" && left.kind() == "identifier");
        if called.is_none_or(|f| node_text(f, source).rsplit('.').next() != Some("TypeVar")) {
            continue;
        }
        let bound = right
            .child_by_field_name("arguments")
            .map(named_children_of)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.kind() == "keyword_argument")
            .find(|a| {
                a.child_by_field_name("name")
                    .is_some_and(|n| node_text(n, source) == "bound")
            })
            .and_then(|a| a.child_by_field_name("value"))
            .and_then(|v| a_named_type(v, source));
        if let Some(bound) = bound {
            found.insert(node_text(left, source).to_string(), bound);
        }
    }
    found
}

/// The type a generator annotation yields: its FIRST argument.
fn yielded_by(written: tree_sitter::Node, source: &str) -> Option<String> {
    let (base, arguments) = container_and_arguments(unwrap_type(written)?)?;
    let base_name = node_text(base, source).rsplit('.').next()?;
    if !matches!(base_name, "Generator" | "AsyncGenerator") {
        return None;
    }
    a_named_type(unwrap_type(*arguments.first()?)?, source)
}

/// The element type a container annotation names: `list[Item]`,
/// `Sequence[pkg.Item]`, `tuple[Item, ...]`, `List["Item"]`. A nested
/// container and a union name none.
fn element_of(written: tree_sitter::Node, source: &str) -> Option<String> {
    let (base, arguments) = container_and_arguments(unwrap_type(written)?)?;
    let base_name = node_text(base, source).rsplit('.').next()?;
    if !ITERATED_CONTAINERS.contains(&base_name) {
        return None;
    }
    let element = match arguments.as_slice() {
        [one] => *one,
        [one, rest] if base_name.eq_ignore_ascii_case("tuple") && is_ellipsis(*rest) => *one,
        _ => return None,
    };
    a_named_type(unwrap_type(element)?, source)
}

/// Below Python's `type` wrapper: the expression an annotation is.
fn unwrap_type(written: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut node = written;
    while node.kind() == "type" {
        node = node.named_child(0)?;
    }
    Some(node)
}

/// `list[Item]` as the container and its type arguments, written either as a
/// generic type or as a subscript.
fn container_and_arguments<'t>(
    node: tree_sitter::Node<'t>,
) -> Option<(tree_sitter::Node<'t>, Vec<tree_sitter::Node<'t>>)> {
    match node.kind() {
        "generic_type" => {
            let base = node.named_child(0)?;
            let parameters = node
                .named_child(1)
                .filter(|p| p.kind() == "type_parameter")?;
            let mut cursor = parameters.walk();
            let arguments = parameters.named_children(&mut cursor).collect();
            Some((base, arguments))
        }
        "subscript" => {
            let base = node.child_by_field_name("value")?;
            let mut cursor = node.walk();
            let arguments = node
                .children_by_field_name("subscript", &mut cursor)
                .collect();
            Some((base, arguments))
        }
        _ => None,
    }
}

/// The class a type argument names: a plain or dotted name, or one written as
/// a forward reference, `"Item"`.
fn a_named_type(named: tree_sitter::Node, source: &str) -> Option<String> {
    let text = match named.kind() {
        "identifier" | "attribute" => node_text(named, source).trim(),
        "string" => node_text(named, source).trim().trim_matches(['"', '\'']),
        _ => return None,
    };
    let a_dotted_name = text.split('.').all(|part| {
        part.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && part.chars().all(|c| c.is_alphanumeric() || c == '_')
    });
    a_dotted_name
        .then(|| text.rsplit('.').next())
        .flatten()
        .map(str::to_string)
}

/// `...`, written as a type argument.
fn is_ellipsis(node: tree_sitter::Node) -> bool {
    let mut at = node;
    while at.kind() == "type" {
        match at.named_child(0) {
            Some(inner) => at = inner,
            None => return false,
        }
    }
    at.kind() == "ellipsis"
}

/// Does anything in this block, outside a nested scope, assign `name`?
fn assigns_in_scope(block: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut assigns = false;
    walk_own_scope(block, &mut |n| {
        let target = match n.kind() {
            "assignment" | "augmented_assignment" => n.child_by_field_name("left"),
            "for_statement" => n.child_by_field_name("left"),
            "named_expression" => n.child_by_field_name("name"),
            _ => None,
        };
        if target.is_some_and(|t| {
            node_text(t, source)
                .split([',', ' ', '(', ')'])
                .any(|p| p == name)
        }) {
            assigns = true;
        }
    });
    assigns
}

/// Visit a node and its descendants, without entering a nested `def`,
/// `class` or `lambda`.
///
/// ITERATIVE, in the same pre-order: one stack frame per level of the tree
/// overflowed the stack on `x = ((((…1…))))` twenty thousand deep, which is a
/// file anybody can hand the analysis.
fn walk_own_scope<'t>(node: tree_sitter::Node<'t>, visit: &mut dyn FnMut(tree_sitter::Node<'t>)) {
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        visit(current);
        let mut cursor = current.walk();
        let children: Vec<tree_sitter::Node<'t>> = current
            .named_children(&mut cursor)
            .filter(|c| {
                !matches!(
                    c.kind(),
                    "function_definition" | "class_definition" | "lambda"
                )
            })
            .collect();
        pending.extend(children.into_iter().rev());
    }
}

/// An annotated parameter: the name it binds and the type beside it.
fn push_annotated(
    node: tree_sitter::Node,
    source: &str,
    holders: &[&str],
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let Some(region) = crate::parser::enclosing_region(node, holders) else {
        return;
    };
    let (Some(name), Some(written)) = (
        crate::parser::first_of_kind(node, &["identifier"]),
        node.child_by_field_name("type"),
    ) else {
        return;
    };
    let Some(named) = crate::parser::bare_type_name(written, source) else {
        return;
    };
    found.push((
        region.0,
        region.1,
        node_text(name, source).to_string(),
        named,
    ));
}

/// `x: Foo = …` inside a function, and `self.x: Foo = …` under its class.
fn push_assignment(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let (Some(left), Some(written)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("type"),
    ) else {
        return;
    };
    let Some(named) = crate::parser::bare_type_name(written, source) else {
        return;
    };
    let on_self = left.kind() == "attribute" && node_text(left, source).starts_with("self.");
    let holders: &[&str] = if on_self {
        &["class_definition"]
    } else {
        &["function_definition", "module"]
    };
    let Some(region) = crate::parser::enclosing_region(node, holders) else {
        return;
    };
    let name = node_text(left, source)
        .rsplit('.')
        .next()
        .unwrap_or_default();
    if !name.is_empty() {
        found.push((region.0, region.1, name.to_string(), named));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_python(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        parser.parse(source.as_bytes(), None).unwrap()
    }

    /// Is the definition starting on `line` (1-indexed) classified documented?
    fn documented(source: &str, line: u32) -> bool {
        let tree = parse_python(source);
        collect_documented_definitions(&tree, source).contains(&line)
    }

    /// A docstring wrapped in `((("x")))` past `MAX_NESTING_DEPTH` used to
    /// recurse per paren in `python_expr_is_constant_string` and abort on a
    /// stack overflow. The guard stops the descent; reaching the assertion at
    /// all proves no overflow (an overflow aborts the binary).
    /// APPLYING A DECORATOR IS A CALL, and the caller is the scope the
    /// definition sits in — not the function being decorated.
    ///
    /// Found by the PyCG micro-benchmark: ten of its twenty-two "muundo saw
    /// no call here at all" cases were decorators, and they were the only
    /// blind spot that was not a call the source declines to write.
    #[test]
    fn a_decorator_application_is_a_call() {
        let src = concat!(
            "def dec(f):\n    return f\n\n\n",
            "def factory(n):\n    return dec\n\n\n",
            "@dec\ndef a():\n    pass\n\n\n",
            "@factory(1)\ndef b():\n    pass\n",
        );
        let tree = parse_python(src);
        let mut edges = Vec::new();
        extract_calls(&tree, src, "main.py", &mut edges);
        let seen: Vec<(&str, &str)> = edges
            .iter()
            .map(|e| (e.caller.as_str(), e.callee.as_str()))
            .collect();
        assert!(
            seen.contains(&("main.py::<module>", "dec")),
            "the bare decorator is a call from the module: {seen:?}",
        );
        assert!(
            seen.contains(&("main.py::<module>", "factory")),
            "and a decorator factory is the call it already was: {seen:?}",
        );
        let applied: Vec<&str> = edges
            .iter()
            .filter(|e| e.wrote.as_deref() == Some(DECORATOR_APPLIED))
            .map(|e| e.callee.as_str())
            .collect();
        assert_eq!(
            seen.len(),
            3,
            "`@factory(1)` is the factory call and the application of what it returns: {seen:?}",
        );
        assert_eq!(
            applied.len(),
            1,
            "one application, of `factory(1)`: {seen:?}"
        );
    }

    #[test]
    fn a_deeply_parenthesized_docstring_does_not_overflow_the_stack() {
        let n = super::super::MAX_NESTING_DEPTH * 40;
        let source = format!(
            "def f():\n    {}\"x\"{}\n    return 1\n",
            "(".repeat(n),
            ")".repeat(n)
        );
        let tree = parse_python(&source);
        // Runs to completion rather than aborting; whether it counts as a
        // docstring past the cap does not matter, a live process does.
        let _ = collect_documented_definitions(&tree, &source);
    }

    /// Body features of the named function in `source`.
    fn features_of(source: &str, name: &str) -> crate::models::BodyFeatures {
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "b.py", &mut entities);
        entities
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("no function {name}"))
            .body_features
            .clone()
            .unwrap_or_else(|| panic!("{name} has no body features"))
    }

    fn uses_of(bf: &crate::models::BodyFeatures, v: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == v)
            .map(|c| c.use_lines.clone())
    }

    #[test]
    fn a_python_body_records_what_is_written_what_is_read_and_where() {
        // Everything a reader follows back into the code, and every piece of
        // it free to be silently wrong: which line defines a variable, which
        // lines read it, whether a name being ASSIGNED counts as a read of
        // itself, whether a nested `def`'s own name does, and whether a
        // comparison against a number is one.
        let source = "\
def handle(n, users):
    local = n
    b = local
    b += 1
    if local > 3:
        sink(local)
    for u in users:
        pass
    def inner():
        pass
    return b
";
        let bf = features_of(source, "handle");

        assert_eq!(
            uses_of(&bf, "local"),
            Some(vec![3, 5, 6]),
            "written on 2, read three times: {:?}",
            bf.use_def_chains,
        );
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "local")
                .map(|c| c.def_line),
            Some(2),
            "the line that writes it, not the line above",
        );
        assert_eq!(
            uses_of(&bf, "b"),
            Some(vec![11]),
            "`b += 1` writes b; only the return reads it: {:?}",
            bf.use_def_chains,
        );

        // `local > 3` is a comparison against a number. `for u in users` is
        // not, and neither is a call.
        assert_eq!(
            bf.numeric_comparisons, 1,
            "one comparison against a literal"
        );
        assert_eq!(bf.loop_count, 1);
        assert!(!bf.recursive, "handle calls sink, not itself");

        // A nested `def`'s NAME is a declaration, not a use of anything.
        assert!(uses_of(&bf, "inner").is_none(), "{:?}", bf.use_def_chains);

        // The call carries the variable it was handed, on its own line.
        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("the sink call");
        assert_eq!(sink.line, 6);
        assert_eq!(sink.positional, vec![Some("local".to_string())]);
    }

    #[test]
    fn a_leading_underscore_is_private_and_a_dunder_is_not() {
        // Python has no keyword for it: the NAME is the convention. `_helper`
        // is internal, `__init__` and `__eq__` are the language's own hooks
        // and are part of every object's public surface. Read the rule the
        // wrong way round and an API report either hides every constructor or
        // publishes every internal.
        let source = "\
class Thing:
    def __init__(self, x):
        self.x = x
    def _internal(self):
        return self.x
    def public(self):
        return self.x
    def __eq__(self, other):
        return True
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "t.py", &mut entities);
        let vis = |n: &str| {
            entities
                .iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
                .visibility
                .clone()
        };
        assert_eq!(vis("public"), Visibility::Public);
        assert_eq!(
            vis("_internal"),
            Visibility::Private,
            "one underscore hides it"
        );
        assert_eq!(
            vis("__init__"),
            Visibility::Public,
            "a dunder is the language's hook"
        );
        assert_eq!(vis("__eq__"), Visibility::Public);
        assert_eq!(vis("Thing"), Visibility::Public);

        // And each entity carries the line it is declared on.
        let thing = entities.iter().find(|e| e.name == "Thing").unwrap();
        assert_eq!(thing.line_number, 1);
        assert_eq!(
            entities
                .iter()
                .find(|e| e.name == "public")
                .unwrap()
                .line_number,
            6
        );
    }

    #[test]
    fn a_class_declares_its_annotated_fields_and_inherits_from_real_bases() {
        // The annotated assignments in a class body ARE its fields — that is
        // how a dataclass, a pydantic model or a plain typed class says what
        // it holds. A plain assignment with no annotation is a class
        // attribute, not a declared field.
        let source = "\
class Config(Base, metaclass=Meta):
    name: str
    retries: int = 3
    shared = []
    def run(self):
        return self.name

class Plain(object):
    pass
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "c.py", &mut entities);
        let config = entities
            .iter()
            .find(|e| e.name == "Config")
            .expect("Config");
        let fields: Vec<&str> = config
            .metadata
            .get("fields")
            .and_then(|v| v.as_array())
            .expect("its fields")
            .iter()
            .filter_map(|f| f.as_str())
            .collect();
        assert_eq!(
            fields,
            vec!["name", "retries"],
            "annotated only — `shared = []` declares no type",
        );

        // Inheritance is an edge to a real base. `object` is every class's
        // base and says nothing, so an edge to it is noise in every graph.
        let mut deps = Vec::new();
        extract_inheritance(&tree, source, "c.py", &mut deps);
        let targets: Vec<&str> = deps.iter().map(|d| d.target.as_str()).collect();
        assert!(targets.contains(&"Base"), "the real base: {targets:?}");
        assert!(
            !targets.contains(&"object"),
            "`object` is not information: {targets:?}"
        );
    }

    #[test]
    fn a_renamed_import_is_recorded_under_the_name_it_really_pulls() {
        // `from . import client as c` depends on `.client`, not on `c`. Record
        // the local alias and the dependency points at a module that does not
        // exist, so the edge is lost and the file looks like it imports
        // nothing.
        let source = "\
from . import client as c
from . import helpers
from .deep import thing as t
";
        let tree = parse_python(source);
        let mut deps = Vec::new();
        extract_imports(&tree, source, "pkg/mod.py", &mut deps);
        let targets: Vec<&str> = deps.iter().map(|d| d.target.as_str()).collect();
        assert!(targets.contains(&".client"), "the real module: {targets:?}");
        assert!(targets.contains(&".helpers"), "{targets:?}");
        assert!(
            !targets.contains(&".c"),
            "the local alias is not a module: {targets:?}"
        );
    }

    #[test]
    fn an_except_that_does_nothing_is_a_swallow_and_one_that_acts_is_not() {
        // A swallowed exception is a handler that lets the failure disappear.
        // Counting a handler that logs, re-raises or repairs makes the number
        // meaningless; missing an empty one hides the very thing it measures.
        // A comment is not an action.
        let one = |handler: &str| {
            let source = format!(
                "def f(x):\n    try:\n        risky(x)\n    except Exception:\n{handler}\n    return x\n"
            );
            features_of(&source, "f").swallowed_exceptions
        };

        assert_eq!(one("        pass"), 1, "`pass` swallows");
        assert_eq!(one("        return"), 1, "a bare `return` swallows");
        assert_eq!(one("        return None"), 1, "and so does returning None");
        assert_eq!(
            one("        # nothing to do\n        pass"),
            1,
            "a comment is not an action"
        );
        assert_eq!(
            one("        log(x)"),
            0,
            "a handler that acts does not swallow"
        );
        assert_eq!(
            one("        raise"),
            0,
            "re-raising is the opposite of swallowing"
        );
        assert_eq!(
            one("        log(x)\n        pass"),
            0,
            "two statements, one of them real"
        );
    }

    #[test]
    fn a_name_is_a_name_only_if_python_would_accept_it() {
        // This gate decides what gets recorded as a variable at all. Open it
        // and punctuation, numbers and whole expressions become variables;
        // close it and real names stop being recorded.
        for good in ["x", "_private", "snake_case", "CamelCase", "a1", "_", "π"] {
            assert!(is_identifier_like(good), "{good} is a name Python accepts");
        }
        for bad in ["", "1x", "3", "a-b", "a.b", "a b", "*args", "obj[0]"] {
            assert!(!is_identifier_like(bad), "{bad} is not a name");
        }
    }

    #[test]
    fn a_decorated_function_keeps_its_own_line_and_its_decorators() {
        // A decorated definition is wrapped in an extra node. Read the wrapper
        // as the definition and the reported line is the DECORATOR's, sending
        // a reader one line up; ignore the wrapper and the decorators — which
        // is how a route, a task or an auth check announces itself — are lost.
        let source = "\
import functools

@app.route(\"/users\")
@functools.cache
def list_users(request):
    return request
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "d.py", &mut entities);
        let f = entities
            .iter()
            .find(|e| e.name == "list_users")
            .expect("the function");

        assert_eq!(f.line_number, 5, "the `def` line, not the decorator's");
        let decorators = f
            .metadata
            .get("decorators")
            .and_then(|v| v.as_array())
            .expect("its decorators");
        let names: Vec<&str> = decorators
            .iter()
            .filter_map(|d| d.get("name").and_then(|n| n.as_str()))
            .collect();
        assert_eq!(
            names,
            vec!["app.route", "functools.cache"],
            "both, in order"
        );
        // A decorator called with arguments keeps them: `@app.route("/users")`
        // is what says which path this function serves.
        let route = decorators
            .iter()
            .find(|d| d.get("name").and_then(|n| n.as_str()) == Some("app.route"))
            .expect("the route decorator");
        let args = route
            .get("args")
            .and_then(|a| a.as_array())
            .expect("its arguments");
        assert_eq!(args.len(), 1, "{args:?}");
        assert!(
            args[0].as_str().is_some_and(|a| a.contains("/users")),
            "the path it serves: {args:?}",
        );
    }

    #[test]
    fn a_complex_argument_reports_the_variables_it_touches_not_the_names_it_calls() {
        // When an argument is not a bare variable, what matters is which
        // variables it TOUCHES — that is the edge taint-following walks. Two
        // things in the expression are not data: the name of a function being
        // called, and the attribute at the end of a dotted path. Reporting
        // either invents a variable, and dropping the object loses the real
        // one.
        let source = "\
def caller(user, rows):
    sink(build(user.name, rows[0]))
    return user
";
        let bf = features_of(source, "caller");
        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("the sink call");

        assert_eq!(
            sink.positional,
            vec![None],
            "the argument is a call, not a variable"
        );
        let mut touched = sink.positional_contained[0].clone();
        touched.sort();
        assert_eq!(
            touched,
            vec!["rows".to_string(), "user".to_string()],
            "the objects, not `build` and not `name`: {:?}",
            sink.positional_contained,
        );
    }

    #[test]
    fn a_returned_parameter_is_named_by_its_position_whatever_its_shape() {
        // §M5 — "this function hands one of its arguments straight back". The
        // answer is an INDEX, and a consumer reads it against the published
        // signature, so the two lists must count the same way. Miss a
        // parameter shape here and every index after it points one argument
        // too far left: the summary then names the wrong variable.
        let source = "\
class Api:
    def first(self, a, b: int, c=1, *rest):
        return a
    def typed(self, a, b: int):
        return b
    def defaulted(self, a, c=1):
        return c
    def splatted(self, a, *rest):
        return rest
    def transformed(self, a):
        return a + 1
    def from_a_closure(self, a, b):
        def inner():
            return a
        helper = lambda: b
        return None
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "r.py", &mut entities);
        let ret = |n: &str| {
            entities
                .iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
                .returns_args
                .clone()
        };

        assert_eq!(
            ret("first"),
            vec![0],
            "the first argument, self not counted"
        );
        assert_eq!(
            ret("typed"),
            vec![1],
            "an annotation does not hide a parameter"
        );
        assert_eq!(ret("defaulted"), vec![1], "nor does a default");
        assert_eq!(ret("splatted"), vec![1], "nor does a splat");
        assert!(ret("transformed").is_empty(), "`a + 1` is not `a`");

        // A `return` inside a nested def or a lambda returns from THAT, not
        // from the enclosing function. Attributing it reports a pass-through
        // that does not exist.
        assert!(
            ret("from_a_closure").is_empty(),
            "the closure's return is the closure's",
        );
    }

    #[test]
    fn a_signature_reports_every_parameter_shape_python_allows() {
        // `metadata.parameters` IS the function's published signature: a
        // consumer reads it to know what a function takes, and a taint
        // summary indexes into it by POSITION. A shape that goes unrecorded
        // does not shrink the list politely — it shifts every parameter after
        // it, so the summary then talks about the wrong argument.
        //
        // `self` and `cls` are deliberately absent: they are the receiver, not
        // an argument a caller passes.
        let source = "\
class Handler:
    def run(self, plain, typed: int, defaulted=1, both: str = \"x\", *args, **kwargs):
        return plain
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "s.py", &mut entities);
        let run = entities
            .iter()
            .find(|e| e.name == "run")
            .expect("the method");
        let wire = run.metadata.value("parameters").expect("a signature");
        let params = wire.as_array().expect("a signature");

        let names: Vec<&str> = params
            .iter()
            .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
            .collect();
        assert_eq!(
            names,
            vec!["plain", "typed", "defaulted", "both", "*args", "**kwargs"],
            "every shape, in order, and no receiver: {params:?}",
        );

        let by_name = |n: &str| {
            params
                .iter()
                .find(|p| p.get("name").and_then(|x| x.as_str()) == Some(n))
                .unwrap_or_else(|| panic!("no parameter {n}"))
        };
        assert_eq!(
            by_name("typed").get("type").and_then(|t| t.as_str()),
            Some("int")
        );
        assert_eq!(
            by_name("defaulted").get("default").and_then(|d| d.as_str()),
            Some("1")
        );
        assert_eq!(
            by_name("both").get("type").and_then(|t| t.as_str()),
            Some("str")
        );
        assert_eq!(
            by_name("both").get("default").and_then(|d| d.as_str()),
            Some("\"x\"")
        );
        assert_eq!(
            by_name("*args").get("splat").and_then(|s| s.as_bool()),
            Some(true)
        );
        assert_eq!(
            by_name("**kwargs").get("splat").and_then(|s| s.as_bool()),
            Some(true)
        );
        // A plain parameter claims neither a type nor a default it does not have.
        assert!(by_name("plain").get("type").is_none());
        assert!(by_name("plain").get("default").is_none());

        // `cls` is dropped as well — a classmethod's receiver is not an
        // argument either.
        let cls_source = "\
class Factory:
    @classmethod
    def build(cls, spec):
        return spec
";
        let tree = parse_python(cls_source);
        let mut e2 = Vec::new();
        extract_entities(&tree, cls_source, "f.py", &mut e2);
        let build = e2
            .iter()
            .find(|e| e.name == "build")
            .expect("the classmethod");
        let wire = build.metadata.value("parameters").expect("a signature");
        let names: Vec<&str> = wire
            .as_array()
            .expect("a signature")
            .iter()
            .filter_map(|p| p.get("name").and_then(|n| n.as_str()))
            .collect();
        assert_eq!(names, vec!["spec"]);
    }

    #[test]
    fn a_call_reports_its_positional_keyword_and_splatted_arguments() {
        // §M3 — which variable was handed to which parameter. It is what
        // taint-following reads, so an argument shape that goes unrecorded is
        // a path that cannot be followed: the value simply vanishes at the
        // call.
        //
        // Three shapes, all ordinary Python: positional, `name=value`, and the
        // splats `*args` / `**kwargs`.
        let source = "\
def caller(user, extra, opts):
    sink(user, tenant=user, count=3)
    other(*extra, **opts)
    return user
";
        let bf = features_of(source, "caller");

        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("the sink call");
        assert_eq!(sink.positional, vec![Some("user".to_string())]);
        assert_eq!(
            sink.keyword.get("tenant").map(String::as_str),
            Some("user"),
            "`tenant=user` names the variable it was handed: {:?}",
            sink.keyword,
        );
        assert!(
            !sink.keyword.contains_key("count"),
            "`count=3` hands over a literal, not a variable: {:?}",
            sink.keyword,
        );

        // `*extra` and `**opts` pass a variable just as plainly as a bare
        // argument does, so they are recorded as positionals rather than
        // hidden one level down.
        let other = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "other")
            .expect("the other call");
        assert_eq!(
            other.positional,
            vec![Some("extra".to_string()), Some("opts".to_string())],
            "a splat still names its variable: {:?}",
            other.positional,
        );
    }

    #[test]
    fn a_comparison_counts_only_when_a_number_meets_a_name() {
        // The number this feeds is "how often does this body compare a value
        // against a LITERAL" — a magic-number signal. Two variables compared
        // with each other is ordinary logic, and counting it makes the number
        // say nothing.
        let source = "\
def sized(a, b, items):
    if a > 3:
        pass
    if a > b:
        pass
    if len(items) > b:
        pass
    return a
";
        let bf = features_of(source, "sized");
        assert_eq!(
            bf.numeric_comparisons, 1,
            "only `a > 3` compares a name against a number",
        );
    }

    #[test]
    fn a_nested_def_name_is_a_declaration_even_when_a_local_shares_it() {
        // `helper` is a local holding a value AND the name of a nested
        // function. The `def` line declares; it does not read. Counting it
        // puts the variable's chain on a line where nothing reads it.
        let source = "\
def outer(n):
    helper = n
    def helper():
        pass
    sink(helper)
    return n
";
        let bf = features_of(source, "outer");
        assert_eq!(
            uses_of(&bf, "helper"),
            Some(vec![5]),
            "line 3 declares a function of that name: {:?}",
            bf.use_def_chains,
        );
    }

    #[test]
    fn a_compiled_regex_is_captured_with_the_line_it_sits_on() {
        // The pattern feeds ReDoS analysis and the line is what sends a reader
        // to it. Off by one and it points at the line above; captured from the
        // wrong call and it describes a regex that is not there.
        let source = "\
import re

def scan(text):
    pattern = re.compile(\"a+b+\")
    other = str(\"not-a-regex\")
    return pattern.match(text)
";
        let bf = features_of(source, "scan");
        assert_eq!(bf.regex_literals.len(), 1, "{:?}", bf.regex_literals);
        assert_eq!(bf.regex_literals[0].pattern, "a+b+");
        assert_eq!(bf.regex_literals[0].line, 4);
    }

    #[test]
    fn a_python_attribute_write_is_kept_whole_and_a_recursive_call_is_seen() {
        // `self.cache = n` writes a FIELD; the chain is keyed on the whole
        // dotted path, because that is what a later read matches. Recording
        // `self` or `cache` alone invents a variable the code does not have.
        let source = "\
def walk(self, n):
    self.cache = n
    obj.attr = n
    sink(self.cache)
    return walk(n - 1)
";
        let bf = features_of(source, "walk");

        assert_eq!(
            uses_of(&bf, "self.cache"),
            Some(vec![4]),
            "written on 2, read on 4: {:?}",
            bf.use_def_chains,
        );
        assert!(
            uses_of(&bf, "cache").is_none(),
            "the field name alone is not a variable"
        );
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "obj.attr")
                .map(|c| c.def_line),
            Some(3),
        );

        // A function that calls itself is recursive; that is the whole point
        // of comparing the call's tail against the function's name.
        assert!(bf.recursive, "walk calls walk");
    }

    #[test]
    fn a_key_is_the_same_key_however_python_lets_you_quote_it() {
        // Python offers half a dozen spellings for one string, and a state-flow
        // key or a captured regex is read straight out of the source. Left
        // half-stripped, a double-quoted key and a triple-quoted one become two
        // different keys, so one flow is reported as two — and an identifier
        // that is not a string at all must come back untouched, or a variable
        // key turns into a fragment of its own name.
        for spelling in [
            "\"tenant\"",
            "'tenant'",
            "\"\"\"tenant\"\"\"",
            "'''tenant'''",
            "r\"tenant\"",
            "R'tenant'",
            "b\"tenant\"",
            "f\"tenant\"",
            "rb\"tenant\"",
        ] {
            assert_eq!(
                strip_python_string_quotes(spelling),
                "tenant",
                "{spelling} did not give up exactly its quotes",
            );
        }

        // Not a string literal: hands it back whole.
        assert_eq!(strip_python_string_quotes("key_var"), "key_var");
        assert_eq!(
            strip_python_string_quotes("a"),
            "a",
            "one character, no quotes"
        );
        assert_eq!(strip_python_string_quotes("x + y"), "x + y");

        // Degenerate literals: an empty string is empty, and a triple-quoted
        // empty string is too — the two lengths are what tell them apart.
        assert_eq!(strip_python_string_quotes("\"\""), "");
        assert_eq!(strip_python_string_quotes("''''''"), "");
    }

    #[test]
    fn docstring_ordinary_one_line_string_counts() {
        // A plain (non-triple) string IS the docstring — Python assigns any
        // constant-string first statement to __doc__. The old line scan required
        // triple quotes and missed this entirely.
        assert!(documented("def f(x):\n    \"doc\"\n    return x\n", 1));
        assert!(documented("def f(x):\n    'doc'\n    return x\n", 1));
    }

    #[test]
    fn docstring_on_the_same_line_as_the_signature_counts() {
        // `def f(): "doc"` — a one-line body. The line scan looked at the line
        // AFTER the signature and could never see it.
        assert!(documented("def f(): \"doc\"\n", 1));
        assert!(documented("class C: \"doc\"\n", 1));
    }

    #[test]
    fn docstring_triple_quoted_counts() {
        assert!(documented(
            "def f():\n    \"\"\"doc\"\"\"\n    return 1\n",
            1
        ));
        assert!(documented("def f():\n    '''doc'''\n    return 1\n", 1));
        // Multi-line triple-quoted body.
        assert!(documented(
            "def f():\n    \"\"\"line one\n    line two\n    \"\"\"\n    return 1\n",
            1
        ));
    }

    #[test]
    fn docstring_parenthesized_counts() {
        assert!(documented("def f():\n    (\"doc\")\n    return 1\n", 1));
        // Implicit concatenation across lines inside parentheses.
        assert!(documented(
            "def f():\n    (\"a\"\n     \"b\")\n    return 1\n",
            1
        ));
    }

    #[test]
    fn docstring_raw_and_unicode_prefixes_count_in_either_case() {
        for lit in [
            "r\"doc\"",
            "R\"doc\"",
            "u\"doc\"",
            "U\"doc\"",
            "r\"\"\"doc\"\"\"",
            "R'''doc'''",
        ] {
            assert!(
                documented(&format!("def f():\n    {lit}\n    return 1\n"), 1),
                "{lit} is a plain str literal and must count as a docstring",
            );
        }
    }

    #[test]
    fn docstring_survives_a_comment_after_the_signature_colon() {
        // The signature's colon is followed by a comment, so no line "ends with
        // ':'" — the old scan lost the signature end and misclassified this.
        assert!(documented(
            "def f(x):  # a note\n    \"\"\"doc\"\"\"\n    return x\n",
            1
        ));
        // …and with a multi-line signature, where the old scan failed outright.
        assert!(documented(
            "def f(\n    a,\n    b,\n):  # trailing note\n    \"\"\"doc\"\"\"\n    return a\n",
            1,
        ));
    }

    #[test]
    fn docstring_concatenation_requires_every_component_to_be_constant() {
        // plain + plain → still a constant string → docstring.
        assert!(documented("def f():\n    \"a\" \"b\"\n    return 1\n", 1));
        assert!(documented(
            "def f():\n    \"a\" r\"b\" u\"c\"\n    return 1\n",
            1
        ));
        // plain + f-string → the result is an f-string, NOT __doc__. Inspecting
        // only the FIRST component accepted this.
        assert!(!documented(
            "def f():\n    \"a\" f\"{1}\"\n    return 1\n",
            1
        ));
        // f-string first → also rejected.
        assert!(!documented(
            "def f():\n    f\"{1}\" \"a\"\n    return 1\n",
            1
        ));
        // plain + bytes is not even valid concatenation, but must never pass.
        assert!(!documented("def f():\n    \"a\" b\"b\"\n    return 1\n", 1));
        // A non-constant component anywhere in a longer run poisons it.
        assert!(!documented(
            "def f():\n    \"a\" \"b\" f\"{1}\"\n    return 1\n",
            1
        ));
    }

    #[test]
    fn docstring_nested_parenthesized_mixtures_follow_the_same_rule() {
        // Parenthesized all-plain concatenation → docstring.
        assert!(documented(
            "def f():\n    (\"a\"\n     \"b\")\n    return 1\n",
            1
        ));
        // Parenthesized mixture → not a docstring.
        assert!(!documented(
            "def f():\n    (\"a\"\n     f\"{1}\")\n    return 1\n",
            1
        ));
        assert!(!documented(
            "def f():\n    (f\"{1}\"\n     \"a\")\n    return 1\n",
            1
        ));
    }

    #[test]
    fn docstring_bytes_and_fstrings_are_not_docstrings() {
        // b"..." and f"..." never become __doc__.
        for lit in [
            "b\"doc\"",
            "B\"doc\"",
            "rb\"doc\"",
            "Rb\"doc\"",
            "f\"doc\"",
            "F\"doc\"",
            "fr\"doc\"",
        ] {
            assert!(
                !documented(&format!("def f():\n    {lit}\n    return 1\n"), 1),
                "{lit} must NOT count as a docstring",
            );
        }
    }

    #[test]
    fn docstring_absent_or_non_string_first_statement_is_undocumented() {
        assert!(!documented("def f(x):\n    return x\n", 1));
        assert!(!documented(
            "def f(x):\n    x = \"not a docstring\"\n    return x\n",
            1
        ));
        assert!(!documented("class C:\n    pass\n", 1));
    }

    #[test]
    fn docstring_classification_is_per_definition_including_nested() {
        // Outer documented, inner not — each definition is keyed by its own line.
        let src = "def outer():\n    \"\"\"doc\"\"\"\n    def inner():\n        return 1\n    return inner\n";
        assert!(documented(src, 1), "outer is documented");
        assert!(!documented(src, 3), "inner is not");
        // …and the reverse.
        let src2 = "def outer():\n    def inner():\n        \"\"\"doc\"\"\"\n        return 1\n    return inner\n";
        assert!(!documented(src2, 1), "outer is not");
        assert!(documented(src2, 2), "inner is documented");
    }

    #[test]
    fn test_body_features_loop_spans_populated() {
        let source = "\
def query_all(users):
    results = []
    for u in users:
        r = db.query(u.id)
        results.append(r)
    return results
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "q.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "query_all").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert_eq!(bf.loop_count, 1);
        assert_eq!(bf.loop_spans.len(), 1);
        // `for u in users:` is line 3 (1-indexed); body ends at
        // `results.append(r)` on line 5. Span is inclusive.
        assert_eq!(bf.loop_spans[0].start_line, 3);
        assert_eq!(bf.loop_spans[0].end_line, 5);
        assert!(!bf.is_async);
    }

    #[test]
    fn test_body_features_is_async_python() {
        let source = "\
async def fetch_many(urls):
    out = []
    for u in urls:
        r = await http.get(u)
        out.append(r)
    return out

def fetch_one(u):
    return http.get(u)
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "f.py", &mut entities);
        let async_fn = entities.iter().find(|e| e.name == "fetch_many").unwrap();
        let sync_fn = entities.iter().find(|e| e.name == "fetch_one").unwrap();
        assert!(async_fn.body_features.as_ref().unwrap().is_async);
        assert!(!sync_fn.body_features.as_ref().unwrap().is_async);
    }

    #[test]
    fn test_body_features_recursion_detected() {
        // sqlparse CVE-2024-4340 shape: flatten() recurses into token.flatten()
        let source = "\
class TokenList:
    def flatten(self):
        for token in self.tokens:
            if token.is_group:
                yield from token.flatten()
            else:
                yield token
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "sql.py", &mut entities);
        let flatten = entities.iter().find(|e| e.name == "flatten").unwrap();
        let bf = flatten.body_features.as_ref().expect("body_features set");
        assert!(bf.recursive, "flatten() calls token.flatten() in body");
        assert_eq!(bf.loop_count, 1, "one for-loop");
        assert_eq!(bf.numeric_comparisons, 0);
    }

    #[test]
    fn test_body_features_exclude_nested_named_function() {
        // A nested `def`'s loop, swallowed exception and self-recursion belong to
        // the nested function, NOT the enclosing one.
        let source = "\
def outer(xs):
    total = 0
    def inner(ys):
        for y in ys:
            total = y
        try:
            risky()
        except Exception:
            pass
        inner(ys)
    return total
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "m.py", &mut entities);
        let ob = entities
            .iter()
            .find(|e| e.name == "outer")
            .and_then(|e| e.body_features.as_ref())
            .expect("outer body_features");
        assert_eq!(ob.loop_count, 0, "the loop belongs to inner, not outer");
        assert_eq!(
            ob.swallowed_exceptions, 0,
            "the swallowed except belongs to inner"
        );
        assert!(!ob.recursive, "inner's self-call is not outer's recursion");
        let ib = entities
            .iter()
            .find(|e| e.name == "inner")
            .and_then(|e| e.body_features.as_ref())
            .expect("inner body_features");
        assert_eq!(ib.loop_count, 1, "inner keeps its own loop");
        assert_eq!(
            ib.swallowed_exceptions, 1,
            "inner keeps its own swallowed except"
        );
        assert!(ib.recursive, "inner calls inner()");
    }

    #[test]
    fn test_returns_arg_excludes_nested_function_return() {
        // `inner` returns its parameter; `outer` returns nothing. `outer`'s
        // returns_arg must NOT pick up the nested function's `return x`.
        let source = "\
def outer(a, b):
    def inner(x):
        return x
    inner(a)
    print(a + b)
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "m.py", &mut entities);
        let outer = entities.iter().find(|e| e.name == "outer").unwrap();
        let inner = entities.iter().find(|e| e.name == "inner").unwrap();
        assert!(
            outer.returns_args.is_empty(),
            "outer returns no param — inner's return is not outer's"
        );
        assert_eq!(inner.returns_args, vec![0], "inner returns its first param");
    }

    #[test]
    fn test_body_features_re_compile_captured() {
        let source = "\
import re

def parse(text):
    pattern = re.compile(r'^foo[0-9]+$')
    return pattern.match(text)
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "p.py", &mut entities);
        let parse_fn = entities.iter().find(|e| e.name == "parse").unwrap();
        let bf = parse_fn.body_features.as_ref().expect("body_features set");
        assert_eq!(bf.regex_literals.len(), 1);
        let lit = &bf.regex_literals[0];
        assert_eq!(lit.pattern, "^foo[0-9]+$");
        assert!(matches!(
            lit.origin,
            crate::models::RegexOrigin::CompileCall
        ));
    }

    #[test]
    fn test_body_features_numeric_comparison_counted() {
        let source = "\
def derive(iters):
    if iters > 1000000:
        raise ValueError('too many')
    return run(iters)
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "kdf.py", &mut entities);
        let derive = entities.iter().find(|e| e.name == "derive").unwrap();
        let bf = derive.body_features.as_ref().expect("body_features set");
        assert_eq!(bf.numeric_comparisons, 1);
        assert!(!bf.recursive);
    }

    #[test]
    fn test_body_features_swallowed_exception() {
        let source = "\
def quiet():
    try:
        do_it()
    except Exception:
        pass
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "x.py", &mut entities);
        let q = entities.iter().find(|e| e.name == "quiet").unwrap();
        let bf = q.body_features.as_ref().expect("body_features set");
        assert_eq!(bf.swallowed_exceptions, 1);
    }

    #[test]
    fn test_entity_end_line_and_snippet_populated() {
        let source = "def foo():\n    x = 1\n    return x\n";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "sample.py", &mut entities);
        assert_eq!(entities.len(), 1);
        let e = &entities[0];
        assert_eq!(e.line_number, 1);
        assert_eq!(e.end_line, Some(3), "end_line should span function body");
        let snippet = e.source_snippet.as_ref().expect("snippet populated");
        assert!(snippet.contains("def foo"));
        assert!(snippet.contains("return x"));
    }

    #[test]
    fn test_extract_decorators_fastapi_route() {
        let source = r#"
@router.get("/config/profile")
async def get_profile():
    pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "api.py", &mut entities);

        assert_eq!(entities.len(), 1);
        let e = &entities[0];
        assert_eq!(e.name, "get_profile");
        let decos = e.metadata.get("decorators").unwrap().as_array().unwrap();
        assert_eq!(decos.len(), 1);
        assert_eq!(decos[0]["name"], "router.get");
        assert_eq!(decos[0]["args"][0], "\"/config/profile\"");
    }

    #[test]
    fn test_extract_decorators_multiple() {
        let source = r#"
@require_admin
@router.post("/submit")
def submit(request):
    pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "api.py", &mut entities);

        assert_eq!(entities.len(), 1);
        let decos = entities[0]
            .metadata
            .get("decorators")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(decos.len(), 2);
        assert_eq!(decos[0]["name"], "require_admin");
        assert!(decos[0]["args"].as_array().unwrap().is_empty());
        assert_eq!(decos[1]["name"], "router.post");
    }

    #[test]
    fn test_extract_parameters_with_depends() {
        let source = r#"
@router.get("/data")
async def get_data(
    request: Request,
    _auth: str = Depends(verify_auth),
    tenant_id: str = Header(default="default"),
):
    pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "api.py", &mut entities);

        assert_eq!(entities.len(), 1);
        let wire = entities[0].metadata.value("parameters").unwrap();
        let params = wire.as_array().unwrap();
        assert_eq!(params.len(), 3);

        assert_eq!(params[0]["name"], "request");
        assert_eq!(params[0]["type"], "Request");

        assert_eq!(params[1]["name"], "_auth");
        assert_eq!(params[1]["type"], "str");
        assert_eq!(params[1]["default"], "Depends(verify_auth)");

        assert_eq!(params[2]["name"], "tenant_id");
        assert_eq!(params[2]["default"], "Header(default=\"default\")");
    }

    #[test]
    fn test_no_decorators_on_plain_function() {
        let source = r#"
def helper():
    pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "utils.py", &mut entities);

        assert_eq!(entities.len(), 1);
        assert!(!entities[0].metadata.contains_key("decorators"));
    }

    #[test]
    fn test_self_cls_excluded_from_parameters() {
        let source = r#"
class Foo:
    def method(self, x: int):
        pass

    @classmethod
    def create(cls, y: str):
        pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "foo.py", &mut entities);

        let method = entities.iter().find(|e| e.name == "method").unwrap();
        let wire = method.metadata.value("parameters").unwrap();
        let params = wire.as_array().unwrap();
        assert_eq!(params.len(), 1);
        assert_eq!(params[0]["name"], "x");

        let create = entities.iter().find(|e| e.name == "create").unwrap();
        let wire = create.metadata.value("parameters").unwrap();
        let params = wire.as_array().unwrap();
        assert_eq!(params.len(), 1);
        assert_eq!(params[0]["name"], "y");
    }

    #[test]
    fn test_route_with_dependencies_kwarg() {
        let source = r#"
@router.get("/config/profile", dependencies=[Depends(verify_auth)])
async def get_profile():
    pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "api.py", &mut entities);

        let decos = entities[0]
            .metadata
            .get("decorators")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(decos[0]["name"], "router.get");
        let args = decos[0]["args"].as_array().unwrap();
        assert!(args.len() >= 2);
        let deps_arg = args
            .iter()
            .find(|a| a.as_str().unwrap().contains("Depends"))
            .unwrap();
        assert!(deps_arg.as_str().unwrap().contains("verify_auth"));
    }

    /// A parameter received and never read — the shape of a scope silently
    /// dropped, and the thing no call-graph rule can show.
    ///
    /// The defect that motivated this: `_semantic_lookup(self, normalized_query,
    /// query_type)` took the scope, documented it, and never looked at it, so
    /// one tenant's cached answer was served to another. Across the whole
    /// 1066-line file this reports exactly one parameter, that one, and none
    /// after the repair.
    #[test]
    fn a_parameter_never_read_has_no_use_lines() {
        let bf = features_of(
            "\
def f(used, unused, viafield):
    print(used)
    return viafield.attr
",
            "f",
        );
        let by = |n: &str| {
            bf.parameter_uses
                .iter()
                .find(|c| c.variable == n)
                .unwrap_or_else(|| panic!("no entry for {n}"))
                .clone()
        };
        assert!(!by("used").use_lines.is_empty());
        assert!(
            by("unused").use_lines.is_empty(),
            "declared, never read — the whole point"
        );
        // Reached only through a field, and that is a read: reporting it as
        // untouched would be a false "never read", which is worse than none.
        assert!(!by("viafield").use_lines.is_empty());
    }

    /// Every named parameter gets an entry, so absent and empty cannot be
    /// confused: no entry means the language does not record them, an empty
    /// `use_lines` means the body never reads it.
    #[test]
    fn every_named_parameter_gets_an_entry() {
        let bf = features_of("def f(a, b, c):\n    return b\n", "f");
        let names: Vec<&str> = bf
            .parameter_uses
            .iter()
            .map(|c| c.variable.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b", "c"], "declaration order");
    }

    /// The map records what a function ACCEPTS, not only what a call site
    /// passes. `returns_args` indexes against this list, so they must agree.
    #[test]
    fn parameters_are_recorded_in_source_order() {
        let source = "\
def pick(a, b, c):
    return b
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "p.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(f.parameters, vec!["a", "b", "c"]);
        assert_eq!(f.returns_args, vec![1], "index 1 is `b` in that same list");
    }

    /// `self` is not in the list, so `returns_args` indices count from the
    /// first argument a caller actually passes. The two are derived from one
    /// walk precisely so this cannot drift.
    #[test]
    fn a_receiver_is_not_a_parameter() {
        let source = "\
class C:
    def m(self, x, y):
        return x
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "c.py", &mut entities);
        let m = entities.iter().find(|e| e.name == "m").unwrap();
        assert_eq!(m.parameters, vec!["x", "y"]);
        assert_eq!(m.returns_args, vec![0]);
    }

    /// A class accepts nothing, and an empty list must not read as "callable
    /// that takes no arguments".
    #[test]
    fn a_class_has_no_parameters() {
        let source = "class C:\n    pass\n";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "c.py", &mut entities);
        let c = entities.iter().find(|e| e.name == "C").unwrap();
        assert!(c.parameters.is_empty());
    }

    #[test]
    fn test_m5_returns_arg_bare_identifier() {
        let source = "\
def identity(x):
    return x
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "id.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "identity").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn test_m5_returns_both_alternate_params() {
        // `pick` directly returns BOTH `b` (idx 1) and `c` (idx 2) on different
        // branches — the full set records both, sorted and deduplicated. The old
        // single-index behaviour kept only the first, dropping `c`.
        let source = "\
def pick(a, b, c):
    if a:
        return b
    return c
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "p.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(f.returns_args, vec![1, 2]);
    }

    #[test]
    fn test_m5_returns_arg_excludes_self() {
        // `self` is excluded from the index mapping — x is param 0.
        let source = "\
class A:
    def m(self, x):
        return x
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "a.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "m").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn test_m5_no_returns_arg_when_transformed() {
        let source = "\
def wrap(x):
    return x.upper()
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "w.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "wrap").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn test_m5_ignores_nested_function_return() {
        // `return x` inside an inner def should NOT make the outer
        // function a pass-through for x.
        let source = "\
def outer(x):
    def inner():
        return x
    return inner
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "o.py", &mut entities);
        let outer = entities.iter().find(|e| e.name == "outer").unwrap();
        assert!(outer.returns_args.is_empty());
    }

    #[test]
    fn test_m7_python_module_level_chain_captures_handler_use() {
        let source = "\
import os
CONFIG_PATH = os.environ['USER_PATH']

def handler():
    open(CONFIG_PATH)
";
        let tree = parse_python(source);
        let mut chains = Vec::new();
        extract_module_chains(&tree, source, &mut chains);
        let c = chains
            .iter()
            .find(|c| c.variable == "CONFIG_PATH")
            .expect("CONFIG_PATH recorded");
        assert_eq!(c.def_line, 2);
        // Use inside handler() at line 5 is picked up.
        assert_eq!(c.use_lines, vec![5]);
    }

    #[test]
    fn test_m7_python_ignores_function_local() {
        let source = "\
def f():
    LOCAL = 1
    print(LOCAL)
";
        let tree = parse_python(source);
        let mut chains = Vec::new();
        extract_module_chains(&tree, source, &mut chains);
        assert!(chains.is_empty(), "no module-scope defs → no chains");
    }

    #[test]
    fn test_m8_python_self_field_tracked() {
        let source = "\
def handle(req):
    self = object()
    self.user = req.body
    use(self.user)
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "h.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "handle").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "self.user")
            .expect("self.user tracked as dotted-path variable");
        assert_eq!(chain.def_line, 3);
        assert_eq!(chain.use_lines, vec![4]);
    }

    #[test]
    fn test_m8_python_nested_attribute() {
        let source = "\
def f(req):
    ctx = object()
    ctx.state.user = req.body
    use(ctx.state.user)
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "f.py", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "ctx.state.user")
            .expect("ctx.state.user tracked");
        assert_eq!(chain.def_line, 3);
        assert_eq!(chain.use_lines, vec![4]);
    }

    #[test]
    fn test_auth_in_comment_not_captured_as_parameter() {
        // Regression test: verify_auth mentioned in a comment or string inside the
        // function body must NOT appear in metadata.parameters. Only actual
        // function signature parameters should be extracted.
        let source = r#"
@router.get("/data")
async def get_data(request: Request):
    # TODO: add Depends(verify_auth) here
    token = "verify_auth is not used"
    pass
"#;
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "api.py", &mut entities);

        assert_eq!(entities.len(), 1);
        let wire = entities[0].metadata.value("parameters").unwrap();
        let params = wire.as_array().unwrap();
        // Only "request" should be a parameter — no auth-related params
        assert_eq!(params.len(), 1);
        assert_eq!(params[0]["name"], "request");
        // No Depends in any parameter default
        for p in params {
            let default = p.get("default").and_then(|d| d.as_str()).unwrap_or("");
            assert!(
                !default.contains("verify_auth"),
                "Comment/string auth reference leaked into parameters"
            );
        }
    }

    // ---------- state-flow extraction (FastAPI / Starlette / Flask) ----------

    fn run_state_flow(source: &str) -> Vec<StateFlowPoint> {
        let tree = parse_python(source);
        let mut sfp = Vec::new();
        extract_state_flow(&tree, source, "test.py", &mut sfp);
        sfp
    }

    /// A read in a lambda's body is the lambda's, as its calls are; one in
    /// its default is the function's around it, which evaluates it.
    #[test]
    fn a_state_read_in_a_lambda_is_the_lambdas() {
        let src = "\
def handler(request):
    first = lambda: 0
    user = lambda: request.state.user
    tenant = lambda t=request.state.tenant: t
    return user, tenant
";
        let mut around: Vec<(String, String)> = run_state_flow(src)
            .into_iter()
            .map(|p| (p.type_name, p.enclosing_function))
            .collect();
        around.sort();
        assert_eq!(
            around,
            [
                ("tenant".to_string(), "test.py::handler".to_string()),
                (
                    "user".to_string(),
                    "test.py::handler::<lambda2>".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_state_flow_inject_request_state_assignment() {
        // Starlette/FastAPI middleware writes tenant_id onto request.state
        let src = "\
async def middleware(request, call_next):
    request.state.tenant_id = request.headers['X-Tenant-Id']
    return await call_next(request)
";
        let pts = run_state_flow(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        assert_eq!(injects.len(), 1, "expected 1 Inject, got {pts:?}");
        assert_eq!(injects[0].type_name, "tenant_id");
    }

    #[test]
    fn test_state_flow_extract_request_state_read() {
        let src = "\
async def handler(request):
    tid = request.state.tenant_id
    return tid
";
        let pts = run_state_flow(src);
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert_eq!(extracts.len(), 1, "expected 1 Extract, got {pts:?}");
        assert_eq!(extracts[0].type_name, "tenant_id");
    }

    #[test]
    fn test_state_flow_header_read_via_subscript() {
        let src = "\
async def handler(request):
    tid = request.headers['X-Tenant-Id']
    return tid
";
        let pts = run_state_flow(src);
        let headers: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1, "expected 1 HeaderRead, got {pts:?}");
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn test_state_flow_header_read_via_get() {
        let src = "\
async def handler(request):
    tid = request.headers.get('X-Tenant-Id')
    return tid
";
        let pts = run_state_flow(src);
        let headers: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn test_state_flow_fastapi_nested_handler_attributed_to_handler_not_outer() {
        // A route handler defined INSIDE another function. Its Header parameter
        // must be attributed to the handler's OWN qualified name (…::outer::handler),
        // not to the enclosing `outer` — otherwise the point never joins the
        // handler's own call-graph entity.
        let src = "\
def outer():
    async def handler(x_tenant_id: str = Header(None, alias=\"X-Tenant-Id\")):
        return x_tenant_id
    return handler
";
        let pts = run_state_flow(src);
        let header = pts
            .iter()
            .find(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .expect("expected a HeaderRead point");
        assert_eq!(
            header.enclosing_function, "test.py::outer::handler",
            "nested handler param must be attributed to the handler, got {:?}",
            header.enclosing_function,
        );
    }

    #[test]
    fn test_state_flow_fastapi_untyped_header_param_reports_no_explicit_type() {
        // `x_tenant_id = Header(None)` — NO annotation. has_explicit_type=false;
        // no string-literal alias → key_is_string_literal=false.
        let src = "\
async def handler(x_tenant_id = Header(None)):
    return x_tenant_id
";
        let pts = run_state_flow(src);
        let header = pts
            .iter()
            .find(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .expect("expected a HeaderRead point");
        assert_eq!(header.type_name, "X-Tenant-Id");
        assert!(
            !header.signals.has_explicit_type,
            "untyped param must report has_explicit_type=false"
        );
        assert!(
            !header.signals.key_is_string_literal,
            "param-name-derived header key is not a string literal",
        );
    }

    #[test]
    fn test_state_flow_fastapi_aliased_header_sets_string_literal_flag() {
        // A string-literal alias sets key_is_string_literal=true; a param-name
        // derived key does not (covered above). Typed param → has_explicit_type=true.
        let src = "\
async def handler(x_tenant_id: str = Header(None, alias=\"X-Tenant-Id\")):
    return x_tenant_id
";
        let pts = run_state_flow(src);
        let header = pts
            .iter()
            .find(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .expect("expected a HeaderRead point");
        assert_eq!(header.type_name, "X-Tenant-Id");
        assert!(
            header.signals.has_explicit_type,
            "typed param → has_explicit_type=true"
        );
        assert!(
            header.signals.key_is_string_literal,
            "literal alias must set key_is_string_literal=true",
        );
    }

    #[test]
    fn test_state_flow_fastapi_untyped_depends_reports_no_explicit_type() {
        // `tenant_id = Depends(f)` — NO annotation. Inject emitted with
        // has_explicit_type=false and key_is_string_literal=false (no literal key).
        let src = "\
async def handler(tenant_id = Depends(get_tenant_id)):
    return tenant_id
";
        let pts = run_state_flow(src);
        let inject = pts
            .iter()
            .find(|p| matches!(p.flow_type, StateFlowType::Inject))
            .expect("expected an Inject point");
        assert_eq!(inject.type_name, "tenant_id");
        assert!(
            !inject.signals.has_explicit_type,
            "untyped Depends → has_explicit_type=false"
        );
        assert!(
            !inject.signals.key_is_string_literal,
            "Depends has no string-literal key"
        );
    }

    #[test]
    fn test_state_flow_fastapi_header_param_with_alias() {
        // FastAPI declarative header dependency
        let src = "\
async def handler(x_tenant_id: str = Header(None, alias=\"X-Tenant-Id\")):
    return x_tenant_id
";
        let pts = run_state_flow(src);
        let headers: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1, "expected 1 HeaderRead, got {pts:?}");
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn test_state_flow_fastapi_header_param_no_alias_uses_param_name() {
        let src = "\
async def handler(x_tenant_id: str = Header(None)):
    return x_tenant_id
";
        let pts = run_state_flow(src);
        let headers: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1);
        // x_tenant_id → X-Tenant-Id (FastAPI's underscore→hyphen convention)
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn test_state_flow_does_not_match_non_request_param() {
        // Only `request` / `req` parameter names trigger the heuristic.
        // A plain `data.state.tenant_id = x` should not be flagged.
        let src = "\
def helper(data):
    data.state.tenant_id = 'x'
    return data.state.tenant_id
";
        let pts = run_state_flow(src);
        assert!(pts.is_empty(), "expected no points, got {pts:?}");
    }

    #[test]
    fn test_state_flow_fastapi_depends_emits_inject() {
        // FastAPI's declarative dependency injection — capture the
        // parameter site as Inject so downstream rules see the
        // gateway's auth processing (regression for multi-tenant
        // FastAPI gateways).
        let src = "\
async def list_things(
    tenant_id: str = Depends(get_tenant_id_from_header),
    user_ctx: User = Depends(get_current_user),
):
    return {'t': tenant_id}
";
        let pts = run_state_flow(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        assert_eq!(injects.len(), 2, "{pts:?}");
        let names: Vec<_> = injects.iter().map(|p| p.type_name.as_str()).collect();
        assert!(names.contains(&"tenant_id"));
        assert!(names.contains(&"user_ctx"));
    }

    #[test]
    fn test_state_flow_fastapi_header_and_depends_in_same_function() {
        // Mixed: a route handler that takes both a Header() param
        // (HeaderRead) and a Depends() param (Inject).
        let src = "\
async def endpoint(
    x_app_id: str = Header(None, alias=\"X-App-Id\"),
    tenant_id: str = Depends(get_tenant_id_from_header),
):
    return None
";
        let pts = run_state_flow(src);
        assert_eq!(
            pts.iter()
                .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
                .count(),
            1,
            "{pts:?}"
        );
        assert_eq!(
            pts.iter()
                .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
                .count(),
            1,
            "{pts:?}"
        );
    }

    #[test]
    fn test_state_flow_inject_extract_pair_in_same_file() {
        // The chain that powers blast-radius: inject in middleware,
        // extract in handler. Both must be captured for the chain to
        // resolve downstream.
        let src = "\
async def auth_middleware(request, call_next):
    request.state.user_id = 'u1'
    return await call_next(request)

async def me(request):
    return request.state.user_id
";
        let pts = run_state_flow(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert_eq!(injects.len(), 1);
        assert_eq!(extracts.len(), 1);
        assert_eq!(injects[0].type_name, "user_id");
        assert_eq!(extracts[0].type_name, "user_id");
    }

    #[test]
    fn test_python_enum_and_dataclass_metadata() {
        let source = "\
import enum
from dataclasses import dataclass


class Color(Enum):
    RED = 1
    GREEN = 2


@dataclass
class Job:
    id: str
    name: str
";
        let tree = parse_python(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "m.py", &mut entities);

        // Color is recognized as an Enum with unit-arity variants RED/GREEN.
        let color = entities.iter().find(|e| e.name == "Color").unwrap();
        assert_eq!(color.entity_type, EntityKind::Enum);
        let variants = color.metadata.get("variants").unwrap().as_array().unwrap();
        let vnames: Vec<&str> = variants
            .iter()
            .map(|v| v.get("name").unwrap().as_str().unwrap())
            .collect();
        assert_eq!(vnames, vec!["RED", "GREEN"]);
        for v in variants {
            assert_eq!(v.get("arity").unwrap().as_str().unwrap(), "unit");
        }

        // Job stays a Class but exposes its annotated fields.
        let job = entities.iter().find(|e| e.name == "Job").unwrap();
        assert_eq!(job.entity_type, EntityKind::Class);
        let fields: Vec<&str> = job
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["id", "name"]);
    }
}
