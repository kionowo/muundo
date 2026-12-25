//! C++-specific tree-sitter extraction.
//!
//! Minimal extractor mirroring `javascript.rs`. Extracts function definitions,
//! class/struct/namespace declarations, #include directives, and
//! call_expression edges. State-flow / FFI extraction is out of scope.

use super::c_lang::{
    extract_c_family_body_features, extract_c_family_parameters, extract_c_family_returns_args,
    insert_non_empty,
};
use super::{find_enclosing_scope, node_text, qualified_name, walk_tree};
use crate::models::{
    CallEdge, Dependency, DependencyStrength, DependencyType, Entity, EntityKind, Visibility,
};
use crate::parser::parents::Up;

// Scope-qualifying ancestors: class/struct/namespace AND enclosing functions
// (nested/lambda bodies), so homonymous nested functions stay distinct.
// `union_specifier` belongs here too: a union is a type, so a member defined
// inside one must carry it in its identity scope (and stay distinct from a
// same-named member elsewhere).
//
// This list and `metrics::cyclomatic`'s scope chain MUST denote the same set —
// entity keys and metric keys are both built from it, and a drift makes the
// metrics-by-entity join silently miss. That is enforced by the test
// `cyclomatic_scope_chain_equals_the_parser_scope_kinds`, not by this comment.
pub(crate) const SCOPE_KINDS: &[&str] = &[
    "class_specifier",
    "struct_specifier",
    "union_specifier",
    "namespace_definition",
    "function_definition",
];

/// What a C++ closure is written as: the lambda `[…](…) { … }`, an entity
/// of its own, `leveldb::DBImpl::Get::<closure#1>`.
const CLOSURE_KINDS: &[(&str, &str)] = &[("lambda_expression", "closure")];

/// The bodies a lambda written inside is a method of; a lambda in an
/// out-of-line method is made one once the tree says its definer is
/// (`resolve_cpp_method_ownership`).
const TYPE_BODY_KINDS: &[&str] = &["class_specifier", "struct_specifier", "union_specifier"];

/// The tracker every C++ extraction walk shares: functions named from their
/// declarators, as their entities are, and each lambda named under them, so
/// a call's caller is an entity.
fn cpp_scope_tracker<'s>(source: &'s str, file_path: &'s str) -> crate::parser::ScopeTracker<'s> {
    crate::parser::ScopeTracker::new(
        source,
        file_path,
        &["function_definition"],
        "name",
        SCOPE_KINDS,
    )
    .naming_functions_with(cpp_function_qualified)
    .naming_closures(CLOSURE_KINDS)
}

/// The qualified name of the function defined at `node`, as its entity
/// carries it: the lexical scope joined to the declarator's own `Foo::`, so
/// a call inside an out-of-line method is filed under the method's entity.
fn cpp_function_qualified(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> Option<String> {
    let name = node_text(function_name(node)?, source);
    let scope = combined_scope(
        find_enclosing_scope(node, source, SCOPE_KINDS),
        declarator_qualifier(node, source),
    );
    Some(qualified_name(file_path, scope.as_deref(), name))
}

/// The caller of what is written at `node`: the function or lambda around
/// it, else the file's own code.
fn cpp_caller(
    node: tree_sitter::Node,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> String {
    scopes
        .enclosing_function_qualified(node)
        .unwrap_or_else(|| format!("{file_path}::<module>"))
}

/// Unwrap a declarator chain to the innermost identifier naming what it
/// declares. A `qualified_identifier` yields its unqualified leaf, so
/// `ns::Foo::bar` names `bar`.
fn extract_declarator_name<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    // Iterative unwrap — deeply-nested declarators (`int ****…x`, nested
    // template/pointer declarators) would otherwise recurse and overflow.
    let mut cur = node;
    loop {
        let kind = cur.kind();
        if kind == "identifier" || kind == "field_identifier" || kind == "type_identifier" {
            return Some(cur);
        }
        // AN OPERATOR IS A DECLARATION. `auto operator()(T) -> bool { … }` is how
        // fmt writes a visitor and how any C++ tree writes an iterator, and the
        // node naming it is an `operator_name` — so the unwrap below walked past
        // it and the whole declaration was no entity. 124 of the positions fmt's
        // compiler names as a call target had nothing declared there.
        //
        // The node's own text IS the name: `operator()`, `operator*`,
        // `operator++`. A CONVERSION operator (`operator basic_string_view<Char>()`)
        // is an `operator_cast`, whose text carries its parameter list too, so it
        // is left out rather than given a name with brackets in it.
        if kind == "operator_name" {
            return Some(cur);
        }
        cur = one_wrapper_off(cur)?;
    }
}

/// One layer of a declarator taken off, or `None` at a node that wraps nothing.
///
/// A `qualified_identifier` hands back its unqualified `name`, so `ns::Foo::bar`
/// continues at `bar`.
///
/// A reference holds its declarator without a field name. `Box& self() { … }`
/// is `reference_declarator(function_declarator(…))`; following only the
/// `declarator` field misses this form, including reference-returning operators.
/// Name and qualifier extraction share this traversal so out-of-line methods
/// keep their owner too. Pointer declarators provide the field directly.
fn one_wrapper_off<'a>(cur: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    if cur.kind() == "qualified_identifier" {
        if let Some(name) = cur.child_by_field_name("name") {
            return Some(name);
        }
    }
    if cur.kind() == "reference_declarator" {
        if let Some(inner) = cur.named_child(0) {
            return Some(inner);
        }
    }
    cur.child_by_field_name("declarator")
}

/// The node naming a C++ function definition: the bare leaf of its
/// declarator, without any `Foo::` qualifier.
fn function_name<'a>(func_def: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let declarator = func_def.child_by_field_name("declarator")?;
    extract_declarator_name(declarator)
}

/// The qualifier written ON a function definition's declarator itself —
/// `void ns::Foo::bar() {}` → `Some("ns::Foo")` — or `None` when the declarator
/// carries no `qualified_identifier`. [`extract_declarator_name`] deliberately
/// unwraps to the bare leaf name, so this recovers the ownership that unwrap
/// drops.
///
/// READ OFF THE NODES, not off the text. The grammar nests a qualified name to
/// the right — `qualified_identifier(scope: ns, name: qualified_identifier(scope:
/// Foo, name: bar))` — so the qualifier is every `scope` down the nest, in order.
/// This used to be the full text with the leaf name stripped off its end and the
/// `::` trimmed. NO input was found where the two disagree on real C++ — the leaf
/// is at the end, so stripping it is sound — and the reason to prefer this one is
/// not a bug: it is three string operations to recover something the tree already
/// holds, and the audit in `docs/DESIGN-DECISIONS.md` is about that habit.
fn declarator_qualifier(func_def: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = func_def.child_by_field_name("declarator")?;
    while at.kind() != "qualified_identifier" {
        at = one_wrapper_off(at)?;
    }
    // `::bar` names the global scope and carries no `scope` at all, which is a
    // qualified name with no qualifier.
    let mut path: Vec<&str> = Vec::new();
    while at.kind() == "qualified_identifier" {
        if let Some(scope) = at.child_by_field_name("scope") {
            // `SnappyScatteredWriter<Allocator>::Append` is a member of the
            // class `SnappyScatteredWriter`: the arguments name no scope.
            let named = match scope.kind() {
                "template_type" => scope.child_by_field_name("name").unwrap_or(scope),
                _ => scope,
            };
            path.push(node_text(named, source));
        }
        at = at.child_by_field_name("name")?;
    }
    (!path.is_empty()).then(|| path.join("::"))
}

/// Combine the LEXICAL enclosing scope with the declarator qualifier so an
/// out-of-line member is filed under its owning type:
/// `namespace ns { void Foo::bar(){} }` → `Some("ns::Foo")`.
fn combined_scope(lexical: Option<String>, qualifier: Option<String>) -> Option<String> {
    match (lexical, qualifier) {
        (Some(l), Some(q)) => Some(format!("{l}::{q}")),
        (l, q) => l.or(q),
    }
}

/// Lexical ancestors that OWN a function, making it a method. Deliberately
/// narrower than [`SCOPE_KINDS`]: a namespace QUALIFIES a name (identity) but
/// does not own it, so `namespace ns { void helper() {} }` is a free function.
const TYPE_OWNER_KINDS: &[&str] = &["class_specifier", "struct_specifier", "union_specifier"];

/// What a `::`-qualified path names, once resolved against the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum CppScopeKind {
    /// A class / struct / union — it OWNS its members (`Foo::bar` is a method).
    Type,
    /// A namespace — it QUALIFIES without owning (`ns::helper` is a free function).
    Namespace,
}

/// Every inline namespace of one C++ file, by the path a call writes it at:
/// `api::v1`, with any inline namespace around it left out.
pub(crate) fn collect_cpp_inline_namespaces(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    walk_tree(tree.root_node(), &mut |n| {
        if !crate::parser::an_inline_namespace(n) {
            return;
        }
        let Some(name_node) = n.child_by_field_name("name") else {
            return;
        };
        let mut path = crate::parser::c_cpp_enclosing_scope(n, source);
        path.push(node_text(name_node, source).to_string());
        out.push(path.join("::"));
    });
    out
}

/// Where each inline namespace of one C++ file is written: `(path, first
/// line, last line)`, the path as [`collect_cpp_inline_namespaces`] gives
/// it. What tells the members of `api::v1` from the rest of `api`, whose
/// scope both are declared in.
pub(crate) fn collect_cpp_inline_spans(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, u32, u32)> {
    let mut out = Vec::new();
    walk_tree(tree.root_node(), &mut |n| {
        if !crate::parser::an_inline_namespace(n) {
            return;
        }
        let Some(name_node) = n.child_by_field_name("name") else {
            return;
        };
        let mut path = crate::parser::c_cpp_enclosing_scope(n, source);
        path.push(node_text(name_node, source).to_string());
        out.push((
            path.join("::"),
            n.start_position().row as u32 + 1,
            n.end_position().row as u32 + 1,
        ));
    });
    out
}

