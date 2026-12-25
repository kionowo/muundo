//! JavaScript-specific tree-sitter extraction.

use super::{find_enclosing_scope, node_text, qualified_name, walk_tree};
use crate::models::{
    BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity, EntityKind,
    EntryPointKind, LoopSpan, MatchTier, RegexLiteral, RegexOrigin, StateFlowPoint,
    StateFlowSignals, StateFlowStrategy, StateFlowType, Visibility,
};
use crate::parser::parents::Up;
use std::collections::HashMap;

// Scope-qualifying ancestors for the lexical chain: classes AND enclosing
// functions/arrows, so nested closures don't collapse onto one key.
/// The scope-qualifying ancestors of the whole JavaScript family — JS, TS,
/// TSX and ArkTS, which share this extractor.
///
/// `struct_declaration` is ArkUI's component and is inert for the other three:
/// no JavaScript or TypeScript grammar emits that node kind. It is here rather
/// than in a fourth list because the function that builds a qualified name does
/// not know which language it is reading, and an ArkTS method that misses its
/// enclosing `struct` is named `Page.ets::build` — as is every OTHER component
/// in the same file. Two screens then collapse onto one entity.
pub(crate) const SCOPE_KINDS: &[&str] = &[
    "class_declaration",
    // `abstract class X {}` IS A CLASS, and tree-sitter gives it a node of its
    // own. Left out, its members came out named after the FILE instead of after
    // their class and the class itself was no entity at all — so a static call
    // on it reached nothing. ArkTS writes `export abstract class MathUtils`, the
    // single biggest target in the HarmonyOS corpus measured here.
    "abstract_class_declaration",
    "class",
    "struct_declaration",
    "function_declaration",
    // A generator declaration scopes what it declares, as a function does.
    "generator_function_declaration",
    "method_definition",
    "arrow_function",
    // TypeScript's two other type declarations. A JavaScript tree never has
    // either node, and a TypeScript one needs them or an interface's members
    // come out named after the file instead of after their interface.
    "interface_declaration",
    "type_alias_declaration",
];

/// The callables of the JavaScript family, as the caller of a call is read:
/// a declaration, a method, an arrow, a function expression.
///
/// `function_expression` too: `app.set = function set(…) {…}` is the entity
/// `app::set`, and every call in its body used to be filed under the module.
pub(crate) const CALLABLE_KINDS: &[&str] = &[
    "function_declaration",
    "method_definition",
    "arrow_function",
    "function_expression",
    "function",
    // A GENERATOR IS A FUNCTION: superstruct's `export function* run(…)` in
    // `src/utils.ts` was no entity, and `new StructError(…, function* () {
    // … })` in `src/struct.ts` held calls its parent was given.
    "generator_function",
    "generator_function_declaration",
];

/// What a JavaScript closure is written as, when no name is bound to it.
const CLOSURE_KINDS: &[&str] = &[
    "arrow_function",
    "function_expression",
    "function",
    "generator_function",
];

/// What makes a closure a method: the class whose body it is written in
/// (decision 2 of the closures plan).
const CLASS_KINDS: &[&str] = &[
    "class_declaration",
    "abstract_class_declaration",
    "class",
    "struct_declaration",
];

/// The anonymous callables of one JavaScript-family file: every inline route
/// callback, `file::<route_handler#N>`, and every other arrow or function
/// expression no name is bound to, `parent::<closure#N>`.
///
/// A CALL IN A CLOSURE IS THE CLOSURE'S. In express's
/// `test/app.router.js`, `describe('app.router', function () { … })` held
/// the suite, and every call of it was `<module>`'s: 10 187 of express's
/// 11 330 edges, under one name (phase P4 of the closures plan). The parent is
/// what a call written where the closure is would be filed under, so a
/// closure is named under the function, field or route callback around it,
/// else the file; a closure does not extend the scope chain, so what is
/// declared inside it keeps its name.
pub(crate) struct AnonymousCallables<'t> {
    /// The name of each, by byte range: what a caller is read through.
    pub(crate) names: HashMap<(usize, usize), String>,
    /// The closures, route callbacks apart, in pre-order, with their names.
    closures: Vec<(tree_sitter::Node<'t>, String)>,
}

/// Name every anonymous callable of the tree under `root`, in pre-order: see
/// [`AnonymousCallables`].
pub(crate) fn anonymous_callables<'t>(
    root: tree_sitter::Node<'t>,
    source: &str,
    file_path: &str,
) -> AnonymousCallables<'t> {
    // A ROUTE CALLBACK IS ONE ENTITY, `<route_handler#N>`, never a second
    // `<closure#N>` beside it (decision 3 of the closures plan, G5).
    let mut names = inline_route_map(root, source, file_path);
    let mut closures = Vec::new();
    let mut ranks = crate::synthetic::ClosureNames::default();
    crate::parser::walk_tree_collect(root, &mut |node| {
        if !a_closure(node, source, &names) {
            return;
        }
        let parent = crate::parser::find_enclosing_function_or_route_qualified(
            node,
            source,
            file_path,
            CALLABLE_KINDS,
            "name",
            SCOPE_KINDS,
            &names,
        );
        let name = ranks.next(file_path, parent.as_deref());
        names.insert((node.start_byte(), node.end_byte()), name.clone());
        closures.push((node, name));
    });
    AnonymousCallables { names, closures }
}

/// Whether `node` is a closure: an arrow or a function expression that is
/// no route callback and that no binding names.
fn a_closure(
    node: tree_sitter::Node,
    source: &str,
    named: &HashMap<(usize, usize), String>,
) -> bool {
    node.is_named()
        && CLOSURE_KINDS.contains(&node.kind())
        && !named.contains_key(&(node.start_byte(), node.end_byte()))
        && super::expression_callable_name(node, source).is_none()
}

/// Push the entity of every closure: anonymous, a method in a class body, a
/// function elsewhere, with the parameters it declares.
pub(crate) fn push_closures(
    anonymous: &AnonymousCallables<'_>,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    entities.extend(anonymous.closures.iter().map(|(node, name)| {
        let mut entity = super::anonymous_entity(
            *node,
            (source, file_path),
            name,
            CLASS_KINDS,
            extract_js_parameters(*node, source),
        );
        if binds_its_own_this(*node, source) {
            mark_own_this(&mut entity);
        }
        entity
    }));
}

/// Whether a function expression's `this` is its own, bound by whoever calls
/// it: a `function () {}`, not an arrow, which reads its definer's — unless
/// the code that writes it hands it that `this`, `.bind(this)`,
/// `.call(this, …)`, `.apply(this, …)`.
fn binds_its_own_this(node: tree_sitter::Node, source: &str) -> bool {
    node.kind() != "arrow_function" && !this_is_handed_to_it(node, source)
}

/// `(function () { … }).call(this)`, `function () { … }.bind(this)`.
fn this_is_handed_to_it(node: tree_sitter::Node, source: &str) -> bool {
    let mut at = node;
    while let Some(up) = at.up().filter(|p| p.kind() == "parenthesized_expression") {
        at = up;
    }
    let Some(member) = at.up().filter(|p| p.kind() == "member_expression") else {
        return false;
    };
    let handing = member
        .child_by_field_name("property")
        .is_some_and(|p| matches!(node_text(p, source), "bind" | "call" | "apply"));
    handing
        && member
            .up()
            .filter(|call| call.kind() == "call_expression")
            .and_then(|call| call.child_by_field_name("arguments"))
            .and_then(|arguments| arguments.named_child(0))
            .is_some_and(|first| first.kind() == "this")
}

/// Mark an entity as a function whose `this` is its own: the resolver binds
/// no class to a `this.m()` written in it.
fn mark_own_this(entity: &mut Entity) {
    entity
        .metadata
        .insert("own_this".to_string(), serde_json::Value::Bool(true));
}

/// The closure a call CALLS WHERE IT WRITES IT, by its name: `called` being
/// the call's function, parentheses and all.
///
/// react-hot-toast's `src/core/utils.ts` writes `export const genId = (()
/// => { … })()`, and the call's callee was `<closure>`, answered `outside`:
/// a closure of the tree, read as code that had left it (phase P4 of the
/// closures plan, G4).
pub(crate) fn closure_called_on_the_spot(
    called: tree_sitter::Node,
    anonymous: &HashMap<(usize, usize), String>,
) -> Option<String> {
    let mut at = called;
    while at.kind() == "parenthesized_expression" {
        at = at.named_child(0)?;
    }
    if !CLOSURE_KINDS.contains(&at.kind()) {
        return None;
    }
    anonymous.get(&(at.start_byte(), at.end_byte())).cloned()
}

/// The callee a call writes: the closure it calls on the spot, else the text
/// of what it calls.
pub(crate) fn callee_written(
    called: tree_sitter::Node,
    source: &str,
    anonymous: &HashMap<(usize, usize), String>,
) -> String {
    closure_called_on_the_spot(called, anonymous)
        .unwrap_or_else(|| super::called_expression_text(called, source))
}

/// Builtin properties on an Express `req` object — reads of these are
/// framework surface, not user-injected state.
const JS_REQUEST_BUILTIN_FIELDS: &[&str] = &[
    "headers",
    "body",
    "cookies",
    "url",
    "method",
    "query",
    "params",
    "originalUrl",
    "baseUrl",
    "path",
    "ip",
    "ips",
    "hostname",
    "host",
    "protocol",
    "secure",
    "subdomains",
    "fresh",
    "stale",
    "xhr",
    "route",
    "app",
    "session",
    "signedCookies",
    "rawHeaders",
    "files",
    "file",
    "accepted",
    "param",
    "is",
    "get",
    "header",
    "accepts",
    "acceptsCharsets",
    "acceptsEncodings",
    "acceptsLanguages",
    "auth",
];

/// Loop statements: each one found in a body adds to `loop_count` and gives a
/// `LoopSpan`.
const JS_LOOP_KINDS: &[&str] = &[
    "for_statement",
    "for_in_statement",
    "for_of_statement",
    "while_statement",
    "do_statement",
];

/// Operators that make a `binary_expression` a comparison.
const JS_COMPARISON_OPERATORS: &[&str] = &[">", "<", ">=", "<=", "==", "!=", "===", "!=="];

/// The quote characters a header name may be written between: `"x"`, `'x'`
/// or a template literal.
const JS_QUOTES: &[char] = &['"', '\'', '`'];

/// Whether a parameter name is one a request handler conventionally gives its
/// request object (`req`, `request`, Koa's `ctx`, `context`).
fn is_js_request_param_name(name: &str) -> bool {
    matches!(name, "req" | "request" | "ctx" | "context")
}

/// Whether `field` is one of Express's own request properties, which are not
/// application state.
fn is_js_request_builtin(field: &str) -> bool {
    JS_REQUEST_BUILTIN_FIELDS.contains(&field)
}

