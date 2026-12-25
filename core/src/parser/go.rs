//! Go-specific tree-sitter extraction.
//!
//! Minimal extractor mirroring `javascript.rs`. Extracts functions, methods,
//! type declarations (struct/interface), imports, and call expressions.
//! State-flow / FFI extraction is explicitly out of scope for this tranche.

use super::{node_text, qualified_name, walk_tree};
use crate::models::{
    BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity, EntityKind,
    LoopSpan, RegexLiteral, RegexOrigin, StateFlowPoint, StateFlowType, Visibility,
};
use crate::parser::parents::Up;

const FUNCTION_NODE_KINDS: &[&str] =
    &["function_declaration", "method_declaration", "func_literal"];

// Go has no nested classes; type_spec inside type_declaration is the closest
// analogue to a class scope, but methods are not nested lexically inside
// struct definitions — they use receivers. So we do not maintain a lexical
// scope for methods; the receiver type is recovered separately.
// Scope-qualifying ancestors: type specs AND enclosing functions/methods
// (nested func literals), so homonymous nested functions stay distinct.
pub(crate) const SCOPE_KINDS: &[&str] =
    &["type_spec", "function_declaration", "method_declaration"];

/// What a Go closure is written as: the function literal `func(…) { … }`,
/// an entity of its own, `run::<closure#1>`, whether it is stored, passed,
/// or run on the spot by `go` or `defer`.
const CLOSURE_KINDS: &[(&str, &str)] = &[("func_literal", "closure")];

/// The tracker every Go extraction walk shares: the entities, the calls and
/// the state flows name each function literal alike, so a call's caller is
/// an entity.
fn go_scope_tracker<'s>(source: &'s str, file_path: &'s str) -> crate::parser::ScopeTracker<'s> {
    crate::parser::ScopeTracker::new(source, file_path, FUNCTION_NODE_KINDS, "name", SCOPE_KINDS)
        .naming_closures(CLOSURE_KINDS)
}

/// The node that OWNS a name being declared or assigned.
///
/// Go wraps the left-hand names of `a, b := …` and `a, b = …` in an
/// `expression_list`, so the declaration is the identifier's GRANDparent, not
/// its parent. Checking the parent alone never matched, and every declared
/// name was recorded as a read of itself on its own declaration line — so a
/// variable written and never read still looked read, and "written, never
/// used" could not fire at all.
fn go_declaration_owner<'a>(parent: tree_sitter::Node<'a>) -> tree_sitter::Node<'a> {
    if parent.kind() == "expression_list" {
        if let Some(gp) = parent.up() {
            return gp;
        }
    }
    parent
}

/// Extract per-function body features for a Go function / method / func-literal.
///
/// Mirrors the Python and JS/TS extractors but tailored to Go's tree-sitter
/// grammar. Captures the signals a downstream review engine consumes: loop count, numeric comparisons, self-recursion, and regex literals
/// built via `regexp.Compile` / `regexp.MustCompile`.
///
/// Swallowed exceptions are intentionally left at `0`: Go has no try/catch,
/// and the closest analogue (`if err != nil { ... }` drop) doesn't map to
/// the same concept without dedicated logic.
///
/// One pruned walk of the body feeds three collectors, one per fact family:
/// control shape (loops, numeric comparisons), calls (recursion, discarded
/// `recover()`, regex compilations, argument flows) and use-def chains.
pub(crate) fn extract_go_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    let Some(body) = func_node.child_by_field_name("body") else {
        return BodyFeatures::default();
    };
    let mut features = BodyFeatures::default();

    // §M2 — use-def chain bookkeeping (Go: short_var_declaration +
    // var_spec + assignment_statement).
    let mut use_defs = GoUseDefs::default();

    // Prune nested NAMED callables; anonymous func literals stay with the parent.
    // with_parent: the §M8 identifier/selector arms read the parent in O(1) —
    // calling node.up() per node was O(depth), i.e. O(N²) on a deep chain.
    crate::parser::walk_tree_pruned_with_parent(
        body,
        &|n| matches!(n.kind(), "function_declaration" | "method_declaration"),
        &mut |n, n_parent| {
            collect_go_control_shape(&mut features, n);
            collect_go_call_facts(&mut features, n, func_name, source);
            use_defs.visit(n, n_parent, source);
        },
    );

    // Finalise use-def chains.
    features.use_def_chains = use_defs.into_chains();

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses =
        crate::parser::parameter_use_lines(body, source, &extract_go_parameters(func_node, source));

    features
}

/// Control-shape facts of one body node: a loop (count and span) or a numeric
/// comparison.
fn collect_go_control_shape(features: &mut BodyFeatures, n: tree_sitter::Node) {
    match n.kind() {
        // Go's `for` covers all loop forms (counter, while-style, range, infinite).
        "for_statement" => {
            features.loop_count += 1;
            features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
        }
        "binary_expression" if is_go_numeric_comparison(n) => {
            features.numeric_comparisons += 1;
        }
        _ => {}
    }
}

/// True when a `binary_expression` compares a variable-like operand (a name,
/// a selector or an index) with a numeric literal (`n > 10`), the shape of a
/// hard-coded bound.
fn is_go_numeric_comparison(n: tree_sitter::Node) -> bool {
    // ts-go: (binary_expression left right operator). Operator is
    // exposed as a named child with one of the symbolic kinds below.
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        match child.kind() {
            "identifier" | "selector_expression" | "field_identifier" | "index_expression" => {
                has_ident = true
            }
            "int_literal" | "float_literal" => has_num = true,
            ">" | "<" | ">=" | "<=" | "==" | "!=" => {
                is_compare = true;
            }
            _ => {}
        }
    }
    is_compare && has_ident && has_num
}

/// Call facts of one body node, when it is a `call_expression`.
fn collect_go_call_facts(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
) {
    if n.kind() == "call_expression" {
        record_go_call(features, n, func_name, source);
    }
}

/// Record a `call_expression`: recursion, a discarded `recover()`, a compiled
/// regex literal, and the flow of its arguments.
fn record_go_call(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
) {
    let Some(callee) = n.child_by_field_name("function") else {
        return;
    };
    let callee_text = node_text(callee, source);
    // Self-recursion: tail identifier (after a selector chain) matches
    // the function name in the same file. Mirrors the JS/Python heuristic.
    let tail = callee_text.rsplit('.').next().unwrap_or(callee_text);
    if tail == func_name {
        features.recursive = true;
    }
    // Go has no exceptions, so `swallowed_exceptions` was never set
    // for any Go function — the field existed and the language's
    // equivalent went unrecorded. `recover()` whose result is
    // discarded is exactly a catch block that does nothing: the
    // panic is stopped and nobody is told. A `recover()` whose value
    // is assigned or returned is handled, not swallowed, so only the
    // bare call counts.
    if callee_text == "recover" {
        let discarded = n
            .up()
            .map(|p| matches!(p.kind(), "expression_statement"))
            .unwrap_or(false);
        if discarded {
            features.swallowed_exceptions += 1;
        }
    }
    // `regexp.Compile("...")` / `regexp.MustCompile("...")` — capture as
    // a compile-call regex literal. These are the two canonical forms
    // in idiomatic Go; anything else (`regexp.CompilePOSIX`, aliased
    // imports) is rare enough to skip.
    if callee_text == "regexp.MustCompile" || callee_text == "regexp.Compile" {
        record_go_regex_compile(features, n, source);
    }
    // §M3 + §M4 — argument flow capture.
    if let Some(args) = n.child_by_field_name("arguments") {
        let flow = extract_go_arg_flow(callee_text, n, args, source);
        features.argument_flows.push(flow);
    }
}

/// Record the literal pattern of a `regexp.Compile` / `regexp.MustCompile`
/// call; a pattern that is not a string literal is skipped.
fn record_go_regex_compile(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    let Some(args) = n.child_by_field_name("arguments") else {
        return;
    };
    if let Some(lit) = first_go_string_arg(args, source) {
        features.regex_literals.push(RegexLiteral {
            pattern: cap200(&lit),
            flags: String::new(),
            line: n.start_position().row as u32 + 1,
            origin: RegexOrigin::CompileCall,
        });
    }
}

/// Statements whose target names a function-body walk treats as definitions.
const GO_LOCAL_DEFINING_KINDS: &[&str] =
    &["short_var_declaration", "assignment_statement", "var_spec"];

/// Statements whose target names the package-level walk treats as
/// definitions: the local ones, plus `const` specs.
const GO_PACKAGE_DEFINING_KINDS: &[&str] = &[
    "short_var_declaration",
    "assignment_statement",
    "var_spec",
    "const_spec",
];

/// Definitions and reads collected for one Go use-def scope — a function
/// body, or the package-level variables of a whole file — and turned into
/// chains at the end.
#[derive(Default)]
struct GoUseDefs {
    /// First definition line of each variable or dotted path.
    defs: std::collections::HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: std::collections::HashMap<String, Vec<String>>,
    /// Every line a defined name is read on.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl GoUseDefs {
    /// One node of a function-body walk: define declarations and assignments,
    /// record reads of names already defined.
    fn visit(&mut self, n: tree_sitter::Node, n_parent: Option<tree_sitter::Node>, source: &str) {
        match n.kind() {
            // §M2 — assignment / declaration sites.
            // §M5 — the right-hand side, collected once and attached to
            // every target this statement newly defines. `a, b := f()`
            // shares one expression list; the grammar does not say which
            // component lands in which name.
            "short_var_declaration" | "assignment_statement" => {
                self.define_targets(n, "left", "right", source)
            }
            // Shape: `(var_spec name: (identifier) value: expr)` (or
            // multi-ident / typed variants). `name` may be a tuple.
            // §M5 — `var x, y = f(), g()` shares one value list.
            "var_spec" => self.define_targets(n, "name", "value", source),
            "identifier" => self.record_identifier_read(n, n_parent, source),
            // §M8 — Go `selector_expression` (`obj.field`) as a dotted-path use.
            "selector_expression" => self.record_selector_read(n, n_parent, source),
            _ => {}
        }
    }

    /// Define every `var_spec` / `const_spec` of a package-level declaration.
    fn define_package_specs(&mut self, declaration: tree_sitter::Node, source: &str) {
        let mut inner = declaration.walk();
        for spec in declaration.children(&mut inner) {
            if matches!(spec.kind(), "var_spec" | "const_spec") {
                // §M5 — one value list per spec, shared by its names.
                self.define_targets(spec, "name", "value", source);
            }
        }
    }

    /// Define every name held in `statement`'s `target_field`, at the
    /// statement's line, each built from the whole of its `value_field`.
    fn define_targets(
        &mut self,
        statement: tree_sitter::Node,
        target_field: &str,
        value_field: &str,
        source: &str,
    ) {
        let Some(targets) = statement.child_by_field_name(target_field) else {
            return;
        };
        let sources = statement
            .child_by_field_name(value_field)
            .map(|v| go_def_sources(v, source))
            .unwrap_or_default();
        let line = statement.start_position().row as u32 + 1;
        crate::parser::define_with_sources(
            &mut self.defs,
            &mut self.def_sources,
            sources,
            |found| {
                collect_go_assignment_targets(targets, source, line, found);
            },
        );
    }

    /// Record a body identifier as a read when it names a defined variable.
    fn record_identifier_read(
        &mut self,
        n: tree_sitter::Node,
        n_parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        if let Some(parent) = n_parent {
            if go_identifier_is_not_a_local_read(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if !is_go_identifier(text) {
            return;
        }
        if self.defs.contains_key(text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text.to_string()).or_default().push(line);
        }
    }

    /// Record the outermost `selector_expression` of a chain as a read when
    /// that dotted path was defined in the body.
    fn record_selector_read(
        &mut self,
        n: tree_sitter::Node,
        n_parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        // Only the outermost selector records a single use.
        if n_parent
            .map(|p| p.kind() == "selector_expression")
            .unwrap_or(false)
        {
            return;
        }
        // Skip LHS of assignment — handled on the def side.
        if go_selector_is_assignment_target(n, n_parent) {
            return;
        }
        // The callee of a call is NOT skipped here, unlike in Java or C#.
        // Go has one namespace: `f()` where `f` is a variable holding a
        // function IS a read of that variable. The `defs` lookup below is
        // what keeps a package-level function from being mistaken for one.
        let Some(path) = go_dotted_path(n, source) else {
            return;
        };
        if self.defs.contains_key(&path) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(path).or_default().push(line);
        }
    }

