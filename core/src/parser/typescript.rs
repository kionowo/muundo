//! TypeScript/TSX-specific tree-sitter extraction.
//!
//! Uses the dedicated `tree-sitter-typescript` grammar for accurate AST representation
//! of TypeScript-specific syntax (type annotations, interfaces, enums, decorators, etc.).

use crate::parser::parents::Up;

use super::{find_enclosing_scope, node_text, qualified_name, walk_tree};
use crate::models::{
    CallEdge, Dependency, DependencyStrength, DependencyType, Entity, EntityKind, MatchTier,
    StateFlowPoint, StateFlowSignals, StateFlowStrategy, StateFlowType, Visibility,
};

/// The family's scope-qualifying ancestors. Re-exported rather than copied:
/// this list and `javascript::SCOPE_KINDS` were literal duplicates, and the
/// copy that mattered for a method's qualified name was the other one.
pub(crate) use super::javascript::SCOPE_KINDS;

/// Member names of a TS `enum_declaration`, as JSON objects
/// `{ "name": "...", "arity": "unit" }` (TS enum members carry no payload).
/// Stored in the entity's `metadata["variants"]`.
fn ts_enum_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        let name = match child.kind() {
            // `A = 1` form: the member name is the `name` field.
            "enum_assignment" => child
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string()),
            // Bare member: `A`.
            "property_identifier" => Some(node_text(child, source).to_string()),
            _ => None,
        };
        if let Some(name) = name {
            out.push(serde_json::json!({ "name": name, "arity": "unit" }));
        }
    }
    out
}

/// If a TS `type_alias_declaration`'s value is a `union_type` whose members are
/// ALL string-literal or plain-identifier types (the idiomatic TS "enum", e.g.
/// `type Color = 'Red' | 'Green'` or `type Dir = North | South`), return the
/// members as JSON objects `{ "name": "...", "arity": "unit" }` (mirroring
/// `ts_enum_variants`). A union with any other member kind (`string`, an object
/// type, a generic, etc.) is NOT an enum → returns an empty Vec (FP-averse).
fn ts_union_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let value = match node.child_by_field_name("value") {
        Some(v) => v,
        None => return Vec::new(),
    };
    if value.kind() != "union_type" {
        return Vec::new();
    }
    let mut out = Vec::new();
    // `A | B | C` parses LEFT-NESTED — the union_type's children are a nested
    // union_type plus the tail member — so flatten recursively. Any non-literal/
    // non-identifier member makes the whole alias NOT an enum (returns false).
    if ts_flatten_union(value, source, &mut out) {
        out
    } else {
        Vec::new()
    }
}

/// Collect a string-literal/identifier union's members into `out`, descending
/// into nested `union_type`s. Returns false (and leaves `out` to be discarded) if
/// ANY member is something else (`string`, a number/bool literal, an object type,
/// a generic, …) — that union is not an enum.
fn ts_flatten_union(
    union: tree_sitter::Node,
    source: &str,
    out: &mut Vec<serde_json::Value>,
) -> bool {
    // Explicit stack — a deeply-nested union (`A | (B | (C | …))`) would otherwise
    // recurse per level and overflow. Push members in REVERSE so LIFO pops them
    // left-to-right; a nested union_type expands in place (its members pushed
    // reversed on top), preserving member order in `out`.
    /// Push the members of union `n` onto `stack`, last first.
    fn seed<'a>(n: tree_sitter::Node<'a>, stack: &mut Vec<tree_sitter::Node<'a>>) {
        let mut cur = n.walk();
        let members: Vec<tree_sitter::Node<'a>> = n.named_children(&mut cur).collect();
        for m in members.into_iter().rev() {
            stack.push(m);
        }
    }
    let mut stack: Vec<tree_sitter::Node> = Vec::new();
    seed(union, &mut stack);
    while let Some(member) = stack.pop() {
        let name = match member.kind() {
            "union_type" => {
                seed(member, &mut stack);
                continue;
            }
            // `'Red'` / `"Red"` — a literal_type wrapping a `string` node.
            "literal_type" => match member.named_child(0) {
                Some(s) if s.kind() == "string" => node_text(s, source)
                    .trim_matches(|c| c == '\'' || c == '"')
                    .to_string(),
                // number/true/false/null literal — not an enum variant.
                _ => return false,
            },
            // `North` — a bare type reference.
            "type_identifier" => node_text(member, source).to_string(),
            // `string`, object types, generics, etc. → not an enum.
            _ => return false,
        };
        out.push(serde_json::json!({ "name": name, "arity": "unit" }));
    }
    true
}

/// Field/property names for a TS `interface_declaration` (body = object/interface
/// type, members `property_signature`) or `class_declaration`/`class`
/// (body = class body, members `public_field_definition`). Stored in
/// `metadata["fields"]`.
fn ts_type_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if matches!(
            child.kind(),
            "property_signature" | "public_field_definition"
        ) {
            if let Some(nn) = child.child_by_field_name("name") {
                if nn.kind() == "property_identifier" {
                    out.push(serde_json::Value::String(node_text(nn, source).to_string()));
                }
            }
        }
    }
    out
}

/// PUBLIC subset of `ts_type_fields` — the field/property NAMES that are visible
/// outside the type. Stored in `metadata["pub_fields"]` so the multilang
/// compile-repair directive can steer codegen toward accessors instead of
/// private fields.
///
/// * `interface_declaration` — every `property_signature` is public (TS
///   interface members carry no access modifiers), so `pub_fields == fields`.
/// * `class_declaration` / `class` — a `public_field_definition` is public
///   unless it carries a `private`/`protected` `accessibility_modifier` child;
///   ES `#private` fields (name kind `private_property_identifier`) are also
///   excluded because their name is not a `property_identifier`.
fn ts_pub_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if !matches!(
            child.kind(),
            "property_signature" | "public_field_definition"
        ) {
            continue;
        }
        // Name must be a plain `property_identifier`; `#field` names are
        // `private_property_identifier` and never public.
        let nn = match child.child_by_field_name("name") {
            Some(n) if n.kind() == "property_identifier" => n,
            _ => continue,
        };
        // `private`/`protected` accessibility modifier ⇒ not public. An explicit
        // `public` modifier (or none) stays public. Interface property_signatures
        // never carry one.
        let mut mcur = child.walk();
        let non_public = child.children(&mut mcur).any(|c| {
            c.kind() == "accessibility_modifier"
                && matches!(node_text(c, source), "private" | "protected")
        });
        if non_public {
            continue;
        }
        out.push(serde_json::Value::String(node_text(nn, source).to_string()));
    }
    out
}

/// Real visibility of a TS `method_definition`. TypeScript's default is public,
/// so ambiguous/unrecognised signals fall through to `Public` — a
/// SECURITY invariant: a consumer's rule gates on `visibility == "public"`, and a
/// false-Private would silently drop a finding.
///
/// * ES `#private` methods (`#method() {}`) carry a `private_property_identifier`
///   name field → Private.
/// * TS access modifiers: a `private`/`protected` `accessibility_modifier` child
///   maps to Private/Protected; an explicit `public` (or no modifier) → Public.
fn check_ts_visibility(node: tree_sitter::Node, source: &str) -> Visibility {
    if let Some(name) = node.child_by_field_name("name") {
        if name.kind() == "private_property_identifier" {
            return Visibility::Private;
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "accessibility_modifier" {
            return match node_text(child, source) {
                "private" => Visibility::Private,
                "protected" => Visibility::Protected,
                // "public" or anything unexpected → public (security default).
                _ => Visibility::Public,
            };
        }
    }
    Visibility::Public
}

/// Single-pass composite extraction: entities, imports, inheritance edges and
/// call edges from ONE tree traversal instead of four, then the JS-shared
/// route-registration post-pass once. Each fact family keeps its per-node
/// visitor (shared with the focused `extract_*` functions) — only the number
/// of traversals changes.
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
            // Inline-route identity map FIRST — same invariant as the JS
            // extractor: calls inside an inline callback attribute to the
            // `<route_handler#N>` entity the route pass emits.
            let anonymous =
                super::javascript::anonymous_callables(tree.root_node(), source, file_path);
            walk_tree(tree.root_node(), &mut |node| {
                entity_node(node, source, file_path, entities);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
                call_node(node, source, file_path, calls, &anonymous.names);
            });
            super::javascript::push_closures(&anonymous, source, file_path, entities);
        }
        None => {
            walk_tree(tree.root_node(), &mut |node| {
                entity_node(node, source, file_path, entities);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies);
            });
            let anonymous =
                super::javascript::anonymous_callables(tree.root_node(), source, file_path);
            super::javascript::push_closures(&anonymous, source, file_path, entities);
        }
    }
    super::javascript::apply_route_registrations(tree.root_node(), source, file_path, entities);
}

/// Extract function, class, interface, and enum definitions from a TypeScript/TSX parse tree.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        entity_node(node, source, file_path, entities);
    });
    let anonymous = super::javascript::anonymous_callables(tree.root_node(), source, file_path);
    super::javascript::push_closures(&anonymous, source, file_path, entities);

    // Route-registration handler linking is language-agnostic across the
    // JS/TS grammars — reuse the JavaScript implementation.
    super::javascript::apply_route_registrations(tree.root_node(), source, file_path, entities);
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
        // `struct_declaration` is ArkUI's component. It is a class in every way
        // this extractor cares about — a named type with fields and methods —
        // and reporting it as one is what lets an ArkTS screen be compared with
        // the Kotlin class it was ported from.
        "class_declaration" | "abstract_class_declaration" | "class" | "struct_declaration" => {
            push_ts_fielded_type(node, EntityKind::Class, source, file_path, entities)
        }
        // TypeScript-specific: interface declarations
        "interface_declaration" => {
            push_ts_fielded_type(node, EntityKind::Interface, source, file_path, entities)
        }
        // TypeScript-specific: enum declarations
        "enum_declaration" => push_ts_enum(node, source, file_path, entities),
        // TypeScript-specific: type alias declarations
        "type_alias_declaration" => push_ts_type_alias(node, source, file_path, entities),
        "method_definition" => push_ts_method(node, source, file_path, entities),
        // AN INTERFACE'S MEMBERS ARE DECLARATIONS. `interface Shape { area():
        // number }` declares `area`, and a call to it resolves there — it is
        // what the TypeScript compiler names for `s.area()`, and what a
        // language server answers. Without the entity, `--lsp` asked, got the
        // right file and line back, found no declaration starting there and
        // claimed nothing: 376 calls in ky's own source alone.
        //
        // `property_signature` counts only when its type is a function —
        // `scale: (by: number) => number` is callable and `name: string` is
        // not. A plain field is already reported in `metadata["fields"]`.
        "method_signature" => push_ts_method(node, source, file_path, entities),
        // AN ABSTRACT METHOD IS A DECLARATION TOO: `abstract addController(…):
        // void;` in `abstract class RootMenu` is what the checker names for
        // `root.addController(…)`. Without it the class declared no such
        // member, and the call was said to leave the tree.
        "abstract_method_signature" => push_ts_method(node, source, file_path, entities),
        "property_signature" if declares_a_function(node) => {
            push_ts_method(node, source, file_path, entities)
        }
        // Function declarations, callables bound to a property, and
        // `const f = () => …` have the same shape in both grammars.
        _ => super::javascript::entity_node(node, source, file_path, entities),
    }
}

/// Push a class or interface, with its field names in `metadata["fields"]`
/// and the public ones in `metadata["pub_fields"]`.
fn push_ts_fielded_type(
    node: tree_sitter::Node,
    entity_type: EntityKind,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    let fields = ts_type_fields(node, source);
    if !fields.is_empty() {
        metadata.insert("fields".to_string(), serde_json::Value::Array(fields));
    }
    let pub_fields = ts_pub_fields(node, source);
    if !pub_fields.is_empty() {
        metadata.insert(
            "pub_fields".to_string(),
            serde_json::Value::Array(pub_fields),
        );
    }
    let mut entity =
        super::javascript::js_type_entity(node, name, entity_type, metadata, source, file_path);
    if let Some(line) = the_first_decorator_line(node) {
        entity.line_number = entity.line_number.min(line);
    }
    entities.push(entity);
}

/// The line of the first decorator a class is written under.
///
/// `@Observed export class PageController` starts where the checker starts it,
/// at the decorator: every `new PageController(…)` of a decorated ArkUI class
/// was otherwise placed one line below the declaration the checker names.
fn the_first_decorator_line(node: tree_sitter::Node) -> Option<u32> {
    let holders = [
        Some(node),
        node.up().filter(|p| p.kind() == "export_statement"),
    ];
    holders
        .into_iter()
        .flatten()
        .flat_map(|holder| {
            let mut cursor = holder.walk();
            holder
                .children(&mut cursor)
                .filter(|c| c.kind() == "decorator")
                .map(|c| c.start_position().row as u32 + 1)
                .collect::<Vec<_>>()
        })
        .min()
}

/// Push an `enum`, with its members in `metadata["variants"]`.
fn push_ts_enum(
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
    let variants = ts_enum_variants(node, source);
    if !variants.is_empty() {
        metadata.insert("variants".to_string(), serde_json::Value::Array(variants));
    }
    entities.push(super::javascript::js_type_entity(
        node,
        name,
        EntityKind::Enum,
        metadata,
        source,
        file_path,
    ));
}

/// Push a `type` alias: an enum when it is a union of literals, an interface
/// otherwise.
fn push_ts_type_alias(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    // A string/identifier-literal union alias is the idiomatic TS
    // "enum" → emit as Enum with `variants`. Anything else stays
    // Interface (FP-averse: empty variants ⇒ not an enum).
    let variants = ts_union_variants(node, source);
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    let entity_type = if variants.is_empty() {
        EntityKind::Interface // type aliases closest to interface
    } else {
        metadata.insert("variants".to_string(), serde_json::Value::Array(variants));
        EntityKind::Enum
    };
    entities.push(super::javascript::js_type_entity(
        node,
        name,
        entity_type,
        metadata,
        source,
        file_path,
    ));
}

/// Push a method, with the visibility its access modifier gives it.
fn push_ts_method(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    if let Some(mut entity) =
        super::javascript::named_callable_entity(node, EntityKind::Method, source, file_path)
    {
        entity.visibility = check_ts_visibility(node, source);
        entities.push(entity);
    }
}

/// Does this `property_signature` hold a FUNCTION, and not a value?
///
/// `scale: (by: number) => number` and `run: () => void` are callable;
/// `name: string` is a field, and already reported as one.
///
/// AN INDEXED ACCESS DOES NOT COUNT, measured. `getUsername:
/// CollabInstance["getUsername"]` looks like a declaration of the same standing
/// as the one it points at, and eleven of excalidraw's `CollabAPI` members are
/// written that way. Accepting them named not one more call and moved
/// excalidraw's precision from 0.9931 to 0.9914: whether the member an indexed
/// access names is callable is not knowable from this file, so `theme:
/// AppState["theme"]` became a member too, and a few hundred such entities
/// crowded the name index.
fn declares_a_function(node: tree_sitter::Node) -> bool {
    node.child_by_field_name("type")
        .and_then(|annotation| annotation.named_child(0))
        .is_some_and(|written| is_a_function_type(written))
}

/// A function type as written: plain, in parentheses, one arm of a union
/// (`boolean | ((status: number) => boolean)`), or an object of call
/// signatures.
fn is_a_function_type(written: tree_sitter::Node) -> bool {
    match written.kind() {
        "function_type" => true,
        "parenthesized_type" => written.named_child(0).is_some_and(is_a_function_type),
        "union_type" => {
            let mut walk = written.walk();
            let arms: Vec<_> = written.named_children(&mut walk).collect();
            arms.into_iter().any(is_a_function_type)
        }
        _ => is_an_overloaded_function_type(written),
    }
}

