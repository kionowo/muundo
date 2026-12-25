//! Kotlin-specific tree-sitter extraction (tree-sitter-kotlin-ng).
//!
//! Minimal extractor mirroring `java.rs`. Extracts class / interface / object
//! declarations (all surface as `class_declaration` / `object_declaration`),
//! top-level functions and methods (`function_declaration`), `import`
//! statements, and `call_expression` call edges. State-flow / FFI extraction
//! is out of scope — this is what the testmap COVERS edges need.

use super::{node_text, qualified_name, walk_tree};
use crate::models::{
    ArgumentFlow, BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity,
    EntityKind, LoopSpan, RegexLiteral, RegexOrigin, UseDefChain, Visibility,
};
use crate::parser::parents::Up;
use std::collections::HashMap;

// A SECONDARY CONSTRUCTOR IS A FUNCTION, and Kotlin writes it without a name:
// the name is the class's. Without this kind a `constructor(…) : this(…)` had
// no entity, its delegation call was attributed to the file rather than to the
// constructor making it, and could not be resolved at all.
//
// The PRIMARY constructor is deliberately not here. It is the class's own
// header — `class Crc32(private val table: IntArray)` — so an entity for it
// would be a second declaration sharing the class's first line, and the two
// then compete to be the one a changed line belongs to. Its parameters are
// already reported as the class's fields.
const FUNCTION_NODE_KINDS: &[&str] = &["function_declaration", "secondary_constructor"];

// Scope-qualifying ancestors: class/object AND enclosing functions (nested
// `fun`s / local functions), so homonymous nested functions stay distinct.
pub(crate) const SCOPE_KINDS: &[&str] = &[
    "class_declaration",
    "object_declaration",
    "function_declaration",
    "secondary_constructor",
];

/// What a Kotlin closure is written as: a lambda `{ x -> … }` and an
/// anonymous `fun (x: B) { … }`, each `outer::<closure#N>`; and an `init { …
/// }` block, its class's `C::<init#N>`. A call in an `init` block was the
/// file's own code, `<module>`, so `helper()` there was in no class; the
/// block runs in the constructor, with the instance as `this`.
const CLOSURE_KINDS: &[(&str, &str)] = &[
    ("lambda_literal", "closure"),
    ("anonymous_function", "closure"),
    ("anonymous_initializer", "init"),
];

/// The declarations a closure written inside is a method of.
const TYPE_KINDS: &[&str] = &[
    "class_declaration",
    "object_declaration",
    "object_literal",
    "companion_object",
];

/// The tracker every Kotlin extraction walk shares: the entities and the
/// calls name each closure alike, so a call's caller is an entity.
fn kotlin_scope_tracker<'s>(
    source: &'s str,
    file_path: &'s str,
) -> crate::parser::ScopeTracker<'s> {
    crate::parser::ScopeTracker::new(source, file_path, FUNCTION_NODE_KINDS, "name", SCOPE_KINDS)
        .naming_closures(CLOSURE_KINDS)
}

/// The names a Kotlin closure declares: `a, b` of `{ a, b -> … }`, `x` of
/// `fun (x: B)`; none for `{ … }`, whose `it` is implicit, nor for a
/// destructured `{ (k, v) -> … }`, nor for `init`.
fn closure_parameters(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(list) = kotlin_named_child(node, "lambda_parameters") else {
        return extract_kotlin_parameters(node, source);
    };
    let mut cursor = list.walk();
    let names = list
        .named_children(&mut cursor)
        .filter(|p| p.kind() == "variable_declaration")
        .filter_map(|p| kotlin_first_identifier(p, source))
        .collect();
    names
}

/// The declared parameters of a Kotlin function, in source order.
///
/// Kotlin never had a `returns_args` extractor, so unlike the other languages
/// there was no parameter walk to lift: this one is written from the grammar.
/// `function_value_parameters` holds one `parameter` per declaration, whose
/// name is its `simple_identifier` — the type follows the `:` and is not
/// recorded here.
pub(crate) fn extract_kotlin_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(list) = kotlin_named_child(func_node, "function_value_parameters") else {
        return Vec::new();
    };
    let mut params = Vec::new();
    let mut cur = list.walk();
    for child in list.named_children(&mut cur) {
        if child.kind() != "parameter" {
            continue;
        }
        // Collect through the cursor, then use — a value borrowed from `inner`
        // outlives it otherwise (E0597), the same reason `kotlin_named_child`
        // above binds before returning.
        let mut inner = child.walk();
        let id = child
            .named_children(&mut inner)
            .find(|c| c.kind() == "simple_identifier" || c.kind() == "identifier");
        if let Some(id) = id {
            params.push(super::node_text(id, source).to_string());
        }
    }
    params
}

/// Every 0-indexed parameter position a Kotlin function hands straight back.
///
/// Kotlin was the one language without this: `returns_args` was hard-coded to
/// an empty list, so a Kotlin function passing a parameter through was
/// indistinguishable from one transforming it, and taint could not be
/// propagated across a Kotlin call boundary.
///
/// Two return forms, and both count:
///
/// ```kotlin
/// fun f(a: Int): Int { return a }   // return_expression inside the block
/// fun g(a: Int) = a                 // expression body, no `return` keyword
/// ```
///
/// Nested functions and lambdas are pruned: their returns belong to them. A
/// `return@label` inside a lambda is left alone for the same reason — it does
/// not return from this function.
pub(crate) fn extract_kotlin_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_kotlin_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }
    let Some(body) = kotlin_named_child(func_node, "function_body") else {
        return Vec::new();
    };

    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    let mut note = |node: tree_sitter::Node| {
        if node.kind() != "simple_identifier" && node.kind() != "identifier" {
            return;
        }
        let text = super::node_text(node, source);
        if let Some(idx) = params.iter().position(|p| p == text) {
            matched.insert(idx as u32);
        }
    };

    // Expression body: `fun g(a: Int) = a`. The body IS the returned value, so
    // a bare identifier there is a pass-through with no `return` to find.
    let mut cur = body.walk();
    let direct: Vec<tree_sitter::Node> = body
        .named_children(&mut cur)
        .filter(|c| c.kind() != "comment")
        .collect();
    if let [only] = direct.as_slice() {
        if !matches!(only.kind(), "statements" | "block") {
            note(*only);
        }
    }

    crate::parser::walk_tree_pruned(
        body,
        &|n| matches!(n.kind(), "function_declaration" | "lambda_literal"),
        &mut |n| {
            // `return_expression` in this grammar (tree-sitter-kotlin-ng), not
            // the `jump_expression` some Kotlin grammars use — checked against
            // the parse tree rather than assumed.
            if n.kind() != "return_expression" {
                return;
            }
            // `return@label x` returns from a lambda, not from this function.
            let text = super::node_text(n, source);
            if text.trim_start().starts_with("return@") {
                return;
            }
            let mut c = n.walk();
            let kids: Vec<tree_sitter::Node> = n
                .named_children(&mut c)
                .filter(|k| k.kind() != "comment")
                .collect();
            if let [value] = kids.as_slice() {
                note(*value);
            }
        },
    );
    matched.into_iter().collect()
}

/// Build a Kotlin entity with the fields every kind shares: position, snippet,
/// parameters and pass-through returns. Visibility starts Public; callers
/// overwrite it and add metadata or body features for their kind.
fn make_entity(
    name: String,
    qname: String,
    kind: EntityKind,
    file_path: &str,
    node: tree_sitter::Node,
    source: &str,
) -> Entity {
    Entity {
        name,
        qualified_name: qname,
        entity_type: kind,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        // Only a callable has parameters; for a class or a property the walk
        // finds no list and returns empty, which is the same answer.
        parameters: extract_kotlin_parameters(node, source),
        returns_args: extract_kotlin_returns_args(node, source),
    }
}

/// First direct named child of `node` whose kind matches `kind`.
fn kotlin_named_child<'a>(
    node: tree_sitter::Node<'a>,
    kind: &str,
) -> Option<tree_sitter::Node<'a>> {
    let mut cur = node.walk();
    // Collect through the cursor, then return — a bare `.find()` returns a
    // value borrowing `cur`, which is dropped at fn end (E0597).
    let found = node.named_children(&mut cur).find(|c| c.kind() == kind);
    found
}

/// First bare `identifier` named child of `node` (used for class-parameter and
/// property names, which the kotlin-ng grammar exposes positionally rather than
/// via a `name` field).
fn kotlin_first_identifier(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cur = node.walk();
    let found = node
        .named_children(&mut cur)
        .find(|c| c.kind() == "identifier");
    found.map(|c| node_text(c, source).to_string())
}

/// Kotlin declaration visibility. Mirrors `rust_lang::check_rust_visibility`
/// but the signal sits ONE LEVEL DEEPER: a `modifiers` child node holds a
/// `visibility_modifier` child. Applies uniformly to `class_declaration` /
/// `object_declaration` / `function_declaration` / `class_parameter` /
/// `property_declaration` (all expose a `modifiers` child in this grammar).
///
/// SECURITY INVARIANT: never downgrade a genuinely-public symbol to Private —
/// a consumer's rule gates on `visibility == "public"`, so a false-private would
/// silently drop a finding. When the grammar signal is absent or unrecognised
/// we therefore default to Public: no `modifiers` child means the Kotlin
/// default (public); `private`/`internal` → Private (package-private maps to
/// Private, as `Visibility` has no `Package`); `protected` → Protected.
fn check_kotlin_visibility(node: tree_sitter::Node, source: &str) -> Visibility {
    let modifiers = match kotlin_named_child(node, "modifiers") {
        Some(m) => m,
        None => return Visibility::Public,
    };
    let mut cur = modifiers.walk();
    for child in modifiers.named_children(&mut cur) {
        if child.kind() == "visibility_modifier" {
            return match node_text(child, source).trim() {
                "private" | "internal" => Visibility::Private,
                "protected" => Visibility::Protected,
                _ => Visibility::Public,
            };
        }
    }
    Visibility::Public
}

/// Enum-entry names + arity for a Kotlin `enum class` (its `class_declaration`
/// carries an `enum_class_body` child). Each `enum_entry`'s name is its first
/// `identifier`; arity is `"struct"` when the entry has constructor
/// `value_arguments` or a `class_body`, else `"unit"`. Mirrors
/// `rust_enum_variants`; stored in `metadata["variants"]`.
fn kotlin_enum_variants(class_node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match kotlin_named_child(class_node, "enum_class_body") {
        Some(b) => b,
        None => return out,
    };
    let mut bc = body.walk();
    for entry in body.named_children(&mut bc) {
        if entry.kind() != "enum_entry" {
            continue;
        }
        if let Some(variant) = kotlin_enum_entry_variant(entry, source) {
            out.push(variant);
        }
    }
    out
}

/// One `enum_entry` as `{ "name", "arity" }`, or `None` when the entry has no
/// name identifier.
fn kotlin_enum_entry_variant(entry: tree_sitter::Node, source: &str) -> Option<serde_json::Value> {
    let mut has_payload = false;
    let mut name: Option<String> = None;
    let mut ec = entry.walk();
    for ch in entry.named_children(&mut ec) {
        match ch.kind() {
            "identifier" if name.is_none() => {
                name = Some(node_text(ch, source).to_string());
            }
            "value_arguments" | "class_body" => has_payload = true,
            _ => {}
        }
    }
    let n = name?;
    let arity = if has_payload { "struct" } else { "unit" };
    Some(serde_json::json!({ "name": n, "arity": arity }))
}

/// Field names for a Kotlin `class_declaration` (incl. `data class`):
/// primary-constructor `class_parameter` names plus `property_declaration`
/// names in the `class_body`. Mirrors `rust_struct_fields`.
///
/// Returns `(fields, pub_fields)`: `fields` is every field name (stored in
/// `metadata["fields"]` — unchanged format, many tests assert it); `pub_fields`
/// is the PUBLIC subset of those names (stored in `metadata["pub_fields"]`),
/// used by the multilang compile-repair directive to steer codegen toward
/// accessors instead of private fields. A field's visibility is read with
/// `check_kotlin_visibility` on the `class_parameter` / `property_declaration`
/// node itself.
fn kotlin_class_fields(
    class_node: tree_sitter::Node,
    source: &str,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut fields = KotlinFields::default();
    let mut cur = class_node.walk();
    for ch in class_node.named_children(&mut cur) {
        match ch.kind() {
            "primary_constructor" => fields.add_constructor_parameters(ch, source),
            "class_body" => fields.add_body_properties(ch, source),
            _ => {}
        }
    }
    (fields.all, fields.public)
}

