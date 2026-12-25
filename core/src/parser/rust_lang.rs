//! Rust-specific tree-sitter extraction.

use super::{find_enclosing_scope, node_text, qualified_name, walk_tree};
use crate::models::{
    BodyFeatures, BridgeMethod, BridgeNode, BridgeType, CallEdge, Dependency, DependencyStrength,
    DependencyType, Entity, EntityKind, EntryPointKind, LoopSpan, RegexLiteral, RegexOrigin,
    StateFlowPoint, StateFlowType, Visibility,
};
use crate::parser::parents::Up;
use std::collections::HashMap;

// Scope-qualifying ancestors: impl/trait blocks AND enclosing functions
// (nested `fn`s), so homonymous nested functions stay distinct.
pub(crate) const SCOPE_KINDS: &[&str] = &["impl_item", "trait_item", "function_item"];

/// What a Rust closure is written as: `|x| …`, `move || …`, `async || …`, an
/// entity of its own, `Command::build::<closure#1>`.
///
/// AN `async { … }` BLOCK IS NONE. It is a future of the function around it,
/// written as a block of that function's body: nobody names it, passes it as
/// a function or calls it, and its calls stay the function's.
const CLOSURE_KINDS: &[(&str, &str)] = &[("closure_expression", "closure")];

/// The tracker every Rust extraction walk shares: the entities, the calls
/// and the state flows name each closure alike, so a call's caller is an
/// entity.
fn rust_scope_tracker<'s>(source: &'s str, file_path: &'s str) -> crate::parser::ScopeTracker<'s> {
    crate::parser::ScopeTracker::new(source, file_path, &["function_item"], "name", SCOPE_KINDS)
        .naming_closures(CLOSURE_KINDS)
}

/// The caller of what is written at `node`: the function or closure around
/// it, else the file's own code.
fn rust_caller(
    node: tree_sitter::Node,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> String {
    scopes
        .enclosing_function_qualified(node)
        .unwrap_or_else(|| format!("{}::<module>", file_path))
}

/// The names a Rust closure declares: `x` of `|x| …`, `a, b` of `|a, b| …`,
/// `x` of `|x: &Arg| …` and of `|mut x| …`. A pattern binds no single name
/// and keeps its place empty.
fn closure_parameters(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(list) = node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = list.walk();
    let names = list
        .named_children(&mut cursor)
        .map(|p| match p.kind() {
            "identifier" => node_text(p, source).to_string(),
            "parameter" => rust_parameter_name(p, source),
            "mut_pattern" => p
                .named_children(&mut p.walk())
                .find(|id| id.kind() == "identifier")
                .map(|id| node_text(id, source).to_string())
                .unwrap_or_default(),
            _ => String::new(),
        })
        .collect();
    names
}

/// Variant names + payload arity for an `enum_item`, as JSON objects
/// `{ "name": "...", "arity": "unit" | "tuple" | "struct" }`. Stored in the
/// entity's `metadata["variants"]` so a consumer gets the full variant set
/// STRUCTURALLY — never re-parsing a `source_snippet` that the 500-char cap or
/// a downstream budget may have truncated (the dropped-enum-payload trap).
fn rust_enum_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() != "enum_variant" {
            continue;
        }
        if let Some(nn) = child.child_by_field_name("name") {
            let name = node_text(nn, source).to_string();
            let arity = rust_variant_arity(child);
            out.push(serde_json::json!({ "name": name, "arity": arity }));
        }
    }
    out
}

/// The payload shape of one `enum_variant`: `"tuple"` for `V(T)`, `"struct"`
/// for `V { f: T }`, `"unit"` for a bare `V` (with or without `= discriminant`).
fn rust_variant_arity(variant: tree_sitter::Node) -> &'static str {
    match variant.child_by_field_name("body").map(|b| b.kind()) {
        Some("ordered_field_declaration_list") => "tuple",
        Some("field_declaration_list") => "struct",
        _ => "unit",
    }
}

/// Named field names for a `struct_item` (empty for a tuple/unit struct).
/// Stored in `metadata["fields"]`, same rationale as [`rust_enum_variants`].
fn rust_struct_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    if body.kind() != "field_declaration_list" {
        return out; // tuple/unit struct — no named fields
    }
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() != "field_declaration" {
            continue;
        }
        if let Some(nn) = child.child_by_field_name("name") {
            out.push(serde_json::Value::String(node_text(nn, source).to_string()));
        }
    }
    out
}

/// Extract per-function body features for a Rust function / method.
///
/// Walks the `body` block of a `function_item` and collects:
///   - loop_count: `for_expression` / `while_expression` / `loop_expression`
///   - numeric_comparisons: `binary_expression` with relational op and an
///     integer/float literal on either side
///   - recursive: direct self-call via `call_expression` whose tail
///     identifier matches `func_name`
///   - regex_literals: `Regex::new("...")` / `regex::Regex::new("...")`
///     with origin = `CompileCall`
///
/// `swallowed_exceptions` stays at 0 on Rust: there is no try/catch shape;
/// the idiomatic `?` operator propagates errors, and unwrap/expect panic
/// rather than swallow. No known consumer reads Rust swallowed signals today.
fn extract_rust_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    let body = match func_node.child_by_field_name("body") {
        Some(b) => b,
        None => return BodyFeatures::default(),
    };
    let mut walk = RustBodyWalk {
        func_name,
        source,
        features: BodyFeatures {
            // `async fn` — tree-sitter-rust exposes function modifiers as a
            // `function_modifiers` child (children include `async`, `unsafe`,
            // `const`, `extern`, …). Check for a bare `async` child too, since
            // some grammar versions expose the keyword directly on the
            // function_item node.
            is_async: rust_function_is_async(func_node),
            ..Default::default()
        },
        defs: HashMap::new(),
        def_sources: HashMap::new(),
        uses: HashMap::new(),
    };

    // Prune nested NAMED items (their features belong to them); closures stay
    // attributed to the parent.
    crate::parser::walk_tree_pruned(body, &|n| matches!(n.kind(), "function_item"), &mut |n| {
        walk.visit(n)
    });

    let mut features = walk.features;
    features.use_def_chains = sorted_use_def_chains(walk.defs, walk.uses, walk.def_sources);

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses = crate::parser::parameter_use_lines(
        body,
        source,
        &extract_rust_parameters(func_node, source),
    );

    features
}

/// What the single walk over one function body accumulates: the features found
/// so far, and the use-def bookkeeping that becomes `use_def_chains` at the end.
struct RustBodyWalk<'s> {
    /// The function being walked; a call to this name is self-recursion.
    func_name: &'s str,
    source: &'s str,
    features: BodyFeatures,
    /// §M2 use-def bookkeeping: each defined name → the line of its first definition.
    defs: HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: HashMap<String, Vec<String>>,
    /// Each defined name → the lines that read it.
    uses: HashMap<String, Vec<u32>>,
}

impl RustBodyWalk<'_> {
    /// Per-node step: sends each node kind to the one feature it feeds.
    fn visit(&mut self, n: tree_sitter::Node) {
        match n.kind() {
            "for_expression" | "while_expression" | "loop_expression" => self.record_loop(n),
            "binary_expression" => self.count_numeric_comparison(n),
            "call_expression" => self.record_call(n),
            "macro_invocation" => self.record_macro_invocation(n),
            "let_declaration" => self.record_let(n),
            "assignment_expression" => self.record_assignment(n),
            "identifier" => self.record_identifier_use(n),
            "field_expression" => self.record_field_use(n),
            _ => {}
        }
    }

    /// Counts a loop and records the lines it spans.
    fn record_loop(&mut self, n: tree_sitter::Node) {
        self.features.loop_count += 1;
        self.features.loop_spans.push(LoopSpan {
            start_line: n.start_position().row as u32 + 1,
            end_line: n.end_position().row as u32 + 1,
        });
    }

    /// Counts a relational comparison with a number literal on one side and a
    /// name, path, field or index on the other (`retries > 3`).
    fn count_numeric_comparison(&mut self, n: tree_sitter::Node) {
        let mut has_ident = false;
        let mut has_num = false;
        let mut is_compare = false;
        let mut cur = n.walk();
        for child in n.children(&mut cur) {
            match child.kind() {
                "identifier" | "scoped_identifier" | "field_expression" | "index_expression" => {
                    has_ident = true
                }
                "integer_literal" | "float_literal" => has_num = true,
                ">" | "<" | ">=" | "<=" | "==" | "!=" => is_compare = true,
                _ => {}
            }
        }
        if is_compare && has_ident && has_num {
            self.features.numeric_comparisons += 1;
        }
    }

    /// A call can mark the function recursive, compile a regex literal, and
    /// always records where its arguments flow.
    fn record_call(&mut self, n: tree_sitter::Node) {
        let source = self.source;
        let callee = match n.child_by_field_name("function") {
            Some(c) => c,
            None => return,
        };
        let callee_text = node_text(callee, source);
        // Self-recursion: tail identifier after any `::` chain matches
        // the function name in the same module.
        let tail = callee_text.rsplit("::").next().unwrap_or(callee_text);
        let tail = tail.rsplit('.').next().unwrap_or(tail);
        if tail == self.func_name {
            self.features.recursive = true;
        }
        // Regex::new("...") or regex::Regex::new("...").
        if callee_text == "Regex::new" || callee_text == "regex::Regex::new" {
            if let Some(args) = n.child_by_field_name("arguments") {
                if let Some(lit) = first_rust_string_arg(args, source) {
                    self.features.regex_literals.push(RegexLiteral {
                        pattern: cap200(&lit),
                        flags: String::new(),
                        line: n.start_position().row as u32 + 1,
                        origin: RegexOrigin::CompileCall,
                    });
                }
            }
        }
        // §M3 + §M4 — argument flow.
        if let Some(args) = n.child_by_field_name("arguments") {
            let flow = extract_rust_arg_flow(callee_text, n, args, source);
            self.features.argument_flows.push(flow);
        }
    }

    /// §M3 — macro invocations: `sql!(q)`, `format!("{}", x)`,
    /// `println!("...", x)`. The tree-sitter-rust grammar exposes
    /// the macro name via `macro` field and the args as a sibling
    /// `token_tree`. There's no structured positional field here,
    /// so every identifier inside the token_tree gets surfaced as
    /// a "contained" arg — taint-reach then works against
    /// `positional_contained`. Callee is suffixed with `!` so
    /// downstream rules can disambiguate macro calls from fn calls.
    fn record_macro_invocation(&mut self, n: tree_sitter::Node) {
        let source = self.source;
        let macro_name = n
            .child_by_field_name("macro")
            .map(|m| node_text(m, source).to_string())
            .unwrap_or_default();
        if macro_name.is_empty() {
            return;
        }
        let callee = format!("{macro_name}!");
        let mut idents: Vec<String> = Vec::new();
        let mut tc = n.walk();
        for child in n.children(&mut tc) {
            if child.kind() == "token_tree" {
                idents.extend(collect_rust_contained_identifiers(child, source));
            }
        }
        idents.sort();
        idents.dedup();
        // Emit one positional slot carrying every identifier —
        // preserves the shape consumer code expects (positional /
        // positional_contained parallel vectors).
        self.features
            .argument_flows
            .push(crate::models::ArgumentFlow {
                callee,
                line: n.start_position().row as u32 + 1,
                positional: if idents.is_empty() {
                    Vec::new()
                } else {
                    vec![None]
                },
                positional_contained: if idents.is_empty() {
                    Vec::new()
                } else {
                    vec![idents]
                },
                keyword: std::collections::BTreeMap::new(),
            });
    }

    /// §M2 — `let x = expr;` / `let (x, y) = expr;`.
    fn record_let(&mut self, n: tree_sitter::Node) {
        let source = self.source;
        if let Some(pat) = n.child_by_field_name("pattern") {
            // §M5 — the initialiser, collected once and attached to
            // every name the pattern newly binds; `let (x, y) = expr`
            // shares one expression.
            let sources = n
                .child_by_field_name("value")
                .map(|v| rust_def_sources(v, source))
                .unwrap_or_default();
            let line = n.start_position().row as u32 + 1;
            crate::parser::define_with_sources(
                &mut self.defs,
                &mut self.def_sources,
                sources,
                |found| {
                    collect_rust_pattern_targets(pat, source, line, found);
                },
            );
        }
    }

    /// `x = expr;` (reassignment). Also §M8: `self.x = expr;`.
    fn record_assignment(&mut self, n: tree_sitter::Node) {
        let source = self.source;
        if let Some(lhs) = n.child_by_field_name("left") {
            let def_line = n.start_position().row as u32 + 1;
            // §M5 — the right-hand side of this reassignment; recorded
            // only for a name seen here first, to match `or_insert`.
            let sources = n
                .child_by_field_name("right")
                .map(|rhs| rust_def_sources(rhs, source))
                .unwrap_or_default();
            match lhs.kind() {
                "identifier" => {
                    let name = node_text(lhs, source).to_string();
                    if is_rust_identifier(&name) {
                        self.define(name, def_line, sources);
                    }
                }
                "field_expression" => {
                    if let Some(path) = rust_dotted_path(lhs, source) {
                        self.define(path, def_line, sources);
                    }
                }
                _ => {}
            }
        }
    }

    /// Records `name` as defined at `def_line` unless it already is; its sources
    /// are kept only when this is its first definition.
    fn define(&mut self, name: String, def_line: u32, sources: Vec<String>) {
        if !self.defs.contains_key(&name) && !sources.is_empty() {
            self.def_sources.insert(name.clone(), sources);
        }
        self.defs.entry(name).or_insert(def_line);
    }

    /// Records a read of a defined name.
    fn record_identifier_use(&mut self, n: tree_sitter::Node) {
        if rust_identifier_is_not_a_read(n) {
            return;
        }
        let text = node_text(n, self.source).to_string();
        if !is_rust_identifier(&text) {
            return;
        }
        if self.defs.contains_key(&text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text).or_default().push(line);
        }
    }

    /// §M8 — Rust `field_expression` (`obj.field`) uses: a read of a defined
    /// dotted path, counted once at the outermost `field_expression`.
    fn record_field_use(&mut self, n: tree_sitter::Node) {
        if n.up()
            .map(|p| p.kind() == "field_expression")
            .unwrap_or(false)
        {
            return;
        }
        // Skip LHS of assignment — def side handles it.
        if n.up()
            .map(|p| p.kind() == "assignment_expression" && is_field_of(p, "left", n))
            .unwrap_or(false)
        {
            return;
        }
        let Some(path) = rust_dotted_path(n, self.source) else {
            return;
        };
        if self.defs.contains_key(&path) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(path).or_default().push(line);
        }
    }
}

/// True when an `identifier` in a function body is not a read of a variable:
/// it is what a `let` pattern or an assignment defines, the name of a function
/// being declared, or part of a `field_expression`.
fn rust_identifier_is_not_a_read(n: tree_sitter::Node) -> bool {
    let Some(parent) = n.up() else {
        return false;
    };
    let pk = parent.kind();
    // Skip def positions.
    if pk == "let_declaration"
        && parent
            .child_by_field_name("pattern")
            .map(|p| rust_contains_node(p, n.id()))
            .unwrap_or(false)
    {
        return true;
    }
    if pk == "assignment_expression" && is_field_of(parent, "left", n) {
        return true;
    }
    // Skip fn / struct / impl name positions.
    if matches!(pk, "function_item" | "function_signature_item") && is_field_of(parent, "name", n) {
        return true;
    }
    // §M8 — inner identifiers of a field_expression are
    // handled at the outer field_expression.
    pk == "field_expression"
}

/// §M8 — Rust dotted-path builder for `field_expression` / `self` chains.
pub(crate) fn rust_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent down the `value` chain — a long `a.b.c.d…`
    // field_expression chain would otherwise recurse per segment and overflow.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" | "self" => {
                parts.push(node_text(cur, source));
                break;
            }
            "field_expression" => {
                let field = cur.child_by_field_name("field")?;
                let field_name = node_text(field, source);
                if !is_rust_identifier(field_name) {
                    return None;
                }
                parts.push(field_name);
                cur = cur.child_by_field_name("value")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// True when a tree-sitter-rust `function_item` / `function_signature_item`
/// / `closure_expression` node carries the `async` modifier. tree-sitter-rust
/// exposes modifiers either as a `function_modifiers` child whose children
/// include the keyword tokens, or — for some grammar versions — as a
/// direct `async` child on the function node. Check both.
fn rust_function_is_async(node: tree_sitter::Node) -> bool {
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        match child.kind() {
            "async" => return true,
            "function_modifiers" => {
                let mut cc = child.walk();
                if child.children(&mut cc).any(|g| g.kind() == "async") {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// True when the node with id `target_id` lies in the subtree rooted at `root`,
/// `root` included.
fn rust_contains_node(root: tree_sitter::Node, target_id: usize) -> bool {
    // Explicit-stack DFS — a deep subtree would otherwise recurse per level and
    // overflow the worker stack.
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

/// §M2 — records every name a `let` pattern binds (`x`, `(a, b)`, `S { f, .. }`,
/// `mut x`, …) as defined at `def_line`, unless the name already has a definition.
fn collect_rust_pattern_targets(
    node: tree_sitter::Node,
    source: &str,
    def_line: u32,
    defs: &mut std::collections::HashMap<String, u32>,
) {
    // Explicit stack — deeply-nested patterns would otherwise recurse per level.
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => {
                let name = node_text(n, source).to_string();
                if is_rust_identifier(&name) {
                    defs.entry(name).or_insert(def_line);
                }
            }
            "tuple_pattern"
            | "tuple_struct_pattern"
            | "struct_pattern"
            | "slice_pattern"
            | "reference_pattern"
            | "mut_pattern"
            | "field_pattern" => {
                let mut cur = n.walk();
                for child in n.children(&mut cur) {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
}

/// True for identifier-shaped text: a letter or `_`, then letters, digits and
/// `_`. Every name recorded as a definition or a use passes this check.
fn is_rust_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// §M3 + §M4 — Rust `call_expression` argument flow.
fn extract_rust_arg_flow(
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
                if is_rust_identifier(&name) {
                    positional.push(Some(name.clone()));
                    positional_contained.push(vec![name]);
                } else {
                    positional.push(None);
                    positional_contained.push(Vec::new());
                }
            }
            _ => {
                positional.push(None);
                let mut idents = collect_rust_contained_identifiers(child, source);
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

/// §M5 — the Rust binding of [`crate::parser::contained_with_paths`].
fn rust_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out = crate::parser::contained_with_paths(
        value,
        source,
        collect_rust_contained_identifiers,
        rust_dotted_path,
        &["field_expression"],
    );
    out.extend(rust_macro_arg_paths(value, source));
    out.sort();
    out.dedup();
    out
}

/// §M5 — access paths inside a macro's arguments.
///
/// `format!("{}", self.tenant_id)` is how Rust composes a string, and the
/// grammar gives its arguments as an unstructured `token_tree`: there is no
/// `field_expression` for `rust_dotted_path` to walk, so the path is invisible
/// while the same expression outside a macro is recorded. Rust would then
/// under-report on its most common composition idiom — which is the kind of gap
/// that looks like an absent construct.
///
/// A token tree is tokens, so the path is rebuilt from them: a run of
/// name-`.`-name where each token starts exactly where the previous one ended.
/// Adjacency is what separates `a.b` from `a, b` and from `a . b()`, and it
/// comes from the node positions rather than from re-reading the text.
fn rust_macro_arg_paths(node: tree_sitter::Node, source: &str) -> Vec<String> {
    /// Token kinds that can be one segment of a dotted access path such as
    /// `self.tenant_id`.
    fn is_name(kind: &str) -> bool {
        matches!(
            kind,
            "identifier" | "field_identifier" | "self" | "super" | "crate"
        )
    }

    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |tt| {
        if tt.kind() != "token_tree" {
            return;
        }
        let mut cursor = tt.walk();
        let tokens: Vec<tree_sitter::Node> = tt.children(&mut cursor).collect();
        let mut i = 0;
        while i < tokens.len() {
            if !is_name(tokens[i].kind()) {
                i += 1;
                continue;
            }
            let mut parts = vec![node_text(tokens[i], source)];
            let mut end = tokens[i].end_byte();
            let mut j = i + 1;
            while j + 1 < tokens.len()
                && tokens[j].kind() == "."
                && tokens[j].start_byte() == end
                && is_name(tokens[j + 1].kind())
                && tokens[j + 1].start_byte() == tokens[j].end_byte()
            {
                parts.push(node_text(tokens[j + 1], source));
                end = tokens[j + 1].end_byte();
                j += 2;
            }
            if parts.len() > 1 {
                out.push(parts[0].to_string());
                out.push(parts.join("."));
            }
            i = j.max(i + 1);
        }
    });
    out
}

/// §M4 — walk a Rust argument sub-tree, collect identifiers, skipping
/// callee-name positions and field / scoped tails.
fn collect_rust_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            let pk = parent.kind();
            if pk == "call_expression"
                && parent
                    .child_by_field_name("function")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            if pk == "field_expression"
                && parent
                    .child_by_field_name("field")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            if pk == "scoped_identifier"
                && parent
                    .child_by_field_name("name")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
        }
        let text = node_text(n, source).to_string();
        if is_rust_identifier(&text) {
            out.push(text);
        }
    });
    out
}

/// The text of the first string literal among a call's arguments, delimiters
/// removed: the pattern of `Regex::new("...")`.
fn first_rust_string_arg(args_node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        if child.kind() == "string_literal" || child.kind() == "raw_string_literal" {
            let raw = node_text(child, source);
            return Some(strip_rust_string_delimiters(raw).to_string());
        }
    }
    None
}

/// The text inside a Rust string literal: the `b` / `r` prefixes, `#` guards and
/// quotes removed. Unquoted text comes back with only the prefixes removed.
fn strip_rust_string_delimiters(s: &str) -> &str {
    let trimmed = s.trim_start_matches('b');
    // Raw strings: r"...", r#"..."#, br"...", etc. Strip leading r and #, then quote.
    let trimmed = trimmed.trim_start_matches('r');
    let trimmed = trimmed.trim_matches('#');
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        return &trimmed[1..trimmed.len() - 1];
    }
    trimmed
}

/// A regex pattern cut to 200 characters, so one oversized literal cannot bloat
/// the report.
fn cap200(s: &str) -> String {
    super::truncate_chars(s, 200)
}

/// The declared parameters of a Rust function, in source order.
///
/// `extract_rust_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_rust_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(params_node) = func_node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut params: Vec<String> = Vec::new();
    let mut cur = params_node.walk();
    for child in params_node.children(&mut cur) {
        // Only `parameter` nodes take an index. A `self_parameter` is the
        // receiver and doesn't contribute to the parameter index.
        if child.kind() == "parameter" {
            params.push(rust_parameter_name(child, source));
        }
    }
    params
}

/// The name one `parameter` binds, or an empty string when it binds no single
/// name (`_`, a destructuring pattern) — the placeholder keeps the indices of
/// the parameters after it in place.
fn rust_parameter_name(param: tree_sitter::Node, source: &str) -> String {
    // parameter: pattern: (identifier / mut_ident / ref_pat) type: …
    let Some(pattern) = param.child_by_field_name("pattern") else {
        return String::new();
    };
    match pattern.kind() {
        "identifier" => {
            let t = node_text(pattern, source);
            if t == "_" {
                String::new()
            } else {
                t.to_string()
            }
        }
        "mut_pattern" => {
            // `mut x: T` — the inner identifier is the name.
            let mut walker = pattern.walk();
            let ident = pattern
                .children(&mut walker)
                .find(|c| c.kind() == "identifier");
            ident
                .map(|id| node_text(id, source).to_string())
                .unwrap_or_default()
        }
        _ => String::new(),
    }
}

/// §M5 — Rust: detect when a function returns one of its parameters.
///
/// Tree-sitter Rust grammar: `function_item` has a `parameters` field
/// (`parameters` node) and a `body` field (`block`). Parameters are
/// `parameter` nodes each with a `pattern` (usually `identifier`) and a
/// `type`. `self_parameter` is skipped from the index mapping.
///
/// Rust functions can return via an explicit `return_expression` OR as
/// the trailing expression of the block. Both are covered.
pub(crate) fn extract_rust_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_rust_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let Some(body) = func_node.child_by_field_name("body") else {
        return Vec::new();
    };

    // BTreeSet → sorted + deduplicated set of EVERY directly-returned param index.
    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

    // Trailing expression of the block may be a bare identifier.
    if let Some(last) = rust_block_tail_expression(body) {
        insert_returned_param(last, &params, source, &mut matched);
    }

    crate::parser::walk_tree_pruned(body, &|n| matches!(n.kind(), "function_item"), &mut |n| {
        if n.kind() != "return_expression" || !return_leaves_body(n, body) {
            return;
        }
        // `return x` → return_expression whose child is the value.
        if let Some(value) = rust_return_value(n) {
            insert_returned_param(value, &params, source, &mut matched);
        }
    });
    matched.into_iter().collect()
}

/// The expression a block evaluates to: its last child, unless that child is a
/// statement, which makes the block return nothing implicitly.
fn rust_block_tail_expression(body: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut walker = body.walk();
    let mut found = None;
    for child in body.children(&mut walker) {
        match child.kind() {
            "{" | "}" | ";" | "line_comment" | "block_comment" | "attribute_item" => {}
            // Statements do NOT return — skip.
            "let_declaration" | "expression_statement" | "empty_statement" => {
                // Statement-ended expressions cannot be the implicit return.
                found = None;
            }
            _ => found = Some(child),
        }
    }
    found
}

/// True when a `return_expression` returns from the function owning `body`,
/// rather than from a closure or nested function in between.
fn return_leaves_body(return_node: tree_sitter::Node, body: tree_sitter::Node) -> bool {
    let mut parent = return_node.up();
    while let Some(p) = parent {
        if p.id() == body.id() {
            break;
        }
        if matches!(p.kind(), "function_item" | "closure_expression") {
            return false;
        }
        parent = p.up();
    }
    true
}

/// The value node of a `return_expression`: its first child past the `return`
/// keyword, semicolons and comments. `None` for a bare `return`.
fn rust_return_value(return_node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut cur = return_node.walk();
    let value = return_node.children(&mut cur).find(|child| {
        !matches!(
            child.kind(),
            "return" | ";" | "line_comment" | "block_comment"
        )
    });
    value
}

/// Records the index of the parameter a returned expression names, when the
/// expression is a bare identifier matching one.
fn insert_returned_param(
    returned: tree_sitter::Node,
    params: &[String],
    source: &str,
    matched: &mut std::collections::BTreeSet<u32>,
) {
    if returned.kind() != "identifier" {
        return;
    }
    let text = node_text(returned, source);
    if let Some(idx) = params.iter().position(|p| p == text) {
        matched.insert(idx as u32);
    }
}

/// Single-pass composite extraction: entities, imports and call edges from ONE
/// tree traversal instead of three. Each fact family keeps its per-node
/// visitor (shared with the focused `extract_*` functions); FFI-bridge,
/// state-flow and module-chain extraction stay focused (different walkers).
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
    let mut scopes = rust_scope_tracker(source, file_path);
    match call_edges {
        Some(calls) => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
                call_node(node, source, file_path, calls, scopes);
            })
        }
        None => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
            })
        }
    }
}

/// Emit an `implements` edge for every `impl Trait for Type`: from the type,
/// as this file names it, to the trait as written. Rust had none, so a type
/// implementing a trait of this tree was invisible to everything that walks
/// inheritance.
///
/// The source is qualified in the IMPL's file, because that is where the
/// relation is written; a type declared in another file and implemented
/// here is named as this file sees it.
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
    if node.kind() != "impl_item" {
        return;
    }
    let (Some(trait_node), Some(type_node)) = (
        node.child_by_field_name("trait"),
        node.child_by_field_name("type"),
    ) else {
        return;
    };
    let written = node_text(type_node, source);
    let bare = written.split('<').next().unwrap_or(written).trim();
    let name = bare.rsplit("::").next().unwrap_or(bare);
    if name.is_empty() {
        return;
    }
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    dependencies.push(Dependency::declared(
        qualified_name(file_path, scope.as_deref(), name),
        node_text(trait_node, source).to_string(),
        DependencyType::Implements,
        DependencyStrength::Strong,
    ));
}

/// Extract function, struct, trait and enum definitions from a Rust parse tree
/// (an impl block is not an entity; it scopes its methods).
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut scopes = rust_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        entity_node(node, source, file_path, entities, scopes);
    });
}

/// Entity metadata holding `test_context: true` when the item belongs to Rust's
/// inline test surface, and nothing otherwise.
///
/// Every item kind is marked, not only functions: a struct declared inside
/// `#[cfg(test)] mod tests` is test code too, and the report's production
/// scores leave out exactly what carries this mark.
fn test_context_metadata(
    node: tree_sitter::Node,
    source: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut metadata = std::collections::BTreeMap::new();
    if rust_in_test_context(node, source) {
        metadata.insert("test_context".to_string(), serde_json::Value::Bool(true));
    }
    metadata
}

/// Per-node visitor behind [`extract_entities`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    // A closure in an `impl` or a `trait` is a method: `self` is the one its
    // function received, captured.
    let closure = crate::parser::closure_entity(
        node,
        (source, file_path),
        scopes,
        &["impl_item", "trait_item"],
        || closure_parameters(node, source),
    );
    if let Some(closure) = closure {
        entities.push(closure);
        return;
    }
    let entity = match node.kind() {
        "function_item" => rust_function_entity(node, source, file_path),
        "function_signature_item" => rust_signature_entity(node, source, file_path),
        "struct_item" => rust_struct_entity(node, source, file_path),
        "trait_item" => rust_declaration_entity(node, source, file_path, EntityKind::Trait),
        "enum_item" => rust_enum_entity(node, source, file_path),
        _ => return,
    };
    if let Some(entity) = entity {
        entities.push(entity);
    }
}

/// The entity of a `function_signature_item`: a trait method DECLARED and left
/// to its implementors.
///
/// `fn into_resettable(self) -> Resettable<T>;` inside a `trait` has no body
/// anywhere in the trait, so nothing was extracted — and a call written
/// `val.into_resettable().into_option()` could not follow the chain, because
/// the first link named something muundo had never heard of.
///
/// It carries no body features and no entry point: it has no body.
fn rust_signature_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let mut entity = rust_item_entity(
        node,
        source,
        file_path,
        name,
        scope.as_deref(),
        EntityKind::Method,
    );
    entity.parameters = extract_rust_parameters(node, source);
    Some(entity)
}