/// Walk up to the enclosing function and check that *root* is one of its
/// parameters. JS has no types, so we rely on the parameter name shape
/// (e.g. `(req, res, next)` Express handlers, `async (ctx, next)` Koa).
fn js_root_is_request_param(node: tree_sitter::Node, source: &str, root: &str) -> bool {
    if !is_js_request_param_name(root) {
        return false;
    }
    let mut cur = node;
    while let Some(parent) = cur.up() {
        let kind = parent.kind();
        if matches!(
            kind,
            "function_declaration"
                | "function_expression"
                | "arrow_function"
                | "method_definition"
                | "function"
        ) {
            if let Some(params) = parent.child_by_field_name("parameters") {
                let mut walker = params.walk();
                for child in params.named_children(&mut walker) {
                    let pname = match child.kind() {
                        "identifier" => node_text(child, source).to_string(),
                        "required_parameter" | "optional_parameter" | "rest_pattern" => {
                            // Recurse one level to find the identifier.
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

/// Resolve a member_expression chain into (root_identifier, intermediate_field_or_empty, leaf_field).
/// Examples:
///   `req.user`           → ("req",  "",      "user")
///   `ctx.state.tenantId` → ("ctx",  "state", "tenantId")
fn js_split_member(node: tree_sitter::Node, source: &str) -> Option<(String, String, String)> {
    if node.kind() != "member_expression" {
        return None;
    }
    let object = node.child_by_field_name("object")?;
    let prop = node.child_by_field_name("property")?;
    let leaf = node_text(prop, source).to_string();

    if object.kind() == "member_expression" {
        let inner_obj = object.child_by_field_name("object")?;
        let inner_prop = object.child_by_field_name("property")?;
        if inner_obj.kind() == "identifier" {
            return Some((
                node_text(inner_obj, source).to_string(),
                node_text(inner_prop, source).to_string(),
                leaf,
            ));
        }
    }
    if object.kind() == "identifier" {
        return Some((node_text(object, source).to_string(), String::new(), leaf));
    }
    None
}

/// The signals every JavaScript state-flow point carries: no types to read,
/// a literal key, found by the evidence strategy.
fn js_evidence_signals() -> StateFlowSignals {
    StateFlowSignals {
        has_explicit_type: false,
        key_is_string_literal: true,
        inside_typed_framework: false,
        matched_to_counterpart: false,
        escapes_via_any_cast: false,
        strategy: StateFlowStrategy::Evidence,
        match_tier: MatchTier::None,
    }
}

/// Qualified name of the function enclosing `node`, or `<file>::<module>` for
/// code at module level.
fn js_enclosing_fn(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    anonymous: &HashMap<(usize, usize), String>,
) -> String {
    super::find_enclosing_function_qualified_through(
        node,
        (source, file_path),
        (CALLABLE_KINDS, "name", SCOPE_KINDS),
        anonymous,
    )
    .unwrap_or_else(|| format!("{}::<module>", file_path))
}

/// Extract per-function body features for a JS/TS function/method body.
///
/// The tree-sitter-javascript and tree-sitter-typescript grammars
/// share the same kind names for everything we touch here, so this is
/// reused by `parser::typescript`.
pub(crate) fn extract_js_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    let body = match func_node.child_by_field_name("body") {
        Some(b) => b,
        None => return BodyFeatures::default(),
    };
    let mut collector = JsBodyCollector {
        func_name,
        source,
        features: BodyFeatures {
            // `async function foo()`, `async () =>`, `async method() {}` —
            // tree-sitter-javascript exposes the `async` keyword as a child of
            // `function_declaration` / `function_expression` / `arrow_function`
            // / `method_definition`.
            is_async: func_node
                .children(&mut func_node.walk())
                .any(|c| c.kind() == "async"),
            ..Default::default()
        },
        defs: HashMap::new(),
        def_sources: HashMap::new(),
        uses: HashMap::new(),
    };

    // Prune nested NAMED callables (their features belong to them); anonymous
    // function expressions / arrows stay attributed to the parent.
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "function_declaration"
                    | "generator_function_declaration"
                    | "method_definition"
                    | "class_declaration"
            )
        },
        &mut |n| collector.visit(n),
    );

    let JsBodyCollector {
        mut features,
        defs,
        def_sources,
        uses,
        ..
    } = collector;
    features.use_def_chains = finish_js_use_def_chains(defs, uses, def_sources);

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses =
        crate::parser::parameter_use_lines(body, source, &extract_js_parameters(func_node, source));

    features
}

/// What [`extract_js_body_features`] accumulates while it visits one body.
struct JsBodyCollector<'s> {
    /// Name of the function being measured, to recognise a call to itself.
    func_name: &'s str,
    /// The file's source text.
    source: &'s str,
    /// Every feature except the use-def chains, which are built from the
    /// three maps below once the walk is over.
    features: BodyFeatures,
    /// §M2 — use-def chains. Keyed by identifier text. Populated from
    /// `variable_declarator` (`var/let/const X = …`) and
    /// `assignment_expression` targets; plain identifiers anywhere
    /// in the body count as uses when a def exists.
    defs: HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: HashMap<String, Vec<String>>,
    /// Lines reading each defined name, keyed like `defs`.
    uses: HashMap<String, Vec<u32>>,
}

impl JsBodyCollector<'_> {
    /// Per-node visitor: loops here, then the expression facts, then the
    /// use-def facts. Each node kind belongs to exactly one of the three.
    fn visit(&mut self, n: tree_sitter::Node) {
        let kind = n.kind();
        if JS_LOOP_KINDS.contains(&kind) {
            self.features.loop_count += 1;
            self.features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
            return;
        }
        self.visit_expression(n, kind);
        self.visit_use_def(n, kind);
    }

    /// Comparisons, regexes, calls and swallowed exceptions.
    fn visit_expression(&mut self, n: tree_sitter::Node, kind: &str) {
        match kind {
            "binary_expression" => self.record_comparison(n),
            "regex" => self.record_regex_literal(n),
            "template_string" => self.record_template_regex(n),
            "new_expression" => self.record_new_expression(n),
            "call_expression" => self.record_call(n),
            "catch_clause" => self.record_catch(n),
            _ => {}
        }
    }

    /// §M2 — JS/TS use-def extraction: definitions and the reads of them.
    fn visit_use_def(&mut self, n: tree_sitter::Node, kind: &str) {
        match kind {
            "variable_declarator" => {
                define_js_declarator(n, self.source, &mut self.defs, &mut self.def_sources)
            }
            "assignment_expression" => self.record_assignment_def(n),
            "identifier" => self.record_identifier_use(n),
            // §M8 — JS/TS `member_expression` use tracking.
            "member_expression" => self.record_member_use(n),
            _ => {}
        }
    }

    /// Count a comparison of a name to a number.
    fn record_comparison(&mut self, n: tree_sitter::Node) {
        if is_js_numeric_comparison(n) {
            self.features.numeric_comparisons += 1;
        }
    }

    /// Count a `catch` that lets the failure disappear.
    fn record_catch(&mut self, n: tree_sitter::Node) {
        if is_js_swallowed_handler(n, self.source) {
            self.features.swallowed_exceptions += 1;
        }
    }

    /// A regex literal — tree-sitter-javascript: fields `pattern` + `flags`.
    fn record_regex_literal(&mut self, n: tree_sitter::Node) {
        let pattern = n
            .child_by_field_name("pattern")
            .map(|p| node_text(p, self.source).to_string())
            .unwrap_or_default();
        let flags = n
            .child_by_field_name("flags")
            .map(|f| node_text(f, self.source).to_string())
            .unwrap_or_default();
        self.features.regex_literals.push(RegexLiteral {
            pattern: cap200(&pattern),
            flags,
            line: n.start_position().row as u32 + 1,
            origin: RegexOrigin::Literal,
        });
    }

    /// Capture only template literals that look like a regex pattern.
    /// Cheap heuristic — same intent as a downstream REDOS scanner.
    fn record_template_regex(&mut self, n: tree_sitter::Node) {
        let raw = node_text(n, self.source);
        let stripped = strip_backticks(raw);
        if looks_like_regex(stripped) {
            self.features.regex_literals.push(RegexLiteral {
                pattern: cap200(stripped),
                flags: String::new(),
                line: n.start_position().row as u32 + 1,
                origin: RegexOrigin::Literal,
            });
        }
    }

    /// `new X(args)`: a `new RegExp(…)` pattern, and the constructor call as
    /// an argument flow.
    fn record_new_expression(&mut self, n: tree_sitter::Node) {
        let source = self.source;
        let ctor = n
            .child_by_field_name("constructor")
            .map(|c| node_text(c, source))
            .unwrap_or("");
        // `new RegExp("…", "g")` — capture the first string arg.
        if ctor == "RegExp" {
            if let Some((pat, flags)) = n
                .child_by_field_name("arguments")
                .and_then(|args| first_two_string_args(args, source))
            {
                self.features.regex_literals.push(RegexLiteral {
                    pattern: cap200(&pat),
                    flags,
                    line: n.start_position().row as u32 + 1,
                    origin: RegexOrigin::NewRegexp,
                });
            }
        }
        // §M3.5 — `new X(args)` is an argument flow too. We prefix
        // the callee with `new ` so rules can distinguish constructor
        // invocations (`new Function`, `new RegExp`, `new Headers`)
        // from plain calls with the same tail name. Keeps
        // `_callee_tail` / `_callee_root` working on consumer side.
        if ctor.is_empty() {
            return;
        }
        if let Some(args) = n.child_by_field_name("arguments") {
            let callee_with_new = format!("new {}", ctor);
            let flow = extract_js_arg_flow(&callee_with_new, n, args, source);
            self.features.argument_flows.push(flow);
        }
    }

    /// A call: self-recursion, and its argument flow.
    fn record_call(&mut self, n: tree_sitter::Node) {
        let Some(callee) = n.child_by_field_name("function") else {
            return;
        };
        // Self-recursion: callee whose tail identifier matches our name.
        let text = node_text(callee, self.source);
        let tail = text.rsplit('.').next().unwrap_or(text);
        if tail == self.func_name {
            self.features.recursive = true;
        }
        // §M3 — argument flow.
        if let Some(args) = n.child_by_field_name("arguments") {
            let flow = extract_js_arg_flow(text, n, args, self.source);
            self.features.argument_flows.push(flow);
        }
    }

    /// An assignment defines its target: a plain name, or a dotted path.
    fn record_assignment_def(&mut self, n: tree_sitter::Node) {
        let Some(lhs) = n.child_by_field_name("left") else {
            return;
        };
        let def_line = n.start_position().row as u32 + 1;
        let sources = n
            .child_by_field_name("right")
            .map(|v| js_def_sources(v, self.source))
            .unwrap_or_default();
        match lhs.kind() {
            "identifier" => {
                let name = node_text(lhs, self.source).to_string();
                if is_js_identifier(&name) {
                    self.define(name, def_line, sources);
                }
            }
            // §M8 — `obj.x = value` / `this.state.user = x` etc.
            // record a def keyed on the dotted path. Covers the
            // class-field idiom (`this.x = req.body`) that §M2
            // explicitly skips.
            "member_expression" => {
                if let Some(path) = js_dotted_path(lhs, self.source) {
                    self.define(path, def_line, sources);
                }
            }
            _ => {}
        }
    }

    /// Record `name` as defined at `def_line`. The first definition wins, and
    /// only the first one's sources are kept.
    fn define(&mut self, name: String, def_line: u32, sources: Vec<String>) {
        if !self.defs.contains_key(&name) && !sources.is_empty() {
            self.def_sources.insert(name.clone(), sources);
        }
        self.defs.entry(name).or_insert(def_line);
    }

    /// A plain identifier read of a defined name.
    fn record_identifier_use(&mut self, n: tree_sitter::Node) {
        if js_identifier_is_not_a_read(n) {
            return;
        }
        let text = node_text(n, self.source).to_string();
        if !is_js_identifier(&text) {
            return;
        }
        if self.defs.contains_key(&text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text).or_default().push(line);
        }
    }

    /// A dotted-path read (`this.user`, `ctx.user`) of a defined path.
    fn record_member_use(&mut self, n: tree_sitter::Node) {
        if js_member_is_not_a_data_use(n) {
            return;
        }
        let Some(path) = js_dotted_path(n, self.source) else {
            return;
        };
        if self.defs.contains_key(&path) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(path).or_default().push(line);
        }
    }
}

/// `binary_expression` comparing a name to a number (`n > 3`, `x.len === 0`).
/// ts grammar: (binary_expression left right operator)
fn is_js_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        let kind = child.kind();
        match kind {
            "identifier" | "member_expression" => has_ident = true,
            "number" => has_num = true,
            _ => is_compare |= JS_COMPARISON_OPERATORS.contains(&kind),
        }
    }
    is_compare && has_ident && has_num
}

/// Whether an `identifier` node sits where it names something rather than
/// reads it, or where the enclosing `member_expression` accounts for it.
fn js_identifier_is_not_a_read(n: tree_sitter::Node) -> bool {
    let Some(parent) = n.up() else {
        return false;
    };
    let name_field = match parent.kind() {
        // LHS of a declarator or assignment is a def, not a use.
        "variable_declarator" => "name",
        "assignment_expression" => "left",
        // Skip function / method name declarations.
        "function_declaration"
        | "function_expression"
        | "method_definition"
        | "class_declaration" => "name",
        // §M8 — identifiers inside a `member_expression` are
        // handled by the enclosing `member_expression` use.
        "member_expression" => return true,
        _ => return false,
    };
    parent
        .child_by_field_name(name_field)
        .map(|t| t.id() == n.id())
        .unwrap_or(false)
}

/// Whether a `member_expression` is anything other than the one data read of
/// its full path.
fn js_member_is_not_a_data_use(n: tree_sitter::Node) -> bool {
    let Some(p) = n.up() else {
        return false;
    };
    match p.kind() {
        // Only process the outermost member_expression — `a.b.c`
        // yields both the inner and the outer; we want the full
        // path recorded once.
        "member_expression" => true,
        // Skip when the member_expression itself is the LHS of an
        // assignment — that's a def, already handled above.
        "assignment_expression" => p
            .child_by_field_name("left")
            .map(|l| l.id() == n.id())
            .unwrap_or(false),
        // Skip the callee position of a call / new expression —
        // `obj.method(args)` is a call site, not a data use.
        "call_expression" | "new_expression" => p
            .child_by_field_name("function")
            .or_else(|| p.child_by_field_name("constructor"))
            .map(|f| f.id() == n.id())
            .unwrap_or(false),
        _ => false,
    }
}

/// Record the names a `variable_declarator` defines, with what its value was
/// built from.
fn define_js_declarator(
    vd: tree_sitter::Node,
    source: &str,
    defs: &mut HashMap<String, u32>,
    def_sources: &mut HashMap<String, Vec<String>>,
) {
    let Some(name_node) = vd.child_by_field_name("name") else {
        return;
    };
    let def_line = vd.start_position().row as u32 + 1;
    let sources = vd
        .child_by_field_name("value")
        .map(|v| js_def_sources(v, source))
        .unwrap_or_default();
    crate::parser::define_with_sources(defs, def_sources, sources, |found| {
        collect_js_declarator_targets(name_node, source, def_line, found);
    });
}

/// Finalise chains: one per definition, its read lines sorted and
/// deduplicated, ordered by definition line then name.
fn finish_js_use_def_chains(
    defs: HashMap<String, u32>,
    mut uses: HashMap<String, Vec<u32>>,
    mut def_sources: HashMap<String, Vec<String>>,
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

/// Handle destructuring patterns on the LHS of `var/let/const X = …`.
/// Pattern nodes in tree-sitter-javascript: `object_pattern`,
/// `array_pattern`, `shorthand_property_identifier_pattern`.
fn collect_js_declarator_targets(
    node: tree_sitter::Node,
    source: &str,
    def_line: u32,
    defs: &mut HashMap<String, u32>,
) {
    // Explicit stack — deeply-nested destructuring (`{a:{b:{c}}}`, nested array
    // patterns) would otherwise recurse per level and overflow the worker stack.
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                let name = node_text(n, source).to_string();
                if is_js_identifier(&name) {
                    defs.entry(name).or_insert(def_line);
                }
            }
            "object_pattern" | "array_pattern" | "pair_pattern" | "rest_pattern" => {
                let mut cur = n.walk();
                for child in n.children(&mut cur) {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
}

/// §M5 — the JavaScript/TypeScript binding of
/// [`crate::parser::contained_with_paths`].
fn js_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_js_contained_identifiers,
        js_dotted_path,
        &["member_expression"],
    )
}

