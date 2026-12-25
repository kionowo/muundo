//! C#-specific tree-sitter extraction.
//!
//! Minimal extractor mirroring `javascript.rs`. Extracts class / interface /
//! struct / method declarations, using_directive statements, and
//! invocation_expression call edges. State-flow / FFI extraction is out of
//! scope for this tranche.

use super::{node_text, qualified_name, walk_tree};
use crate::models::{
    ArgumentFlow, BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity,
    EntityKind, LoopSpan, RegexLiteral, RegexOrigin, StateFlowPoint, StateFlowType, UseDefChain,
    Visibility,
};
use crate::parser::parents::Up;

const FUNCTION_NODE_KINDS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "local_function_statement",
];

// Scope-qualifying ancestors: type declarations AND enclosing methods/ctors/
// local functions, so nested local functions stay distinct.
pub(crate) const SCOPE_KINDS: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "struct_declaration",
    "record_declaration",
    "method_declaration",
    "constructor_declaration",
    "local_function_statement",
];

/// What a C# closure is written as: the lambda `x => …` and the anonymous
/// `delegate (B x) { … }`, each `Outer::<closure#N>`. A local function was
/// an entity already, under the name the source gives it.
const CLOSURE_KINDS: &[(&str, &str)] = &[
    ("lambda_expression", "closure"),
    ("anonymous_method_expression", "closure"),
];

/// The declarations a closure written inside is a method of; one in a
/// top-level statement is a function.
const TYPE_KINDS: &[&str] = &[
    "class_declaration",
    "struct_declaration",
    "interface_declaration",
    "record_declaration",
];

/// The tracker every C# extraction walk shares: the entities and the calls
/// name each closure alike, so a call's caller is an entity.
fn csharp_scope_tracker<'s>(
    source: &'s str,
    file_path: &'s str,
) -> crate::parser::ScopeTracker<'s> {
    crate::parser::ScopeTracker::new(source, file_path, FUNCTION_NODE_KINDS, "name", SCOPE_KINDS)
        .naming_closures(CLOSURE_KINDS)
}

/// The names a C# closure declares: `x` of `x => …`, `x` of `(B x) => …`
/// and of `delegate (B x)`.
fn closure_parameters(node: tree_sitter::Node, source: &str) -> Vec<String> {
    match node.child_by_field_name("parameters") {
        Some(p) if p.kind() == "implicit_parameter" => vec![node_text(p, source).to_string()],
        _ => extract_csharp_parameters(node, source),
    }
}

/// Declared field/property names for a C# `class_declaration` /
/// `struct_declaration` / `record_declaration` body, as a JSON array of
/// strings. Stored in the entity's `metadata["fields"]` so a consumer gets the
/// named members STRUCTURALLY (mirrors `rust_struct_fields`). Walks the `body`
/// (`declaration_list`) for `field_declaration`
/// (→ `variable_declaration` → `variable_declarator` name, handling
/// `int a, b;`) and `property_declaration` (`name` field).
fn csharp_type_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(body) = node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for member in body.named_children(&mut cur) {
        push_csharp_member_names(member, source, &mut out);
    }
    out
}

/// The PUBLIC subset of [`csharp_type_fields`] names, as a JSON array of
/// strings, stored in `metadata["pub_fields"]` so the multilang compile-repair
/// directive can steer codegen toward accessors instead of private fields.
/// Mirrors `csharp_type_fields`'s walk exactly, but only pushes a
/// `field_declaration` / `property_declaration` name when the member carries an
/// explicit `public` access modifier — C# class / struct / record members
/// default to `private`, so an un-annotated member is NOT public and is
/// excluded. The `fields` array itself is left untouched (no gate).
fn csharp_public_type_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(body) = node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for member in body.named_children(&mut cur) {
        // The kind is checked first so a method's modifiers are never read.
        if CSHARP_DATA_MEMBER_KINDS.contains(&member.kind())
            && check_csharp_visibility(member, source, false) == Visibility::Public
        {
            push_csharp_member_names(member, source, &mut out);
        }
    }
    out
}

/// The type-body members that declare named data: fields and properties.
const CSHARP_DATA_MEMBER_KINDS: &[&str] = &["field_declaration", "property_declaration"];

/// Push the names one type-body member declares onto `out`: every declarator
/// of a `field_declaration`, or the `name` of a `property_declaration`. Any
/// other member declares no data and pushes nothing.
fn push_csharp_member_names(
    member: tree_sitter::Node,
    source: &str,
    out: &mut Vec<serde_json::Value>,
) {
    match member.kind() {
        "field_declaration" => push_csharp_field_declarators(member, source, out),
        "property_declaration" => {
            if let Some(nn) = member.child_by_field_name("name") {
                out.push(serde_json::Value::String(node_text(nn, source).to_string()));
            }
        }
        _ => {}
    }
}

/// Push every declarator name of a `field_declaration` (`int a, b;` gives two)
/// onto `out`. C# nests them one level down, under a `variable_declaration`.
fn push_csharp_field_declarators(
    field: tree_sitter::Node,
    source: &str,
    out: &mut Vec<serde_json::Value>,
) {
    let mut fc = field.walk();
    for vd in field.named_children(&mut fc) {
        if vd.kind() != "variable_declaration" {
            continue;
        }
        let mut dc = vd.walk();
        for d in vd.named_children(&mut dc) {
            if d.kind() != "variable_declarator" {
                continue;
            }
            if let Some(nn) = d.child_by_field_name("name") {
                out.push(serde_json::Value::String(node_text(nn, source).to_string()));
            }
        }
    }
}

/// Fields of every class, struct, record and enum: `(the type, the field,
/// the field's own type)`.
///
/// A field and a property hold the type written before their name; an enum's
/// member holds the enum itself, which is what `Formatting.Indented` passed to
/// an overload has to be known as. Arrays keep their brackets, as the overload
/// pass needs them; every other reader strips them.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "class_declaration"
                | "struct_declaration"
                | "record_declaration"
                | "interface_declaration"
                | "enum_declaration"
        ) {
            return;
        }
        let (Some(owner), Some(body)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let owner = node_text(owner, source).to_string();
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            for (name, named) in typed_members_of(member, &owner, source) {
                found.push((owner.clone(), name, named));
            }
        }
    });
    found
}

/// The `(name, type)` pairs one type-body member declares.
fn typed_members_of(member: tree_sitter::Node, owner: &str, source: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match member.kind() {
        "field_declaration" => {
            let Some(declaration) = crate::parser::first_of_kind(member, &["variable_declaration"])
            else {
                return out;
            };
            let Some(named) = declaration
                .child_by_field_name("type")
                .and_then(|t| crate::parser::written_type_name(t, source))
            else {
                return out;
            };
            let mut cursor = declaration.walk();
            for declarator in declaration.named_children(&mut cursor) {
                if declarator.kind() != "variable_declarator" {
                    continue;
                }
                if let Some(name) = declarator.child_by_field_name("name") {
                    out.push((node_text(name, source).to_string(), named.clone()));
                }
            }
        }
        "property_declaration" => {
            if let (Some(name), Some(named)) = (
                member.child_by_field_name("name"),
                member
                    .child_by_field_name("type")
                    .and_then(|t| crate::parser::written_type_name(t, source)),
            ) {
                out.push((node_text(name, source).to_string(), named));
            }
        }
        "enum_member_declaration" => {
            if let Some(name) = member.child_by_field_name("name") {
                out.push((node_text(name, source).to_string(), owner.to_string()));
            }
        }
        _ => {}
    }
    out
}

/// Member names for a C# `enum_declaration`, as JSON objects
/// `{ "name": ..., "arity": "unit" }` (C# enum members never carry a payload).
/// Walks `body` (`enum_member_declaration_list`) for `enum_member_declaration`
/// `name` fields. Stored in `metadata["variants"]` (mirrors `rust_enum_variants`).
fn csharp_enum_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for member in body.named_children(&mut cur) {
        if member.kind() != "enum_member_declaration" {
            continue;
        }
        if let Some(nn) = member.child_by_field_name("name") {
            let name = node_text(nn, source).to_string();
            out.push(serde_json::json!({ "name": name, "arity": "unit" }));
        }
    }
    out
}

/// Compute the declared visibility of a C# member (type / method / constructor
/// / field / property) from its `modifier` node children. Each access keyword
/// is its own `modifier` child whose text equals the keyword, mirroring the
/// modifier read in `csharp_function_is_async` / `extract_module_chains`.
///
/// Mapping: `public` → Public, `private` → Private, `internal` → Private
/// (assembly-only, not consumer-public), `protected` → Protected. When NO
/// access modifier is present the caller-supplied default is used:
/// `default_public == true` for interface / enum members (implicitly public),
/// `false` for class / struct / record members + constructors (the C# member
/// default is `private`).
///
/// SECURITY INVARIANT: a genuinely-public symbol is never downgraded — an
/// explicit `public` modifier always wins over every other signal, and when no
/// access modifier is present we fall back to `default_public` rather than
/// guessing Private.
fn check_csharp_visibility(
    node: tree_sitter::Node,
    source: &str,
    default_public: bool,
) -> Visibility {
    let access = csharp_access_modifiers(node, source);
    // `public` always wins (security invariant); then private/internal, then
    // protected. Only with no access modifier at all do we use the default.
    if access.public {
        Visibility::Public
    } else if access.private {
        Visibility::Private
    } else if access.protected {
        Visibility::Protected
    } else if default_public {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

/// The access keywords found among a C# member's `modifier` children, read in
/// one pass so [`check_csharp_visibility`] can rank them afterwards.
#[derive(Default)]
struct CsharpAccessModifiers {
    /// An explicit `public`.
    public: bool,
    /// `private` OR `internal` (assembly-only).
    private: bool,
    /// An explicit `protected`.
    protected: bool,
}

/// Collect which access keywords `node` carries. Each keyword is its own
/// `modifier` child whose text equals the keyword; other modifiers are ignored.
fn csharp_access_modifiers(node: tree_sitter::Node, source: &str) -> CsharpAccessModifiers {
    let mut access = CsharpAccessModifiers::default();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "modifier" {
            continue;
        }
        match node_text(child, source) {
            "public" => access.public = true,
            "private" | "internal" => access.private = true,
            "protected" => access.protected = true,
            _ => {}
        }
    }
    access
}

/// Walk ancestors of a member / type node to decide whether its enclosing scope
/// makes members implicitly public. Returns `true` only when an
/// `interface_declaration` or `enum_declaration` is reached BEFORE any
/// `class_declaration` / `struct_declaration` / `record_declaration` — the
/// nearest enclosing type wins, so a method inside a class nested in an
/// interface is still a class member (default private). Needed because
/// `find_enclosing_scope` returns only the scope name string, not its kind.
fn csharp_scope_defaults_public(node: tree_sitter::Node) -> bool {
    let mut parent = node.up();
    while let Some(p) = parent {
        match p.kind() {
            "interface_declaration" | "enum_declaration" => return true,
            "class_declaration" | "struct_declaration" | "record_declaration" => return false,
            _ => {}
        }
        parent = p.up();
    }
    false
}

/// Extract class / interface / struct / record / enum / method / constructor /
/// local-function declarations from a C# parse tree.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut scopes = csharp_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        entity_node(node, source, file_path, entities, scopes);
    });
}

/// The declaration node kinds that become entities, and the kind each becomes.
const CSHARP_ENTITY_KINDS: &[(&str, EntityKind)] = &[
    ("class_declaration", EntityKind::Class),
    ("record_declaration", EntityKind::Class),
    ("interface_declaration", EntityKind::Interface),
    ("struct_declaration", EntityKind::Struct),
    ("enum_declaration", EntityKind::Enum),
    // A DELEGATE IS A TYPE whose one member, `Invoke`, is what a call through
    // a value of it runs: the compiler names this declaration for
    // `_delegate(arg0)`.
    ("delegate_declaration", EntityKind::Class),
    ("method_declaration", EntityKind::Method),
    ("constructor_declaration", EntityKind::Method),
    // A local function is callable code with a name, and call edges and
    // complexity have always been keyed for it. Without an entity to
    // land on, those keys name nothing: the calls it makes and the
    // calls made to it sit outside the graph, so reachability and the
    // fan metrics are computed as if the code were not there.
    ("local_function_statement", EntityKind::Function),
];