/// The entity of a `function_item`: a `Method` when it sits inside an impl,
/// trait or function, a `Function` otherwise, with the body features,
/// parameters, returned parameters and entry point only functions have.
fn rust_function_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let entity_type = if scope.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    // HTTP route macros (`#[get("/")]`, `#[post(...)]`, Rocket /
    // Actix) are `attribute_item` SIBLINGS preceding the
    // `function_item`; the function's own `source_snippet` never
    // contains them, so classify the entry point here at
    // extraction time where the attribute is in reach.
    let entry_point = if rust_http_route_attribute(node, source) {
        Some(EntryPointKind::HttpRoute)
    } else {
        None
    };
    let body_features = extract_rust_body_features(node, &name, source);
    let mut entity = rust_item_entity(node, source, file_path, name, scope.as_deref(), entity_type);
    entity.body_features = Some(body_features);
    entity.entry_point = entry_point;
    entity.parameters = extract_rust_parameters(node, source);
    entity.returns_args = extract_rust_returns_args(node, source);
    Some(entity)
}

/// The entity of a named struct, trait or enum item, with only the fields every
/// item has. `None` when the item has no name node.
fn rust_declaration_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entity_type: EntityKind,
) -> Option<Entity> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    Some(rust_item_entity(
        node,
        source,
        file_path,
        name,
        scope.as_deref(),
        entity_type,
    ))
}

/// A struct entity, carrying its named fields in `metadata["fields"]` when it
/// has any.
fn rust_struct_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let mut entity = rust_declaration_entity(node, source, file_path, EntityKind::Struct)?;
    insert_nonempty_array(
        &mut entity.metadata,
        "fields",
        rust_struct_fields(node, source),
    );
    Some(entity)
}

/// An enum entity, carrying its variants in `metadata["variants"]` when it has
/// any.
fn rust_enum_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let mut entity = rust_declaration_entity(node, source, file_path, EntityKind::Enum)?;
    insert_nonempty_array(
        &mut entity.metadata,
        "variants",
        rust_enum_variants(node, source),
    );
    Some(entity)
}

/// Stores `values` under `key` as a JSON array; an empty list leaves the key out.
fn insert_nonempty_array(
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
    values: Vec<serde_json::Value>,
) {
    if !values.is_empty() {
        metadata.insert(key.to_string(), serde_json::Value::Array(values));
    }
}

/// The part of an entity every Rust item shares: name, place, snippet,
/// visibility and the inline-test mark. The function-only fields start empty.
fn rust_item_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    name: String,
    scope: Option<&str>,
    entity_type: EntityKind,
) -> Entity {
    Entity {
        qualified_name: qualified_name(file_path, scope, &name),
        name,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        // Check visibility: pub keyword
        visibility: check_rust_visibility(node, source),
        documented: None,
        non_production: None,
        // Inline test surface (`#[test]`, `#[cfg(test)] mod tests`,
        // …) recorded here, where the attributes are in reach.
        // Reachability clears the entry point of anything marked.
        metadata: test_context_metadata(node, source).into(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    }
}

/// §M7 — Rust: crate-root `static` / `const` item use-def chains.
///
/// Rust doesn't have module-level mutable variables like Python; the
/// equivalent here is top-level `const`/`static` items. Collects those
/// and every subsequent identifier use.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    if root.kind() != "source_file" {
        return;
    }
    let mut defs: HashMap<String, u32> = HashMap::new();
    // §M5 — what each definition was built FROM, keyed like `defs`.
    let mut def_sources: HashMap<String, Vec<String>> = HashMap::new();
    collect_module_item_defs(root, source, &mut defs, &mut def_sources);
    if defs.is_empty() {
        return;
    }
    let uses = collect_module_item_uses(root, source, &defs);
    chains.extend(sorted_use_def_chains(defs, uses, def_sources));
}

/// The crate-root `const` / `static` names, each with the line of its first
/// definition, and (§M5) what that definition's initialiser is built from.
fn collect_module_item_defs(
    root: tree_sitter::Node,
    source: &str,
    defs: &mut HashMap<String, u32>,
    def_sources: &mut HashMap<String, Vec<String>>,
) {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if !matches!(child.kind(), "const_item" | "static_item") {
            continue;
        }
        let Some(name) = child.child_by_field_name("name") else {
            continue;
        };
        let def_line = child.start_position().row as u32 + 1;
        let t = node_text(name, source).to_string();
        if !is_rust_identifier(&t) {
            continue;
        }
        // §M5 — the initialiser of this const / static.
        if !defs.contains_key(&t) {
            let sources = child
                .child_by_field_name("value")
                .map(|v| rust_def_sources(v, source))
                .unwrap_or_default();
            if !sources.is_empty() {
                def_sources.insert(t.clone(), sources);
            }
        }
        defs.entry(t).or_insert(def_line);
    }
}

/// The lines, anywhere in the file, that read one of the module-level `defs`,
/// keyed like `defs`. A read on the definition's own line is not counted.
fn collect_module_item_uses(
    root: tree_sitter::Node,
    source: &str,
    defs: &HashMap<String, u32>,
) -> HashMap<String, Vec<u32>> {
    let mut uses: HashMap<String, Vec<u32>> = HashMap::new();
    walk_tree(root, &mut |n| {
        if n.kind() != "identifier" || rust_identifier_is_module_name_position(n) {
            return;
        }
        let text = node_text(n, source).to_string();
        if !defs.contains_key(&text) {
            return;
        }
        // A function that binds the same name — as a parameter or as its own
        // local — is talking about ITS variable, not the module's. Counting it
        // claims a read that never happens, and invents a coupling between two
        // parts of the file that never touch.
        if super::name_is_shadowed_by_enclosing_fn(
            n,
            &text,
            source,
            &["function_item", "closure_expression"],
            &["parameter", "let_declaration", "closure_parameters"],
        ) {
            return;
        }
        let line = n.start_position().row as u32 + 1;
        if let Some(&dl) = defs.get(&text) {
            if line == dl {
                return;
            }
        }
        uses.entry(text).or_default().push(line);
    });
    uses
}

/// True when an `identifier` cannot be a read of a module-level item: it is the
/// name a `const` / `static` or a function declares, or part of a
/// `field_expression`.
fn rust_identifier_is_module_name_position(n: tree_sitter::Node) -> bool {
    let Some(parent) = n.up() else {
        return false;
    };
    let pk = parent.kind();
    if matches!(pk, "const_item" | "static_item") && is_field_of(parent, "name", n) {
        return true;
    }
    if matches!(pk, "function_item" | "function_signature_item") && is_field_of(parent, "name", n) {
        return true;
    }
    pk == "field_expression"
}

/// True when `child` is the node `parent` holds under `field`.
fn is_field_of(parent: tree_sitter::Node, field: &str, child: tree_sitter::Node) -> bool {
    parent
        .child_by_field_name(field)
        .map(|f| f.id() == child.id())
        .unwrap_or(false)
}

/// Use-def bookkeeping turned into chains, ordered by definition line and then
/// name. Each chain's use lines are sorted and deduplicated; a name without
/// uses or sources gets empty lists.
fn sorted_use_def_chains(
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

/// Extract `use` statements as dependency edges.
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
    if node.kind() != "use_declaration" {
        return;
    }
    // A `use` inside `#[cfg(test)] mod tests` is not a dependency of the file:
    // it is not compiled into the library, and `use super::*;` — the idiom
    // every Rust unit test opens with — points at the file's OWN parent. Left
    // in, it draws an edge back up the module tree that closes a cycle with the
    // parent's ordinary `pub use child::Item;`, and the tool reports a
    // dependency cycle in code that has none. Two of the three cycles found in
    // one real Rust workspace were exactly this, and they also inflate the
    // fragility score, which counts cycles.
    if rust_in_test_context(node, source) {
        return;
    }
    let Some(arg) = node.child_by_field_name("argument") else {
        return;
    };
    // A `use` declaration is a TREE, not a string. Storing its raw text made
    // `use a::{b, c::d};` one unresolvable dependency and left the alias inside
    // the path (`crate::b::util as butil`), so no target ever matched a file.
    // Expand it into one structured path per imported item.
    let mut targets = Vec::new();
    expand_use_tree(arg, source, "", &mut targets, 0);
    for target in targets {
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

/// Receiver bindings from `use` declarations: the LOCAL name a module is bound
/// to → its full module path. `use a::b::Mod;` binds `Mod`, `use a::b::Mod as
/// M;` binds `M`, both to `a::b::Mod`.
///
/// Without these, a qualified call `Mod::f()` has no way back to the module:
/// the analyzer's weak "last path segment of some import" hint picks whichever
/// import was indexed last when several paths end in the same segment, and an
/// ALIAS has no segment to match at all.
pub(crate) fn collect_rust_import_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> super::ImportBindings {
    let mut out = super::ImportBindings::default();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "use_declaration" {
            return;
        }
        let Some(arg) = node.child_by_field_name("argument") else {
            return;
        };
        // `use crate::{scanners::*, …}` AT THE TOP OF THE FILE opens a whole
        // module to its bare names. One inside `mod tests` opens it to that
        // module only, and is left out.
        if node.up().is_some_and(|p| p.kind() == "source_file") {
            use_globs(arg, source, "", &mut out.star_imports, 0);
        }
        let mut pairs = Vec::new();
        expand_use_bindings(arg, source, "", &mut pairs, 0);
        for (local, exported, path) in pairs {
            // A `use` path is ambiguous between a MODULE and an ITEM until the
            // workspace is consulted, so emit both readings and let resolution
            // pick: `Mod::f()` uses the receiver binding, a bare `f()` the
            // symbol binding (exported name + CONTAINING module).
            out.receivers.insert(local.clone(), path.clone());
            let module = match path.rsplit_once("::") {
                Some((m, _)) => m.to_string(),
                None => path.clone(),
            };
            out.symbols.insert(local, (exported, module));
        }
    });
    out
}

/// Like [`expand_use_tree`], but yields `(local binding, exported name, full
/// path)`. The exported name is kept SEPARATE from the local alias: a bare call
/// to `use a::b::helper as bh;` is written `bh()` but the entity to find in
/// `a::b` is named `helper`.
fn expand_use_bindings(
    node: tree_sitter::Node,
    source: &str,
    prefix: &str,
    out: &mut Vec<(String, String, String)>,
    depth: usize,
) {
    // See `MAX_NESTING_DEPTH`: a hostile `use` tree stops here, never aborts.
    if depth >= super::MAX_NESTING_DEPTH {
        return;
    }
    match node.kind() {
        "use_as_clause" => push_use_as_binding(node, source, prefix, out),
        "scoped_use_list" => {
            let inner = scoped_use_list_prefix(node, source, prefix);
            if let Some(list) = node.child_by_field_name("list") {
                let mut cursor = list.walk();
                for child in list.named_children(&mut cursor) {
                    expand_use_bindings(child, source, &inner, out, depth + 1);
                }
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                expand_use_bindings(child, source, prefix, out, depth + 1);
            }
        }
        // A glob binds no single name.
        "use_wildcard" => {}
        _ => push_use_path_binding(node, source, prefix, out),
    }
}

/// The modules a `use` tree opens with `*`: `crate::scanners` for
/// `use crate::{scanners::*, strings::CowStr}`.
fn use_globs(
    node: tree_sitter::Node,
    source: &str,
    prefix: &str,
    out: &mut Vec<String>,
    depth: usize,
) {
    if depth >= super::MAX_NESTING_DEPTH {
        return;
    }
    match node.kind() {
        "scoped_use_list" => {
            let inner = scoped_use_list_prefix(node, source, prefix);
            if let Some(list) = node.child_by_field_name("list") {
                let mut cursor = list.walk();
                for child in list.named_children(&mut cursor) {
                    use_globs(child, source, &inner, out, depth + 1);
                }
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                use_globs(child, source, prefix, out, depth + 1);
            }
        }
        "use_wildcard" => push_use_wildcard(node, source, prefix, out),
        _ => {}
    }
}

/// `path as alias`: binds the alias — or the exported name when the clause has
/// no alias — to the full path.
fn push_use_as_binding(
    node: tree_sitter::Node,
    source: &str,
    prefix: &str,
    out: &mut Vec<(String, String, String)>,
) {
    let (Some(path), alias) = (
        node.child_by_field_name("path"),
        node.child_by_field_name("alias"),
    ) else {
        return;
    };
    let full = join_use_path(prefix, node_text(path, source).trim());
    let exported = full.rsplit("::").next().unwrap_or(&full).to_string();
    let local = match alias {
        Some(a) => node_text(a, source).trim().to_string(),
        None => exported.clone(),
    };
    out.push((local, exported, full));
}

/// A plain path item: binds its last segment, under that same name, to the full
/// path.
fn push_use_path_binding(
    node: tree_sitter::Node,
    source: &str,
    prefix: &str,
    out: &mut Vec<(String, String, String)>,
) {
    let seg = node_text(node, source).trim();
    if seg.is_empty() {
        return;
    }
    // `use a::b::{self, c}` — `self` binds the module `a::b` under its
    // own last segment, not a child named `self`.
    if seg == "self" {
        if !prefix.is_empty() {
            let local = prefix.rsplit("::").next().unwrap_or(prefix).to_string();
            out.push((local.clone(), local, prefix.to_string()));
        }
        return;
    }
    let full = join_use_path(prefix, seg);
    let exported = full.rsplit("::").next().unwrap_or(&full).to_string();
    out.push((exported.clone(), exported, full));
}

/// Flatten a `use` tree into individual `::`-joined paths.
///
/// Handles the four shapes tree-sitter-rust produces: a plain
/// `identifier`/`scoped_identifier`, a `use_as_clause` (the alias is dropped —
/// the PATH is what resolves to a file), a `scoped_use_list` (`a::{b, c::d}`,
/// recursing with the prefix), and a `use_wildcard` (`a::*` → the module `a`).
fn expand_use_tree(
    node: tree_sitter::Node,
    source: &str,
    prefix: &str,
    out: &mut Vec<String>,
    depth: usize,
) {
    // A `use a::{a::{…}}` nested past the ceiling stops here rather than
    // overflowing the stack. See `MAX_NESTING_DEPTH`.
    if depth >= super::MAX_NESTING_DEPTH {
        return;
    }
    match node.kind() {
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                expand_use_tree(path, source, prefix, out, depth + 1);
            }
        }
        "scoped_use_list" => expand_scoped_use_list(node, source, prefix, out, depth),
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                expand_use_tree(child, source, prefix, out, depth + 1);
            }
        }
        "use_wildcard" => push_use_wildcard(node, source, prefix, out),
        _ => push_use_path(node, source, prefix, out),
    }
}

/// The `a::b::{…}` arm of [`expand_use_tree`], lifted out so the dispatch stays
/// simple: each item of the list expands under the list's own extended prefix.
fn expand_scoped_use_list(
    node: tree_sitter::Node,
    source: &str,
    prefix: &str,
    out: &mut Vec<String>,
    depth: usize,
) {
    let inner = scoped_use_list_prefix(node, source, prefix);
    if let Some(list) = node.child_by_field_name("list") {
        let mut cursor = list.walk();
        for child in list.named_children(&mut cursor) {
            expand_use_tree(child, source, &inner, out, depth + 1);
        }
    }
}

/// `prefix::seg`, or `seg` alone at the root of a `use` tree.
fn join_use_path(prefix: &str, seg: &str) -> String {
    if prefix.is_empty() {
        seg.to_string()
    } else {
        format!("{prefix}::{seg}")
    }
}

/// The prefix the items of a `scoped_use_list` (`a::b::{…}`) sit under: `prefix`
/// extended by the list's own path, or `prefix` alone when it has none.
fn scoped_use_list_prefix(node: tree_sitter::Node, source: &str, prefix: &str) -> String {
    match node.child_by_field_name("path") {
        Some(p) => join_use_path(prefix, node_text(p, source)),
        None => prefix.to_string(),
    }
}

/// A glob import depends on the module it opens.
fn push_use_wildcard(node: tree_sitter::Node, source: &str, prefix: &str, out: &mut Vec<String>) {
    // `a::b::*` → depend on the module `a::b` itself.
    match node.named_child(0) {
        Some(path) => out.push(join_use_path(prefix, node_text(path, source))),
        None if !prefix.is_empty() => out.push(prefix.to_string()),
        None => {}
    }
}

/// A plain path item depends on its full path under `prefix`.
fn push_use_path(node: tree_sitter::Node, source: &str, prefix: &str, out: &mut Vec<String>) {
    let seg = node_text(node, source).trim();
    if seg.is_empty() {
        return;
    }
    // `use a::b::{self, c}` — `self` names the ACCUMULATED module
    // `a::b`, not a child called `self`.
    if seg == "self" {
        if !prefix.is_empty() {
            out.push(prefix.to_string());
        }
        return;
    }
    out.push(join_use_path(prefix, seg));
}

/// Extract function call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut scopes = rust_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        call_node(node, source, file_path, call_edges, scopes);
    });
}

/// Per-node visitor behind [`extract_calls`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
/// Every name whose TYPE the source writes, with the region it holds in.
///
/// `(start line, end line, name, type)` — the same shape Java's extractor
/// produces, and for the same reason: `w.value(1)` and `r.value(1)` are one
/// shape and two calls, and the declaration says which. Rust writes it on a
/// parameter (`a: &Bar`) and on a typed `let` (`let w: Writer = …`).
///
/// **Nothing is inferred.** `let q = other();` writes no type and contributes
/// nothing, so the call on `q` stays `undetermined` exactly as before. A
/// reference is unwrapped — `&Bar` is a `Bar` to call a method on — and a
/// generic keeps its OUTER name, because `Vec<Baz>`'s methods are `Vec`'s.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    names_typed_by(tree, source, outer_type_name, true)
}

/// The same names, typed by the first type ARGUMENT of what the source wrote.
///
/// `action: Option<ArgAction>` is an `Option`, which no tree here declares,
/// and `self.action.unwrap().is_set()` reaches the `ArgAction` inside it.
/// Both are recorded and the member being looked for decides which one
/// answers; a call written on the `Option` itself is moved back out by
/// [`collect_standard_receivers`].
pub(crate) fn collect_inner_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    names_typed_by(tree, source, inner_type_name, false)
}

/// Every name whose type the source writes, named by `pick` — a field typed
/// by a path into the crate kept whole where `whole_paths` says so, as
/// [`a_path_written_whole`] keeps it.
fn names_typed_by(
    tree: &tree_sitter::Tree,
    source: &str,
    pick: fn(tree_sitter::Node, &str) -> Option<String>,
    whole_paths: bool,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        // A STRUCT'S FIELD reaches its whole FILE. `self.cmd.get_positionals()`
        // asks what `cmd` is, and a struct and the `impl` that uses it live in
        // one file in every Rust codebase measured here. The file is the widest
        // region there is, so a parameter or a `let` of the same name still
        // wins — and where two structs in one file name a field alike with
        // different types, neither is recorded.
        let region = match node.kind() {
            "parameter" => enclosing_kind(node, &["function_item", "closure_expression"]),
            // `fn f<T: IntoResettable<u8>>(val: T)` writes the bound, and the
            // bound is the declaration a call on `val` reaches.
            "type_parameter" => enclosing_kind(node, &["function_item", "impl_item", "trait_item"]),
            "let_declaration" => enclosing_kind(node, &["block"]),
            "field_declaration" => enclosing_kind(node, &["source_file"]),
            _ => return,
        };
        let (Some(region), Some(pattern), Some(written)) = (
            region,
            node.child_by_field_name("name")
                .or_else(|| node.child_by_field_name("pattern"))
                .or_else(|| node.child_by_field_name("left")),
            node.child_by_field_name("type")
                .or_else(|| node.child_by_field_name("bound"))
                .or_else(|| node.child_by_field_name("bounds")),
        ) else {
            return;
        };
        if !matches!(
            pattern.kind(),
            "identifier" | "field_identifier" | "type_identifier"
        ) {
            return; // a destructuring pattern names no single receiver
        }
        let whole = (whole_paths && node.kind() == "field_declaration")
            .then(|| a_path_written_whole(written, source))
            .flatten();
        let Some(named) = whole.or_else(|| pick(written, source)) else {
            return;
        };
        found.push((
            region.start_position().row as u32 + 1,
            region.end_position().row as u32 + 1,
            node_text(pattern, source).to_string(),
            named,
        ));
    });
    drop_the_ambiguous(substitute_bounds(found))
}

/// `fn f<T: IntoResettable<u8>>(val: T)` writes two things: that `val` is a
/// `T`, and that a `T` is an `IntoResettable`. Only the second names a
/// declaration, so the first is rewritten through it.
fn substitute_bounds(found: Vec<(u32, u32, String, String)>) -> Vec<(u32, u32, String, String)> {
    let bounds: std::collections::HashMap<(u32, u32, &str), &str> = found
        .iter()
        .filter(|(_, _, name, _)| is_a_type_parameter(name))
        .map(|(start, end, name, named)| ((*start, *end, name.as_str()), named.as_str()))
        .collect();
    found
        .iter()
        .map(|(start, end, name, named)| {
            let bound = bounds.get(&(*start, *end, named.as_str())).copied();
            (
                *start,
                *end,
                name.clone(),
                bound.unwrap_or(named).to_string(),
            )
        })
        .collect()
}

/// Is this the name of a type parameter — one or two upper-case letters, or a
/// letter and a digit? That is what Rust calls them, and a real type has more.
fn is_a_type_parameter(name: &str) -> bool {
    name.len() <= 2
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Remove every name a region declares with two different types.
///
/// Two structs in one file may both have a `cmd`, of two types, and the file
/// is the region of each. Choosing between them needs to know which struct
/// `self` is, which is the thing this does not do.
fn drop_the_ambiguous(found: Vec<(u32, u32, String, String)>) -> Vec<(u32, u32, String, String)> {
    let mut seen: std::collections::HashMap<(u32, u32, &str), &str> = Default::default();
    let mut clashing: std::collections::HashSet<(u32, u32, String)> = Default::default();
    for (start, end, name, named) in &found {
        match seen.insert((*start, *end, name.as_str()), named.as_str()) {
            Some(before) if before != named.as_str() => {
                clashing.insert((*start, *end, name.clone()));
            }
            _ => {}
        }
    }
    found
        .iter()
        .filter(|(s, e, name, _)| !clashing.contains(&(*s, *e, name.clone())))
        .cloned()
        .collect()
}

/// Every struct field with the type it is written with, as `(struct, field,
/// type)`: `struct Arg { settings: ArgFlags }` gives `(Arg, settings,
/// ArgFlags)`, so `a.settings.set(…)` with `a: &Arg` reads `ArgFlags` and not
/// the `settings` some other struct in the file declares.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "enum_variant" {
            variant_parts(node, source, &mut found);
            return;
        }
        if node.kind() == "impl_item" {
            the_item_it_iterates(node, source, &mut found);
            return;
        }
        if node.kind() != "field_declaration" {
            return;
        }
        let Some(owner) = enclosing_kind(node, &["struct_item", "enum_item", "union_item"])
            .and_then(|s| s.child_by_field_name("name"))
        else {
            return;
        };
        let (Some(name), Some(written)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("type"),
        ) else {
            return;
        };
        let (owner, name) = (node_text(owner, source), node_text(name, source));
        if let Some(named) =
            a_path_written_whole(written, source).or_else(|| outer_type_name(written, source))
        {
            found.push((owner.to_string(), name.to_string(), named));
        }
        element_fields(owner, name, written, source, &mut found);
    });
    found
}

/// `ast: ast::ParserBuilder`, or `&'a ast::ParserBuilder`: a field typed by a
/// path into the crate, kept whole — its last segment may name another
/// type of the crate as well, which only the analysis can tell. A standard
/// path is the job of [`outer_type_name`].
fn a_path_written_whole(written: tree_sitter::Node, source: &str) -> Option<String> {
    let bare = match written.kind() {
        "reference_type" => written.child_by_field_name("type")?,
        _ => written,
    };
    let bare = match bare.kind() {
        "generic_type" => bare.child_by_field_name("type")?,
        _ => bare,
    };
    let text = node_text(bare, source);
    (bare.kind() == "scoped_type_identifier" && !from_the_standard_library(text))
        .then(|| text.to_string())
}

/// The parts of a tuple variant: `Text(CowStr<'a>)` of `enum Event` gives
/// `(Event, Text#0, CowStr)`, which `Event::Text(s) => s.into_static()`
/// reads for `s`.
fn variant_parts(
    variant: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(String, String, String)>,
) {
    let (Some(owner), Some(name), Some(body)) = (
        enclosing_kind(variant, &["enum_item"]).and_then(|e| e.child_by_field_name("name")),
        variant.child_by_field_name("name"),
        variant
            .child_by_field_name("body")
            .filter(|b| b.kind() == "ordered_field_declaration_list"),
    ) else {
        return;
    };
    let owner = node_text(owner, source);
    let mut walker = body.walk();
    for (at, written) in body.children_by_field_name("type", &mut walker).enumerate() {
        // `Parse(ast::Error)` NAMES ANOTHER MODULE'S `Error`, which the
        // crate's own `Error` must not stand for: kept whole, as no type name.
        let qualified = written.kind() == "scoped_type_identifier"
            && !from_the_standard_library(node_text(written, source));
        let named = if qualified {
            Some(node_text(written, source).to_string())
        } else {
            outer_type_name(written, source)
        };
        if let Some(named) = named {
            let named = if named == "Self" {
                owner.to_string()
            } else {
                named
            };
            found.push((
                owner.to_string(),
                format!("{}{VARIANT_PART}{at}", node_text(name, source)),
                named,
            ));
        }
    }
}

/// `impl<'a> Iterator for ClassUnicodeIter<'a> { type Item = &'a
/// ClassUnicodeRange; … }` gives `(ClassUnicodeIter, <Item>,
/// ClassUnicodeRange)`: what a loop over that type takes.
fn the_item_it_iterates(
    item: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(String, String, String)>,
) {
    let an_iterator = item
        .child_by_field_name("trait")
        .is_some_and(|t| node_text(t, source).rsplit("::").next() == Some("Iterator"));
    let (Some(own), Some(body)) = (
        item.child_by_field_name("type").filter(|_| an_iterator),
        item.child_by_field_name("body"),
    ) else {
        return;
    };
    let Some(own) = outer_type_name(own, source) else {
        return;
    };
    let written = body
        .named_children(&mut body.walk())
        .find(|n| {
            n.kind() == "type_item"
                && n.child_by_field_name("name")
                    .is_some_and(|name| node_text(name, source) == "Item")
        })
        .and_then(|n| n.child_by_field_name("type"));
    if let Some(named) = written.and_then(|t| outer_type_name(t, source)) {
        found.push((own, ITERATOR_ITEM.to_string(), named));
    }
}

/// The member name under which [`collect_fields`] records what a type's
/// `Iterator` impl yields.
pub(crate) const ITERATOR_ITEM: &str = "<Item>";

/// What separates a variant from the place of one of its parts: `Text#0`.
pub(crate) const VARIANT_PART: char = '#';

/// WHAT ONE ELEMENT OF A FIELD IS, under names no source can write.
///
/// `groups: Vec<ArgGroup>` gives `(Command, groups[], ArgGroup)`, which a loop
/// or a closure over `self.groups` reads; `subcommands: Vec<Self>` holds the
/// struct itself. A type with TWO arguments is a map, whose `.iter()` yields
/// a pair and not its first argument: `args: FlatMap<Id, MatchedArg>` gives
/// `args[0]` and `args[1]`, which `|(_, matched)|` reads, and no `args[]`.
fn element_fields(
    owner: &str,
    name: &str,
    written: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(String, String, String)>,
) {
    let itself = |named: String| {
        if named == "Self" {
            owner.to_string()
        } else {
            named
        }
    };
    let mut arguments = type_arguments_of(written);
    // `aliases: Vec<(Str, bool)>` HOLDS PAIRS: its parts are recorded as a
    // map's are, `aliases[0]` and `aliases[1]`, for `|a| a.0.as_str()`.
    if let [pair] = arguments.as_slice() {
        if pair.kind() == "tuple_type" {
            let mut walker = pair.walk();
            arguments = pair.named_children(&mut walker).collect();
            for (at, part) in arguments.iter().enumerate() {
                if let Some(named) = outer_type_name(*part, source) {
                    found.push((owner.to_string(), format!("{name}[{at}]"), itself(named)));
                }
            }
            return;
        }
    }
    if arguments.len() == 2 {
        for (at, argument) in arguments.iter().enumerate() {
            if let Some(named) = outer_type_name(*argument, source) {
                found.push((owner.to_string(), format!("{name}[{at}]"), itself(named)));
            }
        }
        return;
    }
    if let Some(element) = inner_type_name(written, source) {
        found.push((owner.to_string(), format!("{name}[]"), itself(element)));
    }
}

/// The TYPE arguments a written generic carries, through a reference:
/// `&FlatMap<Id, MatchedArg>` is `[Id, MatchedArg]`. Lifetimes and
/// associated-type bindings are not types of an element.
fn type_arguments_of(written: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut at = written;
    while at.kind() == "reference_type" {
        match at.child_by_field_name("type") {
            Some(inner) => at = inner,
            None => return Vec::new(),
        }
    }
    if at.kind() != "generic_type" {
        return Vec::new();
    }
    let Some(arguments) = at.child_by_field_name("type_arguments") else {
        return Vec::new();
    };
    let mut walker = arguments.walk();
    arguments
        .named_children(&mut walker)
        .filter(|c| !matches!(c.kind(), "lifetime" | "type_binding"))
        .collect()
}

/// The name a type expression calls its own: `&mut Bar` is `Bar`,
/// `Vec<Baz>` is `Vec`, `std::path::PathBuf` is `PathBuf`.
fn outer_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    match node.kind() {
        "type_identifier" => Some(node_text(node, source).to_string()),
        // `keys: std::slice::Iter<'a, K>` NAMES THE STANDARD LIBRARY'S `Iter`,
        // and the whole path says so: cut to `Iter`, it read as clap's own
        // `flat_map::Iter`, and `self.keys.next()` called that one's `next`.
        "scoped_type_identifier" if from_the_standard_library(node_text(node, source)) => {
            Some(node_text(node, source).to_string())
        }
        // `impl IntoResettable<u8>` NAMES A TRAIT, and the trait is what a call
        // on that parameter reaches.
        "reference_type"
        | "generic_type"
        | "scoped_type_identifier"
        | "abstract_type"
        | "removed_trait_bound"
        | "trait_bounds" => {
            let mut cursor = node.walk();
            let children: Vec<tree_sitter::Node> = node.named_children(&mut cursor).collect();
            children.iter().find_map(|c| outer_type_name(*c, source))
        }
        _ => None,
    }
}