    /// Record a file-wide identifier as a read of a package-level variable,
    /// unless it is on the variable's own definition line or a function
    /// re-declares the name.
    fn record_package_read(&mut self, n: tree_sitter::Node, source: &str) {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            if go_identifier_is_not_a_package_read(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        let Some(&def_line) = self.defs.get(text) else {
            return;
        };
        // A function that binds the same name — as a parameter or as its own
        // local — is talking about ITS variable, not the module's. Counting it
        // claims a read that never happens, and invents a coupling between two
        // parts of the file that never touch.
        if super::name_is_shadowed_by_enclosing_fn(
            n,
            text,
            source,
            &["function_declaration", "method_declaration", "func_literal"],
            &[
                "parameter_declaration",
                "variadic_parameter_declaration",
                "short_var_declaration",
                "var_spec",
                "const_spec",
                "range_clause",
            ],
        ) {
            return;
        }
        let line = n.start_position().row as u32 + 1;
        if line == def_line {
            return;
        }
        self.uses.entry(text.to_string()).or_default().push(line);
    }

    /// The chains, ordered by definition line then name, each with its read
    /// lines sorted and de-duplicated.
    fn into_chains(self) -> Vec<crate::models::UseDefChain> {
        super::use_def_chains_from_maps(self.defs, self.def_sources, self.uses)
    }
}

/// True when `child` is the node `parent` holds in `field`.
fn is_field_child(parent: tree_sitter::Node, field: &str, child: tree_sitter::Node) -> bool {
    parent
        .child_by_field_name(field)
        .map(|f| f.id() == child.id())
        .unwrap_or(false)
}

/// True when an identifier is one of the names a defining statement of
/// `defining_kinds` declares or assigns — a definition, not a read.
fn go_is_declared_name(
    n: tree_sitter::Node,
    parent: tree_sitter::Node,
    defining_kinds: &[&str],
) -> bool {
    let owner = go_declaration_owner(parent);
    let ok = owner.kind();
    if !defining_kinds.contains(&ok) {
        return false;
    }
    let field = if ok == "var_spec" || ok == "const_spec" {
        "name"
    } else {
        "left"
    };
    owner
        .child_by_field_name(field)
        .map(|t| contains_node_id(t, n.id()))
        .unwrap_or(false)
}

/// True when a body identifier, seen from its parent, is not a read of a
/// variable: a name being defined, or a segment of a selector.
fn go_identifier_is_not_a_local_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    // LHS of an assign is a def — skip (recorded above). The names
    // sit inside an `expression_list`, so the declaration is the
    // grandparent; see `go_declaration_owner`.
    go_is_declared_name(n, parent, GO_LOCAL_DEFINING_KINDS)
        // No guard for a function or method NAME here: Go has no
        // nested named functions, so nothing inside a body can be one.
        // §M8 — identifiers inside a `selector_expression` are
        // handled at the outer node.
        || parent.kind() == "selector_expression"
}

/// True when a file-wide identifier, seen from its parent, is not a read of a
/// package-level variable: a name being defined, a function or method name,
/// or a segment of a selector.
fn go_identifier_is_not_a_package_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    if go_is_declared_name(n, parent, GO_PACKAGE_DEFINING_KINDS) {
        return true;
    }
    match parent.kind() {
        "function_declaration" | "method_declaration" => is_field_child(parent, "name", n),
        "selector_expression" => true,
        _ => false,
    }
}

/// True when a selector sits on the left of an assignment or short variable
/// declaration — a definition, recorded on the def side.
fn go_selector_is_assignment_target(
    n: tree_sitter::Node,
    n_parent: Option<tree_sitter::Node>,
) -> bool {
    // Walk up through `expression_list` wrappers since the Go
    // grammar nests LHS targets in a list.
    let mut cur = n_parent;
    while let Some(p) = cur {
        match p.kind() {
            "expression_list" => cur = p.up(),
            "assignment_statement" | "short_var_declaration" => {
                return p
                    .child_by_field_name("left")
                    .map(|l| contains_node_id(l, n.id()))
                    .unwrap_or(false);
            }
            _ => return false,
        }
    }
    false
}

/// True when the node with `target_id` is `root` or anywhere beneath it.
fn contains_node_id(root: tree_sitter::Node, target_id: usize) -> bool {
    // Explicit-stack DFS — a deep subtree would otherwise recurse per level.
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.id() == target_id {
            return true;
        }
        let mut cur = n.walk();
        for child in n.children(&mut cur) {
            stack.push(child);
        }
    }
    false
}

/// Define, at `def_line`, every name an assignment or declaration target
/// introduces — identifiers and selector paths, through list wrappers — keeping
/// the line of a name already defined.
fn collect_go_assignment_targets(
    node: tree_sitter::Node,
    source: &str,
    def_line: u32,
    defs: &mut std::collections::HashMap<String, u32>,
) {
    // Explicit stack — nested expression/identifier lists would otherwise recurse.
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => {
                let name = node_text(n, source).to_string();
                // `_` is Go's discard, not a variable: the language forbids
                // reading it. A chain for it is written-and-never-read by
                // construction, and every `_ = x` would raise one.
                if name != "_" && is_go_identifier(&name) {
                    defs.entry(name).or_insert(def_line);
                }
            }
            // §M8 — `obj.Field = value` / `s.State.User = req.Body`.
            "selector_expression" => {
                if let Some(path) = go_dotted_path(n, source) {
                    defs.entry(path).or_insert(def_line);
                }
            }
            "expression_list" | "identifier_list" => {
                let mut cur = n.walk();
                for child in n.children(&mut cur) {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
}

/// §M8 — Go dotted-path builder for `selector_expression` chains.
/// `obj.state.user` → `"obj.state.user"`. Returns `None` when the
/// base is not a plain identifier.
pub(crate) fn go_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent — a long `a.b.c.d…` selector chain would otherwise
    // recurse per segment and overflow the worker stack.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" => {
                let t = node_text(cur, source);
                if !is_go_identifier(t) {
                    return None;
                }
                parts.push(t);
                break;
            }
            "selector_expression" => {
                let field = cur.child_by_field_name("field")?;
                let field_name = node_text(field, source);
                if !is_go_identifier(field_name) {
                    return None;
                }
                parts.push(field_name);
                cur = cur.child_by_field_name("operand")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// True when `s` is a plain Go identifier: a letter or `_`, then letters,
/// digits or `_`.
fn is_go_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// Go visibility rule: an identifier is *exported* (Public) iff its first
/// rune is uppercase — Go has no visibility keyword. A lowercase (or `_`-
/// prefixed) first rune is package-private, which maps to
/// [`Visibility::Private`] (the `Visibility` enum has no `Package` arm).
///
/// Security invariant: never mark a genuinely-public symbol Private (a
/// false-private would drop a visibility-gated finding). When the name is
/// empty / ambiguous — no first rune to read — default to Public.
fn go_visibility(name: &str) -> Visibility {
    match name.chars().next() {
        Some(c) if c.is_uppercase() => Visibility::Public,
        Some(_) => Visibility::Private,
        None => Visibility::Public,
    }
}

/// §M3 + §M4 — argument flow for a Go `call_expression`.
fn extract_go_arg_flow(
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
        match child.kind() {
            "(" | ")" | "," => continue,
            "identifier" => {
                let name = node_text(child, source).to_string();
                if is_go_identifier(&name) {
                    positional.push(Some(name.clone()));
                    positional_contained.push(vec![name]);
                } else {
                    positional.push(None);
                    positional_contained.push(Vec::new());
                }
            }
            _ => {
                positional.push(None);
                let mut idents = collect_go_contained_identifiers(child, source);
                idents.sort();
                idents.dedup();
                positional_contained.push(idents);
            }
        }
    }

    ArgumentFlow {
        callee: callee_text.to_string(),
        line: call_node.start_position().row as u32 + 1,
        positional,
        positional_contained,
        keyword: BTreeMap::new(),
    }
}

/// §M5 — the Go binding of [`crate::parser::contained_with_paths`].
fn go_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_go_contained_identifiers,
        go_dotted_path,
        &["selector_expression"],
    )
}

/// §M4 — walk a Go argument sub-tree and collect identifiers, skipping
/// callee-name positions and selector tails (`pkg.Func` → `pkg`).
fn collect_go_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            let pk = parent.kind();
            // Skip callee name in nested `call_expression`.
            if pk == "call_expression"
                && parent
                    .child_by_field_name("function")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            // A selector tail needs no guard: `pkg.Func` gives its field as a
            // `field_identifier`, and only `identifier` nodes get this far. So
            // `pkg.Func` contributes `pkg`, which is the operand.
        }
        let text = node_text(n, source).to_string();
        if is_go_identifier(&text) {
            out.push(text);
        }
    });
    out
}

/// The first string-literal argument of a call, without its delimiters.
fn first_go_string_arg(args_node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        if child.kind() == "interpreted_string_literal" || child.kind() == "raw_string_literal" {
            let raw = node_text(child, source);
            return Some(strip_go_string_delimiters(raw).to_string());
        }
    }
    None
}

/// `s` without one pair of surrounding `"` or backtick delimiters; unchanged
/// when it has none.
fn strip_go_string_delimiters(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"') {
        return &s[1..s.len() - 1];
    }
    if bytes.len() >= 2 && (bytes[0] == b'`' && bytes[bytes.len() - 1] == b'`') {
        return &s[1..s.len() - 1];
    }
    s
}

/// The declared parameters of a Go function, in source order.
///
/// `extract_go_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_go_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(params_node) = func_node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut params: Vec<String> = Vec::new();
    let mut cur = params_node.walk();
    for child in params_node.children(&mut cur) {
        if child.kind() != "parameter_declaration"
            && child.kind() != "variadic_parameter_declaration"
        {
            continue;
        }
        // parameter_declaration may have one `name` or multiple sibling
        // identifiers before the `type` field.
        let mut name_seen = false;
        let mut inner = child.walk();
        for sub in child.children(&mut inner) {
            if sub.kind() == "identifier" {
                let t = node_text(sub, source).to_string();
                // Skip anonymous `_` blanks.
                if t == "_" {
                    params.push(String::new());
                } else {
                    params.push(t);
                }
                name_seen = true;
            }
        }
        if !name_seen {
            // Unnamed param ("_ T" shapes) still occupies an index.
            params.push(String::new());
        }
    }
    params
}

/// §M5 — Go: detect when a function returns one of its parameters.
///
/// Collects parameter names from the `parameters` field
/// (`parameter_list` containing `parameter_declaration` nodes — each may
/// have multiple names sharing one type). Walks `return_statement`
/// nodes; if the return has a single `expression_list` whose only child
/// is a bare identifier matching a parameter, record the index. Ignores
/// receiver parameters (those live under `receiver`, not `parameters`).
pub(crate) fn extract_go_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_go_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let Some(body) = func_node.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    crate::parser::walk_tree_pruned(
        body,
        &|n| matches!(n.kind(), "function_declaration" | "method_declaration"),
        &mut |n| {
            if n.kind() != "return_statement" || go_return_is_nested(n, body) {
                return;
            }
            record_go_returned_params(n, &params, source, &mut matched);
        },
    );
    matched.into_iter().collect()
}