/// §M8 — build a dotted path from a JS/TS `member_expression` chain.
/// `this.state.user` → `"this.state.user"`. Returns `None` when the
/// base is not a plain identifier (computed-member-access `obj[k]`,
/// call results, etc. have no stable name).
pub(crate) fn js_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent down the `object` chain — a long `a.b.c.d…`
    // member_expression chain would otherwise recurse per segment and overflow.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" | "this" | "super" => {
                parts.push(node_text(cur, source));
                break;
            }
            "member_expression" => {
                let prop = cur.child_by_field_name("property")?;
                // Skip computed-member access: `obj[x]` — tree-sitter marks the
                // `[...]` branch differently. Only handle plain property names.
                if prop.kind() != "property_identifier" && prop.kind() != "identifier" {
                    return None;
                }
                let prop_name = node_text(prop, source);
                if !is_js_identifier(prop_name) {
                    return None;
                }
                parts.push(prop_name);
                cur = cur.child_by_field_name("object")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// Whether `s` is a name JavaScript accepts: a letter, `_` or `$`, then
/// letters, digits, `_` or `$`.
fn is_js_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// §M3 — extract an `ArgumentFlow` from a JS/TS `call_expression` or
/// `new_expression` arguments node.
///
/// §M4 — for every non-identifier positional arg, walks the sub-tree
/// and records every identifier reached (template-literal
/// substitutions, string concat operands, nested member access /
/// call arguments).
fn extract_js_arg_flow(
    callee_text: &str,
    call_node: tree_sitter::Node,
    args_node: tree_sitter::Node,
    source: &str,
) -> crate::models::ArgumentFlow {
    use crate::models::ArgumentFlow;
    use std::collections::BTreeMap;

    let mut positional: Vec<Option<String>> = Vec::new();
    let mut positional_contained: Vec<Vec<String>> = Vec::new();
    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        let (direct, contained) = match child.kind() {
            "(" | ")" | "," => continue,
            "identifier" => js_identifier_argument(child, source),
            // Call-site spread: `foo(...args)`. The grammar wraps the
            // spread in a `spread_element` whose child is the
            // expression being spread. When that expression is a bare
            // identifier (the common case), surface it as a *direct*
            // positional so §M9 promotions and taint-reach see it as
            // an ordinary argument rather than a contained expression.
            "spread_element" => match js_spread_identifier(child, source) {
                Some(name) => (Some(name.clone()), vec![name]),
                None => (None, js_sorted_contained_identifiers(child, source)),
            },
            _ => (None, js_sorted_contained_identifiers(child, source)),
        };
        positional.push(direct);
        positional_contained.push(contained);
    }

    ArgumentFlow {
        callee: callee_text.to_string(),
        line: call_node.start_position().row as u32 + 1,
        positional,
        positional_contained,
        // JS has no keyword args at the language level (options-object
        // idiom is indistinguishable from a positional object literal).
        keyword: BTreeMap::new(),
    }
}

/// A bare identifier argument: the direct positional name and its one
/// contained identifier, or nothing when it is not a valid name.
fn js_identifier_argument(child: tree_sitter::Node, source: &str) -> (Option<String>, Vec<String>) {
    let name = node_text(child, source).to_string();
    if is_js_identifier(&name) {
        (Some(name.clone()), vec![name])
    } else {
        (None, Vec::new())
    }
}

/// The identifier spread by `...args`, when the first identifier child of the
/// `spread_element` is a valid name.
fn js_spread_identifier(spread: tree_sitter::Node, source: &str) -> Option<String> {
    let mut sc = spread.walk();
    for sub in spread.children(&mut sc) {
        if sub.kind() == "identifier" {
            let t = node_text(sub, source).to_string();
            if is_js_identifier(&t) {
                return Some(t);
            }
            break;
        }
    }
    None
}

/// Every identifier inside an argument expression, sorted and deduplicated.
fn js_sorted_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut idents = collect_js_contained_identifiers(node, source);
    idents.sort();
    idents.dedup();
    idents
}

/// §M4 — walk a JS/TS argument sub-tree and return every identifier
/// found. Skips callee-name positions in nested calls and attribute
/// tails (`obj.x` contributes `obj`, not `x`).
fn collect_js_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            let pk = parent.kind();
            // Skip callee name in nested `call_expression` / `new_expression`.
            if matches!(pk, "call_expression" | "new_expression")
                && parent
                    .child_by_field_name("function")
                    .or_else(|| parent.child_by_field_name("constructor"))
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            // Skip member access tail — `obj.x` contributes `obj`, not `x`.
            if matches!(pk, "member_expression")
                && parent
                    .child_by_field_name("property")
                    .map(|p| p.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
        }
        let text = node_text(n, source).to_string();
        if is_js_identifier(&text) {
            out.push(text);
        }
    });
    out
}

/// The declared parameters of a JavaScript/TypeScript function, in source order.
///
/// `extract_js_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_js_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut params: Vec<String> = Vec::new();
    // Arrow functions with a single plain-ident parameter have the ident
    // directly as `parameter`, not wrapped in `formal_parameters`.
    if let Some(single) = func_node.child_by_field_name("parameter") {
        if single.kind() == "identifier" {
            let name = node_text(single, source).to_string();
            if is_js_identifier(&name) {
                params.push(name);
            }
        }
    }
    if let Some(params_node) = func_node.child_by_field_name("parameters") {
        let mut cur = params_node.walk();
        for child in params_node.children(&mut cur) {
            if let Some(name) = js_parameter_slot(child, source) {
                params.push(name);
            }
        }
    }
    params
}

/// The name one child of `formal_parameters` contributes to the parameter
/// list. `Some("")` for a slot with no single name (a destructured pattern),
/// so the indices after it stay right; `None` for punctuation, anything that
/// is not a parameter, and an identifier JavaScript would not accept.
fn js_parameter_slot(child: tree_sitter::Node, source: &str) -> Option<String> {
    match child.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            let n = node_text(child, source).to_string();
            if is_js_identifier(&n) {
                Some(n)
            } else {
                None
            }
        }
        "required_parameter" | "optional_parameter" => Some(js_typed_parameter_name(child, source)),
        // `...args` occupies a slot AND has a name. Pushing an
        // empty one keeps the indices right but makes a function
        // that hands its rest parameter straight back invisible —
        // and that is a pass-through like any other.
        "rest_pattern" | "rest_parameter" => Some(js_rest_name(child, source).unwrap_or_default()),
        "assignment_pattern" => Some(js_default_parameter_name(child, source)),
        "object_pattern" | "array_pattern" => Some(String::new()),
        _ => None,
    }
}

/// Name of a TypeScript `required_parameter` / `optional_parameter`, or `""`.
fn js_typed_parameter_name(child: tree_sitter::Node, source: &str) -> String {
    // TS grammar: (required_parameter pattern type? value?)
    let Some(p) = child
        .child_by_field_name("pattern")
        .or_else(|| child.child_by_field_name("name"))
    else {
        return String::new();
    };
    if p.kind() == "identifier" {
        let n = node_text(p, source).to_string();
        if is_js_identifier(&n) {
            return n;
        }
    }
    // TypeScript wraps `...rest: T[]` as a required_parameter
    // whose pattern is a rest_pattern, where JavaScript emits
    // the rest_pattern directly. Looking only for a plain
    // identifier lost the name on the TS side alone: the same
    // function read `['a', 'b', 'rest']` as .js and
    // `['a', 'b', '']` as .ts.
    if p.kind() == "rest_pattern" {
        if let Some(n) = js_rest_name(p, source) {
            return n;
        }
    }
    String::new()
}

/// The name bound by a rest pattern (`...rest`), when it is a valid identifier.
fn js_rest_name(rest: tree_sitter::Node, source: &str) -> Option<String> {
    let mut c = rest.walk();
    let name = rest
        .children(&mut c)
        .find(|n| n.kind() == "identifier")
        .map(|n| node_text(n, source).to_string())
        .filter(|n| is_js_identifier(n));
    name
}

/// Name of a parameter with a default value (`b = 3`), or `""` when its left
/// side is not a plain identifier.
fn js_default_parameter_name(child: tree_sitter::Node, source: &str) -> String {
    if let Some(l) = child.child_by_field_name("left") {
        if l.kind() == "identifier" {
            let n = node_text(l, source).to_string();
            if is_js_identifier(&n) {
                return n;
            }
        }
    }
    String::new()
}

/// §M5 — JS/TS: detect when a function returns one of its parameters.
///
/// Walks `formal_parameters` (or the arrow-function `parameter` when the
/// arrow has only one ident arg like `x => x`) to collect the parameter
/// names in order, then scans `return_statement` nodes in the body.
///
/// Returns the index of every parameter that a reachable `return` in the
/// outer function hands back as a bare identifier. Shared by JS and TS
/// (the grammars align on `formal_parameters` / `return_statement`).
pub(crate) fn extract_js_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_js_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let Some(body) = func_node.child_by_field_name("body") else {
        return Vec::new();
    };

    // BTreeSet → sorted + deduplicated set of EVERY directly-returned param index.
    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

    // Arrow function with expression body: `x => x` — body IS the expression.
    if body.kind() == "identifier" {
        let text = node_text(body, source);
        if let Some(idx) = params.iter().position(|p| p == text) {
            matched.insert(idx as u32);
        }
    }

    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "function_declaration"
                    | "generator_function_declaration"
                    | "method_definition"
                    | "class_declaration"
            )
        },
        &mut |n| {
            let Some(value) = js_returned_identifier(n, body) else {
                return;
            };
            let text = node_text(value, source);
            if let Some(idx) = params.iter().position(|p| p == text) {
                matched.insert(idx as u32);
            }
        },
    );
    matched.into_iter().collect()
}

/// The bare identifier `n` returns, when `n` is a `return_statement` of the
/// function whose body is `body` itself — not of a callable nested in it.
fn js_returned_identifier<'t>(
    n: tree_sitter::Node<'t>,
    body: tree_sitter::Node<'t>,
) -> Option<tree_sitter::Node<'t>> {
    if n.kind() != "return_statement" || js_is_inside_nested_callable(n, body) {
        return None;
    }
    let mut cur = n.walk();
    let value = n
        .children(&mut cur)
        .find(|child| !matches!(child.kind(), "return" | ";" | "comment"))?;
    if value.kind() != "identifier" {
        return None;
    }
    Some(value)
}

/// Whether a function / arrow / method sits between `n` and `body`: its
/// returns are that nested callable's, not the outer function's.
fn js_is_inside_nested_callable(n: tree_sitter::Node, body: tree_sitter::Node) -> bool {
    // Skip nested function / arrow / method bodies.
    let mut parent = n.up();
    while let Some(p) = parent {
        if p.id() == body.id() {
            break;
        }
        if matches!(
            p.kind(),
            "function_declaration"
                | "function_expression"
                | "arrow_function"
                | "method_definition"
                | "function"
                | "generator_function"
                | "generator_function_declaration"
        ) {
            return true;
        }
        parent = p.up();
    }
    false
}

/// The first two string or template arguments of a call, unquoted: the
/// pattern and the flags of `new RegExp("…", "g")`. Flags are `""` when only
/// one string is passed.
fn first_two_string_args(args_node: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    let mut found: Vec<String> = Vec::new();
    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        if child.kind() == "string" || child.kind() == "template_string" {
            let raw = node_text(child, source);
            let stripped = match child.kind() {
                "template_string" => strip_backticks(raw).to_string(),
                _ => strip_quotes(raw).to_string(),
            };
            found.push(stripped);
            if found.len() == 2 {
                break;
            }
        }
    }
    if found.is_empty() {
        return None;
    }
    let pat = found.remove(0);
    let flags = if found.is_empty() {
        String::new()
    } else {
        found.remove(0)
    };
    Some((pat, flags))
}