/// Whether a written path starts at one of the standard library's crates.
fn from_the_standard_library(path: &str) -> bool {
    ["std::", "core::", "alloc::"]
        .iter()
        .any(|root| path.trim_start_matches("::").starts_with(root))
}

/// The items a `#[cfg(…)]` attribute gates: `(first line, last line, the
/// predicate inside the parentheses)`. clap writes `print` twice, under
/// `#[cfg(feature = "color")]` and `#[cfg(not(feature = "color"))]`, and only
/// the build's features say which one a call reaches.
pub(crate) fn collect_cfg_regions(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "attribute_item" {
            return;
        }
        let text = node_text(node, source).trim();
        let Some(predicate) = text
            .strip_prefix("#[cfg(")
            .and_then(|rest| rest.strip_suffix(")]"))
        else {
            return;
        };
        let mut item = node.next_named_sibling();
        while let Some(next) = item.filter(|n| {
            matches!(
                n.kind(),
                "attribute_item" | "line_comment" | "block_comment"
            )
        }) {
            item = next.next_named_sibling();
        }
        if let Some(item) = item {
            found.push((
                item.start_position().row as u32 + 1,
                item.end_position().row as u32 + 1,
                predicate.to_string(),
            ));
        }
    });
    found
}

/// Every function returning a tuple: `(line, name, "Arg,Arg")`.
///
/// `fn two_args_of(…) -> Option<(&Arg, &Arg)>` and `fn args(&self) -> impl
/// Iterator<Item = (&Id, &MatchedArg)>` say what each part of a pattern holds
/// — `if let Some((first, second)) = …`, `.filter(|(_, matched)| …)` — and
/// nothing else in the report records the parts.
pub(crate) fn collect_tuple_returns(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(node.kind(), "function_item" | "function_signature_item") {
            return;
        }
        let (Some(name), Some(returned)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("return_type"),
        ) else {
            return;
        };
        let Some(tuple) = the_tuple_inside(returned, source) else {
            // OR A TYPE OF THE TREE THAT ITERATES TUPLES: `-> flat_map::Iter<'_,
            // Id, MatchedArg>`, recorded with its arguments as `@Iter<Id,
            // MatchedArg>`, for the analysis to read through the `Iterator`
            // impl that type writes.
            if let Some(generic) = a_generic_written(returned, source) {
                found.push((
                    node.start_position().row as u32 + 1,
                    node_text(name, source).to_string(),
                    generic,
                ));
            }
            return;
        };
        let mut walker = tuple.walk();
        let parts: Vec<String> = tuple
            .named_children(&mut walker)
            .map(|part| outer_type_name(part, source).unwrap_or_default())
            .collect();
        found.push((
            node.start_position().row as u32 + 1,
            node_text(name, source).to_string(),
            parts.join(","),
        ));
    });
    found
}

/// `@Iter<Id,MatchedArg>` for a written `Iter<'_, Id, MatchedArg>`, behind a
/// reference or a path: the type and its type arguments, lifetimes left out.
fn a_generic_written(written: tree_sitter::Node, source: &str) -> Option<String> {
    let written = match written.kind() {
        "reference_type" => written.child_by_field_name("type")?,
        _ => written,
    };
    if written.kind() != "generic_type" {
        return None;
    }
    let named = written.child_by_field_name("type")?;
    let leaf = node_text(named, source).rsplit("::").next()?.to_string();
    let arguments = written.child_by_field_name("type_arguments")?;
    let mut walker = arguments.walk();
    let parts: Vec<String> = arguments
        .named_children(&mut walker)
        .filter(|a| a.kind() != "lifetime")
        .map(|a| outer_type_name(a, source).unwrap_or_default())
        .collect();
    (!parts.is_empty()).then(|| format!("@{leaf}<{}>", parts.join(",")))
}

/// What each type of the file iterates as a tuple, written in terms of its
/// own type parameters: `impl<'a, K, V> Iterator for Iter<'a, K, V> { type
/// Item = (&'a K, &'a V); }` is `("Iter", "K,V", "K,V")`.
pub(crate) fn collect_iterator_items(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "impl_item" {
            return;
        }
        let a_iterator = node
            .child_by_field_name("trait")
            .is_some_and(|t| node_text(t, source).rsplit("::").next() == Some("Iterator"));
        let (Some(own), Some(body)) = (
            node.child_by_field_name("type").filter(|_| a_iterator),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let Some(written) = a_generic_written(own, source) else {
            return;
        };
        let Some(item) = the_item_tuple(body, source) else {
            return;
        };
        let (name, parameters) = written
            .trim_start_matches('@')
            .trim_end_matches('>')
            .split_once('<')
            .map(|(n, p)| (n.to_string(), p.to_string()))
            .unwrap_or_default();
        found.push((name, parameters, item));
    });
    found
}

/// The parts of an `Iterator` impl's `type Item = (…)`, by their outer names.
fn the_item_tuple(body: tree_sitter::Node, source: &str) -> Option<String> {
    let mut walker = body.walk();
    let item = body.named_children(&mut walker).find(|n| {
        n.kind() == "type_item"
            && n.child_by_field_name("name")
                .is_some_and(|name| node_text(name, source) == "Item")
    })?;
    let tuple = item
        .child_by_field_name("type")
        .filter(|t| t.kind() == "tuple_type")?;
    let mut walker = tuple.walk();
    let parts: Vec<String> = tuple
        .named_children(&mut walker)
        .map(|part| outer_type_name(part, source).unwrap_or_default())
        .collect();
    Some(parts.join(","))
}

/// The tuple a return type holds: itself, behind a reference, or as the one
/// value of an `Option`, a `Result`, a `Box` or an iterator's `Item`.
fn the_tuple_inside<'t>(
    written: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    match written.kind() {
        "tuple_type" => Some(written),
        "reference_type" => the_tuple_inside(written.child_by_field_name("type")?, source),
        "abstract_type" => the_tuple_inside(written.child_by_field_name("trait")?, source),
        "generic_type" => {
            let wrapper = node_text(written.child_by_field_name("type")?, source);
            let arguments = written.child_by_field_name("type_arguments")?;
            let mut walker = arguments.walk();
            let first = arguments.named_children(&mut walker).next()?;
            match (wrapper, first.kind()) {
                ("Iterator" | "DoubleEndedIterator" | "ExactSizeIterator", "type_binding") => {
                    the_tuple_inside(first.child_by_field_name("type")?, source)
                }
                ("Option" | "Result" | "Box", _) => the_tuple_inside(first, source),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A name bound to what an expression produced: `let x = f();`.
///
/// Rust writes the type of most locals nowhere — it is inferred — so a call on
/// one reached no declaration at all. What the source DOES write is the
/// expression that filled the name, and the call at the end of that expression
/// is the one whose result the name holds.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Binding {
    /// First line of the region the name holds in.
    pub from: u32,
    /// Last line of that region.
    pub to: u32,
    /// The name itself.
    pub name: String,
    /// The line the initialising expression is written on.
    pub line: u32,
    /// The last call in that expression — the one whose result the name holds
    /// — or, where the expression is not a call, the name it ends at.
    pub produced_by: String,
    /// Whether `produced_by` is a call or a name.
    pub from_a_call: bool,
}

/// Every `let x = …` and `if let Some(x) = …` in the file.
pub(crate) fn collect_bindings(tree: &tree_sitter::Tree, source: &str) -> Vec<Binding> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "macro_invocation" {
            found.extend(bindings_inside_macro(node, source));
        } else {
            bind_one(node, source, &mut found);
        }
    });
    found
}

/// The bindings written INSIDE a macro invocation:
/// `assert!(cmd.get_arguments().any(|x| x.get_id() == id))`.
///
/// The calls in a macro's arguments are read by re-parsing its token tree
/// (`calls_inside_macro`), so `x.get_id()` was a call whose receiver no
/// binding named: the closure that binds `x` was in the same token tree, read
/// by nobody. The same fragment, read the same way, with its lines put back
/// where the macro was written.
fn bindings_inside_macro(node: tree_sitter::Node, source: &str) -> Vec<Binding> {
    let Some(tree_node) = node.child_by_field_name("macro").and(node.named_child(1)) else {
        return Vec::new();
    };
    let text = node_text(tree_node, source);
    if tree_node.kind() != "token_tree" || text.contains('$') {
        return Vec::new();
    }
    let Some((inner, wrapped)) = parse_fragment(text) else {
        return Vec::new();
    };
    // Line 1 of the fragment is the scaffolding; line 2 is the macro's own.
    let shift = tree_node.start_position().row as u32;
    let mut found = Vec::new();
    walk_tree(inner.root_node(), &mut |child| {
        bind_one(child, &wrapped, &mut found)
    });
    for binding in &mut found {
        binding.from += shift - 1;
        binding.to += shift - 1;
        binding.line += shift - 1;
    }
    found
}

/// The bindings one node makes: a `let`, an `if let`, a loop or a closure.
fn bind_one(node: tree_sitter::Node, source: &str, found: &mut Vec<Binding>) {
    if node.kind() == "match_arm" {
        found.extend(the_parts_a_variant_binds(node, source));
        return;
    }
    let Some((region, pattern)) = where_a_node_binds(node, source) else {
        return;
    };
    // A CLOSURE GIVEN TO A FUNCTION OF THE TREE takes what that function's
    // bound says, `F: Fn(&Arg) -> bool`, and not the receiver's elements.
    if let Some(given) = a_closure_given_to_a_function(node, source) {
        found.extend(a_closure_parameter_given(
            node, region, pattern, given, source,
        ));
        return;
    }
    let source_of_the_value = match node.kind() {
        "closure_expression" => what_the_closure_runs_over(node),
        _ => node.child_by_field_name("value"),
    };
    let (Some(region), Some(pattern), Some(value)) = (region, pattern, source_of_the_value) else {
        return;
    };
    // A loop or a closure receives ELEMENTS; a `let` holds the iterator.
    let element = matches!(node.kind(), "for_expression" | "closure_expression");
    // A `let` IS SEEN FROM THE LINE AFTER IT: in `let mut output =
    // output.clone();` the `output` on the right is the one bound before.
    let first = match node.kind() {
        "let_declaration" => node.end_position().row as u32 + 2,
        _ => region.start_position().row as u32 + 1,
    };
    let region = (first, region.end_position().row as u32 + 1);
    let before = found.len();
    bind_what_it_receives(pattern, value, element, region, source, found);
    if node.kind() == "let_condition" && node.child_by_field_name("pattern") != Some(pattern) {
        taken_out_of_the_wrapper(&mut found[before..]);
    }
}

/// `if let Some(span) = fmter.aux_span` TAKES THE VALUE OUT of the field's
/// `Option<&Span>`: what the field holds inside, `aux_span[]`.
fn taken_out_of_the_wrapper(bound: &mut [Binding]) {
    for binding in bound {
        if !binding.from_a_call && !binding.produced_by.ends_with("[]") {
            binding.produced_by.push_str("[]");
        }
    }
}

/// `Event::Text(s) => s.into_static()`: each name of a tuple variant's
/// pattern holds that part of the variant, `Event::Text#0`, in the arm's
/// value.
fn the_parts_a_variant_binds(arm: tree_sitter::Node, source: &str) -> Vec<Binding> {
    let (Some(pattern), Some(value)) = (
        arm.child_by_field_name("pattern"),
        arm.child_by_field_name("value"),
    ) else {
        return Vec::new();
    };
    // `HirKind::Class(hir::Class::Unicode(ref cls))` NESTS one variant in
    // another, and each names its own: `cls` is part 0 of `Class::Unicode`.
    let mut found = Vec::new();
    walk_tree(pattern, &mut |node| {
        if node.kind() == "tuple_struct_pattern" {
            found.extend(the_parts_of_one_variant(arm, node, value, source));
        }
    });
    found
}

/// The names one tuple variant pattern binds, each to its part.
fn the_parts_of_one_variant(
    arm: tree_sitter::Node,
    pattern: tree_sitter::Node,
    value: tree_sitter::Node,
    source: &str,
) -> Vec<Binding> {
    let Some(variant) = pattern.child_by_field_name("type") else {
        return Vec::new();
    };
    let variant = node_text(variant, source);
    if !variant.contains("::") {
        return Vec::new();
    }
    // The first named child is the variant's path; the parts follow it.
    let mut walker = pattern.walk();
    let parts: Vec<tree_sitter::Node> = pattern.named_children(&mut walker).skip(1).collect();
    let (from, to) = (
        value.start_position().row as u32 + 1,
        value.end_position().row as u32 + 1,
    );
    parts
        .iter()
        .enumerate()
        .map(|(at, part)| (at, past_mut(past_a_reference(*part))))
        .map(|(at, part)| (at, past_ref(part)))
        .filter(|(_, part)| part.kind() == "identifier")
        .map(|(at, part)| Binding {
            from,
            to,
            name: node_text(part, source).to_string(),
            line: arm.start_position().row as u32 + 1,
            produced_by: format!("{variant}{VARIANT_PART}{at}"),
            from_a_call: false,
        })
        .collect()
}

/// `ref s` in a pattern binds `s`.
fn past_ref(pattern: tree_sitter::Node) -> tree_sitter::Node {
    if pattern.kind() != "ref_pattern" {
        return pattern;
    }
    pattern
        .named_children(&mut pattern.walk())
        .find(|c| c.kind() == "identifier")
        .unwrap_or(pattern)
}

/// The region a binding node binds in and the pattern it binds, or `None`
/// for a node that binds nothing.
fn where_a_node_binds<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(Option<tree_sitter::Node<'t>>, Option<tree_sitter::Node<'t>>)> {
    Some(match node.kind() {
        "let_declaration" => (
            enclosing_kind(node, &["block"]),
            node.child_by_field_name("pattern"),
        ),
        // `if let Some(x) = …` BINDS IN ITS OWN BLOCK, not in the `else if`
        // after it: `else if let Some(expected) = expected.num_values()` and
        // `else if actual < expected.min_values()` are two `expected`s.
        "let_condition" => (
            enclosing_kind(node, &["if_expression", "while_expression"]).and_then(|around| {
                around
                    .child_by_field_name("consequence")
                    .or_else(|| around.child_by_field_name("body"))
            }),
            node.child_by_field_name("pattern")
                .and_then(|p| inside_the_wrapper(p, source)),
        ),
        // `for arg in self.get_arguments()` binds each element of what the
        // call returns, and `-> impl Iterator<Item = &Arg>` writes that
        // element down as its type argument.
        "for_expression" => (
            node.child_by_field_name("body"),
            node.child_by_field_name("pattern"),
        ),
        // `self.get_arguments().filter(|a| a.is_positional())` binds `a`
        // to what the receiver yields, exactly as the loop above does.
        "closure_expression" => (
            node.child_by_field_name("body"),
            only_closure_parameter(node),
        ),
        _ => return None,
    })
}

/// The binding of a closure's one named parameter to the function it is given
/// to, `two_args_of(0)`.
fn a_closure_parameter_given(
    closure: tree_sitter::Node,
    region: Option<tree_sitter::Node>,
    pattern: Option<tree_sitter::Node>,
    given: String,
    source: &str,
) -> Option<Binding> {
    let region = region?;
    let pattern = pattern.filter(|p| p.kind() == "identifier")?;
    Some(Binding {
        from: region.start_position().row as u32 + 1,
        to: region.end_position().row as u32 + 1,
        name: node_text(pattern, source).to_string(),
        line: closure.start_position().row as u32 + 1,
        produced_by: given,
        from_a_call: true,
    })
}

/// The bindings one pattern makes from one value over `(from, to)`.
fn bind_what_it_receives(
    pattern: tree_sitter::Node,
    value: tree_sitter::Node,
    element: bool,
    (from, to): (u32, u32),
    source: &str,
    found: &mut Vec<Binding>,
) {
    let pattern = if element {
        past_a_reference(pattern)
    } else {
        pattern
    };
    if pattern.kind() != "identifier" {
        if element {
            found.extend(the_pair_a_map_yields(pattern, value, source, from, to));
            found.extend(what_enumerate_hands_on(pattern, value, source, (from, to)));
        }
        found.extend(the_parts_a_call_returns(
            pattern,
            value,
            element,
            (from, to),
            source,
        ));
        return; // any other destructuring names no single receiver
    }
    let Some((produced, line, from_a_call)) = what_the_value_ends_at(value, source, element) else {
        return;
    };
    found.push(Binding {
        from,
        to,
        name: node_text(pattern, source).to_string(),
        line,
        produced_by: produced,
        from_a_call,
    });
}

/// `mut tree` in a pattern binds `tree`: `let (mut tree, allocs) = …`.
fn past_mut(pattern: tree_sitter::Node) -> tree_sitter::Node {
    if pattern.kind() != "mut_pattern" {
        return pattern;
    }
    let mut walker = pattern.walk();
    let inner = pattern
        .named_children(&mut walker)
        .find(|c| c.kind() != "mutable_specifier");
    inner.unwrap_or(pattern)
}

/// `for (idx, fragment) in fragments.iter().enumerate()`: the second name
/// takes what the loop over `fragments.iter()` would, the first a count.
fn what_enumerate_hands_on(
    pattern: tree_sitter::Node,
    value: tree_sitter::Node,
    source: &str,
    region: (u32, u32),
) -> Option<Binding> {
    let function = value
        .child_by_field_name("function")
        .filter(|_| value.kind() == "call_expression")?;
    let enumerated = function
        .child_by_field_name("field")
        .is_some_and(|field| node_text(field, source) == "enumerate");
    let parts: Vec<tree_sitter::Node> = pattern.named_children(&mut pattern.walk()).collect();
    let [_, item] = parts.as_slice() else {
        return None;
    };
    let item = past_mut(past_a_reference(*item));
    if !enumerated || pattern.kind() != "tuple_pattern" || item.kind() != "identifier" {
        return None;
    }
    let (produced, line, from_a_call) =
        what_the_value_ends_at(function.child_by_field_name("value")?, source, true)?;
    Some(Binding {
        from: region.0,
        to: region.1,
        name: node_text(item, source).to_string(),
        line,
        produced_by: produced,
        from_a_call,
    })
}

/// `|&arg|` and `for &x in …` bind the name inside the reference.
fn past_a_reference(pattern: tree_sitter::Node) -> tree_sitter::Node {
    if pattern.kind() != "reference_pattern" {
        return pattern;
    }
    let mut walker = pattern.walk();
    let inner = pattern
        .named_children(&mut walker)
        .find(|c| c.kind() != "mutable_specifier");
    inner.unwrap_or(pattern)
}

/// `self.args.iter().filter(|(_, matched)| matched.check_explicit(…))`: a map
/// field yields `(key, value)` pairs, and each name of a two-part tuple
/// pattern holds that part — `self.args[1]`, which the field table types from
/// `args: FlatMap<Id, MatchedArg>`. Only over a field path, where the struct
/// says what the map holds; `_` binds nothing and keeps its place.
fn the_pair_a_map_yields(
    pattern: tree_sitter::Node,
    value: tree_sitter::Node,
    source: &str,
    from: u32,
    to: u32,
) -> Vec<Binding> {
    if pattern.kind() != "tuple_pattern" {
        return Vec::new();
    }
    let mut walker = pattern.walk();
    let parts: Vec<tree_sitter::Node> = pattern
        .children(&mut walker)
        .filter(|c| !matches!(c.kind(), "(" | "," | ")"))
        .collect();
    let Some(path) = an_element_of_a_field_path(value, source) else {
        return Vec::new();
    };
    let (Some(map), 2) = (path.strip_suffix("[]"), parts.len()) else {
        return Vec::new();
    };
    parts
        .iter()
        .enumerate()
        .map(|(at, part)| (at, past_mut(past_a_reference(*part))))
        .filter(|(_, part)| part.kind() == "identifier")
        .map(|(at, part)| Binding {
            from,
            to,
            name: node_text(part, source).to_string(),
            line: crate::parser::call_site_line(value),
            produced_by: format!("{map}[{at}]"),
            from_a_call: false,
        })
        .collect()
}

/// `if let Some((first, second)) = cmd.two_args_of(…)` and `.filter(|(_,
/// matched)| …)` over `matcher.args()`: each name of a tuple pattern filled by
/// a CALL holds that part of what the call returns, `two_args_of[0]`, which
/// the resolver reads off the declaration's tuple (`collect_tuple_returns`).
fn the_parts_a_call_returns(
    pattern: tree_sitter::Node,
    value: tree_sitter::Node,
    element: bool,
    (from, to): (u32, u32),
    source: &str,
) -> Vec<Binding> {
    if pattern.kind() != "tuple_pattern" {
        return Vec::new();
    }
    let Some((called, line)) = call_at_the_end(value, source, element) else {
        return Vec::new();
    };
    let mut walker = pattern.walk();
    let parts: Vec<tree_sitter::Node> = pattern
        .children(&mut walker)
        .filter(|c| !matches!(c.kind(), "(" | "," | ")"))
        .collect();
    parts
        .iter()
        .enumerate()
        .map(|(at, part)| (at, past_mut(past_a_reference(*part))))
        .filter(|(_, part)| part.kind() == "identifier")
        .map(|(at, part)| Binding {
            from,
            to,
            name: node_text(part, source).to_string(),
            line,
            produced_by: format!("{called}[{at}]"),
            from_a_call: true,
        })
        .collect()
}

/// The one name inside `Some(x)` or `Ok(x)`, and nothing else.
fn inside_the_wrapper<'t>(
    pattern: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    if pattern.kind() != "tuple_struct_pattern" {
        return None;
    }
    let mut walker = pattern.walk();
    let named: Vec<tree_sitter::Node> = pattern.named_children(&mut walker).collect();
    match named.as_slice() {
        // `Err(error)` HOLDS THE ERROR, which the type a call returns names
        // second — `ClapResult<()>` writes only the value — so it binds
        // nothing: read as the value, `error.use_stderr()` left for `()`.
        [wrapper, _] if node_text(*wrapper, source) == "Err" => None,
        [_wrapper, only] => Some(*only),
        _ => None,
    }
}

/// Methods that hand back what they were given.
///
/// `self.get_num_args().unwrap_or_default().is_multiple()` calls
/// `is_multiple` on whatever `get_num_args` returned: none of these is
/// declared in the tree, none of them changes which type the next call lands
/// on, and stopping at one ended the chain at a name nothing could place.
pub(crate) const HANDS_IT_BACK: &[&str] = &[
    "unwrap",
    "expect",
    "unwrap_or_default",
    "unwrap_or",
    "unwrap_or_else",
    "ok",
    "clone",
    "cloned",
    "copied",
    "as_ref",
    "as_mut",
    "as_deref",
    "borrow",
    "borrow_mut",
    "to_owned",
    "as_slice",
    "as_mut_slice",
    "into_inner",
    "deref",
    // `a.or_else(|| b)` and `a.or(b)` hand back an `Option` of the same type.
    "or_else",
    "or",
    // AND THE ONES THAT HAND IT BACK ONE ELEMENT AT A TIME. `for sc in
    // self.subcommands.iter_mut()` types `sc` by what `subcommands` holds, and
    // the type the source writes for that field — `Vec<Command>` — says both
    // the container and the element. The call that follows decides which.
    "iter",
    "iter_mut",
    "into_iter",
    "drain",
];

/// Iterator adapters that pass the SAME elements on, fewer or reordered:
/// `self.groups.iter().filter(…).map(|grp| grp.id.clone())` hands `map`'s
/// closure a group. Looked through only where a name receives elements — a
/// `let` holding one of these holds an adapter, not a group — and never
/// `map`, `enumerate` or `zip`, which change what is yielded.
const PASSES_ELEMENTS_ON: &[&str] = &[
    "filter",
    "rev",
    "skip",
    "take",
    "skip_while",
    "take_while",
    "peekable",
    "inspect",
    "step_by",
    "fuse",
    "by_ref",
    "cycle",
];

/// Iterator methods that PICK ONE element, handing back an `Option` of it:
/// `.find(|sc| …).map(|sc| sc.get_name())` gives the second closure what the
/// first one was given. Looked through only where the call passes a closure,
/// as the iterator's always does: clap's own `Command::find(n)` takes a name
/// and returns an `Arg`.
const PICKS_ONE_ELEMENT: &[&str] = &["find", "max_by_key", "min_by_key", "max_by", "min_by"];

/// The name of the LAST call in an expression that names something — the one
/// that produced its value, looking past every method that hands it back.
///
/// `&f()?` is `f`; anything that is not a call names nothing.
///
/// `element` says the name receives what the value YIELDS — a loop variable,
/// a closure parameter — so `.iter()` and its kin may be looked through.
fn what_the_value_ends_at(
    value: tree_sitter::Node,
    source: &str,
    element: bool,
) -> Option<(String, u32, bool)> {
    if let Some((name, line)) = call_at_the_end(value, source, element)
        .or_else(|| an_index_into_a_call(value, source).filter(|_| !element))
    {
        return Some((name, line, true));
    }
    let line = crate::parser::call_site_line(value);
    if let Some(held) = a_value_written_whole(value, source, element) {
        return Some((held, line, false));
    }
    the_name_a_value_ends_at(value, source, element)
}

/// What a value holds where the source writes it whole rather than as a
/// call: an element of a field (`for sc in &mut self.subcommands`, `let
/// range = self.ranges[a]`), or the struct a literal builds, `FirstPass {
/// … }` written `FirstPass{}`.
fn a_value_written_whole(value: tree_sitter::Node, source: &str, element: bool) -> Option<String> {
    if element {
        return an_element_of_a_field_path(value, source);
    }
    if let Some(path) = an_element_of_a_path(value, source) {
        return Some(path);
    }
    if value.kind() != "struct_expression" {
        return None;
    }
    let named = node_text(value.child_by_field_name("name")?, source);
    let named = without_the_turbofish(named).unwrap_or_else(|| named.to_string());
    Some(format!("{named}{STRUCT_BUILT}"))
}

/// The field or the name a value ends at, past the calls that hand their
/// receiver back. A loop over a NAME takes its elements: `for r in
/// cls.iter()` and `for r in cls` are recorded `cls[]`.
fn the_name_a_value_ends_at(
    value: tree_sitter::Node,
    source: &str,
    element: bool,
) -> Option<(String, u32, bool)> {
    let mut at = value;
    loop {
        if names_what_it_holds(at, element) {
            let held = node_text(at, source);
            let held = if element && at.kind() == "identifier" {
                format!("{held}[]")
            } else {
                held.to_string()
            };
            return Some((held, crate::parser::call_site_line(at), false));
        }
        match at.kind() {
            // A FIELD OF AN ELEMENT is not the file's field of that name:
            // pulldown-cmark's `let end_ix = self.tree[cur_ix].item.start;`
            // holds the `usize` of `Item::start`, and read as `start`, the
            // name of a `TreeIndex` elsewhere in the file, `end_ix - start_ix`
            // became a call of `TreeIndex::sub` rustc never made. Which
            // struct an indexed value is, no rule here reads.
            "field_expression"
                if at
                    .child_by_field_name("value")
                    .is_some_and(|v| node_text(v, source).contains('[')) =>
            {
                return None
            }
            "field_expression" => at = at.child_by_field_name("field")?,
            // `for g in self.groups.iter()` and `list.iter().filter(|g| …)`:
            // the calls that hand their receiver back end at a field or a
            // name, which the source types just as it does `&self.groups`.
            "call_expression" => at = past_a_call_that_hands_it_back(at, source, element)?,
            // `&mut x` writes the `mut` as a child of its own, so the value
            // is the FIELD and not the first named child.
            "reference_expression"
            | "unary_expression"
            | "parenthesized_expression"
            | "try_expression" => {
                at = at
                    .child_by_field_name("value")
                    .or_else(|| at.named_child(0))?;
            }
            _ => return None,
        }
    }
}

/// `self.ranges[a]`, `&other.ranges[b]`: an element of a field path or a
/// name, written `self.ranges[]` as a loop over it is.
fn an_element_of_a_path(value: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = value;
    while matches!(
        at.kind(),
        "reference_expression" | "parenthesized_expression"
    ) {
        at = at
            .child_by_field_name("value")
            .or_else(|| at.named_child(0))?;
    }
    if at.kind() != "index_expression" {
        return None;
    }
    let indexed = at.named_child(0)?;
    if !matches!(indexed.kind(), "field_expression" | "identifier" | "self") {
        return None;
    }
    let path = node_text(indexed, source);
    path.split('.')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .then(|| format!("{path}[]"))
}

/// What a binding's `produced_by` ends with where a struct literal built
/// the value: `FirstPass{}`.
pub(crate) const STRUCT_BUILT: &str = "{}";

/// `&cmd.get_keymap()[&KeyType::Position(i)]`: an index into what a call
/// returned, as `get_keymap[]` — the analysis reads what indexing that type
/// hands back.
fn an_index_into_a_call(value: tree_sitter::Node, source: &str) -> Option<(String, u32)> {
    let mut at = value;
    while matches!(
        at.kind(),
        "reference_expression" | "parenthesized_expression"
    ) {
        at = at
            .child_by_field_name("value")
            .or_else(|| at.named_child(0))?;
    }
    if at.kind() != "index_expression" {
        return None;
    }
    let indexed = at.named_child(0)?;
    let (name, line) = call_at_the_end(indexed, source, false)?;
    Some((format!("{name}[]"), line))
}

/// What indexing each type of the file hands back: `impl Index<&KeyType>
/// for MKeyMap { type Output = Arg; }` is `("MKeyMap", "Arg")`.
pub(crate) fn collect_index_outputs(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "impl_item" {
            return;
        }
        let indexes = node.child_by_field_name("trait").is_some_and(|t| {
            let written = node_text(t, source);
            let leaf = written.split('<').next().unwrap_or(written);
            leaf.rsplit("::").next() == Some("Index")
        });
        let (Some(own), Some(body)) = (
            node.child_by_field_name("type").filter(|_| indexes),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let mut walker = body.walk();
        let output = body
            .named_children(&mut walker)
            .find(|n| {
                n.kind() == "type_item"
                    && n.child_by_field_name("name")
                        .is_some_and(|name| node_text(name, source) == "Output")
            })
            .and_then(|item| item.child_by_field_name("type"))
            .and_then(|written| outer_type_name(written, source));
        if let (Some(own), Some(output)) = (outer_type_name(own, source), output) {
            found.push((own, output));
        }
    });
    found
}