/// The entity kind a C# node declares, or `None` when it declares no entity.
fn csharp_entity_kind(kind: &str) -> Option<EntityKind> {
    CSHARP_ENTITY_KINDS
        .iter()
        .find(|(node_kind, _)| *node_kind == kind)
        .map(|(_, entity_kind)| entity_kind.clone())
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
    let Some(entity_type) = csharp_entity_kind(node.kind()) else {
        return;
    };
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    // Every named declaration takes its LEXICAL scope, types included: two
    // nested types with the same name under different owners are two
    // types, and the inheritance edges — which have always carried the
    // scope — must point at the same identity the entity was emitted with.
    let scope = scopes.enclosing_scope(node);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    let metadata = csharp_entity_metadata(node, source);
    let is_callable = matches!(entity_type, EntityKind::Method | EntityKind::Function);
    // `parameters` takes the same gate as `returns_args`, which indexes against
    // this list: a type or a field has no parameters, and an empty list there
    // means "not a callable", not "takes nothing".
    let (body_features, returns_args, parameters) = if is_callable {
        (
            Some(extract_csharp_body_features(node, &name, source)),
            extract_csharp_returns_args(node, source),
            extract_csharp_parameters(node, source),
        )
    } else {
        (None, Vec::new(), Vec::new())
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
        visibility: csharp_entity_visibility(node, source),
        documented: None,
        non_production: None,
        metadata: metadata.into(),
        body_features,
        entry_point: None,
        parameters,
        returns_args,
    });
}

/// The structural metadata of a C# declaration: `fields` and `pub_fields` for
/// a class / struct / record, `variants` for an enum, and `lexical_local` for
/// a local function. Empty lists are left out.
fn csharp_entity_metadata(
    node: tree_sitter::Node,
    source: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    if matches!(
        node.kind(),
        "class_declaration" | "struct_declaration" | "record_declaration"
    ) {
        insert_non_empty(&mut metadata, "fields", csharp_type_fields(node, source));
        insert_non_empty(
            &mut metadata,
            "pub_fields",
            csharp_public_type_fields(node, source),
        );
    } else if node.kind() == "enum_declaration" {
        insert_non_empty(
            &mut metadata,
            "variants",
            csharp_enum_variants(node, source),
        );
    }
    if node.kind() == "method_declaration"
        && crate::parser::first_of_kind(node, &["explicit_interface_specifier"]).is_some()
    {
        // `void ICollection<JToken>.Add(JToken item)`: callable through the
        // interface and through nothing else.
        metadata.insert(
            "explicit_interface".to_string(),
            serde_json::Value::Bool(true),
        );
    }
    if node.kind() == "local_function_statement" {
        // Lexically local: nameable only from inside the body that declares
        // it. Entry-point classification is name-based, so without this an
        // uncalled local named `ParseRequest` would seed a reachability
        // cone as if a caller outside could reach it.
        metadata.insert("lexical_local".to_string(), serde_json::Value::Bool(true));
    }
    metadata
}

/// Store `values` under `key` as a JSON array, unless there are none: an
/// absent key means "nothing declared", and consumers rely on that.
fn insert_non_empty(
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
    values: Vec<serde_json::Value>,
) {
    if !values.is_empty() {
        metadata.insert(key.to_string(), serde_json::Value::Array(values));
    }
}

/// Real visibility of a C# declaration (was hardcoded Public). Interface /
/// enum members are implicitly public; class / struct / record members +
/// constructors default to private. `check_csharp_visibility` never downgrades
/// an explicit `public`, preserving the security invariant.
fn csharp_entity_visibility(node: tree_sitter::Node, source: &str) -> Visibility {
    if node.kind() == "local_function_statement" {
        // A local function cannot be named from outside the body that
        // declares it, whatever modifiers it carries — publishing it would
        // put a symbol no caller can reach on the API surface.
        return Visibility::Private;
    }
    let default_public = csharp_scope_defaults_public(node);
    check_csharp_visibility(node, source, default_public)
}

/// §M7 — C#: static-field use-def chains. Analogous to Java; we
/// scan every `class_declaration` / `struct_declaration` body for
/// `field_declaration` with `static` modifier and record them.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    let mut use_defs = CsharpUseDefs::default();
    walk_tree(root, &mut |n| {
        if n.kind() == "field_declaration" && csharp_field_is_static(n, source) {
            use_defs.define_declarators(n, source);
        }
    });
    if use_defs.defs.is_empty() {
        return;
    }
    walk_tree(root, &mut |n| use_defs.record_static_read(n, source));
    chains.extend(use_defs.into_chains());
}

/// True when a `field_declaration` carries the `static` modifier.
fn csharp_field_is_static(field: tree_sitter::Node, source: &str) -> bool {
    let mut cur = field.walk();
    let mut has_static = false;
    for child in field.children(&mut cur) {
        if child.kind() == "modifier" && node_text(child, source) == "static" {
            has_static = true;
        }
    }
    has_static
}

/// Definitions and reads collected for one C# use-def scope — a method body,
/// or the static fields of a whole file — and turned into chains at the end.
#[derive(Default)]
struct CsharpUseDefs {
    /// First definition line of each variable or dotted path.
    defs: std::collections::HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: std::collections::HashMap<String, Vec<String>>,
    /// Every line a defined name is read on.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl CsharpUseDefs {
    /// Define every declarator of a `local_declaration_statement` or
    /// `field_declaration`, at the statement's line.
    fn define_declarators(&mut self, statement: tree_sitter::Node, source: &str) {
        let line = statement.start_position().row as u32 + 1;
        let mut cur = statement.walk();
        for child in statement.children(&mut cur) {
            if child.kind() != "variable_declaration" {
                continue;
            }
            let mut vc = child.walk();
            for v in child.children(&mut vc) {
                if v.kind() == "variable_declarator" {
                    self.define_declarator(v, line, source);
                }
            }
        }
    }

    /// Define one `variable_declarator`'s name, with what its initialiser reads.
    fn define_declarator(&mut self, declarator: tree_sitter::Node, line: u32, source: &str) {
        let Some(name_node) = declarator.child_by_field_name("name") else {
            return;
        };
        if name_node.kind() != "identifier" {
            return;
        }
        let name = node_text(name_node, source).to_string();
        if !is_csharp_identifier(&name) {
            return;
        }
        // §M5 — each declarator carries its own initialiser, so no target list
        // to share. The initialiser is kept for the first def only.
        if !self.defs.contains_key(&name) {
            if let Some(val) = csharp_declarator_value(declarator) {
                self.add_sources(&name, csharp_def_sources(val, source));
            }
        }
        self.defs.entry(name).or_insert(line);
    }

    /// Define the target of an `assignment_expression`: a plain identifier or
    /// a dotted member path.
    fn define_assignment(&mut self, assignment: tree_sitter::Node, source: &str) {
        let Some(lhs) = assignment.child_by_field_name("left") else {
            return;
        };
        let Some(target) = csharp_assignment_target(lhs, source) else {
            return;
        };
        let def_line = assignment.start_position().row as u32 + 1;
        if !self.defs.contains_key(&target) {
            // §M5 — the right-hand side, read once for either target shape.
            let sources = assignment
                .child_by_field_name("right")
                .map(|v| csharp_def_sources(v, source))
                .unwrap_or_default();
            self.add_sources(&target, sources);
        }
        self.defs.entry(target).or_insert(def_line);
    }

    /// Keep what `name`'s definition was built from, when it was built from
    /// anything.
    fn add_sources(&mut self, name: &str, sources: Vec<String>) {
        if !sources.is_empty() {
            self.def_sources.insert(name.to_string(), sources);
        }
    }

    /// One node of a method-body walk: define declarations and assignments,
    /// record reads of names already defined.
    fn visit(&mut self, n: tree_sitter::Node, parent: Option<tree_sitter::Node>, source: &str) {
        match n.kind() {
            "local_declaration_statement" => self.define_declarators(n, source),
            "assignment_expression" => self.define_assignment(n, source),
            "identifier" => self.record_identifier_read(n, parent, source),
            // §M8 — C# `member_access_expression` (`obj.Field`) uses.
            "member_access_expression" => self.record_dotted_read(n, parent, source),
            _ => {}
        }
    }

    /// Record a body identifier as a read when it names a defined variable.
    fn record_identifier_read(
        &mut self,
        n: tree_sitter::Node,
        parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        if let Some(parent) = parent {
            if csharp_identifier_is_not_a_local_read(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if !is_csharp_identifier(text) {
            return;
        }
        if self.defs.contains_key(text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text.to_string()).or_default().push(line);
        }
    }

    /// Record the outermost member path of a chain (`a.b.c`, not `a.b`) as a
    /// read when that path was defined in the body.
    fn record_dotted_read(
        &mut self,
        n: tree_sitter::Node,
        parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        if let Some(parent) = parent {
            if csharp_member_access_is_not_a_read(n, parent) {
                return;
            }
        }
        let Some(path) = csharp_dotted_path(n, source) else {
            return;
        };
        if self.defs.contains_key(&path) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(path).or_default().push(line);
        }
    }

    /// Record a file-wide identifier as a read of a static field, unless it
    /// is on the field's own definition line or a method re-declares the name.
    fn record_static_read(&mut self, n: tree_sitter::Node, source: &str) {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            if csharp_identifier_is_not_a_static_read(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        let Some(&def_line) = self.defs.get(text) else {
            return;
        };
        // A method that declares the same name — as a parameter or as a local
        // — is talking about ITS variable, not the class's static field. Count
        // it and the chain claims a read that never happens, which invents a
        // coupling between two parts of the class that do not touch.
        if csharp_name_is_shadowed(n, text, source) {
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

/// The name an assignment defines: a plain identifier, or the dotted path of
/// a member access (§M8 — `this.User = req`, `ctx.State.User = x`). `None` for
/// any other target, such as an indexer.
fn csharp_assignment_target(lhs: tree_sitter::Node, source: &str) -> Option<String> {
    match lhs.kind() {
        "identifier" => {
            let name = node_text(lhs, source);
            if is_csharp_identifier(name) {
                Some(name.to_string())
            } else {
                None
            }
        }
        "member_access_expression" => csharp_dotted_path(lhs, source),
        _ => None,
    }
}

/// True when `child` is the node `parent` holds in `field`.
fn is_field_child(parent: tree_sitter::Node, field: &str, child: tree_sitter::Node) -> bool {
    parent
        .child_by_field_name(field)
        .map(|f| f.id() == child.id())
        .unwrap_or(false)
}

/// True when an identifier, seen from its parent, names something other than
/// a variable being read: a called method, a declared name, or a segment of a
/// member access (the whole path is handled as one read).
fn csharp_identifier_is_not_a_static_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        // `Helper()` names a METHOD. C# keeps methods and variables in
        // separate namespaces, so a variable called `Helper` is a different
        // thing entirely — counting the call as a read of it invents a use.
        "invocation_expression" => is_field_child(parent, "function", n),
        "variable_declarator"
        | "method_declaration"
        | "class_declaration"
        | "constructor_declaration" => is_field_child(parent, "name", n),
        // §M8 — inner identifiers of member_access are handled as a path.
        "member_access_expression" => true,
        _ => false,
    }
}

/// [`csharp_identifier_is_not_a_static_read`], plus the target of an
/// assignment: inside a body that is a definition, recorded by
/// [`CsharpUseDefs::define_assignment`], not a read.
fn csharp_identifier_is_not_a_local_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    (parent.kind() == "assignment_expression" && is_field_child(parent, "left", n))
        || csharp_identifier_is_not_a_static_read(n, parent)
}

/// True when a `member_access_expression`, seen from its parent, is not a
/// read of its own path: an inner segment of a longer chain, an assignment
/// target, or the method being invoked (`obj.Method(...)`).
fn csharp_member_access_is_not_a_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "member_access_expression" => true,
        "assignment_expression" => is_field_child(parent, "left", n),
        "invocation_expression" => is_field_child(parent, "function", n),
        _ => false,
    }
}

/// Emit class-inheritance edges (`DependencyType::Extends`) for C#: for
/// `class Sub : Base, IFace`, an edge from the subclass qualified_name to each
/// type named in the `base_list` (C# uses `:` for both base class and
/// interfaces; the G22 consumer treats them alike). Over-capturing a
/// namespace segment / generic arg is harmless (no matching class → no finding).
pub fn extract_inheritance(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    let mut scopes = csharp_scope_tracker(source, file_path);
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
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if child.kind() != "base_list" {
            continue;
        }
        for base in base_types(child, source) {
            dependencies.push(Dependency::declared(
                source_qn.clone(),
                base,
                DependencyType::Extends,
                DependencyStrength::Strong,
            ));
        }
    }
}

/// The types a `base_list` names, each by its unqualified name: `OrderStore`
/// for `Shop.Service.Store.OrderStore`, `Repo` for `Repo<Order>` — and the
/// type arguments as before.
///
/// A qualified name is ONE type. Walking every `identifier` under it published
/// `: Shop.Service.Store.OrderStore` as four bases — `Shop`, `Service`,
/// `Store`, `OrderStore` — three of them names of nothing.
fn base_types(base_list: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![base_list];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "qualified_name" | "alias_qualified_name" | "identifier" => {
                let written: String = node_text(node, source).split_whitespace().collect();
                let last = written.rsplit(['.', ':']).next().unwrap_or(&written);
                out.push(last.to_string());
            }
            _ => {
                let mut cursor = node.walk();
                let children: Vec<_> = node.named_children(&mut cursor).collect();
                pending.extend(children.into_iter().rev());
            }
        }
    }
    out
}