/// Field names of one Kotlin class as [`kotlin_class_fields`] returns them,
/// accumulated in source order.
#[derive(Default)]
struct KotlinFields {
    /// Every field name.
    all: Vec<serde_json::Value>,
    /// The names whose declaration is public.
    public: Vec<serde_json::Value>,
}

impl KotlinFields {
    /// Add the `class_parameter` names of a `primary_constructor`.
    fn add_constructor_parameters(&mut self, ctor: tree_sitter::Node, source: &str) {
        let Some(params) = kotlin_named_child(ctor, "class_parameters") else {
            return;
        };
        let mut pc = params.walk();
        for cp in params.named_children(&mut pc) {
            if cp.kind() == "class_parameter" {
                self.add(kotlin_first_identifier(cp, source), cp, source);
            }
        }
    }

    /// Add the `property_declaration` names of a `class_body`.
    fn add_body_properties(&mut self, body: tree_sitter::Node, source: &str) {
        let mut bc = body.walk();
        for m in body.named_children(&mut bc) {
            if m.kind() != "property_declaration" {
                continue;
            }
            if let Some(vd) = kotlin_named_child(m, "variable_declaration") {
                self.add(kotlin_first_identifier(vd, source), m, source);
            }
        }
    }

    /// Add one field name, also to the public subset when `declaration` (the
    /// node carrying the modifiers) is public. A missing name adds nothing.
    fn add(&mut self, name: Option<String>, declaration: tree_sitter::Node, source: &str) {
        let Some(name) = name else {
            return;
        };
        if check_kotlin_visibility(declaration, source) == Visibility::Public {
            self.public.push(serde_json::Value::String(name.clone()));
        }
        self.all.push(serde_json::Value::String(name));
    }
}

/// Extract class/object/function declarations from a Kotlin parse tree.
///
/// Kotlin's grammar emits `class_declaration` for both `class` and
/// `interface`, and `object_declaration` for `object`/companion singletons —
/// all modelled as [`EntityKind::Class`]. A `function_declaration` inside a
/// class/object body is a [`EntityKind::Method`]; at file scope it is a
/// [`EntityKind::Function`].
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut scopes = kotlin_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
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
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    let closure =
        crate::parser::closure_entity(node, (source, file_path), scopes, TYPE_KINDS, || {
            closure_parameters(node, source)
        });
    if let Some(closure) = closure {
        entities.push(closure);
        return;
    }
    let entity = match node.kind() {
        "class_declaration" | "object_declaration" => {
            kotlin_class_entity(node, source, file_path, scopes)
        }
        "function_declaration" => kotlin_function_entity(node, source, file_path, scopes),
        "secondary_constructor" => kotlin_constructor_entity(node, source, file_path, scopes),
        _ => None,
    };
    if let Some(entity) = entity {
        entities.push(entity);
    }
}

/// The Method entity of a SECONDARY constructor, which Kotlin writes with no
/// name.
///
/// Named after its class, as Java and C# name theirs, so `this(…)` reaches
/// `Class::Class` by the rule that already resolves those two.
fn kotlin_constructor_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> Option<Entity> {
    let class = enclosing_kotlin_class(node)?;
    let name = node_text(class.child_by_field_name("name")?, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    let mut entity = make_entity(name, qname, EntityKind::Method, file_path, node, source);
    entity.visibility = check_kotlin_visibility(node, source);
    Some(entity)
}

/// The `class_declaration` or `object_declaration` a node sits in.
fn enclosing_kotlin_class(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(current.kind(), "class_declaration" | "object_declaration") {
            return Some(current);
        }
        at = current.up();
    }
    None
}

/// `this.<Class>` or `super.<Base>` for a `: this(…)` / `: super(…)` clause.
fn delegated_constructor(node: tree_sitter::Node, source: &str) -> Option<String> {
    let text = node_text(node, source);
    let keyword = if text.trim_start().starts_with("this") {
        "this"
    } else if text.trim_start().starts_with("super") {
        "super"
    } else {
        return None;
    };
    let class = enclosing_kotlin_class(node)?;
    let named = match keyword {
        "this" => node_text(class.child_by_field_name("name")?, source).to_string(),
        _ => kotlin_base_name(class, source)?,
    };
    Some(format!("{keyword}.{named}"))
}

/// The first `delegation_specifier` of a class, without its type arguments.
fn kotlin_base_name(class: tree_sitter::Node, source: &str) -> Option<String> {
    let specifiers = kotlin_named_child(class, "delegation_specifiers")?;
    let mut cursor = specifiers.walk();
    let first = specifiers.named_children(&mut cursor).next()?;
    let text = node_text(first, source);
    let text = text.split(['<', '(']).next().unwrap_or(text);
    text.trim().rsplit('.').next().map(str::to_string)
}

/// The Class entity of a named `class_declaration` / `object_declaration`,
/// with its enum variants or its field names in metadata.
fn kotlin_class_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> Option<Entity> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    let mut entity = make_entity(name, qname, EntityKind::Class, file_path, node, source);
    entity.visibility = check_kotlin_visibility(node, source);
    // An `enum class` surfaces as a `class_declaration` with an
    // `enum_class_body` child → record variants; otherwise record
    // constructor/property field names.
    if kotlin_named_child(node, "enum_class_body").is_some() {
        insert_non_empty(&mut entity, "variants", kotlin_enum_variants(node, source));
    } else {
        let (fields, pub_fields) = kotlin_class_fields(node, source);
        insert_non_empty(&mut entity, "fields", fields);
        // NEW key, guarded exactly like `fields`: the public
        // subset of field names, for the accessor-steering
        // compile-repair directive.
        insert_non_empty(&mut entity, "pub_fields", pub_fields);
    }
    Some(entity)
}

/// Store `values` as the array `metadata[key]`, only when there is at least
/// one, so an entity with none carries no key at all.
fn insert_non_empty(entity: &mut Entity, key: &str, values: Vec<serde_json::Value>) {
    if !values.is_empty() {
        entity
            .metadata
            .insert(key.to_string(), serde_json::Value::Array(values));
    }
}

/// The Function (file scope) or Method (inside a class, object or function)
/// entity of a named `function_declaration`, with its body features.
fn kotlin_function_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
) -> Option<Entity> {
    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    let kind = if scope.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    let mut entity = make_entity(name.clone(), qname, kind, file_path, node, source);
    entity.visibility = check_kotlin_visibility(node, source);
    entity.body_features = Some(extract_kotlin_body_features(node, &name, source));
    if is_an_expect_declaration(node, source) {
        entity
            .metadata
            .insert("expect".to_string(), serde_json::Value::Bool(true));
    }
    Some(entity)
}

/// The classes, objects and functions a file declares at its top level, by
/// name — what an import of `package.Name` can reach in it.
pub fn top_level_names(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .filter(|n| {
            matches!(
                n.kind(),
                "class_declaration" | "object_declaration" | "function_declaration"
            )
        })
        .filter_map(|n| n.child_by_field_name("name"))
        .map(|name| node_text(name, source).to_string())
        .collect()
}

/// Emit class-inheritance edges (`DependencyType::Extends`) for Kotlin: for
/// `class Sub : Base(), Iface`, an edge from the subclass qualified_name to each
/// supertype named in a `delegation_specifier` (Kotlin uses `:` for both extends
/// and implements; the G22 consumer treats them alike). The first identifier in
/// a specifier is the supertype name (constructor args come after).
pub fn extract_inheritance(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    let mut scopes = kotlin_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        inheritance_node(node, source, file_path, dependencies, scopes);
    });
}

/// Per-node visitor behind [`extract_inheritance`] — also dispatched by the
/// single-pass [`extract_core_facts`] traversal.
pub(crate) fn inheritance_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    if node.kind() != "class_declaration" {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let source_qn = qualified_name(file_path, scope.as_deref(), &name);
    // class_declaration → `delegation_specifiers` (plural) → each
    // `delegation_specifier` → `user_type`/`constructor_invocation` → the
    // supertype `identifier`. The FIRST identifier in the specifier (pre-order)
    // is the supertype name, before any constructor `value_arguments`.
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if child.kind() != "delegation_specifiers" {
            continue;
        }
        let mut dc = child.walk();
        for spec in child.children(&mut dc) {
            if spec.kind() != "delegation_specifier" {
                continue;
            }
            let mut base: Option<String> = None;
            walk_tree(spec, &mut |t| {
                if base.is_none() && t.kind() == "identifier" {
                    base = Some(node_text(t, source).to_string());
                }
            });
            if let Some(b) = base {
                dependencies.push(Dependency::declared(
                    source_qn.clone(),
                    b,
                    DependencyType::Extends,
                    DependencyStrength::Strong,
                ));
            }
        }
    }
}

/// Extract `import` statements as dependency edges (the dotted path text).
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
/// single-pass [`extract_core_facts`] traversal.
pub(crate) fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    if node.kind() == "import" {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "qualified_identifier" || child.kind() == "identifier" {
                let target = node_text(child, source).to_string();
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
                break;
            }
        }
    }
}

/// Callee name of a `call_expression`.
///
/// `add(1, 2)` → `add` (direct `identifier`, unchanged); `obj.method()` →
/// `obj.method` — the FULL `navigation_expression` text, receiver included,
/// same convention as the Python/TS extractors. Keeping only the member after
/// the final dot made `external.run()` indistinguishable from a bare `run()`,
/// so resolution bound it to any same-named LOCAL function, fabricating a
/// local call edge. Chained/constructor receivers (`Foo().method()`,
/// `a.b().c()`) keep their receiver text too — previously they yielded an
/// EMPTY callee (the receiver is not a direct `identifier` child) and the
/// edge was dropped entirely.
fn kotlin_callee(node: tree_sitter::Node, source: &str) -> String {
    // `obj?.int(n)` and `peeked!!.value()` CALL WHAT `obj.int(n)` CALLS: a
    // safe call and a non-null assertion change what happens to a null, not
    // the declaration reached. Written as they are, the resolver read
    // `obj?` as no receiver at all and kept the bare `int`.
    kotlin_callee_as_written(node, source)
        .replace("?.", ".")
        .replace("!!.", ".")
}

/// The callee exactly as the source spells it, `?.` and `!!.` included.
fn kotlin_callee_as_written(node: tree_sitter::Node, source: &str) -> String {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "identifier" => return node_text(child, source).to_string(),
            "navigation_expression" => return super::called_expression_text(child, source),
            // `!alreadyEscaped()` PARSES AS `(!alreadyEscaped)()` in this
            // grammar: the operator binds the name, and the call wraps both.
            // The name under the operator is what is called.
            "unary_expression" | "prefix_expression" => {
                return child
                    .child_by_field_name("argument")
                    .or_else(|| child.named_child(0))
                    .map(|inner| match inner.kind() {
                        "navigation_expression" => super::called_expression_text(inner, source),
                        "identifier" => node_text(inner, source).to_string(),
                        _ => String::new(),
                    })
                    .unwrap_or_default();
            }
            "value_arguments" => break,
            _ => {}
        }
    }
    String::new()
}

/// Extract `call_expression` nodes as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut scopes = kotlin_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        call_node(node, source, file_path, call_edges, scopes);
    });
}

/// Every `val x = f()` — the name, and the call that filled it.
///
/// Kotlin infers the type of a property from its initialiser, so
/// `val member = CodeBlock.Builder()` writes `Builder` nowhere a per-name table
/// can see it. What it does write is the call, and the call says what the name
/// holds — which is how the builder pattern, the whole idiom of this language,
/// becomes resolvable at all.
pub(crate) fn collect_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<super::rust_lang::Binding> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "property_declaration" {
            return;
        }
        // A CLASS'S PROPERTY holds in its class, not in every class of the
        // file: `val lexer = Lexer(r)` in one class does not type a `lexer`
        // written in another.
        let region = crate::parser::enclosing_region(node, &["block", "class_body", "source_file"]);
        let (Some(region), Some(name), Some((produced, line))) =
            (region, bound_name(node, source), filled_by(node, source))
        else {
            return;
        };
        found.push(super::rust_lang::Binding {
            from: region.0,
            to: region.1,
            name,
            line,
            produced_by: produced,
            from_a_call: true,
        });
    });
    found
}