/// Whether the value ends here, at a name: a plain one, or — where the name
/// holds the value itself and not its elements — a field path. `let mut cmd =
/// self.cmd.clone();` HOLDS THE FIELD OF ITS STRUCT, and the whole path lets
/// the field be read on `Self` and not by its name alone.
fn names_what_it_holds(at: tree_sitter::Node, element: bool) -> bool {
    matches!(at.kind(), "identifier" | "field_identifier")
        || (!element && at.kind() == "field_expression" && a_plain_path(at))
}

/// `self.groups[]` for a loop or a closure over `&mut self.groups` or
/// `self.groups.iter()`: the whole field path, so the field is read on ITS
/// struct and not by its name alone, which several structs may declare.
fn an_element_of_a_field_path(value: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = value;
    loop {
        match at.kind() {
            "field_expression" if a_plain_path(at) => {
                return Some(format!("{}[]", node_text(at, source)));
            }
            "call_expression" => at = past_a_call_that_hands_it_back(at, source, true)?,
            "reference_expression" | "unary_expression" | "parenthesized_expression" => {
                at = at
                    .child_by_field_name("value")
                    .or_else(|| at.named_child(0))?;
            }
            _ => return None,
        }
    }
}

/// The receiver of a call that hands it back — `x` in `x.iter()` — or nothing.
/// An iterating call is looked through only where the name takes ELEMENTS.
fn past_a_call_that_hands_it_back<'t>(
    call: tree_sitter::Node<'t>,
    source: &str,
    element: bool,
) -> Option<tree_sitter::Node<'t>> {
    let function = call.child_by_field_name("function")?;
    let leaf = node_text(function.child_by_field_name("field")?, source);
    if !looked_through(leaf, element) && !(element && picks_one_element(call, leaf)) {
        return None;
    }
    function.child_by_field_name("value")
}

/// `X.find(|a| …)`: an iterator method picking one element, told apart from a
/// method of the tree by the closure it is passed.
fn picks_one_element(call: tree_sitter::Node, leaf: &str) -> bool {
    PICKS_ONE_ELEMENT.contains(&leaf)
        && call
            .child_by_field_name("arguments")
            .and_then(|arguments| arguments.named_child(0))
            .is_some_and(|first| first.kind() == "closure_expression")
}

/// Whether a chain is read past a call of this name: one that hands its
/// receiver back, and — for a name taking elements — one that iterates it or
/// passes its elements on.
fn looked_through(name: &str, element: bool) -> bool {
    let iterates = matches!(name, "iter" | "iter_mut" | "into_iter" | "drain");
    (HANDS_IT_BACK.contains(&name) && (element || !iterates))
        || (element && PASSES_ELEMENTS_ON.contains(&name))
}

/// The name of the LAST call in an expression that names something.
fn call_at_the_end(value: tree_sitter::Node, source: &str, element: bool) -> Option<(String, u32)> {
    let mut at = value;
    loop {
        match at.kind() {
            // `if c { a.get_x() } else { b.get_x() }` is what its first branch
            // ends at: both are one type, or the program would not compile.
            "if_expression" => {
                at = the_value_a_block_ends_at(at.child_by_field_name("consequence")?)?
            }
            // `match self.get_arg(id) { Some(arg) => arg, None => return … }`
            // hands back what the matched value holds.
            "match_expression" if unwraps_what_it_matches(at, source) => {
                at = at.child_by_field_name("value")?;
            }
            // `some!(self.get_arg(id))`: what the macro is given, marked with
            // the macro's name — the analysis looks through it only where the
            // tree defines that macro to unwrap, as clap's `ok!` and `some!`.
            "macro_invocation" => return a_call_a_macro_is_given(at, source),
            "call_expression" => match a_link_of_the_chain(at, source, element) {
                Link::EndsHere(found) => return found,
                Link::LooksThrough(receiver) => at = receiver,
            },
            "reference_expression"
            | "try_expression"
            | "unary_expression"
            | "parenthesized_expression" => {
                at = at
                    .child_by_field_name("value")
                    .or_else(|| at.named_child(0))?;
            }
            _ => return None,
        }
    }
}

/// One call of a chain read from its end: the call the value ends at, or
/// the receiver to read on from.
enum Link<'t> {
    EndsHere(Option<(String, u32)>),
    LooksThrough(tree_sitter::Node<'t>),
}

/// Whether a chain ends at this call or is read past it — a call that hands
/// its receiver back, or, for a name taking elements, one that passes them
/// on.
fn a_link_of_the_chain<'t>(call: tree_sitter::Node<'t>, source: &str, element: bool) -> Link<'t> {
    let Some(function) = call.child_by_field_name("function") else {
        return Link::EndsHere(None);
    };
    let leaf = function
        .child_by_field_name("field")
        .or_else(|| function.child_by_field_name("name"))
        .unwrap_or(function);
    let text = node_text(leaf, source);
    let name = text.rsplit("::").next().unwrap_or(text);
    if let Some(mapped) = what_a_mapping_closure_calls(call, name, source, element) {
        return Link::EndsHere(Some(mapped));
    }
    let passes_it_on = PASSES_ELEMENTS_ON.contains(&name) || picks_one_element(call, name);
    if !HANDS_IT_BACK.contains(&name) && !(element && passes_it_on) {
        // THE LINE THE CALL ITSELF IS ON, which a chain written down the page
        // does not share with the call it feeds.
        return Link::EndsHere(
            (!name.is_empty()).then(|| (name.to_string(), crate::parser::call_site_line(call))),
        );
    }
    match function.child_by_field_name("value") {
        Some(receiver) => Link::LooksThrough(receiver),
        None => Link::EndsHere(None),
    }
}

/// `ok!(self.try_get_arg(id))` as `ok!try_get_arg`, on the line the inner
/// call is written on.
fn a_call_a_macro_is_given(invocation: tree_sitter::Node, source: &str) -> Option<(String, u32)> {
    let name = node_text(invocation.child_by_field_name("macro")?, source);
    let given = invocation
        .named_child(1)
        .filter(|t| t.kind() == "token_tree")?;
    let (fragment, wrapped) = parse_fragment(node_text(given, source))?;
    let body = fragment
        .root_node()
        .named_child(0)?
        .child_by_field_name("body")?;
    let only = body
        .named_child(0)
        .filter(|_| body.named_child_count() == 1)?;
    let only = match only.kind() {
        "expression_statement" => only.named_child(0)?,
        _ => only,
    };
    let shift = given.start_position().row as u32;
    // AN ELEMENT OF A FIELD is what `.find(|s| …)` on `self.subcommands`
    // hands back, unwrapped: the path, as a loop over the field would bind it.
    // UNWRAPPED, the `Option` a `find` returns IS the element: read as one.
    let (called, line) = match an_element_of_a_field_path(only, &wrapped) {
        Some(path) => (path, crate::parser::call_site_line(only)),
        None => call_at_the_end(only, &wrapped, false)?,
    };
    Some((format!("{name}!{called}"), shift + line - 1))
}

/// The macros a file defines to unwrap what they are given:
/// `macro_rules! ok { ($expr:expr) => { match $expr { Ok(val) => val, Err(err)
/// => { return Err(err); } } }; }` hands back what `Ok` holds, as `?` does.
pub(crate) fn collect_unwrapping_macros(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "macro_definition" {
            return;
        }
        let text = node_text(node, source);
        let unwraps = text.contains("match $")
            && (text.contains("Ok(") || text.contains("Some("))
            && text.contains("return");
        if let Some(name) = node.child_by_field_name("name").filter(|_| unwraps) {
            found.push(node_text(name, source).to_string());
        }
    });
    found
}

/// Whether a `match` has an arm `Some(x) => x` or `Ok(x) => x`: the value
/// it hands back is then what the matched `Option` or `Result` holds.
fn unwraps_what_it_matches(matched: tree_sitter::Node, source: &str) -> bool {
    let Some(arms) = matched.child_by_field_name("body") else {
        return false;
    };
    let mut walker = arms.walk();
    let found = arms.named_children(&mut walker).any(|arm| {
        let held = arm
            .child_by_field_name("pattern")
            .and_then(|p| {
                p.named_child(0)
                    .filter(|_| p.kind() == "match_pattern")
                    .or(Some(p))
            })
            .filter(|p| p.kind() == "tuple_struct_pattern")
            .and_then(|p| {
                let mut walker = p.walk();
                let parts: Vec<_> = p.named_children(&mut walker).collect();
                match parts.as_slice() {
                    [wrapper, inner] if matches!(node_text(*wrapper, source), "Some" | "Ok") => {
                        Some(node_text(*inner, source))
                    }
                    _ => None,
                }
            });
        let value = arm
            .child_by_field_name("value")
            .map(|v| node_text(v, source));
        held.is_some() && held == value
    });
    found
}

/// The expression a block hands back: its last child, when that is an
/// expression and not a statement.
fn the_value_a_block_ends_at(block: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let last = super::last_named_child(block)?;
    (!last.kind().ends_with("_statement") && last.kind() != "let_declaration").then_some(last)
}

/// `X.filter_map(|x| self.find(x))` yields what `find` returns, unwrapped:
/// the call a mapping closure ends at, for a name that receives the
/// elements. `map`, `filter_map` and `find_map`, where the closure's body is
/// one expression ending in a call.
fn what_a_mapping_closure_calls(
    call: tree_sitter::Node,
    name: &str,
    source: &str,
    element: bool,
) -> Option<(String, u32)> {
    if !element || !matches!(name, "map" | "filter_map" | "find_map") {
        return None;
    }
    let closure = call
        .child_by_field_name("arguments")?
        .named_child(0)
        .filter(|a| a.kind() == "closure_expression")?;
    let body = closure.child_by_field_name("body")?;
    call_at_the_end(body, source, false)
}

/// The one parameter of a closure, when it has exactly one and it is a name,
/// a pair `(k, v)` or a reference `&a`.
///
/// `self.get_arguments().filter(|a| a.is_positional())` gives `a` whatever the
/// receiver yields, and the receiver is written right there. Two parameters is
/// a comparison (`sort_by(|a, b| …)`), where neither is that.
fn only_closure_parameter<'t>(closure: tree_sitter::Node<'t>) -> Option<tree_sitter::Node<'t>> {
    let parameters = closure.child_by_field_name("parameters")?;
    let mut walker = parameters.walk();
    let named: Vec<tree_sitter::Node> = parameters.named_children(&mut walker).collect();
    match named.as_slice() {
        [only]
            if matches!(
                only.kind(),
                "identifier" | "tuple_pattern" | "reference_pattern"
            ) =>
        {
            Some(*only)
        }
        _ => None,
    }
}

/// The methods of the standard library a closure is given to, whose
/// parameter is what the receiver yields or holds.
const CLOSURES_OF_THE_STANDARD_LIBRARY: &[&str] = &[
    "map",
    "filter",
    "filter_map",
    "find",
    "find_map",
    "any",
    "all",
    "for_each",
    "try_for_each",
    "position",
    "rposition",
    "flat_map",
    "take_while",
    "skip_while",
    "map_while",
    "inspect",
    "max_by_key",
    "min_by_key",
    "max_by",
    "min_by",
    "map_or",
    "map_or_else",
    "and_then",
    "or_else",
    "is_some_and",
    "is_ok_and",
    "is_none_or",
    "unwrap_or_else",
    "ok_or_else",
    "map_err",
    "sort_by_key",
    "sort_by",
    "sort_unstable_by_key",
    "sort_unstable_by",
    "retain",
    "retain_mut",
    "partition",
    "fold",
    "try_fold",
    "reduce",
    "scan",
    "dedup_by_key",
    "dedup_by",
    "chunk_by",
    "then",
    "get_or_insert_with",
    "or_insert_with",
    "split",
    "rsplit",
    "splitn",
    "trim_matches",
    "trim_start_matches",
    "trim_end_matches",
    "matches",
    "contains",
    "starts_with",
    "ends_with",
    "find_iter",
    "sum",
    "count",
    "last",
    "nth",
    "zip",
];

/// `cmd.two_args_of(|x| …)`: a closure given to a function the standard
/// library does not write, as `two_args_of(0)` — the call and the closure's
/// place among its arguments. `None` for a closure the standard library takes.
fn a_closure_given_to_a_function(closure: tree_sitter::Node, source: &str) -> Option<String> {
    if closure.kind() != "closure_expression" {
        return None;
    }
    let arguments = closure.up().filter(|p| p.kind() == "arguments")?;
    let call = arguments.up().filter(|c| c.kind() == "call_expression")?;
    let function = call.child_by_field_name("function")?;
    let name = function
        .child_by_field_name("field")
        .or_else(|| function.child_by_field_name("name"))
        .map_or_else(|| node_text(function, source), |n| node_text(n, source));
    if CLOSURES_OF_THE_STANDARD_LIBRARY.contains(&name) {
        return None;
    }
    let mut walker = arguments.walk();
    let at = arguments
        .named_children(&mut walker)
        .position(|a| a.id() == closure.id())?;
    Some(format!("{name}({at})"))
}

/// What each function's closure parameters are given, from the `Fn` bound
/// it writes: `fn two_args_of<F>(&self, condition: F) where F: Fn(&Arg) ->
/// bool` is `(line, "two_args_of", "0:Arg")`, the place counted without
/// `self`.
pub(crate) fn collect_closure_parameters(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_item" {
            return;
        }
        let (Some(name), Some(parameters)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("parameters"),
        ) else {
            return;
        };
        let bounds = the_fn_bounds(node, source);
        let mut walker = parameters.walk();
        let given: Vec<String> = parameters
            .named_children(&mut walker)
            .filter(|p| p.kind() == "parameter")
            .enumerate()
            .filter_map(|(at, p)| {
                let written = p.child_by_field_name("type")?;
                let takes = the_first_argument_of_a_fn(written, source)
                    .or_else(|| bounds.get(node_text(written, source)).cloned())?;
                Some(format!("{at}:{takes}"))
            })
            .collect();
        if !given.is_empty() {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                given.join(","),
            ));
        }
    });
    found
}

/// Traits a bound may name that say nothing about which methods a call
/// reaches: markers and the standard library's derivable traits.
const MARKER_BOUNDS: &[&str] = &[
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "Display",
    "Eq",
    "PartialEq",
    "Ord",
    "PartialOrd",
    "Hash",
    "Send",
    "Sync",
    "Sized",
    "Unpin",
];

/// Each type parameter of an `impl`, a `fn` or a `trait`, with the lines that
/// item spans and the first bound that is not a marker, in the `<…>` or in
/// the `where` — empty where none is.
pub(crate) fn collect_generic_bounds(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |item| {
        if !matches!(item.kind(), "impl_item" | "function_item" | "trait_item") {
            return;
        }
        let span = (
            item.start_position().row as u32 + 1,
            item.end_position().row as u32 + 1,
        );
        for (named, bounds) in the_parameters_an_item_bounds(item) {
            found.extend(the_rows_of_a_bound(span, named, bounds, source));
        }
    });
    found
}

/// Each `(parameter, bounds)` an item writes, in its `<…>` or its `where`.
fn the_parameters_an_item_bounds(
    item: tree_sitter::Node,
) -> Vec<(tree_sitter::Node, Option<tree_sitter::Node>)> {
    let mut written = Vec::new();
    let mut cursor = item.walk();
    for list in item.named_children(&mut cursor) {
        for entry in list.named_children(&mut list.walk()) {
            let name = match (list.kind(), entry.kind()) {
                ("type_parameters", "type_parameter") => entry.child_by_field_name("name"),
                ("type_parameters", "constrained_type_parameter")
                | ("where_clause", "where_predicate") => entry.child_by_field_name("left"),
                _ => None,
            };
            if let Some(name) = name {
                written.push((name, entry.child_by_field_name("bounds")));
            }
        }
    }
    written
}

/// The rows one bounded parameter gives: its first bound that is not a
/// marker, and — for `I: IntoIterator<Item = Word<'a>>`, which says what a
/// loop over `I` takes — the bound of `I[]`.
fn the_rows_of_a_bound(
    (first_line, last_line): (u32, u32),
    named: tree_sitter::Node,
    bounds: Option<tree_sitter::Node>,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let parameter = node_text(named, source).to_string();
    let first = bounds.and_then(|bounds| {
        bounds
            .named_children(&mut bounds.walk())
            .filter_map(|b| outer_type_name(b, source))
            .find(|b| !MARKER_BOUNDS.contains(&b.rsplit("::").next().unwrap_or(b)))
    });
    let mut rows = Vec::new();
    if let Some(item) = bounds.and_then(|b| the_item_a_bound_names(b, source)) {
        rows.push((first_line, last_line, format!("{parameter}[]"), item));
    }
    rows.push((first_line, last_line, parameter, first.unwrap_or_default()));
    rows
}

/// The `Item = X` a bound binds, as in `IntoIterator<Item = Word<'a>>`: `Word`.
fn the_item_a_bound_names(bounds: tree_sitter::Node, source: &str) -> Option<String> {
    let mut found = None;
    walk_tree(bounds, &mut |node| {
        let item = node.kind() == "type_binding"
            && node
                .child_by_field_name("name")
                .is_some_and(|name| node_text(name, source) == "Item");
        if found.is_none() && item {
            found = node
                .child_by_field_name("type")
                .and_then(|written| outer_type_name(written, source));
        }
    });
    found
}

/// The type parameters a function bounds by `Fn`, `FnMut` or `FnOnce`, in its
/// `<…>` or its `where`, with the type their first argument takes.
fn the_fn_bounds(function: tree_sitter::Node, source: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let mut note = |named: Option<tree_sitter::Node>, bound: Option<tree_sitter::Node>| {
        if let (Some(named), Some(bound)) = (named, bound) {
            if let Some(takes) = the_first_argument_of_a_fn(bound, source) {
                found.insert(node_text(named, source).to_string(), takes);
            }
        }
    };
    walk_tree(function, &mut |node| match node.kind() {
        "type_parameter" => note(
            node.child_by_field_name("name"),
            node.child_by_field_name("bounds"),
        ),
        "constrained_type_parameter" => note(
            node.child_by_field_name("left"),
            node.child_by_field_name("bounds"),
        ),
        "where_predicate" => note(
            node.child_by_field_name("left"),
            node.child_by_field_name("bounds"),
        ),
        _ => {}
    });
    found
}

/// `Fn(&Arg) -> bool`, behind `impl` or among bounds: `Arg`.
fn the_first_argument_of_a_fn(written: tree_sitter::Node, source: &str) -> Option<String> {
    let mut found = None;
    walk_tree(written, &mut |node| {
        if found.is_some() || node.kind() != "function_type" {
            return;
        }
        let a_fn = node
            .child_by_field_name("trait")
            .is_some_and(|t| matches!(node_text(t, source), "Fn" | "FnMut" | "FnOnce"));
        if !a_fn {
            return;
        }
        found = node
            .child_by_field_name("parameters")
            .and_then(|p| p.named_child(0))
            .and_then(|first| outer_type_name(first, source));
    });
    found
}

/// The expression a closure was written ON: `X.filter(|a| …)` → `X`.
fn what_the_closure_runs_over<'t>(closure: tree_sitter::Node<'t>) -> Option<tree_sitter::Node<'t>> {
    let call = closure.up().filter(|p| p.kind() == "arguments")?.up()?;
    if call.kind() != "call_expression" {
        return None;
    }
    let function = call.child_by_field_name("function")?;
    function.child_by_field_name("value")
}

/// The first type ARGUMENT a written type carries: `Option<ArgAction>` is an
/// `ArgAction` inside.
fn inner_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    match node.kind() {
        "generic_type" => {
            let arguments = node.child_by_field_name("type_arguments")?;
            let mut walker = arguments.walk();
            let children: Vec<tree_sitter::Node> = arguments.named_children(&mut walker).collect();
            // `impl IntoIterator<Item = &'a mut Command>` names its element
            // in a binding, not as an argument: the element is `Command`.
            children.iter().find_map(|c| match c.kind() {
                "type_binding" => outer_type_name(c.child_by_field_name("type")?, source),
                _ => outer_type_name(*c, source),
            })
        }
        // `&[Group]` and `[Group; 4]` hold `Group`s.
        "array_type" => outer_type_name(node.child_by_field_name("element")?, source),
        "reference_type"
        | "scoped_type_identifier"
        | "abstract_type"
        | "removed_trait_bound"
        | "trait_bounds" => {
            let mut walker = node.walk();
            let children: Vec<tree_sitter::Node> = node.named_children(&mut walker).collect();
            children.iter().find_map(|c| inner_type_name(*c, source))
        }
        _ => None,
    }
}

/// The nearest ancestor of one of these kinds.
fn enclosing_kind<'t>(
    node: tree_sitter::Node<'t>,
    kinds: &[&str],
) -> Option<tree_sitter::Node<'t>> {
    let mut at = node.up();
    while let Some(current) = at {
        if kinds.contains(&current.kind()) {
            return Some(current);
        }
        at = current.up();
    }
    None
}

/// Per-node visitor behind the call extractor — also dispatched by the
/// single-pass `extract_core_facts` traversal, so each fact family keeps
/// exactly one implementation.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    let caller = || rust_caller(node, file_path, scopes);
    if node.kind() == "call_expression" {
        if let Some(func_node) = node.child_by_field_name("function") {
            let written = super::called_expression_text(func_node, source);
            // `(|| …)()` calls the closure it writes: its name is the callee.
            let (callee, wrote) = match scopes.closure_called_on_the_spot(func_node) {
                Some(closure) => (closure, Some(written)),
                None => what_a_call_names(node, written, source),
            };
            let caller = caller();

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
    if node.kind() == "macro_invocation" {
        calls_inside_macro(node, source, file_path, call_edges, &caller);
    }
    // THE CALLS AN OPERATOR MAKES: `a == b`, `a | b`, `a[i]`, and a `for`
    // loop's `next` — kept by the analysis only where the tree answers them.
    call_edges.extend(
        [
            an_operator_as_a_call(node, source, file_path, &caller),
            an_index_as_a_call(node, source, file_path, &caller),
            a_loop_as_a_call(node, source, file_path, &caller),
        ]
        .into_iter()
        .flatten(),
    );
}

/// The callee a call writes and, where it is not the text written, that
/// text: a struct's typed default, or the call without its turbofish.
fn what_a_call_names(
    node: tree_sitter::Node,
    written: String,
    source: &str,
) -> (String, Option<String>) {
    match a_default_the_struct_types(node, &written, source) {
        Some(typed) => (typed, Some(written)),
        None => match without_the_turbofish(&written) {
            Some(plain) => (plain, Some(written)),
            None => (written, None),
        },
    }
}

/// What [`CallEdge::wrote`] says for the `next` a `for` loop calls.
pub(crate) const LOOPED: &str = "for";

/// `for (k, v) in self.args.iter()` CALLS `next` on what `iter` returned,
/// once per turn: where that is an iterator of the tree — clap's
/// `flat_map::Iter` — the call is the tree's, and rustc files it on the loop's
/// line. Written `self.args.iter().next`, and kept by the analysis only where
/// it reaches a `next` the tree declares.
fn a_loop_as_a_call(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    caller: &dyn Fn() -> String,
) -> Option<CallEdge> {
    if node.kind() != "for_expression" {
        return None;
    }
    let value = node.child_by_field_name("value")?;
    // ONLY THE METHODS THAT HAND BACK THE COLLECTION'S OWN ITERATOR: a
    // function written `-> impl Iterator<Item = &Id>` returns the standard
    // library's, whatever `next` the tree declares elsewhere.
    let method = value
        .child_by_field_name("function")
        .and_then(|f| f.child_by_field_name("field"))
        .map(|f| node_text(f, source));
    if !matches!(method, Some("iter" | "iter_mut" | "into_iter" | "drain")) {
        return None;
    }
    Some(CallEdge {
        caller: caller(),
        callee: format!("{}.next", super::called_expression_text(value, source)),
        file_path: file_path.to_string(),
        line_number: super::call_site_line(node),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: Some(LOOPED.to_string()),
        column: Some(super::call_site_column(node)),
        declaration_line: None,
        open_reason: None,
    })
}

/// What [`CallEdge::wrote`] says for `a[i]` read as `a.index`.
pub(crate) const INDEXED: &str = "[]";

/// `self.cmd[id]` CALLS `Index::index` on the indexed value: clap's `impl
/// Index<&Id> for Command` is code, and rustc files the call on it. Written
/// `self.cmd.index`, as a comparison is written `a.eq`; the analysis keeps it
/// only where it reaches an `index` the tree declares, since a slice or an
/// array is indexed by the language itself.
fn an_index_as_a_call(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    caller: &dyn Fn() -> String,
) -> Option<CallEdge> {
    if node.kind() != "index_expression" {
        return None;
    }
    let indexed = node.named_child(0)?;
    if !a_plain_path(indexed) && indexed.kind() != "call_expression" {
        return None;
    }
    let caller = caller();
    let method = if a_place_written_through(node) {
        "index_mut"
    } else {
        "index"
    };
    Some(CallEdge {
        caller,
        callee: format!(
            "{}.{method}",
            super::called_expression_text(indexed, source)
        ),
        file_path: file_path.to_string(),
        line_number: super::call_site_line(node),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: Some(INDEXED.to_string()),
        // AT THE BRACKET, where nothing else on the line starts: the call on
        // what indexing returned, `self.cmd[id].is_set()`, starts with it.
        column: Some(
            node.children(&mut node.walk())
                .find(|child| child.kind() == "[")
                .map_or_else(|| super::call_site_column(node), super::call_site_column),
        ),
        declaration_line: None,
        open_reason: None,
    })
}

/// Is the indexed place written through? `self.tree[ix].item.end = x`,
/// `a[i] += 1` and `&mut a[i]` borrow it mutably, and Rust calls
/// `IndexMut::index_mut` for those.
fn a_place_written_through(index: tree_sitter::Node) -> bool {
    let mut place = index;
    while let Some(parent) = place.up() {
        let continues = match parent.kind() {
            "field_expression" => parent.child_by_field_name("value") == Some(place),
            "index_expression" => parent.named_child(0) == Some(place),
            "parenthesized_expression" => true,
            _ => false,
        };
        if !continues {
            break;
        }
        place = parent;
    }
    let Some(parent) = place.up() else {
        return false;
    };
    match parent.kind() {
        "assignment_expression" | "compound_assignment_expr" => {
            parent.child_by_field_name("left") == Some(place)
        }
        "reference_expression" => parent
            .children(&mut parent.walk())
            .any(|child| child.kind() == "mutable_specifier"),
        _ => false,
    }
}

/// The call without the type arguments a turbofish writes:
/// `RangedI64ValueParser::<i64>::new` is `RangedI64ValueParser::new`, and
/// `s.parse::<u8>` is `s.parse`. The arguments choose an instance of a
/// generic, never another declaration. `None` where there is none to drop.
fn without_the_turbofish(written: &str) -> Option<String> {
    if !written.contains("::<") {
        return None;
    }
    let mut out = String::with_capacity(written.len());
    let mut depth = 0usize;
    let mut rest = written;
    while let Some(ch) = rest.chars().next() {
        if depth == 0 && rest.starts_with("::<") {
            depth = 1;
            rest = &rest[3..];
            continue;
        }
        match (depth, ch) {
            (0, _) => out.push(ch),
            (_, '<') => depth += 1,
            (_, '>') => depth -= 1,
            _ => {}
        }
        rest = &rest[ch.len_utf8()..];
    }
    (depth == 0).then_some(out)
}

/// The method of `core::ops` or `core::cmp` an operator calls on its left
/// operand: `|` is `BitOr::bitor`, `+=` is `AddAssign::add_assign`, `==` and
/// `!=` are both `PartialEq::eq`. `&&`, `||` and the orderings are not here:
/// the first two call nothing, and an ordering reaches `partial_cmp` through
/// a default method of the trait.
const OPERATOR_METHODS: &[(&str, &str)] = &[
    ("==", "eq"),
    ("!=", "eq"),
    ("+", "add"),
    ("-", "sub"),
    ("*", "mul"),
    ("/", "div"),
    ("%", "rem"),
    ("&", "bitand"),
    ("|", "bitor"),
    ("^", "bitxor"),
    ("<<", "shl"),
    (">>", "shr"),
    ("+=", "add_assign"),
    ("-=", "sub_assign"),
    ("*=", "mul_assign"),
    ("/=", "div_assign"),
    ("%=", "rem_assign"),
    ("&=", "bitand_assign"),
    ("|=", "bitor_assign"),
    ("^=", "bitxor_assign"),
    ("<<=", "shl_assign"),
    (">>=", "shr_assign"),
];

/// The method an operator written in Rust calls, `None` for anything else —
/// [`CallEdge::wrote`] holds the operator on the edge the reader writes for it.
pub(crate) fn the_method_an_operator_calls(wrote: &str) -> Option<&'static str> {
    OPERATOR_METHODS
        .iter()
        .find(|(operator, _)| *operator == wrote)
        .map(|(_, method)| *method)
}