/// Is `name` re-declared by a method, constructor, local function or lambda
/// enclosing `node`?
///
/// Only called for names that ARE static fields, so the walk is paid for by the
/// handful of identifiers that could belong to a chain.
fn csharp_name_is_shadowed(node: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut cur = node.up();
    while let Some(p) = cur {
        if matches!(
            p.kind(),
            "method_declaration"
                | "constructor_declaration"
                | "local_function_statement"
                | "lambda_expression"
                | "anonymous_method_expression"
        ) && csharp_scope_declares(p, name, source)
        {
            return true;
        }
        cur = p.up();
    }
    false
}

/// Parameter names and local-variable names declared directly by `scope`.
///
/// Nested methods and classes are pruned: what they declare is their own.
fn csharp_scope_declares(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    csharp_parameters_declare(scope, name, source) || csharp_body_declares(scope, name, source)
}

/// True when `scope`'s parameter list declares `name`.
fn csharp_parameters_declare(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    // In the parameter list every `identifier` is a parameter name — a type is
    // a `predefined_type`, an `identifier_name` or an `array_type`.
    let Some(params) = scope.child_by_field_name("parameters") else {
        return false;
    };
    let mut hit = false;
    walk_tree(params, &mut |n| {
        if n.kind() == "identifier" && node_text(n, source) == name {
            hit = true;
        }
    });
    hit
}

/// True when `scope`'s body declares a local, catch or `foreach` variable
/// called `name`, outside any nested method, local function or class.
fn csharp_body_declares(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    let Some(body) = scope.child_by_field_name("body") else {
        return false;
    };
    let mut hit = false;
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "method_declaration" | "local_function_statement" | "class_declaration"
            )
        },
        &mut |n| {
            if let Some(nm) = csharp_declared_name(n) {
                if nm.kind() == "identifier" && node_text(nm, source) == name {
                    hit = true;
                }
            }
        },
    );
    hit
}

/// The name node a body statement declares, if it declares one.
fn csharp_declared_name(n: tree_sitter::Node) -> Option<tree_sitter::Node> {
    // A declarator (`int LIMIT = 9`), a catch parameter and a `foreach`
    // variable are all declarations, and none of them is a read.
    match n.kind() {
        "variable_declarator" => n.child_by_field_name("name").or_else(|| n.child(0)),
        "catch_declaration" => n.child_by_field_name("name"),
        // `foreach` calls its variable `left`, not `name`.
        "foreach_statement" => n.child_by_field_name("left"),
        _ => None,
    }
}

/// Extract `using` directives as import dependencies of the file.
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
    if node.kind() == "using_directive" {
        if let Some(target) = what_a_using_names(node, source) {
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

/// The namespace or type a `using` directive names. For an alias —
/// `using Store = Shop.Service.Store.OrderStore;` — that is what follows
/// the `=`: the first name of the directive is the alias, and publishing it
/// made `Store` an import of a module called `Store`, outside the tree.
fn what_a_using_names(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    let after_alias = children
        .iter()
        .position(|c| c.kind() == "=")
        .map_or(0, |at| at + 1);
    children[after_alias..]
        .iter()
        .find(|c| matches!(c.kind(), "qualified_name" | "identifier" | "generic_name"))
        .map(|c| node_text(*c, source).split_whitespace().collect::<String>())
        .filter(|t| !t.is_empty())
}

/// Every `using Alias = Some.Type;` of a file, as `alias -> Some.Type`.
fn using_aliases(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "using_directive" {
            return;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        let Some(eq) = children.iter().position(|c| c.kind() == "=") else {
            return;
        };
        let alias = children[..eq]
            .iter()
            .rev()
            .find(|c| c.kind() == "identifier");
        if let (Some(alias), Some(target)) = (alias, what_a_using_names(node, source)) {
            out.insert(node_text(*alias, source).to_string(), target);
        }
    });
    out
}

/// Extract `invocation_expression` call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut scopes = csharp_scope_tracker(source, file_path);
    let first = call_edges.len();
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        call_node(node, source, file_path, call_edges, scopes);
    });
    through_using_aliases(tree, source, &mut call_edges[first..]);
}

/// `using Store = Shop.Service.Store.OrderStore;` then `Store.Count()`: the
/// call is written on the alias and made on the type, as C# reads it. The
/// callee is spelled through the type; what the source wrote stays in
/// `wrote`.
fn through_using_aliases(tree: &tree_sitter::Tree, source: &str, calls: &mut [CallEdge]) {
    let aliases = using_aliases(tree, source);
    if aliases.is_empty() {
        return;
    }
    for call in calls {
        let Some((head, rest)) = call.callee.split_once('.') else {
            continue;
        };
        if let Some(target) = aliases.get(head) {
            call.wrote.get_or_insert_with(|| call.callee.clone());
            call.callee = format!("{target}.{rest}");
        }
    }
}

/// Every generic method whose TYPE PARAMETERS NO CALL CAN INFER: `(line,
/// name, true)` for each one whose type parameters appear in none of its
/// parameter types.
///
/// C# infers a method's type arguments from the ARGUMENTS alone, never from
/// what the result is assigned to. `T? DeserializeObject<T>(string value)` can
/// therefore only be called as `DeserializeObject<Foo>(json)`; a call that
/// writes no type argument reaches one of the non-generic overloads, and
/// counting the generic one among the candidates left 54 of Newtonsoft.Json's
/// calls with no overload named.
pub(crate) fn collect_uninferable_generics(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, bool)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "method_declaration" {
            return;
        }
        let (Some(name), Some(type_parameters), Some(parameters)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("type_parameters"),
            node.child_by_field_name("parameters"),
        ) else {
            return;
        };
        let mut cursor = type_parameters.walk();
        let declared: Vec<&str> = type_parameters
            .named_children(&mut cursor)
            .filter(|p| p.kind() == "type_parameter")
            .filter_map(|p| p.child_by_field_name("name").or_else(|| p.named_child(0)))
            .map(|n| node_text(n, source))
            .collect();
        if declared.is_empty() {
            return;
        }
        let mut cursor = parameters.walk();
        let mentioned = parameters
            .named_children(&mut cursor)
            .filter_map(|p| p.child_by_field_name("type"))
            .any(|written| {
                node_text(written, source)
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|word| declared.contains(&word))
            });
        if !mentioned {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                true,
            ));
        }
    });
    found
}

/// `(SerializerBuilder, BuilderSkeleton, SerializerBuilder)` for `class
/// SerializerBuilder : BuilderSkeleton<SerializerBuilder>`: each generic base
/// a class names, with the first type argument it passes.
pub(crate) fn collect_generic_supertypes(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "class_declaration" | "record_declaration" | "struct_declaration"
        ) {
            return;
        }
        let (Some(name), Some(bases)) = (
            node.child_by_field_name("name"),
            crate::parser::first_of_kind(node, &["base_list"]),
        ) else {
            return;
        };
        let mut cursor = bases.walk();
        for base in bases
            .named_children(&mut cursor)
            .filter(|b| b.kind() == "generic_name")
        {
            let (Some(outer), Some(arguments)) = (
                crate::parser::first_of_kind(base, &["identifier"]),
                crate::parser::first_of_kind(base, &["type_argument_list"]),
            ) else {
                continue;
            };
            let Some(first) = arguments.named_child(0) else {
                continue;
            };
            let Some(argument) = crate::parser::bare_type_name(first, source) else {
                continue;
            };
            found.push((
                node_text(name, source).to_string(),
                node_text(outer, source).to_string(),
                argument,
            ));
        }
    });
    found
}

/// `(BuilderSkeleton, TBuilder)` for `class BuilderSkeleton<TBuilder>`: the
/// first type parameter each generic class declares.
pub(crate) fn collect_class_type_parameters(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "class_declaration"
                | "interface_declaration"
                | "record_declaration"
                | "struct_declaration"
        ) {
            return;
        }
        let (Some(name), Some(list)) = (
            node.child_by_field_name("name"),
            crate::parser::first_of_kind(node, &["type_parameter_list"]),
        ) else {
            return;
        };
        let Some(first) = list
            .named_children(&mut list.walk())
            .find(|p| p.kind() == "type_parameter")
        else {
            return;
        };
        let parameter = first
            .child_by_field_name("name")
            .or_else(|| crate::parser::first_of_kind(first, &["identifier"]))
            .map(|n| node_text(n, source).to_string());
        if let Some(parameter) = parameter {
            found.push((node_text(name, source).to_string(), parameter));
        }
    });
    found
}

/// The .NET delegate types a field or a property is called through.
pub(crate) const DELEGATE_TYPES: &[&str] = &[
    "Func",
    "Action",
    "Predicate",
    "Converter",
    "Comparison",
    "EventHandler",
    "Delegate",
];

/// The DELEGATE TYPES a file declares: `ObjectConstructor<T>` of `public
/// delegate object ObjectConstructor<T>(params object?[] args);`. A field of
/// one is called like a method.
pub(crate) fn collect_delegate_types(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "delegate_declaration" {
            if let Some(name) = node.child_by_field_name("name") {
                found.push(node_text(name, source).to_string());
            }
        }
    });
    found
}

/// The EXTENSION METHODS a file declares: `(line, name, the type the `this`
/// parameter writes)`. The line tells an extension from an ordinary method of
/// the same name in the same file.
///
/// `public static string FormatWith(this string format, …)` — the `this` on the
/// FIRST parameter is the whole signal, and it is a modifier of that parameter
/// rather than of the method. A `this` anywhere else is not one: only the first
/// parameter can carry it, and reading any parameter would collect an ordinary
/// method whose second argument happens to be named oddly.
pub(crate) fn collect_extension_methods(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "method_declaration" {
            return;
        }
        let (Some(name), Some(params)) = (
            node.child_by_field_name("name"),
            crate::parser::first_of_kind(node, &["parameter_list"]),
        ) else {
            return;
        };
        let Some(first) = crate::parser::first_of_kind(params, &["parameter"]) else {
            return;
        };
        let mut walk = first.walk();
        let extends = first
            .children(&mut walk)
            .any(|c| c.kind() == "modifier" && node_text(c, source).trim() == "this");
        let this_type = crate::parser::first_of_kind(
            first,
            &[
                "predefined_type",
                "type_identifier",
                "identifier",
                "generic_name",
            ],
        )
        .and_then(|written| crate::parser::bare_type_name(written, source));
        if let (true, Some(this_type)) = (extends, this_type) {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                this_type,
            ));
        }
    });
    found
}

/// Every name whose TYPE the source writes, with the region it holds in.
///
/// C# writes the type first — `Reader r`, `Writer w = make()`,
/// `private Gson g` — and the grammar gives both under named fields. A
/// declaration with no written type (`var w = make()`) contributes nothing.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        let (region, names) = match node.kind() {
            "parameter" => (
                crate::parser::enclosing_region(
                    node,
                    &[
                        "method_declaration",
                        "constructor_declaration",
                        "local_function_statement",
                    ],
                ),
                node.child_by_field_name("name")
                    .map(|n| (n, None))
                    .into_iter()
                    .collect(),
            ),
            "variable_declaration" => declared_variables(node),
            _ => return,
        };
        let Some(region) = region else { return };
        // `var` names no type; what follows the `=` may.
        let written = node
            .child_by_field_name("type")
            .and_then(|w| crate::parser::written_type_name(w, source))
            .filter(|w| w != "var");
        for (name, declarator) in names {
            let named = written
                .clone()
                .or_else(|| crate::parser::constructed_type_name(declarator?, source))
                .or_else(|| the_type_of_a_literal(declarator?))
                .or_else(|| the_type_an_as_names(declarator?, source));
            let Some(named) = named else { continue };
            found.push((
                region.0,
                region.1,
                node_text(name, source).to_string(),
                named,
            ));
        }
    });
    found
}

/// Every local a call fills: `(start, end, yaml, call line, Serialize)` for
/// `var yaml = serializer.Serialize(x);`. What the name holds is what the
/// call reached returns — known once the calls are placed.
pub(crate) fn collect_call_bound_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, u32, String)> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "variable_declaration"
            || node
                .child_by_field_name("type")
                .is_some_and(|t| node_text(t, source) != "var")
        {
            return;
        }
        let (Some(region), names) = declared_variables(node) else {
            return;
        };
        for (name, declarator) in names {
            let Some(called) = declarator.and_then(|d| the_call_a_value_is(d, source)) else {
                continue;
            };
            found.push((
                node.start_position().row as u32 + 1,
                region.1,
                node_text(name, source).to_string(),
                called.0,
                called.1,
            ));
        }
    });
    found
}