/// The one name a property declares, or `None` for a destructuring one.
fn bound_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let declared = crate::parser::first_of_kind(node, &["variable_declaration"])?;
    let named = crate::parser::first_of_kind(declared, &["simple_identifier", "identifier"])?;
    Some(node_text(named, source).to_string())
}

/// The call that produced a property's value, and the line it is written on.
fn filled_by(node: tree_sitter::Node, source: &str) -> Option<(String, u32)> {
    // THE VALUE ITSELF, not a call anywhere under it: `val parameter =
    // builder.parameters[i]` is filled by an indexing, whatever is called
    // further on.
    let declared = crate::parser::first_of_kind(node, &["variable_declaration"])?;
    let mut cursor = node.walk();
    let call = node
        .named_children(&mut cursor)
        .filter(|c| c.start_byte() > declared.end_byte())
        .last()
        .filter(|value| value.kind() == "call_expression")?;
    let called = call.named_child(0)?;
    let name = match called.kind() {
        "navigation_expression" => {
            let text = node_text(called, source);
            text.rsplit('.').next().unwrap_or(text)
        }
        _ => node_text(called, source),
    };
    let name = name.trim();
    (!name.is_empty() && !name.contains(char::is_whitespace))
        .then(|| (name.to_string(), crate::parser::call_site_line(call)))
}

/// The branch a type test narrows a name in: `(start, end, color, RGB)` for
/// `is RGB -> …` under `when (color)`, or for `if (color is RGB) …`. A
/// negated test, `!is`, narrows nothing here.
fn a_smart_cast(node: tree_sitter::Node, source: &str) -> Option<(u32, u32, String, String)> {
    let (name, written, branch) = match node.kind() {
        "when_entry" => {
            let mut cursor = node.walk();
            let conditions: Vec<tree_sitter::Node> = node
                .children_by_field_name("condition", &mut cursor)
                .collect();
            let [test] = conditions[..] else { return None };
            if test.kind() != "type_test" || node_text(test, source).trim_start().starts_with('!') {
                return None;
            }
            let subject = crate::parser::first_of_kind(node.up()?, &["when_subject"])?;
            let name = subject
                .named_child(0)
                .filter(|n| n.kind() == "identifier")?;
            let branch = super::last_named_child(node)?;
            (name, test.named_child(0)?, branch)
        }
        "if_expression" => {
            let condition = node.child_by_field_name("condition")?;
            if condition.kind() != "is_expression" || node_text(condition, source).contains("!is") {
                return None;
            }
            let name = condition
                .child_by_field_name("left")
                .filter(|n| n.kind() == "identifier")?;
            let mut cursor = node.walk();
            let branch = node
                .named_children(&mut cursor)
                .find(|c| c.id() != condition.id() && c.start_byte() > condition.end_byte())?;
            (name, condition.child_by_field_name("right")?, branch)
        }
        _ => return None,
    };
    Some((
        branch.start_position().row as u32 + 1,
        branch.end_position().row as u32 + 1,
        node_text(name, source).to_string(),
        crate::parser::bare_type_name(written, source)?,
    ))
}

/// Every name whose TYPE the source writes, with the region it holds in.
///
/// Kotlin writes the type after the name — `r: Reader`, `val w: Writer` — and
/// a class's own `val` reaches every method of the class. `val q = make()`
/// writes no type and contributes nothing.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    let elements = element_types(tree, source);
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        // `for (spec in specs)` where `specs: Iterable<AnnotationSpec>` was
        // written: the variable holds one `AnnotationSpec` for the loop.
        if node.kind() == "for_statement" {
            if let Some(typed) = a_typed_loop_variable(node, source, &elements) {
                found.push(typed);
            }
            return;
        }
        // A SMART CAST: `is RGB -> color.convertTo(this)` in `when (color)`,
        // and `if (color is RGB) …`, hold `color` as an `RGB` in that branch.
        if let Some(narrowed) = a_smart_cast(node, source) {
            found.push(narrowed);
            return;
        }
        let region = match node.kind() {
            "parameter" => crate::parser::enclosing_region(
                node,
                &[
                    "function_declaration",
                    "secondary_constructor",
                    "lambda_literal",
                ],
            ),
            "class_parameter" => {
                crate::parser::enclosing_region(node, &["class_declaration", "object_declaration"])
            }
            "variable_declaration" => {
                crate::parser::enclosing_region(node, &["block", "class_body", "source_file"])
            }
            _ => return,
        };
        let (Some(region), Some(name)) = (
            region,
            crate::parser::first_of_kind(node, &["identifier", "simple_identifier"]),
        ) else {
            return;
        };
        let named = crate::parser::first_of_kind(node, &["user_type", "nullable_type"])
            .and_then(|written| crate::parser::bare_type_name(written, source))
            .or_else(|| what_an_elvis_constructs(node, source));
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
    found
}

/// `val lexer = passedLexer ?: Lexer(reader)`: the class constructed on the
/// right of the `?:`, which is what the name holds when the left is null.
fn what_an_elvis_constructs(declaration: tree_sitter::Node, source: &str) -> Option<String> {
    let property = declaration
        .up()
        .filter(|p| p.kind() == "property_declaration")?;
    let mut cursor = property.walk();
    let value = property
        .named_children(&mut cursor)
        .filter(|c| c.start_byte() > declaration.end_byte())
        .last()?;
    let text = node_text(value, source);
    let (_, right) = text.rsplit_once("?:")?;
    let right = right.trim();
    let constructed = right.split('(').next()?.trim();
    let starts_upper = constructed.chars().next().is_some_and(char::is_uppercase);
    (starts_upper
        && right.contains('(')
        && constructed.chars().all(|c| c.is_alphanumeric() || c == '_'))
    .then(|| constructed.to_string())
}

/// Fields of every class and object: `(the type, the field, the field's own
/// type)`.
///
/// A primary-constructor parameter and a body property both hold a type: the
/// one written after the name (`val lexer: Lexer`), or the one constructed
/// into it (`val lexer = Lexer(reader)`). A property typed neither way holds
/// nothing anyone can follow.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let (owner, declared) = match node.kind() {
            "class_parameter" => (owning_type_name(node, source), node),
            "property_declaration" => {
                let Some(declared) = kotlin_named_child(node, "variable_declaration") else {
                    return;
                };
                (owning_type_name(node, source), declared)
            }
            _ => return,
        };
        let (Some(owner), Some(name)) = (owner, kotlin_first_identifier(declared, source)) else {
            return;
        };
        let written = crate::parser::first_of_kind(declared, &["user_type", "nullable_type"])
            .and_then(|written| dotted_type_name(written, source))
            .or_else(|| constructed_type(node, source));
        if let Some(named) = written {
            // UNDER THE NESTED PATH TOO. Eleven classes nest a `Builder`, and
            // `FunSpec.Builder`'s `body` is not `TypeSpec.Builder`'s: a reader
            // that knows which `Builder` it holds asks by the dotted name.
            if let Some(dotted) = owning_type_path(node, source) {
                if dotted != owner {
                    found.push((dotted, name.clone(), named.clone()));
                }
            }
            found.push((owner, name, named));
        }
    });
    found
}

/// A written type with its nesting kept: `CodeBlock.Builder` for `kdoc:
/// CodeBlock.Builder`, which eleven nested `Builder`s would otherwise share;
/// the bare name for a type written without a path.
fn dotted_type_name(written: tree_sitter::Node, source: &str) -> Option<String> {
    let user = match written.kind() {
        "nullable_type" => crate::parser::first_of_kind(written, &["user_type"])?,
        _ => written,
    };
    let mut cursor = user.walk();
    let names: Vec<&str> = user
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "identifier")
        .map(|c| node_text(c, source))
        .collect();
    match names.len() {
        0 | 1 => crate::parser::bare_type_name(written, source),
        _ => Some(names.join(".")),
    }
}

/// The dotted path of the classes a member sits in: `FunSpec.Builder` for a
/// property of the `Builder` nested in `FunSpec`.
fn owning_type_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut names = Vec::new();
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(current.kind(), "class_declaration" | "object_declaration") {
            if let Some(name) = current.child_by_field_name("name") {
                names.push(node_text(name, source).to_string());
            }
        }
        at = current.up();
    }
    names.reverse();
    (!names.is_empty()).then(|| names.join("."))
}

/// The class or object a declaration sits in, when the declaration is a
/// direct member of it: a primary-constructor parameter, or a property of
/// its body. A property inside a method is a local, and belongs to no type.
fn owning_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let holder = match node.kind() {
        "class_parameter" => node.up()?.up()?.up()?,
        _ => {
            let body = node.up()?;
            if body.kind() != "class_body" {
                return None;
            }
            body.up()?
        }
    };
    if !matches!(holder.kind(), "class_declaration" | "object_declaration") {
        return None;
    }
    holder
        .child_by_field_name("name")
        .map(|name| node_text(name, source).to_string())
}

/// The type a property is constructed into: `val lexer = Lexer(reader)` holds
/// a `Lexer`. A call to a lower-case name is a function, and says nothing of
/// what it returns.
fn constructed_type(node: tree_sitter::Node, source: &str) -> Option<String> {
    let (name, _) = filled_by(node, source)?;
    if name.starts_with(|c: char| c.is_ascii_uppercase()) {
        return Some(name);
    }
    // `internal val body = CodeBlock.builder()` holds what `CodeBlock.builder`
    // returns, which another file declares: the call is recorded, marked, and
    // followed when the type is asked for.
    let call = crate::parser::first_of_kind(node, &["call_expression"])?;
    let called = node_text(call.named_child(0)?, source).trim();
    (called.contains('.') && !called.contains(char::is_whitespace)).then(|| format!("={called}"))
}

/// The EXTENSION FUNCTIONS a file declares: `(line, the name, the receiver
/// type)`.
///
/// `fun Char.isJavaIdentifierStart()` writes the receiver's type before the
/// name, where a member function writes nothing. The call `c.isJavaIdentifierStart()`
/// reaches it through no scope, so the pair is what a resolver needs to tell
/// `Char.`'s from `CodePoint.`'s.
pub(crate) fn collect_extension_methods(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_declaration" {
            return;
        }
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let mut cursor = node.walk();
        let receiver = node
            .named_children(&mut cursor)
            .take_while(|child| child.start_byte() < name.start_byte())
            .find(|child| matches!(child.kind(), "user_type" | "nullable_type"))
            .and_then(|written| crate::parser::bare_type_name(written, source));
        if let Some(receiver) = receiver {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                receiver,
            ));
        }
    });
    found
}

/// An extension function's body, `(start, end)` as `(line, column)`, and the
/// type it extends, dotted as written.
pub type ExtensionBody = ((u32, u32), (u32, u32), String);

/// The body of every EXTENSION FUNCTION and the type it extends, dotted as
/// written: `(start, end, receiver)`, positions as `(line, column)`.
///
/// Inside `fun PropertySpec.Builder.transient() = addAnnotation(…)`, `this` is
/// the `PropertySpec.Builder`, and a bare call asks it before the class around
/// the function — as a lambda's receiver is asked.
pub(crate) fn collect_extension_bodies(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<ExtensionBody> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_declaration" {
            return;
        }
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let mut cursor = node.walk();
        let receiver = node
            .named_children(&mut cursor)
            .take_while(|child| child.start_byte() < name.start_byte())
            .find(|child| matches!(child.kind(), "user_type" | "nullable_type"))
            .and_then(|written| dotted_type_name(written, source));
        let Some(receiver) = receiver else {
            return;
        };
        let at = |p: tree_sitter::Point| (p.row as u32 + 1, p.column as u32 + 1);
        found.push((at(name.end_position()), at(node.end_position()), receiver));
    });
    found
}