/// The inside of a template literal `` `…` ``; anything not wrapped in a
/// backtick at both ends comes back whole.
fn strip_backticks(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'`' && bytes[bytes.len() - 1] == b'`' {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// The inside of a `"…"` or `'…'` string; anything not wrapped in the same
/// quote at both ends comes back whole.
fn strip_quotes(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'"' || bytes[0] == b'\'')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// A regex pattern cut to 200 characters, so one generated pattern cannot
/// bloat the report.
fn cap200(s: &str) -> String {
    super::truncate_chars(s, 200)
}

/// Cheap regex-shape heuristic for template literals: must contain at
/// least one tell-tale regex token, otherwise prose / HTML / log lines.
fn looks_like_regex(body: &str) -> bool {
    body.contains("[^")
        || body.contains("(?")
        || body.contains(".*")
        || body.contains(".+")
        || body.contains("\\d")
        || body.contains("\\s")
        || body.contains("\\w")
        || body.ends_with("?")
        || body.ends_with("+")
        || body.ends_with("*")
}

/// Whether a `catch` clause lets the failure disappear: an empty body (comments
/// aside), or a single bare `return` / `return null|undefined|false`.
fn is_js_swallowed_handler(catch_node: tree_sitter::Node, source: &str) -> bool {
    // catch_clause has a body field of kind "statement_block"
    let body = match catch_node.child_by_field_name("body") {
        Some(b) => b,
        None => return false,
    };
    let mut stmts: Vec<tree_sitter::Node> = Vec::new();
    let mut cur = body.walk();
    for child in body.children(&mut cur) {
        match child.kind() {
            "{" | "}" | "comment" => {}
            _ => stmts.push(child),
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
        node_text(only, source).trim().trim_end_matches(';'),
        "return" | "return null" | "return undefined" | "return false"
    )
}

/// Field names for a JS `class_declaration`/`class` node. Walks the class body
/// for `field_definition` members and collects each `property_identifier` name.
/// Stored in the class entity's `metadata["fields"]`.
fn js_class_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() != "field_definition" {
            continue;
        }
        // The member name is the `property` field (a property_identifier).
        let nn = child
            .child_by_field_name("property")
            .filter(|n| n.kind() == "property_identifier");
        if let Some(nn) = nn {
            out.push(serde_json::Value::String(node_text(nn, source).to_string()));
        }
    }
    out
}

/// Single-pass composite extraction: entities, imports and call edges from ONE
/// tree traversal instead of three, then the route-registration post-pass once.
/// Each fact family keeps its per-node visitor (shared with the focused
/// `extract_*` functions) — only the number of traversals changes.
pub fn extract_core_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    dependencies: &mut Vec<Dependency>,
    call_edges: Option<&mut Vec<CallEdge>>,
) {
    // Two closures rather than a per-node branch: when the plan does not
    // read call edges, the call visitor is not dispatched at all.
    match call_edges {
        Some(calls) => {
            // Inline-route identity map FIRST, so calls inside an inline
            // callback attribute to the same `<route_handler#N>` the entity
            // pass will emit.
            let anonymous = anonymous_callables(tree.root_node(), source, file_path);
            walk_tree(tree.root_node(), &mut |node| {
                entity_node(node, source, file_path, entities);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
                call_node(node, source, file_path, calls, &anonymous.names);
            });
            push_closures(&anonymous, source, file_path, entities);
        }
        None => {
            walk_tree(tree.root_node(), &mut |node| {
                entity_node(node, source, file_path, entities);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
            });
            let anonymous = anonymous_callables(tree.root_node(), source, file_path);
            push_closures(&anonymous, source, file_path, entities);
        }
    }
    // Link Express/Fastify/Koa-style route registrations to their handlers.
    apply_route_registrations(tree.root_node(), source, file_path, entities);
}

/// Emit the `extends` edge of every class: `class Sub extends Base` is an
/// edge from `Sub` to `Base`, and `extends React.Component` to
/// `React.Component`, as written. JavaScript had none, so a subclass was
/// invisible to everything that walks inheritance.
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

/// Per-node visitor behind [`extract_inheritance`], also dispatched by the
/// single-pass [`extract_core_facts`] traversal.
pub(crate) fn inheritance_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    if !matches!(node.kind(), "class_declaration" | "class") {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let mut cursor = node.walk();
    let Some(heritage) = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "class_heritage")
    else {
        return;
    };
    // The base is an EXPRESSION: a name or a member path is a class this
    // tree or a package may declare; a call (`mixin(Base)`) names none.
    let Some(base) = heritage
        .named_child(0)
        .filter(|b| matches!(b.kind(), "identifier" | "member_expression"))
    else {
        return;
    };
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    dependencies.push(Dependency::declared(
        qualified_name(file_path, scope.as_deref(), node_text(name_node, source)),
        node_text(base, source).to_string(),
        DependencyType::Extends,
        DependencyStrength::Strong,
    ));
}

/// Extract function and class definitions from a JavaScript parse tree.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        entity_node(node, source, file_path, entities);
    });
    let anonymous = anonymous_callables(tree.root_node(), source, file_path);
    push_closures(&anonymous, source, file_path, entities);

    // Link Express/Fastify/Koa-style route registrations to their handlers.
    apply_route_registrations(tree.root_node(), source, file_path, entities);
}

/// Per-node visitor behind [`extract_entities`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            push_named_callable(node, EntityKind::Function, source, file_path, entities)
        }
        "class_declaration" | "class" => push_js_class(node, source, file_path, entities),
        "method_definition" => {
            push_named_callable(node, EntityKind::Method, source, file_path, entities)
        }
        // Arrow functions assigned to variables: `const foo = () => {}`
        // A CALLABLE BOUND TO A PROPERTY IS A CALLABLE. `handler: (v) => …` in
        // an object literal and `onClick = () => …` on a class are the ordinary
        // shapes in this language, and both were already NAMED — call
        // attribution files their calls under `file::Outer::handler`. Only the
        // entity was missing, so those names joined to nothing: no metric, no
        // hotspot, and a caller the graph could not resolve. 42 edges in one
        // real tree.
        //
        // `variable_declarator` is skipped because the declaration arm below
        // already emits it, at the declaration's own line.
        "arrow_function" | "function" | "function_expression" | "generator_function" => {
            push_expression_callable(node, source, file_path, entities)
        }
        "lexical_declaration" | "variable_declaration" => {
            push_declared_callables(node, source, file_path, entities)
        }
        // A HANDLER A FACTORY MADE, set on a function at module level:
        // `toast.error = createHandler('error')`. What `toast.error(…)` runs is
        // declared there, which is what the checker names; read as no
        // declaration at all, every such call was left unplaced.
        "call_expression" if a_factory_set_on_a_module_name(node) => {
            push_expression_callable(node, source, file_path, entities)
        }
        _ => {}
    }
}

/// `toast.error = createHandler('error');` written as a statement of the
/// module: a call whose value a property of a module-level name receives.
fn a_factory_set_on_a_module_name(node: tree_sitter::Node) -> bool {
    let Some(assignment) = node.up().filter(|p| p.kind() == "assignment_expression") else {
        return false;
    };
    let on_a_name = assignment
        .child_by_field_name("left")
        .filter(|left| left.kind() == "member_expression")
        .and_then(|left| left.child_by_field_name("object"))
        .is_some_and(|object| object.kind() == "identifier");
    let at_module_level = assignment
        .up()
        .filter(|statement| statement.kind() == "expression_statement")
        .and_then(|statement| statement.up())
        .is_some_and(|scope| scope.kind() == "program");
    on_a_name && at_module_level
}

/// A callable entity. `decl` gives the position, snippet and enclosing scope;
/// `callable` gives the body features, parameters and returned arguments.
/// They differ for `const f = () => …`, where the declaration is the entity
/// and the arrow is the code.
pub(crate) fn js_callable_entity(
    decl: tree_sitter::Node,
    callable: tree_sitter::Node,
    name: String,
    entity_type: EntityKind,
    source: &str,
    file_path: &str,
) -> Entity {
    let scope = find_enclosing_scope(decl, source, SCOPE_KINDS);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    let body_features = Some(extract_js_body_features(callable, &name, source));
    let returns_args = extract_js_returns_args(callable, source);
    let parameters = extract_js_parameters(callable, source);
    let mut metadata: crate::models::Metadata = Default::default();
    if let Some(binding) = how_this_is_bound(callable) {
        metadata.insert(binding.to_string(), serde_json::Value::Bool(true));
    }
    Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: decl.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(decl)),
        source_snippet: super::node_snippet(decl, source),
        content_digest: super::node_digest(decl, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata,
        body_features,
        entry_point: None,
        parameters,
        returns_args,
    }
}

/// How a named callable's `this` is bound, where no class binds it: the
/// metadata key that says so, `literal_this` or `own_this`.
///
/// A MEMBER OF AN OBJECT LITERAL, `{ a() {} }` or `{ b: function () {} }`,
/// is called as `api.a()`: its `this` is the literal. A `function` declared
/// or bound to a `var` inside a function — express's `function onerror(err)`
/// in `sendfile`, `lib/response.js` — is called bare, and its `this` is
/// nobody's. In a class
/// method, `this.k()` in either was bound to the class's `k`. An arrow, a
/// class's method or field, and a function a property is set to keep the
/// `this` they had.
fn how_this_is_bound(callable: tree_sitter::Node) -> Option<&'static str> {
    let parent = callable.up()?;
    match callable.kind() {
        "method_definition" => (parent.kind() == "object").then_some("literal_this"),
        "function_declaration" | "generator_function_declaration" => {
            inside_a_callable(callable).then_some("own_this")
        }
        "function" | "function_expression" | "generator_function" => match parent.kind() {
            "pair" => Some("literal_this"),
            "variable_declarator" => Some("own_this"),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a declaration is written in a function's body, rather than at
/// the top of a module or in a class body.
fn inside_a_callable(node: tree_sitter::Node) -> bool {
    std::iter::successors(node.up(), |n| n.up())
        .find(|n| {
            CALLABLE_KINDS.contains(&n.kind()) || matches!(n.kind(), "class_body" | "program")
        })
        .is_some_and(|n| CALLABLE_KINDS.contains(&n.kind()))
}

/// A type entity (class, interface, enum, type alias): no body features, no
/// parameters, and whatever `metadata` the language extractor read off it.
pub(crate) fn js_type_entity(
    node: tree_sitter::Node,
    name: String,
    entity_type: EntityKind,
    metadata: std::collections::BTreeMap<String, serde_json::Value>,
    source: &str,
    file_path: &str,
) -> Entity {
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: metadata.into(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    }
}

/// The entity of a function declaration or method, read off its `name` field.
/// `None` for an unnamed one.
pub(crate) fn named_callable_entity(
    node: tree_sitter::Node,
    entity_type: EntityKind,
    source: &str,
    file_path: &str,
) -> Option<Entity> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    Some(js_callable_entity(
        node,
        node,
        name,
        entity_type,
        source,
        file_path,
    ))
}

/// Push the entity of a named function declaration or method.
fn push_named_callable(
    node: tree_sitter::Node,
    entity_type: EntityKind,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    if let Some(entity) = named_callable_entity(node, entity_type, source, file_path) {
        entities.push(entity);
    }
}

/// Push a JavaScript class, with its field names in `metadata["fields"]`.
fn push_js_class(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    let fields = js_class_fields(node, source);
    if !fields.is_empty() {
        metadata.insert("fields".to_string(), serde_json::Value::Array(fields));
    }
    entities.push(js_type_entity(
        node,
        name,
        EntityKind::Class,
        metadata,
        source,
        file_path,
    ));
}

/// Push a function or arrow expression that takes its name from the property
/// or field it is bound to. One bound by a `variable_declarator` is left to
/// [`push_declared_callables`].
fn push_expression_callable(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let bound_elsewhere = node.up().is_some_and(|p| p.kind() == "variable_declarator");
    if bound_elsewhere {
        return;
    }
    if let Some(name) = super::expression_callable_name(node, source) {
        let name = name.to_string();
        entities.push(js_callable_entity(
            node,
            node,
            name,
            kind_of_expression_callable(node),
            source,
            file_path,
        ));
    }
}

/// A callable BOUND TO A PROPERTY is a member, and a member needs a receiver.
///
/// `this.updater = (n) => …`, `{delay: () => 0}` and `class C { onClick = …
/// }` are all reached as `x.name(…)` and never as a bare `name(…)`. Reported
/// as plain functions, they were the declaration a bare call of that name in
/// the same file bound to: on excalidraw, a constructor parameter called
/// `updater(…)` resolved to the arrow the constructor assigns to
/// `this.updater`, which is the call that does not happen — and points at
/// itself.
fn kind_of_expression_callable(node: tree_sitter::Node) -> EntityKind {
    let Some(parent) = node.up() else {
        return EntityKind::Function;
    };
    let is_member = match parent.kind() {
        "pair" | "public_field_definition" | "field_definition" => true,
        "arguments" => super::a_field_wrapping(node).is_some(),
        "assignment_expression" => parent
            .child_by_field_name("left")
            .is_some_and(|left| left.kind() == "member_expression"),
        _ => false,
    };
    if is_member {
        EntityKind::Method
    } else {
        EntityKind::Function
    }
}

/// Push one function entity per `name = () => …` / `name = function …` in a
/// `const` / `let` / `var` declaration, positioned at the declaration.
fn push_declared_callables(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let Some(value) = child.child_by_field_name("value") else {
            continue;
        };
        if !declares_a_callable(node, value, source) {
            continue;
        }
        if let Some(name_node) = child.child_by_field_name("name") {
            let name = node_text(name_node, source).to_string();
            entities.push(js_callable_entity(
                node,
                value,
                name,
                EntityKind::Function,
                source,
                file_path,
            ));
        }
    }
}

/// Does this declarator's value make its name a declaration a call reaches?
fn declares_a_callable(node: tree_sitter::Node, value: tree_sitter::Node, source: &str) -> bool {
    // A NAME BOUND TO A CALL'S RESULT IS A DECLARATION A CALL CAN REACH.
    // `const ky = createInstance();` and `var express = require('..')` are
    // what every consumer of those two modules calls, and the compiler
    // names that line when asked. Module level only: a local inside a
    // function is not part of any module's surface, and ky declares one of
    // the same name three lines into `createInstance`.
    // NOT A `require`, THOUGH. `var express = require('..')` binds a name
    // to another module's export, and the declaration a call reaches is
    // that export and not this line — an entity here would shadow the
    // import rule and answer the wrong file.
    let from_a_call =
        value.kind() == "call_expression" && !names_require(value, source) && at_module_level(node);
    // AN EXPORTED NAME FOR ANOTHER VALUE'S MEMBER: `export const produce
    // = immer.produce`, `export let isArray = Array.isArray`. What a module
    // hands on under that name is that declaration, and a call through the
    // import reaches it.
    let exported_member = value.kind() == "member_expression"
        && at_module_level(node)
        && node.up().is_some_and(|p| p.kind() == "export_statement");
    // `function_expression` IS THE GRAMMAR'S `function`: express's `var app
    // = function(req, res, next) { app.handle(…) }` in `createApplication`
    // was the caller `createApplication::app` of its calls, and no entity.
    matches!(
        value.kind(),
        "arrow_function" | "function" | "function_expression" | "generator_function"
    ) || from_a_call
        || exported_member
}