/// `json: { <J = T>(): Promise<J>; (schema: S): Promise<...> }` — an object
/// type made only of call signatures is a function with several overloads,
/// written the one way TypeScript allows them on a property.
fn is_an_overloaded_function_type(written: tree_sitter::Node) -> bool {
    if written.kind() != "object_type" {
        return false;
    }
    let mut walk = written.walk();
    let members: Vec<_> = written.named_children(&mut walk).collect();
    !members.is_empty()
        && members
            .iter()
            .all(|m| m.kind() == "call_signature" || m.kind() == "comment")
}

/// Emit class-inheritance edges (`DependencyType::Extends`) for TypeScript: for
/// `class Sub extends Base implements A`, an edge from the subclass's
/// qualified_name to each base/interface name (the G22 consumer treats
/// extends/implements alike). Reads the `class_heritage` clause.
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
    if !matches!(
        node.kind(),
        "class_declaration" | "abstract_class_declaration" | "class" | "struct_declaration"
    ) {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = find_enclosing_scope(node, source, SCOPE_KINDS);
    let source_qn = qualified_name(file_path, scope.as_deref(), &name);
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if child.kind() != "class_heritage" {
            continue;
        }
        walk_tree(child, &mut |t| {
            if matches!(t.kind(), "type_identifier" | "identifier") {
                dependencies.push(Dependency::declared(
                    source_qn.clone(),
                    node_text(t, source).to_string(),
                    DependencyType::Extends,
                    DependencyStrength::Strong,
                ));
            }
        });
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

/// Per-node visitor behind [`extract_imports`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    super::javascript::import_node_loading_through(
        node,
        source,
        file_path,
        dependencies,
        &["require", "import"],
    );
}

/// Extract function call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let anonymous = super::javascript::anonymous_callables(tree.root_node(), source, file_path);
    walk_tree(tree.root_node(), &mut |node| {
        call_node(node, source, file_path, call_edges, &anonymous.names);
    });
}

/// `T["m"]` written as a type → the member path `T::m`.
///
/// TypeScript's indexed access type is the source naming a declaration: the type
/// and the member, both written. `renderAction: ActionManager["renderAction"]` is
/// how a method is handed to a component, and 77 of excalidraw's calls are one.
fn member_named_by_a_lookup(written: tree_sitter::Node, source: &str) -> Option<String> {
    let lookup = if written.kind() == "lookup_type" {
        written
    } else {
        crate::parser::first_of_kind(written, &["lookup_type"])?
    };
    let mut walk = lookup.walk();
    let parts: Vec<tree_sitter::Node> = lookup.named_children(&mut walk).collect();
    let owner = node_text(*parts.first()?, source).trim();
    // The member is a STRING LITERAL: `T["m"]`. A computed index — `T[keyof T]`,
    // `T[number]` — names no single member and gets no answer.
    let member = node_text(*parts.get(1)?, source).trim();
    let member = member
        .strip_prefix(['"', '\''])
        .and_then(|m| m.strip_suffix(['"', '\'']))?;
    if owner.is_empty() || member.is_empty() {
        return None;
    }
    Some(format!("{owner}::{member}"))
}

/// Every name a destructured parameter binds, with the type written beside it.
///
/// The keys come from the PATTERN and the types from the object type annotation,
/// matched by name — so a name the annotation does not mention gets nothing
/// rather than its neighbour's type.
fn each_destructured_type(
    pattern: tree_sitter::Node,
    source: &str,
    found: &mut Vec<(u32, u32, String, String)>,
) {
    let Some(region) = crate::parser::enclosing_region(
        pattern,
        &[
            "method_definition",
            "function_declaration",
            "arrow_function",
            "function_expression",
        ],
    ) else {
        return;
    };
    let Some(written) = pattern
        .up()
        .and_then(|p| crate::parser::first_of_kind(p, &["type_annotation"]))
        .and_then(|a| crate::parser::first_of_kind(a, &["object_type"]))
    else {
        return;
    };
    let keys = destructured_keys(pattern, source);
    let mut walk = written.walk();
    for signature in written.named_children(&mut walk) {
        if signature.kind() != "property_signature" {
            continue;
        }
        let Some(name) = signature.child_by_field_name("name") else {
            continue;
        };
        let name = node_text(name, source).to_string();
        if !keys.contains(&name) {
            continue;
        }
        let Some(annotation) = crate::parser::first_of_kind(signature, &["type_annotation"]) else {
            continue;
        };
        let named = crate::parser::bare_type_name(annotation, source)
            .or_else(|| member_named_by_a_lookup(annotation, source));
        if let Some(named) = named {
            found.push((region.0, region.1, name, named));
        }
    }
}

/// The names an object pattern binds, each as written.
fn destructured_keys(pattern: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut walk = pattern.walk();
    pattern
        .named_children(&mut walk)
        .filter_map(|child| match child.kind() {
            "shorthand_property_identifier_pattern" => Some(node_text(child, source).to_string()),
            "pair_pattern" => child
                .child_by_field_name("key")
                .map(|k| node_text(k, source).to_string()),
            _ => None,
        })
        .collect()
}

/// Every name whose TYPE the source writes, with the region it holds in.
///
/// TypeScript writes it as an annotation — `r: Reader`, `const w: Writer`,
/// `private g: Gson` — and a class field reaches every method of the class.
/// `const w = make()` carries no annotation and contributes nothing.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let region = match node.kind() {
            "required_parameter" | "optional_parameter" => crate::parser::enclosing_region(
                node,
                &[
                    "method_definition",
                    "function_declaration",
                    "arrow_function",
                    "function_expression",
                ],
            ),
            // A DESTRUCTURED PARAMETER writes one type per name, inside an
            // object type: `({ renderAction }: { renderAction:
            // ActionManager["renderAction"] })`. Read as one annotation it has
            // no type at all, and the names it binds had none either.
            "object_pattern" => {
                each_destructured_type(node, source, &mut found);
                return;
            }
            "variable_declarator" => {
                crate::parser::enclosing_region(node, &["statement_block", "program"])
            }
            "public_field_definition" => crate::parser::enclosing_region(node, &["class_body"]),
            _ => return,
        };
        // `#options` IS A FIELD. Its name node is a `private_property_identifier`,
        // which neither list here accepted, so a class's private fields had no
        // written type at all — and `this.#options.throwHttpErrors(…)` arrived as
        // the bare word `throwHttpErrors`. ky writes `this.#…` on 251 lines of one
        // file. The name is kept AS WRITTEN, `#` and all, because that is what the
        // callee text the resolver reads contains.
        let (Some(region), Some(name)) = (
            region,
            crate::parser::first_of_kind(
                node,
                &[
                    "identifier",
                    "property_identifier",
                    "private_property_identifier",
                ],
            ),
        ) else {
            return;
        };
        // `const ky = new Ky(...)` WRITES ITS TYPE on the right of the `=`,
        // as plainly as `const ky: Ky` does on the left. Reading only the left
        // left 726 of ky's calls with no receiver type at all.
        let named = crate::parser::first_of_kind(node, &["type_annotation"])
            .and_then(|written| {
                crate::parser::bare_type_name(written, source)
                    .or_else(|| member_named_by_a_lookup(written, source))
            })
            .or_else(|| crate::parser::constructed_type_name(node, source));
        let Some(named) = named else {
            return;
        };
        found.push((
            region.0,
            region.1,
            node_text(name, source).to_string(),
            named,
        ));
    });
    found.extend(what_refs_hold(tree, source));
    found.extend(what_instanceof_narrows(tree, source));
    found
}

/// `if (menu instanceof MenuGroup) { menu.sort(); }`: inside the block, `menu`
/// is a `MenuGroup`, whatever it was declared as. The row covers the block
/// only, and the narrowest row wins, so the declaration still types `menu`
/// everywhere else. Read as the declared `SettingsBaseMenu`, which declares no
/// `sort`, the call was said to leave the tree.
fn what_instanceof_narrows(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "if_statement" {
            return;
        }
        let (Some(condition), Some(block)) = (
            node.child_by_field_name("condition"),
            node.child_by_field_name("consequence"),
        ) else {
            return;
        };
        let test = if condition.kind() == "parenthesized_expression" {
            condition.named_child(0)
        } else {
            Some(condition)
        };
        let Some(test) = test.filter(|t| t.kind() == "binary_expression") else {
            return;
        };
        let instanceof = test
            .child_by_field_name("operator")
            .is_some_and(|op| node_text(op, source) == "instanceof");
        let (Some(left), Some(right)) = (
            test.child_by_field_name("left"),
            test.child_by_field_name("right"),
        ) else {
            return;
        };
        if instanceof && left.kind() == "identifier" && right.kind() == "identifier" {
            found.push((
                block.start_position().row as u32 + 1,
                block.end_position().row as u32 + 1,
                node_text(left, source).to_string(),
                node_text(right, source).to_string(),
            ));
        }
    });
    found
}

/// React's `useRef`: `const cells = useRef(new Map())` makes `cells.current`
/// a `Map`, and `useRef<i18n | null>(null)` an `i18n`. A row for
/// `cells.current` over the block, and one for each `const x =
/// cells.current` in it. Only where the file imports `useRef` from React.
fn what_refs_hold(tree: &tree_sitter::Tree, source: &str) -> Vec<(u32, u32, String, String)> {
    let mut from_react = false;
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        from_react |= node.kind() == "import_statement"
            && node.child_by_field_name("source").is_some_and(|m| {
                matches!(
                    node_text(m, source).trim_matches(['"', '\'']),
                    "react" | "preact/hooks" | "preact/compat"
                )
            })
            && node_text(node, source).contains("useRef");
    });
    if !from_react {
        return Vec::new();
    }
    let mut refs = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let Some(region) = (node.kind() == "variable_declarator")
            .then(|| crate::parser::enclosing_region(node, &["statement_block", "program"]))
            .flatten()
        else {
            return;
        };
        let (Some(name), Some(value)) = (
            node.child_by_field_name("name")
                .filter(|n| n.kind() == "identifier"),
            node.child_by_field_name("value"),
        ) else {
            return;
        };
        if let Some(held) = the_type_a_ref_holds(value, source) {
            refs.push((
                region.0,
                region.1,
                format!("{}.current", node_text(name, source)),
                held,
            ));
        }
    });
    let mut found = refs.clone();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let (Some(name), Some(value)) = (
            node.child_by_field_name("name")
                .filter(|n| node.kind() == "variable_declarator" && n.kind() == "identifier"),
            node.child_by_field_name("value"),
        ) else {
            return;
        };
        let line = node.start_position().row as u32 + 1;
        let read = node_text(value, source);
        let Some((_, end, _, held)) = refs
            .iter()
            .find(|(start, end, path, _)| *path == read && *start <= line && line <= *end)
        else {
            return;
        };
        found.push((
            line,
            *end,
            node_text(name, source).to_string(),
            held.clone(),
        ));
    });
    found
}

/// `useRef<T>(…)` or `useRef(new T(…))`: the `T`.
fn the_type_a_ref_holds(value: tree_sitter::Node, source: &str) -> Option<String> {
    value
        .child_by_field_name("function")
        .filter(|f| value.kind() == "call_expression" && node_text(*f, source) == "useRef")?;
    if let Some(arguments) = value.child_by_field_name("type_arguments") {
        let mut cursor = arguments.walk();
        let given: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
        return match given.as_slice() {
            [one] => crate::parser::bare_type_name(*one, source),
            _ => None,
        };
    }
    let first = value.child_by_field_name("arguments")?.named_child(0)?;
    let created = first
        .child_by_field_name("constructor")
        .filter(|_| first.kind() == "new_expression")?;
    crate::parser::bare_type_name(created, source)
}