/// Where the RECEIVER of a trailing lambda is read from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LambdaHost {
    /// `buildCodeBlock { … }`: the function called declares its last
    /// parameter as `T.() -> U`, and `T` is the receiver.
    Declared(String),
    /// `with(b) { … }`, `b.apply { … }`: the receiver is what the name holds.
    Named(String),
    /// `CodeBlock.builder().apply { … }`: what the factory returns, written
    /// `=Owner.factory` as a field filled by a call is.
    Filled(String),
    /// `Builder().apply { … }`: the type constructed.
    Constructed(String),
    /// `val ext: B.() -> Unit = { … }`: the receiver its declared function
    /// type writes, as written.
    Typed(String),
}

/// A trailing lambda that has a receiver, and what its receiver is read from:
/// `(start, end)` as `(line, column)`, 1-based, and the host.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LambdaReceiver {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub host: LambdaHost,
}

/// Scope functions whose lambda gets an `it` and not a receiver: a bare call
/// inside one is not asked of anything.
const IT_SCOPE_FUNCTIONS: &[&str] = &["also", "let", "takeIf", "takeUnless"];
/// Scope functions whose lambda's receiver is the object they are called on.
const THIS_SCOPE_FUNCTIONS: &[&str] = &["apply", "run"];

/// Every TRAILING LAMBDA whose receiver a bare call inside it may reach.
///
/// `buildCodeBlock { add("\n") }` writes `add` bare, and Kotlin asks the
/// lambda's receiver — a `CodeBlock.Builder` — before the class the call is
/// written in. The receiver is known from the function called (its last
/// parameter's type), from `with(x)` and `x.apply`/`x.run` (what `x` is), or
/// from what a factory or a constructor returns. `also` and `let` give `it`
/// and no receiver, and are left out.
pub(crate) fn collect_lambda_receivers(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<LambdaReceiver> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if let Some(typed) = a_lambda_typed_with_a_receiver(node, source) {
            found.push(typed);
            return;
        }
        if node.kind() != "call_expression" {
            return;
        }
        let Some(lambda) = kotlin_named_child(node, "annotated_lambda")
            .and_then(|a| kotlin_named_child(a, "lambda_literal"))
        else {
            return;
        };
        let Some(host) = lambda_host(node, source) else {
            return;
        };
        let at = |p: tree_sitter::Point| (p.row as u32 + 1, p.column as u32 + 1);
        found.push(LambdaReceiver {
            start: at(lambda.start_position()),
            end: at(lambda.end_position()),
            host,
        });
    });
    found
}

/// A lambda a declaration types with a receiver: in `val ext: B.() -> Unit
/// = { helper() }`, `this` is a `B`, and `helper()` is `B`'s where `B`
/// declares one — it was the class's around the declaration.
fn a_lambda_typed_with_a_receiver(node: tree_sitter::Node, source: &str) -> Option<LambdaReceiver> {
    if node.kind() != "lambda_literal" {
        return None;
    }
    let declaration = node.up().filter(|p| p.kind() == "property_declaration")?;
    let mut stack = vec![declaration];
    let mut function_type = None;
    while let Some(n) = stack.pop() {
        if n.kind() == "function_type" {
            function_type = Some(n);
            break;
        }
        let mut cursor = n.walk();
        stack.extend(
            n.named_children(&mut cursor)
                .filter(|c| c.id() != node.id()),
        );
    }
    let receiver = the_receiver_a_function_type_writes(function_type?, source)?;
    let at = |p: tree_sitter::Point| (p.row as u32 + 1, p.column as u32 + 1);
    Some(LambdaReceiver {
        start: at(node.start_position()),
        end: at(node.end_position()),
        host: LambdaHost::Typed(receiver),
    })
}

/// `B` of `B.() -> Unit`, dotted as written; `None` for `(B) -> Unit`.
fn the_receiver_a_function_type_writes(
    function_type: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    // The receiver is written BEFORE the parameter list, as a direct
    // child: `_receiver_type` is hidden in this grammar.
    let mut cursor = function_type.walk();
    let receiver = function_type
        .named_children(&mut cursor)
        .take_while(|c| c.kind() != "function_type_parameters")
        .find(|c| matches!(c.kind(), "user_type" | "nullable_type"))
        .and_then(|written| dotted_type_name(written, source));
    receiver
}

/// The host of the trailing lambda a call passes: where its receiver is read
/// from, or `None` when it has none to ask.
fn lambda_host(node: tree_sitter::Node, source: &str) -> Option<LambdaHost> {
    let mut called = node.named_child(0)?;
    // `with(b) { … }` and `f(x) { … }` PARSE AS A CALL OF A CALL in this
    // grammar: the arguments sit in an inner `call_expression`, and the
    // lambda is applied to it. The inner one's callee is the name called.
    let mut arguments = kotlin_named_child(node, "value_arguments");
    if called.kind() == "call_expression"
        && kotlin_named_child(called, "annotated_lambda").is_none()
    {
        arguments = kotlin_named_child(called, "value_arguments");
        called = called.named_child(0)?;
    }
    match called.kind() {
        "identifier" => host_of_a_bare_name(node_text(called, source), arguments, source),
        "navigation_expression" => host_of_a_member(called, source),
        _ => None,
    }
}

/// `with(b) { }` asks what `b` is; `buildCodeBlock { }` asks the function
/// called; a bare `apply { }` or `let { }` keeps the `this` already in scope.
fn host_of_a_bare_name(
    name: &str,
    arguments: Option<tree_sitter::Node>,
    source: &str,
) -> Option<LambdaHost> {
    if name == "with" {
        let args = arguments.filter(|args| args.named_child_count() == 1)?;
        let arg = args.named_child(0)?;
        return receiver_written_as(super::last_named_child(arg)?, source);
    }
    if THIS_SCOPE_FUNCTIONS.contains(&name) || IT_SCOPE_FUNCTIONS.contains(&name) {
        return None;
    }
    Some(LambdaHost::Declared(name.to_string()))
}

/// `b.apply { }` asks what `b` is; `b.also { }` gives `it` and asks nothing;
/// any other `x.f { }` asks the function called.
fn host_of_a_member(called: tree_sitter::Node, source: &str) -> Option<LambdaHost> {
    let member = super::last_named_child(called)?;
    let name = node_text(member, source);
    if IT_SCOPE_FUNCTIONS.contains(&name) {
        return None;
    }
    if THIS_SCOPE_FUNCTIONS.contains(&name) {
        return receiver_written_as(called.named_child(0)?, source);
    }
    Some(LambdaHost::Declared(name.to_string()))
}

/// A lambda as `it` sees it: its span, the names it declares, and — for one
/// that declares none, so `it` is its single parameter — where the type of
/// `it` is read from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ItLambda {
    pub start: (u32, u32),
    pub end: (u32, u32),
    /// The parameters the lambda writes: empty for an implicit `it`.
    pub parameters: Vec<String>,
    /// `x.let { }` / `x.also { }`: what `x` is (`Named`, `Filled`,
    /// `Constructed`); `mapChildren { }`: the function called (`Declared`),
    /// whose last parameter's function type names it. `None` where neither
    /// says.
    pub host: Option<LambdaHost>,
}

/// EVERY lambda, with what `it` holds inside it where that is written.
///
/// All of them, and not only the ones with a known host: `it` belongs to the
/// INNERMOST lambda that declares no parameter, and a lambda left out would let
/// a call in it read the `it` of one around it.
pub(crate) fn collect_it_lambdas(tree: &tree_sitter::Tree, source: &str) -> Vec<ItLambda> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "lambda_literal" {
            return;
        }
        let parameters: Vec<String> = kotlin_named_child(node, "lambda_parameters")
            .map(|list| {
                let mut names = Vec::new();
                walk_tree(list, &mut |n| {
                    if n.kind() == "identifier"
                        && n.up().is_some_and(|p| p.kind() == "variable_declaration")
                    {
                        names.push(node_text(n, source).to_string());
                    }
                });
                names
            })
            .unwrap_or_default();
        let host = if parameters.is_empty() {
            node.up()
                .filter(|p| p.kind() == "annotated_lambda")
                .and_then(|p| p.up())
                .filter(|call| call.kind() == "call_expression")
                .and_then(|call| it_host(call, source))
        } else {
            None
        };
        let at = |p: tree_sitter::Point| (p.row as u32 + 1, p.column as u32 + 1);
        found.push(ItLambda {
            start: at(node.start_position()),
            end: at(node.end_position()),
            parameters,
            host,
        });
    });
    found
}

/// Where the `it` of a trailing lambda passed to `call` is read from.
fn it_host(call: tree_sitter::Node, source: &str) -> Option<LambdaHost> {
    let mut called = call.named_child(0)?;
    if called.kind() == "call_expression"
        && kotlin_named_child(called, "annotated_lambda").is_none()
    {
        called = called.named_child(0)?;
    }
    match called.kind() {
        "identifier" => {
            let name = node_text(called, source);
            let scope = IT_SCOPE_FUNCTIONS.contains(&name) || THIS_SCOPE_FUNCTIONS.contains(&name);
            (!scope && name != "with").then(|| LambdaHost::Declared(name.to_string()))
        }
        "navigation_expression" => {
            let member = super::last_named_child(called)?;
            let name = node_text(member, source);
            if IT_SCOPE_FUNCTIONS.contains(&name) {
                receiver_written_as(called.named_child(0)?, source)
            } else if THIS_SCOPE_FUNCTIONS.contains(&name) {
                None
            } else {
                Some(LambdaHost::Declared(name.to_string()))
            }
        }
        _ => None,
    }
}

/// Every function whose LAST parameter is a function type of exactly one
/// parameter and no receiver: `(name, that parameter's type, dotted)`.
///
/// `fun <T> mapChildren(block: (JsonObject) -> T)` — a trailing lambda passed
/// to it that declares no parameter receives a `JsonObject` as `it`.
pub(crate) fn collect_it_parameters(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_declaration" {
            return;
        }
        let (Some(name), Some(function_type)) = (
            node.child_by_field_name("name"),
            last_parameters_function_type(node),
        ) else {
            return;
        };
        let has_receiver = {
            let mut cursor = function_type.walk();
            let found = function_type
                .named_children(&mut cursor)
                .take_while(|c| c.kind() != "function_type_parameters")
                .any(|c| matches!(c.kind(), "user_type" | "nullable_type"));
            found
        };
        let Some(parameters) = kotlin_named_child(function_type, "function_type_parameters") else {
            return;
        };
        if has_receiver || parameters.named_child_count() != 1 {
            return;
        }
        let only = parameters.named_child(0).and_then(|p| {
            if matches!(p.kind(), "user_type" | "nullable_type") {
                Some(p)
            } else {
                crate::parser::first_of_kind(p, &["user_type", "nullable_type"])
            }
        });
        if let Some(written) = only.and_then(|w| dotted_type_name(w, source)) {
            found.push((node_text(name, source).to_string(), written));
        }
    });
    found
}

/// Every Kotlin function, with whether its LAST parameter takes a lambda:
/// `(name, takes one)`.
///
/// A trailing lambda can only be passed to a function whose last parameter
/// is a function type, so a `fun mapChildren()` declared in a test is not a
/// function `mapChildren { … }` can call, and must not make the one that is
/// look ambiguous.
pub(crate) fn collect_trailing_lambda_takers(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_declaration" {
            return;
        }
        if let Some(name) = node.child_by_field_name("name") {
            found.push((
                node_text(name, source).to_string(),
                last_parameters_function_type(node).is_some(),
            ));
        }
    });
    found
}

/// The function type a declaration's last parameter is written with.
fn last_parameters_function_type(declaration: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let parameters = kotlin_named_child(declaration, "function_value_parameters")?;
    let mut cursor = parameters.walk();
    let last = parameters
        .named_children(&mut cursor)
        .filter(|p| p.kind() == "parameter")
        .last()?;
    let mut stack = vec![last];
    while let Some(n) = stack.pop() {
        if n.kind() == "function_type" {
            return Some(n);
        }
        let mut cursor = n.walk();
        stack.extend(n.named_children(&mut cursor));
    }
    None
}