/// Is the call a `require`?
fn names_require(value: tree_sitter::Node, source: &str) -> bool {
    value
        .child_by_field_name("function")
        .map(|function| node_text(function, source))
        .is_some_and(|written| written == "require")
}

/// Is this declaration written at the top of its module, rather than inside
/// something?
pub(crate) fn at_module_level(node: tree_sitter::Node) -> bool {
    let mut at = node.up();
    while let Some(current) = at {
        match current.kind() {
            "program" => return true,
            "export_statement" | "statement_block" if current.up().is_some() => {
                at = current.up();
            }
            _ => return false,
        }
    }
    false
}

/// HTTP methods a router/app exposes as registration verbs
/// (`router.get(...)`, `app.post(...)`, `fastify.delete(...)`, …). `all`
/// registers a handler for every method (Express). `use` is intentionally
/// excluded: it is generic middleware mounting and collides with unrelated
/// `.use()` idioms.
const ROUTE_VERBS: &[&str] = &[
    "get", "post", "put", "delete", "patch", "head", "options", "all",
];

/// Route registrations of a file: names of NAMED handlers referenced by a
/// registration, plus every INLINE callback node with its verb, in traversal
/// order. Single source of truth for the sequence numbering — both the entity
/// builder ([`apply_route_registrations`]) and the caller-attribution map
/// ([`inline_route_map`]) enumerate from HERE, so an inline handler's entity
/// and the calls inside it can never disagree on `<route_handler#N>`.
pub(crate) fn collect_route_registrations<'t>(
    root: tree_sitter::Node<'t>,
    source: &str,
) -> (
    std::collections::HashSet<String>,
    Vec<(tree_sitter::Node<'t>, String)>,
) {
    let mut handler_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut inline: Vec<(tree_sitter::Node<'t>, String)> = Vec::new();

    crate::parser::walk_tree_collect(root, &mut |node| {
        if node.kind() != "call_expression" {
            return;
        }
        let Some(callee) = node.child_by_field_name("function") else {
            return;
        };
        if callee.kind() != "member_expression" {
            return;
        }
        let Some(prop) = callee.child_by_field_name("property") else {
            return;
        };
        let verb = node_text(prop, source).to_ascii_lowercase();
        if !ROUTE_VERBS.contains(&verb.as_str()) {
            return;
        }
        let Some(args) = node.child_by_field_name("arguments") else {
            return;
        };
        let mut cursor = args.walk();
        let mut named = args.named_children(&mut cursor);
        // First argument must be the URL path literal for this to be a route.
        match named.next() {
            Some(first) if matches!(first.kind(), "string" | "template_string") => {}
            _ => return,
        }
        // Every remaining argument is a handler (Express allows a middleware
        // chain `app.get("/", mw1, mw2, final)` — each is HTTP-reachable).
        for arg in named {
            match arg.kind() {
                "identifier" => {
                    handler_names.insert(node_text(arg, source).to_string());
                }
                "arrow_function" | "function" | "function_expression" => {
                    inline.push((arg, verb.clone()));
                }
                _ => {}
            }
        }
    });
    (handler_names, inline)
}

/// The qualified name every consumer must use for the `seq`-th (1-based)
/// inline route callback of `file_path`.
pub(crate) fn inline_route_qualified(file_path: &str, seq: usize) -> String {
    format!("{file_path}::<route_handler#{seq}>")
}

/// Byte-range → qualified-name map of a file's inline route callbacks, for
/// caller attribution: a call lexically inside one of these callbacks (and
/// not inside a deeper NAMED function) belongs to the route-handler entity,
/// not to `<module>`.
pub(crate) fn inline_route_map(
    root: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> std::collections::HashMap<(usize, usize), String> {
    let (_, inline) = collect_route_registrations(root, source);
    inline
        .iter()
        .enumerate()
        .map(|(i, (node, _))| {
            (
                (node.start_byte(), node.end_byte()),
                inline_route_qualified(file_path, i + 1),
            )
        })
        .collect()
}

/// Express/Fastify/Koa route registration links a handler to a URL path
/// *outside* any function declaration — e.g. `app.post("/login", login)` or
/// `router.get("/", (req, res) => { … })`. Neither the handler's own snippet
/// nor its name necessarily signals HTTP-reachability, so the snippet-substring
/// classifier in `reachability.rs` misses these. This post-pass over the tree:
///
///   * marks a **named** handler argument's existing entity as an `HttpRoute`
///     entry point (`app.post("/login", login)` → the `login` function), and
///   * emits a fresh anonymous entity for an **inline** arrow/function callback
///     (`app.get("/", (req,res) => …)`) so reachability has a seed for it.
///
/// Precision lever: a call is treated as a route registration only when its
/// FIRST argument is a string/template literal (the URL path). That excludes
/// `map.get(key)`, `cache.get(loader)`, `promise.then(fn)` and similar
/// same-verb, non-routing calls. Any object receiver is accepted (`app`,
/// `router`, an aliased `const r = express.Router()`, `this.router`, …) — the
/// verb + string-path shape is the signal, not the receiver name.
pub(crate) fn apply_route_registrations(
    root: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let (handler_names, inline_nodes) = collect_route_registrations(root, source);
    let inline: Vec<Entity> = inline_nodes
        .iter()
        .enumerate()
        .map(|(i, (node, verb))| inline_route_handler_entity(*node, source, file_path, verb, i + 1))
        .collect();

    if handler_names.is_empty() && inline.is_empty() {
        return;
    }
    // Mark named handlers already extracted as ordinary functions/methods.
    for e in entities.iter_mut() {
        if e.entry_point.is_none()
            && matches!(e.entity_type, EntityKind::Function | EntityKind::Method)
            && handler_names.contains(&e.name)
        {
            e.entry_point = Some(EntryPointKind::HttpRoute);
        }
    }
    entities.extend(inline);
}

/// Build an `HttpRoute` entity for an inline route callback. The name is a
/// synthetic marker; the qualified name is made unique per file+sequence so two
/// inline handlers never collapse onto one key.
fn inline_route_handler_entity(
    callback: tree_sitter::Node,
    source: &str,
    file_path: &str,
    verb: &str,
    seq: usize,
) -> Entity {
    let name = format!("<route:{verb}>");
    let qualified_name = inline_route_qualified(file_path, seq);
    Entity {
        body_features: Some(extract_js_body_features(callback, &name, source)),
        parameters: extract_js_parameters(callback, source),
        returns_args: extract_js_returns_args(callback, source),
        name,
        qualified_name,
        entity_type: EntityKind::Function,
        file_path: file_path.to_string(),
        line_number: callback.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(callback)),
        source_snippet: super::node_snippet(callback, source),
        content_digest: super::node_digest(callback, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: Default::default(),
        entry_point: Some(EntryPointKind::HttpRoute),
    }
}

/// Extract import/require statements as dependency edges.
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

/// Per-node visitor behind [`extract_imports`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    import_node_loading_through(node, source, file_path, dependencies, &["require"]);
}

/// The import visitor both JavaScript and TypeScript run, parameterised by the
/// call names that load a module (`require(...)`; TypeScript adds a dynamic
/// `import(...)`). The rest was a byte-for-byte copy in `typescript.rs`; the
/// one difference lives in the caller's list, not in a second body.
pub(crate) fn import_node_loading_through(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
    loader_calls: &[&str],
) {
    match node.kind() {
        "import_statement" => {
            if let Some(source_node) = node.child_by_field_name("source") {
                let target = node_text(source_node, source)
                    .trim_matches('\'')
                    .trim_matches('"')
                    .to_string();
                dependencies.push(
                    Dependency::declared(
                        file_path.to_string(),
                        target,
                        DependencyType::Imports,
                        DependencyStrength::Strong,
                    )
                    .at_line(super::node_start_line(node)),
                );
            }
        }
        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                if loader_calls.contains(&node_text(func_node, source)) {
                    if let Some(args) = node.child_by_field_name("arguments") {
                        let mut cursor = args.walk();
                        for arg in args.children(&mut cursor) {
                            if arg.kind() == "string" {
                                let target = node_text(arg, source)
                                    .trim_matches('\'')
                                    .trim_matches('"')
                                    .to_string();
                                dependencies.push(
                                    Dependency::declared(
                                        file_path.to_string(),
                                        target,
                                        DependencyType::Imports,
                                        DependencyStrength::Strong,
                                    )
                                    .at_line(super::node_start_line(node)),
                                );
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Is `name` re-declared by a function enclosing `node`?
///
/// Only called for names that ARE module-level bindings, so the walk is paid
/// for by the handful of identifiers that could belong to a chain.
fn js_name_is_shadowed(node: tree_sitter::Node, name: &str, source: &str) -> bool {
    let fn_kinds = [
        "function_declaration",
        "function_expression",
        "function",
        "arrow_function",
        "method_definition",
        "generator_function_declaration",
    ];
    let mut cur = node.up();
    while let Some(p) = cur {
        if fn_kinds.contains(&p.kind()) && js_scope_declares(p, name, source) {
            return true;
        }
        cur = p.up();
    }
    false
}

/// Parameter names and local declarations made directly by `scope`.
///
/// Nested functions are pruned: what they declare is their own.
fn js_scope_declares(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    js_parameters_declare(scope, name, source) || js_body_declares(scope, name, source)
}

/// Whether `name` is one of the parameters of `scope`.
fn js_parameters_declare(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    // Every identifier in the parameter list is a parameter name — a type
    // annotation is a `type_annotation` node, not a bare identifier.
    if let Some(params) = scope.child_by_field_name("parameters") {
        let mut hit = false;
        walk_tree(params, &mut |n| {
            if n.kind() == "identifier" && node_text(n, source) == name {
                hit = true;
            }
        });
        if hit {
            return true;
        }
    }
    // An arrow function may take a single unparenthesised parameter.
    if let Some(param) = scope.child_by_field_name("parameter") {
        if node_text(param, source) == name {
            return true;
        }
    }
    false
}

/// Whether the body of `scope` declares `name` with `const` / `let` / `var`,
/// outside the functions nested in it.
fn js_body_declares(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    let Some(body) = scope.child_by_field_name("body") else {
        return false;
    };
    let mut hit = false;
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "function_declaration"
                    | "function_expression"
                    | "arrow_function"
                    | "method_definition"
            )
        },
        &mut |n| {
            if !matches!(n.kind(), "lexical_declaration" | "variable_declaration") {
                return;
            }
            let mut c = n.walk();
            for child in n.children(&mut c) {
                if child.kind() != "variable_declarator" {
                    continue;
                }
                if let Some(nm) = child.child_by_field_name("name") {
                    if nm.kind() == "identifier" && node_text(nm, source) == name {
                        hit = true;
                    }
                }
            }
        },
    );
    hit
}

/// §M7 — JS/TS: extract module-scope use-def chains.
///
/// Collects `const X = …` / `let X = …` / `var X = …` at program
/// scope (direct children of `program`) and every subsequent use of
/// those names anywhere in the tree (including inside nested
/// functions / classes / arrow bodies).
///
/// Shared by JS and TS — the two grammars agree on
/// `program` + `lexical_declaration` + `variable_declaration` +
/// `expression_statement` + `assignment_expression`.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let prog = tree.root_node();
    if prog.kind() != "program" {
        return;
    }

    let mut defs: HashMap<String, u32> = HashMap::new();
    // §M5 — what each definition was built FROM, keyed like `defs`.
    let mut def_sources: HashMap<String, Vec<String>> = HashMap::new();
    let mut cursor = prog.walk();
    for child in prog.children(&mut cursor) {
        define_module_statement(child, source, &mut defs, &mut def_sources);
    }
    if defs.is_empty() {
        return;
    }

    let uses = collect_module_uses(prog, source, &defs);
    chains.extend(finish_js_use_def_chains(defs, uses, def_sources));
}

/// Record what one direct child of `program` defines: the names of a
/// `const` / `let` / `var` declaration, or the target of a top-level
/// assignment.
fn define_module_statement(
    child: tree_sitter::Node,
    source: &str,
    defs: &mut HashMap<String, u32>,
    def_sources: &mut HashMap<String, Vec<String>>,
) {
    match child.kind() {
        "lexical_declaration" | "variable_declaration" => {
            let mut inner = child.walk();
            for vd in child.children(&mut inner) {
                if vd.kind() == "variable_declarator" {
                    define_js_declarator(vd, source, defs, def_sources);
                }
            }
        }
        "expression_statement" => {
            // Top-level `X = value;` assignment.
            let mut inner = child.walk();
            for sub in child.children(&mut inner) {
                if sub.kind() == "assignment_expression" {
                    define_module_assignment(sub, source, defs, def_sources);
                }
            }
        }
        _ => {}
    }
}

/// Record the plain name a top-level `X = value;` assignment defines. The
/// sources are read only for a name not already defined, since only the first
/// definition keeps them.
fn define_module_assignment(
    sub: tree_sitter::Node,
    source: &str,
    defs: &mut HashMap<String, u32>,
    def_sources: &mut HashMap<String, Vec<String>>,
) {
    let Some(lhs) = sub.child_by_field_name("left") else {
        return;
    };
    let def_line = sub.start_position().row as u32 + 1;
    if lhs.kind() != "identifier" {
        return;
    }
    let name = node_text(lhs, source).to_string();
    if !is_js_identifier(&name) {
        return;
    }
    if !defs.contains_key(&name) {
        if let Some(v) = sub.child_by_field_name("right") {
            let srcs = js_def_sources(v, source);
            if !srcs.is_empty() {
                def_sources.insert(name.clone(), srcs);
            }
        }
    }
    defs.entry(name).or_insert(def_line);
}

/// Lines reading each module-level binding in `defs`, anywhere in the file.
fn collect_module_uses(
    prog: tree_sitter::Node,
    source: &str,
    defs: &HashMap<String, u32>,
) -> HashMap<String, Vec<u32>> {
    let mut uses: HashMap<String, Vec<u32>> = HashMap::new();
    walk_tree(prog, &mut |n| {
        if n.kind() != "identifier" || js_identifier_is_not_a_read(n) {
            return;
        }
        let text = node_text(n, source).to_string();
        let Some(&def_line) = defs.get(&text) else {
            return;
        };
        // A function that declares the same name — as a parameter or as its
        // own local — is talking about ITS variable, not the module's. Count
        // it and the chain claims a read that never happens, which invents a
        // coupling between two parts of the file that do not touch.
        if js_name_is_shadowed(n, &text, source) {
            return;
        }
        let line = n.start_position().row as u32 + 1;
        if line == def_line {
            return;
        }
        uses.entry(text).or_default().push(line);
    });
    uses
}

/// Extract function call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let anonymous = anonymous_callables(tree.root_node(), source, file_path);
    walk_tree(tree.root_node(), &mut |node| {
        call_node(node, source, file_path, call_edges, &anonymous.names);
    });
}

/// Per-node visitor behind [`extract_calls`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    anonymous: &HashMap<(usize, usize), String>,
) {
    // `new Thing()` IS a call — to the type's constructor — and it is how a
    // JavaScript or TypeScript file depends on a class. It used to reach only
    // `argument_flows`, so a tree that constructs its collaborators and calls
    // nothing else had an empty call graph. Python and Rust have always had
    // these edges, because neither spells construction with a keyword.
    let Some(called) = (match node.kind() {
        "call_expression" => node.child_by_field_name("function"),
        "new_expression" => node.child_by_field_name("constructor"),
        _ => None,
    }) else {
        return;
    };
    let built = callee_written(called, source, anonymous);
    let callee_text = built.as_str();
    if callee_text == "require" {
        return;
    }
    let caller = crate::parser::find_enclosing_function_or_route_qualified(
        node,
        source,
        file_path,
        CALLABLE_KINDS,
        "name",
        SCOPE_KINDS,
        anonymous,
    )
    .unwrap_or_else(|| format!("{}::<module>", file_path));

    call_edges.push(CallEdge {
        caller,
        // `new ` KEPT — see the note in the Java extractor.
        callee: if node.kind() == "new_expression" {
            format!("new {callee_text}")
        } else {
            callee_text.to_string()
        },
        file_path: file_path.to_string(),
        // The CONSTRUCTOR's own line, not the `new`. They differ when the
        // expression is wrapped, and the oracle files the call where the name
        // is written.
        // A CALL'S OWN NAME, read off the call: from the callee alone the
        // name of `program\n  .command('sub')` was `program`, a line above
        // the call — and every call of a chain written one per line was
        // filed under the line before it.
        line_number: super::call_site_line(if node.kind() == "new_expression" {
            called
        } else {
            node
        }),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: None,
        column: Some(super::call_site_column(
            if node.kind() == "new_expression" {
                called
            } else {
                node
            },
        )),
        declaration_line: None,
        open_reason: None,
    });
}

/// Extract HTTP state-flow points from a JavaScript source tree. Targets
/// Express / Koa / Hono request patterns:
///
/// - Express: `req.user = ...` / `req.tenantId = ...` → Inject
/// - Express: `req.user` (read) / `req.tenantId` (read) → Extract
/// - Express: `req.headers["X-Foo"]`, `req.get("X-Foo")` → HeaderRead
/// - Koa: `ctx.state.X = ...` / `ctx.state.X` (read) → Inject/Extract
///
/// Builtin Express fields (`headers`, `body`, `cookies`, `url`, etc.) are
/// excluded from Inject/Extract so reads of `req.body` etc. don't generate
/// noise. The header-read paths capture them explicitly.
pub fn extract_state_flow(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut collector = JsStateFlowCollector {
        source,
        file_path,
        anonymous: anonymous_callables(tree.root_node(), source, file_path).names,
        seen: std::collections::HashSet::new(),
        points: state_flow_points,
    };

    // walk_tree_with_parent: the member handler reads the parent in O(1) —
    // `node.up()` per member node was O(depth), i.e. O(N²) on a deep chain.
    crate::parser::walk_tree_with_parent(tree.root_node(), &mut |node, node_parent| {
        collector.visit(node, node_parent)
    });
}

/// What [`extract_state_flow`] carries while it visits one file.
struct JsStateFlowCollector<'s> {
    /// The file's source text.
    source: &'s str,
    /// Path the points are reported under.
    file_path: &'s str,
    /// The file's closures and route callbacks: see [`anonymous_callables`].
    anonymous: HashMap<(usize, usize), String>,
    /// `(line, rule, key)` already emitted, so one expression reached twice
    /// gives one point.
    seen: std::collections::HashSet<(u32, String, String)>,
    /// Where the points go.
    points: &'s mut Vec<StateFlowPoint>,
}

impl JsStateFlowCollector<'_> {
    /// Per-node visitor: each node kind carries one shape of request state.
    fn visit(&mut self, node: tree_sitter::Node, node_parent: Option<tree_sitter::Node>) {
        match node.kind() {
            "assignment_expression" => self.visit_assignment(node),
            "member_expression" => self.visit_member_read(node, node_parent),
            "subscript_expression" => self.visit_header_subscript(node),
            "call_expression" => self.visit_header_call(node),
            _ => {}
        }
    }

    /// Push a point, unless the same rule already reported `key` on this line.
    fn emit(&mut self, node: tree_sitter::Node, flow_type: StateFlowType, rule: &str, key: String) {
        let line = node.start_position().row as u32 + 1;
        let dkey = (line, rule.to_string(), key.clone());
        if self.seen.insert(dkey) {
            self.points.push(StateFlowPoint {
                flow_type,
                type_name: key,
                file_path: self.file_path.to_string(),
                line_number: line,
                enclosing_function: js_enclosing_fn(
                    node,
                    (self.source, self.file_path),
                    &self.anonymous,
                ),
                signals: js_evidence_signals(),
            });
        }
    }

    /// ---- Inject: assignment_expression with member_expression on the LHS ----
    fn visit_assignment(&mut self, node: tree_sitter::Node) {
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        if left.kind() != "member_expression" {
            return;
        }
        if let Some(member) = js_split_member(left, self.source) {
            self.emit_request_state(
                node,
                StateFlowType::Inject,
                "inject_koa",
                "inject_req",
                member,
            );
        }
    }

    /// ---- Extract: member_expression read (not LHS, not callee) ----
    fn visit_member_read(
        &mut self,
        node: tree_sitter::Node,
        node_parent: Option<tree_sitter::Node>,
    ) {
        if let Some(parent) = node_parent {
            if self.member_is_not_a_state_read(node, parent) {
                return;
            }
        }
        if let Some(member) = js_split_member(node, self.source) {
            self.emit_request_state(
                node,
                StateFlowType::Extract,
                "extract_koa",
                "extract_req",
                member,
            );
        }
    }

    /// Whether a `member_expression` is left to another rule, given its parent.
    fn member_is_not_a_state_read(
        &self,
        node: tree_sitter::Node,
        parent: tree_sitter::Node,
    ) -> bool {
        match parent.kind() {
            // Skip LHS of assignment — Inject path handled it.
            "assignment_expression" => {
                parent.child_by_field_name("left").map(|n| n.id()) == Some(node.id())
            }
            // Skip callee of call_expression — call edges handle that.
            "call_expression" => {
                parent.child_by_field_name("function").map(|n| n.id()) == Some(node.id())
            }
            // Skip if this member_expression is itself an inner object of
            // a deeper member chain (e.g. ctx.state in `ctx.state.X`).
            // The deeper chain is the one we want to flag.
            "member_expression" => true,
            // Skip subscript-style `req.headers["X"]` — handled below as HeaderRead.
            "subscript_expression" => {
                parent.child_by_field_name("object").map(|n| n.id()) == Some(node.id())
                    && self.ends_in_request_headers(node)
            }
            _ => false,
        }
    }

    /// Whether `node` is `<request param>.headers` or `<request param>.<x>.headers`.
    fn ends_in_request_headers(&self, node: tree_sitter::Node) -> bool {
        let Some((root, _, leaf)) = js_split_member(node, self.source) else {
            return false;
        };
        leaf == "headers" && js_root_is_request_param(node, self.source, &root)
    }

    /// A write or read of request state, split by `js_split_member` into
    /// `(root, mid, leaf)`, reported under `koa_rule` or `express_rule`.
    fn emit_request_state(
        &mut self,
        node: tree_sitter::Node,
        flow_type: StateFlowType,
        koa_rule: &str,
        express_rule: &str,
        (root, mid, leaf): (String, String, String),
    ) {
        // Koa: ctx.state.X
        if mid == "state" && js_root_is_request_param(node, self.source, &root) {
            self.emit(node, flow_type, koa_rule, leaf);
            return;
        }
        // Express: req.X   (X not in builtin allowlist)
        if mid.is_empty()
            && !is_js_request_builtin(&leaf)
            && js_root_is_request_param(node, self.source, &root)
        {
            self.emit(node, flow_type, express_rule, leaf);
        }
    }

    /// ---- HeaderRead: req.headers["X-Foo"] ----
    fn visit_header_subscript(&mut self, node: tree_sitter::Node) {
        let Some(object) = node.child_by_field_name("object") else {
            return;
        };
        if object.kind() != "member_expression" || !self.is_request_headers(node, object) {
            return;
        }
        let Some(index) = node.child_by_field_name("index") else {
            return;
        };
        let header = js_header_name(node_text(index, self.source));
        if !header.is_empty() {
            self.emit(
                node,
                StateFlowType::HeaderRead,
                "header_read_subscript",
                header,
            );
        }
    }

    /// Whether `member` is `<request param>.headers`, read directly off the
    /// request (`node` is the expression using it).
    fn is_request_headers(&self, node: tree_sitter::Node, member: tree_sitter::Node) -> bool {
        let Some((root, mid, leaf)) = js_split_member(member, self.source) else {
            return false;
        };
        mid.is_empty() && leaf == "headers" && js_root_is_request_param(node, self.source, &root)
    }

    /// ---- HeaderRead: req.get("X-Foo") / req.header("X-Foo") ----
    fn visit_header_call(&mut self, node: tree_sitter::Node) {
        let Some(callee) = node.child_by_field_name("function") else {
            return;
        };
        if callee.kind() != "member_expression" || !self.callee_reads_a_header(node, callee) {
            return;
        }
        let Some(args) = node.child_by_field_name("arguments") else {
            return;
        };
        let mut w = args.walk();
        let Some(first_arg) = args.named_children(&mut w).next() else {
            return;
        };
        let header = js_header_name(node_text(first_arg, self.source));
        if !header.is_empty() {
            self.emit(node, StateFlowType::HeaderRead, "header_read_get", header);
        }
    }

    /// Whether a member callee is a request header getter.
    fn callee_reads_a_header(&self, node: tree_sitter::Node, callee: tree_sitter::Node) -> bool {
        // Express: req.get("X") — function is member_expression(object=req, property=get)
        // Two cases: (a) req.get / req.header (single-deep), (b) req.headers.get (two-deep).
        let Some(prop) = callee.child_by_field_name("property") else {
            return false;
        };
        let prop_name = node_text(prop, self.source);
        let Some(inner_obj) = callee.child_by_field_name("object") else {
            return false;
        };
        let qualifies_express = matches!(prop_name, "get" | "header")
            && inner_obj.kind() == "identifier"
            && js_root_is_request_param(node, self.source, node_text(inner_obj, self.source));
        qualifies_express
            || (prop_name == "get"
                && inner_obj.kind() == "member_expression"
                && self.is_request_headers(node, inner_obj))
    }
}