/// Fully-qualified scope declarations in one C++ file: `a::b::C` → Type,
/// `a::b` → Namespace. Fully qualified (not leaf names) so two identically-named
/// leaves under different parents — `net::Buffer` the class vs `io::Buffer` the
/// namespace — never collide.
pub(crate) fn collect_cpp_scope_declarations(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, CppScopeKind)> {
    let mut out = Vec::new();
    walk_tree(tree.root_node(), &mut |n| {
        let kind = match n.kind() {
            "namespace_definition" if crate::parser::an_inline_namespace(n) => return,
            "namespace_definition" => CppScopeKind::Namespace,
            k if TYPE_OWNER_KINDS.contains(&k) => CppScopeKind::Type,
            _ => return,
        };
        let Some(name_node) = n.child_by_field_name("name") else {
            return; // anonymous namespace / unnamed struct — nothing to qualify
        };
        let name = node_text(name_node, source);
        // Prepend the lexical chain so the entry is fully qualified.
        let fq = match find_enclosing_scope(n, source, SCOPE_KINDS) {
            Some(outer) => format!("{outer}::{name}"),
            None => name.to_string(),
        };
        out.push((fq, kind));
    });
    out
}

/// Whether a `function_definition` is owned by a type PURELY on lexical
/// evidence — an enclosing class/struct/union. This is the only judgement a
/// single file can make with certainty.
///
/// A declarator qualifier (`void Foo::bar(){}`) is deliberately NOT decided
/// here. tree-sitter cannot distinguish a type qualifier from a namespace
/// qualifier — it labels the `scope` of a `qualified_identifier`
/// `namespace_identifier` for BOTH `ns::f` and `Foo::f` — and the declaration
/// that would settle it usually lives in a HEADER, i.e. in another file.
/// Guessing from same-file names gets the mirrored cases wrong in one direction
/// or the other, so ownership for qualified definitions is resolved after
/// parsing, across the whole workspace, by
/// [`resolve_cpp_method_ownership`](crate::parser::resolve_cpp_method_ownership).
fn cpp_is_lexically_owned(node: tree_sitter::Node, source: &str) -> bool {
    find_enclosing_scope(node, source, TYPE_OWNER_KINDS).is_some()
}

/// Every `function_definition` carrying a DECLARATOR qualifier, as
/// `(entity qualified_name, lexical scope, qualifier)` — the inputs the
/// workspace-wide ownership pass needs to decide whether the qualifier names a
/// type or a namespace. The `qualified_name` is built exactly as
/// [`extract_entities`] builds it, so the pass can match entities by key.
///
/// Lexically-owned definitions are skipped: their ownership is already certain.
pub(crate) fn qualified_function_sites(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
) -> Vec<(String, Option<String>, String)> {
    let mut out = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_definition" || cpp_is_lexically_owned(node, source) {
            return;
        }
        let Some(qualifier) = declarator_qualifier(node, source) else {
            return;
        };
        let Some(name_node) = function_name(node) else {
            return;
        };
        let name = node_text(name_node, source);
        let lexical = find_enclosing_scope(node, source, SCOPE_KINDS);
        let scope = combined_scope(lexical.clone(), Some(qualifier.clone()));
        out.push((
            qualified_name(file_path, scope.as_deref(), name),
            lexical,
            qualifier,
        ));
    });
    out
}

/// Resolve a declarator qualifier written inside `lexical_scope` against the
/// workspace scope table, mirroring C++'s outward name lookup: try the most
/// nested interpretation first (`a::b::Q`), then progressively shorter
/// enclosing scopes, then `Q` at global scope. Returns `None` when no
/// declaration in the workspace matches — the caller must then stay
/// conservative rather than assume ownership.
pub(crate) fn resolve_cpp_qualifier(
    lexical_scope: Option<&str>,
    qualifier: &str,
    table: &std::collections::HashMap<String, CppScopeKind>,
) -> Option<CppScopeKind> {
    let mut prefix: Vec<&str> = lexical_scope
        .map(|s| s.split("::").filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    loop {
        let candidate = if prefix.is_empty() {
            qualifier.to_string()
        } else {
            format!("{}::{}", prefix.join("::"), qualifier)
        };
        if let Some(k) = table.get(&candidate) {
            return Some(*k);
        }
        // Exhausted the enclosing scopes without a match → unresolved.
        prefix.pop()?;
    }
}

/// Enumerator names for an `enum_specifier`, as JSON objects
/// `{ "name": "...", "arity": "unit" }` (C/C++ enumerators are always unit).
/// Stored in `metadata["variants"]` so a consumer gets the full variant set
/// STRUCTURALLY — never re-parsing a possibly-truncated `source_snippet`.
fn cpp_enum_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b, // enumerator_list
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() != "enumerator" {
            continue;
        }
        if let Some(nn) = child.child_by_field_name("name") {
            out.push(serde_json::json!({
                "name": node_text(nn, source).to_string(),
                "arity": "unit",
            }));
        }
    }
    out
}

/// Innermost `field_identifier` naming a data member, or `None` for a method
/// declaration (a `function_declarator` declarator). Mirrors
/// [`extract_declarator_name`] but skips methods.
fn data_member_name<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    // Iterative unwrap — deeply-nested declarators would otherwise recurse.
    let mut cur = node;
    loop {
        let kind = cur.kind();
        if kind == "field_identifier" {
            return Some(cur);
        }
        if kind == "function_declarator" {
            return None; // method, not a data member
        }
        {
            let inner = cur.child_by_field_name("declarator")?;
            cur = inner
        }
    }
}

/// Map a `access_specifier` node (`public` / `private` / `protected`) to a
/// [`Visibility`]. Returns `None` for an unrecognised specifier so callers
/// keep the current section visibility rather than guessing.
fn access_specifier_visibility(node: tree_sitter::Node, source: &str) -> Option<Visibility> {
    let text = node_text(node, source);
    if text.contains("public") {
        Some(Visibility::Public)
    } else if text.contains("protected") {
        Some(Visibility::Protected)
    } else if text.contains("private") {
        Some(Visibility::Private)
    } else {
        None
    }
}

/// Section-based access for a class/struct/union member. C++ has no per-member
/// visibility modifier: an `access_specifier` (`public:` / `private:` /
/// `protected:`) inside a `field_declaration_list` governs every following
/// sibling until the next specifier. The default section is `private` for a
/// `class_specifier` and `public` for `struct_specifier` / `union_specifier`.
///
/// SECURITY INVARIANT: when the enclosing list can't be identified — a free
/// function, an out-of-line definition (parent is `translation_unit`), or a
/// top-level type — default to `Public`. Never downgrade a genuinely-visible
/// symbol to Private.
fn cpp_member_visibility(member: tree_sitter::Node, source: &str) -> Visibility {
    let list = match member.up() {
        Some(p) if p.kind() == "field_declaration_list" => p,
        _ => return Visibility::Public,
    };
    // Seed from the enclosing aggregate kind; any ambiguity defaults to Public.
    let mut vis = match list.up().map(|p| p.kind()) {
        Some("class_specifier") => Visibility::Private,
        _ => Visibility::Public, // struct_specifier / union_specifier / unknown
    };
    let mut cur = list.walk();
    for child in list.named_children(&mut cur) {
        if child.kind() == "access_specifier" {
            if let Some(v) = access_specifier_visibility(child, source) {
                vis = v;
            }
        }
        if child.id() == member.id() {
            break;
        }
    }
    vis
}

/// Data-member names for a `class_specifier` / `struct_specifier` /
/// `union_specifier`, as JSON strings. A `field_declaration` may carry
/// multiple declarators (`int a, b;`); each declared name is collected.
/// Method declarations are skipped.
///
/// Returns `(all_fields, pub_fields)`: `all_fields` (stored in
/// `metadata["fields"]`) is every data member in declaration order — its
/// content/format is unchanged. `pub_fields` (stored in
/// `metadata["pub_fields"]`) is the PUBLIC subset, computed with the same
/// section-based rule as [`cpp_member_visibility`] (default `private` for a
/// class, `public` for a struct/union; flipped by each `access_specifier`).
fn cpp_struct_fields(
    node: tree_sitter::Node,
    source: &str,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut out = Vec::new();
    let mut pub_out = Vec::new();
    // The body is the `field_declaration_list`.
    let Some(body) = node.child_by_field_name("body") else {
        return (out, pub_out);
    };
    // Default section: class -> private, struct/union -> public.
    let mut current = match node.kind() {
        "class_specifier" => Visibility::Private,
        _ => Visibility::Public,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() == "access_specifier" {
            if let Some(v) = access_specifier_visibility(child, source) {
                current = v;
            }
            continue;
        }
        if child.kind() == "field_declaration" {
            let public = current == Visibility::Public;
            push_cpp_data_members(child, source, public, &mut out, &mut pub_out);
        }
    }
    (out, pub_out)
}

/// Push the data-member names one `field_declaration` declares (`int a, b;`
/// gives two; a method declaration gives none) to `out`, and to `pub_out` too
/// when the declaration sits in a public section.
fn push_cpp_data_members(
    declaration: tree_sitter::Node,
    source: &str,
    public: bool,
    out: &mut Vec<serde_json::Value>,
    pub_out: &mut Vec<serde_json::Value>,
) {
    let mut tc = declaration.walk();
    if !tc.goto_first_child() {
        return;
    }
    loop {
        if tc.field_name() == Some("declarator") {
            if let Some(nn) = data_member_name(tc.node()) {
                let name = serde_json::Value::String(node_text(nn, source).to_string());
                if public {
                    pub_out.push(name.clone());
                }
                out.push(name);
            }
        }
        if !tc.goto_next_sibling() {
            break;
        }
    }
}

/// Every C++ function, method, class, struct, union and enum definition in a
/// file.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut scopes = cpp_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        entity_node(node, source, file_path, entities, scopes);
    });
}

/// Per-node visitor behind the focused extractor — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    let closure =
        crate::parser::closure_entity(node, (source, file_path), scopes, TYPE_BODY_KINDS, || {
            extract_c_family_parameters(node, source)
        });
    if let Some(closure) = closure {
        entities.push(closure);
        return;
    }
    match node.kind() {
        "function_definition" => push_cpp_function_entity(node, source, file_path, entities),
        "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier" => {
            push_cpp_type_entity(node, source, file_path, entities)
        }
        _ => {}
    }
}