/// True when a `return_statement` belongs to a callable nested inside `body`
/// (a func literal), so it is not the measured function's return.
fn go_return_is_nested(ret: tree_sitter::Node, body: tree_sitter::Node) -> bool {
    let mut parent = ret.up();
    while let Some(p) = parent {
        if p.id() == body.id() {
            return false;
        }
        if matches!(
            p.kind(),
            "function_declaration" | "method_declaration" | "func_literal"
        ) {
            return true;
        }
        parent = p.up();
    }
    false
}

/// Insert the index of every parameter a `return_statement` hands back as a
/// bare identifier.
fn record_go_returned_params(
    ret: tree_sitter::Node,
    params: &[String],
    source: &str,
    matched: &mut std::collections::BTreeSet<u32>,
) {
    // `return x` → child expression_list with 1 identifier.
    let mut cur = ret.walk();
    for child in ret.children(&mut cur) {
        if child.kind() != "expression_list" {
            continue;
        }
        // Single-child expression_list holding a bare identifier.
        let mut lc = child.walk();
        let items: Vec<tree_sitter::Node> = child.children(&mut lc).collect();
        // `return s, nil` — a value beside an error — is how Go
        // hands a parameter back. Only accepting a single returned
        // value misses nearly every pass-through the language has.
        for item in &items {
            if item.kind() != "identifier" {
                continue;
            }
            let text = node_text(*item, source);
            if let Some(idx) = params.iter().position(|p| p == text) {
                matched.insert(idx as u32);
            }
        }
    }
}

/// A regex pattern cut to 200 characters, the length every extractor reports.
fn cap200(s: &str) -> String {
    super::truncate_chars(s, 200)
}

/// Field names for a Go `struct_type` node (the `type` of a `type_spec`).
/// Walks `field_declaration_list → field_declaration`, collecting each named
/// field's `field_identifier`(s); for embedded fields (no name, only a type)
/// uses the type's last identifier (matching how a consumer refers to it).
/// Stored in the struct entity's `metadata["fields"]`.
fn go_struct_fields(struct_type: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(list) = go_field_declaration_list(struct_type) else {
        return out;
    };
    let mut cur = list.walk();
    for decl in list.named_children(&mut cur) {
        if decl.kind() == "field_declaration" {
            push_go_field_names(decl, source, &mut out);
        }
    }
    out
}

/// The `field_declaration_list` of a `struct_type`: its `body` field, or the
/// list child itself when the field is absent.
fn go_field_declaration_list<'a>(
    struct_type: tree_sitter::Node<'a>,
) -> Option<tree_sitter::Node<'a>> {
    if let Some(body) = struct_type.child_by_field_name("body") {
        return Some(body);
    }
    // Fallback: locate the field_declaration_list child directly.
    // Bind to a local Option first so the borrowing iterator (and its
    // cursor `c`) is dropped before the return — returning the Node out
    // of the iterator expression otherwise trips the borrow checker (E0597).
    let mut c = struct_type.walk();
    let found = struct_type
        .named_children(&mut c)
        .find(|n| n.kind() == "field_declaration_list");
    found
}

/// Push the field names one `field_declaration` declares: each named field,
/// or for an embedded field the last identifier of its type (`*pkg.Base` →
/// `Base`).
fn push_go_field_names(decl: tree_sitter::Node, source: &str, out: &mut Vec<serde_json::Value>) {
    // Named fields: one or more `name: field_identifier`.
    let mut had_name = false;
    let mut ncur = decl.walk();
    for nn in decl.children_by_field_name("name", &mut ncur) {
        had_name = true;
        out.push(serde_json::Value::String(node_text(nn, source).to_string()));
    }
    if had_name {
        return;
    }
    // Embedded field: no name, only a type — use the type's last identifier.
    let Some(ty) = decl.child_by_field_name("type") else {
        return;
    };
    let text = node_text(ty, source);
    let last = text
        .trim()
        .trim_start_matches('*')
        .rsplit('.')
        .next()
        .unwrap_or("")
        .trim();
    if !last.is_empty() {
        out.push(serde_json::Value::String(last.to_string()));
    }
}

/// Go enum idiom: a named scalar type whose values are a run of typed `const`s
/// (`type JobState int` + `const Pending JobState = iota` / `= 0` …). Go has no
/// `enum` keyword, so collect the const variants grouped by their type name, so
/// a `type_spec` for such a type can be emitted as an Enum (parity with the
/// languages that DO have an enum keyword). Within ONE `const_declaration` block,
/// a typed first spec sets the type for the following type-less `iota`
/// continuations; the blank identifier `_` is skipped.
fn go_const_variants_by_type(
    root: tree_sitter::Node,
    source: &str,
) -> std::collections::HashMap<String, Vec<serde_json::Value>> {
    let mut out: std::collections::HashMap<String, Vec<serde_json::Value>> =
        std::collections::HashMap::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            stack.push(ch);
        }
        if node.kind() == "const_declaration" {
            collect_go_const_block_variants(node, source, &mut out);
        }
    }
    out
}

/// Append the typed constants of one `const_declaration` block to `out`, each
/// under the type it carries or inherits from an earlier spec of the block.
fn collect_go_const_block_variants(
    block: tree_sitter::Node,
    source: &str,
    out: &mut std::collections::HashMap<String, Vec<serde_json::Value>>,
) {
    // Track the type carried down an `iota` block (type-less continuations
    // inherit the last explicit type in the same const_declaration).
    let mut current_type: Option<String> = None;
    let mut bc = block.walk();
    for spec in block.named_children(&mut bc) {
        if spec.kind() != "const_spec" {
            continue;
        }
        if let Some(t) = spec.child_by_field_name("type") {
            // Strip a package qualifier (`pkg.T` -> `T`) — muundo keys types
            // by simple name.
            let tt = node_text(t, source);
            current_type = Some(tt.rsplit('.').next().unwrap_or(tt).trim().to_string());
        }
        // A type node always has text, so `Some` is enough: there is no
        // empty-but-present type to guard against.
        let Some(ty) = &current_type else {
            continue; // untyped const not in an enum block
        };
        push_go_const_names(spec, ty, source, out);
    }
}

/// Push every name of one `const_spec` except `_` as a unit variant of `ty`.
fn push_go_const_names(
    spec: tree_sitter::Node,
    ty: &str,
    source: &str,
    out: &mut std::collections::HashMap<String, Vec<serde_json::Value>>,
) {
    let mut nc = spec.walk();
    for nm in spec.children_by_field_name("name", &mut nc) {
        let vname = node_text(nm, source).to_string();
        if vname == "_" {
            continue;
        }
        out.entry(ty.to_string())
            .or_default()
            .push(serde_json::json!({ "name": vname, "arity": "unit" }));
    }
}

/// Extract function, method, and type declarations from a Go parse tree.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    // Pre-pass: Go enum variants are a run of typed consts, not a syntactic enum
    // body — collect them grouped by type so a `type X int` with consts becomes
    // an Enum (see go_const_variants_by_type). Cross-node state, so it stays a
    // focused pass; the composite traversal reuses it via `entity_node`.
    let const_variants = go_const_variants_by_type(tree.root_node(), source);
    let mut scopes = go_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        entity_node(node, (source, file_path), entities, &const_variants, scopes);
    });
}

/// Per-node visitor behind [`extract_entities`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    entities: &mut Vec<Entity>,
    const_variants: &std::collections::HashMap<String, Vec<serde_json::Value>>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    // A function literal in a method is a method: its receiver is the
    // method's, captured.
    let closure = crate::parser::closure_entity(
        node,
        (source, file_path),
        scopes,
        &["method_declaration"],
        || extract_go_parameters(node, source),
    );
    if let Some(closure) = closure {
        entities.push(closure);
        return;
    }
    match node.kind() {
        "function_declaration" => push_go_callable_entity(
            node,
            source,
            file_path,
            entities,
            EntityKind::Function,
            None,
        ),
        "method_declaration" => {
            // The receiver is the scope — through the SHARED helper, which
            // is also what names the caller of every call inside this
            // method. Two copies of this rule is how the entity came out as
            // `file.go::Service::Do` while its own calls were filed under
            // `file.go::Do`, naming a caller that is not an entity.
            let scope = super::receiver_scope_name(node, source);
            push_go_callable_entity(node, source, file_path, entities, EntityKind::Method, scope)
        }
        "type_spec" => push_go_type_entity(node, source, file_path, entities, const_variants),
        "method_elem" => push_go_interface_method(node, source, file_path, entities),
        _ => {}
    }
}

/// The entity of a method an INTERFACE declares and no body implements here.
///
/// `type Shape interface{ area() int }` is the only declaration of `area` a
/// tree may hold, and `s.area()` on a `Shape` reaches it. Reading only
/// `func` declarations left every call on an interface naming something muundo
/// had never heard of — the same gap Rust's trait methods and Ada's spec
/// subprograms had.
fn push_go_interface_method(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    let scope = enclosing_go_type_name(node, source);
    let called = node_text(name, source).to_string();
    push_go_callable_entity_named(node, source, file_path, entities, &called, scope.as_deref());
}

/// The name of the `type X interface { … }` a node sits inside.
fn enclosing_go_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = node.up();
    while let Some(current) = at {
        if current.kind() == "type_spec" {
            let name = current.child_by_field_name("name")?;
            return Some(node_text(name, source).to_string());
        }
        at = current.up();
    }
    None
}

/// The entity of a callable declared without a body, under the type that
/// declares it.
fn push_go_callable_entity_named(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    name: &str,
    scope: Option<&str>,
) {
    entities.push(Entity {
        name: name.to_string(),
        qualified_name: qualified_name(file_path, scope, name),
        entity_type: EntityKind::Method,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: go_visibility(name),
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        parameters: extract_go_parameters(node, source),
        returns_args: Vec::new(),
    });
}

/// Push the entity for a named function or method, qualified by `scope` (a
/// method's receiver type), with its body features and parameters.
fn push_go_callable_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    entity_type: EntityKind,
    scope: Option<&str>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let qname = qualified_name(file_path, scope, &name);
    entities.push(Entity {
        name: name.clone(),
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: go_visibility(&name),
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: Some(extract_go_body_features(node, &name, source)),
        entry_point: None,
        parameters: extract_go_parameters(node, source),
        returns_args: extract_go_returns_args(node, source),
    });
}

/// Push the entity for a `type_spec` that declares a struct, an interface or
/// an enum-like scalar type; a plain type alias yields none.
fn push_go_type_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    const_variants: &std::collections::HashMap<String, Vec<serde_json::Value>>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    let Some(entity_type) = go_type_spec_kind(node, &name, source, const_variants, &mut metadata)
    else {
        return;
    };
    let qname = qualified_name(file_path, None, &name);
    // Compute before the push: `name` is moved into the struct below.
    let visibility = go_visibility(&name);
    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility,
        documented: None,
        non_production: None,
        metadata: metadata.into(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    });
}