/// A header name as written in the source, without its surrounding whitespace
/// and quotes.
fn js_header_name(raw: &str) -> String {
    raw.trim().trim_matches(JS_QUOTES).to_string()
}

/// The types a JavaScript file writes: what TypeScript's reader finds — `const
/// app = new Koa()` — and what a JSDoc `@param {Help} helper` says of a
/// parameter, which the checker reads in a `.js` file as an annotation.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = super::typescript::collect_typed_names(tree, source);
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "function_declaration" | "method_definition" | "function_expression"
        ) {
            return;
        }
        let holder = node
            .up()
            .filter(|p| {
                matches!(
                    p.kind(),
                    "export_statement" | "variable_declarator" | "pair" | "assignment_expression"
                )
            })
            .map(|p| {
                if p.kind() == "variable_declarator" {
                    p.up().unwrap_or(p)
                } else {
                    p
                }
            })
            .unwrap_or(node);
        let Some(comment) = holder
            .prev_named_sibling()
            .filter(|c| c.kind() == "comment")
        else {
            return;
        };
        let (from, to) = (
            node.start_position().row as u32 + 1,
            node.end_position().row as u32 + 1,
        );
        for (name, named) in jsdoc_params(node_text(comment, source)) {
            found.push((from, to, name, named));
        }
    });
    found
}