/// Push the entity for a named `function_definition`: a method when a type
/// lexically owns it, a function otherwise, filed under its combined scope.
fn push_cpp_function_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let Some(name_node) = function_name(node) else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    // IDENTITY scope (what qualifies the name): lexical ancestry
    // — which includes namespaces — combined with the
    // declarator's own qualifier, so an OUT-OF-LINE member
    // (`void Foo::bar(){}`, no class ancestor) files under
    // `…::Foo` like its inline-declared siblings and matches the
    // call-graph caller keys.
    let scope = combined_scope(
        find_enclosing_scope(node, source, SCOPE_KINDS),
        declarator_qualifier(node, source),
    );
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    // OWNERSHIP kind is a SEPARATE question: only a TYPE owns a
    // method. A namespace qualifies without owning, so
    // `namespace ns { void helper(){} }` stays a Function even
    // though its identity scope is `ns`.
    //
    // Only the LEXICAL case is decided here — it is the only one
    // a single file can settle. A qualified definition
    // (`void Foo::bar(){}`) is left `Function` and UPGRADED to
    // `Method` after parsing, when the workspace scope table can
    // prove the qualifier names a type (the declaration usually
    // lives in a header). See `resolve_cpp_method_ownership`.
    let kind = if cpp_is_lexically_owned(node, source) {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    // C++ shares the C body-features extractor with an
    // `is_cpp=true` flag that unlocks `new_expression`
    // tracking (§M3.5 analogue for C++).
    let body_features = Some(extract_c_family_body_features(node, &name, source, true));
    let returns_args = extract_c_family_returns_args(node, source);
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    if super::c_lang::c_family_is_static(node, source) {
        metadata.insert(
            "linkage".to_string(),
            serde_json::Value::String("internal".to_string()),
        );
    }
    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type: kind,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        // Section-based: a method defined inline inside a class
        // body honours its `public:/private:/protected:` section.
        // Out-of-line defs (parent is translation_unit) stay Public.
        visibility: cpp_member_visibility(node, source),
        documented: None,
        non_production: None,
        metadata: metadata.into(),
        body_features,
        entry_point: None,
        parameters: extract_c_family_parameters(node, source),
        returns_args,
    });
}

/// Push the entity for a class, struct, union or enum DEFINITION, filed under
/// its complete enclosing scope, with its fields or enumerators in the
/// metadata.
fn push_cpp_type_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    // A SPECIFIER WITH NO BODY IS A MENTION, NOT A DECLARATION.
    // `struct X;`, `typedef struct X X_t;` and the `struct X *p` of a
    // parameter all parse to this node, and each named the type again.
    // In one C SDK that put 107 bodyless entities in the report: 103
    // duplicated a definition elsewhere in the same tree — sharing its
    // qualified name, so `metrics_by_entity` kept one of the two — and
    // the other four were `tm`, `timespec` and `curl_slist`, which this
    // codebase does not define at all.
    if node.child_by_field_name("body").is_none() {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    // Types carry their COMPLETE enclosing scope: a nested class
    // (`Outer::Inner`) or a namespace-scoped type
    // (`ns_a::Widget` vs `ns_b::Widget`) must not collide with a
    // same-named type elsewhere in the file.
    let type_scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let qname = qualified_name(file_path, type_scope.as_deref(), &name);
    let entity_type = match node.kind() {
        "class_specifier" => EntityKind::Class,
        "enum_specifier" => EntityKind::Enum,
        _ => EntityKind::Struct,
    };
    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        // Top-level types stay Public (parent is translation_unit);
        // a nested type honours its enclosing access section.
        visibility: cpp_member_visibility(node, source),
        documented: None,
        non_production: None,
        metadata: cpp_type_metadata(node, source).into(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    });
}

/// The metadata of a C++ type definition: `variants` for an enum; `fields` and
/// `pub_fields` for a class, struct or union. Each is left out when empty.
fn cpp_type_metadata(
    node: tree_sitter::Node,
    source: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut metadata = std::collections::BTreeMap::new();
    if node.kind() == "enum_specifier" {
        insert_non_empty(&mut metadata, "variants", cpp_enum_variants(node, source));
    } else {
        let (fields, pub_fields) = cpp_struct_fields(node, source);
        insert_non_empty(&mut metadata, "fields", fields);
        // Same non-empty guard as `fields`. `pub_fields` is the
        // PUBLIC subset of field NAMES — steers compile-repair
        // toward accessors instead of private members.
        insert_non_empty(&mut metadata, "pub_fields", pub_fields);
    }
    metadata
}

/// The `Extends` edges of one class or struct, one per base named.
fn push_cpp_bases(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    // THE SCOPE THE ENTITY CARRIES: `leveldb::DBTest`, not `DBTest`. Written
    // without it, no class in a namespace had a base anyone could find, and
    // `this->Reopen()` on a member a base declares was left unplaced.
    let type_scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let source_qn = qualified_name(file_path, type_scope.as_deref(), node_text(name, source));
    let mut top = node.walk();
    let Some(clause) = node
        .named_children(&mut top)
        .find(|c| c.kind() == "base_class_clause")
    else {
        return;
    };
    let mut cursor = clause.walk();
    for child in clause.named_children(&mut cursor) {
        if !matches!(child.kind(), "type_identifier" | "qualified_identifier") {
            continue;
        }
        let base = node_text(child, source).rsplit("::").next().unwrap_or("");
        if base.is_empty() {
            continue;
        }
        dependencies.push(Dependency::declared(
            source_qn.clone(),
            base.to_string(),
            DependencyType::Extends,
            DependencyStrength::Strong,
        ));
    }
}

/// Every `#include` of a C++ file, as an import dependency.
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

/// Per-node visitor behind the focused extractor — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    // `struct Child : Parent` and `class Two : public A, private B`. A base
    // clause is what tells a call on a `Child` that `describe` is declared one
    // type up, and C++ emitted none — so the inheritance rule every other
    // language has had nothing to walk.
    if matches!(
        node.kind(),
        "class_specifier" | "struct_specifier" | "union_specifier"
    ) {
        push_cpp_bases(node, source, file_path, dependencies);
    }
    if node.kind() == "preproc_include" {
        if let Some(path_node) = node.child_by_field_name("path") {
            let raw = node_text(path_node, source);
            let target = raw
                .trim_matches('<')
                .trim_matches('>')
                .trim_matches('"')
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

/// Every call in a C++ file, as a call edge from its enclosing function.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut scopes = cpp_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        call_node(node, source, file_path, call_edges, scopes);
    });
}

/// Single-pass composite extraction: entities + imports + calls collected in
/// ONE traversal. Each per-node visitor is the same function the focused
/// extractors dispatch, so the two shapes cannot drift.
pub fn extract_core_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    dependencies: &mut Vec<Dependency>,
    call_edges: Option<&mut Vec<CallEdge>>,
) {
    let mut scopes = cpp_scope_tracker(source, file_path);
    match call_edges {
        Some(calls) => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
                call_node(node, source, file_path, calls, scopes);
            })
        }
        None => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
            })
        }
    }
}

/// The nodes a declaration writes a class type with.
///
/// `internal::WorkingMemory* wmem` writes its type as a `qualified_identifier`,
/// not a `qualified_type`: every parameter, local and construction written
/// with a namespace in front had no type and no constructor call.
const WRITES_A_CLASS: &[&str] = &[
    "type_identifier",
    "qualified_type",
    "qualified_identifier",
    "template_type",
];

/// The nodes that may hold the name a declaration introduces, innermost last.
const WRAPS_THE_NAME: &[&str] = &[
    "identifier",
    "field_identifier",
    "init_declarator",
    "reference_declarator",
    "pointer_declarator",
    "array_declarator",
];

/// The name inside a declarator, however many wrappers there are.
fn name_inside(holder: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut at = holder;
    for _ in 0..4 {
        match at.kind() {
            "identifier" | "field_identifier" => return Some(at),
            _ => at = crate::parser::first_of_kind(at, WRAPS_THE_NAME)?,
        }
    }
    None
}

/// The rows a C++ file's names are typed by, and the templates it
/// specializes, from ONE walk of the tree: `(typed, qualified, specialized)`.
///
/// `typed` is every name whose TYPE the source writes, with the region it
/// holds in: C++ writes the type first — `Reader r`, `Writer w = make()`,
/// `Gson g;` — and a member reaches its whole class body; `auto w = make()`
/// names no type. `qualified` is the same names where the type is written
/// QUALIFIED, whole and without template arguments: `SkipList<Key,
/// Cmp>::Iterator iter(&list)` gives `SkipList::Iterator`. A name written
/// bare is looked up as C++ does, from the scope around it, and a class
/// nested in another class is out of its sight — the analysis needs to know
/// which was written.
///
/// Each was a walk of its own, and walking a tree is most of what reading
/// its facts costs: the two added for the qualified rows and the
/// specializations took leveldb's parse phase from 2.12 s to 2.36 s.
pub(crate) fn collect_typed_rows(tree: &tree_sitter::Tree, source: &str) -> TypedRows {
    let mut rows = TypedRows::default();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if matches!(node.kind(), "class_specifier" | "struct_specifier") {
            rows.2.extend(a_specialized_template(node, source));
        } else {
            typed_rows_of(node, source, &mut rows);
        }
    });
    rows.2.sort();
    rows.2.dedup();
    rows
}

/// What [`collect_typed_rows`] hands back.
pub(crate) type TypedRows = (
    Vec<(u32, u32, String, String)>,
    Vec<(u32, u32, String, String)>,
    Vec<String>,
);

/// One declaration's rows, bare and qualified, into `rows`.
fn typed_rows_of(node: tree_sitter::Node, source: &str, rows: &mut TypedRows) {
    let region = match node.kind() {
        // A `&` OR A `*` WRAPS THE NAME. `const Status& s` and `Status* s`
        // are how C++ passes an object, and the name sits inside a
        // `reference_declarator` or a `pointer_declarator` rather than
        // beside the type — so a parameter written either way had no
        // recorded type at all, and every call on it was unplaced.
        "parameter_declaration" => crate::parser::enclosing_region(node, &["function_definition"]),
        "declaration" => crate::parser::enclosing_region(node, &["compound_statement"]),
        "field_declaration" => crate::parser::enclosing_region(node, &["field_declaration_list"]),
        _ => return,
    };
    let Some(region) = region else { return };
    // A TEMPLATE TYPE IS A TYPE. `first_of_kind` reads DIRECT children, and
    // `buffer<char_type>& buffer_;` has a `template_type` where `plain& p;`
    // has a `type_identifier` — so the templated field was skipped entirely
    // while the plain one worked. `bare_type_name` descends into it.
    // A PRIMITIVE IS A TYPE TOO, for the overload a value of it picks:
    // `bool result = …; XMLTest("x", false, result)` takes the `bool`s.
    let Some(written) = crate::parser::first_of_kind(node, WRITES_A_CLASS) else {
        return;
    };
    let bare = crate::parser::bare_type_name(written, source);
    let qualified = matches!(written.kind(), "qualified_identifier" | "qualified_type")
        .then(|| without_template_arguments(node_text(written, source)));
    if bare.is_none() && qualified.is_none() {
        return;
    }
    for name in names_declared(node, WRAPS_THE_NAME) {
        let name = node_text(name, source).to_string();
        if let Some(bare) = &bare {
            rows.0
                .push((region.0, region.1, name.clone(), bare.clone()));
        }
        if let Some(qualified) = &qualified {
            rows.1.push((region.0, region.1, name, qualified.clone()));
        }
    }
}