/// `grp.id == *g` CALLS `PartialEq::eq` on the left operand, and rustc files
/// it on `Id`'s `#[derive(PartialEq)]` or on the `fn eq` an impl writes;
/// `self.settings | self.g_settings` calls `BitOr::bitor`, and `flags |= more`
/// `BitOrAssign::bitor_assign`, on the `impl` the left operand's type writes.
///
/// Written as `grp.id.eq` so every rule that resolves a receiver resolves it,
/// as the C++ reader writes `*it` as `it.operator*`; `wrote` keeps the
/// operator, which is what the source wrote. **An operator nothing in the
/// tree implements is the language's**, `a == b` on integers or `&str`, `n |
/// 1` on a `u32`: the analyzer drops those, so only the tree's own methods
/// gain an edge. The left operand must be a plain name or a field path —
/// `w[0]` or `f() == x` names no receiver this reader can type.
fn an_operator_as_a_call(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    caller: &dyn Fn() -> String,
) -> Option<CallEdge> {
    if !matches!(
        node.kind(),
        "binary_expression" | "compound_assignment_expr"
    ) {
        return None;
    }
    let operator = node.child_by_field_name("operator")?;
    let written = node_text(operator, source);
    let method = the_method_an_operator_calls(written)?;
    let mut left = node.child_by_field_name("left")?;
    while matches!(
        left.kind(),
        "unary_expression" | "reference_expression" | "parenthesized_expression"
    ) {
        left = left.named_child(0)?;
    }
    // `xflag == &flag` COMPARES REFERENCES, which `core`'s impl for `&A`
    // does; and `rs[0].start` reads a field of an element no rule here types.
    let a_reference = node
        .child_by_field_name("right")
        .is_some_and(|right| right.kind() == "reference_expression");
    let receiver = what_a_comparison_compares(left, source)?;
    if a_reference
        || bound_by_reference_in_an_arm(left, source)
        || a_reference_compared(node, source)
    {
        return None;
    }
    Some(CallEdge {
        caller: caller(),
        callee: format!("{receiver}.{method}"),
        file_path: file_path.to_string(),
        line_number: super::call_site_line(node),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: Some(written.to_string()),
        column: Some(super::call_site_column(operator)),
        declaration_line: None,
        open_reason: None,
    })
}

/// The receiver a comparison is written on: a plain name or a field path,
/// or `new[]` for `new[i] == old[j]` — the elements of `new`, read where its
/// type is a parameter bounded by `Index`. Any other index, `rs[0].start`,
/// names nothing this can type.
fn what_a_comparison_compares(left: tree_sitter::Node, source: &str) -> Option<String> {
    let an_element = left.kind() == "index_expression"
        && left
            .named_child(0)
            .is_some_and(|indexed| indexed.kind() == "identifier");
    if an_element {
        return Some(format!("{}[]", node_text(left.named_child(0)?, source)));
    }
    let written = node_text(left, source);
    (a_plain_path(left) && !written.contains('[')).then(|| written.to_string())
}

/// `match (self, other) { (A(a), A(b)) => a == b }`: matching a reference,
/// or a tuple of them, binds references, and `a == b` then compares
/// references — `core`'s impl for `&A`, not the tree's `eq`.
fn bound_by_reference_in_an_arm(left: tree_sitter::Node, source: &str) -> bool {
    if left.kind() != "identifier" {
        return false;
    }
    let name = node_text(left, source);
    let Some(arm) = enclosing_kind(left, &["match_arm"]) else {
        return false;
    };
    let binds_it = arm.child_by_field_name("pattern").is_some_and(|pattern| {
        let mut found = false;
        walk_tree(pattern, &mut |node| {
            found |= node.kind() == "identifier" && node_text(node, source) == name;
        });
        found
    });
    let scrutinee =
        enclosing_kind(arm, &["match_expression"]).and_then(|m| m.child_by_field_name("value"));
    binds_it
        && scrutinee.is_some_and(|value| {
            matches!(
                value.kind(),
                "tuple_expression" | "reference_expression" | "self"
            )
        })
}

/// `arg_id == other_arg_id` with `arg_id: &Id` COMPARES TWO REFERENCES:
/// `core`'s `impl PartialEq<&B> for &A` runs, and it calls `Id`'s `eq` from
/// inside the standard library. Only a comparison, whose impls for a
/// reference are `core`'s alone, and only a parameter no pattern binds again.
fn a_reference_compared(node: tree_sitter::Node, source: &str) -> bool {
    let compares = node
        .child_by_field_name("operator")
        .is_some_and(|o| matches!(node_text(o, source), "==" | "!=" | "<" | ">" | "<=" | ">="));
    let Some(left) = node
        .child_by_field_name("left")
        .filter(|l| l.kind() == "identifier")
    else {
        return false;
    };
    compares && a_reference_parameter(left, source)
}

/// Is this name a parameter written `&T`, which no pattern of its function
/// binds again?
fn a_reference_parameter(name: tree_sitter::Node, source: &str) -> bool {
    let written = node_text(name, source);
    let Some(function) = enclosing_kind(name, &["function_item"]) else {
        return false;
    };
    if function
        .child_by_field_name("body")
        .is_none_or(|body| a_pattern_binds(body, written, source))
    {
        return false;
    }
    let Some(parameters) = function.child_by_field_name("parameters") else {
        return false;
    };
    let mut cursor = parameters.walk();
    let found = parameters.named_children(&mut cursor).any(|p| {
        p.kind() == "parameter"
            && p.child_by_field_name("pattern")
                .is_some_and(|pattern| node_text(past_mut(pattern), source) == written)
            && p.child_by_field_name("type")
                .is_some_and(|t| t.kind() == "reference_type")
    });
    found
}

/// What each comparison the reader writes as a call compares WITH: `(line,
/// column of the operator, the right operand)` for `grp.id == *g`, the right
/// operand a name or a field path, or one method called with nothing on one —
/// `*o.get_id()` is written `o.get_id()` — read past `*` and `&`. The left operand's
/// type decides which `eq` runs only together with this: `Id == Id` is the
/// `#[derive(PartialEq)]`, `Id == &str` the `impl PartialEq<&str> for Id`.
pub(crate) fn collect_comparisons(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "binary_expression" {
            return;
        }
        let (Some(operator), Some(mut right)) = (
            node.child_by_field_name("operator"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        if !matches!(node_text(operator, source), "==" | "!=") {
            return;
        }
        while matches!(right.kind(), "unary_expression" | "reference_expression") {
            match right.named_child(0) {
                Some(inner) => right = inner,
                None => return,
            }
        }
        // `*o.get_id()` IS THE `Id` A `-> &Id` POINTS AT; `o.get_id()` bare is
        // the reference, which only another reference is compared with.
        let dereferenced = node.child_by_field_name("right").is_some_and(|r| {
            r.kind() == "unary_expression" && node_text(r, source).starts_with('*')
        });
        if let Some(written) = a_path_or_a_getter(right, source, dereferenced) {
            found.push((
                super::call_site_line(node),
                super::call_site_column(operator),
                written,
            ));
        }
    });
    found
}

/// `g` or `grp.id` as written, and `*o.get_id()` as `o.get_id()`: a method
/// called with no argument on a plain path, its result dereferenced.
fn a_path_or_a_getter(
    right: tree_sitter::Node,
    source: &str,
    dereferenced: bool,
) -> Option<String> {
    if a_plain_path(right) {
        return Some(node_text(right, source).to_string());
    }
    if !dereferenced {
        return None;
    }
    let function = right
        .child_by_field_name("function")
        .filter(|f| right.kind() == "call_expression" && f.kind() == "field_expression")?;
    let no_argument = right
        .child_by_field_name("arguments")
        .is_some_and(|a| a.named_child_count() == 0);
    let on_a_path = function
        .child_by_field_name("value")
        .is_some_and(a_plain_path);
    (no_argument && on_a_path).then(|| format!("{}()", node_text(function, source)))
}

/// What the one argument of each `T::from(x)` is, where the source makes its
/// type certain: `(line, column of the call, type)`, the type as
/// [`a_conversion_type`] writes it.
///
/// `StyledStr` has five `impl From`, and rustc calls the one whose parameter
/// is the argument's type: `Self::from(*name)` with `name: &&'static str` is
/// the `From<&'static str>`. Certain means read off the source, never
/// inferred: a string literal, a parameter of the function around the call
/// (or `*` of one), and the value a `Cow` arm binds. A name a `let`, a
/// closure or another pattern of that function rebinds is none of these.
pub(crate) fn collect_conversion_arguments(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "call_expression" {
            return;
        }
        let a_from = node
            .child_by_field_name("function")
            .and_then(|f| f.child_by_field_name("name"))
            .is_some_and(|name| node_text(name, source) == "from");
        let argument = node.child_by_field_name("arguments").and_then(|arguments| {
            (arguments.named_child_count() == 1)
                .then(|| arguments.named_child(0))
                .flatten()
        });
        if let Some(typed) = argument
            .filter(|_| a_from)
            .and_then(|argument| the_type_an_argument_writes(argument, source))
        {
            found.push((
                super::call_site_line(node),
                super::call_site_column(node),
                typed,
            ));
        }
    });
    found
}

/// The standard library's types that hand no method call on to the type
/// they hold: `Option<Str>` has no `Deref` to `Str`, so `version.as_ref()`
/// is `Option::as_ref` whatever `Str` declares.
const NO_DEREF_WRAPPERS: &[&str] = &[
    "Option",
    "Result",
    "Vec",
    "VecDeque",
    "HashMap",
    "HashSet",
    "BTreeMap",
    "BTreeSet",
    "BinaryHeap",
    "LinkedList",
    "RefCell",
    "Cell",
    "Mutex",
    "RwLock",
];

/// The standard library's types that DO hand a call on: a method of the
/// type inside a `Box` is called on the `Box`.
const DEREF_WRAPPERS: &[&str] = &[
    "Box",
    "Rc",
    "Arc",
    "Cow",
    "Ref",
    "RefMut",
    "Pin",
    "ManuallyDrop",
];

/// Every method call and operator written directly on a value of a standard
/// type, where the source writes that type: `(line, column of the call, the
/// callee as written, the type)`, the callee empty for an operator.
///
/// `self.version.as_ref()` on a field written `Option<Str>`,
/// `self.suggestions.clone()` on a `Vec<StyledStr>`, `self.as_os_str().cmp(…)`
/// on what a method of the same `impl` declares `-> &std::ffi::OsStr`: each
/// runs the standard type's method, and none of the tree's. Read off the
/// source only: a field of the `impl`'s own struct in this file, a
/// parameter no pattern of its function binds again (`if let Some(arg) =
/// arg` makes `arg` the value inside), and a method of the same `impl`
/// called on `self` or `Self`.
pub(crate) fn collect_standard_receivers(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let known = TypesWritten::of(tree, source);
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let Some((receiver, column, callee)) = a_receiver_and_its_call(node, source) else {
            return;
        };
        if let Some(typed) = known.standard_type_of(receiver, source) {
            found.push((super::call_site_line(node), column, callee, typed));
        }
    });
    found
}

/// The receiver of a method call or of an operator, the column the reader
/// gives that call, and the callee it writes (empty for an operator).
fn a_receiver_and_its_call<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(tree_sitter::Node<'t>, u32, String)> {
    match node.kind() {
        "call_expression" => {
            let function = node
                .child_by_field_name("function")
                .filter(|f| f.kind() == "field_expression")?;
            Some((
                function.child_by_field_name("value")?,
                super::call_site_column(node),
                super::called_expression_text(function, source),
            ))
        }
        "binary_expression" | "compound_assignment_expr" => {
            let operator = node.child_by_field_name("operator")?;
            the_method_an_operator_calls(node_text(operator, source))?;
            Some((
                node.child_by_field_name("left")?,
                super::call_site_column(operator),
                String::new(),
            ))
        }
        _ => None,
    }
}

/// The types a file writes for the names a receiver can be read by.
struct TypesWritten {
    /// `(struct, field) -> type`.
    fields: HashMap<(String, String), String>,
    /// `(impl type, method) -> what it returns`, where one method has the name.
    returns: HashMap<(String, String), Option<String>>,
}

impl TypesWritten {
    /// Read once per file.
    fn of(tree: &tree_sitter::Tree, source: &str) -> Self {
        let mut written = TypesWritten {
            fields: HashMap::new(),
            returns: HashMap::new(),
        };
        walk_tree(tree.root_node(), &mut |node| written.read(node, source));
        written
    }

    /// One field or one method.
    fn read(&mut self, node: tree_sitter::Node, source: &str) {
        let owner = |kinds: &[&str]| {
            enclosing_kind(node, kinds)
                .and_then(|item| item.child_by_field_name("name"))
                .map(|name| node_text(name, source).to_string())
        };
        let typed = node
            .child_by_field_name("type")
            .and_then(|t| a_written_type(t, source));
        match node.kind() {
            "field_declaration" => {
                let (Some(owner), Some(name), Some(typed)) = (
                    owner(&["struct_item"]),
                    node.child_by_field_name("name"),
                    typed,
                ) else {
                    return;
                };
                self.fields
                    .insert((owner, node_text(name, source).to_string()), typed);
            }
            "function_item" => {
                let (Some(owner), Some(name)) = (
                    the_type_an_impl_is_for(node, source),
                    node.child_by_field_name("name"),
                ) else {
                    return;
                };
                let returned = node
                    .child_by_field_name("return_type")
                    .and_then(|t| a_written_type(t, source));
                let key = (owner, node_text(name, source).to_string());
                // TWO METHODS OF ONE NAME — under two `cfg`s, or in two
                // `impl`s of one generic type — say something only where
                // they agree.
                let agreed = match self.returns.get(&key) {
                    Some(before) => returned.filter(|r| before.as_ref() == Some(r)),
                    None => returned,
                };
                self.returns.insert(key, agreed);
            }
            _ => {}
        }
    }

    /// The standard type a receiver is written to hold, if any.
    fn standard_type_of(&self, receiver: tree_sitter::Node, source: &str) -> Option<String> {
        let mut receiver = receiver;
        while matches!(
            receiver.kind(),
            "parenthesized_expression" | "reference_expression" | "unary_expression"
        ) {
            receiver = receiver.named_child(0)?;
        }
        let own = || the_type_an_impl_is_for(receiver, source);
        let written = match receiver.kind() {
            "field_expression" => {
                let value = receiver.child_by_field_name("value")?;
                let field = node_text(receiver.child_by_field_name("field")?, source);
                (value.kind() == "self")
                    .then(|| self.fields.get(&(own()?, field.to_string())))??
            }
            "identifier" => return a_parameters_standard_type(receiver, source),
            "call_expression" => self.what_its_own_method_returns(receiver, source, own()?)?,
            _ => return None,
        };
        Some(written.clone())
    }

    /// `self.as_os_str()` or `Self::possible_values()`: what the method of
    /// that name in an `impl` of the same type returns.
    fn what_its_own_method_returns(
        &self,
        call: tree_sitter::Node,
        source: &str,
        own: String,
    ) -> Option<&String> {
        let function = call.child_by_field_name("function")?;
        let name = match function.kind() {
            "field_expression" if function.child_by_field_name("value")?.kind() == "self" => {
                function.child_by_field_name("field")?
            }
            "scoped_identifier"
                if function
                    .child_by_field_name("path")
                    .is_some_and(|p| node_text(p, source) == "Self") =>
            {
                function.child_by_field_name("name")?
            }
            _ => return None,
        };
        self.returns
            .get(&(own, node_text(name, source).to_string()))?
            .as_ref()
    }
}

/// The standard type the parameter a name reads is written with, where no
/// pattern of the function binds that name again.
fn a_parameters_standard_type(name: tree_sitter::Node, source: &str) -> Option<String> {
    let written = node_text(name, source);
    let function = enclosing_kind(name, &["function_item"])?;
    if a_pattern_binds(function.child_by_field_name("body")?, written, source) {
        return None;
    }
    let parameters = function.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let parameter = parameters.named_children(&mut cursor).find(|p| {
        p.kind() == "parameter"
            && p.child_by_field_name("pattern")
                .is_some_and(|pattern| node_text(past_mut(pattern), source) == written)
    })?;
    a_written_type(parameter.child_by_field_name("type")?, source)
}

/// A written type, where it is one of the standard library's that keeps a
/// call for itself: `Option<Str>` is `Option`, `&std::ffi::OsStr` is
/// `std::ffi::OsStr`. `Box<T>` and the others that `Deref` are none.
fn a_written_type(written: tree_sitter::Node, source: &str) -> Option<String> {
    let named = outer_type_name(written, source)?;
    let last = named.rsplit("::").next().unwrap_or(&named);
    if DEREF_WRAPPERS.contains(&last) {
        return None;
    }
    (from_the_standard_library(&named) || NO_DEREF_WRAPPERS.contains(&last)).then_some(named)
}

/// What each `fn from` of an `impl From<T>` accepts: `(line, type)`, the line
/// the declaration starts on and its one parameter's type, as
/// [`a_conversion_type`] writes it.
pub(crate) fn collect_conversion_parameters(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let a_from = node.kind() == "function_item"
            && node
                .child_by_field_name("name")
                .is_some_and(|name| node_text(name, source) == "from");
        let Some(parameters) = node.child_by_field_name("parameters").filter(|_| a_from) else {
            return;
        };
        let mut cursor = parameters.walk();
        let mut each = parameters
            .named_children(&mut cursor)
            .filter(|p| matches!(p.kind(), "parameter" | "self_parameter"));
        let (Some(only), None) = (each.next(), each.next()) else {
            return;
        };
        if let Some(typed) = only
            .child_by_field_name("type")
            .filter(|_| only.kind() == "parameter")
        {
            let line = node.start_position().row as u32 + 1;
            found.push((line, a_conversion_type(typed, source)));
        }
    });
    found
}

/// The type an argument's own text makes certain; `None` for anything this
/// reader would have to infer.
fn the_type_an_argument_writes(argument: tree_sitter::Node, source: &str) -> Option<String> {
    match argument.kind() {
        "string_literal" | "raw_string_literal" => Some("&str".to_string()),
        "identifier" => the_type_a_name_is_given(argument, source),
        "unary_expression" if node_text(argument, source).starts_with('*') => {
            let referenced = the_type_a_name_is_given(argument.named_child(0)?, source)?;
            let inner = referenced
                .strip_prefix("&mut")
                .or_else(|| referenced.strip_prefix('&'))?;
            Some(inner.to_string())
        }
        _ => None,
    }
}

/// The type of a name at a use: what a `Cow` arm binds, or what the function
/// around it writes for its parameter of that name. Nothing where a pattern
/// of that function binds the name again.
fn the_type_a_name_is_given(name: tree_sitter::Node, source: &str) -> Option<String> {
    if name.kind() != "identifier" {
        return None;
    }
    let written = node_text(name, source);
    if let Some(typed) = what_a_cow_arm_binds(name, written, source) {
        return Some(typed);
    }
    let function = enclosing_kind(name, &["function_item", "closure_expression"])
        .filter(|f| f.kind() == "function_item")?;
    if a_pattern_binds(function.child_by_field_name("body")?, written, source) {
        return None;
    }
    let parameters = function.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let parameter = parameters.named_children(&mut cursor).find(|p| {
        p.kind() == "parameter"
            && p.child_by_field_name("pattern")
                .is_some_and(|pattern| node_text(past_mut(pattern), source) == written)
    })?;
    Some(a_conversion_type(
        parameter.child_by_field_name("type")?,
        source,
    ))
}

/// `match cow { Cow::Borrowed(s) => …, Cow::Owned(s) => … }` on a parameter
/// `cow: Cow<'static, str>`: `s` is a `&str` in the first arm and a `String`
/// in the second — the owned form of `str`, as of `[T]` it is `Vec<T>`.
fn what_a_cow_arm_binds(name: tree_sitter::Node, written: &str, source: &str) -> Option<String> {
    let arm = enclosing_kind(name, &["match_arm"])?;
    let pattern = arm.child_by_field_name("pattern")?.named_child(0)?;
    let variant = node_text(pattern.child_by_field_name("type")?, source);
    let bound = pattern
        .named_child(1)
        .filter(|_| pattern.named_child_count() == 2)?;
    if pattern.kind() != "tuple_struct_pattern" || node_text(bound, source) != written {
        return None;
    }
    let matched = enclosing_kind(arm, &["match_expression"])?.child_by_field_name("value")?;
    let cow = the_type_a_name_is_given(matched, source)?;
    let borrowed = cow.strip_prefix("Cow<")?.strip_suffix('>')?;
    match variant {
        "Cow::Borrowed" | "Borrowed" => Some(format!("&{borrowed}")),
        "Cow::Owned" | "Owned" => Some(match borrowed {
            "str" => "String".to_string(),
            slice if slice.starts_with('[') => format!("Vec<{}>", &slice[1..slice.len() - 1]),
            owned => owned.to_string(),
        }),
        _ => None,
    }
}

/// Whether a `let`, a `for`, a closure or an arm inside this body binds the
/// name: the parameter it shares a name with is then not what every use reads.
fn a_pattern_binds(body: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut bound = false;
    walk_tree(body, &mut |node| {
        let pattern = match node.kind() {
            "let_declaration" | "let_condition" | "for_expression" | "match_arm" => {
                node.child_by_field_name("pattern")
            }
            "closure_expression" => node.child_by_field_name("parameters"),
            _ => None,
        };
        if let Some(pattern) = pattern {
            walk_tree(pattern, &mut |n| {
                bound |= n.kind() == "identifier" && node_text(n, source) == name;
            });
        }
    });
    bound
}

/// A written type as the conversions compare it: no lifetime, no space, no
/// path, and `Self` as the type of the `impl` it is written in —
/// `&'_ &'static str` is `&&str`, `std::ops::Range<i64>` is `Range<i64>`.
fn a_conversion_type(typed: tree_sitter::Node, source: &str) -> String {
    let own = the_type_an_impl_is_for(typed, source);
    let mut out = String::new();
    let mut word = String::new();
    let mut chars = node_text(typed, source).chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            while chars
                .next_if(|c| c.is_alphanumeric() || *c == '_')
                .is_some()
            {}
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            chars.next_if_eq(&',');
        } else if c.is_alphanumeric() || c == '_' {
            word.push(c);
        } else if c == ':' {
            word.clear();
        } else {
            out.push_str(a_word_of_the_type(&word, own.as_deref()));
            word.clear();
            if !c.is_whitespace() {
                out.push(c);
            }
        }
    }
    out.push_str(a_word_of_the_type(&word, own.as_deref()));
    out
}

/// One name of a written type, `Self` replaced by the type it stands for.
fn a_word_of_the_type<'w>(word: &'w str, own: Option<&'w str>) -> &'w str {
    match (word, own) {
        ("Self", Some(own)) => own,
        _ => word,
    }
}

/// `x`, `self.a`, `grp.id.inner`: names and fields, nothing called or indexed.
fn a_plain_path(node: tree_sitter::Node) -> bool {
    match node.kind() {
        "identifier" | "self" => true,
        "field_expression" => node.child_by_field_name("value").is_some_and(a_plain_path),
        _ => false,
    }
}

/// `Default::default()` written where a struct says the type: the value of a
/// field, or the base every other field is taken from.
///
/// `Command { name: Default::default(), .. }` calls the `default` of the type
/// `Command` declares for `name`, and `..Default::default()` the `default` of
/// `Command` itself. The call names neither, so no rule could place it. It is
/// written `Str::default` and `Command::default`, and `wrote` keeps what the
/// source wrote.
///
/// **Only a field whose type is ONE NAME, declared in the same file.** `author:
/// Option<Str>` calls `Option`'s `default`, not `Str`'s — and every rule that
/// reads a field's type looks inside an `Option` for the member it is after,
/// which is right for `author.unwrap().len()` and wrong here. A struct
/// declared elsewhere is left as written.
fn a_default_the_struct_types(
    call: tree_sitter::Node,
    written: &str,
    source: &str,
) -> Option<String> {
    if written != "Default::default" {
        return None;
    }
    if let Some(returned) = a_default_the_function_returns(call, source) {
        return Some(format!("{returned}::default"));
    }
    let parent = call.up()?;
    let built = parent.up()?.up()?;
    if built.kind() != "struct_expression" {
        return None;
    }
    let named = the_struct_built(built, source)?;
    match parent.kind() {
        "field_initializer" => {
            let field = parent.child_by_field_name("field")?;
            let typed =
                the_type_a_field_is_declared(built, &named, node_text(field, source), source)?;
            Some(format!("{typed}::default"))
        }
        "base_field_initializer" => Some(format!("{named}::default")),
        _ => None,
    }
}

/// The one name a struct declared in this file writes for one of its fields:
/// `name: Str` is `Str`; `author: Option<Str>` and `id: crate::Id` are none.
fn the_type_a_field_is_declared(
    anywhere: tree_sitter::Node,
    owner: &str,
    field: &str,
    source: &str,
) -> Option<String> {
    let mut root = anywhere;
    while let Some(up) = root.up() {
        root = up;
    }
    // The field's type, once found: its one name, or `None` for any other
    // spelling.
    let mut found: Option<Option<String>> = None;
    walk_tree(root, &mut |node| {
        if found.is_some() || node.kind() != "field_declaration" {
            return;
        }
        let Some(item) = enclosing_kind(node, &["struct_item"]) else {
            return;
        };
        let names = |n: Option<tree_sitter::Node>, text: &str| {
            n.is_some_and(|n| node_text(n, source) == text)
        };
        if names(item.child_by_field_name("name"), owner)
            && names(node.child_by_field_name("name"), field)
        {
            found = Some(
                node.child_by_field_name("type")
                    .filter(|typed| typed.kind() == "type_identifier")
                    .map(|typed| node_text(typed, source).to_string()),
            );
        }
    });
    found.flatten()
}

/// `fn new() -> Self { Default::default() }`: the value a function ends at is
/// the one it returns, and the type it writes for that value is the type
/// whose `default` runs — `Self`, the type of the `impl` around it. One name
/// only, as for a field.
fn a_default_the_function_returns(call: tree_sitter::Node, source: &str) -> Option<String> {
    let body = call.up().filter(|body| body.kind() == "block")?;
    if rust_block_tail_expression(body).map(|tail| tail.id()) != Some(call.id()) {
        return None;
    }
    let function = body
        .up()
        .filter(|function| function.kind() == "function_item")?;
    let returned = function.child_by_field_name("return_type")?;
    match node_text(returned, source) {
        "Self" => the_type_an_impl_is_for(function, source),
        named => (returned.kind() == "type_identifier").then(|| named.to_string()),
    }
}

/// The type a struct expression builds, as one name: `Self` is the type of
/// the `impl` it is written in.
fn the_struct_built(built: tree_sitter::Node, source: &str) -> Option<String> {
    let name = built.child_by_field_name("name")?;
    let name = match name.kind() {
        "scoped_type_identifier" | "generic_type" => name
            .child_by_field_name("name")
            .or_else(|| name.child_by_field_name("type"))?,
        _ => name,
    };
    if node_text(name, source) != "Self" {
        return (name.kind() == "type_identifier").then(|| node_text(name, source).to_string());
    }
    the_type_an_impl_is_for(built, source)
}

/// The type of the `impl` a node is written in, as one name: `FlatMap` for
/// `impl<K, V> Default for FlatMap<K, V>`.
fn the_type_an_impl_is_for(inside: tree_sitter::Node, source: &str) -> Option<String> {
    let implemented = enclosing_kind(inside, &["impl_item"])?.child_by_field_name("type")?;
    let implemented = match implemented.kind() {
        "generic_type" => implemented.child_by_field_name("type")?,
        _ => implemented,
    };
    (implemented.kind() == "type_identifier").then(|| node_text(implemented, source).to_string())
}

/// Calls written INSIDE a macro invocation — `format!("{}", helper())`.
///
/// tree-sitter hands a macro's arguments back as an unparsed `token_tree`, so
/// every call written in one was invisible: `format!`, `write!`, `assert!` and
/// `vec!` are everywhere in Rust, and the code inside them is code the author
/// wrote. Measured against rustc on `clap_builder`, this was most of the 369
/// call sites the compiler had and muundo did not.
///
/// The token tree is re-parsed as an expression. A `macro_rules!` DEFINITION
/// is left alone — its body is a template full of `$name` metavariables, and
/// the calls in it are not calls anybody made.
fn calls_inside_macro(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    caller: &dyn Fn() -> String,
) {
    let Some(tree_node) = node.child_by_field_name("macro").and(node.named_child(1)) else {
        return;
    };
    if tree_node.kind() != "token_tree" {
        return;
    }
    let text = node_text(tree_node, source);
    if text.contains('$') {
        return; // a template, not an expression
    }
    // `matches!(value, Kind::Table(_))` WRITES A PATTERN after the value:
    // `Kind::Table(_)` there builds nothing and calls nothing.
    let macro_name = node
        .child_by_field_name("macro")
        .map_or("", |m| node_text(m, source));
    let text = match macro_name.rsplit("::").next() {
        Some("matches" | "assert_matches" | "debug_assert_matches") => {
            the_first_argument(text).unwrap_or_else(|| text.to_string())
        }
        _ => text.to_string(),
    };
    let Some((inner, wrapped)) = parse_fragment(&text) else {
        return;
    };
    let caller = caller();
    // The fragment is wrapped in one line of scaffolding, and the token tree
    // starts on the line the macro was written on.
    let offset = tree_node.start_position().row as u32;
    super::walk_tree(inner.root_node(), &mut |child| {
        // `self.tree[ix]` inside the macro indexes as it does outside it.
        if let Some(mut indexed) = an_index_as_a_call(child, &wrapped, file_path, &String::new) {
            indexed.caller = caller.clone();
            indexed.line_number = offset + indexed.line_number - 1;
            indexed.column = None;
            call_edges.push(indexed);
            return;
        }
        if child.kind() != "call_expression" {
            return;
        }
        if let Some(func_node) = child.child_by_field_name("function") {
            call_edges.push(CallEdge {
                caller: caller.clone(),
                // The BYTES the fragment parser saw, which are the wrapped
                // ones — reading them out of the original text would be off by
                // the scaffolding's length and slice the wrong name.
                callee: super::called_expression_text(func_node, &wrapped),
                file_path: file_path.to_string(),
                line_number: offset + super::call_site_line(child) - 1,
                resolution: None,
                resolved_by: None,
                placed_by: None,
                wrote: None,
                column: None,
                declaration_line: None,
                open_reason: None,
            });
        }
    });
}

/// `(value)` for the token tree `(value, pattern)`: the text up to the first
/// comma outside any bracket, closed again.
fn the_first_argument(text: &str) -> Option<String> {
    let mut depth = 0i32;
    let mut quoted = false;
    for (at, ch) in text.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '(' | '[' | '{' if !quoted => depth += 1,
            ')' | ']' | '}' if !quoted => depth -= 1,
            ',' if !quoted && depth == 1 => return Some(format!("{})", &text[..at])),
            _ => {}
        }
    }
    None
}

/// Parse a macro's token tree as an expression, or `None` when it is not one.
fn parse_fragment(text: &str) -> Option<(tree_sitter::Tree, String)> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    let wrapped = format!("fn __muundo_probe() {{\n{text}\n}}");
    let tree = parser.parse(&wrapped, None)?;
    if super::a_part_nests_too_deep(&tree) {
        return None;
    }
    (!tree.root_node().has_error()).then_some((tree, wrapped))
}