/// The line and the last name of the call a declarator's value is, where it
/// is one: `(12, Serialize)` for `= serializer.Serialize(x)`.
fn the_call_a_value_is(declarator: tree_sitter::Node, source: &str) -> Option<(u32, String)> {
    let mut value = super::last_named_child(declarator)?;
    if value.kind() == "equals_value_clause" {
        value = value.named_child(0)?;
    }
    if value.kind() != "invocation_expression" {
        return None;
    }
    let function = value.child_by_field_name("function")?;
    let name = match function.kind() {
        "member_access_expression" => function.child_by_field_name("name")?,
        "generic_name" => function.named_child(0)?,
        _ => function,
    };
    let name = if name.kind() == "generic_name" {
        name.named_child(0)?
    } else {
        name
    };
    Some((
        value.start_position().row as u32 + 1,
        node_text(name, source).to_string(),
    ))
}

/// `var f = function as IScriptCustomFunction` holds an
/// `IScriptCustomFunction` or nothing: the type an `as` on the right names.
fn the_type_an_as_names(declarator: tree_sitter::Node, source: &str) -> Option<String> {
    let mut value = super::last_named_child(declarator)?;
    if value.kind() == "equals_value_clause" {
        value = value.named_child(0)?;
    }
    if value.kind() != "as_expression" {
        return None;
    }
    let named = value.child_by_field_name("right")?;
    crate::parser::written_type_name(named, source)
}

/// `var yaml = @"…"` holds a `string`: the type a literal on the right of a
/// `var` has, where it is one.
fn the_type_of_a_literal(declarator: tree_sitter::Node) -> Option<String> {
    let mut value = super::last_named_child(declarator)?;
    if value.kind() == "equals_value_clause" {
        value = value.named_child(0)?;
    }
    let named = match value.kind() {
        "string_literal"
        | "verbatim_string_literal"
        | "interpolated_string_expression"
        | "raw_string_literal" => "string",
        "character_literal" => "char",
        "boolean_literal" => "bool",
        "integer_literal" => "int",
        _ => return None,
    };
    Some(named.to_string())
}

/// The names a `variable_declaration` declares, each with its declarator, and
/// the region they hold in.
type DeclaredNames<'t> = (
    Option<(u32, u32)>,
    Vec<(tree_sitter::Node<'t>, Option<tree_sitter::Node<'t>>)>,
);

/// Split out of [`collect_typed_names`], which the `var` case took past the
/// complexity ceiling.
fn declared_variables<'t>(node: tree_sitter::Node<'t>) -> DeclaredNames<'t> {
    let holder = node.up().map(|p| p.kind()).unwrap_or("");
    // A TOP-LEVEL STATEMENT has no block around it: `var context =
    // new TemplateContext();` in a `Program.cs` written without a class
    // holds in the rest of the file.
    let region = crate::parser::enclosing_region(
        node,
        if holder == "field_declaration" {
            &["declaration_list"]
        } else {
            &["block", "compilation_unit"]
        },
    );
    let mut cursor = node.walk();
    let declared = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "variable_declarator")
        .filter_map(|c| Some((c.child_by_field_name("name")?, Some(c))))
        .collect();
    (region, declared)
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
    // `new Thing()` IS a call — to the type's constructor — and it is how a
    // C# file depends on a class. It used to reach only `argument_flows`, so
    // a tree that constructs its collaborators and calls nothing else had an
    // empty call graph. `new()` with no type named is left out: there is no
    // name at the call site to resolve.
    if node.kind() == "object_creation_expression" {
        if let Some(created) = node.child_by_field_name("type") {
            call_edges.push(CallEdge {
                caller: scopes
                    .enclosing_function_qualified(node)
                    .unwrap_or_else(|| format!("{}::<module>", file_path)),
                // `new ` KEPT — see the note in the Java extractor.
                callee: format!("new {}", node_text(created, source)),
                file_path: file_path.to_string(),
                line_number: super::call_site_line(created),
                resolution: None,
                resolved_by: None,
                placed_by: None,
                wrote: None,
                column: Some(super::call_site_column(created)),
                declaration_line: None,
                open_reason: None,
            });
        }
        return;
    }
    // `: base(...)` and `: this(...)` ARE calls — to the base class's
    // constructor or to another of this class's. A constructor is named after
    // its class, so the callee is `base.<Base>` / `this.<Class>` and the
    // receiver rules already in the resolver reach it.
    if node.kind() == "constructor_initializer" {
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
    if node.kind() == "invocation_expression" {
        let Some(func_node) = node.child_by_field_name("function") else {
            return;
        };
        let callee = csharp_called_text(node, func_node, source);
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

/// What an invocation calls, with the receiver a `?.` leaves outside it.
///
/// Grammar 0.23 read `Name?.GetHashCode()` as an invocation whose function is
/// the whole `Name?.GetHashCode`. Grammar 0.25 reads it as a
/// `conditional_access_expression` that holds the receiver (`Name`) and, beside
/// it, an invocation whose function is only `.GetHashCode`. The text of that
/// function alone names a call with no receiver, which the resolver answers
/// with the enclosing class's own method of that name (scriban
/// `key?.ToString()` in `ScriptObject` answered `ScriptObject.ToString`).
///
/// A function that begins at its binding (`.name`, `[i]`) takes the receivers
/// of the conditional accesses it sits in, outermost first, each followed by
/// `?`: `a?.P?.Q.R()` is written `a?` + `.P?` + `.Q.R`, as 0.23 spelled it.
fn csharp_called_text(
    call: tree_sitter::Node,
    function: tree_sitter::Node,
    source: &str,
) -> String {
    let written = super::called_expression_text(function, source);
    if !written.starts_with(['.', '[']) {
        return written;
    }
    let mut receivers = Vec::new();
    let mut at = call;
    while let Some(up) = at.parent() {
        if up.kind() == "conditional_access_expression" {
            if let Some(condition) = up
                .child_by_field_name("condition")
                .filter(|c| c.id() != at.id())
            {
                receivers.push(condition);
            }
        } else if !matches!(
            up.kind(),
            "invocation_expression" | "member_access_expression" | "element_access_expression"
        ) {
            break;
        }
        at = up;
    }
    let mut text = String::new();
    for condition in receivers.into_iter().rev() {
        text.push_str(&super::called_expression_text(condition, source));
        text.push('?');
    }
    text.push_str(&written);
    text
}

/// `this.<Class>` or `base.<Base>` for a `: this(…)` / `: base(…)` clause.
///
/// `base` is C#'s word for the same-object receiver the resolver already knows
/// as `super`, so the edge is written with that spelling and read by the same
/// rule.
fn delegated_constructor(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let word = node
        .children(&mut cursor)
        .find(|c| matches!(c.kind(), "this" | "base"))?;
    let class = enclosing_csharp_type(node)?;
    let named = match node_text(word, source) {
        "this" => node_text(class.child_by_field_name("name")?, source).to_string(),
        _ => csharp_base_name(class, source)?,
    };
    let receiver = if node_text(word, source) == "this" {
        "this"
    } else {
        "super"
    };
    Some(format!("{receiver}.{named}"))
}

/// The type declaration a node sits in, innermost first.
fn enclosing_csharp_type(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(current.kind(), "class_declaration" | "record_declaration") {
            return Some(current);
        }
        at = current.up();
    }
    None
}

/// The first name in a type's base list, without its type arguments.
///
/// C# writes base class and interfaces in one list and does not say which is
/// which; the base class comes first when there is one. A name that turns out
/// to be an interface declares no constructor, so the edge stays
/// `undetermined` rather than pointing somewhere wrong.
fn csharp_base_name(class: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = class.walk();
    let list = class
        .children(&mut cursor)
        .find(|c| c.kind() == "base_list")?;
    let mut inner = list.walk();
    let first = list.named_children(&mut inner).next()?;
    let text = node_text(first, source);
    let text = text.split('<').next().unwrap_or(text);
    text.rsplit('.').next().map(str::to_string)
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
    let mut scopes = csharp_scope_tracker(source, file_path);
    match call_edges {
        Some(calls) => {
            let first = calls.len();
            crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
                entity_node(node, source, file_path, entities, scopes);
                import_node(node, source, file_path, dependencies);
                inheritance_node(node, source, file_path, dependencies, scopes);
                call_node(node, source, file_path, calls, scopes);
            });
            through_using_aliases(tree, source, &mut calls[first..]);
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

/// Extract HTTP state-flow points from a C# parse tree (ASP.NET Core idioms).
///
/// Implemented idioms:
///
/// - `HttpContext.Items[key] = val` → [`StateFlowType::Inject`]. Matches an
///   `assignment_expression` whose left-hand side is an
///   `element_access_expression` on a receiver whose text contains
///   `HttpContext.Items` or just `.Items` with `HttpContext` elsewhere.
/// - `HttpContext.Items[key]` read (in any non-assignment position) →
///   [`StateFlowType::Extract`].
/// - `HttpContext.Request.Headers["X-Foo"]` or `Request.Headers["X-Foo"]` →
///   [`StateFlowType::HeaderRead`].
///
/// Not implemented (deferred):
/// - `[FromHeader]` / `[FromQuery]` / `[FromRoute]` attribute-based extraction
///   on action parameters. Would require walking parameter lists and
///   attribute_lists; acknowledged but left for a later pass.
pub fn extract_state_flow(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut seen: std::collections::HashSet<(u32, String)> = std::collections::HashSet::new();

    // Track which element_access_expression nodes are LHS of an assignment,
    // so that we classify them as Inject (write) vs Extract (read).
    let mut lhs_assignment_ids: std::collections::HashSet<usize> = std::collections::HashSet::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "assignment_expression" {
            if let Some(left) = node.child_by_field_name("left") {
                lhs_assignment_ids.insert(left.id());
            }
        }
    });

    let mut scopes = csharp_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        csharp_state_flow_node(
            node,
            (source, file_path),
            scopes,
            &lhs_assignment_ids,
            &mut seen,
            state_flow_points,
        );
    });
}

/// Per-node visitor behind [`extract_state_flow`]: emit the state-flow point an
/// `element_access_expression` makes, if any. `lhs_assignment_ids` holds the
/// nodes written to; `seen` keeps one point per line and kind.
fn csharp_state_flow_node(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    scopes: &crate::parser::ScopeTracker<'_>,
    lhs_assignment_ids: &std::collections::HashSet<usize>,
    seen: &mut std::collections::HashSet<(u32, String)>,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    if node.kind() != "element_access_expression" {
        return;
    }
    let receiver = csharp_indexed_receiver(node, source);
    let is_write = lhs_assignment_ids.contains(&node.id());
    let Some((flow_type, tag)) = csharp_element_access_flow(receiver, is_write, source) else {
        return;
    };
    let Some(key) = bracketed_argument_text(node, source) else {
        return;
    };
    let line = node.start_position().row as u32 + 1;
    push_once(
        state_flow_points,
        seen,
        line,
        tag,
        StateFlowPoint {
            flow_type,
            type_name: strip_string_quotes(&key),
            file_path: file_path.to_string(),
            line_number: line,
            // A flow in `() => ctx.Items["k"]` is the lambda's, as the
            // calls written there are.
            enclosing_function: scopes
                .enclosing_function_qualified(node)
                .unwrap_or_else(|| format!("{file_path}::<module>")),
            signals: crate::models::StateFlowSignals::typed_framework(),
        },
    );
}

/// Receiver text of an element access (the object being indexed), falling
/// back to the first child — the part before the brackets.
fn csharp_indexed_receiver<'a>(node: tree_sitter::Node, source: &'a str) -> &'a str {
    node.child_by_field_name("expression")
        .map(|r| node_text(r, source))
        .or_else(|| {
            let mut cursor = node.walk();
            let first = node
                .children(&mut cursor)
                .next()
                .map(|n| node_text(n, source));
            first
        })
        .unwrap_or("")
}

/// Which request-state flow indexing `receiver` is, with its dedup tag:
/// `<...>.Headers[key]` is a header read, `HttpContext.Items[key]` an inject
/// when written and an extract when read. `None` for any other indexer.
fn csharp_element_access_flow(
    receiver: &str,
    is_write: bool,
    source: &str,
) -> Option<(StateFlowType, &'static str)> {
    if receiver.ends_with(".Headers") || receiver.ends_with("request.Headers") {
        return Some((StateFlowType::HeaderRead, "header_read"));
    }
    // `HttpContext.Items[k]` in a controller, `ctx.Items[k]` in middleware:
    // the same store, and the middleware form is the common one. Demanding
    // the word `HttpContext` in the receiver itself sees only the first.
    // A file that never mentions HttpContext is not ASP.NET request state,
    // which is the same evidence the bare `Items[k]` form already accepts.
    let indexes_items = receiver.ends_with(".Items") || receiver == "Items";
    if !indexes_items || !source.contains("HttpContext") {
        return None;
    }
    if is_write {
        Some((StateFlowType::Inject, "inject"))
    } else {
        Some((StateFlowType::Extract, "extract"))
    }
}

/// Text of the first argument inside an element access's brackets — the key
/// in `Items["tenant"]` — or `None` when the brackets hold nothing.
fn bracketed_argument_text(node: tree_sitter::Node, source: &str) -> Option<String> {
    // element_access_expression has a `subscript` / `bracketed_argument_list`
    // child depending on the grammar version. Walk children and pick up the
    // first argument-looking node inside `[` `]`.
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let k = child.kind();
        if k == "bracketed_argument_list" || k == "subscript" || k == "argument_list" {
            if let Some(text) = first_listed_argument_text(child, source) {
                return Some(text);
            }
        }
    }
    None
}