/// What an expression a scope function is called on says about its type:
/// a name, a factory call `Owner.factory()`, or a construction `Type()`.
fn receiver_written_as(expr: tree_sitter::Node, source: &str) -> Option<LambdaHost> {
    match expr.kind() {
        "identifier" => Some(LambdaHost::Named(node_text(expr, source).to_string())),
        "call_expression" => {
            // Arguments only: a call with its own trailing lambda is a
            // builder of something else.
            if kotlin_named_child(expr, "annotated_lambda").is_some() {
                return None;
            }
            let called = expr.named_child(0)?;
            let text = node_text(called, source);
            if text.contains(char::is_whitespace) || text.contains(['(', '?']) {
                return None;
            }
            match called.kind() {
                "navigation_expression" => Some(LambdaHost::Filled(format!("={text}"))),
                "identifier" if text.starts_with(char::is_uppercase) => {
                    Some(LambdaHost::Constructed(text.to_string()))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Every function whose LAST parameter is a function type with a receiver:
/// `(name, the receiver type, dotted as written)`.
///
/// `fun buildCodeBlock(builderAction: CodeBlock.Builder.() -> Unit)` — a
/// trailing lambda passed to it runs with a `CodeBlock.Builder` as `this`.
pub(crate) fn collect_receiver_lambda_parameters(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "function_declaration" {
            return;
        }
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let Some(parameters) = kotlin_named_child(node, "function_value_parameters") else {
            return;
        };
        let mut cursor = parameters.walk();
        let last = parameters
            .named_children(&mut cursor)
            .filter(|p| p.kind() == "parameter")
            .last();
        let Some(last) = last else {
            return;
        };
        let mut stack = vec![last];
        let mut function_type = None;
        while let Some(n) = stack.pop() {
            if n.kind() == "function_type" {
                function_type = Some(n);
                break;
            }
            let mut cursor = n.walk();
            stack.extend(n.named_children(&mut cursor));
        }
        let Some(function_type) = function_type else {
            return;
        };
        if let Some(receiver) = the_receiver_a_function_type_writes(function_type, source) {
            found.push((node_text(name, source).to_string(), receiver));
        }
    });
    found
}

/// Every interface a class DELEGATES with `by`: `(the class, the interface)`.
///
/// `class JsonObject(val map: MutableMap<…>) : MutableMap<…> by map` — the
/// compiler writes a forwarding method for each of the interface's members
/// into the class, and no source declares them.
pub(crate) fn collect_delegations(tree: &tree_sitter::Tree, source: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "explicit_delegation" {
            return;
        }
        let mut at = node.up();
        while let Some(current) = at {
            if matches!(current.kind(), "class_declaration" | "object_declaration") {
                break;
            }
            at = current.up();
        }
        let class = at.and_then(|c| c.child_by_field_name("name"));
        let interface = node
            .named_child(0)
            .and_then(|written| crate::parser::bare_type_name(written, source));
        if let (Some(class), Some(interface)) = (class, interface) {
            found.push((node_text(class, source).to_string(), interface));
        }
    });
    found
}

/// Whether a declaration carries the `expect` modifier: the common half of an
/// `expect`/`actual` pair, which no platform compiles and no call reaches.
fn is_an_expect_declaration(node: tree_sitter::Node, source: &str) -> bool {
    let Some(modifiers) = kotlin_named_child(node, "modifiers") else {
        return false;
    };
    let mut cursor = modifiers.walk();
    let expects = modifiers
        .named_children(&mut cursor)
        .any(|m| m.kind() == "platform_modifier" && node_text(m, source).trim() == "expect");
    expects
}

/// The ELEMENT type of every name declared with a generic type: `specs:
/// Iterable<AnnotationSpec>` says `specs` holds `AnnotationSpec`s. By name
/// for the whole file, which is as far as a loop over it looks.
fn element_types(tree: &tree_sitter::Tree, source: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "parameter" | "class_parameter" | "variable_declaration"
        ) {
            return;
        }
        let (Some(name), Some(written)) = (
            crate::parser::first_of_kind(node, &["identifier", "simple_identifier"]),
            crate::parser::first_of_kind(node, &["user_type", "nullable_type"]),
        ) else {
            return;
        };
        let Some(arguments) = crate::parser::first_of_kind(written, &["type_arguments"]) else {
            return;
        };
        // ONE ARGUMENT: a `Map<K, V>` iterates entries, not keys.
        if arguments.named_child_count() != 1 {
            return;
        }
        let Some(element) = arguments
            .named_child(0)
            .and_then(|projection| crate::parser::first_of_kind(projection, &["user_type"]))
            .and_then(|inner| crate::parser::bare_type_name(inner, source))
        else {
            return;
        };
        found
            .entry(node_text(name, source).to_string())
            .and_modify(|seen: &mut String| {
                if *seen != element {
                    seen.clear();
                }
            })
            .or_insert(element);
    });
    found.retain(|_, element| !element.is_empty());
    found
}

/// The `(from, to, name, type)` a `for` loop's one variable holds over the
/// loop's lines, where the name iterated has a known element type.
fn a_typed_loop_variable(
    node: tree_sitter::Node,
    source: &str,
    elements: &HashMap<String, String>,
) -> Option<(u32, u32, String, String)> {
    let declared = kotlin_named_child(node, "variable_declaration")?;
    let name = kotlin_first_identifier(declared, source)?;
    let mut cursor = node.walk();
    let iterated = node
        .named_children(&mut cursor)
        .find(|child| child.kind() == "identifier" && child.start_byte() > declared.end_byte())?;
    let element = elements.get(node_text(iterated, source))?;
    Some((
        node.start_position().row as u32 + 1,
        node.end_position().row as u32 + 1,
        name,
        element.clone(),
    ))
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
    // `: this(…)` and `: super(…)` ARE calls — to another constructor of this
    // class, or to the base class's.
    if node.kind() == "constructor_delegation_call" {
        if let Some(callee) = delegated_constructor(node, source) {
            call_edges.push(CallEdge {
                caller: scopes
                    .enclosing_function_qualified(node)
                    .unwrap_or_else(|| format!("{}::<module>", file_path)),
                callee,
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
        return;
    }
    if node.kind() == "call_expression" {
        let callee = kotlin_callee(node, source);
        if callee.is_empty() {
            return;
        }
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
            wrote: None,
            column: Some(super::call_site_column(node)),
            declaration_line: None,
            open_reason: None,
        });
    }
}

/// Single-pass composite extraction: entities + imports + inheritance +
/// calls in ONE scope-tracked traversal. Each per-node visitor is the same
/// function the focused extractors dispatch, so the two shapes cannot drift.
pub fn extract_core_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    dependencies: &mut Vec<Dependency>,
    call_edges: Option<&mut Vec<CallEdge>>,
) {
    let mut scopes = kotlin_scope_tracker(source, file_path);
    match call_edges {
        Some(calls) => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies, scopes);
                call_node(node, source, file_path, calls, scopes);
            })
        }
        None => {
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies, scopes);
            })
        }
    }
}