/// `SkipList<Key, Comparator>::Iterator` as `SkipList::Iterator`: the text
/// with every `<…>` taken out, and no space.
fn without_template_arguments(text: &str) -> String {
    let mut depth = 0u32;
    let mut kept = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            c if depth == 0 && !c.is_whitespace() => kept.push(c),
            _ => {}
        }
    }
    kept
}

/// Every data member a class or struct declares: `(class, field, type)`.
///
/// A method defined in the `.cc` reads the fields its class declares in the
/// `.h`, and the per-file typed names never reach across: `mutex_.Lock()` and
/// `versions_->current()` in `db_impl.cc` had no type for their receiver.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "field_declaration" {
            return;
        }
        let Some(owner) = node
            .up()
            .filter(|list| list.kind() == "field_declaration_list")
            .and_then(|list| list.up())
            .and_then(|class| class.child_by_field_name("name"))
        else {
            return;
        };
        let Some(named) = crate::parser::first_of_kind(node, WRITES_A_CLASS)
            .and_then(|written| crate::parser::bare_type_name(written, source))
        else {
            return;
        };
        for name in names_declared(node, WRAPS_THE_NAME) {
            found.push((
                node_text(owner, source).to_string(),
                node_text(name, source).to_string(),
                named.clone(),
            ));
        }
    });
    found
}

/// The names one declaration introduces.
///
/// `CycleTimer ctimer, utimer;` declares two, and only the first had a type:
/// every call on `utimer` was unplaced. `Reader r(source);` declares one the
/// grammar reads as a prototype — see [`a_construction_written_like_a_prototype`].
fn names_declared<'t>(node: tree_sitter::Node<'t>, holders: &[&str]) -> Vec<tree_sitter::Node<'t>> {
    let mut cursor = node.walk();
    let declarators: Vec<tree_sitter::Node> = node
        .children_by_field_name("declarator", &mut cursor)
        .collect();
    declarators
        .into_iter()
        .filter_map(|holder| match holder.kind() {
            "identifier" | "field_identifier" => Some(holder),
            "function_declarator" => a_construction_written_like_a_prototype(holder),
            kind if holders.contains(&kind) => name_inside(holder),
            _ => None,
        })
        .collect()
}

/// The name `Reader r(source);` declares, in a function body.
///
/// The grammar reads it as the prototype of a function `r` taking a `source`,
/// because `source` could be a type name. In a function body it is the
/// construction of a `Reader` from a value: a local prototype is rare, and one
/// that names its parameter types only — `Reader r(Source);` — rarer still.
/// snappy builds every decompressor, writer and sink this way, and none of
/// them had a constructor call or a type for the calls on them.
pub(crate) fn a_construction_written_like_a_prototype(
    declarator: tree_sitter::Node,
) -> Option<tree_sitter::Node> {
    if declarator.up()?.up()?.kind() != "compound_statement" {
        return None;
    }
    let name = declarator
        .child_by_field_name("declarator")
        .filter(|n| n.kind() == "identifier")?;
    let parameters = declarator.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let passed: Vec<tree_sitter::Node> = parameters.named_children(&mut cursor).collect();
    let all_values = !passed.is_empty() && passed.iter().all(|p| a_value_read_as_a_type(*p));
    all_values.then_some(name)
}

/// An argument the grammar reads as a parameter type: a name, `source`, or a
/// call that passes nothing, `BytewiseComparator()` — read as a function
/// type taking nothing. `TableConstructor c(BytewiseComparator());` builds a
/// `TableConstructor`.
fn a_value_read_as_a_type(p: tree_sitter::Node) -> bool {
    if p.kind() != "parameter_declaration"
        || !p
            .child_by_field_name("type")
            .is_some_and(|t| t.kind() == "type_identifier")
    {
        return false;
    }
    match p.child_by_field_name("declarator") {
        None => p.child_count() == 1,
        Some(d) => {
            d.kind() == "abstract_function_declarator"
                && d.child_by_field_name("parameters")
                    .is_some_and(|ps| ps.named_child_count() == 0)
        }
    }
}

/// The type a declaration builds on the stack, when it passes something.
///
/// `MutexLock l(&mutex_);` and `MutexLock m{&mutex_};` both run a constructor.
/// The grammar writes the arguments as an `argument_list` or an
/// `initializer_list` under an `init_declarator`, which is what tells them from
/// `Thing t;` and from a function declaration.
fn built_on_the_stack<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    let named = node.child_by_field_name("type")?;
    if !WRITES_A_CLASS.contains(&named.kind()) {
        return None;
    }
    let mut cursor = node.walk();
    let builds = node
        .children_by_field_name("declarator", &mut cursor)
        .any(|declarator| builds_an_object(declarator, source));
    builds.then_some(named)
}

/// The `(line, type, count)` of a construction's arguments.
///
/// `Reader r(a, b);`, `Reader r{a};` and `Options{}` pass their arguments to
/// a constructor, but the name written before the list is the variable's, or
/// none: counted as a call, `r(a, b)` told nothing about which of `Reader`'s
/// constructors runs. The row carries the TYPE's name, on the line the
/// construction's edge is written at.
pub(crate) fn a_construction_arity(
    list: tree_sitter::Node,
    up: &[tree_sitter::Node],
    source: &str,
) -> Option<(u32, String, usize)> {
    let (&holder, rest) = up.split_last()?;
    let built = match (list.kind(), holder.kind()) {
        ("argument_list" | "initializer_list", "init_declarator") => {
            rest.last()?.child_by_field_name("type")?
        }
        ("initializer_list", "compound_literal_expression") => {
            holder.child_by_field_name("type")?
        }
        // `Reader r;` passes nothing: the default constructor.
        ("identifier", "declaration") if builds_an_object(list, source) => {
            holder.child_by_field_name("type")?
        }
        // `Status ok2 = std::move(ok);` passes the one moved value to the
        // constructor: the list is `std::move`'s, under the declaration.
        ("argument_list", "call_expression") if a_moved_value(holder, source) => {
            let [.., declaration, declarator] = rest else {
                return None;
            };
            if declarator.kind() != "init_declarator" {
                return None;
            }
            declaration.child_by_field_name("type")?
        }
        ("parameter_list", "function_declarator") => {
            a_construction_written_like_a_prototype(holder)?;
            rest.last()?.child_by_field_name("type")?
        }
        _ => return None,
    };
    let named = crate::parser::bare_type_name(built, source)?;
    let name = named.rsplit("::").next().unwrap_or(&named).to_string();
    Some((
        built.start_position().row as u32 + 1,
        name,
        list.named_child_count(),
    ))
}

/// Does this declarator build an object?
///
/// `Status s;` BUILDS A `Status` TOO: the default constructor runs, and where
/// the class writes one, clang records the call on this line. A pointer, a
/// reference or an array declares no object.
fn builds_an_object(declarator: tree_sitter::Node, source: &str) -> bool {
    match declarator.kind() {
        "identifier" => true,
        "function_declarator" => a_construction_written_like_a_prototype(declarator).is_some(),
        "init_declarator" => declarator.child_by_field_name("value").is_some_and(|v| {
            matches!(v.kind(), "argument_list" | "initializer_list") || a_moved_value(v, source)
        }),
        _ => false,
    }
}

/// Is this initializer `std::move(x)`, one argument and nothing around it?
///
/// `Status ok2 = std::move(ok);` RUNS `Status(Status&&)`: leveldb's
/// `status_test.cc` writes it twice, snappy's test once for a
/// `CompressionContext`, and clang records the move constructor on the line,
/// while the only call muundo saw there was `std::move`, outside — a false
/// `outside` on a call that lands in the tree. Only the spelling that names
/// the move: `T x = other;` copies through a constructor clang may or may not
/// write, and `T x = f();` elides it.
fn a_moved_value(value: tree_sitter::Node, source: &str) -> bool {
    value.kind() == "call_expression"
        && value
            .child_by_field_name("function")
            .is_some_and(|f| node_text(f, source) == "std::move")
        && value
            .child_by_field_name("arguments")
            .is_some_and(|a| a.named_child_count() == 1)
}

/// The name a call's function is, inside the parentheses written round it.
///
/// fmt's `gtest-extra-test.cc` calls `(f.descriptor)()`: the parentheses keep
/// a function-like macro of that name (`fileno` on OpenBSD) from expanding,
/// and the callee was `(f.descriptor)`, answered `outside`, where clang saw
/// `buffered_file::descriptor` — a false `outside`. ONLY A NAME is unwrapped:
/// `(*fp)()` calls through a pointer and `([] { … })()` is a closure called
/// on the spot, each read where it is.
fn a_parenthesised_name(function: tree_sitter::Node) -> tree_sitter::Node {
    let mut at = function;
    while at.kind() == "parenthesized_expression" {
        match at.named_child(0) {
            Some(inner) => at = inner,
            None => return function,
        }
    }
    if NAMES.contains(&at.kind()) {
        at
    } else {
        function
    }
}

/// The kinds a parenthesised callee is unwrapped to: a name, written plain,
/// qualified or as a member.
const NAMES: &[&str] = &["identifier", "qualified_identifier", "field_expression"];