/// Check Rust item visibility by looking for `visibility_modifier` child.
fn check_rust_visibility(node: tree_sitter::Node, source: &str) -> Visibility {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            let text = node_text(child, source);
            if text.contains("pub") {
                return Visibility::Public;
            }
        }
    }
    Visibility::Private
}

// ---------------------------------------------------------------------------
// FFI Bridge Extraction — #[pyclass], #[pyfunction], #[pymodule], #[pymethods]
// ---------------------------------------------------------------------------

/// Is this item inside Rust's INLINE test surface — i.e. does it carry a test
/// attribute (`#[test]`, `#[tokio::test]`, `#[bench]`, `#[cfg(test)]`, …) or sit
/// under a module marked `#[cfg(test)]`?
///
/// Path-based non-production detection cannot see this: a `#[cfg(test)] mod
/// tests` lives INSIDE a `src/*.rs` file that is otherwise production code. A
/// test helper named `parse_*` (or one carrying a route attribute) was therefore
/// classified as an entry point and seeded a taint cone through everything the
/// test suite calls.
pub(crate) fn rust_in_test_context(node: tree_sitter::Node, source: &str) -> bool {
    // (a) the item's own contiguous attribute block.
    if rust_attributes_mark_test(node, source) {
        return true;
    }
    // (b) any ANCESTOR module whose attribute block has `#[cfg(test)]`.
    let mut cur = node.up();
    while let Some(n) = cur {
        if n.kind() == "mod_item" && rust_attributes_mark_test(n, source) {
            return true;
        }
        cur = n.up();
    }
    false
}

/// The traits every struct, enum and union DERIVES: `(the type, the traits)`.
///
/// `#[derive(Default, Clone, PartialEq)]` writes `clone`, `default` and `eq`
/// for the type, and a call to one of them reaches the type and no written
/// function. The attributes are the `attribute_item` siblings before the item.
pub(crate) fn collect_derives(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if !matches!(node.kind(), "struct_item" | "enum_item" | "union_item") {
            return;
        }
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let mut traits: Vec<String> = Vec::new();
        let mut prev = node.prev_sibling();
        while let Some(sibling) = prev {
            match sibling.kind() {
                "attribute_item" => {
                    let compact: String = node_text(sibling, source)
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    if let Some(inner) = compact
                        .strip_prefix("#[derive(")
                        .and_then(|rest| rest.strip_suffix(")]"))
                    {
                        traits.extend(
                            inner
                                .split(',')
                                .filter(|t| !t.is_empty())
                                .map(|t| t.rsplit("::").next().unwrap_or(t).to_string()),
                        );
                    }
                    prev = sibling.prev_sibling();
                }
                "line_comment" | "block_comment" => prev = sibling.prev_sibling(),
                _ => break,
            }
        }
        if !traits.is_empty() {
            found.push((node_text(name, source).to_string(), traits));
        }
    });
    found
}

/// Whether the contiguous `attribute_item` siblings preceding `node` include a
/// test marker. Matches `#[test]`, `#[bench]`, any `…::test` / `…::bench` path
/// (`#[tokio::test]`, `#[actix_web::test]`, `#[rstest]`…), and `#[cfg(test)]`
/// in any of its forms (including `cfg(all(test, …))`).
fn rust_attributes_mark_test(node: tree_sitter::Node, source: &str) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sibling) = prev {
        match sibling.kind() {
            "attribute_item" => {
                if attribute_marks_test(node_text(sibling, source)) {
                    return true;
                }
                prev = sibling.prev_sibling();
            }
            // Doc/line comments can sit between an attribute and its item.
            "line_comment" | "block_comment" => prev = sibling.prev_sibling(),
            _ => break,
        }
    }
    false
}

/// Does ONE attribute mark its item as belonging to the test build?
///
/// Handled STRUCTURALLY, not by substring. The previous substring test matched
/// `(test)` anywhere, so `#[cfg(not(test))]` — which marks code compiled ONLY
/// OUTSIDE tests, i.e. production — was classified as a test and had its entry
/// point suppressed. Any attribute merely carrying a `test` argument
/// (`#[serde(rename = "test")]`) misfired the same way.
fn attribute_marks_test(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let inner = compact
        .trim_start_matches("#[")
        .trim_start_matches('!')
        .trim_end_matches(']');
    let (head, args) = split_attribute(inner);
    let leaf = head.rsplit("::").next().unwrap_or(head);

    match leaf {
        // A cfg predicate: test-only iff it holds WITH `test` and fails
        // WITHOUT it. `not(test)` therefore never marks a test.
        "cfg" => args.is_some_and(cfg_is_test_only),
        // `cfg_attr(<cond>, <attr>)` NEVER excludes an item on its own.
        //
        // It means "when <cond> holds, ALSO apply <attr>" — the item itself is
        // compiled either way. `#[cfg_attr(test, ignore)]` on a production
        // handler says "ignore this when running tests", not "this is a test":
        // treating the condition as test-gating deleted that handler's entry
        // point and emptied its taint cone. The conditionally-applied attribute
        // could in principle establish test-only semantics, but it never does so
        // WITHOUT a separate `cfg` gate on the item — which this function sees
        // on its own. Ignoring `cfg_attr` for exclusion is therefore both the
        // safe default and the correct one.
        "cfg_attr" => false,
        // Direct harness attributes, matched on the EXACT path leaf — never on
        // an argument. `#[test]`, `#[tokio::test]`, `#[bench]`, `#[rstest]`…
        "test" | "bench" | "rstest" | "proptest" | "quickcheck" => true,
        _ => false,
    }
}

/// Split `name(args)` into `("name", Some("args"))`, or `("name", None)`.
fn split_attribute(inner: &str) -> (&str, Option<&str>) {
    match inner.find('(') {
        Some(i) if inner.ends_with(')') => (&inner[..i], Some(&inner[i + 1..inner.len() - 1])),
        _ => (inner, None),
    }
}

/// Split on commas that are NOT nested inside parentheses.
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        out.push(&s[start..]);
    }
    out
}

/// What a predicate can evaluate to, once every UNKNOWN atom is allowed to take
/// either value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sat {
    /// True under every assignment of the unknowns.
    AlwaysTrue,
    /// False under every assignment — unsatisfiable.
    AlwaysFalse,
    /// True under some assignment and false under another.
    Either,
}

impl Sat {
    /// Can this hold at all?
    fn satisfiable(self) -> bool {
        self != Sat::AlwaysFalse
    }

    /// What `not(p)` can be when `p` can be `self`: always-true and always-false
    /// swap, and an undecided predicate stays undecided.
    fn negated(self) -> Sat {
        match self {
            Sat::AlwaysTrue => Sat::AlwaysFalse,
            Sat::AlwaysFalse => Sat::AlwaysTrue,
            Sat::Either => Sat::Either,
        }
    }
}

/// Is this `cfg` predicate satisfied ONLY in a test build?
///
/// Decided by IMPLICATION, not by one arbitrary assignment: the predicate must
/// be SATISFIABLE with `test` enabled and UNSATISFIABLE with it disabled.
///
/// Fixing one truth value for the unknown atoms was wrong in both directions.
/// Assuming them true made `all(test, not(miri))` evaluate false even with
/// `test` on — so a genuinely test-only item was treated as production and its
/// callees joined the taint cone. Assuming them false would have mislabelled
/// `any(test, unix)`, which really is compiled in production.
///
/// * `test` → sat / unsat ⇒ test-only ✓
/// * `not(test)` → unsat with test ⇒ NOT test-only (production) ✓
/// * `all(test, not(miri))` → sat (miri=false) / unsat ⇒ test-only ✓
/// * `any(test, unix)` → sat both ways ⇒ NOT test-only ✓
///
/// Atoms are treated as independent, so a contradiction expressed through one
/// unknown twice (`all(miri, not(miri))`) reads as satisfiable. That is a
/// deliberate over-approximation: it can only make the check MORE conservative
/// about calling something test-only, never less.
fn cfg_is_test_only(predicate: &str) -> bool {
    eval_cfg(predicate, true, 0).satisfiable() && !eval_cfg(predicate, false, 0).satisfiable()
}

/// Evaluate a `cfg` predicate with `test` bound to `test_enabled`, tracking what
/// the UNKNOWN atoms could still make it (see [`Sat`]).
fn eval_cfg(predicate: &str, test_enabled: bool, depth: usize) -> Sat {
    // `#[cfg(all(all(…)))]` nested past the ceiling reads as "could be either"
    // — the conservative answer that only ever makes the item LESS likely to be
    // classified test-only, never more. See `MAX_NESTING_DEPTH`.
    if depth >= super::MAX_NESTING_DEPTH {
        return Sat::Either;
    }
    let p = predicate.trim();
    let (head, args) = split_attribute(p);
    match (head, args) {
        ("all", Some(a)) => eval_cfg_all(a, test_enabled, depth + 1),
        ("any", Some(a)) => eval_cfg_any(a, test_enabled, depth + 1),
        ("not", Some(a)) => eval_cfg(a, test_enabled, depth + 1).negated(),
        _ => eval_cfg_atom(p, test_enabled),
    }
}

/// `all(…)`: what the conjunction of the comma-separated predicates can be.
/// Empty parts (a trailing comma) are skipped; `all()` is always true.
fn eval_cfg_all(args: &str, test_enabled: bool, depth: usize) -> Sat {
    let mut out = Sat::AlwaysTrue;
    for part in split_top_level_commas(args)
        .into_iter()
        .filter(|s| !s.is_empty())
    {
        match eval_cfg(part, test_enabled, depth) {
            // One unsatisfiable conjunct sinks the whole conjunction.
            Sat::AlwaysFalse => return Sat::AlwaysFalse,
            Sat::Either => out = Sat::Either,
            Sat::AlwaysTrue => {}
        }
    }
    out
}

/// `any(…)`: what the disjunction of the comma-separated predicates can be.
/// Empty parts are skipped; `any()` is always false.
fn eval_cfg_any(args: &str, test_enabled: bool, depth: usize) -> Sat {
    let mut out = Sat::AlwaysFalse;
    for part in split_top_level_commas(args)
        .into_iter()
        .filter(|s| !s.is_empty())
    {
        match eval_cfg(part, test_enabled, depth) {
            // One always-true disjunct settles the whole disjunction.
            Sat::AlwaysTrue => return Sat::AlwaysTrue,
            Sat::Either => out = Sat::Either,
            Sat::AlwaysFalse => {}
        }
    }
    out
}

/// A predicate that is not `all`/`any`/`not` with arguments: `test` takes the
/// bound value, anything else is unknown.
fn eval_cfg_atom(atom: &str, test_enabled: bool) -> Sat {
    if atom != "test" {
        // Unknown atom (`miri`, `unix`, `target_os="linux"`, …): it
        // could go either way.
        return Sat::Either;
    }
    if test_enabled {
        Sat::AlwaysTrue
    } else {
        Sat::AlwaysFalse
    }
}

/// True when `node` (a `function_item`) is immediately preceded by an HTTP
/// route attribute — Actix-web / Rocket routing macros such as `#[get("/")]`,
/// `#[post(...)]`, `#[actix_web::get("/")]` or `#[route("/", method="GET")]`.
///
/// Rust attributes are `attribute_item` siblings that precede the item they
/// annotate; the function's own `source_snippet` (taken from the `function_item`
/// byte range) does NOT include them, so a substring scan of the snippet misses
/// these routes. We inspect the contiguous preceding attribute siblings here —
/// the same sibling-walk `find_pyo3_attribute` uses.
fn rust_http_route_attribute(node: tree_sitter::Node, source: &str) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sibling) = prev {
        match sibling.kind() {
            "attribute_item" => {
                if attribute_is_http_route(sibling, source) {
                    return true;
                }
                prev = sibling.prev_sibling();
            }
            // Doc/line comments can sit between an attribute and the item it
            // annotates; skip them and keep scanning the attribute block.
            "line_comment" | "block_comment" => {
                prev = sibling.prev_sibling();
            }
            // Any other sibling ends the contiguous attribute run.
            _ => break,
        }
    }
    false
}

/// Whether a single `attribute_item` names an HTTP-verb routing macro. Parses
/// the macro path (`#[actix_web::get("/")]` → `get`) and matches its final
/// segment against the HTTP method set plus Actix's generic `route`.
fn attribute_is_http_route(attr_item: tree_sitter::Node, source: &str) -> bool {
    const VERBS: &[&str] = &[
        "get", "post", "put", "delete", "patch", "head", "options", "connect", "trace", "route",
    ];
    let text = node_text(attr_item, source);
    // Strip `#[ … ]` / `#![ … ]` delimiters.
    let inner = text
        .trim()
        .trim_start_matches("#![")
        .trim_start_matches("#[")
        .trim_end_matches(']')
        .trim();
    // The macro path is everything before the first `(` (its argument list) or
    // whitespace; the verb must be that path's final `::` segment, matched
    // whole so `#[get_context]` / `#[derive(...)]` do not false-positive.
    let path = inner.split(['(', ' ', ',']).next().unwrap_or("").trim();
    let last = path
        .rsplit("::")
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    VERBS.contains(&last.as_str())
}

/// Check if a node has a specific PyO3 attribute (e.g. "pyclass", "pymodule").
/// Returns the full attribute text if found.
///
/// In tree-sitter-rust, `#[attr]` is an `attribute_item` that appears as a
/// preceding sibling of the item it annotates. We walk backwards from the
/// target node to find contiguous attribute_item siblings.
fn find_pyo3_attribute(node: tree_sitter::Node, source: &str, attr_name: &str) -> Option<String> {
    // Strategy 1: Walk preceding siblings — `#[pyclass]\nstruct Foo` makes
    // `attribute_item` the sibling immediately before `struct_item`.
    let mut prev = node.prev_sibling();
    while let Some(sibling) = prev {
        if sibling.kind() == "attribute_item" {
            let text = node_text(sibling, source);
            if text.contains(attr_name) {
                return Some(text.to_string());
            }
            // Keep walking backwards (there may be multiple attributes)
            prev = sibling.prev_sibling();
            continue;
        }
        // Non-attribute sibling → stop (attributes must be contiguous)
        break;
    }

    // Strategy 2: Check direct attribute children (for impl_item bodies etc.)
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "attribute_item" || child.kind() == "attribute" {
            let text = node_text(child, source);
            if text.contains(attr_name) {
                return Some(text.to_string());
            }
        }
    }

    None
}

/// Extract the `name = "..."` argument from a PyO3 attribute string.
/// e.g. `#[pyclass(name = "Chunk")]` → Some("Chunk")
fn extract_pyo3_name_arg(attr_text: &str) -> Option<String> {
    // Look for name = "..." or name="..."
    let name_idx = attr_text.find("name")?;
    let after_name = &attr_text[name_idx + 4..];
    let eq_idx = after_name.find('=')?;
    let after_eq = after_name[eq_idx + 1..].trim_start();
    // Find the quoted string
    let quote_start = after_eq.find('"')?;
    let rest = &after_eq[quote_start + 1..];
    let quote_end = rest.find('"')?;
    Some(rest[..quote_end].to_string())
}

/// Extract the module name from a `#[pymodule]` function.
/// The module name is the function name (e.g. `fn acme_rag(...)` → "acme_rag").
fn extract_pymodule_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    node.child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
}

/// Extract FFI bridge nodes from PyO3 attributes in a Rust parse tree.
///
/// Discovers:
/// - `#[pymodule]` functions → BridgeType::PyModule
/// - `#[pyclass]` structs → BridgeType::PyClass
/// - `#[pyfunction]` functions → BridgeType::PyFunction
/// - `#[pymethods]` impl blocks → populates BridgeMethod on matching BridgeNodes
pub fn extract_ffi_bridges(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    bridge_nodes: &mut Vec<BridgeNode>,
) {
    // First pass: find #[pymodule] to know the module name
    let module_name = extract_pymodule_bridges(tree, source, file_path, bridge_nodes);

    // Second pass: find #[pyclass] and #[pyfunction]
    walk_tree(tree.root_node(), &mut |node| match node.kind() {
        "struct_item" => push_pyo3_item_bridge(
            node,
            source,
            file_path,
            &module_name,
            ("pyclass", BridgeType::PyClass),
            bridge_nodes,
        ),
        "function_item" => push_pyo3_item_bridge(
            node,
            source,
            file_path,
            &module_name,
            ("pyfunction", BridgeType::PyFunction),
            bridge_nodes,
        ),
        _ => {}
    });

    // Third pass: find #[pymethods] impl blocks and attach methods to their BridgeNode
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "impl_item" && find_pyo3_attribute(node, source, "pymethods").is_some() {
            attach_pymethods(node, source, bridge_nodes);
        }
    });
}

/// First PyO3 pass: a `PyModule` bridge for each `#[pymodule]` function. Returns
/// the module name the file's other bridges belong to — the last one found, empty
/// when there is none.
fn extract_pymodule_bridges(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    bridge_nodes: &mut Vec<BridgeNode>,
) -> String {
    // Track discovered pymodule name for this file (most files have at most one)
    let mut module_name = String::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "function_item" {
            if let Some(_attr) = find_pyo3_attribute(node, source, "pymodule") {
                if let Some(name) = extract_pymodule_name(node, source) {
                    module_name = name.clone();
                    let qname = qualified_name(file_path, None, &name);
                    bridge_nodes.push(BridgeNode {
                        rust_qualified_name: qname,
                        python_name: name.clone(),
                        python_module: name,
                        bridge_type: BridgeType::PyModule,
                        file_path: file_path.to_string(),
                        line_number: node.start_position().row as u32 + 1,
                        methods: Vec::new(),
                    });
                }
            }
        }
    });
    module_name
}

/// Second PyO3 pass, for one item: when it carries the attribute named in
/// `bridge` (`pyclass` on a struct, `pyfunction` on a function), records it as a
/// bridge of that type. Python sees it under the attribute's `name = "..."` when
/// given, under its Rust name otherwise.
fn push_pyo3_item_bridge(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    module_name: &str,
    bridge: (&str, BridgeType),
    bridge_nodes: &mut Vec<BridgeNode>,
) {
    let (attr_name, bridge_type) = bridge;
    if let Some(attr_text) = find_pyo3_attribute(node, source, attr_name) {
        if let Some(name_node) = node.child_by_field_name("name") {
            let rust_name = node_text(name_node, source).to_string();
            let python_name =
                extract_pyo3_name_arg(&attr_text).unwrap_or_else(|| rust_name.clone());
            let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
            let qname = qualified_name(file_path, scope.as_deref(), &rust_name);
            bridge_nodes.push(BridgeNode {
                rust_qualified_name: qname,
                python_name,
                python_module: module_name.to_string(),
                bridge_type,
                file_path: file_path.to_string(),
                line_number: node.start_position().row as u32 + 1,
                methods: Vec::new(),
            });
        }
    }
}

/// Third PyO3 pass, for one `#[pymethods]` impl block: attaches its methods to the
/// first `PyClass` bridge of the implemented type.
fn attach_pymethods(impl_node: tree_sitter::Node, source: &str, bridge_nodes: &mut [BridgeNode]) {
    // Get the impl target type name
    let impl_type_name = impl_node
        .child_by_field_name("type")
        .map(|n| node_text(n, source).to_string())
        .or_else(|| {
            // Fallback: find first type_identifier child
            let mut c = impl_node.walk();
            let result = impl_node
                .children(&mut c)
                .find(|ch| ch.kind() == "type_identifier")
                .map(|n| node_text(n, source).to_string());
            result
        });
    let Some(type_name) = impl_type_name else {
        return;
    };

    // Extract methods from the impl body
    let methods = pymethods_of(impl_node, source);

    // Attach methods to the matching BridgeNode
    if methods.is_empty() {
        return;
    }
    for bn in bridge_nodes.iter_mut() {
        if bn.bridge_type == BridgeType::PyClass
            && bn
                .rust_qualified_name
                .ends_with(&format!("::{}", type_name))
        {
            bn.methods.extend(methods);
            break;
        }
    }
}

/// The methods of a `#[pymethods]` impl block, each under the Python name its
/// `#[pyo3(name = "...")]` gives, or its Rust name.
fn pymethods_of(impl_node: tree_sitter::Node, source: &str) -> Vec<BridgeMethod> {
    let mut methods = Vec::new();
    let Some(body) = impl_node.child_by_field_name("body") else {
        return methods;
    };
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if child.kind() != "function_item" {
            continue;
        }
        if let Some(fn_name_node) = child.child_by_field_name("name") {
            let rust_name = node_text(fn_name_node, source).to_string();
            // Check for #[pyo3(name = "...")] on the method
            let python_name = find_pyo3_attribute(child, source, "pyo3")
                .and_then(|attr| extract_pyo3_name_arg(&attr))
                .unwrap_or_else(|| rust_name.clone());
            methods.push(BridgeMethod {
                rust_name,
                python_name,
                line_number: child.start_position().row as u32 + 1,
            });
        }
    }
    methods
}

// ---------------------------------------------------------------------------
// State-Flow Extraction — extensions_mut().insert(T), headers().get("...")
// ---------------------------------------------------------------------------

/// Extract HTTP state-flow points from method call chains.
///
/// Detects framework-agnostic patterns:
/// - `.extensions_mut().insert(T)` → StateInject
/// - `.extensions().get::<T>()` → StateExtract
/// - `.headers().get("Name")` → HeaderRead
pub fn extract_state_flow(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut collector = StateFlowCollector {
        source,
        file_path,
        seen: std::collections::HashSet::new(),
        points: state_flow_points,
    };
    let mut scopes = rust_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        collector.visit_call(node, scopes)
    });

    // Second pass: detect typed extractors in function signatures.
    // Axum/Actix/Poem use typed parameters to extract state from requests:
    //   Extension<T>, State<T>, Path<T>, Query<T>, Json<T>, Data<T>
    // These are semantically equivalent to `.extensions().get::<T>()`.
    extract_typed_extractors(tree, source, file_path, collector.points);
}

/// A call a state-flow pattern is tried on: the node, its line, and the
/// tracker positioned at it.
type FlowAt<'t, 's> = (
    tree_sitter::Node<'t>,
    u32,
    &'t crate::parser::ScopeTracker<'s>,
);

/// The call-chain half of [`extract_state_flow`] for one file: where points go,
/// and which patterns already produced one on which line.
struct StateFlowCollector<'a> {
    source: &'a str,
    file_path: &'a str,
    /// Track (line, pattern) to deduplicate nested call_expression matches: every
    /// call of one chain contains the pattern text, and only the first may record it.
    seen: std::collections::HashSet<(u32, &'static str)>,
    points: &'a mut Vec<StateFlowPoint>,
}

impl StateFlowCollector<'_> {
    /// Per-node visitor: tries every state-flow pattern on a `call_expression`,
    /// always in the same order, so points come out in the same order.
    fn visit_call(&mut self, node: tree_sitter::Node, scopes: &crate::parser::ScopeTracker<'_>) {
        if node.kind() != "call_expression" {
            return;
        }
        let line = node.start_position().row as u32 + 1;
        let at = (node, line, scopes);
        self.visit_chain_text_patterns(at);
        self.visit_with_state_calls(at);
    }

    /// Patterns 1–3, recognised anywhere in the call's text: an extension insert,
    /// an extension read and a header read.
    fn visit_chain_text_patterns(&mut self, at: FlowAt<'_, '_>) {
        let (node, line, _) = at;
        let source = self.source;
        let full_text = node_text(node, source);

        // Pattern 1: .extensions_mut().insert(T)
        if full_text.contains("extensions_mut()")
            && full_text.contains("insert(")
            && self.is_new(line, "inject")
        {
            let type_name = extract_insert_type_arg(node, source);
            self.record(at, "inject", StateFlowType::Inject, type_name);
        }

        // Pattern 2: .extensions().get::<T>()
        if full_text.contains("extensions()")
            && full_text.contains("get")
            && self.is_new(line, "extract")
        {
            let type_name = extract_turbofish_type(full_text);
            self.record(at, "extract", StateFlowType::Extract, type_name);
        }

        // Pattern 3: .headers().get("Name")
        if full_text.contains("headers()")
            && full_text.contains("get(")
            && self.is_new(line, "header_read")
        {
            let header_name = extract_string_arg(node, source);
            self.record(at, "header_read", StateFlowType::HeaderRead, header_name);
        }
    }

    /// Patterns 4–5, recognised on the callee itself.
    fn visit_with_state_calls(&mut self, at: FlowAt<'_, '_>) {
        let (node, line, _) = at;
        let source = self.source;
        let Some(func_node) = node.child_by_field_name("function") else {
            return;
        };
        let func_text = node_text(func_node, source);

        // Pattern 4: .with_state(var) — Axum Router state injection
        // Match only the direct `.with_state(` call, not outer chains containing it.
        if func_text.ends_with("with_state") && self.is_new(line, "inject_state") {
            let type_name = extract_state_arg(node, source);
            self.record(at, "inject_state", StateFlowType::Inject, type_name);
        }

        // Pattern 5: from_fn_with_state(var, fn) — Axum middleware state injection
        if func_text.ends_with("from_fn_with_state") && self.is_new(line, "inject_fn_state") {
            let type_name = extract_state_arg(node, source);
            self.record(at, "inject_fn_state", StateFlowType::Inject, type_name);
        }
    }

    /// True while `pattern` has recorded no point on `line`.
    fn is_new(&self, line: u32, pattern: &'static str) -> bool {
        !self.seen.contains(&(line, pattern))
    }

    /// Records a point for `pattern` on `line` and marks the pair seen. Nothing
    /// happens when the type could not be read, so the pair stays open for the
    /// next call on that line.
    fn record(
        &mut self,
        (node, line, scopes): FlowAt<'_, '_>,
        pattern: &'static str,
        flow_type: StateFlowType,
        type_name: Option<String>,
    ) {
        let Some(type_name) = type_name else {
            return;
        };
        // A flow in `.map(|req| req.extensions().get::<T>())` is the
        // closure's, as the calls written there are.
        let enclosing = rust_caller(node, self.file_path, scopes);
        self.seen.insert((line, pattern));
        self.points.push(StateFlowPoint {
            flow_type,
            type_name,
            file_path: self.file_path.to_string(),
            line_number: line,
            enclosing_function: enclosing,
            signals: crate::models::StateFlowSignals::typed_framework(),
        });
    }
}

/// Known extractor wrapper types that extract state from HTTP requests.
/// These are framework-level types that wrap an inner type parameter.
const EXTRACTOR_TYPES: &[&str] = &[
    "Extension", // Axum, Actix
    "State",     // Axum
    "Data",      // Poem, Actix
];

/// Scan function signatures for typed extractor parameters like `Extension<T>`.
///
/// For `async fn handler(Extension(tenant): Extension<AuthenticatedTenant>)`,
/// creates a `StateExtract { type: "AuthenticatedTenant" }`.
fn extract_typed_extractors(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_item" {
            return;
        }

        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let fn_name = node_text(name_node, source);
        let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
        let qname = qualified_name(file_path, scope.as_deref(), fn_name);

        // Get the parameters node
        let Some(params) = node.child_by_field_name("parameters") else {
            return;
        };

        // Walk each parameter looking for type annotations with extractor wrappers
        let mut cursor = params.walk();
        for param in params.children(&mut cursor) {
            // We want parameter nodes that have a type annotation
            // In tree-sitter-rust, parameters are typically `parameter` nodes
            // with a `type` field containing the type annotation.
            let Some(type_node) = param.child_by_field_name("type") else {
                continue;
            };

            let type_text = node_text(type_node, source);

            // Check if the type matches a known extractor pattern: Extension<T>, State<T>, etc.
            if let Some(inner) = known_extractor_inner_type(type_text) {
                state_flow_points.push(StateFlowPoint {
                    flow_type: StateFlowType::Extract,
                    type_name: inner,
                    file_path: file_path.to_string(),
                    line_number: param.start_position().row as u32 + 1,
                    enclosing_function: qname.clone(),
                    signals: crate::models::StateFlowSignals::typed_framework(),
                });
            }
        }
    });
}

/// The inner type of the first [`EXTRACTOR_TYPES`] wrapper found in a parameter
/// type, tried in table order: one match per parameter is enough.
fn known_extractor_inner_type(type_text: &str) -> Option<String> {
    // Match "Extension<T>" or "axum::extract::Extension<T>" etc.
    EXTRACTOR_TYPES
        .iter()
        .find_map(|extractor| extract_extractor_inner_type(type_text, extractor))
}

/// Extract the inner type from an extractor pattern like `Extension<AuthenticatedTenant>`.
/// Handles qualified paths like `axum::extract::Extension<T>`.
fn extract_extractor_inner_type(type_text: &str, extractor_name: &str) -> Option<String> {
    // Find the extractor name — it could be qualified (axum::extract::Extension)
    // or bare (Extension). We look for the extractor name followed by `<`.
    let search = format!("{}<", extractor_name);
    let idx = type_text.find(&search)?;
    let start = idx + search.len();
    let rest = &type_text[start..];

    // Count angle brackets to find matching >
    let mut depth = 1i32;
    let mut end = 0;
    for (i, ch) in rest.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }

    let inner = rest[..end].trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_string())
    }
}

/// Argument-list tokens that are not arguments: a call's first ARGUMENT is its
/// first child outside this set.
const RUST_ARGUMENT_PUNCTUATION: &[&str] = &["(", ")", ","];

/// The first argument node of a `call_expression`, skipping the parentheses and
/// commas the grammar keeps as children of the argument list.
fn first_call_argument(call_node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let args = call_node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let first = args
        .children(&mut cursor)
        .find(|child| !RUST_ARGUMENT_PUNCTUATION.contains(&child.kind()));
    first
}