/// First string-literal argument inside a Kotlin `value_arguments` node, with
/// the surrounding quotes stripped. Best-effort — returns `None` when the first
/// argument is not a plain string literal.
fn kotlin_first_string_arg(call_node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cur = call_node.walk();
    for child in call_node.children(&mut cur) {
        if child.kind() != "value_arguments" {
            continue;
        }
        let mut vc = child.walk();
        for arg in child.children(&mut vc) {
            // The literal sits INSIDE a `value_argument` wrapper (possibly
            // after a `name =` label); scanning only the direct children of
            // `value_arguments` never found it, so every captured Kotlin
            // regex pattern came back EMPTY.
            let expr: Option<tree_sitter::Node> = if arg.kind() == "value_argument" {
                let mut ac = arg.walk();
                let last = arg.named_children(&mut ac).last();
                last
            } else {
                Some(arg)
            };
            if let Some(e) = expr {
                if e.kind() == "string_literal" || e.kind() == "multiline_string_literal" {
                    let raw = node_text(e, source);
                    return Some(raw.trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// True when a Kotlin `function_declaration` carries the `suspend` modifier.
/// tree-sitter-kotlin-ng exposes modifiers either under a `modifiers` child or,
/// on some builds, as direct keyword children — check both.
fn kotlin_is_suspend(func_node: tree_sitter::Node, source: &str) -> bool {
    let mut cur = func_node.walk();
    for child in func_node.children(&mut cur) {
        if child.kind() == "modifiers" {
            let mut c2 = child.walk();
            if child
                .children(&mut c2)
                .any(|m| node_text(m, source) == "suspend")
            {
                return true;
            }
        } else if node_text(child, source) == "suspend" {
            return true;
        }
    }
    false
}

/// True when a Kotlin `catch_block` swallows the exception — its `block` has no
/// statements (named children). Best-effort: a comment-only block is also
/// treated as empty (comments are not named in this grammar's block contents).
fn is_kotlin_swallowed_catch(catch: tree_sitter::Node) -> bool {
    let mut cur = catch.walk();
    for child in catch.children(&mut cur) {
        if child.kind() == "block" {
            return child.named_child_count() == 0;
        }
    }
    false
}

/// Extract per-function body features for a Kotlin function / method.
///
/// Mirrors `java.rs::extract_java_body_features`, tailored to the
/// tree-sitter-kotlin-ng grammar:
/// - loops: `for_statement` / `while_statement` / `do_while_statement`
/// - numeric comparisons: a `binary_expression` whose operator is a comparison
///   and which has an identifier/navigation operand and a numeric literal
///   (`number_literal` / `float_literal`) operand
/// - recursion: a `call_expression` whose callee tail identifier == `fn_name`
/// - regex literals: `Regex(...)` constructor calls and `.toRegex()` calls
/// - swallowed exceptions: a `try_expression`'s `catch_block` with an empty body
pub(crate) fn extract_kotlin_body_features(
    func_node: tree_sitter::Node,
    fn_name: &str,
    source: &str,
) -> BodyFeatures {
    // Body is a `function_body` named child (block or expression form).
    let body = match kotlin_named_child(func_node, "function_body") {
        Some(b) => b,
        None => return BodyFeatures::default(),
    };
    let mut features = BodyFeatures {
        // `suspend fun` is Kotlin's async analog — parity with Java (always false)
        // vs the languages with native async. Without this a coroutine handler
        // reads as synchronous and the blocking-call-in-async rule can't fire.
        is_async: kotlin_is_suspend(func_node, source),
        ..Default::default()
    };

    // §M2 — intra-function use-def chains (parity with java.rs).
    let mut use_defs = KotlinUseDefs::default();

    // Prune nested NAMED callables/types; lambdas stay attributed to the parent.
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "function_declaration" | "class_declaration" | "object_declaration"
            )
        },
        &mut |n| {
            collect_kotlin_control_shape(&mut features, n);
            collect_kotlin_call_facts(&mut features, n, fn_name, source);
            use_defs.visit_local(n, source);
        },
    );
    features.use_def_chains = use_defs.into_chains();

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses = crate::parser::parameter_use_lines(
        body,
        source,
        &extract_kotlin_parameters(func_node, source),
    );

    features
}

/// Control-shape facts of one body node: a loop (count and span), a numeric
/// comparison, or a catch that swallows its exception.
fn collect_kotlin_control_shape(features: &mut BodyFeatures, n: tree_sitter::Node) {
    match n.kind() {
        "for_statement" | "while_statement" | "do_while_statement" => {
            features.loop_count += 1;
            features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
        }
        "binary_expression" if is_kotlin_numeric_comparison(n) => {
            features.numeric_comparisons += 1;
        }
        "catch_block" if is_kotlin_swallowed_catch(n) => {
            features.swallowed_exceptions += 1;
        }
        _ => {}
    }
}

/// True when a `binary_expression` compares an identifier or navigation
/// operand with a numeric literal (`count > 10`), the shape of a hard-coded
/// bound.
fn is_kotlin_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        match child.kind() {
            "identifier" | "navigation_expression" => has_ident = true,
            "number_literal" | "float_literal" => has_num = true,
            ">" | "<" | ">=" | "<=" | "==" | "!=" => is_compare = true,
            _ => {}
        }
    }
    is_compare && has_ident && has_num
}

/// Call facts of one body node: recursion, a regex construction and the flow
/// of arguments, all read from a `call_expression`.
fn collect_kotlin_call_facts(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    fn_name: &str,
    source: &str,
) {
    if n.kind() != "call_expression" {
        return;
    }
    let callee = kotlin_callee(n, source);
    // The callee keeps its RECEIVER for call-graph edges; body
    // features match on the TERMINAL callable name — comparing the
    // whole qualified text silently disabled recursion and
    // `.toRegex()` detection the moment receivers were preserved.
    let (receiver, terminal) = match callee.rfind('.') {
        Some(i) => (&callee[..i], &callee[i + 1..]),
        None => ("", callee.as_str()),
    };
    // Self-recursion: same terminal name AND a call on the CURRENT
    // instance (bare or `this.`). `obj.recur()` invokes another
    // object's method — not self-recursion.
    if terminal == fn_name && (receiver.is_empty() || receiver == "this") {
        features.recursive = true;
    }
    // Best-effort regex detection: a `Regex("…")` constructor call
    // (bare or qualified, e.g. `kotlin.text.Regex`) or any
    // `.toRegex()` navigation call, whatever its receiver.
    if terminal == "Regex" || terminal == "toRegex" {
        let pattern = kotlin_first_string_arg(n, source).unwrap_or_default();
        features.regex_literals.push(RegexLiteral {
            pattern,
            flags: String::new(),
            line: n.start_position().row as u32 + 1,
            origin: RegexOrigin::CompileCall,
        });
    }
    // §M3/§M4 — argument flow for taint tracking (does a tainted local
    // reach this call's args?).
    if let Some(flow) = extract_kotlin_arg_flow(&callee, n, source) {
        features.argument_flows.push(flow);
    }
}

/// Definitions and reads collected for one Kotlin use-def scope — a function
/// body, or the module-level properties of a whole file — and turned into
/// chains at the end.
#[derive(Default)]
struct KotlinUseDefs {
    /// First definition line of each name.
    defs: std::collections::HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: std::collections::HashMap<String, Vec<String>>,
    /// Every line a defined name is read on.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl KotlinUseDefs {
    /// One node of a function-body walk: define locals and reassigned names,
    /// record reads of names already defined.
    fn visit_local(&mut self, n: tree_sitter::Node, source: &str) {
        match n.kind() {
            // §M2 — local `val`/`var x = …`: first def of x.
            "property_declaration" => self.define_property(n, source),
            // §M2 — `x = …` reassignment: best-effort first (LHS) identifier.
            "assignment" => self.define_assignment(n, source),
            // §M2 — an identifier use of a known local, excluding declaration-name
            // positions (mirrors the module-level §M7 pass).
            "identifier" => self.record_local_read(n, source),
            _ => {}
        }
    }

    /// Define the name of a `property_declaration` (`val`/`var x = …`) at its
    /// line, with what its initialiser reads.
    fn define_property(&mut self, n: tree_sitter::Node, source: &str) {
        let Some(vd) = kotlin_named_child(n, "variable_declaration") else {
            return;
        };
        let Some(name) = kotlin_first_identifier(vd, source) else {
            return;
        };
        // §M5 — the initialiser, kept for the first def only.
        if !self.defs.contains_key(&name) {
            if let Some(v) = kotlin_initializer(n) {
                self.add_sources(&name, kotlin_def_sources(v, source));
            }
        }
        self.defs
            .entry(name)
            .or_insert(n.start_position().row as u32 + 1);
    }

    /// Define the first (left-hand) identifier of an `assignment`, with what
    /// the assigned expression reads.
    fn define_assignment(&mut self, n: tree_sitter::Node, source: &str) {
        let Some(name) = kotlin_first_identifier(n, source) else {
            return;
        };
        // §M5 — the assigned expression.
        if !self.defs.contains_key(&name) {
            if let Some(v) = n.child_by_field_name("right") {
                self.add_sources(&name, kotlin_def_sources(v, source));
            }
        }
        self.defs
            .entry(name)
            .or_insert(n.start_position().row as u32 + 1);
    }

    /// Keep what `name`'s definition was built from, when it was built from
    /// anything.
    fn add_sources(&mut self, name: &str, sources: Vec<String>) {
        if !sources.is_empty() {
            self.def_sources.insert(name.to_string(), sources);
        }
    }

    /// Record a body identifier as a read of a local, unless it is a
    /// declaration name or sits on the local's own definition line.
    fn record_local_read(&mut self, n: tree_sitter::Node, source: &str) {
        if let Some(parent) = n.up() {
            if kotlin_identifier_is_declaration_name(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if let Some(&def_line) = self.defs.get(text) {
            let line = n.start_position().row as u32 + 1;
            if line != def_line {
                self.uses.entry(text.to_string()).or_default().push(line);
            }
        }
    }

    /// Record a file-wide identifier as a read of a module-level property,
    /// unless it is a declaration name, a name a function binds for itself,
    /// or on the property's own definition line.
    fn record_module_read(&mut self, n: tree_sitter::Node, source: &str) {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            if kotlin_identifier_is_declaration_name(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        let Some(&def_line) = self.defs.get(text) else {
            return;
        };
        // A function that binds the same name — as a parameter or as its own
        // local — is talking about ITS variable, not the file's. Counting it
        // claims a read that never happens.
        if super::name_is_shadowed_by_enclosing_fn(
            n,
            text,
            source,
            &[
                "function_declaration",
                "lambda_literal",
                "anonymous_function",
            ],
            &["parameter", "property_declaration", "variable_declaration"],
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
    fn into_chains(self) -> Vec<UseDefChain> {
        super::use_def_chains_from_maps(self.defs, self.def_sources, self.uses)
    }
}

/// True when an `identifier` is the name being declared rather than a read:
/// any identifier directly under a `variable_declaration`, or the `name` of a
/// `function_declaration`. Declaration name positions are defs, not uses.
fn kotlin_identifier_is_declaration_name(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "variable_declaration" => true,
        "function_declaration" => parent
            .child_by_field_name("name")
            .map(|nm| nm.id() == n.id())
            .unwrap_or(false),
        _ => false,
    }
}

/// §M3/§M4 — argument-flow record for a Kotlin `call_expression`. Reads the
/// `value_arguments` and, per argument, records a lone identifier as a direct
/// positional or otherwise the deep identifiers contained in the expression.
fn extract_kotlin_arg_flow(
    callee: &str,
    call_node: tree_sitter::Node,
    source: &str,
) -> Option<ArgumentFlow> {
    let mut cc = call_node.walk();
    let args = call_node
        .children(&mut cc)
        .find(|c| c.kind() == "value_arguments")?;
    let mut positional: Vec<Option<String>> = Vec::new();
    let mut positional_contained: Vec<Vec<String>> = Vec::new();
    let mut ac = args.walk();
    for va in args.children(&mut ac) {
        if va.kind() != "value_argument" {
            continue;
        }
        // The argument expression is the value_argument's last named child
        // (a leading `name =` label, if any, comes first).
        let mut vc = va.walk();
        let expr = va.named_children(&mut vc).last();
        match expr {
            Some(e) if e.kind() == "identifier" => {
                let name = node_text(e, source).to_string();
                positional.push(Some(name.clone()));
                positional_contained.push(vec![name]);
            }
            Some(e) => {
                positional.push(None);
                let mut idents = collect_kotlin_contained_identifiers(e, source);
                idents.sort();
                idents.dedup();
                positional_contained.push(idents);
            }
            None => {
                positional.push(None);
                positional_contained.push(Vec::new());
            }
        }
    }
    Some(ArgumentFlow {
        callee: callee.to_string(),
        line: call_node.start_position().row as u32 + 1,
        positional,
        positional_contained,
        keyword: std::collections::BTreeMap::new(),
    })
}

/// Every identifier appearing anywhere inside a Kotlin argument expression
/// (f-string-like interpolation, member access, nested calls) — the §M4 deep
/// list used to answer "does tainted `x` reach this call?".
fn collect_kotlin_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() == "identifier" {
            out.push(node_text(n, source).to_string());
        }
    });
    out
}

/// §M5 — the Kotlin binding of [`crate::parser::contained_with_paths`].
fn kotlin_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_kotlin_contained_identifiers,
        kotlin_access_path,
        &["navigation_expression"],
    )
}

/// §M5 — a `navigation_expression` read as an access path. Kotlin spells
/// `this.tenantId` and the receiver chain of `a.b().c` with the SAME node, so
/// only text made of identifiers separated by dots is a path; `?.`, `!!`, `::`,
/// an index or a call anywhere in the chain is not, and is dropped.
fn kotlin_access_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    let text = node_text(node, source);
    let plausible = !text.is_empty()
        && text.split('.').all(|seg| {
            let mut chars = seg.chars();
            matches!(chars.next(), Some(c) if c.is_alphabetic() || c == '_')
                && chars.all(|c| c.is_alphanumeric() || c == '_')
        });
    plausible.then(|| text.to_string())
}

/// §M5 — the initialiser of a `property_declaration`: the named child that
/// follows the `=`. A `val x: String` with no initialiser, or one backed by a
/// `by` delegate or a getter, has no source expression.
fn kotlin_initializer<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let mut cur = node.walk();
    let mut after_eq = false;
    for child in node.children(&mut cur) {
        if after_eq && child.is_named() {
            return Some(child);
        }
        if child.kind() == "=" {
            after_eq = true;
        }
    }
    None
}

/// Module-level use-def chains for Kotlin (parity with `go.rs` §M7).
///
/// Collects `val`/`var` property declarations at file scope and inside
/// `object` / `companion object` singletons (their `class_body`), then records
/// every subsequent identifier use of those names across the file. Instance
/// properties of ordinary `class`/`interface` declarations are NOT module state
/// and are skipped. Best-effort — an empty result is fine for files with no
/// module-level state.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    let mut use_defs = KotlinUseDefs::default();

    // §M7a — collect module-level property names + their def line. A property is
    // module-level when its nearest enclosing scope is the file root or an
    // `object`/`companion object` (not a `class`/`interface` or a function body).
    walk_tree(root, &mut |n| {
        if n.kind() != "property_declaration" || !kotlin_property_is_module_level(n) {
            return;
        }
        use_defs.define_property(n, source);
    });
    if use_defs.defs.is_empty() {
        return;
    }

    // §M7b — every identifier use of a module-level name, excluding the def site
    // itself and the property/function NAME declaration positions. Object members
    // are read via `Object.member` navigation, so the navigation member
    // identifier IS counted as a use (best-effort: a same-named member of an
    // unrelated receiver can over-count, which is acceptable for this signal).
    walk_tree(root, &mut |n| use_defs.record_module_read(n, source));

    chains.extend(use_defs.into_chains());
}