/// Per-node visitor behind [`extract_calls`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    anonymous: &std::collections::HashMap<(usize, usize), String>,
) {
    // `@dec` IS A CALL, in TypeScript as in Python: applying a decorator
    // invokes it when the declaration is evaluated. `@factory(1)` is already a
    // `call_expression` and is handled by the same arm, so taking its
    // expression here too would count one call twice.
    // `new Thing()` IS a call — to the type's constructor — and it is how a
    // TypeScript file depends on a class. It used to reach only
    // `argument_flows`, so a tree that constructs its collaborators and calls
    // nothing else had an empty call graph. Python and Rust have always had
    // these edges, because neither spells construction with a keyword.
    let called = match node.kind() {
        "call_expression" => node.child_by_field_name("function"),
        "new_expression" => node.child_by_field_name("constructor"),
        "decorator" => node
            .named_child(0)
            .filter(|expression| expression.kind() != "call_expression"),
        _ => None,
    };
    {
        if let Some(func_node) = called {
            let built = super::javascript::callee_written(func_node, source, anonymous);
            let callee_text = built.as_str();
            if matches!(callee_text, "require" | "import") {
                return; // a module specifier, not a call to anything named
            }
            // `new ` KEPT — see the note in the Java extractor. It is
            // stripped again before the name is published.
            let callee = if node.kind() == "new_expression" {
                format!("new {callee_text}")
            } else {
                callee_text.to_string()
            };
            // A FUNCTION EXPRESSION IS A CALLABLE HERE TOO, as it is in
            // JavaScript: `m: function () { this.k(); }` in an object literal
            // was the caller of the method that writes the literal, whose
            // class `this` then named.
            let caller = crate::parser::find_enclosing_function_or_route_qualified(
                node,
                source,
                file_path,
                super::javascript::CALLABLE_KINDS,
                "name",
                SCOPE_KINDS,
                anonymous,
            )
            .unwrap_or_else(|| format!("{}::<module>", file_path));

            call_edges.push(CallEdge {
                caller,
                callee,
                file_path: file_path.to_string(),
                // The CONSTRUCTOR's own line for a `new`, which is where the
                // name is written and where every other call is filed.
                line_number: super::call_site_line(if node.kind() == "new_expression" {
                    func_node
                } else {
                    node
                }),
                resolution: None,
                resolved_by: None,
                placed_by: None,
                wrote: None,
                // THE COLUMN TOO, so a binding written earlier on the same
                // line — `for (const hook of hooks) hook()` — is seen.
                column: Some(super::call_site_column(
                    if node.kind() == "new_expression" {
                        func_node
                    } else {
                        node
                    },
                )),
                declaration_line: None,
                open_reason: None,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// State-Flow Extraction for TypeScript / TSX
// ---------------------------------------------------------------------------
//
// Two strategies coexist:
//   * Evidence (default): principle-based, requires explicit signals before
//     emitting a point. Targets idioms from Express, NestJS, Koa, Hono.
//   * Inversion (opt-in): heuristic, emits member-assignment candidates broadly.
//
// Out of scope (deferred):
//   * Reflect-metadata custom decorators — we only match the common NestJS set.
//   * InversifyJS / typedi DI graphs.
//   * Fastify request decoration (addHook/decorateRequest). Shares shape with
//     Express mutation but would need framework-specific key tracking.
//   * Remix/Next.js loader state.
// ---------------------------------------------------------------------------

const FN_NODE_KINDS: &[&str] = &[
    "function_declaration",
    "method_definition",
    "arrow_function",
    "function",
    "function_expression",
];

/// Enclosing function qualified name, with a module fallback: a closure or
/// route callback of `anonymous` where one is around `node`.
fn enclosing_fn(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    anonymous: &std::collections::HashMap<(usize, usize), String>,
) -> String {
    super::find_enclosing_function_qualified_through(
        node,
        (source, file_path),
        (FN_NODE_KINDS, "name", SCOPE_KINDS),
        anonymous,
    )
    .unwrap_or_else(|| format!("{}::<module>", file_path))
}

/// Return true if `text` contains an `as any` cast (with or without parens).
fn contains_as_any(text: &str) -> bool {
    // Rough token-aware check: match `as any` outside of an identifier context.
    // Works for `(req as any).foo` and `req as any`.
    let t = text;
    let mut i = 0;
    while let Some(pos) = t[i..].find("as any") {
        let at = i + pos;
        let before_ok = at == 0
            || !t.as_bytes()[at - 1].is_ascii_alphanumeric() && t.as_bytes()[at - 1] != b'_';
        let after_at = at + "as any".len();
        let after_ok = after_at == t.len()
            || !t.as_bytes()[after_at].is_ascii_alphanumeric() && t.as_bytes()[after_at] != b'_';
        if before_ok && after_ok {
            return true;
        }
        i = at + 1;
    }
    false
}

/// Find the identifier that is the root of a member expression like `req.user` or `(req as any).foo`.
/// Returns the identifier text, whether the root was wrapped in an `as any` cast, and the
/// member name (the `.foo` part).
fn member_root_and_field<'a>(
    node: tree_sitter::Node<'a>,
    source: &'a str,
) -> Option<(String, bool, String)> {
    // node is expected to be a member_expression
    let object = node.child_by_field_name("object")?;
    let property = node.child_by_field_name("property")?;
    let field = node_text(property, source).to_string();
    let (root, any_cast) = unwrap_as_any_cast(object, source);
    Some((root, any_cast, field))
}

/// If `node` is a parenthesized `as any` cast around an identifier, return (ident, true).
/// Otherwise return (node_text, false).
fn unwrap_as_any_cast<'a>(node: tree_sitter::Node<'a>, source: &'a str) -> (String, bool) {
    let text = node_text(node, source).trim().to_string();
    if contains_as_any(&text) {
        // Pull out the leading identifier (very simple extraction; good enough for heuristics).
        let head: String = text
            .chars()
            .skip_while(|c| *c == '(')
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !head.is_empty() {
            return (head, true);
        }
    }
    (text, false)
}

/// Strip any leading parameter DECORATORS from a parameter's source text.
///
/// NestJS writes its handlers `handle(@Req() req: Request)` — the decorator is
/// the framework's own idiom, and it sits exactly where the parameter name is
/// looked for. Left in place, the name is never found, so a NestJS controller
/// reports no request state at all while the same code without the decorator
/// reports it fine.
fn strip_param_decorators(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(after_at) = rest.strip_prefix('@') {
        // Skip the decorator's name, then its argument list if it has one.
        let name_end = after_at
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(after_at.len());
        let after_name = after_at[name_end..].trim_start();
        rest = match after_name.strip_prefix('(') {
            Some(args) => match args.find(')') {
                Some(close) => args[close + 1..].trim_start(),
                None => return rest,
            },
            None => after_name,
        };
    }
    rest
}

/// Look up the TS type annotation (if any) for a parameter named `param_name`
/// in the enclosing function. Returns (has_explicit_type, type_text).
fn lookup_param_type(
    node: tree_sitter::Node,
    source: &str,
    param_name: &str,
) -> (bool, Option<String>) {
    let mut current = node.up();
    while let Some(parent) = current {
        if FN_NODE_KINDS.contains(&parent.kind()) {
            if let Some(params) = parent.child_by_field_name("parameters") {
                let mut cursor = params.walk();
                for p in params.children(&mut cursor) {
                    let ptxt = node_text(p, source);
                    // "req: Request" or "(req: Request)" style — we look for the literal
                    // identifier at the start of the parameter, then check for a `:` annotation.
                    let trimmed = strip_param_decorators(ptxt)
                        .trim_start_matches(|c: char| c == '(' || c.is_whitespace());
                    if let Some(rest) = trimmed.strip_prefix(param_name) {
                        let rest = rest.trim_start();
                        if let Some(after_colon) = rest.strip_prefix(':') {
                            let type_txt = after_colon.trim().to_string();
                            // Bare `any` doesn't count.
                            if type_txt.starts_with("any") || type_txt == "any" {
                                return (false, Some(type_txt));
                            }
                            return (true, Some(type_txt));
                        }
                        return (false, None);
                    }
                }
            }
            return (false, None);
        }
        current = parent.up();
    }
    (false, None)
}

/// True if the enclosing class has a NestJS-ish decorator (Controller/Injectable/UseGuards).
fn inside_nestjs_class(node: tree_sitter::Node, source: &str) -> bool {
    let mut current = node.up();
    while let Some(parent) = current {
        if matches!(
            parent.kind(),
            "class_declaration" | "abstract_class_declaration" | "class" | "struct_declaration"
        ) {
            let txt = node_text(parent, source);
            if txt.contains("@Controller")
                || txt.contains("@Injectable")
                || txt.contains("@UseGuards")
                || txt.contains("@Module")
            {
                return true;
            }
        }
        current = parent.up();
    }
    false
}

/// TypeScript Evidence state-flow extractor.
///
/// Covers (first-pass):
///   * Express mutation: `req.user = x`, `(req as any).foo = x`
///   * Express header read: `req.headers['x-foo']`, `req.get('X-Foo')`
///   * NestJS parameter decorators: `@Headers('x-foo')`, `@User()`, `@CurrentUser()`
///   * Koa: `ctx.state.foo = x` (inject), `ctx.state.foo` (extract)
///   * Hono: `c.set('user', x)` / `c.get('user')` / `c.req.header('X-Foo')`
pub fn extract_state_flow_evidence(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    extract_state_flow_evidence_with_extra(tree, source, file_path, None, state_flow_points);
}

/// Variant of `extract_state_flow_evidence` that accepts an additional set of
/// type names known to be Request-shaped from OTHER files in the workspace.
/// Used by the analyzer's cross-file promotion pass so a handler typed with
/// `AuthedRequest` (declared in a sibling file) still gets Extract emission.
pub fn extract_state_flow_evidence_with_extra(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    extra_request_shaped: Option<&std::collections::HashSet<String>>,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let anonymous = super::javascript::anonymous_callables(tree.root_node(), source, file_path);
    let mut collector = TsEvidenceCollector {
        source,
        file_path,
        anonymous: &anonymous.names,
        seen: std::collections::HashSet::new(),
        points: state_flow_points,
        // First pass: collect user-defined interfaces/types that look like a
        // Request shape (≥2 of headers/body/params/query/...). Used as a
        // fallback when a parameter type isn't in the framework whitelist.
        local_shaped: collect_request_shaped_interfaces(tree, source),
        extra_request_shaped,
    };

    // walk_tree_with_parent: the member handler reads the parent in O(1) —
    // `node.up()` per member node was O(depth), i.e. O(N²) on a deep chain.
    crate::parser::walk_tree_with_parent(tree.root_node(), &mut |node, node_parent| {
        collector.visit(node, node_parent)
    });

    // ---------- NestJS @Headers('x-foo') / @User() / @CurrentUser() parameter decorators ----------
    extract_nestjs_decorators(
        tree,
        (source, file_path),
        &anonymous.names,
        state_flow_points,
    );
}

/// Receivers whose `.get('X-Foo')` reads a request header (Express, Koa).
const HEADER_GETTER_RECEIVERS: &[&str] = &["req", "request", "ctx"];

/// Source spellings of a request's header map, as indexed by
/// `req.headers['x-foo']`.
const REQUEST_HEADER_MAPS: &[&str] = &[
    "req.headers",
    "request.headers",
    "ctx.request.header",
    "ctx.headers",
];

/// The characters a type name's head ends at: generic arguments, a union or
/// intersection, an array suffix, a function type.
const TYPE_HEAD_END: &[char] = &['<', '|', '&', '[', '('];

/// The two quote characters a TypeScript string literal is written between.
const TS_QUOTES: &[char] = &['\'', '"'];

/// What the Evidence strategy carries while it visits one file.
struct TsEvidenceCollector<'s> {
    /// The file's source text.
    source: &'s str,
    /// Path the points are reported under.
    file_path: &'s str,
    /// The file's closures and route callbacks: see
    /// `javascript::anonymous_callables`.
    anonymous: &'s std::collections::HashMap<(usize, usize), String>,
    /// `(line, rule, key)` already emitted, so one expression reached twice
    /// gives one point.
    seen: std::collections::HashSet<(u32, String, String)>,
    /// Where the points go.
    points: &'s mut Vec<StateFlowPoint>,
    /// Request-shaped types declared in this file.
    local_shaped: std::collections::HashSet<String>,
    /// Request-shaped types declared in other files and imported here.
    extra_request_shaped: Option<&'s std::collections::HashSet<String>>,
}

impl TsEvidenceCollector<'_> {
    /// Per-node visitor: each node kind carries one family of patterns.
    fn visit(&mut self, node: tree_sitter::Node, node_parent: Option<tree_sitter::Node>) {
        match node.kind() {
            // ---------- Inject / Extract via member assignment & read ----------
            "assignment_expression" => self.visit_assignment(node),
            // ---------- Member read (Extract) ----------
            "member_expression" => self.visit_member_read(node, node_parent),
            // ---------- Call-based patterns: Hono c.set/c.get/c.req.header, Express req.get ----------
            "call_expression" => self.visit_call(node),
            // ---------- HeaderRead via subscript: req.headers['x-foo'] ----------
            "subscript_expression" => self.visit_header_subscript(node),
            _ => {}
        }
    }

    /// Push a point, unless the same rule already reported `key` on this line.
    fn emit(
        &mut self,
        node: tree_sitter::Node,
        flow_type: StateFlowType,
        rule: &str,
        key: String,
        signals: StateFlowSignals,
    ) {
        let line = node.start_position().row as u32 + 1;
        let dkey = (line, rule.to_string(), key.clone());
        if self.seen.insert(dkey) {
            self.points.push(StateFlowPoint {
                flow_type,
                type_name: key,
                file_path: self.file_path.to_string(),
                line_number: line,
                enclosing_function: enclosing_fn(
                    node,
                    (self.source, self.file_path),
                    self.anonymous,
                ),
                signals,
            });
        }
    }

    /// `ctx.state.foo = x` (Koa) and `req.user = x` (Express / NestJS).
    fn visit_assignment(&mut self, node: tree_sitter::Node) {
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        if left.kind() != "member_expression" {
            return;
        }
        let Some((root, any_cast, field)) = member_root_and_field(left, self.source) else {
            return;
        };
        // Koa: ctx.state.foo = x
        //   left = member_expression(object = ctx.state, property = foo)
        if root == "ctx" && field == "state" {
            // This is just `ctx.state = …` (rare); ignore.
            return;
        }
        if is_ctx_state_member(left, self.source) {
            let key = extract_ctx_state_key(left, self.source);
            self.emit(
                node,
                StateFlowType::Inject,
                "inject_koa",
                key,
                typed_framework_signals(),
            );
        } else if is_request_param(&root, node, self.source) {
            // Express / NestJS: req.user = x
            let (has_type, inside_framework) = self.request_type_evidence(node, &root);
            let signals = evidence_signals(has_type, inside_framework, any_cast);
            self.emit(node, StateFlowType::Inject, "inject_req", field, signals);
        }
    }

    /// `ctx.state.foo` (Koa) and `req.user` (Express / NestJS) reads.
    fn visit_member_read(
        &mut self,
        node: tree_sitter::Node,
        node_parent: Option<tree_sitter::Node>,
    ) {
        // Skip if this member_expression is the LHS of an assignment — handled above.
        if let Some(parent) = node_parent {
            if member_is_write_or_callee(node, parent) {
                return;
            }
        }
        let Some((root, any_cast, field)) = member_root_and_field(node, self.source) else {
            return;
        };
        if is_ctx_state_member(node, self.source) {
            let key = extract_ctx_state_key(node, self.source);
            self.emit(
                node,
                StateFlowType::Extract,
                "extract_koa",
                key,
                typed_framework_signals(),
            );
        } else if is_request_param(&root, node, self.source) {
            self.emit_request_read(node, &root, any_cast, field);
        }
    }

    /// A read of `field` off a request parameter named `root`.
    fn emit_request_read(
        &mut self,
        node: tree_sitter::Node,
        root: &str,
        any_cast: bool,
        field: String,
    ) {
        // Skip noisy reads like `req.headers`, `req.body`, `req.url` — these are
        // framework built-ins, not user state. Similarly `req.params`, `req.query`.
        if is_builtin_request_field(&field) {
            return;
        }
        // Only treat as Extract if we have a framework signal
        // (explicit Request type OR any-cast OR NestJS class OR
        // user-defined Request-shaped interface).
        let (has_type, inside_framework) = self.request_type_evidence(node, root);
        if !inside_framework && !any_cast {
            return;
        }
        let signals = evidence_signals(has_type, inside_framework, any_cast);
        self.emit(node, StateFlowType::Extract, "extract_req", field, signals);
    }

    /// `(has_explicit_type, inside_typed_framework)` for the request parameter
    /// `root`: its annotation, and whether a NestJS class, a framework Request
    /// type or a Request-shaped user type puts it inside a framework.
    fn request_type_evidence(&self, node: tree_sitter::Node, root: &str) -> (bool, bool) {
        let (has_type, type_txt) = lookup_param_type(node, self.source, root);
        let in_nest = inside_nestjs_class(node, self.source);
        let inside_framework = in_nest
            || type_txt
                .as_deref()
                .map(|t| is_framework_request_type(t) || self.is_user_request_type(t))
                .unwrap_or(false);
        (has_type, inside_framework)
    }

    /// Whether `ty` names a Request-shaped type declared in this file or
    /// imported from one.
    fn is_user_request_type(&self, ty: &str) -> bool {
        if ty.is_empty() {
            return false;
        }
        let last = type_name_last_segment(ty);
        self.local_shaped.contains(last)
            || self
                .extra_request_shaped
                .map(|s| s.contains(last))
                .unwrap_or(false)
    }

    /// Hono's context calls, then a request header getter.
    fn visit_call(&mut self, node: tree_sitter::Node) {
        let Some(func_node) = node.child_by_field_name("function") else {
            return;
        };
        match node_text(func_node, self.source) {
            // Hono: c.set('k', v) / c.get('k')
            "c.set" => self.emit_hono(node, StateFlowType::Inject, "hono_set"),
            "c.get" => self.emit_hono(node, StateFlowType::Extract, "hono_get"),
            // Hono: c.req.header('X-Foo')
            "c.req.header" => self.emit_hono(node, StateFlowType::HeaderRead, "hono_header"),
            func_text => self.visit_request_get(node, func_text),
        }
    }

    /// A Hono context call keyed by its first string argument.
    fn emit_hono(&mut self, node: tree_sitter::Node, flow_type: StateFlowType, rule: &str) {
        if let Some(key) = first_string_arg(node, self.source) {
            self.emit(node, flow_type, rule, key, typed_framework_signals());
        }
    }

    /// Express/Koa: req.get('X-Foo') / ctx.get('X-Foo')
    fn visit_request_get(&mut self, node: tree_sitter::Node, func_text: &str) {
        let Some((obj, field)) = split_member(func_text) else {
            return;
        };
        if field != "get" || !HEADER_GETTER_RECEIVERS.contains(&obj) {
            return;
        }
        let Some(key) = first_string_arg(node, self.source) else {
            return;
        };
        // Filter out non-header get() calls by only accepting values that
        // look like header names (contain '-' or start with X-/Content-).
        if looks_like_header(&key) {
            let signals = typed_framework_signals();
            self.emit(
                node,
                StateFlowType::HeaderRead,
                "req_get_header",
                key,
                signals,
            );
        }
    }

    /// `req.headers['x-foo']` with a quoted key.
    fn visit_header_subscript(&mut self, node: tree_sitter::Node) {
        let Some(obj_node) = node.child_by_field_name("object") else {
            return;
        };
        if !REQUEST_HEADER_MAPS.contains(&node_text(obj_node, self.source)) {
            return;
        }
        let Some(idx) = node.child_by_field_name("index") else {
            return;
        };
        if let Some(key) = quoted_literal(node_text(idx, self.source).trim()) {
            let signals = typed_framework_signals();
            self.emit(node, StateFlowType::HeaderRead, "header_sub", key, signals);
        }
    }
}

/// Whether a `member_expression` is the target of an assignment or the callee
/// of a call — neither is a read of state.
fn member_is_write_or_callee(node: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "assignment_expression" => {
            parent.child_by_field_name("left").map(|n| n.id()) == Some(node.id())
        }
        // Skip if it's the callee of a call_expression (call edges handle that case).
        "call_expression" => {
            parent.child_by_field_name("function").map(|n| n.id()) == Some(node.id())
        }
        _ => false,
    }
}