/// `(name, type)` of every `@param {Type} name` a JSDoc comment writes, where
/// the type is one class: `@param {Command} cmd`, `@param {Help} [helper]`.
fn jsdoc_params(comment: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for part in comment.split("@param").skip(1) {
        let Some(rest) = part.trim_start().strip_prefix('{') else {
            continue;
        };
        let Some((written, after)) = rest.split_once('}') else {
            continue;
        };
        let Some(name) = after.split_whitespace().next() else {
            continue;
        };
        let name = name
            .trim_start_matches('[')
            .split(['=', ']'])
            .next()
            .unwrap_or_default();
        if name.is_empty() || name.contains('.') {
            continue;
        }
        if let Some(named) = super::the_one_type_or_nothing(written.trim()) {
            found.push((name.to_string(), named));
        }
    }
    found
}

#[cfg(test)]
mod body_features_tests {
    use super::*;

    fn parse_js(source: &str) -> tree_sitter::Tree {
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_javascript::LANGUAGE.into())
            .unwrap();
        p.parse(source.as_bytes(), None).unwrap()
    }

    #[test]
    fn only_the_request_object_carries_state_and_a_call_is_not_a_read() {
        // The guards around the request-state rules are what keep the report
        // usable. Each one drops a shape that LOOKS like state and is not:
        //
        //  - `req.tenant()` is a CALL; the call graph already has that edge,
        //    and counting it again reports a read that never happens;
        //  - `req.headers` on its own is Express's own field;
        //  - `other.headers["x"]` and `other.get("x")` are an ordinary object
        //    doing ordinary things, and there are thousands of those.
        //
        // What must survive the guards: a read on the right of a plain
        // assignment, and one passed straight to a function.
        let src = "\
function more(req, res) {
    let x;
    x = req.tenant;
    const deep = req.session.user;
    sink(req.tenant);
    req.tenant();
    const s = req.headers;
    const q = other.headers[\"x\"];
    const r = other.get(\"x\");
    const w = req.headers[\"x-w\"];
    return [x, deep, s, q, r, w];
}
";
        let tree = parse_js(src);
        let mut points = Vec::new();
        extract_state_flow(&tree, src, "m.js", &mut points);

        let seen: Vec<(&str, u32)> = points
            .iter()
            .map(|p| (p.type_name.as_str(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![("tenant", 3), ("tenant", 5), ("x-w", 10)],
            "the two real reads and the one real header — nothing else: {points:?}",
        );
    }

    #[test]
    fn request_state_is_read_through_every_shape_express_and_koa_use() {
        // Per-request state in Node is carried by convention, not by an API:
        // Express hangs it on the request object (`req.tenant = ...`), Koa on
        // `ctx.state`, and headers arrive three different ways. Each shape is
        // a separate rule, and each rule was free to be wrong on its own.
        //
        // The negatives matter as much: `req.body` is Express's OWN field, not
        // application state, and `other.tenant` is an ordinary object. Count
        // either and every Node codebase becomes a wall of false findings.
        let src = "\
function middleware(req, res, next) {
    req.tenant = resolve(req);
    req.body = parse(req);
    other.tenant = 1;
    next();
}

function koaMiddleware(ctx, next) {
    ctx.state.user = load(ctx);
}

function handler(req, res) {
    const t = req.tenant;
    const h = req.headers[\"x-tenant\"];
    const g = req.get(\"x-real\");
    const g2 = req.headers.get(\"x-b\");
    const b = req.body;
    const o = other.tenant;
    return [t, h, g, g2, b, o];
}
";
        let tree = parse_js(src);
        let mut points = Vec::new();
        extract_state_flow(&tree, src, "app.js", &mut points);

        let seen: Vec<(&str, u32)> = points
            .iter()
            .map(|p| (p.type_name.as_str(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("tenant", 2),
                ("user", 9),
                ("tenant", 13),
                ("x-tenant", 14),
                ("x-real", 15),
                ("x-b", 16),
            ],
            "six points, each on its own line, and nothing from the negatives: {points:?}",
        );

        use crate::models::StateFlowType::*;
        let kinds: Vec<_> = points.iter().map(|p| p.flow_type.clone()).collect();
        assert!(
            matches!(kinds[0], Inject),
            "`req.tenant = ...` writes state"
        );
        assert!(
            matches!(kinds[1], Inject),
            "`ctx.state.user = ...` writes it the Koa way"
        );
        assert!(
            matches!(kinds[2], Extract),
            "reading it back is the other side"
        );
        assert!(
            kinds[3..].iter().all(|k| matches!(k, HeaderRead)),
            "the three header spellings are header reads: {kinds:?}",
        );

        assert_eq!(points[0].enclosing_function, "app.js::middleware");
        assert_eq!(points[2].enclosing_function, "app.js::handler");
    }

    /// Body features of the named function in `source`.
    fn js_features_of(source: &str, name: &str) -> crate::models::BodyFeatures {
        let tree = parse_js(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "b.js", &mut entities);
        entities
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("no function {name}"))
            .body_features
            .clone()
            .unwrap_or_else(|| panic!("{name} has no body features"))
    }

    fn js_uses_of(bf: &crate::models::BodyFeatures, v: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == v)
            .map(|c| c.use_lines.clone())
    }

    #[test]
    fn a_returned_parameter_is_named_by_position_through_every_js_shape() {
        // §M5 — "this function hands one of its arguments straight back". The
        // answer is an INDEX into the signature, so a parameter shape that is
        // not counted does not shrink the list politely: it shifts every
        // parameter after it, and the summary then names the wrong argument.
        // JavaScript and TypeScript between them allow six shapes.
        let source = "\
function plain(a, b) {
  return b;
}

function withDefault(a, b = 3) {
  return b;
}

function withRest(a, ...rest) {
  return rest;
}

function destructured({ x }, b) {
  return b;
}

function transformed(a) {
  return a + 1;
}

function fromClosure(a, b) {
  const f = () => b;
  return a;
}
";
        let tree = parse_js(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "r.js", &mut entities);
        let ret = |n: &str| {
            entities
                .iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
                .returns_args
                .clone()
        };

        assert_eq!(ret("plain"), vec![1]);
        assert_eq!(
            ret("withDefault"),
            vec![1],
            "a default does not hide a parameter"
        );
        assert_eq!(ret("withRest"), vec![1], "nor does a rest parameter");
        assert_eq!(
            ret("destructured"),
            vec![1],
            "a destructured parameter still occupies its index",
        );
        assert!(ret("transformed").is_empty(), "`a + 1` is not `a`");
        assert_eq!(
            ret("fromClosure"),
            vec![0],
            "the arrow's `b` is the arrow's"
        );
    }

    #[test]
    fn a_catch_that_does_nothing_swallows_and_one_that_acts_does_not() {
        // A swallowed exception is a handler that lets the failure disappear.
        // Count one that logs or rethrows and the number stops meaning
        // anything; miss an empty one and it stops finding the thing it exists
        // for.
        let one = |handler: &str| {
            let source = format!(
                "function f(x) {{\n  try {{\n    risky(x);\n  }} catch (e) {{\n{handler}\n  }}\n  return x;\n}}\n"
            );
            js_features_of(&source, "f").swallowed_exceptions
        };

        assert_eq!(one(""), 1, "an empty handler swallows");
        assert_eq!(one("    // nothing to do"), 1, "a comment is not an action");
        assert_eq!(one("    log(e);"), 0, "a handler that acts does not");
        assert_eq!(
            one("    throw e;"),
            0,
            "rethrowing is the opposite of swallowing"
        );
        assert_eq!(one("    log(e);\n    report(e);"), 0, "two real statements");
    }

    #[test]
    fn a_js_name_is_a_name_only_if_javascript_would_accept_it() {
        // The gate that decides what is recorded as a variable at all. It has
        // to know the two characters JavaScript allows that most languages do
        // not — `$` and `_` — because a codebase using jQuery or a bundler's
        // generated names is full of them.
        for good in [
            "x",
            "_private",
            "$",
            "$el",
            "_",
            "camelCase",
            "a1",
            "$_mixed",
        ] {
            assert!(
                is_js_identifier(good),
                "{good} is a name JavaScript accepts"
            );
        }
        for bad in ["", "1x", "3", "a-b", "a.b", "a b", "...rest", "obj[0]"] {
            assert!(!is_js_identifier(bad), "{bad:?} is not a name");
        }
    }

    #[test]
    fn a_template_literal_gives_up_exactly_its_backticks() {
        // A template literal is where a pattern is often built. Left with its
        // backticks the pattern is a different string; stripped from something
        // that is not one, a variable becomes a fragment of its own name.
        assert_eq!(strip_backticks("`a+b`"), "a+b");
        assert_eq!(strip_backticks("``"), "");
        assert_eq!(strip_backticks("plain"), "plain");
        assert_eq!(strip_backticks("`"), "`", "one backtick is not a literal");
        assert_eq!(
            strip_backticks("`a"),
            "`a",
            "an unclosed literal is left alone"
        );
        assert_eq!(strip_backticks("a`"), "a`");
    }

    #[test]
    fn a_module_level_binding_is_read_where_it_is_read() {
        // §M7 for JavaScript: a value declared at the top of a module and the
        // lines that read it. A `const` and a bare top-level assignment are
        // both declarations; a function of the same name declares too, and a
        // property called `LIMIT` on some other object is not this one.
        let source = "\
const LIMIT = 3;
let counter = 0;
NAME = \"x\";

function reads() {
  return LIMIT + counter;
}

function shadows(LIMIT) {
  return LIMIT;
}

function unrelated(cfg) {
  return cfg.LIMIT;
}

function writes() {
  counter = 5;
  return NAME;
}
";
        let tree = parse_js(source);
        let mut chains = Vec::new();
        extract_module_chains(&tree, source, &mut chains);

        let chain = |v: &str| {
            chains
                .iter()
                .find(|c| c.variable == v)
                .unwrap_or_else(|| panic!("no chain for {v}: {chains:?}"))
        };

        assert_eq!(chain("LIMIT").def_line, 1);
        assert!(
            chain("LIMIT").use_lines.contains(&6),
            "the function that reads it: {chains:?}",
        );
        assert!(
            !chain("LIMIT").use_lines.contains(&14),
            "`cfg.LIMIT` is a property of cfg, not this binding: {chains:?}",
        );

        assert_eq!(chain("counter").def_line, 2);
        assert!(chain("counter").use_lines.contains(&6));

        // A bare top-level assignment declares too — that is how a script
        // without modules writes it.
        assert_eq!(chain("NAME").def_line, 3);
        assert!(chain("NAME").use_lines.contains(&19), "{chains:?}");

        // A function that declares the same name is talking about ITS
        // variable: `shadows(LIMIT)` never reads the module binding.
        assert_eq!(
            chain("LIMIT").use_lines,
            vec![6],
            "only the function that redeclares nothing: {chains:?}",
        );
    }

    #[test]
    fn a_js_body_records_its_chains_regexes_loops_and_recursion() {
        // Everything a reader follows back into the code, and each piece free
        // to be quietly wrong: which line binds a variable, which lines read
        // it, both ways JavaScript writes a regex, and whether a function
        // calls itself.
        let source = "\
function handle(n, users) {
    const local = n;
    let b = local;
    b = local + 1;
    if (local > 3) {
        sink(local);
    }
    for (const u of users) {
        log(u);
    }
    const re = /a+b+/g;
    const re2 = new RegExp(\"c+d+\", \"i\");
    helper(local, b);
    return handle(n - 1, users);
}
";
        let bf = js_features_of(source, "handle");

        assert_eq!(
            js_uses_of(&bf, "local"),
            Some(vec![3, 4, 5, 6, 13]),
            "bound on 2, read five times: {:?}",
            bf.use_def_chains,
        );
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "local")
                .map(|c| c.def_line),
            Some(2),
        );
        assert_eq!(
            js_uses_of(&bf, "b"),
            Some(vec![13]),
            "`b = local + 1` writes b and reads local: {:?}",
            bf.use_def_chains,
        );

        assert_eq!(
            bf.numeric_comparisons, 1,
            "`local > 3` compares a name to a number"
        );
        assert_eq!(bf.loop_count, 1);
        assert!(bf.recursive, "handle calls handle");

        // Both spellings of a regex, each with its flags and its own line.
        let mut regexes: Vec<(&str, &str, u32)> = bf
            .regex_literals
            .iter()
            .map(|r| (r.pattern.as_str(), r.flags.as_str(), r.line))
            .collect();
        regexes.sort();
        assert_eq!(
            regexes,
            vec![("a+b+", "g", 11), ("c+d+", "i", 12)],
            "the literal and the constructor, with their flags: {:?}",
            bf.regex_literals,
        );

        let helper = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "helper")
            .expect("the helper call");
        assert_eq!(helper.line, 13);
        assert_eq!(
            helper.positional,
            vec![Some("local".to_string()), Some("b".to_string())],
        );
    }

    #[test]
    fn a_quoted_string_gives_up_exactly_its_quotes() {
        // A state key and a regex are read straight out of the source, so
        // half-stripping makes one key read as two. And a string that is not
        // quoted at all — a variable, an expression — must come back whole, or
        // a variable key turns into a fragment of its own name.
        assert_eq!(strip_quotes("\"tenant\""), "tenant");
        assert_eq!(strip_quotes("'tenant'"), "tenant");
        assert_eq!(strip_quotes("keyVar"), "keyVar");
        assert_eq!(
            strip_quotes("a"),
            "a",
            "one character cannot be a quoted string"
        );
        assert_eq!(strip_quotes("\"\""), "", "an empty string is empty");
        // Mismatched or one-sided delimiters are not a literal: hands them back.
        assert_eq!(strip_quotes("\"tenant'"), "\"tenant'");
        assert_eq!(strip_quotes("\"a\" + b"), "\"a\" + b");
        assert_eq!(strip_quotes("x + \"a\""), "x + \"a\"");
    }

    #[test]
    fn a_template_literal_is_a_regex_only_when_it_looks_like_one() {
        // A template literal is usually a message, sometimes a pattern. This
        // is the gate that decides which, and it feeds ReDoS analysis: open it
        // and every logged sentence becomes a pattern to analyse, close it and
        // the patterns a codebase actually builds go unseen.
        for pattern in [
            "[^a-z]+", "(?:abc)", "a.*b", "a.+b", "\\d{4}", "\\s+", "\\w+", "colou?", "ab+", "ab*",
        ] {
            assert!(looks_like_regex(pattern), "{pattern} is a pattern");
        }
        for prose in ["hello world", "user ", "", "SELECT * FROM t WHERE id = "] {
            assert!(
                !looks_like_regex(prose),
                "{prose:?} is a message, not a pattern"
            );
        }
    }

    #[test]
    fn express_named_handler_registered_out_of_line_is_marked_http_route() {
        // The handler is a plain function; only the `app.post("/login", login)`
        // registration (outside any function body) reveals it is HTTP-reachable.
        let src = "\
function login(req, res) { res.send('ok'); }\n\
const app = express();\n\
app.post('/login', login);\n";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "app.js", &mut entities);
        let login = entities.iter().find(|e| e.name == "login").unwrap();
        assert_eq!(
            login.entry_point,
            Some(EntryPointKind::HttpRoute),
            "an out-of-line-registered handler must be an HttpRoute entry point",
        );
    }

    #[test]
    fn router_alias_and_middleware_chain_mark_every_handler() {
        // Aliased router (`const r = express.Router()`), a GET with a middleware
        // chain — auth + the final handler are both HTTP-reachable.
        let src = "\
function auth(req, res, next) { next(); }\n\
function list(req, res) { res.json([]); }\n\
const r = express.Router();\n\
r.get('/items', auth, list);\n";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "r.js", &mut entities);
        for name in ["auth", "list"] {
            let e = entities.iter().find(|e| e.name == name).unwrap();
            assert_eq!(
                e.entry_point,
                Some(EntryPointKind::HttpRoute),
                "`{name}` in the middleware chain must be an HttpRoute entry point",
            );
        }
    }

    #[test]
    fn inline_arrow_route_handler_becomes_an_entity() {
        // The inline callback is not bound to any name, so it is not otherwise an
        // entity; the route registration must synthesise one, marked HttpRoute.
        let src = "const app = express();\napp.get('/', (req, res) => { res.send('hi'); });\n";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "app.js", &mut entities);
        let inline: Vec<_> = entities
            .iter()
            .filter(|e| e.entry_point == Some(EntryPointKind::HttpRoute))
            .collect();
        assert_eq!(inline.len(), 1, "exactly one inline handler entity");
        assert_eq!(inline[0].name, "<route:get>");
        assert!(
            inline[0].qualified_name.contains("<route_handler#"),
            "inline handler gets a unique synthetic qualified name: {}",
            inline[0].qualified_name,
        );
    }

    #[test]
    fn same_verb_non_route_call_does_not_mark_handlers() {
        // `map.get(loader)` shares the `get` verb but its first arg is not a URL
        // string, so it must NOT be treated as a route registration.
        let src = "\
function loader() { return 1; }\n\
const map = new Map();\n\
map.get(loader);\n";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "m.js", &mut entities);
        let loader = entities.iter().find(|e| e.name == "loader").unwrap();
        assert_eq!(
            loader.entry_point, None,
            "`map.get(loader)` (no string path) is not a route registration",
        );
    }

    #[test]
    fn call_inside_named_arrow_attributes_to_the_arrow_not_module() {
        // `const handler = () => { foo(); }` — the `foo()` call must attribute to
        // `handler` (derived from the const binding), not `<module>`.
        let src = "const handler = () => { foo(); };\n";
        let tree = parse_js(src);
        let mut edges = Vec::new();
        extract_calls(&tree, src, "h.js", &mut edges);
        let foo = edges
            .iter()
            .find(|e| e.callee == "foo")
            .expect("foo() call edge");
        assert!(
            foo.caller.ends_with("::handler"),
            "caller should be the named arrow `handler`, got {}",
            foo.caller,
        );
        assert!(
            !foo.caller.contains("<module>"),
            "must not fall back to <module>"
        );
    }

    #[test]
    fn call_inside_anonymous_callback_attributes_to_enclosing_named_fn() {
        // A bare inline callback has no binding name → it is the closure of
        // the nearest NAMED enclosing function, not lost to <module> (phase P4
        // of the closures plan).
        let src = "function outer() { [1].map((x) => { bar(x); }); }\n";
        let tree = parse_js(src);
        let mut edges = Vec::new();
        extract_calls(&tree, src, "h.js", &mut edges);
        let bar = edges
            .iter()
            .find(|e| e.callee == "bar")
            .expect("bar() call edge");
        assert!(
            bar.caller.ends_with("::outer::<closure#1>"),
            "got {}",
            bar.caller
        );
    }

    #[test]
    fn js_class_fields_in_metadata() {
        let src = "class Box {\n  width = 0;\n  height = 0;\n  depth = 0;\n  area() { return this.width * this.height; }\n}\n";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "b.js", &mut entities);
        let e = entities.iter().find(|e| e.name == "Box").unwrap();
        let fields: Vec<&str> = e
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["width", "height", "depth"]);
    }

    #[test]
    fn test_body_features_loop_spans_and_async_js() {
        let src = "async function fetchAll(urls) {\n  const out = [];\n  for (const u of urls) {\n    const r = await fetch(u);\n    out.push(r);\n  }\n  return out;\n}\n";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "f.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "fetchAll").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert!(bf.is_async, "async function declared async");
        assert_eq!(bf.loop_count, 1);
        assert_eq!(bf.loop_spans.len(), 1);
        assert_eq!(bf.loop_spans[0].start_line, 3);
        assert_eq!(bf.loop_spans[0].end_line, 6);
    }

    #[test]
    fn test_body_features_sync_function_not_async_js() {
        let src = "function add(a, b) { return a + b; }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "add").unwrap();
        assert!(!f.body_features.as_ref().unwrap().is_async);
    }

    #[test]
    fn test_regex_literal_captured() {
        let src = "function f() { const re = /(a+)+/g; return re; }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "x.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert_eq!(bf.regex_literals.len(), 1);
        assert_eq!(bf.regex_literals[0].pattern, "(a+)+");
        assert_eq!(bf.regex_literals[0].flags, "g");
        assert!(matches!(bf.regex_literals[0].origin, RegexOrigin::Literal));
    }

    #[test]
    fn test_template_string_regex_shape_captured() {
        let src = "function build(d) { const p = `[^${d}]+?`; return new RegExp(p); }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "x.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "build").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert!(bf.regex_literals.iter().any(|r| r.pattern.contains("[^")));
    }

    #[test]
    fn test_template_string_html_not_captured() {
        let src = "function render(t) { return `<div>${t}</div>`; }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "x.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "render").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert!(bf.regex_literals.is_empty());
    }

    #[test]
    fn test_recursion_in_arrow_function() {
        let src = "const fact = (n) => n <= 1 ? 1 : n * fact(n - 1);";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "f.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "fact").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert!(bf.recursive);
        assert_eq!(bf.numeric_comparisons, 1);
    }

    #[test]
    fn test_m5_js_returns_arg_function_declaration() {
        let src = "function id(x) { return x; }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "id.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn test_m5_js_returns_both_alternate_params() {
        let src = "function pick(a, b) { if (a) { return b; } return a; }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "pick.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(
            f.returns_args,
            vec![0, 1],
            "both directly-returned params recorded, sorted"
        );
    }

    #[test]
    fn test_m5_js_returns_arg_arrow_expression_body() {
        let src = "const pass = (a, b) => b;";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "pass").unwrap();
        assert_eq!(f.returns_args, vec![1]);
    }

    #[test]
    fn test_m5_js_returns_arg_method() {
        let src = "class A { m(x) { return x; } }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "m").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn test_m5_js_no_returns_arg_when_transformed() {
        let src = "function wrap(x) { return x.toUpperCase(); }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "w.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "wrap").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn test_m7_js_module_level_chain_captures_handler_use() {
        let src = "const CFG = process.env.USER_PATH;\n\nfunction handler() {\n  fs.readFileSync(CFG);\n}\n";
        let tree = parse_js(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let c = chains
            .iter()
            .find(|c| c.variable == "CFG")
            .expect("CFG module-level chain recorded");
        assert_eq!(c.def_line, 1);
        assert_eq!(c.use_lines, vec![4]);
    }

    #[test]
    fn test_m7_js_function_local_not_captured() {
        let src = "function f() { const local = 1; use(local); }\n";
        let tree = parse_js(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert!(
            chains.is_empty(),
            "function-local 'local' is not module scope"
        );
    }

    #[test]
    fn test_m8_js_this_field_tracked() {
        let src =
            "class H {\n  handle(req) {\n    this.user = req.body;\n    use(this.user);\n  }\n}";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "h.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "handle").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "this.user")
            .expect("this.user tracked as dotted-path variable");
        assert_eq!(chain.def_line, 3);
        assert_eq!(chain.use_lines, vec![4]);
    }

    #[test]
    fn test_m8_js_member_path_reuses() {
        let src = "function f(req) {\n  const ctx = {};\n  ctx.user = req.body;\n  log(ctx.user);\n  send(ctx.user);\n}";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "f.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "ctx.user")
            .expect("ctx.user tracked");
        assert_eq!(chain.def_line, 3);
        assert_eq!(chain.use_lines, vec![4, 5]);
    }

    #[test]
    fn test_loop_count_and_swallowed_exception() {
        let src = "function f() { for (let i=0;i<10;i++) {} try { x(); } catch (e) {} }";
        let tree = parse_js(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "f.js", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert_eq!(bf.loop_count, 1);
        assert_eq!(bf.swallowed_exceptions, 1);
    }

    // ---------- state-flow extraction (Express / Koa) ----------

    fn run_state_flow(source: &str) -> Vec<StateFlowPoint> {
        let tree = parse_js(source);
        let mut sfp = Vec::new();
        extract_state_flow(&tree, source, "test.js", &mut sfp);
        sfp
    }

    #[test]
    fn test_js_state_flow_inject_express_req_user() {
        let src = "\
function authMiddleware(req, res, next) {
    req.user = { id: 'u1' };
    next();
}
";
        let pts = run_state_flow(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        assert_eq!(injects.len(), 1, "{pts:?}");
        assert_eq!(injects[0].type_name, "user");
    }

    #[test]
    fn test_js_state_flow_extract_express_req_user() {
        let src = "\
function getMe(req, res) {
    return res.json(req.user);
}
";
        let pts = run_state_flow(src);
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert_eq!(extracts.len(), 1, "{pts:?}");
        assert_eq!(extracts[0].type_name, "user");
    }

    #[test]
    fn test_js_state_flow_skips_express_builtin_fields() {
        // req.body, req.headers, req.query, etc. are framework surface;
        // reads of these should not generate Extract noise.
        let src = "\
function handler(req, res) {
    const b = req.body;
    const h = req.headers;
    const q = req.query;
    return res.json({ b, h, q });
}
";
        let pts = run_state_flow(src);
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert!(extracts.is_empty(), "{pts:?}");
    }

    #[test]
    fn test_js_state_flow_koa_ctx_state_inject_extract() {
        let src = "\
async function setTenant(ctx, next) {
    ctx.state.tenantId = ctx.headers['x-tenant-id'];
    await next();
}
async function readTenant(ctx) {
    ctx.body = { tenantId: ctx.state.tenantId };
}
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
        let headers: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(injects.len(), 1, "{pts:?}");
        assert_eq!(injects[0].type_name, "tenantId");
        assert_eq!(extracts.len(), 1);
        assert_eq!(extracts[0].type_name, "tenantId");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].type_name, "x-tenant-id");
    }

    #[test]
    fn test_js_state_flow_header_read_via_get() {
        // Express: req.get("X-Tenant-Id")
        let src = "\
function handler(req, res) {
    const tid = req.get('X-Tenant-Id');
    return res.json({ tid });
}
";
        let pts = run_state_flow(src);
        let headers: Vec<_> = pts
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1, "{pts:?}");
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn test_js_state_flow_does_not_match_non_request_param() {
        // Function whose first param is not a request — `data.foo = x`
        // must not be flagged as Inject.
        let src = "\
function transform(data) {
    data.foo = 'x';
    return data.foo;
}
";
        let pts = run_state_flow(src);
        assert!(pts.is_empty(), "{pts:?}");
    }
}