/// The node naming what a call reaches, and the node its POSITION comes from.
///
/// Split out of [`call_node`] to stay under the complexity ceiling; the three
/// arms are the three ways C++ writes a call, and the reasons are on each.
fn what_is_being_called<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(tree_sitter::Node<'t>, tree_sitter::Node<'t>)> {
    match node.kind() {
        // A cast or a `sizeof` is written like a call and is not one.
        "call_expression" if names_an_operator(node, source) => None,
        "call_expression" => Some((
            a_parenthesised_name(node.child_by_field_name("function")?),
            node,
        )),
        "new_expression" => {
            let created = node.child_by_field_name("type")?;
            Some((created, created))
        }
        "declaration" => {
            let created = built_on_the_stack(node, source)?;
            Some((created, created))
        }
        "function_definition" => {
            let created = the_fixture_a_test_builds(node, source)?;
            Some((created, created))
        }
        "parameter_declaration" => a_call_read_as_a_parameter(node).map(|called| (called, called)),
        // `CompressionOptions{}` builds a temporary: its constructor runs.
        "compound_literal_expression" => {
            let created = node
                .child_by_field_name("type")
                .filter(|t| WRITES_A_CLASS.contains(&t.kind()))?;
            Some((created, created))
        }
        _ => None,
    }
}

/// Every type alias a C++ tree declares, with the type it names qualified by
/// the namespaces around the alias: `using json = basic_json<>;` and
/// `typedef basic_json<> json;` in `namespace nlohmann` both give `("json",
/// "nlohmann::basic_json", false)`; `true` marks one declared in a function
/// body, which holds in its block alone.
pub(crate) fn type_aliases(tree: &tree_sitter::Tree, source: &str) -> Vec<(String, String, bool)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let (named, aliases): (Option<tree_sitter::Node>, Vec<tree_sitter::Node>) =
            match node.kind() {
                "alias_declaration" => (
                    node.child_by_field_name("type"),
                    node.child_by_field_name("name").into_iter().collect(),
                ),
                "type_definition" => {
                    let mut cursor = node.walk();
                    let declared = node
                        .children_by_field_name("declarator", &mut cursor)
                        .filter(|d| d.kind() == "type_identifier")
                        .collect();
                    (node.child_by_field_name("type"), declared)
                }
                _ => return,
            };
        // `using json = basic_json<>;` writes a `type_descriptor` around the
        // type itself.
        let named = named.map(|t| match t.kind() {
            "type_descriptor" => t.child_by_field_name("type").unwrap_or(t),
            _ => t,
        });
        let Some(target) = named.and_then(|t| crate::parser::bare_type_name(t, source)) else {
            return;
        };
        let leaf = target.rsplit("::").next().unwrap_or(&target);
        let scope = crate::parser::c_cpp_enclosing_scope(node, source);
        let target = if scope.is_empty() {
            leaf.to_string()
        } else {
            format!("{}::{leaf}", scope.join("::"))
        };
        let local = crate::parser::enclosing_region(node, &["compound_statement"]).is_some();
        for alias in aliases {
            found.push((node_text(alias, source).to_string(), target.clone(), local));
        }
    });
    found
}

/// The line spans of the outermost `template <…>` declarations of a tree: a
/// function template, a class template's body, a member of one defined out
/// of line.
pub(crate) fn template_spans(tree: &tree_sitter::Tree) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "template_declaration" {
            found.push((
                node.start_position().row as u32 + 1,
                node.end_position().row as u32 + 1,
            ));
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    found
}

/// The class template a class or a struct specializes, where its name is
/// written with template arguments: `struct has_flockfile<F, void_t<…>> :
/// std::true_type {};` specializes `has_flockfile`.
fn a_specialized_template(node: tree_sitter::Node, source: &str) -> Option<String> {
    let name = node
        .child_by_field_name("name")
        .filter(|n| n.kind() == "template_type")
        .and_then(|n| n.child_by_field_name("name"))?;
    Some(node_text(name, source).to_string())
}

/// `TableConstructor c(BytewiseComparator());` CALLS `BytewiseComparator`:
/// the grammar reads the construction as a prototype, and its argument as a
/// function type taking nothing. The node naming the function called.
fn a_call_read_as_a_parameter(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let declarator = node.child_by_field_name("declarator")?;
    let prototype = node.up()?.up()?;
    let a_call = declarator.kind() == "abstract_function_declarator"
        && prototype.kind() == "function_declarator"
        && a_construction_written_like_a_prototype(prototype).is_some();
    node.child_by_field_name("type").filter(|_| a_call)
}

/// `TEST(Snappy, SimpleTests) { … }` registers a factory that builds the
/// class the macro declares on that line, and clang records the call there.
/// The test is the entity the parser files under `TEST`, one per test, so
/// the edge names its own line.
fn a_test_registering_itself(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> Option<CallEdge> {
    if node.kind() != "function_definition" {
        return None;
    }
    let declarator = node.child_by_field_name("declarator")?;
    let named = declarator.child_by_field_name("declarator")?;
    if declarator.kind() != "function_declarator" || node_text(named, source) != "TEST" {
        return None;
    }
    let line = super::call_site_line(named);
    Some(CallEdge {
        caller: cpp_caller(node, file_path, scopes),
        callee: "TEST".to_string(),
        file_path: file_path.to_string(),
        line_number: line,
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: None,
        column: Some(super::call_site_column(named)),
        declaration_line: Some(line),
        open_reason: None,
    })
}

/// The fixture a googletest `TEST_F(DBTest, Empty) { … }` builds.
///
/// The macro writes a class deriving from `DBTest` and registers a factory
/// that constructs it, so the fixture's constructor runs for the test, and
/// clang records that call on the `TEST_F` line.
fn the_fixture_a_test_builds<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    let declarator = node.child_by_field_name("declarator")?;
    let named = declarator.child_by_field_name("declarator")?;
    if declarator.kind() != "function_declarator"
        || !matches!(node_text(named, source), "TEST_F" | "TEST_P")
    {
        return None;
    }
    let parameters = declarator.child_by_field_name("parameters")?;
    let fixture = parameters.named_child(0)?.child_by_field_name("type")?;
    (fixture.kind() == "type_identifier").then_some(fixture)
}

/// C++ operators that are WRITTEN like a call and are not one.
///
/// `static_cast<char_type>(ch)` parses as a call whose function is named
/// `static_cast`, so every cast in a C++ tree produced an edge to a function
/// nothing declares. fmt writes 265 of them on lines that also hold a real call
/// — and the comparison pairs answers per position, so the false edge took the
/// place the real one needed.
///
/// A cast is a keyword and a conversion; `sizeof`, `alignof`, `typeid` and
/// `decltype` ask the compiler a question about a type. None of them transfers
/// control anywhere, which is the only thing a call edge means.
const WRITTEN_LIKE_A_CALL: &[&str] = &[
    "static_cast",
    "dynamic_cast",
    "const_cast",
    "reinterpret_cast",
    "sizeof",
    "alignof",
    "typeid",
    "decltype",
];

/// Does this call expression name one of them?
fn names_an_operator(node: tree_sitter::Node, source: &str) -> bool {
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    // `static_cast<T>` is a `template_function`, so the name is its own child;
    // the plain spellings are the node itself.
    let named = crate::parser::first_of_kind(func, &["identifier"]).unwrap_or(func);
    WRITTEN_LIKE_A_CALL.contains(&node_text(named, source).trim())
}

/// The operator a piece of syntax invokes, as a call on its operand.
///
/// `*it` is `it.operator*`, `++it` is `it.operator++`, `a[i]` is
/// `a.operator[]` — written that way so every rule that resolves a receiver
/// already resolves them, exactly as a Python `for` loop's two calls are.
///
/// **An operator the tree does not overload is not a call**, and the language
/// does it: `*ptr` on a raw pointer, `i++` on an int. Those edges resolve to
/// nothing and the analyzer drops them, so the report carries only the
/// overloads.
///
/// The receiver is the innermost plain NAME inside the operand. `*out++` is
/// `operator*` on what `out++` produced, and an iterator's `operator++` hands
/// back its own type — so `out` names the type either way, and an operand with
/// no plain name in it is left alone.
fn an_operator_used_as_syntax(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> Option<CallEdge> {
    let (operand, member) = match node.kind() {
        "pointer_expression" => (node.child_by_field_name("argument")?, "operator*"),
        "update_expression" => (
            node.child_by_field_name("argument")?,
            update_operator(node, source)?,
        ),
        "subscript_expression" => (node.child_by_field_name("argument")?, "operator[]"),
        // `s = db_->Write(…)` is `s.operator=(…)` where `s`'s class writes one.
        "assignment_expression" => (an_assigned_name(node, source)?, "operator="),
        _ => return None,
    };
    // `&x` is a pointer_expression too, and taking an address is not a call.
    if node.kind() == "pointer_expression" && !node_text(node, source).trim_start().starts_with('*')
    {
        return None;
    }
    let receiver = innermost_plain_name(operand, source)?;
    // `keys[i]` ON A POINTER OR AN ARRAY is the language's subscript, and
    // `*keys` the language's dereference: `const Slice* keys` declares no
    // `operator[]` to reach. The declaration is looked for in the function
    // around the operand and the class around that.
    if declared_as_a_pointer_or_array(node, receiver, source) {
        return None;
    }
    Some(CallEdge {
        caller: cpp_caller(node, file_path, scopes),
        callee: format!("{receiver}.{member}"),
        file_path: file_path.to_string(),
        line_number: super::call_site_line(node),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: None,
        column: Some(super::call_site_column(node)),
        declaration_line: None,
        open_reason: None,
    })
}

/// The binary operators a class may overload, as a call on the left operand.
/// `*` and `&` are left out: the unary `operator*` and `operator&` are named
/// the same, and nothing here tells the two apart downstream.
const BINARY_OPERATORS: &[&str] = &[
    "+", "-", "/", "%", "==", "!=", "<", ">", "<=", ">=", "&&", "||", "|", "^", "<<", ">>",
];

/// The compound assignments: `a += b` is `a.operator+=(b)`.
const COMPOUND_ASSIGNMENTS: &[&str] =
    &["+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>="];

/// `a + b`, `a == b`, `a += b` WHEN THE LEFT OPERAND IS A PLAIN NAME (or
/// `*this`): a call to `a`'s `operator+`, where the class writes one. Written
/// as a call on the name — `a.operator+` — so the rules that place a member
/// on a WRITTEN type place it, and an operator nothing overloads is dropped
/// by the analyzer like `*ptr` is.
///
/// Not inside a template: what the operands are there is the instantiation's.
fn a_binary_operator_used(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> Option<CallEdge> {
    if !matches!(node.kind(), "binary_expression" | "assignment_expression") {
        return None;
    }
    let (receiver, operator) = the_operands_of_a_binary_operator(node, source)?;
    if declared_as_a_pointer_or_array(node, receiver, source)
        || inside_a_template(node)
        || inside_a_macros_arguments(node, source)
    {
        return None;
    }
    Some(CallEdge {
        caller: cpp_caller(node, file_path, scopes),
        callee: format!("{receiver}.operator{operator}"),
        file_path: file_path.to_string(),
        line_number: super::call_site_line(node),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: None,
        column: Some(super::call_site_column(node)),
        declaration_line: None,
        open_reason: None,
    })
}

/// The name an overloadable binary operator is written on, and the operator:
/// `("a", "+")` for `a + b`, `("this", "==")` for `*this == o`.
fn the_operands_of_a_binary_operator<'s>(
    node: tree_sitter::Node,
    source: &'s str,
) -> Option<(&'s str, &'s str)> {
    let operator = node_text(node.child_by_field_name("operator")?, source);
    let overloadable =
        BINARY_OPERATORS.contains(&operator) || COMPOUND_ASSIGNMENTS.contains(&operator);
    let left = node.child_by_field_name("left").filter(|_| overloadable)?;
    let receiver = match left.kind() {
        "identifier" => node_text(left, source),
        "this" => "this",
        "pointer_expression" if node_text(left, source).trim() == "*this" => "this",
        _ => return None,
    };
    Some((receiver, operator))
}

/// Whether a node is written in the arguments of a macro call, a name in
/// CAPITALS: `CHECK(it == j.end());`. doctest takes the expression apart and
/// compares inside its own template, so clang records ITS `operator==` at the
/// line — nlohmann's `iter_impl::operator==` was named at 169 sites it never
/// ran at.
fn inside_a_macros_arguments(node: tree_sitter::Node, source: &str) -> bool {
    let mut at = node.parent();
    while let Some(up) = at {
        if up.kind() == "call_expression" {
            let function = up.child_by_field_name("function");
            let name = function
                .filter(|f| f.kind() == "identifier")
                .map(|f| node_text(f, source));
            if name.is_some_and(|n| {
                n.len() > 1
                    && n.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            }) {
                return true;
            }
        }
        at = up.parent();
    }
    false
}

/// Whether a node sits in a `template <…>` declaration.
fn inside_a_template(node: tree_sitter::Node) -> bool {
    let mut at = node.parent();
    while let Some(up) = at {
        if up.kind() == "template_declaration" {
            return true;
        }
        at = up.parent();
    }
    false
}

/// The plain name a `=` assigns to: `s` of `s = f()`, not `a.b` nor `*p`,
/// whose operator is another object's.
fn an_assigned_name<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    let assigned = node.child_by_field_name("left")?;
    let plain = node
        .child_by_field_name("operator")
        .is_some_and(|op| node_text(op, source) == "=");
    (plain && assigned.kind() == "identifier").then_some(assigned)
}