/// True for a non-empty run of letters, digits and underscores: a bare variable
/// name whose type a preceding `let` may reveal.
fn is_plain_variable_name(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// True when `text` starts with an uppercase letter — how a type name
/// (`TenantContext`) is told apart from a value (`tenant`). False when empty.
fn starts_uppercase(text: &str) -> bool {
    text.chars().next().is_some_and(|c| c.is_uppercase())
}

/// Extract the state type from `.with_state(var)` or `from_fn_with_state(var, fn)`.
///
/// Handles:
/// - `.with_state(state)` → resolves `state` to its declared type
/// - `.with_state(state.clone())` → strips `.clone()`, resolves `state`
/// - `from_fn_with_state(state.clone(), handler)` → takes first arg only
fn extract_state_arg(call_node: tree_sitter::Node, source: &str) -> Option<String> {
    // Take only the FIRST non-punctuation argument
    let child = first_call_argument(call_node)?;
    let text = node_text(child, source).trim().to_string();
    // Strip .clone(), .into(), etc.
    let var_name = text
        .strip_suffix(".clone()")
        .or_else(|| text.strip_suffix(".into()"))
        .unwrap_or(&text);

    // If it's a simple identifier, try to resolve its type
    if is_plain_variable_name(var_name) {
        if let Some(resolved) = resolve_variable_type(call_node, source, var_name) {
            return Some(resolved);
        }
    }

    // If we couldn't resolve, check if the text itself looks like a type
    if let Some(brace) = var_name.find('{') {
        return Some(var_name[..brace].trim().to_string());
    }
    if starts_uppercase(var_name) {
        if let Some(colon) = var_name.find("::") {
            return Some(var_name[..colon].to_string());
        }
    }
    Some(var_name.to_string())
}

/// Extract the type argument from an `.insert(TypeName { ... })` or `.insert(expr)` call.
///
/// When the argument is a plain variable (e.g. `.insert(ctx)`), attempts to resolve
/// the type by scanning backward in the enclosing function for a `let` declaration
/// that binds that variable with a type annotation or type-revealing initializer.
fn extract_insert_type_arg(call_node: tree_sitter::Node, source: &str) -> Option<String> {
    // The outer call is `...insert(arg)`.  Walk to the arguments.
    let child = first_call_argument(call_node)?;
    let text = node_text(child, source);
    // `x.clone()` / `x.into()` / `x.to_owned()` insert the SAME
    // value as `x` — the suffix is Rust ceremony, not a different
    // thing, and inserting a clone is the ordinary way to do this.
    // Left in place, the constructor branch below reads
    // `tenant.clone` as a type path, and the inject is then
    // recorded under a name no extractor can ever match: the pair
    // never forms and the flow is invisible.
    let text = text
        .strip_suffix(".clone()")
        .or_else(|| text.strip_suffix(".into()"))
        .or_else(|| text.strip_suffix(".to_owned()"))
        .unwrap_or(text);
    // For struct literals like `TenantContext { id: ... }`, take the identifier
    if let Some(brace) = text.find('{') {
        return Some(text[..brace].trim().to_string());
    }
    // For constructor calls like `TenantContext::new(...)`, take the type path
    if let Some(paren) = text.find('(') {
        let path = text[..paren].trim();
        if let Some(colon_pos) = path.rfind("::") {
            return Some(path[..colon_pos].to_string());
        }
        return Some(path.to_string());
    }
    // For simple variable names, try to resolve the type from a preceding
    // `let` declaration in the same function.
    let var_name = text.trim();
    if is_plain_variable_name(var_name) {
        if let Some(resolved) = resolve_variable_type(call_node, source, var_name) {
            return Some(resolved);
        }
    }
    Some(var_name.to_string())
}

/// Walk backward through preceding siblings and their descendants to find a `let`
/// statement that binds `var_name`, then extract its type (see
/// [`let_declaration_type`]). A matching `let` that reveals no type does not stop
/// the scan: a later one may.
fn resolve_variable_type(
    from_node: tree_sitter::Node,
    source: &str,
    var_name: &str,
) -> Option<String> {
    // Find the enclosing function body (block node)
    let block = enclosing_block(from_node)?;

    // Scan all let_declaration children of the block that come BEFORE our call line
    let call_line = from_node.start_position().row;
    let mut cursor = block.walk();
    for child in block.children(&mut cursor) {
        if child.start_position().row >= call_line {
            break; // Past our call site
        }
        if child.kind() != "let_declaration" {
            continue;
        }

        // Check if this `let` binds our variable name
        let Some(pattern) = child.child_by_field_name("pattern") else {
            continue;
        };
        let bound_name = node_text(pattern, source).trim_start_matches("mut ");
        if bound_name != var_name {
            continue;
        }

        if let Some(type_name) = let_declaration_type(child, source) {
            return Some(type_name);
        }
    }
    None
}

/// The nearest `block` above `node`: the body whose earlier `let`s can name the
/// type of a variable used at `node`.
fn enclosing_block(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut current = node.up();
    while let Some(n) = current {
        if n.kind() == "block" {
            return Some(n);
        }
        current = n.up();
    }
    None
}

/// The type a `let_declaration` gives the name it binds, from either:
/// - Type annotation: `let ctx: TenantContext = ...`
/// - Struct literal initializer: `let ctx = TenantContext { ... }`
/// - Constructor call: `let ctx = TenantContext::new(...)`
fn let_declaration_type(let_node: tree_sitter::Node, source: &str) -> Option<String> {
    // Strategy 1: Type annotation — `let ctx: TenantContext = ...`
    if let Some(type_node) = let_node.child_by_field_name("type") {
        let type_text = node_text(type_node, source).trim().to_string();
        if !type_text.is_empty() {
            return Some(type_text);
        }
    }

    // Strategy 2: Initializer reveals type — struct literal or constructor
    let value_node = let_node.child_by_field_name("value")?;
    type_named_by_initializer(node_text(value_node, source))
}

/// The capitalised type name heading an initializer — `TenantContext { … }` or
/// `TenantContext::new(…)` — and `None` when neither head looks like a type.
fn type_named_by_initializer(value_text: &str) -> Option<String> {
    // Struct literal: `TenantContext { id: ... }`
    if let Some(brace) = value_text.find('{') {
        let candidate = value_text[..brace].trim();
        if starts_uppercase(candidate) {
            return Some(candidate.to_string());
        }
    }
    // Constructor: `TenantContext::new(...)`
    if let Some(colon) = value_text.find("::") {
        let candidate = value_text[..colon].trim();
        if starts_uppercase(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Extract a turbofish type parameter: `get::<TenantContext>()` → "TenantContext".
/// Handles nested generics by counting angle brackets.
fn extract_turbofish_type(text: &str) -> Option<String> {
    let start = text.find("::<")? + 3;
    let rest = &text[start..];
    let mut depth = 1i32;
    let mut end = 0;
    for (i, ch) in rest.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    let type_name = rest[..end].trim();
    if type_name.is_empty() {
        None
    } else {
        Some(type_name.to_string())
    }
}

/// Extract a string literal argument from the innermost call: `.get("X-Tenant-ID")` → "X-Tenant-ID".
fn extract_string_arg(call_node: tree_sitter::Node, source: &str) -> Option<String> {
    let args = call_node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.kind() == "string_literal" || child.kind() == "raw_string_literal" {
            let text = node_text(child, source);
            // Strip quotes: "X-Tenant-ID" → X-Tenant-ID
            let trimmed = text.trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    // ---- cfg-predicate handling for the inline test surface ----------------

    #[test]
    fn cfg_not_test_is_production_not_test() {
        use super::attribute_marks_test;
        // The regression this replaces: substring matching saw `(test)` inside
        // `not(test)` and suppressed the entry point of PRODUCTION code.
        assert!(!attribute_marks_test("#[cfg(not(test))]"));
        assert!(!attribute_marks_test("#[cfg(all(not(test), unix))]"));
        assert!(!attribute_marks_test(
            "#[cfg(any(not(test), feature = \"x\"))]"
        ));
        // Nested negation: `not(not(test))` IS test-only again.
        assert!(attribute_marks_test("#[cfg(not(not(test)))]"));
    }

    #[test]
    fn cfg_positive_test_predicates_mark_test() {
        use super::attribute_marks_test;
        assert!(attribute_marks_test("#[cfg(test)]"));
        assert!(attribute_marks_test("#[cfg(all(test, feature = \"x\"))]"));
        // `any(test, unix)` is compiled in production too, so it is NOT
        // test-only.
        assert!(!attribute_marks_test("#[cfg(any(test, unix))]"));
    }

    #[test]
    fn cfg_test_combined_with_negative_atoms_is_still_test_only() {
        use super::attribute_marks_test;
        // The regression this replaces: with unknown atoms pinned to TRUE,
        // `not(miri)` evaluated false and dragged the whole conjunction down, so
        // a genuinely test-only item was read as production and its callees
        // joined the taint cone.
        assert!(attribute_marks_test("#[cfg(all(test, not(miri)))]"));
        assert!(attribute_marks_test(
            "#[cfg(all(test, not(target_os = \"windows\")))]"
        ));
        assert!(attribute_marks_test("#[cfg(all(not(miri), test))]"));
        // Nested negation around the whole conjunction.
        assert!(attribute_marks_test(
            "#[cfg(not(not(all(test, not(miri)))))]"
        ));
        // Three-way, still gated on test.
        assert!(attribute_marks_test(
            "#[cfg(all(test, not(miri), not(target_arch = \"wasm32\")))]"
        ));
    }

    #[test]
    fn cfg_mixed_any_predicates_are_not_test_only() {
        use super::attribute_marks_test;
        // A disjunction that can hold WITHOUT test is compiled in production.
        assert!(!attribute_marks_test("#[cfg(any(test, unix))]"));
        assert!(!attribute_marks_test("#[cfg(any(test, not(miri)))]"));
        assert!(!attribute_marks_test(
            "#[cfg(any(all(test, unix), windows))]"
        ));
        // …but a disjunction whose every branch needs `test` IS test-only.
        assert!(attribute_marks_test(
            "#[cfg(any(all(test, unix), all(test, windows)))]"
        ));
    }

    #[test]
    fn cfg_attr_never_excludes_an_item_on_its_own() {
        use super::attribute_marks_test;
        // `cfg_attr(cond, attr)` compiles the item in BOTH configurations; it
        // only adds an attribute when `cond` holds. Treating its condition as a
        // test gate deleted the entry point of production code.
        assert!(!attribute_marks_test("#[cfg_attr(test, ignore)]"));
        assert!(!attribute_marks_test("#[cfg_attr(test, allow(dead_code))]"));
        // Even when the applied attribute is literally `test`: the item is still
        // compiled outside tests, and a genuinely test-only item carries its own
        // `#[cfg(test)]`, which this function sees separately.
        assert!(!attribute_marks_test("#[cfg_attr(test, test)]"));
        assert!(!attribute_marks_test("#[cfg_attr(not(test), inline)]"));
    }

    #[test]
    fn direct_harness_attributes_match_on_the_exact_path() {
        use super::attribute_marks_test;
        assert!(attribute_marks_test("#[test]"));
        assert!(attribute_marks_test("#[tokio::test]"));
        assert!(attribute_marks_test("#[bench]"));
        assert!(attribute_marks_test("#[rstest]"));
        // An UNRELATED attribute that merely carries a `test` argument must not
        // match — the old code keyed on the substring.
        assert!(!attribute_marks_test("#[serde(rename = \"test\")]"));
        assert!(!attribute_marks_test("#[clap(name = \"test\")]"));
        assert!(!attribute_marks_test("#[derive(Debug)]"));
        assert!(!attribute_marks_test("#[doc = \"runs the test\"]"));
    }

    use super::*;

    fn parse_rust(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        parser.parse(source.as_bytes(), None).unwrap()
    }

    /// A `use a::{a::{…}}` nested far past `MAX_NESTING_DEPTH` used to recurse
    /// per level and abort the process on a stack overflow. The guard stops the
    /// descent; this test reaching its assertion at all proves no overflow —
    /// an overflow would abort the test binary, not fail the assertion.
    #[test]
    fn a_deeply_nested_use_tree_does_not_overflow_the_stack() {
        let n = super::super::MAX_NESTING_DEPTH * 40;
        let source = format!("use {}a{};\n", "a::{".repeat(n), "}".repeat(n));
        let tree = parse_rust(&source);
        // Both readers of the `use` tree run without aborting: the binding
        // collector (`expand_use_bindings`) and dependency extraction
        // (`expand_use_tree`, via `import_node`).
        let _ = collect_rust_import_bindings(&tree, &source);
        let mut entities = Vec::new();
        let mut dependencies = Vec::new();
        extract_core_facts(
            &tree,
            &source,
            "lib.rs",
            &mut entities,
            &mut dependencies,
            None,
        );
        // It parsed and produced a report rather than crashing; the truncated
        // dependency set is acceptable, a live process is the point.
        let _ = dependencies;
    }

    /// `#[cfg(all(all(…)))]` nested past the ceiling used to overflow via
    /// `eval_cfg`. The guard returns the conservative "could be either", so the
    /// item is simply not classified test-only.
    #[test]
    fn a_deeply_nested_cfg_predicate_does_not_overflow_the_stack() {
        let n = super::super::MAX_NESTING_DEPTH * 40;
        let predicate = format!("{}test{}", "all(".repeat(n), ")".repeat(n));
        // Reaching this line is the assertion: no abort.
        assert!(!cfg_is_test_only(&predicate));
    }

    /// A method carries the type it is implemented on, and two types with a
    /// method of the same name stay two entities.
    ///
    /// A Rust `impl` block has no `name` field — its subject is under `type` —
    /// so asking for `name` returned nothing and EVERY method of EVERY type was
    /// recorded as a top-level function with a bare name. Measured on muundo's
    /// own tree: 2 363 of 2 619 Rust entities called `function`, and 29
    /// qualified names covering two to fourteen different functions each.
    /// `metrics_by_entity` is keyed by qualified name, so one of them kept its
    /// numbers and the rest silently lost theirs.
    #[test]
    fn a_method_is_qualified_by_the_type_it_is_implemented_on() {
        let source = "\
struct Alpha;
struct Beta;

impl Alpha {
    fn make(&self) -> u8 { 1 }
}

impl Beta {
    fn make(&self) -> u8 { 2 }
}

fn make() -> u8 { 3 }
";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "b.rs", &mut entities);

        let names: Vec<&str> = entities
            .iter()
            .filter(|e| e.name == "make")
            .map(|e| e.qualified_name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["b.rs::Alpha::make", "b.rs::Beta::make", "b.rs::make"],
            "three distinct functions keep three distinct keys",
        );

        // And a method is a METHOD. It used to be a `function`, because being
        // one is decided by whether a scope was found.
        let kinds: Vec<_> = entities
            .iter()
            .filter(|e| e.name == "make")
            .map(|e| e.entity_type.clone())
            .collect();
        assert_eq!(
            kinds,
            vec![
                crate::models::EntityKind::Method,
                crate::models::EntityKind::Method,
                crate::models::EntityKind::Function,
            ],
        );
    }

    /// The subject of an `impl` is a name, not the text between `impl` and `{`.
    #[test]
    fn an_impl_subject_is_reduced_to_the_type_name() {
        for (written, expected) in [
            ("Foo", "Foo"),
            ("Foo<T>", "Foo"),
            ("std::io::Error", "Error"),
            ("&'a mut Foo", "Foo"),
            ("dyn Trait + Send", "Trait"),
            ("Vec<Box<dyn Error>>", "Vec"),
        ] {
            assert_eq!(
                super::super::impl_scope_name(written),
                Some(expected),
                "impl {written}",
            );
        }
        assert_eq!(super::super::impl_scope_name("()"), None);
    }

    /// Body features of the named function in `source`.
    fn rust_features_of(source: &str, name: &str) -> crate::models::BodyFeatures {
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "b.rs", &mut entities);
        entities
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("no function {name}"))
            .body_features
            .clone()
            .unwrap_or_else(|| panic!("{name} has no body features"))
    }

    fn rust_uses_of(bf: &crate::models::BodyFeatures, v: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == v)
            .map(|c| c.use_lines.clone())
    }

    #[test]
    fn a_rust_body_records_its_chains_loops_comparisons_and_regexes() {
        // Everything a reader follows back into the code. Each piece was free
        // to be quietly wrong: which line binds a variable, which lines read
        // it, whether comparing against a NUMBER is what the magic-number
        // signal counts, and whether a function calls itself.
        let source = "\
fn handle(n: usize, users: Vec<String>) -> usize {
    let local = n;
    let b = local;
    if local > 3 {
        sink(local);
    }
    for u in &users {
        let _ = u;
    }
    let re = Regex::new(\"a+b+\").unwrap();
    helper(local, b);
    let _ = re;
    handle(n - 1, users)
}
";
        let bf = rust_features_of(source, "handle");

        assert_eq!(
            rust_uses_of(&bf, "local"),
            Some(vec![3, 4, 5, 11]),
            "bound on 2, read four times: {:?}",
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
            rust_uses_of(&bf, "b"),
            Some(vec![11]),
            "{:?}",
            bf.use_def_chains
        );

        assert_eq!(
            bf.numeric_comparisons, 1,
            "`local > 3` compares a name to a number"
        );
        assert_eq!(bf.loop_count, 1);
        assert!(bf.recursive, "handle calls handle");

        assert_eq!(bf.regex_literals.len(), 1, "{:?}", bf.regex_literals);
        assert_eq!(bf.regex_literals[0].pattern, "a+b+");
        assert_eq!(bf.regex_literals[0].line, 10, "the line the call sits on");

        let helper = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "helper")
            .expect("the helper call");
        assert_eq!(helper.line, 11);
        assert_eq!(
            helper.positional,
            vec![Some("local".to_string()), Some("b".to_string())],
        );
    }

    #[test]
    fn a_typed_extractor_parameter_is_a_state_read_at_its_own_line() {
        // Axum, actix and poem hand per-request state to a handler THROUGH ITS
        // SIGNATURE: `Extension(t): Extension<TenantId>`. There is no call to
        // spot — the parameter IS the read. Missing it loses the extract side
        // of every framework-idiomatic handler, so the inject has nothing to
        // pair with and the flow never appears.
        let source = "\
async fn handler(
    Extension(tenant): Extension<TenantId>,
    State(db): State<Database>,
    plain: String,
) -> String {
    plain
}
";
        let tree = parse_rust(source);
        let mut points = Vec::new();
        extract_state_flow(&tree, source, "h.rs", &mut points);

        let seen: Vec<(String, u32)> = points
            .iter()
            .map(|p| (p.type_name.clone(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![("TenantId".to_string(), 2), ("Database".to_string(), 3)],
            "the inner type of each extractor, on the parameter's own line: {points:?}",
        );
        assert!(points
            .iter()
            .all(|p| matches!(p.flow_type, StateFlowType::Extract)));
        assert!(
            points[0].enclosing_function.contains("handler"),
            "{}",
            points[0].enclosing_function,
        );
    }

    #[test]
    fn an_inserted_value_is_named_by_its_type_even_when_a_variable_holds_it() {
        // What was PUT into request state is a type, and the code rarely names
        // it at the insert: it inserts a variable, often with `.clone()`. The
        // type has to be traced back to the `let` that bound it, or the inject
        // side is recorded under a variable name that no extractor will ever
        // match — and the pair silently never forms.
        let source = "\
fn direct(req: &mut Request) {
    req.extensions_mut().insert(TenantId(7));
}

fn through_a_variable(req: &mut Request) {
    let tenant: TenantId = build();
    req.extensions_mut().insert(tenant.clone());
}
";
        let tree = parse_rust(source);
        let mut points = Vec::new();
        extract_state_flow(&tree, source, "m.rs", &mut points);

        let types: Vec<&str> = points.iter().map(|p| p.type_name.as_str()).collect();
        assert_eq!(
            types,
            vec!["TenantId", "TenantId"],
            "both inserts name the same type: {points:?}",
        );
        assert_eq!(points[1].line_number, 7, "the line the insert sits on");
    }

    #[test]
    fn a_use_binds_a_local_name_and_self_binds_the_module_itself() {
        // These bindings are what lets a bare `f()` or a qualified `M::f()`
        // find the file it came from. `use a::b::{self, c}` binds TWO names:
        // `b` (the module itself) and `c`. Drop either and the call has no way
        // back to its definition.
        let source = "\
use crate::deep::module::{self, helper};
use crate::other::thing as renamed;
";
        let tree = parse_rust(source);
        let bindings = collect_rust_import_bindings(&tree, source);

        assert!(
            bindings.receivers.contains_key("module") || bindings.symbols.contains_key("module"),
            "`self` binds the module under its own last segment: {:?} / {:?}",
            bindings.symbols,
            bindings.receivers,
        );
        assert!(
            bindings.symbols.contains_key("helper"),
            "the sibling in the same group: {:?} / {:?}",
            bindings.symbols,
            bindings.receivers,
        );
        assert!(
            bindings.symbols.contains_key("renamed") || bindings.receivers.contains_key("renamed"),
            "an alias binds under the LOCAL name: {:?} / {:?}",
            bindings.symbols,
            bindings.receivers,
        );
        assert!(
            !bindings.symbols.contains_key("self"),
            "`self` is not a name anything is called by: {:?} / {:?}",
            bindings.symbols,
            bindings.receivers,
        );
    }

    #[test]
    fn every_rust_declaration_kind_is_reported_on_its_own_line() {
        // The kind is what a consumer switches on and the line is what sends a
        // reader to the code. A declaration kind that goes unread does not
        // appear at all — the type simply is not in the model — and a line off
        // by one points at the attribute or the blank above it.
        let source = "\
pub struct Config {
    retries: usize,
}

pub enum Mode {
    Fast,
    Safe,
}

pub trait Runner {
    fn run(&self) -> usize;
}

impl Runner for Config {
    fn run(&self) -> usize {
        self.retries
    }
}

pub fn free_function() -> usize {
    1
}
";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "m.rs", &mut entities);
        let find = |n: &str| {
            entities.iter().find(|e| e.name == n).unwrap_or_else(|| {
                panic!(
                    "no {n}: {:?}",
                    entities.iter().map(|e| &e.name).collect::<Vec<_>>()
                )
            })
        };

        assert_eq!(find("Config").entity_type, EntityKind::Struct);
        assert_eq!(find("Config").line_number, 1);
        assert_eq!(find("Mode").entity_type, EntityKind::Enum);
        assert_eq!(find("Mode").line_number, 5);
        assert_eq!(find("Runner").entity_type, EntityKind::Trait);
        assert_eq!(find("Runner").line_number, 10);
        assert_eq!(find("free_function").entity_type, EntityKind::Function);
        assert_eq!(find("free_function").line_number, 20);
        // BOTH `run`s are declarations: the trait DECLARES it and the impl
        // implements it, each on its own line. Reading only the impl left a
        // call on a trait-bounded receiver naming something muundo had never
        // heard of.
        let runs: Vec<u32> = entities
            .iter()
            .filter(|e| e.name == "run")
            .map(|e| e.line_number)
            .collect();
        assert_eq!(runs, vec![11, 15], "the trait's, then the impl's");
        assert!(
            entities
                .iter()
                .filter(|e| e.name == "run")
                .all(|e| e.entity_type == EntityKind::Method),
            "both are members of a type",
        );
    }

    #[test]
    fn a_reassignment_writes_and_a_field_write_is_kept_whole() {
        // `local = 5` WRITES local; counting it as a read puts the chain on a
        // line where nothing reads it. `s.field = local` writes a field and
        // reads local — the two halves of one line, and both matter.
        let source = "\
fn f(n: usize, s: &mut Config) -> usize {
    let mut local = n;
    local = 5;
    s.field = local;
    sink(local);
    local
}
";
        let bf = rust_features_of(source, "f");
        assert_eq!(
            rust_uses_of(&bf, "local"),
            Some(vec![4, 5, 6]),
            "read on the right of the field write, in the call, and returned: {:?}",
            bf.use_def_chains,
        );
    }

    #[test]
    fn a_returned_parameter_survives_mut_and_ignores_a_closure() {
        // §M5 for Rust. `mut a: usize` holds its name one node deeper, and a
        // closure's `return` belongs to the closure — attributing it reports a
        // pass-through that does not exist.
        let source = "\
fn passes(mut a: usize, b: usize) -> usize {
    a
}

fn from_a_closure(a: usize, b: usize) -> usize {
    let f = || b;
    let _ = f;
    a
}