/// True when a `property_declaration`'s nearest enclosing scope is the file root
/// or an `object` / `companion object` singleton (module-level state), rather
/// than an ordinary `class`/`interface` body or a function body.
fn kotlin_property_is_module_level(prop: tree_sitter::Node) -> bool {
    let mut cur = prop.up();
    while let Some(p) = cur {
        match p.kind() {
            "source_file" => return true,
            "object_declaration" | "companion_object" => return true,
            "class_declaration" => return false,
            "function_body" | "function_declaration" | "lambda_literal" => return false,
            _ => {}
        }
        cur = p.up();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> tree_sitter::Tree {
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
            .unwrap();
        p.parse(src, None).unwrap()
    }

    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut es);
        es.into_iter()
            .find(|e| e.name == name)
            .and_then(|e| e.body_features)
            .unwrap_or_else(|| panic!("no body_features for {name}"))
    }

    /// The hosts of every trailing lambda with a receiver, in source order.
    #[test]
    fn a_trailing_lambda_says_where_its_receiver_comes_from() {
        let src = "fun f(b: B) {\n\
          buildCodeBlock { add(1) }\n\
          with(b) { add(2) }\n\
          b.apply { add(3) }\n\
          CodeBlock.builder().apply { add(4) }\n\
          Builder().run { add(5) }\n\
          b.also { add(6) }\n\
          apply { add(7) }\n\
        }\n";
        let found = collect_lambda_receivers(&parse(src), src);
        let hosts: Vec<LambdaHost> = found.into_iter().map(|r| r.host).collect();
        assert_eq!(
            hosts,
            vec![
                LambdaHost::Declared("buildCodeBlock".into()),
                LambdaHost::Named("b".into()),
                LambdaHost::Named("b".into()),
                LambdaHost::Filled("=CodeBlock.builder".into()),
                LambdaHost::Constructed("Builder".into()),
            ]
        );
    }

    /// `T.() -> U` as the last parameter names `T`, dotted as written.
    #[test]
    fn a_receiver_lambda_parameter_names_its_receiver() {
        let src =
            "fun buildCodeBlock(builderAction: CodeBlock.Builder.() -> Unit): CodeBlock = x\n\
          fun plain(action: () -> Unit) {}\n\
          fun first(action: Builder.() -> Unit, n: Int) {}\n";
        assert_eq!(
            collect_receiver_lambda_parameters(&parse(src), src),
            vec![(
                "buildCodeBlock".to_string(),
                "CodeBlock.Builder".to_string()
            )]
        );
    }

    fn uses_of(bf: &BodyFeatures, v: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == v)
            .map(|c| c.use_lines.clone())
    }

    /// Kotlin had no parameter walk at all — no `returns_args` extractor to
    /// lift one from — so this one is written from the grammar and is the only
    /// thing standing between it and an empty list that reads as "takes
    /// nothing".
    /// Kotlin was the one language whose `returns_args` was hard-coded empty,
    /// so a function handing a parameter straight back was indistinguishable
    /// from one transforming it, and taint stopped at every Kotlin call.
    ///
    /// Both return forms count, and the node kind was read off the parse tree
    /// rather than assumed: this grammar emits `return_expression`, not the
    /// `jump_expression` other Kotlin grammars use, and the first attempt
    /// silently found nothing.
    #[test]
    fn kotlin_returns_args_covers_both_return_forms() {
        let src = "fun bloc(a: Int, b: Int): Int { return b }\n\
                   fun expr(a: Int, b: Int): Int = a\n\
                   fun transforme(a: Int, b: Int): Int { return a + b }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut entities);
        let by = |n: &str| {
            entities
                .iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
        };
        assert_eq!(by("bloc").returns_args, vec![1], "`return b` is index 1");
        assert_eq!(
            by("expr").returns_args,
            vec![0],
            "an expression body returns it too"
        );
        assert!(
            by("transforme").returns_args.is_empty(),
            "`a + b` is a transformation, not a pass-through"
        );
    }

    #[test]
    fn kotlin_function_parameters_are_recorded() {
        let src = "fun f(alpha: Int, beta: String): Int {\n\
                   \x20   return alpha\n\
                   }\n\
                   class K {\n\
                   \x20   fun m(gamma: Int) {}\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut entities);

        let f = entities.iter().find(|e| e.name == "f").expect("f");
        assert_eq!(f.parameters, vec!["alpha", "beta"]);

        let m = entities.iter().find(|e| e.name == "m").expect("m");
        assert_eq!(m.parameters, vec!["gamma"]);

        // A class accepts nothing; empty here means "not a callable".
        let k = entities.iter().find(|e| e.name == "K").expect("K");
        assert!(k.parameters.is_empty());
    }

    #[test]
    fn two_nested_kotlin_types_with_one_name_are_two_entities() {
        // A nested Kotlin class or object takes its owner's name too: without
        // it, two same-named nested types are one entity and whichever came
        // second is simply absent from the model.
        let src = "class Outer {\n\
                   \x20   class Inner\n\
                   }\n\
                   class Other {\n\
                   \x20   class Inner\n\
                   }\n\
                   object Registry {\n\
                   \x20   object Inner\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();

        assert!(names.contains(&"A.kt::Outer::Inner"), "{names:?}");
        assert!(names.contains(&"A.kt::Other::Inner"), "{names:?}");
        assert!(names.contains(&"A.kt::Registry::Inner"), "{names:?}");
        assert_eq!(
            names.iter().filter(|n| n.ends_with("::Inner")).count(),
            3,
            "three owners, three types: {names:?}",
        );
    }

    #[test]
    fn kotlin_object_and_companion_hold_module_state_but_a_function_local_does_not() {
        // Kotlin has no top-level `static`: shared state lives in an `object`
        // or a `companion object`, and those are exactly as reachable as a
        // top-level `val`. Missing either leaves a codebase's shared state
        // untracked; counting a function's own `val` as module state puts
        // something that cannot leave its function into file-wide chains.
        let src = "object Config {\n    val Timeout = 30\n}\n\nclass A {\n    companion object {\n        val Shared = 1\n    }\n    suspend fun load(): Int {\n        val local = 2\n        return Config.Timeout + local\n    }\n    fun plain(): Int = 0\n}\n\nenum class Mode { ON, OFF(1) }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);

        let names: Vec<&str> = chains.iter().map(|c| c.variable.as_str()).collect();
        assert!(
            names.contains(&"Timeout"),
            "an `object` property is module state: {names:?}"
        );
        assert!(
            names.contains(&"Shared"),
            "a `companion object` property too: {names:?}"
        );
        assert!(
            !names.contains(&"local"),
            "a function's own val is not: {names:?}"
        );

        // And the same for a local inside a TOP-LEVEL function, where there is
        // no class between it and the file. Without the function boundary the
        // walk runs all the way to the file and calls it module state — which
        // is where the mistake actually bites, because a top-level `fun` is the
        // ordinary shape for Kotlin code that is not in a class.
        let src2 =
            "val real = 1\n\nfun f(): Int {\n    val inner = 2\n    return inner + real\n}\n";
        let tree2 = parse(src2);
        let mut c2 = Vec::new();
        extract_module_chains(&tree2, src2, &mut c2);
        assert_eq!(
            c2.iter().map(|c| c.variable.as_str()).collect::<Vec<_>>(),
            vec!["real"],
            "only the top-level val is module state: {c2:?}",
        );
        let timeout = chains.iter().find(|c| c.variable == "Timeout").unwrap();
        assert_eq!(timeout.def_line, 2);
        assert_eq!(timeout.use_lines, vec![11], "read on line 11");

        let mut es = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut es);
        let find = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
        };

        // `suspend` is Kotlin's async marker. A consumer asking which entry
        // points are asynchronous reads this and nothing else.
        assert!(
            find("load")
                .body_features
                .as_ref()
                .expect("load body")
                .is_async,
            "`suspend fun` is async",
        );
        assert!(
            !find("plain")
                .body_features
                .as_ref()
                .expect("plain body")
                .is_async,
            "a plain fun is not",
        );

        // The local IS a body-level chain, on the line it is declared.
        let bf = find("load").body_features.as_ref().unwrap();
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "local")
                .map(|c| (c.def_line, c.use_lines.clone())),
            Some((10, vec![11])),
            "{:?}",
            bf.use_def_chains,
        );

        // An enum entry that takes arguments is not the same shape as a bare
        // one; the arity is what says so.
        let variants = find("Mode")
            .metadata
            .get("variants")
            .and_then(|v| v.as_array())
            .expect("variants");
        assert_eq!(variants.len(), 2);
        assert_eq!(
            variants[0]["arity"].as_str(),
            Some("unit"),
            "`ON` takes nothing"
        );
        assert_eq!(
            variants[1]["arity"].as_str(),
            Some("struct"),
            "`OFF(1)` does"
        );
    }

    #[test]
    fn kotlin_a_body_records_a_swallow_a_reassignment_and_its_calls() {
        let src = "fun f(n: Int): Int {\n    var total = 0\n    try { g() } catch (e: Exception) {}\n    total = n\n    sink(total)\n    return total\n}\n\nopen class B\nclass C : B()\n";
        let bf = body_of(src, "f");

        assert_eq!(bf.swallowed_exceptions, 1, "the empty catch");

        // The local is defined by its `var` on line 2.
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "total")
                .map(|c| c.def_line),
            Some(2),
        );
        // NOTE — Kotlin counts the target of a reassignment (`total = n` on
        // line 4) as a USE, where the C, Java, C#, Go and Ada extractors treat
        // an assignment target as a write and leave it out. This pins what the
        // code does today; the divergence is real and is not settled here,
        // because changing it moves every Kotlin chain.
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "total")
                .unwrap()
                .use_lines,
            vec![4, 5, 6]
        );

        // A name first seen on the LEFT of an assignment is defined there —
        // nothing else says where it starts.
        let assigned = body_of("fun h(n: Int) {\n    x = n\n    sink(x)\n}\n", "h");
        assert_eq!(
            assigned
                .use_def_chains
                .iter()
                .find(|c| c.variable == "x")
                .map(|c| c.def_line),
            Some(2),
            "the assignment on line 2 defines it: {:?}",
            assigned.use_def_chains,
        );

        // Calls carry the line they are written on and the function they sit
        // in — the only thing pointing a reader at them.
        let mut calls: Vec<CallEdge> = Vec::new();
        let tree = parse(src);
        extract_calls(&tree, src, "A.kt", &mut calls);
        let g = calls
            .iter()
            .find(|c| c.callee == "g")
            .expect("the call to g");
        assert_eq!((g.line_number, g.caller.as_str()), (3, "A.kt::f"));
        let sink = calls
            .iter()
            .find(|c| c.callee == "sink")
            .expect("the call to sink");
        assert_eq!(sink.line_number, 5);

        // A call with no arguments has an empty positional list, not a phantom
        // one; a call with one names it.
        let gf = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "g")
            .expect("flow for g");
        assert_eq!(gf.positional, Vec::<Option<String>>::new());
        let sf = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("flow for sink");
        assert_eq!(sf.positional, vec![Some("total".to_string())]);

        // `class C : B()` is an Extends edge. Without it a type hierarchy has
        // no edges at all, and every subclass reads as unrelated to its base.
        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "A.kt", &mut deps);
        let e = deps
            .iter()
            .find(|d| d.source.ends_with("::C"))
            .expect("C extends something");
        assert_eq!(e.target, "B");
        assert!(matches!(e.dep_type, crate::models::DependencyType::Extends));
    }

    #[test]
    fn kotlin_visibility_module_state_and_a_swallowed_catch() {
        // Four rules, one file.
        let src = "val topLevel = 10\n\nclass A {\n    private val hidden = 1\n    val shown = 4\n    private fun priv() {}\n    protected fun prot() {}\n    internal fun intern() {}\n    fun pub() {}\n    fun f() {\n        try { g() } catch (e: Exception) {}\n        sink(topLevel)\n    }\n}\n\nenum class Color { RED, GREEN }\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut es);
        let find = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
        };

        // Kotlin has FOUR visibility levels and they do not collapse into two.
        // `protected` in particular is neither private nor public: reading it
        // as public publishes a member that subclasses alone may touch;
        // reading it as private hides a real part of the type's contract.
        assert_eq!(find("priv").visibility, Visibility::Private);
        assert_eq!(
            find("prot").visibility,
            Visibility::Protected,
            "protected is its own level"
        );
        assert_eq!(
            find("intern").visibility,
            Visibility::Private,
            "`internal` is module-private"
        );
        assert_eq!(
            find("pub").visibility,
            Visibility::Public,
            "no modifier means public"
        );

        // The fields / pub_fields pair an API surface is computed from.
        let a = find("A");
        let pubs = a
            .metadata
            .get("pub_fields")
            .and_then(|v| v.as_array())
            .expect("pub_fields");
        assert_eq!(pubs.len(), 1, "only the unmarked property: {pubs:?}");
        assert_eq!(pubs[0].as_str(), Some("shown"));

        // A catch that does nothing is a swallowed exception — and one that
        // acts is not. The two are told apart only by whether the block has
        // anything in it.
        assert_eq!(body_of(src, "f").swallowed_exceptions, 1);
        let handled = body_of(
            "fun h() {\n    try { g() } catch (e: Exception) { report(e) }\n}\n",
            "h",
        );
        assert_eq!(
            handled.swallowed_exceptions, 0,
            "a handler that acts is not a swallow"
        );

        // An `enum class` carries its entries.
        let variants = find("Color")
            .metadata
            .get("variants")
            .and_then(|v| v.as_array())
            .expect("variants");
        assert_eq!(variants.len(), 2, "RED and GREEN: {variants:?}");

        // A TOP-LEVEL `val` is module state, readable from anywhere in the
        // file; a class property is not, and recording it here would put
        // something scoped to a type into file-wide chains.
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(
            chains
                .iter()
                .map(|c| c.variable.as_str())
                .collect::<Vec<_>>(),
            vec!["topLevel"],
            "only the top-level val: {chains:?}",
        );
        assert_eq!(chains[0].def_line, 1);
        assert_eq!(
            chains[0].use_lines,
            vec![12],
            "read inside the method on line 12"
        );
    }

    #[test]
    fn kotlin_a_function_body_yields_loops_bounds_recursion_and_local_chains() {
        // The same five rules, in Kotlin.
        let src = "fun run(n: Int): Int {\n\
                   \x20   var total = 0\n\
                   \x20   while (total < 5) { total++ }\n\
                   \x20   if (n > 100000) { return run(n - 1) }\n\
                   \x20   sink(total, n + 1)\n\
                   \x20   return total\n\
                   }\n";
        let bf = body_of(src, "run");

        assert_eq!(bf.loop_count, 1, "the `while`");
        assert_eq!(
            bf.loop_spans
                .iter()
                .map(|s| (s.start_line, s.end_line))
                .collect::<Vec<_>>(),
            vec![(3, 3)],
        );
        assert_eq!(bf.numeric_comparisons, 2, "`total < 5` and `n > 100000`");
        assert!(bf.recursive, "`run` calls itself");
        assert_eq!(uses_of(&bf, "total"), Some(vec![3, 5, 6]));
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "total")
                .map(|c| c.def_line),
            Some(2),
        );

        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("the sink call");
        assert_eq!(sink.line, 5);
        assert_eq!(sink.positional, vec![Some("total".to_string()), None]);
        assert_eq!(
            sink.positional_contained,
            vec![vec!["total".to_string()], vec!["n".to_string()]],
        );

        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.kt", &mut es);
        let run = es.iter().find(|e| e.name == "run").expect("the function");
        assert_eq!(run.line_number, 1);
        assert_eq!(
            run.entity_type,
            EntityKind::Function,
            "a top-level fun is not a method"
        );
    }

    const SRC: &str = r#"