/// Whether the function or the class around a node declares `name` with a
/// pointer or an array declarator: `const Slice* keys`, `char buf[16]`,
/// `Node* next_[1]`.
fn declared_as_a_pointer_or_array(node: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut at = node.up();
    let mut searched = 0;
    while let Some(scope) = at {
        if matches!(
            scope.kind(),
            "function_definition" | "class_specifier" | "struct_specifier" | "lambda_expression"
        ) {
            if a_pointer_or_array_declarator_named(scope, name, source) {
                return true;
            }
            searched += 1;
            if searched == 2 {
                return false;
            }
        }
        at = scope.up();
    }
    false
}

/// Does any `pointer_declarator` or `array_declarator` under a scope bottom
/// out at `name`?
fn a_pointer_or_array_declarator_named(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut found = false;
    crate::parser::walk_tree(scope, &mut |n| {
        if found || !matches!(n.kind(), "pointer_declarator" | "array_declarator") {
            return;
        }
        // Only the declarator's own name, not an initialiser's: the first
        // identifier inside it is the declared one.
        let mut inner = n;
        for _ in 0..8 {
            match inner.kind() {
                "identifier" | "field_identifier" => {
                    found = node_text(inner, source) == name;
                    return;
                }
                _ => match inner
                    .child_by_field_name("declarator")
                    .or_else(|| inner.named_child(0))
                {
                    Some(next) => inner = next,
                    None => return,
                },
            }
        }
    });
    found
}

/// `++` or `--`, as the operator name it invokes.
fn update_operator(node: tree_sitter::Node, source: &str) -> Option<&'static str> {
    let written = node_text(node, source);
    if written.contains("++") {
        return Some("operator++");
    }
    written.contains("--").then_some("operator--")
}

/// The innermost plain name an operand expression is written on.
///
/// `out`, `out_`, `this->buf` → `buf`. Anything that is not a name or a field
/// of one — a call's result, a cast, an arithmetic expression — gives nothing,
/// because the resolver reads the receiver back as text.
fn innermost_plain_name<'a>(node: tree_sitter::Node, source: &'a str) -> Option<&'a str> {
    let mut at = node;
    for _ in 0..8 {
        match at.kind() {
            "identifier" | "field_identifier" => return Some(node_text(at, source)),
            "update_expression" | "pointer_expression" | "parenthesized_expression" => {
                at = at
                    .child_by_field_name("argument")
                    .or_else(|| at.named_child(0))?;
            }
            "field_expression" => at = at.child_by_field_name("field")?,
            _ => return None,
        }
    }
    None
}