/// The entity kind a `type_spec` declares, filling `metadata` with its fields
/// or variants. `None` for a type that is not reported: a plain alias, or any
/// other type expression.
fn go_type_spec_kind(
    node: tree_sitter::Node,
    name: &str,
    source: &str,
    const_variants: &std::collections::HashMap<String, Vec<serde_json::Value>>,
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<EntityKind> {
    let kind = node
        .child_by_field_name("type")
        .map(|t| t.kind())
        .unwrap_or("");
    match kind {
        "struct_type" => {
            if let Some(struct_type) = node.child_by_field_name("type") {
                insert_go_struct_fields(struct_type, source, metadata);
            }
            Some(EntityKind::Struct)
        }
        "interface_type" => Some(EntityKind::Interface),
        // A named SCALAR type (`type JobState int`, `type Color
        // string`, …) is Go's enum idiom WHEN a run of consts is
        // typed with it — emit it as an Enum with those variants
        // (Go has no enum keyword; this gives it parity).
        "type_identifier" | "qualified_type" => {
            // An entry exists only because a variant was pushed
            // into it, so a present entry is never empty. No entry: a
            // plain type alias, not an enum.
            let vs = const_variants.get(name)?;
            metadata.insert("variants".to_string(), serde_json::Value::Array(vs.clone()));
            Some(EntityKind::Enum)
        }
        _ => None,
    }
}

/// Store a struct's `fields` and their exported subset `pub_fields` in the
/// entity metadata, each only when non-empty.
fn insert_go_struct_fields(
    struct_type: tree_sitter::Node,
    source: &str,
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
) {
    let fields = go_struct_fields(struct_type, source);
    if fields.is_empty() {
        return;
    }
    // pub_fields: the EXPORTED subset (first rune
    // uppercase), a plain array of field-NAME strings.
    // Lets the multilang compile-repair directive steer
    // codegen to accessors instead of private fields.
    // Same non-empty guard as `fields`; `fields` itself
    // is left untouched (many tests assert its content).
    let pub_fields: Vec<serde_json::Value> = fields
        .iter()
        .filter(|f| {
            f.as_str()
                .and_then(|s| s.chars().next())
                .map(|c| c.is_uppercase())
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    metadata.insert("fields".to_string(), serde_json::Value::Array(fields));
    if !pub_fields.is_empty() {
        metadata.insert(
            "pub_fields".to_string(),
            serde_json::Value::Array(pub_fields),
        );
    }
}

/// §M7 — Go: package-level variable use-def chains.
///
/// Collects package-level `var X = …` / `X := …` (in
/// `source_file → var_declaration → var_spec`) and every subsequent
/// use of those names across the file.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    if root.kind() != "source_file" {
        return;
    }

    let mut use_defs = GoUseDefs::default();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "var_declaration" || child.kind() == "const_declaration" {
            use_defs.define_package_specs(child, source);
        }
    }
    if use_defs.defs.is_empty() {
        return;
    }

    walk_tree(root, &mut |n| use_defs.record_package_read(n, source));
    chains.extend(use_defs.into_chains());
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

/// The names a Go file imports packages under, where it chose one:
/// `import st "example.com/depot/store"` makes `st.Count()` a call on that
/// package. A package imported under its own name is found by its last
/// segment, which the analyzer already reads; `_` binds no name. `.` binds
/// every exported name of the package in the file, unqualified — kept with
/// the star imports, which mean the same.
pub(crate) fn collect_go_import_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> super::ImportBindings {
    let mut out = super::ImportBindings::default();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "import_spec" {
            return;
        }
        let (Some(name), Some(path)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("path"),
        ) else {
            return;
        };
        let module = node_text(path, source).trim_matches('"').trim_matches('`');
        match name.kind() {
            "package_identifier" => {
                out.receivers
                    .insert(node_text(name, source).to_string(), module.to_string());
            }
            "dot" => out.star_imports.push(module.to_string()),
            _ => {}
        }
    });
    out
}

/// Per-node visitor behind [`extract_imports`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal.
pub(crate) fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    if node.kind() == "import_spec" {
        if let Some(path_node) = node.child_by_field_name("path") {
            let target = node_text(path_node, source)
                .trim_matches('"')
                .trim_matches('`')
                .to_string();
            if !target.is_empty() {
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

/// Extract function call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    // Scope attribution comes from the walk-maintained tracker — the previous
    // per-call ancestor climb re-derived the same chain for every call.
    let mut scopes = go_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        call_node(node, source, file_path, call_edges, scopes);
    });
}

/// Per-node visitor behind [`extract_calls`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    if node.kind() == "call_expression" {
        if let Some(func_node) = node.child_by_field_name("function") {
            let written = super::called_expression_text(func_node, source);
            // `go func() { … }()` and `defer func() { … }()` call the closure
            // they write: its name is the callee, the text what it wrote.
            let (callee, wrote) = match scopes.closure_called_on_the_spot(func_node) {
                Some(closure) => (closure, Some(written)),
                None => (written, None),
            };
            let caller = scopes
                .enclosing_function_qualified(node)
                .unwrap_or_else(|| format!("{}::<module>", file_path));
            call_edges.push(CallEdge {
                caller,
                callee,
                file_path: file_path.to_string(),
                line_number: super::call_site_line(node),
                resolution: None,
                resolved_by: None,
                placed_by: None,
                wrote,
                column: Some(super::call_site_column(node)),
                declaration_line: None,
                open_reason: None,
            });
        }
    }
}

/// Single-pass composite extraction: entities + imports + calls collected in
/// ONE traversal (the const-variant pre-pass keeps its own focused walk — it
/// aggregates CROSS-NODE state the main walk then consumes per node). Each
/// per-node visitor is the same function the focused extractors dispatch, so
/// the two shapes cannot drift.
pub fn extract_core_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    dependencies: &mut Vec<Dependency>,
    call_edges: Option<&mut Vec<CallEdge>>,
) {
    let const_variants = go_const_variants_by_type(tree.root_node(), source);
    let mut scopes = go_scope_tracker(source, file_path);
    match call_edges {
        Some(calls) => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, (source, file_path), entities, &const_variants, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
                call_node(node, source, file_path, calls, scopes);
            })
        }
        None => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, (source, file_path), entities, &const_variants, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
            })
        }
    }
}

/// Emit an `extends` edge for every type a struct EMBEDS:
/// `type Sub struct { lib.Base }` gives `Sub` every method of `Base`, so a
/// change to `Base` reaches `Sub` the way a change to a base class reaches
/// its subclass. Go calls it embedding, not inheritance; the edge is the
/// same, and its target is the type as written (`lib.Base`, `*Base`
/// without its star).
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
    if node.kind() != "type_spec" {
        return;
    }
    let (Some(name), Some(struct_type)) = (
        node.child_by_field_name("name"),
        node.child_by_field_name("type")
            .filter(|t| t.kind() == "struct_type"),
    ) else {
        return;
    };
    let Some(list) = go_field_declaration_list(struct_type) else {
        return;
    };
    let sub = qualified_name(file_path, None, node_text(name, source));
    let mut cursor = list.walk();
    for decl in list.named_children(&mut cursor) {
        let mut names = decl.walk();
        let embedded = decl.kind() == "field_declaration"
            && decl
                .children_by_field_name("name", &mut names)
                .next()
                .is_none();
        let Some(ty) = decl.child_by_field_name("type").filter(|_| embedded) else {
            continue;
        };
        dependencies.push(Dependency::declared(
            sub.clone(),
            node_text(ty, source)
                .trim()
                .trim_start_matches('*')
                .to_string(),
            DependencyType::Extends,
            DependencyStrength::Strong,
        ));
    }
}

/// Extract HTTP state-flow points from a Go parse tree.
///
/// Implements three idioms that cover the vast majority of Go web / middleware code:
///
/// 1. `context.WithValue(parent, key, value)` → [`StateFlowType::Inject`].
///    The `type_name` is the textual form of the second argument (the key).
///    Resolving the true Go type of the value would require full type inference,
///    which is out of scope; using the key identifier is the idiomatic debug/trace
///    artifact developers reach for.
/// 2. `ctx.Value(key)` → [`StateFlowType::Extract`]. Matches any `.Value(…)` call
///    with exactly one argument — the `ctx`/`context.Context` receiver naming is
///    a strong enough convention that false positives are rare in practice. The
///    `type_name` is the key argument text.
/// 3. `r.Header.Get("X-Foo")` / `req.Header.Get(…)` → [`StateFlowType::HeaderRead`].
///    Matches `.Header.Get(…)` chains. The `type_name` is the literal header string
///    when the argument is a string literal; otherwise the raw argument text.
///
/// Known limitations:
/// - Map-style header access (`r.Header["X-Foo"]`) is NOT captured. Go's AST
///   represents this as an `index_expression`, not a `call_expression`; adding
///   support is straightforward but deferred until real-world usage demands it.
/// - `context.WithValue` called through an alias (e.g. `myctx.WithValue`) is not
///   matched — we only look for the canonical dotted name.
/// - Typed-context helper methods (`ctx.TenantID()` etc.) are not recognised as
///   Extract points; they look like ordinary calls and would require per-project
///   configuration to distinguish.
pub fn extract_state_flow(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut seen: std::collections::HashSet<(u32, String)> = std::collections::HashSet::new();
    let mut scopes = go_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        if node.kind() != "call_expression" {
            return;
        }
        let Some(func_node) = node.child_by_field_name("function") else {
            return;
        };
        let args_node = node.child_by_field_name("arguments");
        let Some(found) = go_state_flow_match(func_node, args_node, source) else {
            return;
        };
        let line = node.start_position().row as u32 + 1;
        if !seen.insert((line, found.dedupe_kind.to_string())) {
            return;
        }
        state_flow_points.push(StateFlowPoint {
            flow_type: found.flow_type,
            type_name: found.type_name,
            file_path: file_path.to_string(),
            line_number: line,
            // A flow in `go func() { ctx.Value(k) … }()` is the closure's, as
            // the calls written there are.
            enclosing_function: scopes
                .enclosing_function_qualified(node)
                .unwrap_or_else(|| format!("{}::<module>", file_path)),
            signals: crate::models::StateFlowSignals::go_context(found.key_is_string_literal),
        });
    });
}

/// One state-flow idiom recognised at a call, before its enclosing function is
/// looked up — that lookup climbs the tree, so it waits until the point is
/// known not to be a duplicate.
struct GoStateFlowMatch {
    /// Which idiom matched.
    flow_type: StateFlowType,
    /// The de-duplication key beside the line: one point per idiom per line.
    dedupe_kind: &'static str,
    /// The key or header name, without string delimiters.
    type_name: String,
    /// Whether the key was written as a string literal.
    key_is_string_literal: bool,
}

/// The state-flow idiom a call's function and arguments match, if any. The
/// three idioms are exclusive: each is decided by a different callee name.
fn go_state_flow_match(
    func_node: tree_sitter::Node,
    args_node: Option<tree_sitter::Node>,
    source: &str,
) -> Option<GoStateFlowMatch> {
    // Pattern 1: context.WithValue(parent, key, value) -> Inject
    if node_text(func_node, source) == "context.WithValue" {
        // 3rd positional argument text = the value's key context; we use the
        // 2nd arg (the key) as type_name since it best identifies what was stored.
        let positional = positional_args(args_node?);
        let key = *positional.get(1)?;
        return Some(go_context_key_match(
            StateFlowType::Inject,
            "inject",
            key,
            source,
        ));
    }

    // selector_expression function: <operand>.<field>
    if func_node.kind() != "selector_expression" {
        return None;
    }
    let field_text = func_node
        .child_by_field_name("field")
        .map(|f| node_text(f, source))
        .unwrap_or("");
    match field_text {
        // Pattern 3: <expr>.Header.Get("X-Foo") -> HeaderRead
        "Get" => go_header_read_match(func_node, args_node, source),
        // Pattern 2: <something>.Value(key) -> Extract (context.Context idiom)
        "Value" => {
            let key = go_single_positional_arg(args_node)?;
            Some(go_context_key_match(
                StateFlowType::Extract,
                "extract",
                key,
                source,
            ))
        }
        _ => None,
    }
}

/// A `<expr>.Header.Get(name)` call with exactly one argument, as a header
/// read named by that argument.
fn go_header_read_match(
    func_node: tree_sitter::Node,
    args_node: Option<tree_sitter::Node>,
    source: &str,
) -> Option<GoStateFlowMatch> {
    // operand is a selector_expression whose field == "Header".
    let op = func_node.child_by_field_name("operand")?;
    if op.kind() != "selector_expression" {
        return None;
    }
    let inner_field = op
        .child_by_field_name("field")
        .map(|f| node_text(f, source))
        .unwrap_or("");
    if inner_field != "Header" {
        return None;
    }
    let header = go_single_positional_arg(args_node)?;
    Some(GoStateFlowMatch {
        flow_type: StateFlowType::HeaderRead,
        dedupe_kind: "header_read",
        type_name: strip_string_quotes(node_text(header, source)),
        key_is_string_literal: true,
    })
}