/// Signals of an Evidence point, from what is known about the request it
/// touches. The key is always a literal.
fn evidence_signals(
    has_explicit_type: bool,
    inside_typed_framework: bool,
    escapes_via_any_cast: bool,
) -> StateFlowSignals {
    StateFlowSignals {
        has_explicit_type,
        key_is_string_literal: true,
        inside_typed_framework,
        matched_to_counterpart: false,
        escapes_via_any_cast,
        strategy: StateFlowStrategy::Evidence,
        match_tier: MatchTier::None,
    }
}

/// Signals of a point read through a framework's own API (Koa `ctx.state`,
/// Hono's context, a header lookup): typed and inside the framework.
fn typed_framework_signals() -> StateFlowSignals {
    evidence_signals(true, true, false)
}

/// Scan method parameters for NestJS parameter decorators (@Headers, @User, @CurrentUser).
fn extract_nestjs_decorators(
    tree: &tree_sitter::Tree,
    (source, file_path): (&str, &str),
    anonymous: &std::collections::HashMap<(usize, usize), String>,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "method_definition" && node.kind() != "function_declaration" {
            return;
        }
        let Some(params) = node.child_by_field_name("parameters") else {
            return;
        };
        let in_nest = inside_nestjs_class(node, source);
        let enclosing = enclosing_fn(node, (source, file_path), anonymous);
        let mut cursor = params.walk();
        for p in params.children(&mut cursor) {
            if let Some((flow_type, key)) = nestjs_decorator_key(node_text(p, source)) {
                state_flow_points.push(StateFlowPoint {
                    flow_type,
                    type_name: key,
                    file_path: file_path.to_string(),
                    line_number: p.start_position().row as u32 + 1,
                    enclosing_function: enclosing.clone(),
                    signals: evidence_signals(true, in_nest, false),
                });
            }
        }
    });
}

/// The point a decorated parameter's source text declares, if its decorator
/// is one NestJS uses to hand a handler request state.
fn nestjs_decorator_key(txt: &str) -> Option<(StateFlowType, String)> {
    // Crude parser for `@Decorator('arg') ident: Type`.
    let t = txt.trim();
    if !t.starts_with('@') {
        return None;
    }
    // @Headers('x-foo') ident: string → HeaderRead
    if let Some(key) = t.strip_prefix("@Headers").and_then(first_paren_string) {
        return Some((StateFlowType::HeaderRead, key));
    }
    // @User() / @CurrentUser() → Extract with key=user
    if t.starts_with("@User(") || t.starts_with("@CurrentUser(") {
        return Some((StateFlowType::Extract, "user".to_string()));
    }
    None
}

/// TypeScript Inversion state-flow extractor (heuristic, higher recall).
///
/// Emits an Inject for every member-assignment where the root identifier is a
/// function parameter. No type checking, no framework gating. Extracts are
/// emitted for parameter member reads whose field matches an Inject field.
pub fn extract_state_flow_inversion(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut seen: std::collections::HashSet<(u32, String, String)> =
        std::collections::HashSet::new();
    let mut injected_fields: std::collections::HashSet<String> = std::collections::HashSet::new();
    let anonymous = super::javascript::anonymous_callables(tree.root_node(), source, file_path);
    let at = (source, file_path, &anonymous.names);

    // First pass: all param.foo = x → Inject
    walk_tree(tree.root_node(), &mut |node| {
        let Some((field, any_cast)) = param_member_write(node, source) else {
            return;
        };
        let line = node.start_position().row as u32 + 1;
        let dkey = (line, "inv_inject".to_string(), field.clone());
        if seen.insert(dkey) {
            injected_fields.insert(field.clone());
            let point = inversion_point(node, StateFlowType::Inject, field, any_cast, at);
            state_flow_points.push(point);
        }
    });

    // Second pass: param.foo reads where foo is in the injected set → Extract
    walk_tree(tree.root_node(), &mut |node| {
        let Some((field, any_cast)) = param_member_read(node, source, &injected_fields) else {
            return;
        };
        let line = node.start_position().row as u32 + 1;
        let dkey = (line, "inv_extract".to_string(), field.clone());
        if seen.insert(dkey) {
            let point = inversion_point(node, StateFlowType::Extract, field, any_cast, at);
            state_flow_points.push(point);
        }
    });
}

/// `(field, any_cast)` of `param.field = x`, where `param` is a parameter of
/// the enclosing function.
fn param_member_write(node: tree_sitter::Node, source: &str) -> Option<(String, bool)> {
    if node.kind() != "assignment_expression" {
        return None;
    }
    let left = node.child_by_field_name("left")?;
    if left.kind() != "member_expression" {
        return None;
    }
    let (root, any_cast, field) = member_root_and_field(left, source)?;
    if !is_any_function_param(&root, node, source) {
        return None;
    }
    Some((field, any_cast))
}

/// `(field, any_cast)` of a `param.field` read whose field some parameter
/// assignment injected, and which is not a request built-in.
fn param_member_read(
    node: tree_sitter::Node,
    source: &str,
    injected_fields: &std::collections::HashSet<String>,
) -> Option<(String, bool)> {
    if node.kind() != "member_expression" {
        return None;
    }
    if let Some(parent) = node.up() {
        if member_is_write_or_callee(node, parent) {
            return None;
        }
    }
    let (root, any_cast, field) = member_root_and_field(node, source)?;
    if !is_any_function_param(&root, node, source) {
        return None;
    }
    if !injected_fields.contains(&field) {
        return None;
    }
    if is_builtin_request_field(&field) {
        return None;
    }
    Some((field, any_cast))
}

/// A point found by the Inversion strategy: no type or framework evidence,
/// only the any-cast.
fn inversion_point(
    node: tree_sitter::Node,
    flow_type: StateFlowType,
    field: String,
    any_cast: bool,
    (source, file_path, anonymous): (
        &str,
        &str,
        &std::collections::HashMap<(usize, usize), String>,
    ),
) -> StateFlowPoint {
    StateFlowPoint {
        flow_type,
        type_name: field,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        enclosing_function: enclosing_fn(node, (source, file_path), anonymous),
        signals: StateFlowSignals {
            has_explicit_type: false,
            key_is_string_literal: true,
            inside_typed_framework: false,
            matched_to_counterpart: false,
            escapes_via_any_cast: any_cast,
            strategy: StateFlowStrategy::Inversion,
            match_tier: MatchTier::None,
        },
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Whether `f` is a property every framework request carries (`headers`,
/// `body`, `url`, …) rather than state an application put there.
fn is_builtin_request_field(f: &str) -> bool {
    matches!(
        f,
        "headers"
            | "header"
            | "body"
            | "url"
            | "method"
            | "params"
            | "query"
            | "cookies"
            | "path"
            | "ip"
            | "hostname"
            | "protocol"
            | "req"
            | "res"
    )
}

/// Set of field names that identify a Request-shaped user type. An interface
/// or type alias is considered Request-shaped when it declares at least two
/// of these members.
const REQUEST_SHAPE_FIELDS: &[&str] = &[
    "headers", "body", "params", "query", "url", "method", "cookies", "get", "user", "session",
    "ip", "path",
];

/// What a TypeScript file imports from one module specifier. Symbols are kept as
/// `(exported, local)` so promotion can use the LOCAL binding — the name that
/// actually appears in this file's type annotations (`import { A as B }` → the
/// annotation says `B`, not `A`).
#[derive(Default, Clone)]
pub struct ModuleImports {
    /// `(exported name, local binding)` per named import. `local == exported`
    /// when there is no alias. Covers `import type { A as B }` — the `type`
    /// keyword does not change the AST shape.
    pub named: Vec<(String, String)>,
    /// A namespace import (`import * as ns`) pulls in every export, reachable as
    /// `ns.<ExportedName>` — the annotation strips the `ns.` prefix, so the
    /// EXPORTED names are what match.
    pub namespace: bool,
    /// Local binding of a namespace import (`import * as ns` → `ns`), if any —
    /// the receiver through which `ns.x()` calls resolve.
    pub namespace_local: Option<String>,
    /// Local binding of a default import (`import Def from ...`), if any — used
    /// to promote a default-EXPORTED request-shaped interface under that binding.
    pub default_local: Option<String>,
}

/// Per-file map: module specifier (raw, e.g. `"./b"`) → the symbols this file
/// imports from it. Lets cross-file request-shape promotion fire ONLY for the
/// specific symbol a consumer imports, under the LOCAL name it annotates with.
/// (Re-export chains are not followed — only a module's OWN declarations are
/// promotable — so this never over-promotes.)
pub fn collect_imported_symbols(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashMap<String, ModuleImports> {
    use std::collections::HashMap;
    let mut out: HashMap<String, ModuleImports> = HashMap::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "import_statement" {
            return;
        }
        let Some(src_node) = node.child_by_field_name("source") else {
            return;
        };
        let spec = node_text(src_node, source)
            .trim_matches('\'')
            .trim_matches('"')
            .to_string();
        let mut cursor = node.walk();
        for clause in node.children(&mut cursor) {
            if clause.kind() == "import_clause" {
                record_import_clause(clause, &spec, source, &mut out);
            }
        }
        // Record the module even for a side-effect-only import (`import "./m"`)
        // so it is known — it just promotes nothing.
        out.entry(spec).or_default();
    });
    out
}

/// Record what one `import_clause` binds from the module `spec`: named
/// imports, a namespace, a default.
fn record_import_clause(
    clause: tree_sitter::Node,
    spec: &str,
    source: &str,
    out: &mut std::collections::HashMap<String, ModuleImports>,
) {
    let mut cc = clause.walk();
    for part in clause.children(&mut cc) {
        match part.kind() {
            "named_imports" => record_named_imports(part, spec, source, out),
            "namespace_import" => {
                // `* as ns` → capture `ns` (the identifier child).
                let mut nc = part.walk();
                let ns_name = part
                    .children(&mut nc)
                    .find(|c| c.kind() == "identifier")
                    .map(|c| node_text(c, source).to_string());
                let entry = out.entry(spec.to_string()).or_default();
                entry.namespace = true;
                entry.namespace_local = ns_name;
            }
            "identifier" => {
                // Bare identifier in the import_clause = default import
                // binding (`import Def from ...`).
                out.entry(spec.to_string()).or_default().default_local =
                    Some(node_text(part, source).to_string());
            }
            _ => {}
        }
    }
}

/// Record each `{ A }` / `{ A as B }` of a `named_imports` list as
/// `(exported, local)`.
fn record_named_imports(
    part: tree_sitter::Node,
    spec: &str,
    source: &str,
    out: &mut std::collections::HashMap<String, ModuleImports>,
) {
    let mut nc = part.walk();
    for spec_node in part.children(&mut nc) {
        if spec_node.kind() != "import_specifier" {
            continue;
        }
        // `name` = exported identifier (matches the exporting
        // module's declaration); `alias` = local binding used
        // in THIS file's annotations. Default local to the
        // exported name when there is no alias.
        let Some(name_node) = spec_node.child_by_field_name("name") else {
            continue;
        };
        let exported = node_text(name_node, source).to_string();
        let local = spec_node
            .child_by_field_name("alias")
            .map(|a| node_text(a, source).to_string())
            .unwrap_or_else(|| exported.clone());
        out.entry(spec.to_string())
            .or_default()
            .named
            .push((exported, local));
    }
}
/// Every `export { … }` clause of one file, read once.
///
/// The presence of a `from` decides which map it belongs in: without one the file
/// publishes a LOCAL name under another (`export { renderApp as render }`); with
/// one it republishes another file's name, which is the same thing as importing it
/// and then exporting it.
fn export_clauses(tree: &tree_sitter::Tree, source: &str) -> ExportClauses {
    let mut found = ExportClauses::default();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "export_statement" {
            return;
        }
        let from = node
            .child_by_field_name("source")
            .map(|m| node_text(m, source).trim_matches(['"', '\'']).to_string());
        let Some(clause) = crate::parser::first_of_kind(node, &["export_clause"]) else {
            // `export * from "./normalize"` lists no name: the whole file is
            // republished, and which of its declarations an importer wanted is
            // only known by looking there.
            if let Some(module) = from {
                found.starred.push(module);
            }
            return;
        };
        let mut walk = clause.walk();
        for specifier in clause.named_children(&mut walk) {
            let Some(local) = specifier.child_by_field_name("name") else {
                continue;
            };
            let local = node_text(local, source).to_string();
            let alias = specifier
                .child_by_field_name("alias")
                .map(|a| node_text(a, source).to_string());
            match (&from, alias) {
                // `export { work as doWork } from './deep'` republishes ANOTHER
                // file's name, which is the same shape as importing it — so it
                // goes in the map that already means "this name lives over there".
                //
                // AND SO DOES `export { work } from './deep'`, which was skipped
                // for having no `as`. That is the ordinary barrel: excalidraw's
                // `scene/index.ts` republishes eleven names that way and a call
                // through any of them reached nothing.
                (Some(module), alias) => found.republished.push((
                    alias.unwrap_or_else(|| local.clone()),
                    local,
                    module.clone(),
                )),
                (None, Some(alias)) => {
                    found.renamed.insert(alias, local);
                }
                // `export { work }` with no source publishes a name this file
                // declares, under that same name. Nothing to follow.
                (None, None) => {}
            }
        }
    });
    found
}

/// What one file's `export { … }` clauses say, split by whether they name a
/// source: a LOCAL name published under another, or another file's name
/// republished.
#[derive(Default)]
struct ExportClauses {
    renamed: std::collections::HashMap<String, String>,
    republished: Vec<(String, String, String)>,
    starred: Vec<String>,
}

mod commonjs;

/// Per-file symbol import bindings for call resolution: `local binding →
/// (exported name, module specifier)`. Derived from [`collect_imported_symbols`];
/// works for JavaScript too (same ES `import` grammar). Namespace imports bind a
/// local `ns` whose calls are qualified `ns.x()` (handled by the receiver path),
/// so they are not recorded here.
pub(crate) fn collect_ts_import_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> super::ImportBindings {
    let mut out = super::ImportBindings {
        commonjs_members: commonjs::members(tree, source),
        commonjs_forward: commonjs::forwarded_module(tree, source),
        commonjs_shadowed: commonjs::shadowed_names(tree, source),
        ..Default::default()
    };
    let clauses = export_clauses(tree, source);
    out.exported_as = clauses.renamed;
    out.star_exports = clauses.starred;
    for (alias, local, module) in clauses.republished {
        out.symbols.insert(alias, (local, module));
    }
    for (module, mi) in collect_imported_symbols(tree, source) {
        for (exported, local) in mi.named {
            out.symbols.insert(local, (exported, module.clone()));
        }
        // Default import: the exported name is the module's default declaration,
        // resolved at call time — carry a sentinel until then.
        if let Some(d) = mi.default_local {
            out.symbols.insert(
                d,
                (super::DEFAULT_EXPORT_SENTINEL.to_string(), module.clone()),
            );
        }
        // Namespace import: `ns` is a RECEIVER — `ns.x()` resolves `x` in module.
        if let Some(ns) = mi.namespace_local {
            out.receivers.insert(ns, module.clone());
        }
    }
    // `const m = await import("./notes")` makes `m` the module's namespace,
    // as `import * as m` does — read only where nothing else in the file
    // binds `m`, since the binding is a local and the table is the file's.
    for (local, module) in collect_awaited_imports(tree, source) {
        out.receivers.entry(local).or_insert(module);
    }
    // AND THE OTHER HALF OF THE LANGUAGE. `var express = require('..')` binds a
    // name exactly as an `import` does, and until this was read every call
    // through one named nothing — 652 of express's calls are `express()`.
    for (local, exported, module) in collect_required_modules(tree, source) {
        out.symbols.insert(local, (exported, module));
    }
    out
}