package demo
import com.example.add

class CalcTest {
    fun testPass() {
        add(1, 2)
        compute()
    }
    fun compute(): Int { return 3 }
}

object Helper {
    fun util() {}
}

fun topLevel() {
    CalcTest().testPass()
}
"#;

    #[test]
    fn entities_classes_methods_functions() {
        let tree = parse(SRC);
        let mut entities = Vec::new();
        extract_entities(&tree, SRC, "Calc.kt", &mut entities);
        let by_name: std::collections::HashMap<_, _> =
            entities.iter().map(|e| (e.name.as_str(), e)).collect();

        assert_eq!(by_name["CalcTest"].entity_type, EntityKind::Class);
        assert_eq!(by_name["Helper"].entity_type, EntityKind::Class);
        // method inside a class/object
        assert_eq!(by_name["testPass"].entity_type, EntityKind::Method);
        assert_eq!(
            by_name["testPass"].qualified_name,
            "Calc.kt::CalcTest::testPass"
        );
        assert_eq!(by_name["util"].entity_type, EntityKind::Method);
        // top-level function
        assert_eq!(by_name["topLevel"].entity_type, EntityKind::Function);
    }

    #[test]
    fn calls_direct_and_navigation() {
        let tree = parse(SRC);
        let mut edges = Vec::new();
        extract_calls(&tree, SRC, "Calc.kt", &mut edges);
        let callees: std::collections::HashSet<_> =
            edges.iter().map(|e| e.callee.as_str()).collect();
        // direct calls inside testPass — bare calls stay bare
        assert!(callees.contains("add"));
        assert!(callees.contains("compute"));
        // navigation call CalcTest().testPass() keeps its constructor
        // receiver as evidence — previously this callee was dropped bare.
        assert!(callees.contains("CalcTest().testPass"), "{callees:?}");
        assert!(callees.contains("CalcTest")); // constructor call

        // caller of `add` resolves to the enclosing method's qualified name
        let add_edge = edges.iter().find(|e| e.callee == "add").unwrap();
        assert_eq!(add_edge.caller, "Calc.kt::CalcTest::testPass");
    }

    #[test]
    fn member_calls_keep_their_receiver() {
        let src = r#"
class Svc(private val client: Client) {
    fun run() {}
    fun handle() {
        client.run()
        run()
        this.run()
    }
}
"#;
        let tree = parse(src);
        let mut edges = Vec::new();
        extract_calls(&tree, src, "Svc.kt", &mut edges);
        let callees: Vec<&str> = edges.iter().map(|e| e.callee.as_str()).collect();
        // `client.run` must NOT collapse to the bare `run` that would bind to
        // the local function.
        assert!(callees.contains(&"client.run"), "{callees:?}");
        assert!(callees.contains(&"run"), "{callees:?}");
        assert!(callees.contains(&"this.run"), "{callees:?}");
    }

    #[test]
    fn enum_variants_and_class_fields_in_metadata() {
        let src = r#"
enum class Color {
    RED,
    GREEN,
    CUSTOM(0xff)
}

data class User(val id: Int, val name: String) {
    val active: Boolean = true
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "M.kt", &mut entities);

        // Enum variants with arity.
        let color = entities.iter().find(|e| e.name == "Color").unwrap();
        let variants = color.metadata.get("variants").unwrap().as_array().unwrap();
        let by_name: std::collections::HashMap<&str, &str> = variants
            .iter()
            .map(|v| {
                (
                    v.get("name").unwrap().as_str().unwrap(),
                    v.get("arity").unwrap().as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(by_name.get("RED"), Some(&"unit"));
        assert_eq!(by_name.get("GREEN"), Some(&"unit"));
        assert_eq!(by_name.get("CUSTOM"), Some(&"struct"));

        // Class fields: primary-constructor params + body property.
        let user = entities.iter().find(|e| e.name == "User").unwrap();
        let fields: Vec<&str> = user
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["id", "name", "active"]);
    }

    #[test]
    fn visibility_and_pub_fields_metadata() {
        // `owner`/`balance` are public (Kotlin default), `secret`/`pin` private;
        // method `hidden` is private, `deposit` public.
        let src = r#"
class Account(val owner: String, private val secret: String) {
    val balance: Int = 0
    private val pin: Int = 0

    private fun hidden() {}
    fun deposit() {}
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Acc.kt", &mut entities);
        // BY NAME AND KIND. A constructor is named after its class, so a map
        // keyed on the name alone holds one of the two and not the other.
        let by_name: std::collections::HashMap<_, _> = entities
            .iter()
            .map(|e| ((e.name.as_str(), e.entity_type.clone()), e))
            .collect();
        let method = |n: &str| by_name[&(n, EntityKind::Method)];

        // A PRIVATE method is Visibility::Private; a public one stays Public.
        assert_eq!(method("hidden").visibility, Visibility::Private);
        assert_eq!(method("deposit").visibility, Visibility::Public);

        let account = by_name[&("Account", EntityKind::Class)];
        // `fields` is unchanged: every field name, in declaration order.
        let fields: Vec<&str> = account
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["owner", "secret", "balance", "pin"]);

        // `pub_fields` INCLUDES the public fields and EXCLUDES the private ones.
        let pub_fields: Vec<&str> = account
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert!(
            pub_fields.contains(&"owner"),
            "pub_fields should include public ctor param"
        );
        assert!(
            pub_fields.contains(&"balance"),
            "pub_fields should include public property"
        );
        assert!(
            !pub_fields.contains(&"secret"),
            "pub_fields must exclude private ctor param"
        );
        assert!(
            !pub_fields.contains(&"pin"),
            "pub_fields must exclude private property"
        );
    }

    #[test]
    fn imports_dotted_path() {
        let tree = parse(SRC);
        let mut deps = Vec::new();
        extract_imports(&tree, SRC, "Calc.kt", &mut deps);
        assert!(deps.iter().any(|d| d.target == "com.example.add"));
    }

    #[test]
    fn kotlin_class_inheritance_emitted_as_extends() {
        let src = "open class Base\ninterface Iface\nclass Sub : Base(), Iface\n";
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "M.kt", &mut deps);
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
    fn body_features_suspend_is_async() {
        let src = r#"
suspend fun fetch(): Int {
    return 1
}

fun plain(): Int {
    return 2
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "C.kt", &mut entities);
        let fetch = entities.iter().find(|e| e.name == "fetch").unwrap();
        let plain = entities.iter().find(|e| e.name == "plain").unwrap();
        assert!(
            fetch.body_features.as_ref().unwrap().is_async,
            "`suspend fun` must be is_async"
        );
        assert!(
            !plain.body_features.as_ref().unwrap().is_async,
            "plain `fun` must not be async"
        );
    }

    #[test]
    fn body_features_use_def_and_argument_flows() {
        let src = r#"
fun api() {
    val q = request.getParameter("q")
    db.execute(q)
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "C.kt", &mut entities);
        let f = entities.iter().find(|e| e.name == "api").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        // M2 — `q` is defined then used at the sink.
        let q_chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "q")
            .expect("q use-def chain");
        assert!(
            !q_chain.use_lines.is_empty(),
            "q must have a use at the sink"
        );
        // M3/M4 — a call carries `q` as a (direct or contained) argument.
        assert!(
            bf.argument_flows.iter().any(|fl| {
                fl.positional.iter().flatten().any(|p| p == "q")
                    || fl.positional_contained.iter().flatten().any(|p| p == "q")
            }),
            "argument_flows must capture q flowing into a call: {:?}",
            bf.argument_flows,
        );
    }

    /// Qualified callees must not blind the body-feature checks: recursion
    /// and regex detection match on the TERMINAL callable name, with
    /// self-recursion additionally requiring a current-instance receiver.
    #[test]
    fn body_features_use_the_terminal_callable_name() {
        let src = r#"
class W {
    fun recur(n: Int): Int {
        if (n <= 0) return 0
        return this.recur(n - 1)
    }
    fun delegate(other: W, n: Int): Int {
        return other.delegate(other, n - 1)
    }
    fun scan(pattern: String): Boolean {
        val r = pattern.toRegex()
        return r.matches("x")
    }
    fun build(): Regex {
        return Regex("^a+b")
    }
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "W.kt", &mut entities);
        let bf = |name: &str| {
            entities
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.body_features.as_ref())
                .unwrap_or_else(|| panic!("body_features on {name}"))
        };
        // `this.recur()` IS self-recursion.
        assert!(
            bf("recur").recursive,
            "this.recur() must count: {:?}",
            bf("recur")
        );
        // `other.delegate()` is a call on ANOTHER instance — not recursion.
        assert!(
            !bf("delegate").recursive,
            "obj.recur() must NOT count as self-recursion: {:?}",
            bf("delegate"),
        );
        // `pattern.toRegex()` — receiver-qualified navigation call detected.
        assert_eq!(
            bf("scan").regex_literals.len(),
            1,
            "pattern.toRegex() must be detected: {:?}",
            bf("scan").regex_literals,
        );
        // Direct `Regex(...)` constructor detected, pattern captured.
        assert_eq!(
            bf("build").regex_literals.len(),
            1,
            "{:?}",
            bf("build").regex_literals
        );
        assert_eq!(bf("build").regex_literals[0].pattern, "^a+b");
    }

    #[test]
    fn body_features_loop_and_recursion() {
        let src = r#"
fun countdown(n: Int): Int {
    for (i in 0 until n) {
        println(i)
    }
    if (n <= 0) return 0
    return countdown(n - 1)
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "C.kt", &mut entities);
        let f = entities.iter().find(|e| e.name == "countdown").unwrap();
        let bf = f.body_features.as_ref().expect("body_features on function");
        assert!(bf.loop_count >= 1, "expected a loop, got {:?}", bf);
        assert!(bf.recursive, "expected recursive=true, got {:?}", bf);
        assert!(
            bf.numeric_comparisons >= 1,
            "expected a numeric comparison, got {:?}",
            bf
        );
    }

    #[test]
    fn module_chains_object_property() {
        let src = r#"
object Config {
    val url = "https://example.com"
}

fun fetch(): String {
    return Config.url + Config.url
}
"#;
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert!(
            !chains.is_empty(),
            "expected at least one module chain, got {:?}",
            chains
        );
        let chain = chains
            .iter()
            .find(|c| c.variable == "url")
            .expect("chain for `url`");
        assert_eq!(chain.def_line, 3);
        assert!(
            !chain.use_lines.is_empty(),
            "expected uses of `url`, got {:?}",
            chain
        );
    }
}