/// The one positional argument of a call, or `None` when it has no argument
/// list or a different number of arguments.
fn go_single_positional_arg(args_node: Option<tree_sitter::Node>) -> Option<tree_sitter::Node> {
    let positional = positional_args(args_node?);
    if positional.len() == 1 {
        Some(positional[0])
    } else {
        None
    }
}

/// A context inject or extract point keyed by `key`, recording whether the
/// key was a string literal.
fn go_context_key_match(
    flow_type: StateFlowType,
    dedupe_kind: &'static str,
    key: tree_sitter::Node,
    source: &str,
) -> GoStateFlowMatch {
    let raw_key = node_text(key, source).trim();
    let key_is_string_literal = raw_key.starts_with('"') || raw_key.starts_with('`');
    // The key names the thing stored. Keeping its quotes makes
    // `"tenant"` a different type from `tenant`, so one flow
    // reads as two — and the header case one file over already
    // strips them.
    GoStateFlowMatch {
        flow_type,
        dedupe_kind,
        type_name: strip_go_string_delimiters(raw_key).to_string(),
        key_is_string_literal,
    }
}

/// Return positional argument nodes inside an `argument_list`, skipping
/// punctuation and comments.
fn positional_args(args: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut out = Vec::new();
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        match child.kind() {
            "(" | ")" | "," | "comment" => continue,
            _ => out.push(child),
        }
    }
    out
}

/// Strip surrounding Go string-literal quotes (both `"` and `` ` ``) if present.
fn strip_string_quotes(s: &str) -> String {
    let trimmed = s.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('`') && trimmed.ends_with('`') && trimmed.len() >= 2)
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Every name whose TYPE the source writes, with the region it holds in.
///
/// Go writes the type of every parameter, of the receiver a method hangs off,
/// and of every struct field. `o.Make()` on a parameter declared `o Outer` is
/// then answerable without tracking a single value, exactly as it is in Java.
///
/// `x := Outer{}` counts too: a composite literal names its type as plainly as
/// a declaration does. `x := f()` does not — that is the chain rule's work.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        match node.kind() {
            // `cmds ...*Command` holds `Command`s, read as the element, as
            // `[]*Command` is.
            "parameter_declaration" | "variadic_parameter_declaration" => {
                push_declared(node, source, &mut found)
            }
            "var_spec" | "const_spec" => push_declared(node, source, &mut found),
            "field_declaration" => push_field(node, source, &mut found),
            "short_var_declaration" => push_built(node, source, &mut found),
            _ => {}
        };
    });
    found
}

/// A parameter, a receiver, a `var` or a `const`: a list of names and one type.
fn push_declared(
    node: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let Some(region) = go_region(
        node,
        &["function_declaration", "method_declaration", "block"],
    ) else {
        return;
    };
    let Some(written) = node.child_by_field_name("type") else {
        return;
    };
    let Some(named) = a_go_type_written(written, source) else {
        return;
    };
    for name in declared_names(node, source, written) {
        found.push((region.0, region.1, name, named.clone()));
    }
}

/// The package's variables filled by a call of the package's own function:
/// `var CommandLine = NewFlagSet(os.Args[0], ExitOnError)` is `("CommandLine",
/// "NewFlagSet")`, and what that function returns is what the variable holds
/// in every file of the package.
pub(crate) fn collect_package_vars(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut walker = tree.root_node().walk();
    for declaration in tree.root_node().named_children(&mut walker) {
        if declaration.kind() != "var_declaration" {
            continue;
        }
        crate::parser::walk_tree(declaration, &mut |spec| {
            if spec.kind() != "var_spec" || spec.child_by_field_name("type").is_some() {
                return;
            }
            let (Some(name), Some(value)) = (
                spec.child_by_field_name("name"),
                spec.child_by_field_name("value")
                    .and_then(|v| v.named_child(0)),
            ) else {
                return;
            };
            let called = value
                .child_by_field_name("function")
                .filter(|f| value.kind() == "call_expression" && f.kind() == "identifier");
            if let Some(called) = called {
                found.push((
                    node_text(name, source).to_string(),
                    node_text(called, source).to_string(),
                ));
            }
        });
    }
    found
}

/// The type a Go declaration writes, with its PACKAGE where it names one:
/// `*goflag.FlagSet` is `goflag/FlagSet`, the standard library's, and not the
/// `FlagSet` pflag declares. The analysis drops the package where it is one
/// of the tree's. A pointer, a slice, an array, a channel or `...T` names its
/// element.
fn a_go_type_written(written: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = written;
    while matches!(
        at.kind(),
        "pointer_type"
            | "slice_type"
            | "array_type"
            | "channel_type"
            | "variadic_type"
            | "parenthesized_type"
    ) {
        at = at
            .child_by_field_name("element")
            .or_else(|| at.child_by_field_name("value"))
            .or_else(|| at.named_children(&mut at.walk()).last())?;
    }
    if at.kind() == "qualified_type" {
        let package = at.child_by_field_name("package")?;
        let name = at.child_by_field_name("name")?;
        // `/`, NOT `.`: a dotted type name is read elsewhere as a type nested
        // in another, `CodeBlock.Builder`, and cut to its last part.
        return Some(format!(
            "{}/{}",
            node_text(package, source),
            node_text(name, source)
        ));
    }
    crate::parser::bare_type_name(written, source)
}

/// Every struct field with the type it is written with, as `(struct, field,
/// type)`: `type Command struct { commands []*Command }` gives `(Command,
/// commands, Command)`, the slice read as its element.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "field_declaration" {
            return;
        }
        let Some(owner) = owning_struct_name(node, source) else {
            return;
        };
        let Some(written) = node.child_by_field_name("type") else {
            return;
        };
        let Some(named) = a_go_type_written(written, source) else {
            return;
        };
        for name in declared_names(node, source, written) {
            found.push((owner.clone(), name, named.clone()));
        }
    });
    found
}

/// Every NAMED COLLECTION type: `(the type, its element)`.
///
/// `type commandSorterByName []*Command` is a type of its own — it declares
/// `Less` and `Len` — and its element is a `Command`: `s[i].Name()` on one is
/// `Command.Name`. Slices, arrays and maps (the value).
pub(crate) fn collect_collection_types(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "type_spec" {
            return;
        }
        let (Some(name), Some(written)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("type"),
        ) else {
            return;
        };
        if !matches!(written.kind(), "slice_type" | "array_type" | "map_type") {
            return;
        }
        if let Some(element) = crate::parser::bare_type_name(written, source) {
            found.push((node_text(name, source).to_string(), element));
        }
    });
    found
}

/// The name of the `type X struct {…}` a field declaration sits in.
fn owning_struct_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = node.up();
    while let Some(current) = at {
        if current.kind() == "type_spec" {
            return current
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string());
        }
        at = current.up();
    }
    None
}

/// A struct's field reaches its whole FILE, the way a Rust field does: the
/// struct and the methods that read it live in one file in Go by convention.
fn push_field(node: tree_sitter::Node, source: &str, found: &mut Vec<(u32, u32, String, String)>) {
    let Some(region) = go_region(node, &["source_file"]) else {
        return;
    };
    let Some(written) = node.child_by_field_name("type") else {
        return;
    };
    let Some(named) = a_go_type_written(written, source) else {
        return;
    };
    for name in declared_names(node, source, written) {
        found.push((region.0, region.1, name, named.clone()));
    }
}

/// `x := Outer{}` — a composite literal writes its type on the right.
fn push_built(node: tree_sitter::Node, source: &str, found: &mut Vec<(u32, u32, String, String)>) {
    let Some(region) = go_region(
        node,
        &["block", "function_declaration", "method_declaration"],
    ) else {
        return;
    };
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    let mut names = left.walk();
    let mut values = right.walk();
    for (name, value) in left
        .named_children(&mut names)
        .zip(right.named_children(&mut values))
    {
        // `&Outer{}` builds the same thing one `&` further in.
        let value = match value.kind() {
            "unary_expression" => value.named_child(0).unwrap_or(value),
            _ => value,
        };
        if value.kind() != "composite_literal" {
            continue;
        }
        let Some(named) = value
            .child_by_field_name("type")
            .and_then(|t| a_go_type_written(t, source))
        else {
            continue;
        };
        found.push((
            region.0,
            region.1,
            node_text(name, source).to_string(),
            named,
        ));
    }
}

/// The identifiers a declaration binds, which are its named children before
/// the type.
fn declared_names(
    node: tree_sitter::Node,
    source: &str,
    written: tree_sitter::Node,
) -> Vec<String> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        // A STRUCT FIELD is a `field_identifier`, not an `identifier`. Reading
        // only the second kind meant `type Holder struct{ part Inner }`
        // recorded nothing, and `h.part.deep()` had no receiver type.
        .filter(|child| {
            matches!(child.kind(), "identifier" | "field_identifier")
                && child.start_byte() < written.start_byte()
        })
        .map(|child| node_text(child, source).to_string())
        .collect()
}