/// `const m = await import("spec")`, each as `(m, spec)`, for every `m` the
/// file binds exactly once: a second `m` — a parameter, another `const` —
/// would make `m.x()` elsewhere in the file a call on something else.
fn collect_awaited_imports(tree: &tree_sitter::Tree, source: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut bound: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    walk_tree(tree.root_node(), &mut |node| {
        if let Some(name) = a_binding_of(node, source) {
            *bound.entry(name).or_default() += 1;
        }
        if node.kind() != "variable_declarator" {
            return;
        }
        let (Some(name), Some(value)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("value"),
        ) else {
            return;
        };
        if name.kind() == "identifier" {
            if let Some(spec) = an_awaited_import(value, source) {
                found.push((node_text(name, source).to_string(), spec));
            }
        }
    });
    found.retain(|(name, _)| bound.get(name) == Some(&1));
    found
}

/// The name a node binds, where it is a declaration of one: a variable, a
/// parameter, a function, a class.
fn a_binding_of(node: tree_sitter::Node, source: &str) -> Option<String> {
    let name = match node.kind() {
        "variable_declarator" | "function_declaration" | "class_declaration" => {
            node.child_by_field_name("name")?
        }
        "required_parameter" | "optional_parameter" => node.child_by_field_name("pattern")?,
        _ => return None,
    };
    (name.kind() == "identifier").then(|| node_text(name, source).to_string())
}

/// `await import("spec")`: the specifier, when it is written as a string.
fn an_awaited_import(value: tree_sitter::Node, source: &str) -> Option<String> {
    if value.kind() != "await_expression" {
        return None;
    }
    let call = value.named_child(0)?;
    if call.kind() != "call_expression" || call.child_by_field_name("function")?.kind() != "import"
    {
        return None;
    }
    let first = call.child_by_field_name("arguments")?.named_child(0)?;
    (first.kind() == "string").then(|| {
        node_text(first, source)
            .trim_matches(|c| c == '"' || c == '\'' || c == '`')
            .to_string()
    })
}

/// The name an `export default` statement names, or `None` for an anonymous
/// one — `export default function(){}` declares nothing a call can reach.
fn what_the_default_export_names(node: tree_sitter::Node, source: &str) -> Option<String> {
    // An `export_statement` also wraps plain `export function foo(){}`, which
    // is NOT the default declaration.
    let mut walker = node.walk();
    if !node
        .children(&mut walker)
        .any(|child| child.kind() == "default")
    {
        return None;
    }
    // `export default interface X {…}` / `class X {}` / `function X(){}` → a
    // declaration with a `name`.
    if let Some(named) = node
        .child_by_field_name("declaration")
        .filter(|declaration| DECLARES_A_NAME.contains(&declaration.kind()))
        .and_then(|declaration| declaration.child_by_field_name("name"))
    {
        return Some(node_text(named, source).to_string());
    }
    let value = node.child_by_field_name("value")?;
    // `export default new ContactAbilityModel();` — the singleton a HarmonyOS
    // module hands out. An importer calls its methods, `Model.getAll(…)`, and
    // those are the class's members.
    if value.kind() == "new_expression" {
        return value
            .child_by_field_name("constructor")
            .filter(|c| c.kind() == "identifier")
            .map(|c| node_text(c, source).to_string());
    }
    // `export default Y;` → value: an identifier named somewhere else.
    matches!(value.kind(), "identifier" | "type_identifier")
        .then(|| node_text(value, source).to_string())
}

/// The declaration kinds that carry a name of their own.
const DECLARES_A_NAME: &[&str] = &[
    "interface_declaration",
    "type_alias_declaration",
    "class_declaration",
    "abstract_class_declaration",
    "function_declaration",
    "generator_function_declaration",
];

/// The name `module.exports = …` hands back, through however many assignments
/// are chained: `exports = module.exports = createApplication` is one name.
fn what_the_module_exports(assignment: tree_sitter::Node, source: &str) -> Option<String> {
    if !exports_itself(assignment, source) {
        return None;
    }
    let mut right = assignment.child_by_field_name("right")?;
    for _ in 0..4 {
        if right.kind() != "assignment_expression" {
            break;
        }
        right = right.child_by_field_name("right")?;
    }
    match right.kind() {
        "identifier" => Some(node_text(right, source).to_string()),
        // `module.exports = class Application extends Emitter {…}`: the class
        // is declared under its own name, and `new Koa()` of a `require` of
        // the file builds it.
        "class" => right
            .child_by_field_name("name")
            .map(|name| node_text(name, source).to_string()),
        // `module.exports = (req, res, app) => {…}`: the parser names the
        // callable after where it is written.
        "arrow_function" | "function_expression" | "function" => {
            Some("module::exports".to_string())
        }
        _ => None,
    }
}

/// Every field of every class or interface: `(the type it belongs to, the
/// field, the field's own type)`.
///
/// `this.menuContext.broadCast.emit('x')` reaches a member of whatever
/// `broadCast` is, and `broadCast` is a field of `MenuContext` declared in
/// another file — which a per-file table of written types cannot say. This is
/// the same index Ada keeps for record components, for the same reason.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "public_field_definition" | "property_signature" | "property_declaration"
        ) {
            return;
        }
        let (Some(owner), Some(name)) = (
            owning_type_name(node, source),
            crate::parser::first_of_kind(
                node,
                &[
                    "property_identifier",
                    "identifier",
                    // See [`collect_typed_names`]: a `#field` is a field.
                    "private_property_identifier",
                ],
            ),
        ) else {
            return;
        };
        let named = crate::parser::first_of_kind(node, &["type_annotation"])
            .and_then(|written| crate::parser::bare_type_name(written, source))
            .or_else(|| crate::parser::constructed_type_name(node, source))
            .or_else(|| the_inline_type_this_holds(node, source));
        if let Some(named) = named {
            found.push((owner, node_text(name, source).to_string(), named));
        }
    });
    found
}

/// Every member name the file declares that may hold a function no entity is,
/// with the type it holds where only that type can say.
///
/// `syncActionResult = withBatchedUpdates((r) => …)` is a class field holding
/// what a call returns; `Build: rootBuilder` an object's key holding a
/// parameter; `resolve: (value) => void` a member of a type; `response.json =
/// async () => …` a write. A call `x.syncActionResult()` may reach any of
/// them, so the name is no proof that the call leaves the tree. A value that
/// cannot be called — a string, a number, an array, an object — is left out,
/// and so is a member typed `string`, `number` or an array. A member typed
/// `Animation<any>` comes with `Animation`: it counts where the tree makes
/// that name a function's type ([`collect_function_types`]), and
/// `next: Node<T> | null` does not.
pub(crate) fn collect_member_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, Option<String>)> {
    let functions = names_holding_a_function(tree, source);
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let (name, held) = match node.kind() {
            "public_field_definition" | "property_signature" => (
                crate::parser::first_of_kind(
                    node,
                    &["property_identifier", "private_property_identifier"],
                ),
                node.child_by_field_name("value")
                    .or_else(|| node.child_by_field_name("type")),
            ),
            // AN OBJECT'S KEY counts where it holds a name this file gives a
            // function: `Build: rootBuilder`, where `rootBuilder: () =>
            // RegExp`. `{ angle, scale }` holds numbers, and counting every
            // key made `ctx.scale(…)` an open question.
            "pair"
                if node.child_by_field_name("value").is_some_and(|value| {
                    value.kind() == "identifier" && functions.contains(node_text(value, source))
                }) =>
            {
                (
                    node.child_by_field_name("key")
                        .filter(|key| key.kind() == "property_identifier"),
                    None,
                )
            }
            "shorthand_property_identifier" if functions.contains(node_text(node, source)) => {
                (Some(node), None)
            }
            // A WRITE counts where it stores a function. `context.filter =
            // DARK_THEME_FILTER` sets a canvas's property, and counting it made
            // 249 of excalidraw's `.filter(…)` calls on arrays an open question.
            "assignment_expression"
                if node.child_by_field_name("right").is_some_and(|right| {
                    matches!(
                        right.kind(),
                        "arrow_function" | "function_expression" | "function"
                    )
                }) =>
            {
                (
                    node.child_by_field_name("left")
                        .filter(|left| left.kind() == "member_expression")
                        .and_then(|left| left.child_by_field_name("property")),
                    None,
                )
            }
            _ => return,
        };
        let Some(name) = name else {
            return;
        };
        let depends_on = match held.map_or(Held::Maybe, |held| what_is_held(held, source)) {
            Held::Never => return,
            Held::Maybe => None,
            Held::IfFunction(named) => Some(named),
        };
        found.push((node_text(name, source).to_string(), depends_on));
    });
    found.sort();
    found.dedup();
    found
}

/// The type aliases this file writes as a function's type: `type
/// Animation<R> = (params: …) => R`.
pub(crate) fn collect_function_types(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "type_alias_declaration" {
            return;
        }
        let written = node.child_by_field_name("value");
        if let (Some(name), Some(written)) = (node.child_by_field_name("name"), written) {
            if matches!(what_is_held(written, source), Held::Maybe) {
                found.push(node_text(name, source).to_string());
            }
        }
    });
    found
}

/// The names this file gives a function: a function's own, a variable's
/// set to one, and a parameter typed as one.
fn names_holding_a_function<'s>(
    tree: &tree_sitter::Tree,
    source: &'s str,
) -> std::collections::HashSet<&'s str> {
    let mut found = std::collections::HashSet::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let name = match node.kind() {
            "function_declaration" | "generator_function_declaration" => {
                node.child_by_field_name("name")
            }
            "variable_declarator" => node
                .child_by_field_name("value")
                .filter(|value| {
                    matches!(
                        value.kind(),
                        "arrow_function" | "function_expression" | "function"
                    )
                })
                .and(node.child_by_field_name("name")),
            "required_parameter" | "optional_parameter" => node
                .child_by_field_name("type")
                .and_then(|written| written.named_child(0))
                .filter(|written| written.kind() == "function_type")
                .and(node.child_by_field_name("pattern")),
            _ => None,
        };
        if let Some(name) = name.filter(|name| name.kind() == "identifier") {
            found.insert(&source[name.byte_range()]);
        }
    });
    found
}

/// What a member holds, or the type written for it, as far as a call goes.
enum Held {
    /// A string, a number, an array, an object, or a type that is one.
    Never,
    /// A function's type, a call's result, a name: it may be.
    Maybe,
    /// A named type: it may be, where the tree makes that name a function's
    /// type.
    IfFunction(String),
}

/// The values, and the written types, no call can be made on.
const NEVER_CALLED: &[&str] = &[
    "string",
    "template_string",
    "number",
    "true",
    "false",
    "null",
    "undefined",
    "array",
    "object",
    "regex",
    "new_expression",
    "literal_type",
    "object_type",
    "array_type",
    "tuple_type",
    "readonly_type",
    "template_literal_type",
];

/// Whether `held` — a member's value, or the type written for it — can be
/// called.
fn what_is_held(held: tree_sitter::Node, source: &str) -> Held {
    let kind = held.kind();
    if NEVER_CALLED.contains(&kind) {
        return Held::Never;
    }
    match kind {
        "type_annotation" | "parenthesized_type" => held
            .named_child(0)
            .map_or(Held::Maybe, |written| what_is_held(written, source)),
        // `unknown` cannot be called before it is narrowed; `any` can.
        "predefined_type" if node_text(held, source) == "any" => Held::Maybe,
        "predefined_type" => Held::Never,
        "type_identifier" => Held::IfFunction(node_text(held, source).to_string()),
        "generic_type" | "nested_type_identifier" => {
            crate::parser::first_of_kind(held, &["type_identifier"]).map_or(Held::Maybe, |named| {
                Held::IfFunction(node_text(named, source).to_string())
            })
        }
        "union_type" | "intersection_type" => held_by_one_of(held, source),
        _ => Held::Maybe,
    }
}

/// `Node<T> | null` is a `Node` or nothing: any member that may be called
/// makes the whole one that may.
fn held_by_one_of(held: tree_sitter::Node, source: &str) -> Held {
    let mut walk = held.walk();
    let mut named = None;
    for member in held.named_children(&mut walk) {
        match what_is_held(member, source) {
            Held::Maybe => return Held::Maybe,
            Held::IfFunction(name) => named = named.or(Some(name)),
            Held::Never => {}
        }
    }
    named.map_or(Held::Never, Held::IfFunction)
}

/// Every member whose type is `typeof X`: `(line, the type it belongs to, the
/// member, X)`.
///
/// `readonly retry: typeof retry` on ky's `KyInstance` declares no function of
/// its own — the member IS the `retry` its file imports, and the checker names
/// that declaration for `ky.retry(…)`. Only a plain name after `typeof`.
pub(crate) fn collect_typeof_members(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "public_field_definition" | "property_signature" | "property_declaration"
        ) {
            return;
        }
        let (Some(owner), Some(name)) = (
            owning_type_name(node, source),
            crate::parser::first_of_kind(node, &["property_identifier", "identifier"]),
        ) else {
            return;
        };
        let Some(query) = crate::parser::first_of_kind(node, &["type_annotation"])
            .and_then(|written| written.named_child(0))
            .filter(|written| written.kind() == "type_query")
        else {
            return;
        };
        let Some(named) = query.named_child(0).filter(|n| n.kind() == "identifier") else {
            return;
        };
        found.push((
            node.start_position().row as u32 + 1,
            owner,
            node_text(name, source).to_string(),
            node_text(named, source).to_string(),
        ));
    });
    found
}

/// The name of the class or interface a node sits inside.
fn owning_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(
            current.kind(),
            "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "interface_declaration"
                | "struct_declaration"
        ) {
            let named = current.child_by_field_name("name")?;
            return Some(node_text(named, source).to_string());
        }
        // AN INLINE OBJECT TYPE IS A TYPE WITH NO NAME. `interface Window { h:
        // { app: …; scene: … } }` declares `app` on the thing `h` holds, not on
        // `Window`, and reading it as a member of `Window` would answer `h.app`
        // and `window.app` alike.
        if current.kind() == "object_type" {
            if let Some(path) = the_inline_types_path(current, source) {
                return Some(path);
            }
            // `type KyInstance = { … }` NAMES its object type, as an
            // interface does; the entities under it are already
            // `KyInstance::get`.
            if let Some(alias) = current
                .up()
                .filter(|p| p.kind() == "type_alias_declaration")
                .and_then(|p| p.child_by_field_name("name"))
            {
                return Some(node_text(alias, source).to_string());
            }
        }
        at = current.up();
    }
    None
}

/// The name an inline object type is given: the path of the member that holds
/// it, `Window::h`.
///
/// `None` where it holds none — a parameter's type, a return type, the body of a
/// type alias — and the search then carries on outwards as before. `::` cannot
/// appear in a TypeScript type name, so a synthetic path can never collide with
/// one the source wrote.
fn the_inline_types_path(object_type: tree_sitter::Node, source: &str) -> Option<String> {
    let annotation = object_type.up()?;
    if annotation.kind() != "type_annotation" {
        return None;
    }
    let holder = annotation.up()?;
    if !matches!(
        holder.kind(),
        "property_signature" | "public_field_definition"
    ) {
        return None;
    }
    let named = holder.child_by_field_name("name")?;
    Some(format!(
        "{}::{}",
        owning_type_name(holder, source)?,
        node_text(named, source)
    ))
}

/// The name of the inline object type this member's annotation holds.
fn the_inline_type_this_holds(node: tree_sitter::Node, source: &str) -> Option<String> {
    let annotation = crate::parser::first_of_kind(node, &["type_annotation"])?;
    let object = crate::parser::first_of_kind(annotation, &["object_type"])?;
    the_inline_types_path(object, source)
}