/// Text of the first argument in a bracketed or parenthesised list, skipping
/// punctuation. An `argument` wrapper gives the text of its first non-comma
/// child; an empty wrapper is passed over.
fn first_listed_argument_text(list: tree_sitter::Node, source: &str) -> Option<String> {
    let mut inner = list.walk();
    for ic in list.children(&mut inner) {
        match ic.kind() {
            "[" | "]" | "(" | ")" | "," => continue,
            "argument" => {
                let mut ac = ic.walk();
                for v in ic.children(&mut ac) {
                    if v.kind() != "," {
                        return Some(node_text(v, source).to_string());
                    }
                }
            }
            _ => return Some(node_text(ic, source).to_string()),
        }
    }
    None
}

/// A state key without its quotes: `"tenant"` and `@"tenant"` both give
/// `tenant`; anything unquoted comes back trimmed.
fn strip_string_quotes(s: &str) -> String {
    // `@"tenant"` is the same key as `"tenant"`, written verbatim. Leaving the
    // `@` on makes one state flow look like two different types.
    let trimmed = s.trim().strip_prefix('@').unwrap_or(s.trim());
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Push `point` unless a point with the same `tag` was already pushed for
/// `line`: a line yields at most one point of each kind.
fn push_once(
    out: &mut Vec<StateFlowPoint>,
    seen: &mut std::collections::HashSet<(u32, String)>,
    line: u32,
    tag: &str,
    point: StateFlowPoint,
) {
    let key = (line, tag.to_string());
    if seen.contains(&key) {
        return;
    }
    seen.insert(key);
    out.push(point);
}

/// The declared parameters of a C# method, in source order.
///
/// `extract_csharp_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_csharp_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(params_node) = func_node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut params: Vec<String> = Vec::new();
    let mut cur = params_node.walk();
    for child in params_node.children(&mut cur) {
        match child.kind() {
            "parameter" => params.push(
                child
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source).to_string())
                    .unwrap_or_default(),
            ),
            // `params object[] rest` is NOT wrapped in a `parameter` node: the
            // grammar leaves `params`, the type and the name as siblings here.
            // Skipping it drops the parameter entirely, so a method handing
            // its varargs straight back reports no pass-through at all.
            "identifier" => params.push(node_text(child, source).to_string()),
            _ => {}
        }
    }
    params
}

/// §M5 — C#: detect when a method returns one of its parameters.
///
/// Tree-sitter C# grammar: `method_declaration` / `constructor_declaration`
/// have `parameters` (`parameter_list`) with `parameter` children. Each
/// parameter has a `name` field. Returns the indices, into
/// [`extract_csharp_parameters`], of every parameter returned as a bare name.
pub(crate) fn extract_csharp_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_csharp_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let Some(body) = func_node.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "local_function_statement" | "method_declaration" | "class_declaration"
            )
        },
        &mut |n| {
            if n.kind() != "return_statement" {
                return;
            }
            let mut parent = n.up();
            while let Some(p) = parent {
                if p.id() == body.id() {
                    break;
                }
                if matches!(
                    p.kind(),
                    "local_function_statement"
                        | "lambda_expression"
                        | "anonymous_method_expression"
                        | "method_declaration"
                        | "constructor_declaration"
                ) {
                    return;
                }
                parent = p.up();
            }
            let mut cur = n.walk();
            for child in n.children(&mut cur) {
                if matches!(child.kind(), "return" | ";" | "comment") {
                    continue;
                }
                if child.kind() == "identifier" {
                    let text = node_text(child, source);
                    if let Some(idx) = params.iter().position(|p| p == text) {
                        matched.insert(idx as u32);
                    }
                }
                break;
            }
        },
    );
    matched.into_iter().collect()
}

/// First string-literal argument inside a C# `argument_list` (checking direct
/// children and one `argument` wrapper level), unquoted. Handles plain and
/// verbatim string literals. `None` when the first regex arg is not a literal.
fn first_csharp_string_arg(args: tree_sitter::Node, source: &str) -> Option<String> {
    let is_str = |k: &str| matches!(k, "string_literal" | "verbatim_string_literal");
    let mut c = args.walk();
    for child in args.children(&mut c) {
        // C# wraps every argument in an `argument` node — one level more than
        // Java. Stopping at the wrapper means `new Regex(PRE + "\\d+")` yields
        // no pattern here while the same shape yields one in Java, and the
        // same code then gets two different answers depending on its language.
        let arg = if child.kind() == "argument" {
            child.child(0).unwrap_or(child)
        } else {
            child
        };
        if is_str(arg.kind()) {
            return Some(node_text(arg, source).trim_matches('"').to_string());
        }
        let mut gc = arg.walk();
        for g in arg.children(&mut gc) {
            if is_str(g.kind()) {
                return Some(node_text(g, source).trim_matches('"').to_string());
            }
        }
    }
    None
}

/// §M2 + §M3 + §M4 — C# method body feature extraction.
///
/// One pruned walk of the body feeds three collectors, one per fact family:
/// control shape (loops, numeric comparisons, swallowed catches), calls
/// (recursion, regex constructions, argument flows) and use-def chains.
pub(crate) fn extract_csharp_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    let Some(body) = func_node.child_by_field_name("body") else {
        return BodyFeatures::default();
    };
    let mut features = BodyFeatures {
        // C# `async` shows up as a modifier child of method_declaration /
        // local_function_statement / lambda_expression. Walk modifiers.
        is_async: csharp_function_is_async(func_node),
        ..Default::default()
    };
    let mut use_defs = CsharpUseDefs::default();

    // Prune nested NAMED callables/types; lambdas stay attributed to the parent.
    crate::parser::walk_tree_pruned_with_parent(
        body,
        &|n| {
            matches!(
                n.kind(),
                "local_function_statement" | "method_declaration" | "class_declaration"
            )
        },
        &mut |n, n_parent| {
            collect_csharp_control_shape(&mut features, n, source);
            collect_csharp_call_facts(&mut features, n, func_name, source);
            use_defs.visit(n, n_parent, source);
        },
    );
    features.use_def_chains = use_defs.into_chains();

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses = crate::parser::parameter_use_lines(
        body,
        source,
        &extract_csharp_parameters(func_node, source),
    );

    features
}

/// Control-shape facts of one body node: a loop (count and span), a numeric
/// comparison, or a catch that swallows its exception.
fn collect_csharp_control_shape(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    match n.kind() {
        "for_statement" | "while_statement" | "do_statement" | "foreach_statement" => {
            features.loop_count += 1;
            features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
        }
        "binary_expression" => {
            if is_csharp_numeric_comparison(n) {
                features.numeric_comparisons += 1;
            }
        }
        "catch_clause" if is_csharp_swallowed_catch(n, source) => {
            features.swallowed_exceptions += 1;
        }
        _ => {}
    }
}

/// True when a `binary_expression` compares a variable-like operand with a
/// numeric literal (`count > 10`), the shape of a hard-coded bound.
fn is_csharp_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        match child.kind() {
            "identifier" | "member_access_expression" | "element_access_expression" => {
                has_ident = true;
            }
            "integer_literal" | "real_literal" => has_num = true,
            ">" | "<" | ">=" | "<=" | "==" | "!=" => is_compare = true,
            _ => {}
        }
    }
    is_compare && has_ident && has_num
}

/// True when a `catch_clause` body is empty.
fn is_csharp_swallowed_catch(catch: tree_sitter::Node, source: &str) -> bool {
    let Some(block) = catch.child_by_field_name("body") else {
        return false;
    };
    let text = node_text(block, source).trim();
    text == "{}" || text == "{ }"
}

/// Call facts of one body node: a method invocation or an object creation.
fn collect_csharp_call_facts(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
) {
    match n.kind() {
        "invocation_expression" => record_csharp_invocation(features, n, func_name, source),
        "object_creation_expression" => record_csharp_object_creation(features, n, source),
        _ => {}
    }
}

/// Record an `invocation_expression`: recursion when it calls the function
/// being measured, and the flow of its arguments.
fn record_csharp_invocation(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
) {
    let callee_text = n
        .child_by_field_name("function")
        .map(|f| node_text(f, source).to_string())
        .unwrap_or_default();
    let tail = callee_text.rsplit('.').next().unwrap_or(&callee_text);
    if tail == func_name {
        features.recursive = true;
    }
    if let Some(args) = n.child_by_field_name("arguments") {
        let flow = extract_csharp_arg_flow(&callee_text, n, args, source);
        features.argument_flows.push(flow);
    }
}

/// Record an `object_creation_expression` with arguments: a literal regex
/// pattern for `new Regex(…)`, and the flow of its arguments as a call to
/// `new <Type>`.
fn record_csharp_object_creation(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    let ctor = n
        .child_by_field_name("type")
        .map(|t| node_text(t, source).to_string())
        .unwrap_or_default();
    if ctor.is_empty() {
        return;
    }
    let Some(args) = n.child_by_field_name("arguments") else {
        return;
    };
    // `new Regex("…")` — the canonical .NET regex API (was blind to
    // ReDoS on .NET). Capture a literal pattern; skip non-literals.
    if ctor.rsplit('.').next().unwrap_or(&ctor) == "Regex" {
        if let Some(lit) = first_csharp_string_arg(args, source) {
            features.regex_literals.push(RegexLiteral {
                pattern: super::truncate_chars(&lit, 200),
                flags: String::new(),
                line: n.start_position().row as u32 + 1,
                origin: RegexOrigin::NewRegexp,
            });
        }
    }
    let callee = format!("new {}", ctor);
    let flow = extract_csharp_arg_flow(&callee, n, args, source);
    features.argument_flows.push(flow);
}

/// True when a C# method / local function / lambda carries the `async`
/// modifier. tree-sitter-c-sharp exposes modifiers as `modifier` children
/// whose text equals the keyword (`async`, `public`, `static`, …).
fn csharp_function_is_async(node: tree_sitter::Node) -> bool {
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if child.kind() == "modifier" {
            // modifier node wraps a single keyword token
            let mut mc = child.walk();
            if child.children(&mut mc).any(|g| g.kind() == "async") {
                return true;
            }
        }
        // Lambda async: `async (x) => …` — the `async` keyword appears
        // directly as a child with kind "async".
        if child.kind() == "async" {
            return true;
        }
    }
    false
}

/// §M5 — the C# binding of [`crate::parser::contained_with_paths`].
fn csharp_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_csharp_contained_identifiers,
        csharp_dotted_path,
        &["member_access_expression"],
    )
}

/// §M5 — a `variable_declarator`'s initialiser: the named child that follows
/// the `=`. C# exposes no `value` field here, and the `name` and an optional
/// `[…]` size list both sit BEFORE the `=`, so position is the only signal. A
/// declarator without an initialiser (`string s;`) has no source expression.
fn csharp_declarator_value<'a>(declarator: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let mut cur = declarator.walk();
    let mut after_eq = false;
    for child in declarator.children(&mut cur) {
        if after_eq && child.is_named() {
            return Some(child);
        }
        if child.kind() == "=" {
            after_eq = true;
        }
    }
    None
}