/// Per-node visitor behind the focused extractor — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    // `new Thing()` IS a call — to the type's constructor. So is `MutexLock
    // l(&mutex_);`, which is how C++ takes a lock, opens a file or wraps a
    // buffer: the object is built on the stack and its constructor runs. That
    // one produced no edge at all, and it is the RAII idiom the language is
    // built on — 34 calls to one lock guard on leveldb alone.
    //
    // `Thing t;` is in since October 5: the default constructor runs, and
    // 173 of leveldb's call sites were one. `Slice s(a, b);` is in a function
    // body, where the grammar's reading — a FUNCTION declaration, because `a`
    // and `b` could be type names — is the rare one.
    // AN OPERATOR USED AS SYNTAX IS A CALL, when a class overloads it.
    // `*out++ = '.'` is three of them, and tree-sitter gives every one — a
    // `pointer_expression`, an `update_expression`, a `subscript_expression`.
    // Only `call_expression` was ever read, so 357 of the positions fmt's
    // compiler names as a call target had no edge written towards them at all.
    if let Some(edge) = an_operator_used_as_syntax(node, source, file_path, scopes)
        .or_else(|| a_binary_operator_used(node, source, file_path, scopes))
    {
        call_edges.push(edge);
        return;
    }
    if let Some(edge) = a_test_registering_itself(node, source, file_path, scopes) {
        call_edges.push(edge);
        return;
    }
    let Some((func_node, at)) = what_is_being_called(node, source) else {
        return;
    };
    let mut callee = super::called_expression_text(func_node, source);
    // `[&] { … }()` calls the lambda it writes: its name is the callee.
    // fmt's tests write two, whose callee was the lambda's whole text.
    let mut wrote = None;
    if let Some(closure) = scopes.closure_called_on_the_spot(func_node) {
        wrote = Some(std::mem::replace(&mut callee, closure));
    }
    if matches!(
        node.kind(),
        "new_expression" | "declaration" | "compound_literal_expression" | "function_definition"
    ) {
        // `new ` KEPT — see the note in the Java extractor.
        callee = format!("new {callee}");
    }
    let caller = cpp_caller(node, file_path, scopes);
    call_edges.push(CallEdge {
        caller,
        callee,
        file_path: file_path.to_string(),
        line_number: super::call_site_line(at),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote,
        column: Some(super::call_site_column(at)),
        declaration_line: None,
        open_reason: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `static` MEMBER function has EXTERNAL linkage in C++ (only FREE
    /// static functions are internal-linkage). It must NOT be marked
    /// `linkage: internal` — otherwise a legit cross-file `Foo::bar()` call
    /// is wrongly dropped. A free static function IS internal.
    #[test]
    fn static_member_function_is_not_internal_linkage() {
        let src = "class Foo {\npublic:\n  static int bar() { return 1; }\n};\nstatic int freefn() { return 2; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let bar = entities
            .iter()
            .find(|e| e.name == "bar")
            .expect("bar extracted");
        assert!(
            !bar.metadata.contains_key("linkage"),
            "static MEMBER function must NOT be internal-linkage: {:?}",
            bar.metadata,
        );
        let free = entities
            .iter()
            .find(|e| e.name == "freefn")
            .expect("freefn extracted");
        assert_eq!(
            free.metadata.get("linkage").and_then(|v| v.as_str()),
            Some("internal"),
            "free static function must stay internal-linkage: {:?}",
            free.metadata,
        );
    }

    fn parse(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_cpp::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    /// `is_async` was false for every C++ function, including one that
    /// suspends. The field exists, C++20 has coroutines, and nothing filled it:
    /// a suspending function read as ordinary synchronous code.
    #[test]
    fn cpp_a_coroutine_is_async() {
        let src = "#include <coroutine>\n\
                   struct T { struct promise_type { T get_return_object(); std::suspend_never initial_suspend(); std::suspend_never final_suspend() noexcept; void return_void(); void unhandled_exception(); }; };\n\
                   T f(int a) { co_await std::suspend_always{}; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").expect("f");
        assert!(f.body_features.as_ref().expect("body").is_async);
    }

    /// C and C++ were the only languages with no regex detection at all.
    ///
    /// Every other one reads its idiom — `new Regex` in C#, `Regex(...)` in
    /// Kotlin, `Regex::new` in Rust, `regexp.MustCompile` in Go,
    /// `Pattern.compile` in Java, a literal in JS/TS/Python — so the same
    /// catastrophic pattern was reported everywhere except here.
    ///
    /// The node shape was read off the parse tree, not assumed: the argument
    /// list is a direct `argument_list` child of the `init_declarator`, not a
    /// `parameters` field, and the first attempt found nothing without saying so.
    #[test]
    fn cpp_std_regex_is_a_regex_literal() {
        let src = "bool f() { std::regex r(\"x+\"); return true; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").expect("f");
        let rl = &f.body_features.as_ref().expect("body").regex_literals;
        assert_eq!(rl.len(), 1, "one pattern: {rl:?}");
        assert_eq!(rl[0].pattern, "x+");
    }

    #[test]
    fn cpp_only_namespaces_and_member_owning_types_are_scopes() {
        // What a `::` qualifier NAMES decides how the thing after it is read:
        // under a Type, `Foo::bar` is a member; under a Namespace it is a free
        // function that merely lives there. An enum owns no members, so it is
        // neither — registering it as a Type would make `Color::RED` a method
        // call and put an edge where there is none.
        let src = "namespace ns {\nclass C {};\nstruct S {};\nunion U {};\nenum E { A };\n}\n";
        let tree = parse(src);
        let scopes = collect_cpp_scope_declarations(&tree, src);

        assert_eq!(
            scopes,
            vec![
                ("ns".to_string(), CppScopeKind::Namespace),
                ("ns::C".to_string(), CppScopeKind::Type),
                ("ns::S".to_string(), CppScopeKind::Type),
                ("ns::U".to_string(), CppScopeKind::Type),
            ],
            "class, struct and union own members; a namespace qualifies; an enum does neither",
        );
        assert!(
            !scopes.iter().any(|(n, _)| n.ends_with("::E")),
            "an enum is not a scope that owns members: {scopes:?}",
        );
    }

    #[test]
    fn cpp_class_members_are_private_by_default_and_struct_members_public() {
        // The C++ rule, and it goes the dangerous way if broken: reading a
        // class as a struct makes every private member Public, so an API
        // surface computed from this reports internals as part of the contract.
        // The reverse — a struct read as a class — hides real API instead.
        //
        // The comment on the function calls this a SECURITY INVARIANT and says
        // never to downgrade a visible symbol; nothing was holding either half.
        let src = "class C {\n\
                   \x20   int hidden_field;\n\
                   \x20   void hidden() {}\n\
                   public:\n\
                   \x20   int shown_field;\n\
                   \x20   void shown() { helper(); }\n\
                   };\n\
                   struct S {\n\
                   \x20   int open_field;\n\
                   \x20   void open_m() {}\n\
                   };\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut es);
        let find = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
        };

        // Methods: private until `public:` says otherwise.
        assert_eq!(
            find("hidden").visibility,
            Visibility::Private,
            "before `public:`"
        );
        assert_eq!(
            find("shown").visibility,
            Visibility::Public,
            "after `public:`"
        );
        assert_eq!(
            find("open_m").visibility,
            Visibility::Public,
            "a struct member"
        );

        // Fields: the same default, reported as `pub_fields` beside `fields`.
        let c = find("C");
        assert_eq!(c.entity_type, EntityKind::Class);
        assert_eq!(
            c.metadata
                .get("fields")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(2),
            "both fields are listed: {:?}",
            c.metadata,
        );
        let pub_fields = c
            .metadata
            .get("pub_fields")
            .and_then(|v| v.as_array())
            .expect("pub_fields");
        assert_eq!(
            pub_fields.len(),
            1,
            "only the one after `public:`: {pub_fields:?}"
        );
        assert_eq!(pub_fields[0].as_str(), Some("shown_field"));

        let st = find("S");
        assert_eq!(st.entity_type, EntityKind::Struct);
        assert_eq!(
            st.metadata
                .get("pub_fields")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(1),
            "a struct's field is public by default: {:?}",
            st.metadata,
        );

        // Lines, at the three sites that build one.
        assert_eq!(find("C").line_number, 1);
        assert_eq!(find("hidden").line_number, 3);
        assert_eq!(
            find("S").line_number,
            8,
            "the struct, not the class above it"
        );
        assert_eq!(find("open_m").line_number, 10);

        let mut calls: Vec<CallEdge> = Vec::new();
        extract_calls(&tree, src, "a.cpp", &mut calls);
        let call = calls
            .iter()
            .find(|c| c.callee == "helper")
            .expect("the call");
        assert_eq!(call.line_number, 6);
        assert_eq!(
            call.caller, "a.cpp::C::shown",
            "attributed to the method it sits in"
        );
    }

    #[test]
    fn namespace_scoped_free_functions_are_not_methods() {
        // A namespace QUALIFIES a name; it does not OWN it. Both a lexically
        // namespaced function and an out-of-line namespace-qualified one keep
        // `Function` — while still carrying `ns` in their identity scope.
        let src = "\
namespace ns {\n\
void helper() {}\n\
void other();\n\
}\n\
void ns::other() {}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "n.cpp", &mut entities);

        let helper = entities.iter().find(|e| e.name == "helper").unwrap();
        assert_eq!(
            helper.entity_type,
            EntityKind::Function,
            "a function inside `namespace ns` is a free function, not a method",
        );
        assert_eq!(
            helper.qualified_name, "n.cpp::ns::helper",
            "identity keeps ns"
        );

        let other = entities.iter().find(|e| e.name == "other").unwrap();
        assert_eq!(
            other.entity_type,
            EntityKind::Function,
            "an out-of-line namespace-qualified definition is not a method",
        );
        assert_eq!(
            other.qualified_name, "n.cpp::ns::other",
            "identity keeps ns"
        );
    }

    #[test]
    fn identity_separates_a_class_qualifier_from_a_namespace_one() {
        // Extraction's job is IDENTITY: the class-qualified definition files
        // under `Foo`, the namespaced one under `ns`, and they never merge.
        // (Ownership is decided later by the workspace pass — see
        // `resolve_cpp_method_ownership` and its tests.)
        let src = "\
namespace ns { void nsfn() {} }\n\
class Foo { void bar(); };\n\
void Foo::bar() {}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "m.cpp", &mut entities);

        let bar = entities.iter().find(|e| e.name == "bar").unwrap();
        assert_eq!(bar.qualified_name, "m.cpp::Foo::bar");

        let nsfn = entities.iter().find(|e| e.name == "nsfn").unwrap();
        assert_eq!(nsfn.qualified_name, "m.cpp::ns::nsfn");
        assert_eq!(
            nsfn.entity_type,
            EntityKind::Function,
            "a lexically namespaced function is never type-owned",
        );

        // Both scope declarations are visible to the resolution pass.
        let decls = collect_cpp_scope_declarations(&tree, src);
        let by_name: std::collections::HashMap<&str, CppScopeKind> =
            decls.iter().map(|(n, k)| (n.as_str(), *k)).collect();
        assert_eq!(by_name.get("Foo"), Some(&CppScopeKind::Type));
        assert_eq!(by_name.get("ns"), Some(&CppScopeKind::Namespace));
    }

    #[test]
    fn a_qualifier_unknown_to_the_workspace_stays_a_function() {
        // `Widget` is declared in a header that is NOT part of the analyzed
        // tree, so nothing can prove it is a type. Extraction must NOT assert
        // ownership: the definition stays a Function (identity still carries
        // the qualifier). The workspace pass upgrades it only with evidence —
        // see `header_declared_class_upgrades_the_definition_to_a_method`.
        let src = "#include \"widget.h\"\nvoid Widget::render() {}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "w.cpp", &mut entities);
        let render = entities.iter().find(|e| e.name == "render").unwrap();
        assert_eq!(
            render.entity_type,
            EntityKind::Function,
            "an unprovable qualifier must not assert type ownership",
        );
        assert_eq!(
            render.qualified_name, "w.cpp::Widget::render",
            "identity keeps the qualifier regardless of ownership",
        );
    }

    #[test]
    fn inline_and_out_of_line_union_methods_are_owned_by_the_union() {
        // A union is a TYPE: it owns its members and qualifies their identity.
        let src = "\
union U {\n\
    int a;\n\
    void inline_m() {}\n\
    void outofline_m();\n\
};\n\
void U::outofline_m() {}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "u.cpp", &mut entities);

        let inline_m = entities.iter().find(|e| e.name == "inline_m").unwrap();
        assert_eq!(
            inline_m.entity_type,
            EntityKind::Method,
            "a member defined INSIDE the union is lexically owned",
        );
        assert_eq!(
            inline_m.qualified_name, "u.cpp::U::inline_m",
            "the union qualifies its member's identity",
        );

        // The out-of-line one is proven by the workspace pass (below); here it
        // is enough that its identity carries the union.
        let out_m = entities.iter().find(|e| e.name == "outofline_m").unwrap();
        assert_eq!(out_m.qualified_name, "u.cpp::U::outofline_m");
    }

    #[test]
    fn qualifier_resolution_walks_enclosing_scopes_outward() {
        // C++ name lookup searches enclosing scopes outward, so a bare `Q`
        // written inside `a::b` may mean `a::b::Q`, then `a::Q`, then `::Q`.
        // Identical LEAF names under different parents must not collide.
        let mut table = std::collections::HashMap::new();
        table.insert("net::Buffer".to_string(), CppScopeKind::Type);
        table.insert("io::Buffer".to_string(), CppScopeKind::Namespace);
        table.insert("Buffer".to_string(), CppScopeKind::Namespace);

        // Inside `net`, `Buffer` is the class.
        assert_eq!(
            resolve_cpp_qualifier(Some("net"), "Buffer", &table),
            Some(CppScopeKind::Type),
        );
        // Inside `io`, the same leaf is a namespace.
        assert_eq!(
            resolve_cpp_qualifier(Some("io"), "Buffer", &table),
            Some(CppScopeKind::Namespace),
        );
        // Inside an unrelated scope, lookup falls outward to global `Buffer`.
        assert_eq!(
            resolve_cpp_qualifier(Some("other"), "Buffer", &table),
            Some(CppScopeKind::Namespace),
        );
        // Nothing in the workspace matches → unresolved (caller stays conservative).
        assert_eq!(resolve_cpp_qualifier(Some("net"), "Missing", &table), None);
    }

    #[test]
    fn scope_declarations_are_collected_fully_qualified() {
        let src = "\
namespace a {\n\
namespace b {\n\
class C { void m(); };\n\
}\n\
}\n\
union U { int x; };\n";
        let tree = parse(src);
        let decls = collect_cpp_scope_declarations(&tree, src);
        let by_name: std::collections::HashMap<&str, CppScopeKind> =
            decls.iter().map(|(n, k)| (n.as_str(), *k)).collect();
        assert_eq!(by_name.get("a"), Some(&CppScopeKind::Namespace));
        assert_eq!(by_name.get("a::b"), Some(&CppScopeKind::Namespace));
        assert_eq!(
            by_name.get("a::b::C"),
            Some(&CppScopeKind::Type),
            "nested class is fully qualified: {by_name:?}",
        );
        assert_eq!(by_name.get("U"), Some(&CppScopeKind::Type));
    }

    /// A function template, a class template and a member of one defined out
    /// of line are spans; a plain function is none.
    #[test]
    fn the_spans_of_template_declarations() {
        let src = "\
int plain() { return 0; }\n\
template <class T>\n\
T twice(T t) {\n\
  return t + t;\n\
}\n\
template <class W> struct Writer {\n\
  void Append(W w);\n\
};\n\
template <class W> void Writer<W>::Append(W w) {}\n";
        assert_eq!(template_spans(&parse(src)), vec![(9, 9), (6, 8), (2, 5)]);
    }

    #[test]
    fn out_of_line_method_is_owned_by_its_class() {
        // `Greeter::hello` defined OUT of line at file scope must file under
        // `Greeter`, exactly like an inline-declared method — not as a free
        // function that merges with any other `hello` in the file.
        let src = "\
class Greeter { int hello(); };\n\
int Greeter::hello() { return 1; }\n\
int hello() { return 2; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "g.cpp", &mut entities);

        // IDENTITY is what extraction decides, and it is the point here: the
        // out-of-line definition files under `Greeter` and does NOT merge with
        // the same-named free function. (Ownership — Method vs Function — is
        // resolved later, across files, by `resolve_cpp_method_ownership`; see
        // the analyzer regressions. Extraction leaves both as `Function`
        // because a single file cannot prove `Greeter` is a type.)
        assert!(
            entities
                .iter()
                .any(|e| e.qualified_name == "g.cpp::Greeter::hello"),
            "out-of-line definition files under Greeter: {:?}",
            entities
                .iter()
                .map(|e| &e.qualified_name)
                .collect::<Vec<_>>(),
        );
        let free = entities
            .iter()
            .find(|e| e.qualified_name == "g.cpp::hello")
            .expect("free function keeps its own key");
        assert_eq!(free.entity_type, EntityKind::Function);
    }

    #[test]
    fn namespace_scoped_out_of_line_method_combines_both_scopes() {
        // `namespace ns { void Foo::bar(){} }` → lexical `ns` + declarator
        // qualifier `Foo` = scope `ns::Foo`.
        let src = "\
namespace ns {\n\
class Foo { void bar(); };\n\
void Foo::bar() { }\n\
}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "n.cpp", &mut entities);
        assert!(
            entities
                .iter()
                .any(|e| e.qualified_name == "n.cpp::ns::Foo::bar"),
            "combined lexical+declarator scope expected: {:?}",
            entities
                .iter()
                .map(|e| &e.qualified_name)
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn same_named_types_in_different_namespaces_stay_distinct() {
        let src = "\
namespace ns_a { struct Widget { int a; }; }\n\
namespace ns_b { struct Widget { int b; }; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "w.cpp", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();
        assert!(names.contains(&"w.cpp::ns_a::Widget"), "{names:?}");
        assert!(names.contains(&"w.cpp::ns_b::Widget"), "{names:?}");
    }

    #[test]
    fn nested_class_carries_its_complete_enclosing_scope() {
        let src = "\
namespace ns {\n\
class Outer {\n\
public:\n\
    class Inner { public: int x; };\n\
};\n\
}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "o.cpp", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();
        assert!(names.contains(&"o.cpp::ns::Outer"), "{names:?}");
        assert!(names.contains(&"o.cpp::ns::Outer::Inner"), "{names:?}");
    }

    #[test]
    fn call_inside_out_of_line_method_attributes_to_the_owned_key() {
        // The CALLER key for a call inside `Greeter::hello` must equal the
        // method's entity qualified_name — otherwise the edge join misses.
        let src = "\
class Greeter { int hello(); };\n\
int Greeter::hello() { helper(); return 1; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "g.cpp", &mut entities);
        let mut edges = Vec::new();
        extract_calls(&tree, src, "g.cpp", &mut edges);

        let call = edges
            .iter()
            .find(|e| e.callee == "helper")
            .expect("helper call edge");
        let method = entities
            .iter()
            .find(|e| e.name == "hello")
            .expect("method entity");
        assert_eq!(
            call.caller, method.qualified_name,
            "caller key must equal the out-of-line method's entity key",
        );
        assert_eq!(call.caller, "g.cpp::Greeter::hello");
    }

    #[test]
    fn cyclomatic_key_matches_out_of_line_entity_key() {
        // The metrics join requires cyclomatic keys == entity qualified_names,
        // including for out-of-line members (and regardless of `::` spacing).
        let src = "\
namespace ns {\n\
class Foo { int bar(int); };\n\
int Foo::bar(int x) { if (x) { return 1; } return 0; }\n\
}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "k.cpp", &mut entities);
        let method = entities
            .iter()
            .find(|e| e.name == "bar")
            .expect("out-of-line method entity");

        let cc = crate::metrics::cyclomatic::compute_all_cyclomatic(
            &tree,
            src,
            "k.cpp",
            crate::parser::Language::Cpp,
        );
        assert!(
            cc.contains_key(&method.qualified_name),
            "cyclomatic key must equal the entity key {}: got {:?}",
            method.qualified_name,
            cc.keys().collect::<Vec<_>>(),
        );
        assert_eq!(cc[&method.qualified_name], 2, "one `if` → complexity 2");
    }

    #[test]
    fn cpp_body_features_swallowed_catch() {
        // `catch (...) {}` with an empty body is a swallowed exception; a catch
        // that handles must NOT count.
        let src = "void f() {\n    try { risky(); } catch (...) {}\n    try { risky(); } catch (const std::exception& e) { log(e); }\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let bf = entities
            .iter()
            .find(|e| e.name == "f")
            .and_then(|e| e.body_features.as_ref())
            .expect("f body_features");
        assert_eq!(
            bf.swallowed_exceptions, 1,
            "only the empty catch is swallowed, got {bf:?}"
        );
    }

    #[test]
    fn cpp_body_features_range_based_for_span() {
        let src = "int sum_all(const std::vector<int>& xs) {\n    int s = 0;\n    for (int x : xs) {\n        s += x;\n    }\n    return s;\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let bf = entities
            .iter()
            .find(|e| e.name == "sum_all")
            .and_then(|e| e.body_features.as_ref())
            .expect("sum_all body_features");
        assert_eq!(bf.loop_count, 1, "C++ range-based for is a loop");
        assert_eq!(bf.loop_spans.len(), 1);
        assert_eq!(bf.loop_spans[0].start_line, 3);
        assert_eq!(bf.loop_spans[0].end_line, 5);
    }

    #[test]
    fn cpp_extract_entities() {
        let src = r#"
class Greeter {
public:
    int hello();
};
int Greeter::hello() { return 1; }
int main() { return 0; }
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        assert!(entities.iter().any(|e| e.name == "Greeter"));
        assert!(entities.iter().any(|e| e.name == "main"));
    }

    #[test]
    fn cpp_extract_imports() {
        let src = r#"
#include <iostream>
#include "local.hpp"
"#;
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_imports(&tree, src, "a.cpp", &mut deps);
        assert!(deps.iter().any(|d| d.target == "iostream"));
        assert!(deps.iter().any(|d| d.target == "local.hpp"));
    }

    #[test]
    fn cpp_m8_this_field_tracked() {
        let src = "class H { public: int user; void set(int req) { this->user = req; log(this->user); } };";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "h.cpp", &mut entities);
        let f = entities.iter().find(|e| e.name == "set").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "this.user")
            .expect("this.user tracked (-> normalised to .)");
        assert!(chain.def_line > 0);
        assert!(!chain.use_lines.is_empty());
    }

    #[test]
    fn cpp_m5_returns_arg_bare_identifier() {
        let src = "int id(int x) { return x; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let f = entities.iter().find(|e| e.name == "id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn cpp_m5_no_returns_arg_when_transformed() {
        let src = "int dbl(int x) { return x + x; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);
        let f = entities.iter().find(|e| e.name == "dbl").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn cpp_enum_variants_and_struct_fields_in_metadata() {
        let src = r#"
enum Color { Red, Green, Blue };
struct Point {
    int x;
    int y;
    void move();
};
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);

        let e = entities.iter().find(|e| e.name == "Color").unwrap();
        let variants = e.metadata.get("variants").unwrap().as_array().unwrap();
        let names: Vec<&str> = variants
            .iter()
            .map(|v| v.get("name").unwrap().as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Red", "Green", "Blue"]);
        for v in variants {
            assert_eq!(v.get("arity").unwrap().as_str().unwrap(), "unit");
        }
        // An enum is an ENUM, not a struct. The kind is what a consumer of the
        // model switches on, and a struct with a `variants` field is a shape
        // nothing downstream expects.
        assert_eq!(e.entity_type, EntityKind::Enum);
        assert_eq!(
            entities
                .iter()
                .find(|e| e.name == "Point")
                .unwrap()
                .entity_type,
            EntityKind::Struct,
        );

        let s = entities.iter().find(|e| e.name == "Point").unwrap();
        let fields: Vec<&str> = s
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        // method `move` must be skipped — only data members.
        assert_eq!(fields, vec!["x", "y"]);
    }

    #[test]
    fn cpp_section_based_visibility_and_pub_fields() {
        // `class` defaults to a private section; `public:` / `private:`
        // specifiers govern the members that follow.
        let src = r#"
class Account {
public:
    int balance;
    void deposit(int n) { balance += n; }
private:
    int pin;
    void reset() { pin = 0; }
};
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.cpp", &mut entities);

        // A public inline method stays Public; a private one is Private.
        let deposit = entities.iter().find(|e| e.name == "deposit").unwrap();
        assert_eq!(deposit.visibility, Visibility::Public);
        let reset = entities.iter().find(|e| e.name == "reset").unwrap();
        assert_eq!(
            reset.visibility,
            Visibility::Private,
            "a method in a private section must not be reported public"
        );

        let acct = entities.iter().find(|e| e.name == "Account").unwrap();

        // `fields` is unchanged: every data member, in declaration order.
        let fields: Vec<&str> = acct
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["balance", "pin"]);

        // `pub_fields` INCLUDES the public field and EXCLUDES the private one.
        let pub_fields: Vec<&str> = acct
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pub_fields, vec!["balance"]);
    }

    #[test]
    fn cpp_extract_calls() {
        let src = r#"
int main() { printf("hi"); return 0; }
"#;
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "a.cpp", &mut calls);
        assert!(calls.iter().any(|c| c.callee == "printf"));
    }
}