/// Every module-level `const x = f();` — the name, and the call that filled it.
///
/// `const ky = createInstance();` is what every consumer of that module calls
/// INTO: `ky.get(url)` reaches a member of whatever `createInstance` returns,
/// and the module writes that return type down. The name and the call are all
/// the resolver needs to join the two.
pub(crate) fn collect_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<super::rust_lang::Binding> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(node.kind(), "lexical_declaration" | "variable_declaration")
            || !crate::parser::javascript::at_module_level(node)
        {
            return;
        }
        let mut walker = node.walk();
        let children: Vec<tree_sitter::Node> = node.children(&mut walker).collect();
        for child in children
            .iter()
            .filter(|c| c.kind() == "variable_declarator")
        {
            let (Some(name), Some(value)) = (
                child.child_by_field_name("name"),
                child.child_by_field_name("value"),
            ) else {
                continue;
            };
            if name.kind() != "identifier" || value.kind() != "call_expression" {
                continue;
            }
            let Some(function) = value.child_by_field_name("function") else {
                continue;
            };
            let written = node_text(function, source);
            found.push(super::rust_lang::Binding {
                from: 1,
                to: u32::MAX,
                name: node_text(name, source).to_string(),
                line: crate::parser::call_site_line(value),
                produced_by: written
                    .rsplit(['.', ':'])
                    .next()
                    .unwrap_or(written)
                    .to_string(),
                from_a_call: true,
            });
        }
    });
    found
}

/// Every name a `require` binds: `(the local name, what it names in the module,
/// the module)`.
///
/// `module.exports = require('./lib')` binds the sentinel to the sentinel — the
/// file hands on whatever the other one exports, and the resolver hops.
fn collect_required_modules(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let Some(module) = required_module(node, source) else {
            return;
        };
        // PAST THE `await`. `const {x} = await import('m')` wraps the call in
        // an `await_expression`, and the name it binds is two levels up.
        let Some(parent) = holding_expression(node) else {
            return;
        };
        match parent.kind() {
            "variable_declarator" => {
                bind_the_pattern(parent, source, &module, None, &mut found);
            }
            // `require('m').Router` — the member is what the name holds.
            "member_expression" => {
                let Some(property) = parent.child_by_field_name("property") else {
                    return;
                };
                let Some(declarator) = parent.up().filter(|p| p.kind() == "variable_declarator")
                else {
                    return;
                };
                let exported = node_text(property, source).to_string();
                bind_the_pattern(declarator, source, &module, Some(exported), &mut found);
            }
            "assignment_expression" if exports_itself(parent, source) => {
                found.push((
                    super::DEFAULT_EXPORT_SENTINEL.to_string(),
                    super::DEFAULT_EXPORT_SENTINEL.to_string(),
                    module,
                ));
            }
            _ => {}
        }
    });
    found
}

/// The node that holds a call's result, past the wrappers that change nothing:
/// `await`, parentheses, a non-null assertion.
fn holding_expression(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut at = node.up()?;
    for _ in 0..3 {
        if !matches!(
            at.kind(),
            "await_expression" | "parenthesized_expression" | "non_null_expression"
        ) {
            return Some(at);
        }
        at = at.up()?;
    }
    Some(at)
}

/// The module a `require('…')` or an `import('…')` names, or `None` for
/// anything else.
///
/// `const {authHeaders} = await import('./util');` is how modern TypeScript
/// splits a bundle, and it binds a name exactly as the other two spellings do.
/// Found on a real codebase where 25 of 27 calls to one function went unplaced
/// for want of it — the declaration was there and so were the calls.
fn required_module(node: tree_sitter::Node, source: &str) -> Option<String> {
    if node.kind() != "call_expression" {
        return None;
    }
    let function = node.child_by_field_name("function")?;
    if !matches!(node_text(function, source), "require" | "import") {
        return None;
    }
    let arguments = node.child_by_field_name("arguments")?;
    let mut walker = arguments.walk();
    let children: Vec<tree_sitter::Node> = arguments.children(&mut walker).collect();
    let text = children
        .iter()
        .find(|argument| argument.kind() == "string")
        .map(|argument| node_text(*argument, source))?;
    Some(text.trim_matches(['\'', '"']).to_string())
}

/// What a declarator's left-hand side binds: a plain name, or each name a
/// destructuring pattern picks out.
fn bind_the_pattern(
    declarator: tree_sitter::Node,
    source: &str,
    module: &str,
    exported: Option<String>,
    found: &mut Vec<(String, String, String)>,
) {
    let Some(name) = declarator.child_by_field_name("name") else {
        return;
    };
    if name.kind() == "identifier" {
        let local = node_text(name, source).to_string();
        let exported = exported.unwrap_or_else(|| super::DEFAULT_EXPORT_SENTINEL.to_string());
        found.push((local, exported, module.to_string()));
        return;
    }
    if name.kind() != "object_pattern" || exported.is_some() {
        return;
    }
    let mut walker = name.walk();
    let children: Vec<tree_sitter::Node> = name.named_children(&mut walker).collect();
    for child in children {
        if let Some((local, exported)) = one_destructured_name(child, source) {
            found.push((local.to_string(), exported.to_string(), module.to_string()));
        }
    }
}

/// One `{a}` or `{a: b}` of a destructuring pattern: what it binds locally and
/// what it names in the module.
fn one_destructured_name<'s>(
    child: tree_sitter::Node,
    source: &'s str,
) -> Option<(&'s str, &'s str)> {
    match child.kind() {
        "shorthand_property_identifier_pattern" => {
            let name = node_text(child, source);
            Some((name, name))
        }
        "pair_pattern" => {
            let local = node_text(child.child_by_field_name("value")?, source);
            let exported = child
                .child_by_field_name("key")
                .map_or(local, |key| node_text(key, source));
            Some((local, exported))
        }
        _ => None,
    }
}

/// Is this assignment writing to `module.exports` or to `exports`?
fn exports_itself(assignment: tree_sitter::Node, source: &str) -> bool {
    assignment
        .child_by_field_name("left")
        .map(|left| node_text(left, source))
        .is_some_and(|written| written == "module.exports" || written == "exports")
}

/// The name of a module's DEFAULT export, if it is a plain interface or a bare
/// identifier: `export default interface X {…}` → `X`; `export default Y;` → `Y`.
/// Used to promote a default-exported request-shaped interface under a consumer's
/// default-import binding. Returns the first such default export found.
pub fn default_export_name(tree: &tree_sitter::Tree, source: &str) -> Option<String> {
    let mut found: Option<String> = None;
    walk_tree(tree.root_node(), &mut |node| {
        if found.is_some() {
            return;
        }
        // COMMONJS SAYS IT WITH AN ASSIGNMENT. `exports = module.exports =
        // createApplication;` is how half the JavaScript in the world names
        // what a `require` of it hands back, and reading only `export default`
        // left every call through one naming nothing.
        if node.kind() == "assignment_expression" {
            found = what_the_module_exports(node, source);
            return;
        }
        if node.kind() == "export_statement" {
            found = what_the_default_export_names(node, source);
        }
    });
    found
}

/// Scan the source tree for `interface_declaration` and `type_alias_declaration`
/// nodes whose body declares ≥2 of the REQUEST_SHAPE_FIELDS — these are
/// user-defined Request-like types (e.g. `AuthedRequest { headers, user, ... }`).
/// Returns the set of type names that should be treated as Request types even
/// though they're not in the canonical framework whitelist.
pub fn collect_request_shaped_interfaces(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    walk_tree(tree.root_node(), &mut |node| {
        if let Some(name) = request_shaped_type_name(node, source) {
            out.insert(name);
        }
    });
    out
}

/// The declared name of `node` when it is an interface or type alias whose
/// body is Request-shaped.
fn request_shaped_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Find the object_type body.
    let body_field = match node.kind() {
        "interface_declaration" => "body",
        "type_alias_declaration" => "value",
        _ => return None,
    };
    // Name: the type_identifier child is the declared name.
    let name_node = node.child_by_field_name("name")?;
    let body = node.child_by_field_name(body_field)?;
    if request_shape_field_hits(body, source) < 2 {
        return None;
    }
    Some(node_text(name_node, source).to_string())
}

/// How many REQUEST_SHAPE_FIELDS a type body declares, counting stops at 2.
fn request_shape_field_hits(body: tree_sitter::Node, source: &str) -> u32 {
    // Count matching field names in the body.
    let mut hits: u32 = 0;
    let mut cur = body.walk();
    for child in body.children(&mut cur) {
        // property_signature: name is a property_identifier child
        if child.kind() != "property_signature" && child.kind() != "method_signature" {
            continue;
        }
        let Some(pn) = child.child_by_field_name("name") else {
            continue;
        };
        if REQUEST_SHAPE_FIELDS.contains(&node_text(pn, source)) {
            hits += 1;
            if hits >= 2 {
                break;
            }
        }
    }
    hits
}

/// The last `.`-separated segment of a type's head, with generics, unions,
/// intersections, array and function suffixes cut: `express.Request<B>` →
/// `Request`.
fn type_name_last_segment(ty: &str) -> &str {
    // Strip generics, whitespace, and trailing `[]`/`|undefined` noise.
    let head = &ty[..ty.find(TYPE_HEAD_END).unwrap_or(ty.len())];
    let token = head.trim();
    // Match the final segment after `.` to handle `express.Request`, `e.Request`.
    token.rsplit('.').next().unwrap_or(token).trim()
}

/// True if `ty` is a canonical HTTP-framework Request type — NOT an arbitrary
/// domain type whose name happens to contain `Request` (e.g. `IsolationRequest`,
/// `LoginRequest`). We accept the bare name `Request`, the namespaced form
/// `Foo.Request`, or one of a small whitelist of well-known framework types.
/// We strip generic parameters (`Request<Body>`) and array suffixes before
/// matching.
fn is_framework_request_type(ty: &str) -> bool {
    matches!(
        type_name_last_segment(ty),
        "Request"
            | "ExpressRequest"
            | "FastifyRequest"
            | "NextRequest"
            | "NextApiRequest"
            | "IncomingMessage"
            | "ExecutionContext"
            | "HttpRequest"
            | "NestRequest"
    )
}

/// Whether `root` is a parameter named `req` / `request` of the function
/// enclosing `node`.
fn is_request_param(root: &str, node: tree_sitter::Node, source: &str) -> bool {
    if root != "req" && root != "request" {
        return false;
    }
    // Confirm it's actually a parameter of an enclosing function.
    let (_, ty) = lookup_param_type(node, source, root);
    // If we found it in params, accept — including when there's no annotation (plain Express).
    ty.is_some() || is_any_function_param(root, node, source)
}

/// Whether `root` is the name of any parameter of the function enclosing
/// `node`, decorators and destructuring brackets aside.
fn is_any_function_param(root: &str, node: tree_sitter::Node, source: &str) -> bool {
    let mut current = node.up();
    while let Some(parent) = current {
        if FN_NODE_KINDS.contains(&parent.kind()) {
            if let Some(params) = parent.child_by_field_name("parameters") {
                let mut cursor = params.walk();
                for p in params.children(&mut cursor) {
                    let ptxt = strip_param_decorators(node_text(p, source));
                    let trimmed = ptxt.trim_start_matches(|c: char| {
                        c == '(' || c == '{' || c == '[' || c.is_whitespace()
                    });
                    // Extract first identifier token
                    let ident: String = trimmed
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if ident == root {
                        return true;
                    }
                }
            }
            return false;
        }
        current = parent.up();
    }
    false
}

/// True if `node` is `ctx.state.<field>` as a member expression.
fn is_ctx_state_member(node: tree_sitter::Node, source: &str) -> bool {
    // node is member_expression whose object is another member_expression `ctx.state`.
    if let Some(obj) = node.child_by_field_name("object") {
        if obj.kind() == "member_expression" {
            let txt = node_text(obj, source);
            return txt == "ctx.state";
        }
    }
    false
}

/// The `<field>` of `ctx.state.<field>`, or `""`.
fn extract_ctx_state_key(node: tree_sitter::Node, source: &str) -> String {
    node.child_by_field_name("property")
        .map(|p| node_text(p, source).to_string())
        .unwrap_or_default()
}

/// The first string argument of a call, unquoted.
fn first_string_arg(node: tree_sitter::Node, source: &str) -> Option<String> {
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for a in args.children(&mut cursor) {
        if a.kind() == "string" {
            let raw = node_text(a, source);
            return Some(raw.trim_matches(TS_QUOTES).to_string());
        }
    }
    None
}

/// `a.b.c` → `("a.b", "c")`: a dotted callee split at its last dot.
fn split_member(s: &str) -> Option<(&str, &str)> {
    let idx = s.rfind('.')?;
    Some((&s[..idx], &s[idx + 1..]))
}

/// Whether a `.get()` key looks like an HTTP header name rather than an
/// ordinary lookup key.
fn looks_like_header(key: &str) -> bool {
    key.contains('-')
        || key.starts_with("X-")
        || key.starts_with("x-")
        || key.eq_ignore_ascii_case("authorization")
        || key.eq_ignore_ascii_case("accept")
        || key.eq_ignore_ascii_case("cookie")
}

/// The quoted string between the first `(` and the next `)`: `('x-foo') t` →
/// `x-foo`. `None` when that argument is not a quoted literal.
fn first_paren_string(s: &str) -> Option<String> {
    let start = s.find('(')?;
    let end = s[start..].find(')')?;
    quoted_literal(s[start + 1..start + end].trim())
}

/// The inside of `'…'` or `"…"`; `None` for text not wrapped in the same quote
/// at both ends.
fn quoted_literal(s: &str) -> Option<String> {
    let quoted =
        (s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"'));
    if !quoted {
        return None;
    }
    Some(s.trim_matches(TS_QUOTES).to_string())
}

/// A function's name and its body, for a `function f() {…}` or a `const f =
/// () => {…}`.
fn a_named_function<'t>(
    node: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let (name, function) = match node.kind() {
        "function_declaration" => (node.child_by_field_name("name")?, node),
        "variable_declarator" => {
            let value = node
                .child_by_field_name("value")
                .filter(|v| matches!(v.kind(), "arrow_function" | "function_expression"))?;
            (node.child_by_field_name("name")?, value)
        }
        _ => return None,
    };
    (name.kind() == "identifier").then(|| (node_text(name, source).to_string(), function))
}

/// The `return` statements of a function body, not of the functions inside it.
fn own_returns<'t>(body: tree_sitter::Node<'t>) -> Vec<tree_sitter::Node<'t>> {
    let mut found = Vec::new();
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if node.kind() == "return_statement" {
            found.push(node);
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor).filter(|c| {
            !matches!(
                c.kind(),
                "function_declaration"
                    | "arrow_function"
                    | "function_expression"
                    | "class_declaration"
                    | "method_definition"
            )
        }));
    }
    found
}

/// What a function hands back: `return { getSnapshot, read: readDraft }`
/// records `(f, getSnapshot, getSnapshot)` and `(f, read, readDraft)`. Keys
/// that hold a plain name or a function written there; a function with two
/// `return`s of an object records nothing.
pub(crate) fn collect_returned_objects(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let Some((name, function)) = a_named_function(node, source) else {
            return;
        };
        let Some(body) = function.child_by_field_name("body") else {
            return;
        };
        let objects: Vec<tree_sitter::Node> = own_returns(body)
            .into_iter()
            .filter_map(|r| r.named_child(0))
            .filter(|v| v.kind() == "object")
            .collect();
        let [object] = objects.as_slice() else {
            return;
        };
        let mut cursor = object.walk();
        let members: Vec<tree_sitter::Node> = object.named_children(&mut cursor).collect();
        for (key, held) in members.into_iter().filter_map(a_returned_member) {
            found.push((
                name.clone(),
                node_text(key, source).to_string(),
                node_text(held, source).to_string(),
            ));
        }
    });
    found
}