fn transformed(a: usize) -> usize {
    a + 1
}
";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "r.rs", &mut entities);
        let ret = |n: &str| {
            entities
                .iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
                .returns_args
                .clone()
        };
        assert_eq!(ret("passes"), vec![0], "`mut` does not hide a parameter");
        assert_eq!(
            ret("from_a_closure"),
            vec![0],
            "the closure's `b` is the closure's"
        );
        assert!(ret("transformed").is_empty(), "`a + 1` is not `a`");
    }

    #[test]
    fn a_use_declaration_flattens_to_every_path_it_really_imports() {
        // `use` is how Rust files depend on each other, so this list IS the
        // dependency edge set. Each shape the language allows has to flatten:
        // a nested group that goes unread loses several files at once, and a
        // glob that goes unread loses the whole module.
        let source = "\
use std::collections::HashMap;
use crate::parser::{python, rust_lang};
use crate::models::{self, Entity};
use crate::graph::call::*;
use crate::parser::mod_helpers as helpers;
use crate::deep::{a::b, c::{d, e}};
";
        let tree = parse_rust(source);
        let mut deps = Vec::new();
        extract_imports(&tree, source, "lib.rs", &mut deps);
        let mut targets: Vec<&str> = deps.iter().map(|d| d.target.as_str()).collect();
        targets.sort();

        for expected in [
            "std::collections::HashMap",
            "crate::parser::python",
            "crate::parser::rust_lang",
            "crate::models::Entity",
            "crate::graph::call",
            "crate::parser::mod_helpers",
            "crate::deep::a::b",
            "crate::deep::c::d",
            "crate::deep::c::e",
        ] {
            assert!(
                targets.contains(&expected),
                "{expected} is missing from {targets:?}"
            );
        }
        // `use a::b as c` depends on `a::b`; the local alias names nothing.
        assert!(
            !targets.contains(&"helpers"),
            "an alias is not a path: {targets:?}"
        );
    }

    #[test]
    fn an_import_written_for_the_test_build_is_not_a_dependency_of_the_file() {
        // `use super::*;` is the first line of nearly every Rust unit-test
        // module, and it points at the file's own parent. Counted as a real
        // edge it closes a cycle with the parent's `pub use child::Item;` —
        // which is how a crate with no cycle at all gets told it has one.
        let source = "\
use crate::config::Config;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixture;

    #[test]
    fn t() {}
}
";
        let tree = parse_rust(source);
        let mut deps = Vec::new();
        extract_imports(&tree, source, "key_generation.rs", &mut deps);
        let targets: Vec<&str> = deps.iter().map(|d| d.target.as_str()).collect();

        assert_eq!(
            targets,
            vec!["crate::config::Config"],
            "only the production import is a dependency: {targets:?}"
        );
    }

    #[test]
    fn a_rust_name_is_a_name_only_if_rust_would_accept_it() {
        // This gate decides what is recorded as a variable at all. Open it and
        // punctuation and whole expressions become variables; close it and
        // real names stop being recorded.
        for good in ["x", "_private", "snake_case", "CamelCase", "a1", "_"] {
            assert!(is_rust_identifier(good), "{good} is a name Rust accepts");
        }
        for bad in ["", "1x", "3", "a-b", "a::b", "a.b", "&x", "vec![]"] {
            assert!(!is_rust_identifier(bad), "{bad} is not a name");
        }
    }

    #[test]
    fn a_string_gives_up_its_delimiters_however_rust_writes_them() {
        // A regex or a state key is read straight out of the source, and Rust
        // has raw and byte strings on top of the plain one. Left
        // half-stripped, the same pattern reads as two different ones.
        assert_eq!(strip_rust_string_delimiters("\"a+b\""), "a+b");
        assert_eq!(strip_rust_string_delimiters("r\"a+b\""), "a+b");
        assert_eq!(strip_rust_string_delimiters("r#\"a+b\"#"), "a+b");
        assert_eq!(strip_rust_string_delimiters("br\"a+b\""), "a+b");
        // Not a literal at all: handed back whole.
        assert_eq!(strip_rust_string_delimiters("pattern"), "pattern");
        assert_eq!(strip_rust_string_delimiters("a"), "a");
    }

    #[test]
    fn an_argument_reports_the_variables_it_touches_not_the_paths_it_names() {
        // What a complex argument TOUCHES is the edge taint-following walks.
        // Three things in a Rust expression are not data: the function being
        // called, the field at the end of a dotted path, and the last segment
        // of a `::` path. Reporting any of them invents a variable; dropping
        // the object loses the real one.
        let source = "\
fn caller(user: User, rows: Vec<u8>) {
    sink(build(user.name, rows[0], Config::DEFAULT));
}
";
        let bf = rust_features_of(source, "caller");
        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("the sink call");
        let mut touched = sink.positional_contained[0].clone();
        touched.sort();
        assert_eq!(
            touched,
            vec!["Config".to_string(), "rows".to_string(), "user".to_string()],
            "the roots — not `build`, not `name`, not `DEFAULT`: {:?}",
            sink.positional_contained,
        );
        // The rule is the same in every language muundo reads: a dotted or
        // scoped path contributes its ROOT. `Config::DEFAULT` names the type,
        // which is what a reader follows; the constant at the end is not
        // something a value flows out of.
    }

    #[test]
    fn a_macro_call_reports_the_variables_it_was_handed() {
        // A macro is where a value most often leaves a Rust function —
        // `println!`, `format!`, `tracing::info!`. The macro body is a token
        // tree, not an argument list, so the variables inside it have to be
        // collected by hand; miss them and every logged value falls off the
        // graph.
        let source = "\
fn log_it(user: String, id: usize) {
    println!(\"{} {}\", user, id);
}
";
        let bf = rust_features_of(source, "log_it");
        let flow = bf
            .argument_flows
            .iter()
            .find(|f| f.callee.contains("println"))
            .unwrap_or_else(|| panic!("no macro flow: {:?}", bf.argument_flows));
        assert_eq!(flow.line, 2);
        let mut touched = flow.positional_contained[0].clone();
        touched.sort();
        assert_eq!(
            touched,
            vec!["id".to_string(), "user".to_string()],
            "both variables the macro was handed: {:?}",
            flow.positional_contained,
        );
    }

    #[test]
    fn a_module_constant_is_read_where_it_is_read_and_nowhere_else() {
        // §M7 for Rust: a `const` or `static` at module level, and the lines
        // that read it. A function or another constant that merely CARRIES the
        // same name declares; it does not read. Counting a declaration puts
        // the chain on a line where nothing happens.
        let source = "\
const LIMIT: usize = 3;
static NAME: &str = \"x\";

fn reads() -> usize {
    LIMIT + 1
}

fn shadows() -> usize {
    let LIMIT = 9;
    LIMIT
}

fn uses_field(cfg: Config) -> usize {
    cfg.LIMIT
}
";
        let tree = parse_rust(source);
        let mut chains = Vec::new();
        extract_module_chains(&tree, source, &mut chains);

        let limit = chains
            .iter()
            .find(|c| c.variable == "LIMIT")
            .expect("the constant");
        assert_eq!(limit.def_line, 1);
        assert!(
            limit.use_lines.contains(&5),
            "the function that reads it: {chains:?}",
        );
        assert!(
            !limit.use_lines.contains(&14),
            "`cfg.LIMIT` is a field of cfg, not the constant: {chains:?}",
        );

        // A constant nobody reads still gets a chain — with no uses. That IS
        // the answer "written, never read".
        let name = chains
            .iter()
            .find(|c| c.variable == "NAME")
            .expect("the static");
        assert_eq!(name.def_line, 2);
        assert!(name.use_lines.is_empty(), "{chains:?}");
    }

    #[test]
    fn request_state_needs_both_halves_of_the_extensions_idiom() {
        // Axum and actix carry per-request state in `extensions`. Both halves
        // of the idiom have to be there: a bare `insert(` is what every map in
        // the language does, and a bare `get` likewise. Accepting either alone
        // turns ordinary collection code into a request-state finding, and a
        // report full of those is a report nobody reads.
        let source = "\
fn middleware(req: &mut Request) {
    req.extensions_mut().insert(TenantId(7));
    let mut cache = HashMap::new();
    cache.insert(\"k\", 1);
}

fn handler(req: &Request) {
    let tenant = req.extensions().get::<TenantId>();
    let other = cache.get(\"k\");
    let _ = (tenant, other);
}
";
        let tree = parse_rust(source);
        let mut points = Vec::new();
        extract_state_flow(&tree, source, "h.rs", &mut points);

        let seen: Vec<(String, u32)> = points
            .iter()
            .map(|p| (p.type_name.clone(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![("TenantId".to_string(), 2), ("TenantId".to_string(), 8)],
            "the two real ones, on their own lines, and nothing from the maps: {points:?}",
        );
        assert!(matches!(points[0].flow_type, StateFlowType::Inject));
        assert!(matches!(points[1].flow_type, StateFlowType::Extract));
        assert!(
            points[0].enclosing_function.contains("middleware"),
            "{}",
            points[0].enclosing_function,
        );
    }

    #[test]
    fn a_pyo3_bridge_is_found_under_the_name_python_actually_sees() {
        // This is how muundo follows a call from Python into Rust. The Rust
        // name and the Python name are NOT the same thing: `#[pyclass(name =
        // "Chunk")]` and `#[pyo3(name = "to_dict")]` rename them at the
        // boundary. Report the Rust name and the edge never joins up — the
        // Python side calls something that, as far as the graph knows, does
        // not exist.
        let source = "\
use pyo3::prelude::*;

#[pyclass(name = \"Chunk\")]
pub struct RustChunk {
    size: usize,
}

#[pymethods]
impl RustChunk {
    #[pyo3(name = \"to_dict\")]
    fn as_dict(&self) -> PyResult<()> {
        Ok(())
    }

    fn plain(&self) -> PyResult<()> {
        Ok(())
    }
}

#[pyfunction]
fn compute(x: usize) -> usize {
    x
}

#[pymodule]
fn muundo_native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
";
        let tree = parse_rust(source);
        let mut bridges = Vec::new();
        extract_ffi_bridges(&tree, source, "lib.rs", &mut bridges);

        let find = |t: BridgeType| {
            bridges
                .iter()
                .find(|b| b.bridge_type == t)
                .unwrap_or_else(|| panic!("no {t:?} bridge: {bridges:?}"))
        };

        let class = find(BridgeType::PyClass);
        assert_eq!(
            class.python_name, "Chunk",
            "the name Python sees, not RustChunk"
        );
        assert!(
            class.rust_qualified_name.ends_with("::RustChunk"),
            "and the Rust side keeps its own: {}",
            class.rust_qualified_name,
        );
        assert_eq!(class.line_number, 4, "the line the struct is declared on");

        // Methods come from the `#[pymethods] impl`, each under the name
        // Python calls it by.
        let mut methods: Vec<(&str, &str)> = class
            .methods
            .iter()
            .map(|m| (m.rust_name.as_str(), m.python_name.as_str()))
            .collect();
        methods.sort();
        assert_eq!(
            methods,
            vec![("as_dict", "to_dict"), ("plain", "plain")],
            "renamed where asked, unchanged otherwise: {:?}",
            class.methods,
        );
        assert_eq!(
            class
                .methods
                .iter()
                .find(|m| m.rust_name == "as_dict")
                .unwrap()
                .line_number,
            11,
            "a method carries its own line",
        );

        let func = find(BridgeType::PyFunction);
        assert_eq!(func.python_name, "compute");
        assert_eq!(func.line_number, 21);

        let module = find(BridgeType::PyModule);
        assert_eq!(module.python_name, "muundo_native");
        assert_eq!(module.line_number, 26);
    }

    #[test]
    fn a_renamed_pyo3_symbol_gives_up_exactly_its_new_name() {
        // The rename is read out of the attribute text by hand, so every index
        // in that little parser is a chance to hand back a fragment — and a
        // fragment matches nothing on the Python side.
        assert_eq!(
            extract_pyo3_name_arg("#[pyclass(name = \"Chunk\")]").as_deref(),
            Some("Chunk")
        );
        assert_eq!(
            extract_pyo3_name_arg("#[pyo3(name=\"to_dict\")]").as_deref(),
            Some("to_dict")
        );
        assert_eq!(
            extract_pyo3_name_arg("#[pyclass(module = \"m\", name = \"Deep\")]").as_deref(),
            Some("Deep"),
            "the renamed symbol, not the module it sits in",
        );
        // Nothing to rename: no name at all, or a name with no string.
        assert_eq!(extract_pyo3_name_arg("#[pyclass]"), None);
        assert_eq!(extract_pyo3_name_arg("#[pyclass(name = )]"), None);
    }

    #[test]
    fn actix_and_rocket_route_attributes_mark_http_entry_points() {
        // Route macros are `attribute_item` siblings BEFORE the `function_item`,
        // never inside the function's own byte range — so entry-point
        // classification must happen at extraction, not by scanning the snippet.
        let source = "\
#[get(\"/\")]\n\
pub async fn index() -> String { String::new() }\n\
\n\
#[post(\"/users\", data = \"<u>\")]\n\
fn create(u: String) -> String { u }\n\
\n\
#[actix_web::delete(\"/users/{id}\")]\n\
async fn remove(id: u32) {}\n\
\n\
#[route(\"/multi\", method = \"GET\", method = \"HEAD\")]\n\
async fn multi() {}\n\
\n\
/// A plain helper — not a route.\n\
#[inline]\n\
fn helper() -> u32 { 0 }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "routes.rs", &mut entities);

        for name in ["index", "create", "remove", "multi"] {
            let e = entities.iter().find(|e| e.name == name).unwrap();
            assert_eq!(
                e.entry_point,
                Some(EntryPointKind::HttpRoute),
                "`{name}` carries a route attribute → HttpRoute entry point",
            );
        }
        let helper = entities.iter().find(|e| e.name == "helper").unwrap();
        assert_eq!(
            helper.entry_point, None,
            "a non-route attribute (`#[inline]`) must not mark an entry point",
        );
    }

    #[test]
    fn non_route_verb_lookalike_attributes_do_not_false_positive() {
        // `#[get_context]` shares a prefix with the `get` verb but is a whole
        // different macro; `#[derive(...)]` embeds `Get`-like idents in its args.
        let source = "\
#[get_context]\n\
fn a() {}\n\
\n\
#[derive(Getters)]\n\
struct S;\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "x.rs", &mut entities);
        let a = entities.iter().find(|e| e.name == "a").unwrap();
        assert_eq!(a.entry_point, None, "`get_context` is not an HTTP verb");
    }

    #[test]
    fn test_m8_rust_self_field_tracked() {
        let source = "struct H { user: String }\nimpl H { fn set(&mut self, req: String) { self.user = req; let _ = self.user; } }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "h.rs", &mut entities);
        let f = entities.iter().find(|e| e.name == "set").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "self.user")
            .expect("self.user tracked");
        assert_eq!(chain.def_line, 2);
        assert!(chain.use_lines.contains(&2));
    }

    #[test]
    fn test_enum_variants_with_arity_in_metadata() {
        // Doc comments + a #[error] attr must NOT hide variants, and payload
        // arity (unit / tuple / struct) must be classified.
        let source = "\
#[non_exhaustive]\n\
pub enum ReasoningError {\n\
    /// contradiction\n\
    Contradiction,\n\
    Ambiguous(Vec<PartialScene>),\n\
    Boxed { id: u32 },\n\
}\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "e.rs", &mut entities);
        let e = entities
            .iter()
            .find(|e| e.name == "ReasoningError")
            .unwrap();
        let variants = e.metadata.get("variants").unwrap().as_array().unwrap();
        let by_name: std::collections::HashMap<&str, &str> = variants
            .iter()
            .map(|v| {
                (
                    v.get("name").unwrap().as_str().unwrap(),
                    v.get("arity").unwrap().as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(by_name.get("Contradiction"), Some(&"unit"));
        assert_eq!(by_name.get("Ambiguous"), Some(&"tuple"));
        assert_eq!(by_name.get("Boxed"), Some(&"struct"));
    }

    #[test]
    fn test_struct_named_fields_in_metadata() {
        let source = "pub struct Object { pub id: u32, pub label: Option<String> }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "o.rs", &mut entities);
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
        assert_eq!(fields, vec!["id", "label"]);
    }

    #[test]
    fn test_tuple_struct_has_no_fields_metadata() {
        let source = "pub struct Wrapper(u32, String);\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "w.rs", &mut entities);
        let e = entities.iter().find(|e| e.name == "Wrapper").unwrap();
        assert!(!e.metadata.contains_key("fields"));
    }

    #[test]
    fn test_m5_rust_returns_arg_explicit_return() {
        let source = "fn id(x: u32) -> u32 { return x; }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "id.rs", &mut entities);
        let f = entities.iter().find(|e| e.name == "id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn test_m5_rust_returns_both_alternate_params() {
        // An explicit `return b` on one branch and the trailing-expression `a`
        // on the fall-through — both directly-returned params are recorded.
        let source = "fn pick(a: u32, b: u32) -> u32 { if a > 0 { return b; } a }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "pick.rs", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(
            f.returns_args,
            vec![0, 1],
            "explicit return + trailing expr both recorded, sorted"
        );
    }

    #[test]
    fn test_m5_rust_returns_arg_trailing_expression() {
        // Rust idiomatic: bare `x` at end of block IS the return value.
        let source = "fn pass(a: u32, b: u32) -> u32 { b }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "p.rs", &mut entities);
        let f = entities.iter().find(|e| e.name == "pass").unwrap();
        assert_eq!(f.returns_args, vec![1]);
    }

    #[test]
    fn test_m5_rust_no_returns_arg_when_transformed() {
        let source = "fn up(x: String) -> String { x.to_uppercase() }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "u.rs", &mut entities);
        let f = entities.iter().find(|e| e.name == "up").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn test_m5_rust_returns_arg_skips_self() {
        let source = "impl Foo { fn m(&self, x: u32) -> u32 { x } }\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "f.rs", &mut entities);
        let f = entities.iter().find(|e| e.name == "m").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn test_entity_end_line_and_snippet_populated() {
        let source = "pub fn foo() -> i32 {\n    let x = 1;\n    x + 2\n}\n";
        let tree = parse_rust(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "sample.rs", &mut entities);
        let foo = entities
            .iter()
            .find(|e| e.name == "foo")
            .expect("foo entity");
        assert_eq!(foo.line_number, 1);
        assert_eq!(foo.end_line, Some(4), "end_line should span function body");
        let snippet = foo.source_snippet.as_ref().expect("snippet populated");
        assert!(snippet.contains("pub fn foo"));
        assert!(snippet.contains("x + 2"));
    }

    // -----------------------------------------------------------------------
    // FFI Bridge Extraction Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_pymodule() {
        let source = r#"
#[pymodule]
fn acme_rag(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyChunk>()?;
    Ok(())
}
"#;
        let tree = parse_rust(source);
        let mut bridges = Vec::new();
        extract_ffi_bridges(&tree, source, "lib.rs", &mut bridges);

        assert!(
            !bridges.is_empty(),
            "Should find at least the pymodule bridge"
        );
        let module_bridge = bridges
            .iter()
            .find(|b| b.bridge_type == BridgeType::PyModule);
        assert!(module_bridge.is_some(), "Should find a PyModule bridge");
        let mb = module_bridge.unwrap();
        assert_eq!(mb.python_name, "acme_rag");
        assert_eq!(mb.python_module, "acme_rag");
    }

    #[test]
    fn test_extract_pyclass_with_name() {
        let source = r#"
#[pymodule]
fn mymod(_py: Python, _m: &PyModule) -> PyResult<()> { Ok(()) }

#[pyclass(name = "Chunk")]
pub struct PyChunk {
    pub text: String,
}
"#;
        let tree = parse_rust(source);
        let mut bridges = Vec::new();
        extract_ffi_bridges(&tree, source, "lib.rs", &mut bridges);

        let class_bridge = bridges
            .iter()
            .find(|b| b.bridge_type == BridgeType::PyClass);
        assert!(class_bridge.is_some(), "Should find a PyClass bridge");
        let cb = class_bridge.unwrap();
        assert_eq!(cb.python_name, "Chunk");
        assert!(cb.rust_qualified_name.contains("PyChunk"));
        assert_eq!(cb.python_module, "mymod");
    }

    #[test]
    fn test_extract_pyclass_without_name() {
        let source = r#"
#[pyclass]
pub struct SearchResult {
    pub id: String,
}
"#;
        let tree = parse_rust(source);
        let mut bridges = Vec::new();
        extract_ffi_bridges(&tree, source, "lib.rs", &mut bridges);

        let class_bridge = bridges
            .iter()
            .find(|b| b.bridge_type == BridgeType::PyClass);
        assert!(class_bridge.is_some(), "Should find a PyClass bridge");
        let cb = class_bridge.unwrap();
        // Without name = "...", python_name should be the Rust struct name
        assert_eq!(cb.python_name, "SearchResult");
    }

    #[test]
    fn test_extract_pyfunction() {
        let source = r#"
#[pymodule]
fn mymod(_py: Python, _m: &PyModule) -> PyResult<()> { Ok(()) }

#[pyfunction]
fn compute_similarity(a: Vec<f32>, b: Vec<f32>) -> f32 {
    0.0
}
"#;
        let tree = parse_rust(source);
        let mut bridges = Vec::new();
        extract_ffi_bridges(&tree, source, "lib.rs", &mut bridges);

        let fn_bridge = bridges
            .iter()
            .find(|b| b.bridge_type == BridgeType::PyFunction);
        assert!(fn_bridge.is_some(), "Should find a PyFunction bridge");
        let fb = fn_bridge.unwrap();
        assert_eq!(fb.python_name, "compute_similarity");
        assert_eq!(fb.python_module, "mymod");
    }

    #[test]
    fn test_extract_pymethods() {
        let source = r#"
#[pymodule]
fn mymod(_py: Python, _m: &PyModule) -> PyResult<()> { Ok(()) }

#[pyclass(name = "Chunker")]
pub struct PyChunker {
    strategy: String,
}

#[pymethods]
impl PyChunker {
    #[new]
    fn new(strategy: String) -> Self {
        PyChunker { strategy }
    }

    fn chunk(&self, text: &str) -> Vec<String> {
        vec![]
    }

    #[pyo3(name = "chunk_batch")]
    fn chunk_many(&self, texts: Vec<String>) -> Vec<Vec<String>> {
        vec![]
    }
}
"#;
        let tree = parse_rust(source);
        let mut bridges = Vec::new();
        extract_ffi_bridges(&tree, source, "lib.rs", &mut bridges);

        let class_bridge = bridges
            .iter()
            .find(|b| b.bridge_type == BridgeType::PyClass)
            .unwrap();
        assert_eq!(class_bridge.python_name, "Chunker");
        assert!(
            !class_bridge.methods.is_empty(),
            "Should have methods attached"
        );

        let methods = &class_bridge.methods;
        // Should have new, chunk, chunk_many
        let chunk_method = methods.iter().find(|m| m.rust_name == "chunk");
        assert!(chunk_method.is_some());
        assert_eq!(chunk_method.unwrap().python_name, "chunk");

        let renamed_method = methods.iter().find(|m| m.rust_name == "chunk_many");
        assert!(renamed_method.is_some());
        assert_eq!(renamed_method.unwrap().python_name, "chunk_batch");
    }

    // -----------------------------------------------------------------------
    // State-Flow Extraction Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_state_inject() {
        let source = r#"
async fn auth_middleware(mut req: Request) -> Result<Request> {
    let tenant = TenantContext { id: tenant_id };
    req.extensions_mut().insert(tenant);
    Ok(req)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let injects: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Inject)
            .collect();
        assert!(!injects.is_empty(), "Should find state injection");
    }

    #[test]
    fn test_extract_state_extract_turbofish() {
        let source = r#"
async fn handler(req: Request) -> Response {
    let tenant = req.extensions().get::<TenantContext>().unwrap();
    Response::ok()
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "routes.rs", &mut sfps);

        let extracts: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Extract)
            .collect();
        assert!(!extracts.is_empty(), "Should find state extraction");
        assert_eq!(extracts[0].type_name, "TenantContext");
    }

    #[test]
    fn test_extract_header_read() {
        let source = r#"
async fn auth_middleware(req: Request) -> Result<Request> {
    let tenant_id = req.headers().get("X-Tenant-ID").unwrap();
    Ok(req)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let headers: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::HeaderRead)
            .collect();
        assert!(!headers.is_empty(), "Should find header read");
        assert_eq!(headers[0].type_name, "X-Tenant-ID");
    }

    // -----------------------------------------------------------------------
    // Helper Function Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_pyo3_name_arg() {
        assert_eq!(
            extract_pyo3_name_arg(r#"#[pyclass(name = "Chunk")]"#),
            Some("Chunk".to_string())
        );
        assert_eq!(
            extract_pyo3_name_arg(r#"#[pyo3(name = "chunk_batch")]"#),
            Some("chunk_batch".to_string())
        );
        assert_eq!(extract_pyo3_name_arg(r#"#[pyclass]"#), None);
    }

    #[test]
    fn test_extract_turbofish_type() {
        assert_eq!(
            extract_turbofish_type("req.extensions().get::<TenantContext>()"),
            Some("TenantContext".to_string())
        );
        assert_eq!(
            extract_turbofish_type("req.extensions().get::<Arc<Mutex<State>>>()"),
            Some("Arc<Mutex<State>>".to_string())
        );
        assert_eq!(extract_turbofish_type("something_else()"), None);
    }

    // -----------------------------------------------------------------------
    // Variable-Name Inject Resolution Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_variable_type_annotation() {
        // `let ctx: TenantContext = ...` should resolve to "TenantContext"
        let source = r#"
async fn middleware(mut req: Request) -> Result<Request> {
    let ctx: TenantContext = create_context();
    req.extensions_mut().insert(ctx);
    Ok(req)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let injects: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Inject)
            .collect();
        assert!(!injects.is_empty(), "Should find inject");
        assert_eq!(
            injects[0].type_name, "TenantContext",
            "Should resolve variable type from annotation, got: {}",
            injects[0].type_name
        );
    }

    #[test]
    fn test_resolve_variable_struct_literal() {
        // `let ctx = TenantContext { id: ... }` should resolve to "TenantContext"
        let source = r#"
async fn middleware(mut req: Request) -> Result<Request> {
    let ctx = TenantContext { id: tenant_id };
    req.extensions_mut().insert(ctx);
    Ok(req)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let injects: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Inject)
            .collect();
        assert!(!injects.is_empty(), "Should find inject");
        assert_eq!(
            injects[0].type_name, "TenantContext",
            "Should resolve variable type from struct literal, got: {}",
            injects[0].type_name
        );
    }

    #[test]
    fn test_resolve_variable_constructor() {
        // `let ctx = TenantContext::new(...)` should resolve to "TenantContext"
        let source = r#"
async fn middleware(mut req: Request) -> Result<Request> {
    let ctx = TenantContext::new(tenant_id);
    req.extensions_mut().insert(ctx);
    Ok(req)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let injects: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Inject)
            .collect();
        assert!(!injects.is_empty(), "Should find inject");
        assert_eq!(
            injects[0].type_name, "TenantContext",
            "Should resolve variable type from constructor, got: {}",
            injects[0].type_name
        );
    }

    // -----------------------------------------------------------------------
    // Typed Extractor Detection Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_typed_extractor_extension() {
        let source = r#"
async fn get_documents(
    Extension(tenant): Extension<AuthenticatedTenant>,
) -> impl IntoResponse {
    todo!()
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "routes.rs", &mut sfps);

        let extracts: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Extract)
            .collect();
        assert!(
            !extracts.is_empty(),
            "Should detect Extension<T> as StateExtract"
        );
        assert_eq!(extracts[0].type_name, "AuthenticatedTenant");
        assert!(extracts[0].enclosing_function.contains("get_documents"));
    }

    #[test]
    fn test_extract_typed_extractor_state() {
        let source = r#"
async fn handler(State(pool): State<DatabasePool>) -> Response {
    Response::ok()
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "routes.rs", &mut sfps);

        let extracts: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Extract)
            .collect();
        assert!(
            !extracts.is_empty(),
            "Should detect State<T> as StateExtract"
        );
        assert_eq!(extracts[0].type_name, "DatabasePool");
    }

    #[test]
    fn test_extract_typed_extractor_multiple() {
        let source = r#"
async fn handler(
    Extension(tenant): Extension<AuthenticatedTenant>,
    State(db): State<DatabasePool>,
    scope: Extension<TenantScope>,
) -> impl IntoResponse {
    todo!()
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "routes.rs", &mut sfps);

        let extracts: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Extract)
            .collect();
        assert_eq!(
            extracts.len(),
            3,
            "Should detect all 3 typed extractors, got: {:?}",
            extracts.iter().map(|e| &e.type_name).collect::<Vec<_>>()
        );

        let types: Vec<&str> = extracts.iter().map(|e| e.type_name.as_str()).collect();
        assert!(types.contains(&"AuthenticatedTenant"));
        assert!(types.contains(&"DatabasePool"));
        assert!(types.contains(&"TenantScope"));
    }

    #[test]
    fn test_extract_typed_extractor_qualified_path() {
        // axum::extract::Extension<T> should also work
        let source = r#"
async fn handler(tenant: axum::extract::Extension<TenantScope>) -> Response {
    Response::ok()
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "routes.rs", &mut sfps);

        let extracts: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Extract)
            .collect();
        assert!(
            !extracts.is_empty(),
            "Should detect qualified extractor path"
        );
        assert_eq!(extracts[0].type_name, "TenantScope");
    }

    #[test]
    fn test_no_false_extract_for_normal_params() {
        // Vec<String> or Request should NOT be detected as extractors
        let source = r#"
async fn handler(req: Request, items: Vec<String>) -> Response {
    Response::ok()
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "routes.rs", &mut sfps);

        let extracts: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Extract)
            .collect();
        assert!(
            extracts.is_empty(),
            "Should NOT detect Vec<String> or Request as extractors"
        );
    }

    #[test]
    fn test_extract_extractor_inner_type_helper() {
        assert_eq!(
            extract_extractor_inner_type("Extension<AuthenticatedTenant>", "Extension"),
            Some("AuthenticatedTenant".to_string())
        );
        assert_eq!(
            extract_extractor_inner_type("State<Arc<DatabasePool>>", "State"),
            Some("Arc<DatabasePool>".to_string())
        );
        assert_eq!(
            extract_extractor_inner_type("axum::extract::Extension<TenantScope>", "Extension"),
            Some("TenantScope".to_string())
        );
        assert_eq!(
            extract_extractor_inner_type("Vec<String>", "Extension"),
            None
        );
        assert_eq!(extract_extractor_inner_type("Request", "Extension"), None);
    }

    // -----------------------------------------------------------------------
    // Router with_state / from_fn_with_state Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_with_state_struct_literal() {
        let source = r#"
fn build_router() -> Router {
    let state = AppState { db: pool, config: cfg };
    Router::new()
        .route("/health", get(health))
        .with_state(state)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let injects: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Inject)
            .collect();
        assert!(!injects.is_empty(), "Should detect .with_state() as inject");
        assert_eq!(
            injects[0].type_name, "AppState",
            "Should resolve state variable to AppState, got: {}",
            injects[0].type_name
        );
    }

    #[test]
    fn test_extract_from_fn_with_state() {
        let source = r#"
fn build_router() -> Router {
    let state = AppState { db: pool };
    Router::new()
        .layer(middleware::from_fn_with_state(state.clone(), require_api_key))
        .with_state(state)
}
"#;
        let tree = parse_rust(source);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, source, "main.rs", &mut sfps);

        let injects: Vec<_> = sfps
            .iter()
            .filter(|s| s.flow_type == StateFlowType::Inject)
            .collect();
        // Should find both from_fn_with_state and with_state
        assert!(
            injects.len() >= 2,
            "Should detect both from_fn_with_state and with_state, got {}",
            injects.len()
        );
    }

    // -----------------------------------------------------------------------
    // body_features (Tranche D)
    // -----------------------------------------------------------------------

    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse_rust(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "f.rs", &mut entities);
        entities
            .into_iter()
            .find(|e| e.name == name)
            .and_then(|e| e.body_features)
            .unwrap_or_else(|| panic!("no body_features for {name}"))
    }

    #[test]
    fn rust_body_features_loop_spans_parallel_with_count() {
        let src = "fn f(xs: &[i32]) -> i32 {\n    let mut sum = 0;\n    for v in xs {\n        sum += v;\n    }\n    while sum < 100 {\n        sum += 1;\n    }\n    sum\n}\n";
        let bf = body_of(src, "f");
        assert_eq!(bf.loop_count, 2);
        assert_eq!(bf.loop_spans.len(), 2);
        // `for v in xs {` at line 3, body ends line 5.
        assert_eq!(bf.loop_spans[0].start_line, 3);
        assert_eq!(bf.loop_spans[0].end_line, 5);
        // `while sum < 100 {` at line 6, body ends line 8.
        assert_eq!(bf.loop_spans[1].start_line, 6);
        assert_eq!(bf.loop_spans[1].end_line, 8);
        assert!(!bf.is_async);
    }

    #[test]
    fn rust_body_features_is_async_fn() {
        let src = "async fn fetch_all(urls: Vec<String>) -> Vec<String> {\n    let mut out = Vec::new();\n    for u in urls {\n        let r = fetch(u).await;\n        out.push(r);\n    }\n    out\n}\n\nfn fetch(_u: String) -> String { String::new() }\n";
        let bf_async = body_of(src, "fetch_all");
        assert!(bf_async.is_async);
        let bf_sync = body_of(src, "fetch");
        assert!(!bf_sync.is_async);
    }

    #[test]
    fn rust_body_features_counts_all_loop_forms() {
        let src = r#"
fn loops(xs: &[i32]) -> i32 {
    let mut sum = 0;
    for v in xs { sum += v; }
    while sum < 100 { sum += 1; }
    loop { if sum > 200 { break; } sum += 1; }
    sum
}
"#;
        let bf = body_of(src, "loops");
        assert_eq!(bf.loop_count, 3, "for + while + loop");
    }

    #[test]
    fn rust_body_features_numeric_comparison_present() {
        let src = r#"
fn guarded(p2c: u32) -> bool {
    if p2c > 100000 { return false; }
    true
}
"#;
        let bf = body_of(src, "guarded");
        assert!(
            bf.numeric_comparisons >= 1,
            "expected ident<num comparison, got {:?}",
            bf
        );
    }

    #[test]
    fn rust_body_features_no_comparison_when_unguarded() {
        let src = r#"
fn decrypt(p2c: u32) -> u32 {
    derive(p2c)
}
"#;
        let bf = body_of(src, "decrypt");
        assert_eq!(bf.numeric_comparisons, 0);
        assert_eq!(bf.loop_count, 0);
    }

    #[test]
    fn rust_body_features_recursive_self_call() {
        let src = r#"
fn walk(n: u32) -> u32 {
    if n == 0 { return 0; }
    walk(n - 1) + 1
}
"#;
        let bf = body_of(src, "walk");
        assert!(bf.recursive, "expected recursive=true, got {:?}", bf);
    }

    #[test]
    fn rust_body_features_non_recursive() {
        let src = r#"fn add(a: i32, b: i32) -> i32 { a + b }"#;
        let bf = body_of(src, "add");
        assert!(!bf.recursive);
    }

    #[test]
    fn rust_body_features_regex_new_captured() {
        let src = r#"
use regex::Regex;
fn build() {
    let _re = Regex::new("^[a-z]+$").unwrap();
}
"#;
        let bf = body_of(src, "build");
        assert_eq!(bf.regex_literals.len(), 1);
        let lit = &bf.regex_literals[0];
        assert_eq!(lit.pattern, "^[a-z]+$");
        assert!(matches!(lit.origin, RegexOrigin::CompileCall));
    }

    #[test]
    fn rust_body_features_raw_string_regex_captured() {
        let src = r#"
use regex::Regex;
fn raw() {
    let _ = Regex::new(r"(?P<n>\d+)").unwrap();
}
"#;
        let bf = body_of(src, "raw");
        assert_eq!(bf.regex_literals.len(), 1);
        assert_eq!(bf.regex_literals[0].pattern, "(?P<n>\\d+)");
    }

    #[test]
    fn rust_body_features_method_in_impl_populated() {
        let src = r#"
struct V;
impl V {
    fn derive(&self, n: u32) -> u32 {
        if n > 100 { return 0; }
        n
    }
}
"#;
        let tree = parse_rust(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "v.rs", &mut entities);
        let method = entities
            .iter()
            .find(|e| e.name == "derive")
            .expect("derive");
        let bf = method
            .body_features
            .as_ref()
            .expect("body_features on method");
        assert_eq!(bf.numeric_comparisons, 1);
    }

    #[test]
    fn rust_body_features_struct_stays_none() {
        let src = r#"struct T { n: u32 }"#;
        let tree = parse_rust(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "t.rs", &mut entities);
        let t = entities.iter().find(|e| e.name == "T").unwrap();
        assert!(t.body_features.is_none());
    }
}