/// The lines the nearest enclosing scope of one of these kinds spans.
fn go_region(node: tree_sitter::Node, kinds: &[&str]) -> Option<(u32, u32)> {
    crate::parser::enclosing_region(node, kinds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    /// Go has no exceptions, so `swallowed_exceptions` was zero for every Go
    /// function — the field existed and the language's own equivalent went
    /// unrecorded. A bare `recover()` stops a panic and tells nobody, which is
    /// a catch block that does nothing.
    #[test]
    fn go_a_bare_recover_is_a_swallowed_panic() {
        let src = "package m\n\
                   func F(a int) int {\n\
                   \tdefer func() { recover() }()\n\
                   \treturn a\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.go", &mut entities);
        let f = entities.iter().find(|e| e.name == "F").expect("F");
        assert_eq!(
            f.body_features.as_ref().expect("body").swallowed_exceptions,
            1
        );
    }

    #[test]
    fn go_type_declarations_become_the_right_kind_and_a_method_names_its_receiver() {
        // Four shapes Go has and the kinds they map to. A consumer filters on
        // the kind, so reading an interface as a struct loses it from every
        // question asked about interfaces — the entity is still there, which is
        // why nothing looks wrong.
        let src = "package main\n\ntype Reader interface {\n    Read() int\n}\n\ntype Point struct {\n    X int\n}\n\ntype Plain int\n\ntype State int\n\nconst (\n    Idle State = iota\n    Busy\n)\n\nfunc (p *Point) Set(v int) { p.X = v }\n\nfunc (p Point) Get() int { return p.X }\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.go", &mut es);
        let find = |n: &str| {
            es.iter().find(|e| e.name == n).unwrap_or_else(|| {
                panic!(
                    "no {n}: {:?}",
                    es.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()
                )
            })
        };

        assert_eq!(find("Reader").entity_type, EntityKind::Interface);
        assert_eq!(find("Reader").line_number, 3);
        assert_eq!(find("Point").entity_type, EntityKind::Struct);
        assert_eq!(find("Point").line_number, 7);

        // Go has no enum keyword. A named scalar type WITH a run of consts
        // typed by it is the idiom, and it becomes an Enum carrying them.
        assert_eq!(find("State").entity_type, EntityKind::Enum);
        assert!(find("State").metadata.contains_key("variants"));
        // …and one WITHOUT is not an enum, and not an entity at all. Emitting
        // it as an empty enum would put a type with no values into every
        // question asked about enums.
        assert!(
            !es.iter().any(|e| e.name == "Plain"),
            "a named scalar with no consts is not an enum: {:?}",
            es.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        );

        // A method is named through the type it hangs off, and a POINTER
        // receiver names the same type as a value receiver. Keeping the `*`
        // would split one type's methods across two names, so half of them
        // would never join their type.
        assert_eq!(
            find("Set").qualified_name,
            "a.go::Point::Set",
            "`*Point` is `Point`"
        );
        assert_eq!(find("Get").qualified_name, "a.go::Point::Get");
        assert_eq!(find("Set").line_number, 20);
        assert_eq!(find("Get").line_number, 22);
    }

    #[test]
    fn go_a_string_literal_gives_up_exactly_its_delimiters() {
        // Route paths and struct tags arrive as literals. Keeping the
        // delimiters makes every comparison against them fail; stripping a
        // character from something that is NOT delimited eats a real one.
        assert_eq!(strip_go_string_delimiters("\"x\""), "x");
        assert_eq!(
            strip_go_string_delimiters("`y`"),
            "y",
            "Go's raw string form"
        );
        assert_eq!(
            strip_go_string_delimiters("z"),
            "z",
            "undelimited is left alone"
        );
        // A LONE delimiter is one byte, not a pair — `[1..len-1]` of it would
        // be nonsense or a panic.
        assert_eq!(strip_go_string_delimiters("\""), "\"");
        assert_eq!(strip_go_string_delimiters("`"), "`");
        assert_eq!(strip_go_string_delimiters(""), "");
        // Exactly two IS a pair, and gives the empty string.
        assert_eq!(strip_go_string_delimiters("\"\""), "");
        // Delimited at one end only is not delimited.
        assert_eq!(strip_go_string_delimiters("\"unbal"), "\"unbal");
        assert_eq!(strip_go_string_delimiters("unbal\""), "unbal\"");
    }

    #[test]
    fn go_the_returned_parameter_is_found_by_position_whatever_the_signature() {
        // §M5 — which parameter a function hands back is what carries a value
        // THROUGH it instead of stopping at it. The POSITION is what matters,
        // so any parameter form that is miscounted moves the answer onto a
        // different parameter — worse than no answer, because it is confidently
        // wrong.
        let ra = |src: &str, name: &str| -> Vec<u32> {
            let tree = parse(src);
            let mut es = Vec::new();
            extract_entities(&tree, src, "a.go", &mut es);
            es.iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("no {name}"))
                .returns_args
                .clone()
        };

        // A BLANK parameter still occupies its position.
        assert_eq!(
            ra(
                "package main\n\nfunc F(_ int, b int) int { return b }\n",
                "F"
            ),
            vec![1]
        );
        // A VARIADIC parameter is a parameter, and the one before it keeps
        // index 0.
        assert_eq!(
            ra(
                "package main\n\nfunc G(a int, rest ...int) int { return a }\n",
                "G"
            ),
            vec![0]
        );
        // `a, b int` declares TWO parameters sharing one type.
        assert_eq!(
            ra("package main\n\nfunc H(a, b int) int { return b }\n", "H"),
            vec![1]
        );
        // Returning something that is not a parameter is an empty list, and
        // that means "returns something of its own", not "unknown".
        assert_eq!(
            ra("package main\n\nfunc I(a int) int { return 0 }\n", "I"),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn go_package_level_vars_and_consts_are_tracked_and_export_follows_the_case() {
        // A package-level `var` or `const` is state every function in the
        // package can reach — the widest path a value takes through a Go
        // package. These chains say where it is set and where it is read.
        let src = "package main\n\nvar Limit = 10\n\nconst MaxN = 5\n\nfunc Use() int {\n    Limit = 1\n    return Limit + MaxN\n}\n\ntype Point struct {\n    X int\n}\n\nfunc (p Point) Get() int { return p.X }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);

        let by = |n: &str| {
            chains
                .iter()
                .find(|c| c.variable == n)
                .unwrap_or_else(|| panic!("no chain for {n}: {chains:?}"))
        };
        assert_eq!(by("Limit").def_line, 3, "the `var` declares it");
        assert_eq!(
            by("MaxN").def_line,
            5,
            "a `const` declares it too — miss it and every constant vanishes"
        );
        // Line 8 WRITES `Limit`; line 9 reads it. A write is not a read, or a
        // variable that is only ever assigned looks read.
        assert_eq!(by("Limit").use_lines, vec![9]);
        assert_eq!(by("MaxN").use_lines, vec![9]);

        let mut es = Vec::new();
        extract_entities(&tree, src, "a.go", &mut es);
        let find = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
        };

        assert_eq!(find("Use").line_number, 7);
        assert_eq!(find("Point").line_number, 12);
        assert_eq!(find("Point").entity_type, EntityKind::Struct);
        assert_eq!(find("Get").line_number, 16);
        assert_eq!(
            find("Get").entity_type,
            EntityKind::Method,
            "a receiver makes it a method"
        );

        // Go's visibility rule is the CASE of the first letter, and nothing
        // else. Reading it wrong publishes every internal helper, or hides the
        // package's whole API.
        assert_eq!(
            find("Use").visibility,
            Visibility::Public,
            "upper-case is exported"
        );
        let src = "package main\n\nfunc helper() int { return 0 }\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.go", &mut es);
        assert_eq!(
            es.iter()
                .find(|e| e.name == "helper")
                .expect("helper")
                .visibility,
            Visibility::Private,
            "lower-case is package-private",
        );
    }

    #[test]
    fn go_what_flows_into_a_call_the_parameter_returned_and_a_const_enum() {
        // Argument flow says a value reached a call; `returns_args` says which
        // parameter comes back out, which is what carries a value THROUGH a
        // function instead of stopping at it. Both are per position, so losing
        // an entry moves a value onto the wrong parameter.
        let src = "package main\n\
                   \n\
                   func Pick(a int, b int, r Rec) int {\n\
                   \x20   sink(a)\n\
                   \x20   sink(a + b)\n\
                   \x20   sink(r.Field)\n\
                   \x20   sink(g(a))\n\
                   \x20   sink(42)\n\
                   \x20   return b\n\
                   }\n\
                   \n\
                   type Color int\n\
                   \n\
                   const (\n\
                   \x20   Red Color = iota\n\
                   \x20   Green\n\
                   )\n";
        let bf = body_of(src, "Pick");
        let at = |line: u32| -> &crate::models::ArgumentFlow {
            bf.argument_flows
                .iter()
                .find(|f| f.line == line && f.callee == "sink")
                .unwrap_or_else(|| panic!("no `sink` call on line {line}"))
        };

        assert_eq!(
            at(4).positional,
            vec![Some("a".to_string())],
            "a bare variable"
        );
        assert_eq!(at(5).positional, vec![None], "`a + b` is not one variable");
        assert_eq!(
            at(5).positional_contained,
            vec![vec!["a".to_string(), "b".to_string()]],
            "both operands flow in",
        );
        // A selector contributes the RECEIVER, not the field: a field is not a
        // variable, and listing it puts a name in the flow no assignment can
        // ever match.
        assert_eq!(at(6).positional_contained, vec![vec!["r".to_string()]]);
        // A nested call contributes its ARGUMENTS, not its callee.
        assert_eq!(at(7).positional_contained, vec![vec!["a".to_string()]]);
        // A literal carries nothing: an empty list, not a missing position.
        assert_eq!(at(8).positional_contained, vec![Vec::<String>::new()]);
        // …and the nested call is a call in its own right.
        let inner = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "g")
            .expect("nested call");
        assert_eq!(inner.line, 7);

        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.go", &mut es);
        let pick = es.iter().find(|e| e.name == "Pick").expect("the function");
        assert_eq!(pick.line_number, 3);
        assert_eq!(
            pick.returns_args,
            vec![1],
            "`return b` is the parameter at index 1"
        );

        // A named type with a `const … = iota` block is an enum, and its
        // variants come from the block. Without them, every question asked
        // about that enum's values comes back empty.
        let color = es
            .iter()
            .find(|e| e.name == "Color")
            .expect("the named type");
        assert_eq!(color.entity_type, EntityKind::Enum);
        assert_eq!(color.line_number, 12);
        let variants = color
            .metadata
            .get("variants")
            .and_then(|v| v.as_array())
            .expect("variants");
        assert_eq!(variants.len(), 2, "Red and Green: {variants:?}");
    }

    #[test]
    fn go_an_identifier_is_a_letter_or_underscore_then_letters_digits_underscores() {
        // The gate every name passes before becoming a variable in the chains
        // and the flows. Too permissive and punctuation or whole expressions
        // become "variables"; too strict and real locals vanish with no trace.
        for ok in ["x", "_", "_x", "buf2", "MaxLen", "a1_b2", "Z"] {
            assert!(is_go_identifier(ok), "{ok:?} is a Go identifier");
        }
        for bad in ["", "2x", "1", "a-b", "a b", "p.f", "x;", "(x)", "-"] {
            assert!(!is_go_identifier(bad), "{bad:?} is not a Go identifier");
        }
    }

    #[test]
    fn go_a_quoted_string_gives_up_exactly_its_quotes() {
        // Route paths, struct tags and config keys arrive quoted. Keeping the
        // quotes makes every comparison against them fail; stripping a
        // character from something that is NOT quoted eats a real one.
        assert_eq!(strip_string_quotes("\"/health\""), "/health");
        assert_eq!(strip_string_quotes("`raw`"), "raw", "Go's backtick string");
        assert_eq!(
            strip_string_quotes("  \"padded\"  "),
            "padded",
            "outer space first"
        );

        // Not quoted, or not quoted the same way at both ends: left alone.
        assert_eq!(strip_string_quotes("bare"), "bare");
        assert_eq!(strip_string_quotes("\"unbalanced"), "\"unbalanced");
        assert_eq!(strip_string_quotes("unbalanced\""), "unbalanced\"");
        assert_eq!(strip_string_quotes("`mixed\""), "`mixed\"");

        // A lone quote is one character, not a pair — taking `[1..len-1]` of it
        // would panic or produce nonsense.
        assert_eq!(strip_string_quotes("\""), "\"");
        assert_eq!(strip_string_quotes("`"), "`");
        assert_eq!(strip_string_quotes(""), "");
        // Exactly two quotes IS a pair, and gives the empty string.
        assert_eq!(strip_string_quotes("\"\""), "");
    }

    #[test]
    fn go_a_function_body_yields_loops_bounds_recursion_and_local_chains() {
        // The same five rules the other extractors state, in Go — plus the one
        // Go got wrong: a name being DECLARED is not a read of itself.
        //
        // `a, b := …` wraps its names in an `expression_list`, so the
        // declaration is the identifier's GRANDparent. The guard checked the
        // parent, never matched, and recorded every declared name as a read on
        // its own declaration line. A variable written and never read looked
        // read, so "written, never used" could not fire at all.
        let src = "package main\n\
                   \n\
                   func Run(n int) int {\n\
                   \x20   total := 0\n\
                   \x20   for i := 0; i < n; i++ { total += i }\n\
                   \x20   for total < 5 { total++ }\n\
                   \x20   if n > 100000 { return Run(n - 1) }\n\
                   \x20   sink(total, n + 1)\n\
                   \x20   return total\n\
                   }\n";
        let bf = body_of(src, "Run");

        // Go's `for` covers every loop form.
        assert_eq!(bf.loop_count, 2);
        assert_eq!(
            bf.loop_spans
                .iter()
                .map(|s| (s.start_line, s.end_line))
                .collect::<Vec<_>>(),
            vec![(5, 5), (6, 6)],
        );
        assert_eq!(bf.numeric_comparisons, 2, "`total < 5` and `n > 100000`");
        assert!(bf.recursive, "`Run` calls itself");

        // Line 4 declares `total`; it is not also a read of it.
        assert_eq!(uses_of(&bf, "total"), Some(vec![6, 8, 9]));
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "total")
                .map(|c| c.def_line),
            Some(4),
        );

        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("the sink call");
        assert_eq!(sink.line, 8);
        assert_eq!(sink.positional, vec![Some("total".to_string()), None]);
        assert_eq!(
            sink.positional_contained,
            vec![vec!["total".to_string()], vec!["n".to_string()]],
        );

        // A variable written and never read has an EMPTY use list — the signal
        // itself, and the one the declaration-as-read bug made impossible.
        let dead = body_of(
            "package main\n\nfunc F() int {\n\x20   unused := 7\n\x20   return 0\n}\n",
            "F",
        );
        assert_eq!(
            uses_of(&dead, "unused"),
            Some(vec![]),
            "declared, never read"
        );

        // One local read in ANOTHER's declaration. `b := a` reads `a` — the
        // guard that skips declared NAMES must look only at the left of the
        // `:=`, or the ordinary way a value moves inside a function is lost.
        let chained = body_of(
            "package main\n\nfunc F() int {\n\x20   a := 1\n\x20   b := a\n\x20   return b\n}\n",
            "F",
        );
        assert_eq!(
            uses_of(&chained, "a"),
            Some(vec![5]),
            "`a` is read on line 5"
        );
        assert_eq!(
            uses_of(&chained, "b"),
            Some(vec![6]),
            "`b` is read on line 6"
        );

        // A LOCAL used as a selector receiver: `r.Field` is one access, keyed
        // on the whole path. The receiver is not separately a read, or every
        // field access would double as a read of the struct it hangs off.
        let sel = body_of(
            "package main\n\nfunc F() int {\n\x20   r := Rec{}\n\x20   r.Field = 1\n\x20   sink(r.Field)\n\x20   return 0\n}\n",
            "F",
        );
        assert_eq!(
            uses_of(&sel, "r.Field"),
            Some(vec![6]),
            "the path is read on line 6"
        );
        assert_eq!(
            uses_of(&sel, "r"),
            Some(vec![]),
            "the receiver is not a read of its own: {:?}",
            sel.use_def_chains,
        );

        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.go", &mut es);
        let run = es.iter().find(|e| e.name == "Run").expect("the function");
        assert_eq!(run.line_number, 3);
        assert_eq!(
            run.visibility,
            Visibility::Public,
            "an exported name starts upper-case"
        );
    }

    #[test]
    fn go_m8_field_assignment_tracked() {
        let src = "package p\nfunc f(req *Req) {\n    ctx := &Ctx{}\n    ctx.User = req.Body\n    use(ctx.User)\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.go", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "ctx.User")
            .expect("ctx.User tracked");
        assert_eq!(chain.def_line, 4);
        assert_eq!(chain.use_lines, vec![5]);
    }

    #[test]
    fn go_m5_returns_arg_bare_identifier() {
        let src = "package p\nfunc Id(x string) string { return x }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.go", &mut entities);
        let f = entities.iter().find(|e| e.name == "Id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn go_m5_returns_both_alternate_params() {
        // `Pick` directly returns BOTH `b` (idx 1) and `a` (idx 0) on different
        // branches. The full set records both — an exact assertion, not the old
        // permissive "one or the other" (which hid the lost alternate index and
        // caused downstream taint false negatives).
        let src = "package p\nfunc Pick(a int, b int) int {\n    if a > 0 { return b }\n    return a\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.go", &mut entities);
        let f = entities.iter().find(|e| e.name == "Pick").unwrap();
        assert_eq!(
            f.returns_args,
            vec![0, 1],
            "both directly-returned params must be recorded, sorted"
        );
    }

    #[test]
    fn go_m5_no_returns_arg_when_transformed() {
        let src = "package p\nfunc Up(x string) string { return len(x) != 0 }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.go", &mut entities);
        let f = entities.iter().find(|e| e.name == "Up").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn go_struct_named_fields_in_metadata() {
        let src =
            "package p\ntype Object struct {\n    ID    int\n    Label string\n    sync.Mutex\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.go", &mut entities);
        let e = entities.iter().find(|e| e.name == "Object").unwrap();
        let fields: Vec<&str> = e
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["ID", "Label", "Mutex"]);
    }

    #[test]
    fn go_const_iota_enum_variants_in_metadata() {
        // Go has no enum keyword: a named scalar type + a run of typed consts IS
        // the enum idiom. Both the `iota` block and explicit-value consts must
        // become variants; a plain type alias must NOT become an enum.
        let src = "package core\n\
            type JobState int\n\
            const (\n\tPending JobState = iota\n\tScheduled\n\tCancelled\n)\n\
            type Priority int\n\
            const ( Low Priority = 0; High Priority = 1 )\n\
            type Alias int\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "core.go", &mut entities);

        let names = |n: &str| -> Vec<String> {
            entities
                .iter()
                .find(|e| e.name == n)
                .and_then(|e| e.metadata.get("variants"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .map(|x| x.get("name").unwrap().as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(names("JobState"), vec!["Pending", "Scheduled", "Cancelled"]);
        assert_eq!(names("Priority"), vec!["Low", "High"]);
        // `type Alias int` with no consts is NOT an enum — no entity emitted.
        assert!(entities.iter().find(|e| e.name == "Alias").is_none());
        // The enum entities are EntityKind::Enum.
        let js = entities.iter().find(|e| e.name == "JobState").unwrap();
        assert_eq!(js.entity_type, EntityKind::Enum);
    }

    #[test]
    fn go_visibility_and_pub_fields_reflect_capitalization() {
        // Go visibility = identifier capitalization, no keyword. An unexported
        // method (`derive`) must be Private (not the old hardcoded Public — a
        // false-public would let a visibility-gated finding fire wrongly), and
        // pub_fields must carry only the EXPORTED field names while `fields`
        // keeps every field.
        let src = "package p\n\
            type Widget struct {\n\tPublicID int\n\tsecret   string\n}\n\
            func (v *Widget) derive() int { return v.PublicID }\n\
            func (v *Widget) Export() int { return v.PublicID }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.go", &mut entities);

        // Unexported method -> Private.
        let derive = entities.iter().find(|e| e.name == "derive").unwrap();
        assert_eq!(derive.visibility, Visibility::Private);
        // Exported method -> Public (guards against a false-private regression).
        let export = entities.iter().find(|e| e.name == "Export").unwrap();
        assert_eq!(export.visibility, Visibility::Public);

        let widget = entities.iter().find(|e| e.name == "Widget").unwrap();
        // Exported struct type -> Public.
        assert_eq!(widget.visibility, Visibility::Public);
        // `fields` is unchanged: every field, in source order.
        let fields: Vec<&str> = widget
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["PublicID", "secret"]);
        // `pub_fields` INCLUDES the exported field, EXCLUDES the private one.
        let pub_fields: Vec<&str> = widget
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pub_fields, vec!["PublicID"]);
    }

    #[test]
    fn go_extract_entities_function_and_struct() {
        let src = r#"
package main

type Greeter struct {
    name string
}

func (g *Greeter) Hello() string { return g.name }

func main() {}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "hello.go", &mut entities);
        assert!(
            entities.iter().any(|e| e.name == "main"),
            "should find main function"
        );
        assert!(
            entities.iter().any(|e| e.name == "Greeter"),
            "should find struct"
        );
        assert!(
            entities.iter().any(|e| e.name == "Hello"),
            "should find method"
        );
    }

    #[test]
    fn go_extract_imports() {
        let src = r#"
package main

import (
    "fmt"
    "net/http"
)
"#;
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_imports(&tree, src, "main.go", &mut deps);
        assert!(deps.iter().any(|d| d.target == "fmt"));
        assert!(deps.iter().any(|d| d.target == "net/http"));
    }

    #[test]
    fn go_state_flow_context_with_value_inject() {
        let src = r#"
package main

import "context"

func inject(parent context.Context) context.Context {
    return context.WithValue(parent, tenantKey, "acme")
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "main.go", &mut sfps);
        let injects: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        assert_eq!(injects.len(), 1, "expected one inject, got {:?}", sfps);
        assert_eq!(injects[0].type_name, "tenantKey");
    }

    #[test]
    fn go_state_flow_context_value_extract() {
        let src = r#"
package main

import "context"

func extract(ctx context.Context) interface{} {
    return ctx.Value(tenantKey)
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "main.go", &mut sfps);
        let extracts: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert_eq!(extracts.len(), 1, "expected one extract, got {:?}", sfps);
        assert_eq!(extracts[0].type_name, "tenantKey");
    }

    #[test]
    fn go_state_flow_header_read() {
        let src = r#"
package main

import "net/http"

func handler(w http.ResponseWriter, r *http.Request) {
    tenant := r.Header.Get("X-Tenant-Id")
    _ = tenant
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "handler.go", &mut sfps);
        let headers: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1, "expected one header read, got {:?}", sfps);
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn go_extract_calls() {
        let src = r#"
package main

import "fmt"

func main() {
    fmt.Println("hello")
}
"#;
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "main.go", &mut calls);
        assert!(!calls.is_empty(), "should capture at least one call");
        assert!(calls.iter().any(|c| c.callee.contains("Println")));
    }

    // ---------------------------------------------------------------
    // body_features (Tranche C)
    // ---------------------------------------------------------------

    fn uses_of(bf: &BodyFeatures, v: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == v)
            .map(|c| c.use_lines.clone())
    }

    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "f.go", &mut entities);
        entities
            .into_iter()
            .find(|e| e.name == name)
            .and_then(|e| e.body_features)
            .unwrap_or_else(|| panic!("no body_features for {name}"))
    }

    #[test]
    fn go_a_literal_key_is_flagged_as_one_and_a_variable_key_is_not() {
        // A key written as a literal is a stronger signal than one held in a
        // variable: the literal names the thing stored, for good, while the
        // variable's value is only known at run time. The flag is what a
        // consumer weighs the point by, so a rule that flags both — or
        // neither — makes the two indistinguishable.
        let src = "package main\n\
                   func Handle(r *http.Request, k string) {\n\
                   \x20   a := r.Context().Value(\"user\")\n\
                   \x20   b := r.Context().Value(k)\n\
                   \x20   c := context.WithValue(r.Context(), `tenant`, a)\n\
                   \x20   d := context.WithValue(r.Context(), k, b)\n\
                   \x20   _, _, _, _ = a, b, c, d\n\
                   }\n";
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "a.go", &mut sfps);
        let flag = |line: u32| {
            sfps.iter()
                .find(|p| p.line_number == line)
                .unwrap_or_else(|| panic!("no point on line {line}: {sfps:?}"))
                .signals
                .key_is_string_literal
        };
        assert!(flag(3), "a quoted key is a literal");
        assert!(!flag(4), "a variable key is not");
        assert!(flag(5), "a raw string in backticks is a literal too");
        assert!(!flag(6), "a variable key is not, on the inject side either");
    }

    #[test]
    fn go_a_key_that_is_not_a_whole_literal_keeps_every_character() {
        // Cutting the ends off anything that merely ENDS with a delimiter
        // mangles a key that is built rather than written: `p + `x`` would
        // lose its first character and its last, and name something that does
        // not exist.
        assert_eq!(strip_go_string_delimiters("\"user\""), "user");
        assert_eq!(strip_go_string_delimiters("`tenant`"), "tenant");
        assert_eq!(strip_go_string_delimiters("keyVar"), "keyVar");
        assert_eq!(strip_go_string_delimiters("p + `x`"), "p + `x`");
        assert_eq!(strip_go_string_delimiters("`x` + p"), "`x` + p");
    }

    #[test]
    fn go_an_argument_reports_the_operand_of_a_selector_not_its_field() {
        // `sink(user.Name())` reads `user`. The method name is not a variable,
        // and reporting it instead loses the one name that says where the
        // argument came from.
        let src = "package main\n\
                   func Keep(user *User) {\n\
                   \x20   sink(user.Name())\n\
                   \x20   sink(pkg.Const)\n\
                   }\n";
        let bf = body_of(src, "Keep");
        let sinks: Vec<&crate::models::ArgumentFlow> = bf
            .argument_flows
            .iter()
            .filter(|f| f.callee == "sink")
            .collect();
        assert_eq!(sinks.len(), 2, "{:?}", bf.argument_flows);
        assert_eq!(
            sinks[0].positional_contained,
            vec![vec!["user".to_string()]]
        );
        assert_eq!(sinks[1].positional_contained, vec![vec!["pkg".to_string()]]);
    }

    #[test]
    fn go_a_method_named_like_a_package_variable_does_not_read_it() {
        // A METHOD may carry the name of a package-level variable — methods
        // live in their type's namespace, so the two never collide. Counting
        // the declaration as a read puts the variable's chain on a line that
        // only declares a method.
        let src = "package main\n\
                   var limit = 3\n\
                   type T struct{}\n\
                   func (t *T) limit() int {\n\
                   \x20   return 1\n\
                   }\n\
                   func Reads() int {\n\
                   \x20   return limit\n\
                   }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let c = chains
            .iter()
            .find(|c| c.variable == "limit")
            .expect("the package variable");
        assert_eq!(c.def_line, 2);
        assert_eq!(
            c.use_lines,
            vec![8],
            "only the function that reads it: {chains:?}"
        );
    }

    #[test]
    fn go_a_pass_through_returns_its_parameter_beside_an_error() {
        // `return v, nil` is how Go hands a value back. A rule that only
        // accepts a single returned value misses nearly every pass-through the
        // language has — and §M5 exists to find exactly those.
        let src = "package main\n\
                   func Single(a string, b int) string {\n\
                   \x20   return a\n\
                   }\n\
                   func WithError(head string, n int) (string, error) {\n\
                   \x20   return head, nil\n\
                   }\n\
                   func Second(a string, b string) (error, string) {\n\
                   \x20   return nil, b\n\
                   }\n\
                   func Variadic(head string, rest ...string) []string {\n\
                   \x20   return rest\n\
                   }\n\
                   func Blank(_ string, k int) int {\n\
                   \x20   return k\n\
                   }\n\
                   func Transformed(a string) string {\n\
                   \x20   return a + \"!\"\n\
                   }\n\
                   func Closure(s string, t string) string {\n\
                   \x20   f := func() string { return t }\n\
                   \x20   _ = f\n\
                   \x20   return s\n\
                   }\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.go", &mut es);
        let ret = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
                .returns_args
                .clone()
        };

        assert_eq!(ret("Single"), vec![0]);
        assert_eq!(ret("WithError"), vec![0], "the value beside the error");
        assert_eq!(ret("Second"), vec![1], "the value in second position");
        assert_eq!(
            ret("Variadic"),
            vec![1],
            "a variadic parameter is a parameter"
        );
        assert_eq!(
            ret("Blank"),
            vec![1],
            "the blank `_` still occupies index 0"
        );
        assert!(ret("Transformed").is_empty(), "`a + \"!\"` is not `a`");

        // A `return` inside a func literal returns from the literal. Charging
        // it to the enclosing function reports a pass-through that does not
        // exist.
        assert_eq!(
            ret("Closure"),
            vec![0],
            "the closure's `return t` is the closure's"
        );
    }

    #[test]
    fn go_state_flow_keys_lose_their_delimiters_and_carry_their_line() {
        // The key names what was stored. Kept quoted, `"tenant"` and `tenant`
        // are two different types, so one flow reads as two — and the header
        // case three lines over already strips them. Go's raw string, in
        // backticks, is the same key written a third way.
        let src = "package main\n\
                   func Handle(r *http.Request) {\n\
                   \x20   v := r.Context().Value(\"user\")\n\
                   \x20   c := context.WithValue(r.Context(), `tenant`, v)\n\
                   \x20   h := r.Header.Get(\"X-Real\")\n\
                   \x20   _ = c\n\
                   \x20   _ = h\n\
                   }\n";
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "a.go", &mut sfps);

        let seen: Vec<(String, u32)> = sfps
            .iter()
            .map(|p| (p.type_name.clone(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("user".to_string(), 3),
                ("tenant".to_string(), 4),
                ("X-Real".to_string(), 5),
            ],
            "each key bare, each point on its own line: {sfps:?}",
        );
    }

    #[test]
    fn go_a_call_edge_and_a_regex_report_the_line_they_are_on() {
        // The line is what sends a reader back to the code. Off by one and it
        // points at the line above.
        let src = "package main\n\
                   import \"regexp\"\n\
                   func Keep(s string) {\n\
                   \x20   helper(s)\n\
                   \x20   re := regexp.MustCompile(\"a+b\")\n\
                   \x20   _ = re\n\
                   }\n";
        let tree = parse(src);
        let mut edges = Vec::new();
        extract_calls(&tree, src, "a.go", &mut edges);
        let helper = edges
            .iter()
            .find(|e| e.callee == "helper")
            .expect("the helper call");
        assert_eq!(helper.line_number, 4, "{edges:?}");
        assert_eq!(helper.caller, "a.go::Keep");

        let bf = body_of(src, "Keep");
        assert_eq!(bf.regex_literals.len(), 1, "{:?}", bf.regex_literals);
        assert_eq!(bf.regex_literals[0].line, 5);
        assert_eq!(bf.regex_literals[0].pattern, "a+b");
    }

    #[test]
    fn go_calling_a_function_variable_is_reading_it() {
        // Go has ONE namespace. `f()` where `f` holds a function IS a read of
        // `f` — unlike Java or C#, where a call and a variable of the same
        // name are different things. Skipping it reports a variable that is
        // called on every line as never read.
        //
        // `_` is the other half: the language forbids reading it, so a chain
        // for it is written-and-never-read by construction and every `_ = x`
        // would raise one.
        let src = "package main\n\
                   func Keep(n int) {\n\
                   \x20   f := func() int { return n }\n\
                   \x20   f()\n\
                   \x20   var later int = n\n\
                   \x20   helper(later)\n\
                   \x20   _ = f\n\
                   }\n";
        let bf = body_of(src, "Keep");
        assert_eq!(
            uses_of(&bf, "f"),
            Some(vec![4, 7]),
            "the call on 4 and the discard on 7: {:?}",
            bf.use_def_chains,
        );
        assert_eq!(uses_of(&bf, "_"), None, "`_` is a discard, not a variable");

        // A `var` declaration inside a body defines its name on its own line,
        // exactly as `:=` does. Missing it loses the definition and the chain
        // starts nowhere.
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "later")
                .map(|c| c.def_line),
            Some(5),
            "{:?}",
            bf.use_def_chains,
        );
        assert_eq!(uses_of(&bf, "later"), Some(vec![6]));
    }

    #[test]
    fn go_body_features_loop_spans_parallel_with_count() {
        let src = "package main\n\nfunc f(xs []int) int {\n    sum := 0\n    for _, v := range xs {\n        sum += v\n    }\n    for sum < 100 {\n        sum++\n    }\n    return sum\n}\n";
        let bf = body_of(src, "f");
        assert_eq!(bf.loop_count, 2);
        assert_eq!(bf.loop_spans.len(), 2);
        // `for _, v := range xs {` at line 5, body ends line 7.
        assert_eq!(bf.loop_spans[0].start_line, 5);
        assert_eq!(bf.loop_spans[0].end_line, 7);
        // `for sum < 100 {` at line 8, body ends line 10.
        assert_eq!(bf.loop_spans[1].start_line, 8);
        assert_eq!(bf.loop_spans[1].end_line, 10);
    }

    #[test]
    fn go_body_features_is_async_always_false() {
        // Go has no language-level async. is_async must stay false even
        // for goroutine-launching functions.
        let src = "package main\n\nfunc spawnMany() {\n    for i := 0; i < 10; i++ {\n        go worker(i)\n    }\n}\n\nfunc worker(i int) {}\n";
        let bf = body_of(src, "spawnMany");
        assert!(!bf.is_async);
    }

    #[test]
    fn go_body_features_loop_count_covers_all_for_forms() {
        // Go's `for` is the only loop keyword — counter, while-style,
        // range, and infinite loops all share the for_statement kind.
        let src = r#"
package main

func loops(xs []int) int {
    sum := 0
    for i := 0; i < 10; i++ { sum += i }
    for _, v := range xs { sum += v }
    for sum < 100 { sum++ }
    return sum
}
"#;
        let bf = body_of(src, "loops");
        assert_eq!(bf.loop_count, 3, "should count all three for forms");
    }

    #[test]
    fn go_body_features_numeric_comparison_present() {
        // The go-jose-shape guard: `if p2c > MaxIter { return ... }`.
        let src = r#"
package main

const MaxIter = 600000

func derive(p2c int) error {
    if p2c > MaxIter { return nil }
    if p2c < 1000 { return nil }
    return nil
}
"#;
        let bf = body_of(src, "derive");
        // Only the `p2c < 1000` call counts (MaxIter is not an int_literal);
        // the identifier-vs-identifier comparison is intentionally ignored.
        assert!(
            bf.numeric_comparisons >= 1,
            "expected at least one ident<num comparison, got {:?}",
            bf
        );
    }

    #[test]
    fn go_body_features_no_comparison_when_unguarded() {
        // Mirror of the vulnerable go-jose decrypt path: iteration count
        // flows straight into the KDF with no numeric guard anywhere.
        let src = r#"
package main

import "golang.org/x/crypto/pbkdf2"

func decrypt(password, salt []byte, p2c int) []byte {
    return pbkdf2.Key(password, salt, p2c, 32, nil)
}
"#;
        let bf = body_of(src, "decrypt");
        assert_eq!(bf.numeric_comparisons, 0);
        assert_eq!(bf.loop_count, 0);
    }

    #[test]
    fn go_body_features_recursive_self_call() {
        let src = r#"
package main

func walk(n int) int {
    if n == 0 { return 0 }
    return walk(n - 1) + 1
}
"#;
        let bf = body_of(src, "walk");
        assert!(bf.recursive, "expected recursive=true, got {:?}", bf);
    }

    #[test]
    fn go_body_features_non_recursive() {
        let src = r#"
package main

func add(a int, b int) int { return a + b }
"#;
        let bf = body_of(src, "add");
        assert!(!bf.recursive);
    }

    #[test]
    fn go_body_features_regexp_must_compile_captured() {
        let src = r#"
package main

import "regexp"

var _ = regexp.MustCompile

func build() interface{} {
    return regexp.MustCompile("^[a-z]+$")
}
"#;
        let bf = body_of(src, "build");
        assert_eq!(bf.regex_literals.len(), 1);
        let lit = &bf.regex_literals[0];
        assert_eq!(lit.pattern, "^[a-z]+$");
        assert!(matches!(lit.origin, RegexOrigin::CompileCall));
    }

    #[test]
    fn go_body_features_raw_string_regex_captured() {
        let src = r#"
package main

import "regexp"

func raw() interface{} {
    return regexp.Compile(`(?P<n>\d+)`)
}
"#;
        let bf = body_of(src, "raw");
        assert_eq!(bf.regex_literals.len(), 1);
        assert_eq!(bf.regex_literals[0].pattern, "(?P<n>\\d+)");
    }

    #[test]
    fn go_body_features_method_receiver_also_populated() {
        // Methods must carry body_features too — go-jose's vulnerable
        // code path is on a receiver method (ctx.decryptJWE).
        let src = r#"
package main

type V struct{}

func (v *V) derive(p2c int) int {
    if p2c > 100 { return 0 }
    return p2c
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "v.go", &mut entities);
        let method = entities
            .iter()
            .find(|e| e.name == "derive")
            .expect("derive method");
        let bf = method
            .body_features
            .as_ref()
            .expect("body_features on method");
        assert_eq!(bf.numeric_comparisons, 1);
    }

    #[test]
    fn go_body_features_non_function_entities_stay_none() {
        let src = r#"
package main

type T struct { n int }
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "t.go", &mut entities);
        let t = entities.iter().find(|e| e.name == "T").unwrap();
        assert!(
            t.body_features.is_none(),
            "struct should not carry body_features"
        );
    }
}