/// One member of a returned object: its key, and the node naming what it
/// holds. A METHOD WRITTEN IN THE OBJECT, `read() {…}`, and an arrow under a
/// key, `read: () => …`, are declared under the key.
fn a_returned_member(member: tree_sitter::Node) -> Option<(tree_sitter::Node, tree_sitter::Node)> {
    match member.kind() {
        "shorthand_property_identifier" => Some((member, member)),
        "method_definition" => member.child_by_field_name("name").map(|name| (name, name)),
        "pair" => {
            let (key, value) = (
                member.child_by_field_name("key")?,
                member.child_by_field_name("value")?,
            );
            match value.kind() {
                "identifier" => Some((key, value)),
                "arrow_function" | "function_expression" => Some((key, key)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `ReturnType<typeof f>`: the `f`.
fn the_function_a_return_type_names(written: tree_sitter::Node, source: &str) -> Option<String> {
    let mut node = written;
    while node.kind() == "type_annotation" {
        node = node.named_child(0)?;
    }
    if node.kind() != "generic_type" {
        return None;
    }
    let generic = node.child_by_field_name("name")?;
    if node_text(generic, source) != "ReturnType" {
        return None;
    }
    let arguments = node.child_by_field_name("type_arguments")?;
    let mut cursor = arguments.walk();
    let given: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let [query] = given.as_slice() else {
        return None;
    };
    let named = query
        .named_child(0)
        .filter(|n| query.kind() == "type_query" && n.kind() == "identifier")?;
    Some(node_text(named, source).to_string())
}

/// Every class field written with an indexed access type: `(line, name,
/// App, updateScene)` for `static updateScene: InstanceType<typeof
/// App>["updateScene"] = …`.
pub(crate) fn collect_indexed_annotations(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "public_field_definition" {
            return;
        }
        let (Some(name), Some(annotation)) = (
            node.child_by_field_name("name"),
            crate::parser::first_of_kind(node, &["type_annotation"]),
        ) else {
            return;
        };
        let written = node_text(annotation, source);
        let Some((head, rest)) = written
            .split_once("[\"")
            .or_else(|| written.split_once("['"))
        else {
            return;
        };
        let Some(member) = rest.split(['"', '\'']).next() else {
            return;
        };
        let owner = head.rsplit("typeof ").next().unwrap_or(head);
        let owner = owner
            .trim_start_matches(':')
            .trim()
            .trim_end_matches('>')
            .trim();
        let owner = owner.rsplit('.').next().unwrap_or(owner);
        if !owner.is_empty() && owner.chars().all(|c| c.is_alphanumeric() || c == '_') {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                owner.to_string(),
                member.to_string(),
            ));
        }
    });
    found
}

/// Every named function that hands back a function of its own BY NAME:
/// `(line of the return, createImmerReducer, immerReducer)` for a factory
/// whose every `return` writes `immerReducer`. Nested functions' returns are
/// their own.
pub(crate) fn collect_returned_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let Some((name, function)) = a_named_function(node, source) else {
            return;
        };
        let Some(body) = function.child_by_field_name("body") else {
            return;
        };
        let returned: Vec<(u32, String)> = if body.kind() == "identifier" {
            vec![(
                body.start_position().row as u32 + 1,
                node_text(body, source).to_string(),
            )]
        } else {
            own_returns(body)
                .into_iter()
                .filter_map(|r| {
                    let value = r.named_child(0).filter(|v| v.kind() == "identifier")?;
                    Some((
                        r.start_position().row as u32 + 1,
                        node_text(value, source).to_string(),
                    ))
                })
                .collect()
        };
        let Some((line, handed)) = returned.first().cloned() else {
            return;
        };
        if returned.iter().all(|(_, other)| *other == handed) {
            found.push((line, name, handed));
        }
    });
    found
}

/// Where what a function or a name holds is another function's result; see
/// `PrematFacts::returns_of`.
pub(crate) fn collect_returns_of(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    // `type Store = ReturnType<typeof createStore>`, read first: a name
    // annotated `Store` is one too.
    let mut aliases: std::collections::HashMap<String, String> = Default::default();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "type_alias_declaration" {
            return;
        }
        if let (Some(name), Some(f)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("value")
                .and_then(|v| the_function_a_return_type_names(v, source)),
        ) {
            aliases.insert(node_text(name, source).to_string(), f);
        }
    });
    let named_by = |written: tree_sitter::Node| {
        the_function_a_return_type_names(written, source).or_else(|| {
            let mut node = written;
            while node.kind() == "type_annotation" {
                node = node.named_child(0)?;
            }
            (node.kind() == "type_identifier")
                .then(|| aliases.get(node_text(node, source)).cloned())
                .flatten()
        })
    };
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if let Some((name, function)) = a_named_function(node, source) {
            let line = node.start_position().row as u32 + 1;
            let written = function
                .child_by_field_name("return_type")
                .and_then(named_by)
                .or_else(|| the_one_call_it_returns(function, source));
            if let Some(f) = written.filter(|f| *f != name) {
                found.push((line, line, name, f));
            }
            return;
        }
        let region = match node.kind() {
            "required_parameter" | "optional_parameter" => crate::parser::enclosing_region(
                node,
                &[
                    "method_definition",
                    "function_declaration",
                    "arrow_function",
                    "function_expression",
                ],
            ),
            "variable_declarator" => {
                crate::parser::enclosing_region(node, &["statement_block", "program"])
            }
            _ => return,
        };
        let (Some(region), Some(name), Some(f)) = (
            region,
            node.child_by_field_name("pattern")
                .or_else(|| node.child_by_field_name("name"))
                .filter(|n| n.kind() == "identifier"),
            node.child_by_field_name("type").and_then(named_by),
        ) else {
            return;
        };
        found.push((region.0, region.1, node_text(name, source).to_string(), f));
    });
    found
}

/// `function wrap() { return createStore(); }`: the one function a body's only
/// `return` calls by its bare name.
fn the_one_call_it_returns(function: tree_sitter::Node, source: &str) -> Option<String> {
    let body = function.child_by_field_name("body")?;
    let returned = if body.kind() == "statement_block" {
        let returns = own_returns(body);
        let [only] = returns.as_slice() else {
            return None;
        };
        only.named_child(0)?
    } else {
        body
    };
    let called = returned
        .child_by_field_name("function")
        .filter(|f| returned.kind() == "call_expression" && f.kind() == "identifier")?;
    Some(node_text(called, source).to_string())
}

/// The modules a file writes the types of: `declare module "png-chunk-text"
/// { function decode(…) }` makes the tree the place a call into that module
/// is checked against, though its code is a library's.
pub(crate) fn collect_ambient_modules(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "module" || node.up().is_none_or(|p| p.kind() != "ambient_declaration") {
            return;
        }
        if let Some(name) = node
            .child_by_field_name("name")
            .filter(|n| n.kind() == "string")
        {
            found.push(
                node_text(name, source)
                    .trim_matches(['"', '\''])
                    .to_string(),
            );
        }
    });
    found
}

#[cfg(test)]
mod stateflow_tests {
    use super::*;

    fn parse_ts(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        let lang: tree_sitter::Language = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();
        parser.set_language(&lang).unwrap();
        parser.parse(source, None).unwrap()
    }

    /// The same function must read the same as `.js` and as `.ts`.
    ///
    /// It did not. TypeScript wraps `...rest: T[]` in a `required_parameter`
    /// whose pattern is a `rest_pattern`, where JavaScript emits the
    /// `rest_pattern` directly, and the walk only unwrapped a plain identifier:
    /// the TS side lost the name and recorded an empty slot. A parameter list
    /// that depends on the file extension is not a map of the code.
    #[test]
    fn a_rest_parameter_keeps_its_name_in_typescript_as_in_javascript() {
        let ts = parse_ts(
            "class K { m(a: string, b: number = 1, ...rest: string[]): string { return a; } }\n",
        );
        let mut entities = Vec::new();
        extract_entities(
            &ts,
            "class K { m(a: string, b: number = 1, ...rest: string[]): string { return a; } }\n",
            "K.ts",
            &mut entities,
        );
        let m = entities.iter().find(|e| e.name == "m").expect("m");
        assert_eq!(m.parameters, vec!["a", "b", "rest"]);
        assert_eq!(m.returns_args, vec![0], "index 0 is `a` in that same list");
    }

    #[test]
    fn each_framework_is_read_on_its_own_terms_and_two_fields_make_a_request() {
        // Three rules that only look alike:
        //
        //  - Hono's `c.req.header(k)` can only mean a header, so every key
        //    counts, made-up-looking or not.
        //  - Express's `req.get(k)` is ALSO a generic getter, so only a
        //    header-shaped key counts. Drop that gate and `req.get("user")`
        //    becomes a header read in every Express codebase.
        //  - A project's own type counts as a request shape only when it has
        //    at least TWO of the request-ish fields. One field is any object;
        //    accepting it makes every interface with a `headers` property a
        //    request, and the reads that follow become findings.
        let src = "\
interface OneField { headers: any; }
interface TwoFields { headers: any; body: any; }

function hono(c) {
  const a = c.req.header('X-Foo');
  const b = c.req.header('plain');
  return [a, b];
}

function express(req: Request) {
  const h = req.get('X-Real-IP');
  const q = req.get('user');
  return [h, q];
}

function oneField(req: OneField) {
  req.tenant = 1;
  return req.tenant;
}

function twoFields(req: TwoFields) {
  req.tenant = 2;
  return req.tenant;
}
";
        let tree = parse_ts(src);
        let mut points = Vec::new();
        extract_state_flow_evidence(&tree, src, "f.ts", &mut points);

        let seen: Vec<(&str, u32)> = points
            .iter()
            .map(|p| (p.type_name.as_str(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("X-Foo", 5),
                ("plain", 6),
                ("X-Real-IP", 11),
                ("tenant", 17),
                ("tenant", 22),
                ("tenant", 23),
            ],
            "`req.get(\"user\")` on line 12 is a getter, not a header: {points:?}",
        );

        // The one-field interface is not a request shape: the write is still
        // seen (an assignment is an assignment) but it is NOT credited to a
        // typed framework, and no read follows it.
        assert!(
            !points[3].signals.inside_typed_framework,
            "one request-ish field is any object: {:?}",
            points[3].signals,
        );
        assert!(
            points[4].signals.inside_typed_framework,
            "two of them make a request shape: {:?}",
            points[4].signals,
        );
        assert!(
            points[..3].iter().all(|p| p.signals.key_is_string_literal),
            "a header key written as a literal says so",
        );
    }

    #[test]
    fn typescript_reports_every_declaration_kind_with_its_line_and_surface() {
        // The kinds and lines are what a consumer switches on and follows. And
        // the field lists are what an API surface is computed from: `fields`
        // is everything the type holds, `pub_fields` only what a caller may
        // touch. Collapse the two and every private field is published.
        //
        // An arrow function assigned to a const is the ordinary way to declare
        // a function in modern TypeScript — miss that shape and those
        // functions are simply not in the model.
        let source = "\
export interface Config {
  name: string;
  private secret: string;
}

export class Service {
  public url: string;
  private token: string;

  run(): number {
    return 1;
  }
}

export enum Mode {
  Fast,
  Safe,
}

export type Alias = string;

export const handler = (req: Request) => {
  return req;
};

export function classic(a: number) {
  return a;
}
";
        let tree = parse_ts(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "s.ts", &mut entities);
        let find = |n: &str| {
            entities.iter().find(|e| e.name == n).unwrap_or_else(|| {
                panic!(
                    "no {n}: {:?}",
                    entities.iter().map(|e| &e.name).collect::<Vec<_>>()
                )
            })
        };

        assert_eq!(find("Config").entity_type, EntityKind::Interface);
        assert_eq!(find("Config").line_number, 1);
        assert_eq!(find("Service").entity_type, EntityKind::Class);
        assert_eq!(find("Service").line_number, 6);
        assert_eq!(find("Mode").entity_type, EntityKind::Enum);
        assert_eq!(find("Mode").line_number, 15);
        assert_eq!(find("classic").entity_type, EntityKind::Function);
        assert_eq!(find("classic").line_number, 26);

        // `const handler = (req) => {}` is a function, on the line the
        // declaration starts.
        let handler = find("handler");
        assert_eq!(handler.entity_type, EntityKind::Function);
        assert_eq!(handler.line_number, 22);
        assert_eq!(
            handler.returns_args,
            vec![0],
            "and its body is read like any other: it hands its parameter back",
        );

        // The class holds two fields; only one is a caller's business.
        let service = find("Service");
        let fields = service
            .metadata
            .get("fields")
            .and_then(|v| v.as_array())
            .expect("fields");
        let pubs = service
            .metadata
            .get("pub_fields")
            .and_then(|v| v.as_array())
            .expect("pub_fields");
        assert_eq!(fields.len(), 2, "both of them: {fields:?}");
        assert_eq!(pubs.len(), 1, "only the public one: {pubs:?}");
        assert_eq!(pubs[0].as_str(), Some("url"));
    }

    #[test]
    fn a_header_name_is_told_apart_from_an_ordinary_key() {
        // `req.get(k)` in Express is also a generic getter, so this gate is
        // the only thing standing between a header report and a report of
        // every property lookup in the codebase. It has to accept the names
        // headers really have — hyphenated, `X-`-prefixed, and the three
        // common ones that are neither — and refuse the rest.
        for header in [
            "content-type",
            "X-Request-Id",
            "x-tenant",
            "Authorization",
            "authorization",
            "Accept",
            "cookie",
            "COOKIE",
        ] {
            assert!(looks_like_header(header), "{header} is a header name");
        }
        for key in ["user", "id", "tenantId", "", "session"] {
            assert!(!looks_like_header(key), "{key:?} is an ordinary key");
        }
    }

    #[test]
    fn an_as_any_cast_is_recognised_only_when_it_is_really_one() {
        // `as any` is state escaping the type system, and the point says so —
        // a consumer weighs it differently from a typed one. Match it too
        // loosely and ordinary identifiers containing those letters are
        // flagged; too tightly and the escape hatch goes unreported.
        assert!(contains_as_any("(req as any).tenant = 1"));
        assert!(contains_as_any("req as any"));
        assert!(contains_as_any("x = (y as any);"));

        // Not a cast: the letters appear inside a name.
        assert!(!contains_as_any("has_any_value"));
        assert!(!contains_as_any("parseAsAnything(x)"));
        assert!(!contains_as_any("const canvas_anytime = 1"));
        assert!(!contains_as_any("req as anything"));
        assert!(!contains_as_any(""));
    }

    #[test]
    fn the_inversion_pass_trades_certainty_for_reach_and_says_so() {
        // A second, deliberately loose pass: every assignment onto a function
        // PARAMETER is an inject, whatever its type, and a read is an extract
        // only when some inject used the same field. It exists to catch state
        // in code the typed pass cannot see, and its findings are advisory —
        // which is exactly why its rules must be the ones described: loosen
        // them further and every object mutation in the codebase becomes a
        // finding; tighten them and the pass has no reason to exist.
        let src = "\
function mw(anything, other) {
  anything.tenant = 1;
  other.unrelated = 2;
  const t = anything.tenant;
  const u = anything.never;
  local.x = 3;
  return [t, u];
}
";
        let tree = parse_ts(src);
        let mut points = Vec::new();
        extract_state_flow_inversion(&tree, src, "i.ts", &mut points);