/// §M8 — C# dotted-path builder for `member_access_expression` chains.
pub(crate) fn csharp_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent — a long member-access chain would otherwise recurse per
    // segment and overflow the worker stack.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" | "this" | "base" => {
                parts.push(node_text(cur, source));
                break;
            }
            "member_access_expression" => {
                let name = cur.child_by_field_name("name")?;
                let fname = node_text(name, source);
                if !is_csharp_identifier(fname) {
                    return None;
                }
                parts.push(fname);
                cur = cur.child_by_field_name("expression")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// True when `s` is a plain C# identifier: a letter or `_`, then letters,
/// digits or `_`. Rejects `@`-escaped names and anything with punctuation.
fn is_csharp_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// What each positional argument of a call carries: the bare identifier when
/// the argument is one, and every identifier the argument expression reads.
fn extract_csharp_arg_flow(
    callee_text: &str,
    call_node: tree_sitter::Node,
    args_node: tree_sitter::Node,
    source: &str,
) -> ArgumentFlow {
    use std::collections::BTreeMap;

    let mut positional: Vec<Option<String>> = Vec::new();
    let mut positional_contained: Vec<Vec<String>> = Vec::new();
    let mut cur = args_node.walk();
    for child in args_node.children(&mut cur) {
        if child.kind() == "argument" {
            let mut inner = child.walk();
            let mut handled = false;
            for inner_child in child.children(&mut inner) {
                if inner_child.kind() == "identifier" {
                    let name = node_text(inner_child, source).to_string();
                    if is_csharp_identifier(&name) {
                        positional.push(Some(name.clone()));
                        positional_contained.push(vec![name]);
                        handled = true;
                        break;
                    }
                } else if !matches!(inner_child.kind(), "," | "(" | ")") {
                    positional.push(None);
                    let mut idents = collect_csharp_contained_identifiers(inner_child, source);
                    idents.sort();
                    idents.dedup();
                    positional_contained.push(idents);
                    handled = true;
                    break;
                }
            }
            if !handled {
                positional.push(None);
                positional_contained.push(Vec::new());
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

/// Every variable-like identifier inside `node`, in walk order, leaving out
/// the names of invoked methods and the member segment of `a.B`.
fn collect_csharp_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            let pk = parent.kind();
            if pk == "invocation_expression"
                && parent
                    .child_by_field_name("function")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            if pk == "member_access_expression"
                && parent
                    .child_by_field_name("name")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
        }
        let text = node_text(n, source).to_string();
        if is_csharp_identifier(&text) {
            out.push(text);
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    /// Only a generic method whose type parameters no parameter type mentions
    /// is recorded: `Get<T>(string)` is, `Wrap<T>(T)` and `Many<T>(List<T>)`
    /// are not, and a non-generic method never is.
    #[test]
    fn a_generic_is_uninferable_only_where_no_parameter_mentions_it() {
        let src = "class C {\n\
          T Get<T>(string key) { return default; }\n\
          T Wrap<T>(T value) { return value; }\n\
          int Many<T>(List<T> items) { return 0; }\n\
          int Plain(string key) { return 0; }\n\
        }\n";
        let found = collect_uninferable_generics(&parse(src), src);
        assert_eq!(found, vec![(2, "Get".to_string(), true)]);
    }

    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut es);
        es.into_iter()
            .find(|e| e.name == name)
            .and_then(|e| e.body_features)
            .unwrap_or_else(|| panic!("no body_features for {name}"))
    }

    fn uses_of(bf: &BodyFeatures, v: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == v)
            .map(|c| c.use_lines.clone())
    }

    #[test]
    fn csharp_visibility_follows_the_modifier_except_inside_an_interface() {
        // Visibility decides what an API surface reports. C#'s twist: an
        // interface or enum member with NO modifier is implicitly PUBLIC,
        // while a class member with none is private. Applying the class rule
        // to interface members hides an entire public API; applying the
        // interface rule everywhere publishes internals.
        //
        // `internal` is assembly-only — a caller outside the assembly cannot
        // reach it, so it belongs with private, not with public. And
        // `protected` is its own level: reading it as public publishes a
        // member only subclasses may touch, as private it hides a real part
        // of the type's contract.
        let src = "public class A {\n\
                   \x20   public int Pub;\n\
                   \x20   private int Priv;\n\
                   \x20   internal int Intern;\n\
                   \x20   protected int Prot;\n\
                   \x20   int Def;\n\
                   \x20   public void Shown() {}\n\
                   \x20   private void Hidden() {}\n\
                   \x20   internal void Assembly() {}\n\
                   \x20   protected void Guarded() {}\n\
                   }\n\
                   public interface I {\n\
                   \x20   void Api();\n\
                   }\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut es);
        let find = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}: {es:?}"))
        };

        assert_eq!(find("Shown").visibility, Visibility::Public);
        assert_eq!(find("Hidden").visibility, Visibility::Private);
        assert_eq!(
            find("Assembly").visibility,
            Visibility::Private,
            "`internal` is not reachable from outside the assembly",
        );
        assert_eq!(find("Guarded").visibility, Visibility::Protected);
        assert_eq!(
            find("Api").visibility,
            Visibility::Public,
            "no modifier, in an interface"
        );

        // An explicitly `private` INTERFACE member (legal since C# 8) is
        // private, not public. The interface default applies only when there
        // is no modifier at all — otherwise a private helper inside an
        // interface is published as part of its API.
        let privint = "public interface J {\n\
                       \x20   private void Helper() {}\n\
                       \x20   void Api();\n\
                       }\n";
        let t = parse(privint);
        let mut e4 = Vec::new();
        extract_entities(&t, privint, "J.cs", &mut e4);
        assert_eq!(
            e4.iter()
                .find(|e| e.name == "Helper")
                .expect("Helper")
                .visibility,
            Visibility::Private,
            "an explicit modifier beats the interface default",
        );

        // Only the public fields are `pub_fields`, and that pair is what an
        // API surface is computed from.
        let a = find("A");
        let pubs = a
            .metadata
            .get("pub_fields")
            .and_then(|v| v.as_array())
            .expect("pub_fields");
        assert_eq!(pubs.len(), 1, "only `Pub`: {pubs:?}");
        assert_eq!(pubs[0].as_str(), Some("Pub"));

        // A CLASS nested inside an interface is still a class: its members
        // follow the class rule. Walking up and stopping at the first
        // interface without noticing the class in between publishes every
        // private member of every helper class declared inside an interface.
        let nested = "public interface Outer {\n\
                      \x20   class Inner {\n\
                      \x20       void Hidden() {}\n\
                      \x20   }\n\
                      }\n";
        let t = parse(nested);
        let mut e2 = Vec::new();
        extract_entities(&t, nested, "O.cs", &mut e2);
        assert_eq!(
            e2.iter()
                .find(|e| e.name == "Hidden")
                .expect("Hidden")
                .visibility,
            Visibility::Private,
            "a class member with no modifier is private, even inside an interface",
        );

        // An ENUM's members are public by default too.
        let en = "public enum E { Red, Green }\n";
        let t = parse(en);
        let mut e3 = Vec::new();
        extract_entities(&t, en, "E.cs", &mut e3);
        assert_eq!(
            e3.iter().find(|e| e.name == "E").expect("E").visibility,
            Visibility::Public
        );
    }

    #[test]
    fn a_local_function_is_an_entity_its_calls_and_its_complexity_can_land_on() {
        // Call edges and complexity have always been keyed for a C# local
        // function. Without an entity carrying the same key, those keys name
        // nothing: the calls it makes and the calls made to it sit outside the
        // graph, so reachability and the fan metrics are computed as if the
        // code were not there.
        let src = "public class Service {\n\
                   \x20   public int Run(int n) {\n\
                   \x20       int Helper(int k) {\n\
                   \x20           if (k > 0) {\n\
                   \x20               return Compute(k);\n\
                   \x20           }\n\
                   \x20           return 0;\n\
                   \x20       }\n\
                   \x20       return Helper(n);\n\
                   \x20   }\n\
                   \x20   public int Compute(int k) {\n\
                   \x20       return k;\n\
                   \x20   }\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "S.cs", &mut entities);
        let local = entities
            .iter()
            .find(|e| e.name == "Helper")
            .unwrap_or_else(|| {
                panic!(
                    "no entity for the local function: {:?}",
                    entities
                        .iter()
                        .map(|e| &e.qualified_name)
                        .collect::<Vec<_>>()
                )
            });

        assert_eq!(
            local.qualified_name, "S.cs::Service::Run::Helper",
            "keyed under the method that declares it",
        );
        assert_eq!(
            local.visibility,
            Visibility::Private,
            "no caller outside `Run` can name it",
        );
        assert!(
            local.body_features.is_some(),
            "its body is read like any other callable's",
        );

        // The call edge it makes carries the same key, so the edge has both
        // ends in the entity list.
        let mut edges = Vec::new();
        extract_calls(&tree, src, "S.cs", &mut edges);
        let out = edges
            .iter()
            .find(|e| e.callee == "Compute" && e.caller == "S.cs::Service::Run::Helper")
            .unwrap_or_else(|| panic!("no edge from the local function: {edges:?}"));
        assert_eq!(out.line_number, 5);

        // And the complexity metric keys it the same way — the branch inside
        // the local function is its own, not its parent's.
        let by_name = crate::metrics::cyclomatic::compute_all_cyclomatic(
            &tree,
            src,
            "S.cs",
            crate::parser::Language::CSharp,
        );
        assert_eq!(
            by_name.get("S.cs::Service::Run::Helper").copied(),
            Some(2),
            "the local function branches once: {by_name:?}",
        );
        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();
        assert!(
            names.contains(&"S.cs::Service::Run::Helper"),
            "the metric's key is an emitted entity: {names:?}",
        );
    }

    #[test]
    fn two_nested_csharp_types_with_one_name_are_two_entities() {
        // Same rule as every other language: a nested type's identity is its
        // owner plus its name. Without the owner the two collapse into one,
        // and the inheritance edge — which has always carried the scope —
        // names a source that is not in the entity list.
        let src = "public class Outer {\n\
                   \x20   class Inner : Base {}\n\
                   }\n\
                   public class Other {\n\
                   \x20   class Inner {}\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();

        assert!(names.contains(&"A.cs::Outer::Inner"), "{names:?}");
        assert!(names.contains(&"A.cs::Other::Inner"), "{names:?}");

        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "A.cs", &mut deps);
        let edge = deps
            .iter()
            .find(|d| d.target == "Base")
            .unwrap_or_else(|| panic!("no edge to Base: {deps:?}"));
        assert_eq!(edge.source, "A.cs::Outer::Inner");
        assert!(names.contains(&edge.source.as_str()), "{names:?}");
    }

    #[test]
    fn csharp_a_bare_call_and_a_redeclared_name_are_not_reads_of_the_field() {
        // C# keeps methods and variables in separate namespaces: `Helper()` is
        // a call, and a field or local named `Helper` is a different thing. And
        // a method that declares its own `LIMIT` is talking about its own
        // variable. Both put a line in the chain where nothing reads the field.
        let src = "public class R {\n\
                   \x20   static int LIMIT = 3;\n\
                   \x20   static int Helper = 1;\n\
                   \x20   void Shadowed(int LIMIT) {\n\
                   \x20       Log(LIMIT);\n\
                   \x20   }\n\
                   \x20   void Local() {\n\
                   \x20       int LIMIT = 9;\n\
                   \x20       Log(LIMIT);\n\
                   \x20   }\n\
                   \x20   void Caught() {\n\
                   \x20       try { Io(); } catch (System.Exception LIMIT) { Log(LIMIT); }\n\
                   \x20   }\n\
                   \x20   void Looped(int[] xs) {\n\
                   \x20       foreach (var LIMIT in xs) { Log(LIMIT); }\n\
                   \x20   }\n\
                   \x20   void Calls() {\n\
                   \x20       Helper();\n\
                   \x20   }\n\
                   \x20   void Reads(int unrelated) {\n\
                   \x20       Log(LIMIT, unrelated);\n\
                   \x20   }\n\
                   }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);

        let limit = chains
            .iter()
            .find(|c| c.variable == "LIMIT")
            .expect("LIMIT");
        assert_eq!(limit.def_line, 2);
        assert_eq!(
            limit.use_lines,
            vec![21],
            "only the method that redeclares nothing reads it — having SOME \
             parameter is not redeclaring THIS name: {chains:?}",
        );

        let helper = chains
            .iter()
            .find(|c| c.variable == "Helper")
            .expect("Helper");
        assert!(
            helper.use_lines.is_empty(),
            "`Helper()` calls a method: {chains:?}",
        );

        // The same rule inside a method body, where the chains are locals.
        let body = "public class B {\n\
                    \x20   void F(int x) {\n\
                    \x20       int local = x;\n\
                    \x20       Sink(local);\n\
                    \x20       local();\n\
                    \x20   }\n\
                    }\n";
        let bf = body_of(body, "F");
        assert_eq!(
            uses_of(&bf, "local"),
            Some(vec![4]),
            "line 5 calls a method of that name: {:?}",
            bf.use_def_chains,
        );
    }

    #[test]
    fn csharp_returns_arg_covers_a_params_parameter_and_ignores_a_lambdas_return() {
        // `params object[] rest` is not even wrapped in a `parameter` node:
        // the grammar leaves its name loose in the parameter list. Missing it
        // means a method handing its varargs straight back reports no
        // pass-through — the very thing §M5 exists to find.
        let va = "class Z {\n    object R(string head, params object[] rest) {\n        return rest;\n    }\n}\n";
        let t = parse(va);
        let mut es = Vec::new();
        extract_entities(&t, va, "Z.cs", &mut es);
        assert_eq!(
            es.iter().find(|e| e.name == "R").expect("R").returns_args,
            vec![1],
            "the second parameter, the varargs one",
        );

        // A `return` inside a LAMBDA returns from the lambda, not the method.
        let lam = "class L {\n\
                   \x20   string Keep(string s, string t) {\n\
                   \x20       System.Func<string> g = () => { return t; };\n\
                   \x20       g();\n\
                   \x20       return s;\n\
                   \x20   }\n\
                   }\n";
        let t = parse(lam);
        let mut e2 = Vec::new();
        extract_entities(&t, lam, "L.cs", &mut e2);
        assert_eq!(
            e2.iter()
                .find(|e| e.name == "Keep")
                .expect("Keep")
                .returns_args,
            vec![0],
            "the method returns `s`; the lambda's `return t` is the lambda's",
        );
    }

    #[test]
    fn csharp_a_call_a_regex_and_an_argument_each_report_their_own_line_and_names() {
        let src = "public class R {\n\
                   \x20   void Keep(string user) {\n\
                   \x20       Sink(user.GetName());\n\
                   \x20       Helper(user, 2);\n\
                   \x20       new System.Text.RegularExpressions.Regex(PRE + \"\\\\d+\");\n\
                   \x20   }\n\
                   \x20   void Helper(string n, int k) {}\n\
                   }\n";
        let tree = parse(src);

        let mut edges = Vec::new();
        extract_calls(&tree, src, "R.cs", &mut edges);
        let helper = edges
            .iter()
            .find(|e| e.callee == "Helper")
            .expect("the Helper call");
        assert_eq!(helper.line_number, 4, "the line the call is on: {edges:?}");
        assert_eq!(helper.caller, "R.cs::R::Keep");

        let bf = body_of(src, "Keep");

        // `Keep` calls three other things and none of them is `Keep`.
        assert!(!bf.recursive, "Keep calls three other methods, not itself");

        // The regex line sends a reader to the call. C# wraps each argument in
        // an `argument` node — one level more than Java — and the same code
        // shape must yield the same pattern in both languages.
        assert_eq!(bf.regex_literals.len(), 1, "{:?}", bf.regex_literals);
        assert_eq!(bf.regex_literals[0].line, 5);
        assert_eq!(bf.regex_literals[0].pattern, "\\\\d+");

        // `Sink(user.GetName())` reads `user`; the method NAME is not a
        // variable, but the receiver is. And `Helper(user, 2)` has TWO
        // arguments — the commas and brackets are not arguments of their own.
        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "Sink")
            .expect("Sink");
        assert_eq!(sink.line, 3);
        assert_eq!(sink.positional_contained, vec![vec!["user".to_string()]]);
        assert_eq!(
            sink.positional,
            vec![None],
            "not a bare identifier: it is a call"
        );

        let h = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "Helper")
            .expect("Helper");
        assert_eq!(h.positional.len(), 2, "two arguments: {:?}", h.positional);
        assert_eq!(h.positional[0], Some("user".to_string()));
    }

    #[test]
    fn csharp_request_state_is_read_through_the_middleware_and_controller_forms() {
        // `HttpContext.Items[k]` in a controller and `ctx.Items[k]` in
        // middleware are the same store, and middleware is the common form.
        // A key written verbatim (`@"User"`) is the same key as `"User"` — two
        // spellings of one type name split one flow into two.
        let src = "public class F {\n\
                   \x20   void Handle(HttpContext ctx, string keyVar) {\n\
                   \x20       var a = ctx.Request.Headers[\"X-Real\"];\n\
                   \x20       ctx.Items[\"User\"] = u;\n\
                   \x20       var b = ctx.Items[keyVar];\n\
                   \x20       var c = ctx.Items[@\"Verbatim\"];\n\
                   \x20   }\n\
                   }\n";
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "F.cs", &mut sfps);

        let seen: Vec<(String, u32)> = sfps
            .iter()
            .map(|p| (p.type_name.clone(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("X-Real".to_string(), 3),
                ("User".to_string(), 4),
                ("keyVar".to_string(), 5),
                ("Verbatim".to_string(), 6),
            ],
            "each point on its own line, each key stripped of its quotes: {sfps:?}",
        );
        assert!(
            matches!(sfps[1].flow_type, StateFlowType::Inject),
            "a write injects"
        );
        assert!(
            matches!(sfps[2].flow_type, StateFlowType::Extract),
            "a read extracts"
        );

        // The file mentioning `HttpContext` is what tells us `Items` is the
        // request store — it is NOT a licence to call every indexed read a
        // state flow. A plain dictionary in the same file stays silent.
        let noise = "public class G {\n\
                     \x20   void Handle(HttpContext ctx) {\n\
                     \x20       var a = lookup[\"k\"];\n\
                     \x20       var b = rows[0];\n\
                     \x20   }\n\
                     }\n";
        let t = parse(noise);
        let mut none = Vec::new();
        extract_state_flow(&t, noise, "G.cs", &mut none);
        assert!(
            none.is_empty(),
            "a dictionary is not request state: {none:?}"
        );

        // A key that is NOT a plain literal is left exactly as written: half a
        // concatenation is not the key, and cutting its ends invents one.
        assert_eq!(strip_string_quotes("PRE + \"tenant\""), "PRE + \"tenant\"");
        assert_eq!(
            strip_string_quotes("\"tenant\" + suffix"),
            "\"tenant\" + suffix"
        );
        assert_eq!(strip_string_quotes("  \"tenant\"  "), "tenant");
    }

    #[test]
    fn csharp_a_catch_that_does_nothing_is_a_swallow_and_one_that_acts_is_not() {
        // A swallowed exception is an empty catch block. Counting a catch that
        // logs or rethrows makes the number meaningless.
        // Counting them is not enough: a rule that swaps WHICH catch it counts
        // keeps the same total. Each shape is asserted on its own.
        let one = |body: &str| {
            let src = format!(
                "public class C {{\n    void F() {{\n        try {{ A(); }} catch (System.Exception e) {body}\n    }}\n}}\n"
            );
            body_of(&src, "F").swallowed_exceptions
        };
        assert_eq!(one("{}"), 1, "an empty catch swallows");
        assert_eq!(one("{ }"), 1, "a catch holding only a space swallows too");
        assert_eq!(one("{ Log(e); }"), 0, "a catch that acts does not");
    }

    #[test]
    fn csharp_a_field_write_and_one_local_read_in_anothers_initialiser() {
        // Two shapes the plain fixtures cannot reach.
        //
        // `this.user = req` writes a FIELD. The chain is keyed on the whole
        // path, because that is what a later read matches — recording `this`
        // or `user` alone invents a variable the code does not have.
        //
        // `int b = a;` READS `a`. The guard that skips a declared NAME must
        // not also skip what the declaration reads, or the ordinary way a
        // value moves inside a method is never recorded.
        let src = "public class A {\n    object user;\n    object other;\n    void F(object req, int n) {\n        other = req;\n        this.user = req;\n        int a = n;\n        int b = a;\n        b = a;\n        Sink(this.user);\n        Sink(b);\n        Sink(other);\n    }\n}\n";
        let bf = body_of(src, "F");

        assert_eq!(
            uses_of(&bf, "this.user"),
            Some(vec![10]),
            "the field is written on 6 and read on 10: {:?}",
            bf.use_def_chains,
        );
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "this.user")
                .map(|c| c.def_line),
            Some(6),
        );
        assert_eq!(
            uses_of(&bf, "a"),
            Some(vec![8, 9]),
            "`a` is read in `b`'s initialiser and on line 9"
        );
        assert_eq!(uses_of(&bf, "b"), Some(vec![11]), "`b` is read on line 11");

        // Neither piece of the path is a variable of its own.
        assert_eq!(
            uses_of(&bf, "user"),
            None,
            "the field name alone is not a local"
        );

        // A bare `other = req;` — no `this.`, no declaration — defines `other`
        // on that line. Nothing else says where it starts.
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "other")
                .map(|c| (c.def_line, c.use_lines.clone())),
            Some((5, vec![12])),
            "{:?}",
            bf.use_def_chains,
        );
    }

    #[test]
    fn csharp_a_body_records_a_swallow_a_construction_and_what_each_call_receives() {
        // One method, six things nothing was holding.
        let src = "public class A {\n    void F(int n, Rec r) {\n        int total = 0;\n        try { G(); } catch (Exception e) {}\n        var x = new Foo(n);\n        Sink(r.field);\n        Sink(G(n));\n        total = n;\n        Sink(total);\n    }\n}\n";
        let bf = body_of(src, "F");

        // A catch that does nothing is a swallowed exception — a finding.
        assert_eq!(bf.swallowed_exceptions, 1);

        // A local declared and never read has an EMPTY use list; the
        // assignment on line 8 is a write, not a read of `total`.
        assert_eq!(uses_of(&bf, "total"), Some(vec![9]), "read once, on line 9");
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "total")
                .map(|c| c.def_line),
            Some(3),
        );
        assert_eq!(
            uses_of(&bf, "x"),
            Some(vec![]),
            "declared on line 5, never read"
        );

        let flow = |line: u32, callee: &str| -> &crate::models::ArgumentFlow {
            bf.argument_flows
                .iter()
                .find(|f| f.line == line && f.callee == callee)
                .unwrap_or_else(|| panic!("no `{callee}` call on line {line}"))
        };

        // A CONSTRUCTION is a call too, named for what it builds. Missing it
        // loses every value handed to a constructor.
        assert_eq!(flow(5, "new Foo").positional, vec![Some("n".to_string())]);

        // A member access contributes the RECEIVER, not the field: a field is
        // not a variable, and listing it puts a name in the flow that no
        // assignment can ever match.
        assert_eq!(
            flow(6, "Sink").positional_contained,
            vec![vec!["r".to_string()]]
        );

        // A nested call contributes its ARGUMENTS, not its callee.
        assert_eq!(
            flow(7, "Sink").positional_contained,
            vec![vec!["n".to_string()]]
        );
        assert_eq!(
            flow(7, "G").positional,
            vec![Some("n".to_string())],
            "and is a call itself"
        );

        // A call with NO arguments has empty lists, not a phantom position.
        assert_eq!(flow(4, "G").positional, Vec::<Option<String>>::new());
        assert_eq!(flow(4, "G").positional_contained, Vec::<Vec<String>>::new());
    }

    #[test]
    fn csharp_static_class_state_is_tracked_and_an_instance_field_is_not() {
        // A `static` field is state shared by every instance and reachable from
        // every method in the class — the widest path a value can take through
        // a C# type. These chains are what says where it is set and where it
        // is read.
        //
        // An INSTANCE field is not that: it belongs to one object, and
        // recording it here would put something scoped to an instance into
        // chains a consumer reads as class-wide.
        let src = "public class A {\n    static int limit = 10;\n    int inst = 5;\n    void F() {\n        limit = 1;\n        int x = limit;\n        Sink(x);\n    }\n}\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);

        assert_eq!(
            chains
                .iter()
                .map(|c| c.variable.as_str())
                .collect::<Vec<_>>(),
            vec!["limit"],
            "only the static field: {chains:?}",
        );
        assert_eq!(chains[0].def_line, 2, "declared on line 2");
        assert_eq!(
            chains[0].use_lines,
            vec![5, 6],
            "written from the method on 5 and read on 6 — and the declaration is neither",
        );

        // With no static field there is nothing to track, and an instance
        // field must not stand in for one.
        let src = "public class A {\n    int inst = 5;\n    void F() { inst = 1; }\n}\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert!(
            chains.is_empty(),
            "an instance field is not class state: {chains:?}"
        );

        // Three shapes the simple fixture cannot separate, each a guard that
        // would otherwise be free to disappear.
        let chains_of = |src: &str| {
            let tree = parse(src);
            let mut c = Vec::new();
            extract_module_chains(&tree, src, &mut c);
            c
        };

        // A member access `A.limit` is not counted here; the bare name is.
        let c = chains_of("public class A {\n    static int limit = 10;\n    void F() {\n        A.limit = 2;\n        int x = limit;\n    }\n}\n");
        assert_eq!(
            c[0].use_lines,
            vec![5],
            "the qualified access is not a second use: {c:?}"
        );

        // The declaration is attributed to its FIRST line, so a name on the
        // next one differs from it — and the "same line as the definition"
        // check stops covering for the guard that skips a declared name.
        let c = chains_of("public class A {\n    static int\n        limit = 10;\n    void F() { int x = limit; }\n}\n");
        assert_eq!(
            c[0].def_line, 2,
            "attributed to the declaration's first line"
        );
        assert_eq!(
            c[0].use_lines,
            vec![4],
            "line 3 is the name being declared, not a read"
        );

        // A METHOD sharing the field's name: declaring it is not a read.
        let c = chains_of("public class A {\n    static int limit = 10;\n    void limit() {}\n    void F() { int x = limit; }\n}\n");
        assert_eq!(
            c[0].use_lines,
            vec![4],
            "the method's own name is not a read: {c:?}"
        );
    }

    #[test]
    fn csharp_an_identifier_is_a_letter_or_underscore_then_letters_digits_underscores() {
        // The gate every name passes before becoming a variable.
        for ok in ["x", "_", "_x", "Buf2", "MAX_LEN", "a1_b2", "Z"] {
            assert!(is_csharp_identifier(ok), "{ok:?} is a C# identifier");
        }
        for bad in ["", "2x", "1", "a-b", "a b", "a.b", "x;", "(x)", "-"] {
            assert!(!is_csharp_identifier(bad), "{bad:?} is not a C# identifier");
        }
    }

    #[test]
    fn csharp_a_method_body_yields_loops_bounds_recursion_and_local_chains() {
        // The same five rules every extractor states, in C#. Each one fails
        // silently: a loop nobody counted, a bound check nobody saw, a
        // recursion nobody reported, a local whose reads are lost, an argument
        // nobody can follow into a call.
        let src = "public class A {\n\
                   \x20   private int limit = 10;\n\
                   \x20   public int Run(int n) {\n\
                   \x20      int total = 0;\n\
                   \x20      for (int i = 0; i < n; i++) { total += i; }\n\
                   \x20      while (total < 5) { total++; }\n\
                   \x20      if (n > 100000) { return Run(n - 1); }\n\
                   \x20      Sink(total, n + 1);\n\
                   \x20      return total;\n\
                   \x20   }\n\
                   }\n";
        let bf = body_of(src, "Run");

        assert_eq!(bf.loop_count, 2, "the `for` and the `while`");
        assert_eq!(
            bf.loop_spans
                .iter()
                .map(|s| (s.start_line, s.end_line))
                .collect::<Vec<_>>(),
            vec![(5, 5), (6, 6)],
        );
        // `total < 5` and `n > 100000`; `i < n` compares two names.
        assert_eq!(bf.numeric_comparisons, 2);
        assert!(bf.recursive, "`Run` calls itself");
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
            .find(|f| f.callee == "Sink")
            .expect("the Sink call");
        assert_eq!(sink.line, 8);
        assert_eq!(sink.positional, vec![Some("total".to_string()), None]);
        assert_eq!(
            sink.positional_contained,
            vec![vec!["total".to_string()], vec!["n".to_string()]],
        );

        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut es);
        let a = es.iter().find(|e| e.name == "A").expect("the class");
        let run = es.iter().find(|e| e.name == "Run").expect("the method");
        assert_eq!(a.line_number, 1);
        assert_eq!(run.line_number, 3, "the method, not the class above it");
        assert_eq!(run.visibility, Visibility::Public);
    }

    #[test]
    fn csharp_class_inheritance_emitted_as_extends() {
        let src = "class Base {} interface IFace {} class Sub : Base, IFace {}";
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "M.cs", &mut deps);
        let targets: Vec<&str> = deps
            .iter()
            .filter(|d| d.source.ends_with("::Sub"))
            .map(|d| d.target.as_str())
            .collect();
        assert!(targets.contains(&"Base"), "base Base, got {targets:?}");
        assert!(
            targets.contains(&"IFace"),
            "interface IFace, got {targets:?}"
        );
    }

    #[test]
    fn csharp_new_regex_captured() {
        let src = "class C { void F() { var r = new Regex(\"^[0-9]+$\"); } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "C.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "F").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert_eq!(
            bf.regex_literals.len(),
            1,
            "new Regex literal must be captured"
        );
        assert!(bf.regex_literals[0].pattern.contains("[0-9]"));
        assert_eq!(bf.regex_literals[0].origin, RegexOrigin::NewRegexp);
    }

    #[test]
    fn csharp_body_features_loop_spans_and_async() {
        let src = "public class R {\n    public async Task<int> CountAllAsync(IEnumerable<int> xs) {\n        int sum = 0;\n        foreach (var x in xs) {\n            sum += x;\n        }\n        return await Task.FromResult(sum);\n    }\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "R.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "CountAllAsync").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert!(bf.is_async);
        assert_eq!(bf.loop_count, 1);
        assert_eq!(bf.loop_spans.len(), 1);
        assert_eq!(bf.loop_spans[0].start_line, 4);
        assert_eq!(bf.loop_spans[0].end_line, 6);
    }

    #[test]
    fn csharp_body_features_sync_not_async() {
        let src = "public class A { public int Add(int a, int b) { return a + b; } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "Add").unwrap();
        assert!(!f.body_features.as_ref().unwrap().is_async);
    }

    #[test]
    fn csharp_m8_this_field_tracked() {
        let src =
            "public class H { public void Set(string req) { this.User = req; Log(this.User); } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "H.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "Set").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "this.User")
            .expect("this.User tracked");
        assert_eq!(chain.def_line, 1);
        assert_eq!(chain.use_lines, vec![1]);
    }

    #[test]
    fn csharp_m5_returns_arg_bare_identifier() {
        let src = "public class A { public string Id(string x) { return x; } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "Id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn csharp_m5_returns_both_alternate_params() {
        let src = "public class A { public int Pick(int a, int b) { if (a > 0) { return b; } return a; } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "Pick").unwrap();
        assert_eq!(
            f.returns_args,
            vec![0, 1],
            "both directly-returned params recorded, sorted"
        );
    }

    #[test]
    fn csharp_m5_no_returns_arg_when_transformed() {
        let src = "public class A { public string Up(string x) { return x.ToUpper(); } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.cs", &mut entities);
        let f = entities.iter().find(|e| e.name == "Up").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn csharp_extract_entities() {
        let src = r#"
public class Greeter {
    public string Hello() { return "hi"; }
}
public interface IFoo { void Bar(); }
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "X.cs", &mut entities);
        assert!(entities.iter().any(|e| e.name == "Greeter"));
        assert!(entities.iter().any(|e| e.name == "Hello"));
        assert!(entities.iter().any(|e| e.name == "IFoo"));
    }

    #[test]
    fn csharp_type_named_fields_in_metadata() {
        // Fields (incl. a multi-declarator line) and auto-properties on a class
        // and a struct must land in `metadata["fields"]`.
        let src = r#"
public class Account {
    private long _id;
    private int a, b;
    public string Owner { get; set; }
}
public struct Point {
    public int X;
    public int Y { get; init; }
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Account.cs", &mut entities);

        let acc = entities.iter().find(|e| e.name == "Account").unwrap();
        let fields: Vec<&str> = acc
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["_id", "a", "b", "Owner"]);

        let pt = entities.iter().find(|e| e.name == "Point").unwrap();
        let pt_fields: Vec<&str> = pt
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pt_fields, vec!["X", "Y"]);
    }

    #[test]
    fn csharp_visibility_and_pub_fields() {
        // Real (not hardcoded) visibility: a `private` method reports Private,
        // a `public` one Public, and a class member with no access modifier
        // (C# default = private) also Private. `pub_fields` must INCLUDE the
        // public field/property and EXCLUDE the private ones, while `fields`
        // keeps ALL of them (its contract is unchanged).
        let src = r#"
public class Bank {
    public string Owner;
    private long _secret;
    public int Balance { get; set; }
    private int _pin;
    private void Audit() {}
    public void Deposit() {}
    void InternalOnly() {}
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Bank.cs", &mut entities);

        let audit = entities.iter().find(|e| e.name == "Audit").unwrap();
        assert_eq!(audit.visibility, Visibility::Private);
        let deposit = entities.iter().find(|e| e.name == "Deposit").unwrap();
        assert_eq!(deposit.visibility, Visibility::Public);
        // No access modifier on a class member → C# default private.
        let internal_only = entities.iter().find(|e| e.name == "InternalOnly").unwrap();
        assert_eq!(internal_only.visibility, Visibility::Private);

        let bank = entities.iter().find(|e| e.name == "Bank").unwrap();
        // `pub_fields` INCLUDES the public field + public auto-property,
        // EXCLUDES the private field + private field.
        let pub_fields: Vec<&str> = bank
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pub_fields, vec!["Owner", "Balance"]);

        // `fields` is unchanged: it still lists every declared field/property.
        let fields: Vec<&str> = bank
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["Owner", "_secret", "Balance", "_pin"]);
    }

    #[test]
    fn csharp_interface_members_are_public_by_default() {
        // Interface methods carry no access modifier but are implicitly
        // public — the security invariant must not downgrade them to Private.
        let src = r#"
public interface IRepo {
    void Save(string id);
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "IRepo.cs", &mut entities);
        let save = entities.iter().find(|e| e.name == "Save").unwrap();
        assert_eq!(save.visibility, Visibility::Public);
    }

    #[test]
    fn csharp_enum_members_in_metadata() {
        let src = r#"
public enum Color {
    Red,
    Green = 2,
    Blue
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Color.cs", &mut entities);
        let e = entities.iter().find(|e| e.name == "Color").unwrap();
        assert_eq!(e.entity_type, EntityKind::Enum);
        let variants = e.metadata.get("variants").unwrap().as_array().unwrap();
        let names: Vec<&str> = variants
            .iter()
            .map(|v| v.get("name").unwrap().as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Red", "Green", "Blue"]);
        assert!(variants
            .iter()
            .all(|v| v.get("arity").unwrap().as_str().unwrap() == "unit"));
    }

    #[test]
    fn csharp_extract_imports() {
        let src = r#"
using System;
using System.Collections.Generic;
"#;
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_imports(&tree, src, "X.cs", &mut deps);
        assert!(deps.iter().any(|d| d.target == "System"));
        assert!(deps
            .iter()
            .any(|d| d.target == "System.Collections.Generic"));
    }

    #[test]
    fn csharp_state_flow_items_inject() {
        let src = r#"
public class Middleware {
    public void Invoke() {
        HttpContext.Items["tenant"] = "acme";
    }
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "M.cs", &mut sfps);
        let injects: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        assert_eq!(injects.len(), 1, "{:?}", sfps);
        assert_eq!(injects[0].type_name, "tenant");
    }

    #[test]
    fn csharp_state_flow_items_extract() {
        let src = r#"
public class Controller {
    public object Read() {
        var x = HttpContext.Items["tenant"];
        return x;
    }
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "C.cs", &mut sfps);
        let extracts: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert_eq!(extracts.len(), 1, "{:?}", sfps);
        assert_eq!(extracts[0].type_name, "tenant");
    }

    #[test]
    fn csharp_state_flow_header_read() {
        let src = r#"
public class Controller {
    public string Read() {
        return HttpContext.Request.Headers["X-Tenant-Id"];
    }
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "C.cs", &mut sfps);
        let headers: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::HeaderRead))
            .collect();
        assert_eq!(headers.len(), 1, "{:?}", sfps);
        assert_eq!(headers[0].type_name, "X-Tenant-Id");
    }

    #[test]
    fn csharp_extract_calls() {
        let src = r#"
public class X {
    public void Run() { Console.WriteLine("hi"); }
}
"#;
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "X.cs", &mut calls);
        assert!(!calls.is_empty());
    }

    /// How each call named `name`, in order.
    fn the_callees_written(src: &str, name: &str) -> Vec<String> {
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "N.cs", &mut calls);
        calls
            .into_iter()
            .filter(|c| c.callee.rsplit('.').next() == Some(name))
            .map(|c| c.callee)
            .collect()
    }

    /// scriban `ScriptObject.cs`: `key as string ?? key?.ToString() ?? throw`
    /// in a class that declares its own `ToString`. Grammar 0.25 puts the
    /// receiver in the `conditional_access_expression` and only `.ToString` in
    /// the invocation; the call was read with no receiver and answered the
    /// class's own `ToString` (4 wrong, 5 unconfirmed on scriban).
    #[test]
    fn csharp_a_null_conditional_call_keeps_the_receiver_it_is_made_on() {
        let src = "class ScriptObject {\n\
                   \x20   object this[object key] { get { var s = key as string ?? key?.ToString() ?? throw new E(); return s; } }\n\
                   \x20   public override string ToString() { return \"\"; }\n\
                   }\n";
        assert_eq!(the_callees_written(src, "ToString"), vec!["key?.ToString"]);
    }

    /// scriban `ScriptIndexerExpression.cs`: `(Target as IScriptVariablePath)?.GetFirstPath()`
    /// inside `GetFirstPath` itself, and `Name?.GetHashCode()` inside
    /// `GetHashCode`: a receiver that is a parenthesised cast or a member name.
    #[test]
    fn csharp_a_null_conditional_call_on_a_cast_or_a_member_names_its_receiver() {
        let src = "class I {\n\
                   \x20   public string GetFirstPath() { return (Target as IPath)?.GetFirstPath() ?? \"\"; }\n\
                   \x20   public override int GetHashCode() { return Name?.GetHashCode() ?? 0; }\n\
                   }\n";
        assert_eq!(
            the_callees_written(src, "GetFirstPath"),
            vec!["(Target as IPath)?.GetFirstPath"]
        );
        assert_eq!(
            the_callees_written(src, "GetHashCode"),
            vec!["Name?.GetHashCode"]
        );
    }

    /// Chains: every `?` of `a?.P?.Q.R()` and `a?.G(1)?.H()` is written back,
    /// outermost receiver first, so the call is spelled as it is in the source.
    #[test]
    fn csharp_a_null_conditional_chain_is_written_receiver_first() {
        let src = "class C { void F() { a?.G(1)?.H(); a?.P?.Q.R(); a?[1].M(); a.X?.Y(); } }\n";
        assert_eq!(the_callees_written(src, "H"), vec!["a?.G(1)?.H"]);
        assert_eq!(the_callees_written(src, "R"), vec!["a?.P?.Q.R"]);
        assert_eq!(the_callees_written(src, "M"), vec!["a?[1].M"]);
        assert_eq!(the_callees_written(src, "Y"), vec!["a.X?.Y"]);
    }
}