        let seen: Vec<(&str, u32)> = points
            .iter()
            .map(|p| (p.type_name.as_str(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![("tenant", 2), ("unrelated", 3), ("tenant", 4)],
            "both parameter writes, and only the read whose field was written: \
             `anything.never` was never injected and `local` is not a parameter: {points:?}",
        );

        use crate::models::StateFlowType::*;
        assert!(matches!(points[2].flow_type, Extract));
        assert!(matches!(points[0].flow_type, Inject));
    }

    #[test]
    fn a_nestjs_parameter_decorator_is_itself_a_state_read() {
        // `find(@User() user: UserEntity)` reads request state — NestJS
        // resolves the decorator and hands the value in. There is no property
        // access to spot: the decorator IS the read, and a controller written
        // this way is otherwise completely silent.
        let src = "\
@Controller()
class C {
  find(@User() user: UserEntity, @CurrentUser() me: UserEntity) {
    return [user, me];
  }
}
";
        let tree = parse_ts(src);
        let mut points = Vec::new();
        extract_state_flow_evidence(&tree, src, "c.ts", &mut points);

        assert_eq!(points.len(), 2, "one per decorated parameter: {points:?}");
        for p in &points {
            assert!(matches!(p.flow_type, crate::models::StateFlowType::Extract));
            assert_eq!(p.type_name, "user", "both decorators name the same thing");
            assert_eq!(p.line_number, 3);
            assert!(
                p.signals.inside_typed_framework,
                "a NestJS controller is one"
            );
        }
    }

    #[test]
    fn request_state_is_seen_through_nestjs_koa_and_a_user_defined_request_type() {
        // TypeScript is where the frameworks disagree most, and each shape is
        // its own rule:
        //
        //  - NestJS writes `handle(@Req() req: Request)`. The decorator is the
        //    framework's own idiom and it sits exactly where the parameter
        //    name is looked for — miss it and a NestJS controller reports no
        //    request state at all, while the same code without the decorator
        //    reports it fine.
        //  - Koa carries state on `ctx.state`.
        //  - A project's OWN `MyRequest` interface counts as a request shape
        //    when it looks like one, so a handler typed with it is not blind.
        //  - `(req as any).x = …` is state escaping through a cast, and the
        //    point says so rather than being dropped.
        let src = "\
interface MyRequest { headers: any; body: any; params: any; }

@Controller()
class UserController {
  handle(@Req() req: Request) {
    req.user = load();
    return req.user;
  }
}

function koa(ctx: Context) {
  ctx.state.tenant = 1;
  const t = ctx.state.tenant;
  return t;
}

function shaped(req: MyRequest) {
  req.tenant = 1;
  const h = req.headers[\"x-a\"];
  return h;
}

function loose(req: any) {
  (req as any).sneaky = 1;
}
";
        let tree = parse_ts(src);
        let mut points = Vec::new();
        extract_state_flow_evidence(&tree, src, "a.ts", &mut points);

        let seen: Vec<(&str, u32)> = points
            .iter()
            .map(|p| (p.type_name.as_str(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("user", 6),
                ("user", 7),
                ("tenant", 12),
                ("tenant", 13),
                ("tenant", 18),
                ("x-a", 19),
                ("sneaky", 24),
            ],
            "every framework's shape, each on its own line: {points:?}",
        );

        use crate::models::StateFlowType::*;
        assert!(matches!(points[0].flow_type, Inject), "the NestJS write");
        assert!(matches!(points[1].flow_type, Extract), "and the read back");
        assert!(matches!(points[5].flow_type, HeaderRead));

        // A point found inside a typed framework is stronger evidence than one
        // found on an untyped object, and a cast is weaker still — a consumer
        // weighs them differently, so the flags have to be right.
        assert!(
            points[0].signals.inside_typed_framework,
            "NestJS is a typed framework"
        );
        assert!(
            points[4].signals.inside_typed_framework,
            "so is a declared request shape"
        );
        assert!(
            points[6].signals.escapes_via_any_cast,
            "`as any` is state escaping through a cast: {:?}",
            points[6].signals,
        );
        assert!(!points[6].signals.inside_typed_framework);
    }

    #[test]
    fn ts_out_of_line_route_handler_is_marked_http_route() {
        // Same route-registration linking must work through the TS extractor.
        let src = "\
function handler(req: Request, res: Response): void { res.send('ok'); }\n\
const app = express();\n\
app.get('/health', handler);\n";
        let tree = parse_ts(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "app.ts", &mut entities);
        let h = entities.iter().find(|e| e.name == "handler").unwrap();
        assert_eq!(
            h.entry_point,
            Some(crate::models::EntryPointKind::HttpRoute),
            "TS out-of-line-registered handler must be an HttpRoute entry point",
        );
    }

    #[test]
    fn ts_class_inheritance_emitted_as_extends() {
        let src = "class Base {}\ninterface Iface {}\nclass Sub extends Base implements Iface {}\n";
        let tree = parse_ts(src);
        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "m.ts", &mut deps);
        let targets: Vec<&str> = deps
            .iter()
            .filter(|d| d.source.ends_with("::Sub"))
            .map(|d| d.target.as_str())
            .collect();
        assert!(targets.contains(&"Base"), "extends Base, got {targets:?}");
        assert!(
            targets.contains(&"Iface"),
            "implements Iface, got {targets:?}"
        );
    }

    #[test]
    fn ts_enum_variants_and_type_fields_in_metadata() {
        let source = "\
enum Color { Red, Green = 2, Blue }\n\
interface Shape { id: number; label: string; }\n\
class Box { width: number; height: number; depth = 0; }\n";
        let tree = parse_ts(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "t.ts", &mut entities);

        let en = entities.iter().find(|e| e.name == "Color").unwrap();
        let variants: std::collections::HashMap<&str, &str> = en
            .metadata
            .get("variants")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v.get("name").unwrap().as_str().unwrap(),
                    v.get("arity").unwrap().as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(variants.get("Red"), Some(&"unit"));
        assert_eq!(variants.get("Green"), Some(&"unit"));
        assert_eq!(variants.get("Blue"), Some(&"unit"));

        let iface = entities.iter().find(|e| e.name == "Shape").unwrap();
        let ifields: Vec<&str> = iface
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(ifields, vec!["id", "label"]);

        let cls = entities.iter().find(|e| e.name == "Box").unwrap();
        let cfields: Vec<&str> = cls
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(cfields, vec!["width", "height", "depth"]);
    }

    #[test]
    fn ts_method_visibility_and_pub_fields() {
        // Regression for the D0 visibility fix: method visibility must reflect
        // the real access modifier (not a hardcoded Public), and `pub_fields`
        // must be the PUBLIC subset of `fields` (private field excluded).
        let source = "\
class Account {\n\
    public balance: number = 0;\n\
    private secret: string = \"\";\n\
    public deposit(n: number) { this.balance += n; }\n\
    private audit() { return this.secret; }\n\
}\n";
        let tree = parse_ts(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "t.ts", &mut entities);

        let cls = entities.iter().find(|e| e.name == "Account").unwrap();

        // `fields` is UNCHANGED — every field, order preserved.
        let fields: Vec<&str> = cls
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["balance", "secret"]);

        // `pub_fields` INCLUDES the public field, EXCLUDES the private one.
        let pub_fields: Vec<&str> = cls
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pub_fields, vec!["balance"]);

        // A PRIVATE method is Visibility::Private; a public one stays Public.
        let deposit = entities.iter().find(|e| e.name == "deposit").unwrap();
        assert_eq!(deposit.visibility, Visibility::Public);
        let audit = entities.iter().find(|e| e.name == "audit").unwrap();
        assert_eq!(audit.visibility, Visibility::Private);
    }

    #[test]
    fn ts_string_union_type_alias_is_enum() {
        let source = "\
export type Color = 'Red' | 'Green' | 'Blue';\n\
type Pair = { a: number };\n";
        let tree = parse_ts(source);
        let mut entities = Vec::new();
        extract_entities(&tree, source, "t.ts", &mut entities);

        let color = entities.iter().find(|e| e.name == "Color").unwrap();
        assert_eq!(color.entity_type, EntityKind::Enum);
        let variants: std::collections::HashMap<&str, &str> = color
            .metadata
            .get("variants")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v.get("name").unwrap().as_str().unwrap(),
                    v.get("arity").unwrap().as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(variants.get("Red"), Some(&"unit"));
        assert_eq!(variants.get("Green"), Some(&"unit"));
        assert_eq!(variants.get("Blue"), Some(&"unit"));

        // A non-union object-type alias stays Interface with no variants.
        let pair = entities.iter().find(|e| e.name == "Pair").unwrap();
        assert_eq!(pair.entity_type, EntityKind::Interface);
        assert!(!pair.metadata.contains_key("variants"));
    }

    fn evidence(source: &str) -> Vec<StateFlowPoint> {
        let tree = parse_ts(source);
        let mut pts = Vec::new();
        extract_state_flow_evidence(&tree, source, "test.ts", &mut pts);
        pts
    }

    fn inversion(source: &str) -> Vec<StateFlowPoint> {
        let tree = parse_ts(source);
        let mut pts = Vec::new();
        extract_state_flow_inversion(&tree, source, "test.ts", &mut pts);
        pts
    }

    // --- Evidence strategy ---

    #[test]
    fn test_evidence_domain_request_type_not_treated_as_framework() {
        // Regression: a parameter typed `IsolationRequest` (or any user-defined
        // type whose name happens to contain `Request`) must NOT be treated as
        // an HTTP-framework Request — otherwise plain domain-object reads like
        // `request.workflowType` get emitted as Evidence Extract points and
        // pollute the resolver with unmatchable noise.
        let src = r#"
interface IsolationRequest { workflowType: string; identifier: string; }
function generateBranchName(request: IsolationRequest): string {
    if (request.workflowType === "issue") {
        return request.identifier;
    }
    return "";
}
"#;
        let pts = evidence(src);
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Extract)
            .collect();
        assert!(
            extracts.is_empty(),
            "domain type ending in `Request` must not yield Evidence Extracts: {:?}",
            extracts
        );
    }

    #[test]
    fn test_evidence_express_untyped_inject() {
        let src = r#"
function middleware(req, res, next) {
    req.user = { id: 1 };
    next();
}
"#;
        let pts = evidence(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .collect();
        assert_eq!(injects.len(), 1, "expected 1 inject, got {:?}", pts);
        assert_eq!(injects[0].type_name, "user");
        assert!(!injects[0].signals.has_explicit_type);
    }

    #[test]
    fn test_evidence_express_typed_inject() {
        let src = r#"
function middleware(req: Request, res: Response) {
    req.user = { id: 1 };
}
"#;
        let pts = evidence(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .collect();
        assert_eq!(injects.len(), 1);
        assert!(injects[0].signals.has_explicit_type);
        assert!(injects[0].signals.inside_typed_framework);
    }

    #[test]
    fn test_evidence_user_defined_request_shaped_interface() {
        // User-defined interface that looks like a Request (has headers + user
        // + body). The extractor should treat `AuthedRequest` as request-like
        // even though it's not in the framework whitelist.
        let src = r#"
interface AuthedRequest {
    headers: Record<string, string>;
    body: any;
    user?: { id: string; role: string };
}
function handler(req: AuthedRequest) {
    req.context = { trace: '1' };
    const role = req.user;
}
"#;
        let pts = evidence(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .collect();
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Extract)
            .collect();
        assert!(
            !injects.is_empty(),
            "inject on req.context = … should fire; points={:?}",
            pts
        );
        assert!(
            !extracts.is_empty(),
            "extract on req.user should fire; points={:?}",
            pts
        );
        assert!(
            injects[0].signals.inside_typed_framework,
            "user-defined Request-shaped interface should set inside_typed_framework"
        );
    }

    #[test]
    fn test_evidence_user_interface_must_have_two_request_fields() {
        // An interface with ONLY one Request-shape field does not qualify —
        // we don't want to treat plain DTOs as Request types.
        let src = r#"
interface PartialDto {
    headers: string; // only 1 request-shape field → not a Request type
}
function f(p: PartialDto) {
    p.extra = 'x';
}
"#;
        let pts = evidence(src);
        // Should not emit an Inject here because `p` isn't recognized as a
        // Request-shaped type.
        assert!(
            pts.iter()
                .all(|p| p.flow_type != StateFlowType::Inject || p.signals.escapes_via_any_cast),
            "1-field interface must not promote to Request-shape; points={:?}",
            pts
        );
    }

    #[test]
    fn test_evidence_any_cast_surfaced() {
        let src = r#"
function middleware(req, res) {
    (req as any).foo = 42;
}
"#;
        let pts = evidence(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .collect();
        assert_eq!(injects.len(), 1, "{:?}", pts);
        assert!(
            injects[0].signals.escapes_via_any_cast,
            "any-cast signal must be surfaced"
        );
    }

    #[test]
    fn test_evidence_nestjs_headers_decorator() {
        let src = r#"
@Controller()
class UsersController {
    getUser(@Headers('x-tenant') tenant: string) {
        return tenant;
    }
}
"#;
        let pts = evidence(src);
        let hdrs: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::HeaderRead)
            .collect();
        assert_eq!(hdrs.len(), 1, "{:?}", pts);
        assert_eq!(hdrs[0].type_name, "x-tenant");
        assert!(hdrs[0].signals.inside_typed_framework);
    }

    #[test]
    fn test_evidence_koa_ctx_state_roundtrip() {
        let src = r#"
function mw(ctx, next) {
    ctx.state.user = { id: 1 };
    return next();
}
function handler(ctx) {
    const u = ctx.state.user;
    return u;
}
"#;
        let pts = evidence(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .collect();
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Extract)
            .collect();
        assert_eq!(injects.len(), 1, "{:?}", pts);
        assert_eq!(extracts.len(), 1, "{:?}", pts);
        assert_eq!(injects[0].type_name, "user");
        assert_eq!(extracts[0].type_name, "user");
        assert!(injects[0].signals.key_is_string_literal);
    }

    #[test]
    fn test_evidence_hono_set_get_header() {
        let src = r#"
app.use(async (c, next) => {
    c.set('user', { id: 1 });
    const tid = c.req.header('X-Tenant-ID');
    await next();
});
app.get('/me', (c) => {
    const u = c.get('user');
    return c.json(u);
});
"#;
        let pts = evidence(src);
        let injects: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .collect();
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Extract)
            .collect();
        let hdrs: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::HeaderRead)
            .collect();
        assert_eq!(injects.len(), 1, "{:?}", pts);
        assert_eq!(extracts.len(), 1, "{:?}", pts);
        assert_eq!(hdrs.len(), 1, "{:?}", pts);
        assert!(injects[0].signals.key_is_string_literal);
    }

    #[test]
    fn test_evidence_any_cast_extract_read() {
        let src = r#"
function handler(req) {
    const u = (req as any).user;
    return u;
}
"#;
        let pts = evidence(src);
        let extracts: Vec<_> = pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Extract)
            .collect();
        assert_eq!(extracts.len(), 1, "{:?}", pts);
        assert!(extracts[0].signals.escapes_via_any_cast);
    }

    // --- Inversion strategy ---

    #[test]
    fn test_inversion_catches_dto_mutation_evidence_does_not() {
        let src = r#"
function applyDefaults(cfg) {
    cfg.timeout = 30;
}
"#;
        let e_pts = evidence(src);
        let i_pts = inversion(src);
        let e_injects = e_pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .count();
        let i_injects = i_pts
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .count();
        assert_eq!(e_injects, 0, "Evidence must not catch DTO mutation");
        assert_eq!(
            i_injects, 1,
            "Inversion must catch DTO mutation, got {:?}",
            i_pts
        );
        let first = &i_pts[0];
        assert_eq!(first.signals.strategy, StateFlowStrategy::Inversion);
    }

    #[test]
    fn test_inversion_catches_at_least_what_evidence_catches() {
        let src = r#"
function middleware(req, res) {
    req.user = { id: 1 };
}
"#;
        let e_injects = evidence(src)
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .count();
        let i_injects = inversion(src)
            .iter()
            .filter(|p| p.flow_type == StateFlowType::Inject)
            .count();
        assert!(
            i_injects >= e_injects,
            "inversion {} < evidence {}",
            i_injects,
            e_injects
        );
    }

    #[test]
    fn test_inversion_signals_strategy_marker() {
        let src = r#"
function h(ctx) {
    ctx.foo = 1;
}
"#;
        let pts = inversion(src);
        assert!(!pts.is_empty());
        for p in &pts {
            assert_eq!(p.signals.strategy, StateFlowStrategy::Inversion);
        }
    }
}
