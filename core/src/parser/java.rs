//! Java-specific tree-sitter extraction.
//!
//! Minimal extractor mirroring `javascript.rs`. Extracts class, interface,
//! and method declarations; import_declaration statements; and
//! method_invocation call edges. State-flow / FFI extraction is out of scope.

use super::{node_text, qualified_name, walk_tree};
use crate::models::{
    ArgumentFlow, BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity,
    EntityKind, LoopSpan, RegexLiteral, RegexOrigin, StateFlowPoint, StateFlowType, UseDefChain,
    Visibility,
};
use crate::parser::parents::Up;

const FUNCTION_NODE_KINDS: &[&str] = &["method_declaration", "constructor_declaration"];

// Scope-qualifying ancestors: type declarations AND enclosing methods/ctors,
// so nested (local/anonymous-class) methods stay distinct.
pub(crate) const SCOPE_KINDS: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
    "method_declaration",
    "constructor_declaration",
    "annotation_type_element_declaration",
];

/// The body of a Java anonymous class: its span, `(line, column)` 1-based,
/// the scope its methods are named under — `A.java::A::outer` for a
/// `new Runnable() { public void run() {…} }` in `A::outer` — and their names.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnonymousBody {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub scope: String,
    pub methods: Vec<String>,
}

/// Every anonymous class body of a file: where a call's `this` is the
/// anonymous instance, and which members it declares.
pub(crate) fn collect_anonymous_bodies(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
) -> Vec<AnonymousBody> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let anonymous = node.kind() == "class_body"
            && node
                .up()
                .is_some_and(|p| p.kind() == "object_creation_expression");
        if !anonymous {
            return;
        }
        let scope = super::find_enclosing_scope(node, source, SCOPE_KINDS);
        let mut cursor = node.walk();
        let methods = node
            .named_children(&mut cursor)
            .filter(|m| m.kind() == "method_declaration")
            .filter_map(|m| m.child_by_field_name("name"))
            .map(|name| node_text(name, source).to_string())
            .collect();
        let at = |p: tree_sitter::Point| (p.row as u32 + 1, p.column as u32 + 1);
        found.push(AnonymousBody {
            start: at(node.start_position()),
            end: at(node.end_position()),
            scope: match scope {
                Some(scope) => format!("{file_path}::{scope}"),
                None => file_path.to_string(),
            },
            methods,
        });
    });
    found
}

/// What a Java closure is written as: the lambda `x -> …`, an entity of its
/// own, `A::outer::<closure#1>`. A method reference `this::helper` names a
/// declaration and is none; an anonymous class's methods were entities
/// already (`A::outer::run`).
const CLOSURE_KINDS: &[(&str, &str)] = &[("lambda_expression", "closure")];

/// The bodies a closure written inside is a method of.
const TYPE_BODY_KINDS: &[&str] = &[
    "class_body",
    "interface_body",
    "enum_body",
    "annotation_type_body",
];

/// The tracker every Java extraction walk shares: the entities and the
/// calls name each lambda alike, so a call's caller is an entity.
fn java_scope_tracker<'s>(source: &'s str, file_path: &'s str) -> crate::parser::ScopeTracker<'s> {
    crate::parser::ScopeTracker::new(source, file_path, FUNCTION_NODE_KINDS, "name", SCOPE_KINDS)
        .naming_closures(CLOSURE_KINDS)
}

/// The names a Java lambda declares: `x` of `x -> …`, `a, b` of `(a, b) ->
/// …`, `x` of `(B x) -> …`.
fn lambda_parameters(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(list) = node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    match list.kind() {
        "identifier" => vec![node_text(list, source).to_string()],
        "inferred_parameters" => {
            let mut cursor = list.walk();
            let names = list
                .named_children(&mut cursor)
                .map(|p| node_text(p, source).to_string())
                .collect();
            names
        }
        _ => extract_java_parameters(node, source),
    }
}

/// Declared field/constant names for a Java `class_declaration` /
/// `interface_declaration` body, as a JSON array of strings. Stored in the
/// entity's `metadata["fields"]` so a consumer gets the named members
/// STRUCTURALLY (mirrors `rust_struct_fields`). Walks the `body`
/// (`class_body` / `interface_body`) for `field_declaration` (class) and
/// `constant_declaration` (interface) members, emitting every
/// `variable_declarator` name (handles `int a, b;` multi-declarators).
fn java_type_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(body) = node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for member in body.named_children(&mut cur) {
        if matches!(member.kind(), "field_declaration" | "constant_declaration") {
            push_java_declarator_names(member, source, &mut out);
        }
    }
    out
}

/// Push every `variable_declarator` name of a field or constant declaration
/// (`int a, b;` gives two) onto `out`. Java puts them directly under the
/// declaration.
fn push_java_declarator_names(
    declaration: tree_sitter::Node,
    source: &str,
    out: &mut Vec<serde_json::Value>,
) {
    let mut dc = declaration.walk();
    for d in declaration.named_children(&mut dc) {
        if d.kind() != "variable_declarator" {
            continue;
        }
        if let Some(nn) = d.child_by_field_name("name") {
            out.push(serde_json::Value::String(node_text(nn, source).to_string()));
        }
    }
}

/// Variant names + arity for a Java `enum_declaration`, as JSON objects
/// `{ "name": ..., "arity": "unit" | "struct" }`. Walks `body` (`enum_body`)
/// for `enum_constant` nodes; arity is `"struct"` when the constant carries
/// constructor `arguments` (`argument_list`) or a class `body`, else `"unit"`.
/// Stored in `metadata["variants"]` (mirrors `rust_enum_variants`).
fn java_enum_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return out,
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() != "enum_constant" {
            continue;
        }
        if let Some(nn) = child.child_by_field_name("name") {
            let name = node_text(nn, source).to_string();
            let arity = if child.child_by_field_name("arguments").is_some()
                || child.child_by_field_name("body").is_some()
            {
                "struct"
            } else {
                "unit"
            };
            out.push(serde_json::json!({ "name": name, "arity": arity }));
        }
    }
    out
}

/// Component (field) names for a Java `record_declaration`, from its
/// `parameters` (`formal_parameters`) → `formal_parameter` `name` fields.
/// Stored in `metadata["fields"]` (mirrors `rust_struct_fields`).
fn java_record_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let params = match node.child_by_field_name("parameters") {
        Some(p) => p,
        None => return out,
    };
    let mut cur = params.walk();
    for child in params.named_children(&mut cur) {
        if child.kind() != "formal_parameter" {
            continue;
        }
        if let Some(nn) = child.child_by_field_name("name") {
            out.push(serde_json::Value::String(node_text(nn, source).to_string()));
        }
    }
    out
}

/// Compute the declared visibility of a Java member (type or method) from its
/// `modifiers` child — a NAMED child of kind `"modifiers"` (NOT a field),
/// mirroring the modifier read in `extract_module_chains`. The access keyword
/// is matched WHOLE-WORD via `split_whitespace` so an annotation argument like
/// `@Path("/public")` cannot false-match (`.contains` would). When no explicit
/// access modifier is present, Java's default is package-private, which maps to
/// `Private` — EXCEPT for interface members, which are implicitly `public`.
///
/// SECURITY INVARIANT: a genuinely-public member is never downgraded — an
/// explicit `public` modifier always returns `Public`. Package-private is not
/// public, so mapping it to `Private` is correct (the enum has no `Package`).
fn java_visibility(node: tree_sitter::Node, source: &str, is_interface_member: bool) -> Visibility {
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if child.kind() == "modifiers" {
            let text = node_text(child, source);
            for word in text.split_whitespace() {
                match word {
                    "public" => return Visibility::Public,
                    "protected" => return Visibility::Protected,
                    "private" => return Visibility::Private,
                    _ => {}
                }
            }
        }
    }
    if is_interface_member {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

/// Walk ancestors of a method/constructor node to decide whether it is an
/// interface member. Returns `true` only when an `interface_declaration` is
/// reached BEFORE any `class_declaration` / `enum_declaration` /
/// `record_declaration` — the nearest enclosing type wins, so a method inside a
/// class nested in an interface is still a class member. Needed because
/// `find_enclosing_scope` returns only the scope name string, not its kind.
fn java_enclosed_by_interface(node: tree_sitter::Node) -> bool {
    let mut parent = node.up();
    while let Some(p) = parent {
        match p.kind() {
            "interface_declaration" => return true,
            "class_declaration" | "enum_declaration" | "record_declaration" => return false,
            _ => {}
        }
        parent = p.up();
    }
    false
}

/// The PUBLIC subset of `java_type_fields` names, as a JSON array of strings,
/// stored in `metadata["pub_fields"]` so the multilang compile-repair directive
/// can steer codegen toward accessors instead of private fields. A class
/// `field_declaration` is public iff its `modifiers` child whole-word matches
/// `public` (reusing [`java_visibility`]); an interface `constant_declaration`
/// is ALWAYS public (interface members default to `public static final`). The
/// `fields` array itself is left untouched.
fn java_type_pub_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(body) = node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for member in body.named_children(&mut cur) {
        if java_data_member_is_public(member, source) {
            push_java_declarator_names(member, source, &mut out);
        }
    }
    out
}

/// True when a type-body member declares public data: an interface constant
/// always, a class field only with an explicit `public`. Any other member
/// declares no data.
fn java_data_member_is_public(member: tree_sitter::Node, source: &str) -> bool {
    match member.kind() {
        "constant_declaration" => true,
        "field_declaration" => java_visibility(member, source, false) == Visibility::Public,
        _ => false,
    }
}

/// Extract class/interface/method declarations from a Java parse tree.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let mut scopes = java_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        entity_node(node, source, file_path, entities, scopes);
    });
}

/// The declaration node kinds that become entities, and the kind each becomes.
const JAVA_ENTITY_KINDS: &[(&str, EntityKind)] = &[
    ("class_declaration", EntityKind::Class),
    ("record_declaration", EntityKind::Class),
    ("interface_declaration", EntityKind::Interface),
    // `@interface Since { double value(); }` is an interface, and `value()`
    // a method a reader of the annotation calls.
    ("annotation_type_declaration", EntityKind::Interface),
    ("enum_declaration", EntityKind::Enum),
    ("method_declaration", EntityKind::Method),
    ("constructor_declaration", EntityKind::Method),
    ("annotation_type_element_declaration", EntityKind::Method),
];

/// The entity kind a Java node declares, or `None` when it declares no entity.
fn java_entity_kind(kind: &str) -> Option<EntityKind> {
    JAVA_ENTITY_KINDS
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
        crate::parser::closure_entity(node, (source, file_path), scopes, TYPE_BODY_KINDS, || {
            lambda_parameters(node, source)
        });
    if let Some(closure) = closure {
        entities.push(closure);
        return;
    }
    let Some(entity_type) = java_entity_kind(node.kind()) else {
        return;
    };
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let qname = qualified_name(file_path, scope.as_deref(), &name);
    let is_method = entity_type == EntityKind::Method;
    let (body_features, returns_args, parameters) = if is_method {
        (
            Some(extract_java_body_features(node, &name, source)),
            extract_java_returns_args(node, source),
            extract_java_parameters(node, source),
        )
    } else {
        (None, Vec::new(), Vec::new())
    };
    // Only a method or constructor can be an interface member; a type keeps
    // Java's package-private default.
    let is_interface_member = is_method && java_enclosed_by_interface(node);
    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: java_visibility(node, source, is_interface_member),
        documented: None,
        non_production: None,
        metadata: java_entity_metadata(node, source).into(),
        body_features,
        entry_point: None,
        parameters,
        returns_args,
    });
}

/// The structural metadata of a Java declaration: `fields` and `pub_fields`
/// for a class, interface or record, `variants` for an enum. Empty lists are
/// left out; a method carries none.
fn java_entity_metadata(
    node: tree_sitter::Node,
    source: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    match node.kind() {
        "class_declaration" | "interface_declaration" => {
            insert_non_empty(&mut metadata, "fields", java_type_fields(node, source));
            insert_non_empty(
                &mut metadata,
                "pub_fields",
                java_type_pub_fields(node, source),
            );
        }
        "enum_declaration" => {
            insert_non_empty(&mut metadata, "variants", java_enum_variants(node, source));
        }
        "record_declaration" => {
            let fields = java_record_fields(node, source);
            // Every record component is implicitly public (accessor
            // methods are generated), so `pub_fields` == `fields`.
            insert_non_empty(&mut metadata, "pub_fields", fields.clone());
            insert_non_empty(&mut metadata, "fields", fields);
        }
        _ => {}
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

/// §M7 — Java: class-level static field use-def chains.
///
/// Java has no true module scope; the closest analogue is
/// `static` fields declared at the class top level. Scans every
/// `class_body` for `field_declaration` with the `static` modifier
/// and records them with every subsequent identifier use.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    let mut use_defs = JavaUseDefs::default();
    walk_tree(root, &mut |n| {
        if n.kind() == "field_declaration" && java_field_is_static(n, source) {
            use_defs.define_declarators(n, source);
        }
    });
    if use_defs.defs.is_empty() {
        return;
    }
    walk_tree(root, &mut |n| use_defs.record_static_read(n, source));
    chains.extend(use_defs.into_chains());
}

/// True when a `field_declaration` carries the `static` modifier, matched as a
/// whole word inside its `modifiers` child.
fn java_field_is_static(field: tree_sitter::Node, source: &str) -> bool {
    let mut cur = field.walk();
    let mut has_static = false;
    for child in field.children(&mut cur) {
        if child.kind() == "modifiers"
            && node_text(child, source)
                .split_whitespace()
                .any(|w| w == "static")
        {
            has_static = true;
        }
    }
    has_static
}

/// Definitions and reads collected for one Java use-def scope — a method body,
/// or the static fields of a whole file — and turned into chains at the end.
#[derive(Default)]
struct JavaUseDefs {
    /// First definition line of each variable or dotted path.
    defs: std::collections::HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: std::collections::HashMap<String, Vec<String>>,
    /// Every line a defined name is read on.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl JavaUseDefs {
    /// Define every declarator of a `local_variable_declaration` or
    /// `field_declaration`, at the statement's line.
    fn define_declarators(&mut self, statement: tree_sitter::Node, source: &str) {
        let line = statement.start_position().row as u32 + 1;
        let mut cur = statement.walk();
        for child in statement.children(&mut cur) {
            if child.kind() == "variable_declarator" {
                self.define_declarator(child, line, source);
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
        if !is_java_identifier(&name) {
            return;
        }
        // §M5 — each declarator carries its own initialiser, so no target list
        // to share. The initialiser is kept for the first def only.
        if !self.defs.contains_key(&name) {
            if let Some(v) = declarator.child_by_field_name("value") {
                self.add_sources(&name, java_def_sources(v, source));
            }
        }
        self.defs.entry(name).or_insert(line);
    }

    /// Define the target of an `assignment_expression`: a plain identifier or
    /// a dotted field path.
    fn define_assignment(&mut self, assignment: tree_sitter::Node, source: &str) {
        let Some(lhs) = assignment.child_by_field_name("left") else {
            return;
        };
        let Some(target) = java_assignment_target(lhs, source) else {
            return;
        };
        let def_line = assignment.start_position().row as u32 + 1;
        if !self.defs.contains_key(&target) {
            // §M5 — the right-hand side, read once for either target shape.
            let sources = assignment
                .child_by_field_name("right")
                .map(|v| java_def_sources(v, source))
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
            "local_variable_declaration" => self.define_declarators(n, source),
            "assignment_expression" => self.define_assignment(n, source),
            "identifier" => self.record_identifier_read(n, parent, source),
            // §M8 — Java `field_access` (`obj.field`) as dotted-path use.
            "field_access" => self.record_dotted_read(n, parent, source),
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
            if java_identifier_is_not_a_local_read(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if !is_java_identifier(text) {
            return;
        }
        if self.defs.contains_key(text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text.to_string()).or_default().push(line);
        }
    }

    /// Record the outermost field path of a chain (`a.b.c`, not `a.b`) as a
    /// read when that path was defined in the body.
    fn record_dotted_read(
        &mut self,
        n: tree_sitter::Node,
        parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        if let Some(parent) = parent {
            if java_field_access_is_not_a_read(n, parent) {
                return;
            }
        }
        let Some(path) = java_dotted_path(n, source) else {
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
            if java_identifier_is_not_a_static_read(n, parent) {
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
        if java_name_is_shadowed(n, text, source) {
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
/// a field access (§M8 — `this.user = req`, `obj.state.user = x`). `None` for
/// any other target, such as an array element.
fn java_assignment_target(lhs: tree_sitter::Node, source: &str) -> Option<String> {
    match lhs.kind() {
        "identifier" => {
            let name = node_text(lhs, source);
            if is_java_identifier(name) {
                Some(name.to_string())
            } else {
                None
            }
        }
        "field_access" => java_dotted_path(lhs, source),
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

/// Declarations whose `name` identifier names a type or method, never a
/// variable.
const JAVA_DECLARATION_KINDS: &[&str] = &[
    "method_declaration",
    "class_declaration",
    "constructor_declaration",
    "interface_declaration",
];

/// True when an identifier, seen from its parent, is not a read in either kind
/// of chain: a called method, a declarator's own name, or a segment of a field
/// access (the whole path is handled as one read).
fn java_identifier_is_not_a_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        // `helper()` names a METHOD. Java keeps methods and variables in
        // separate namespaces, so a variable called `helper` is a different
        // thing entirely — counting the call as a read of it invents a use.
        "method_invocation" => is_field_child(parent, "name", n),
        "variable_declarator" => is_field_child(parent, "name", n),
        // §M8 — inner identifiers of field_access are handled as a path.
        "field_access" => true,
        _ => false,
    }
}

/// [`java_identifier_is_not_a_read`], plus the name of a method, class,
/// constructor or interface declaration, for the file-wide static-field walk.
fn java_identifier_is_not_a_static_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    java_identifier_is_not_a_read(n, parent)
        || (JAVA_DECLARATION_KINDS.contains(&parent.kind()) && is_field_child(parent, "name", n))
}

/// [`java_identifier_is_not_a_read`], plus the target of an assignment: inside
/// a body that is a definition, recorded by [`JavaUseDefs::define_assignment`],
/// not a read.
fn java_identifier_is_not_a_local_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    (parent.kind() == "assignment_expression" && is_field_child(parent, "left", n))
        || java_identifier_is_not_a_read(n, parent)
}

/// True when a `field_access`, seen from its parent, is not a read of its own
/// path: an inner segment of a longer chain, or an assignment target.
fn java_field_access_is_not_a_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "field_access" => true,
        "assignment_expression" => is_field_child(parent, "left", n),
        _ => false,
    }
}

/// Is `name` re-declared by a method, constructor or lambda enclosing `node`?
///
/// Only called for names that ARE static fields, so the walk is paid for by the
/// handful of identifiers that could belong to a chain.
fn java_name_is_shadowed(node: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut cur = node.up();
    while let Some(p) = cur {
        if matches!(
            p.kind(),
            "method_declaration" | "constructor_declaration" | "lambda_expression"
        ) && java_scope_declares(p, name, source)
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
fn java_scope_declares(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    java_parameters_declare(scope, name, source) || java_body_declares(scope, name, source)
}

/// True when `scope`'s parameter list declares `name`.
fn java_parameters_declare(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    // In the parameter list, every `identifier` is a parameter name — a type is
    // a `type_identifier`, a generic argument lives under `type_arguments`.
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

/// True when `scope`'s body declares a local, catch or enhanced-for variable
/// called `name`, outside any nested method, constructor or class.
fn java_body_declares(scope: tree_sitter::Node, name: &str, source: &str) -> bool {
    let Some(body) = scope.child_by_field_name("body") else {
        return false;
    };
    let mut hit = false;
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "method_declaration" | "constructor_declaration" | "class_declaration"
            )
        },
        &mut |n| {
            if java_statement_declares(n, name, source) {
                hit = true;
            }
        },
    );
    hit
}

/// True when one body node declares a variable called `name`.
fn java_statement_declares(n: tree_sitter::Node, name: &str, source: &str) -> bool {
    match n.kind() {
        "local_variable_declaration" => java_declarators_named(n, name, source),
        // `catch (IOException LIMIT)` and `for (int LIMIT : xs)` declare a
        // name too, and neither declaration is a read of the field.
        "catch_formal_parameter" | "enhanced_for_statement" => n
            .child_by_field_name("name")
            .map(|nm| node_text(nm, source) == name)
            .unwrap_or(false),
        _ => false,
    }
}

/// True when a `local_variable_declaration` has a declarator called `name`.
fn java_declarators_named(declaration: tree_sitter::Node, name: &str, source: &str) -> bool {
    let mut c = declaration.walk();
    for child in declaration.children(&mut c) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        if let Some(nm) = child.child_by_field_name("name") {
            if node_text(nm, source) == name {
                return true;
            }
        }
    }
    false
}

/// Extract `import ...;` statements as dependency edges.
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
    if node.kind() == "import_declaration" {
        // The imported name is the first scoped_identifier / identifier child.
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let k = child.kind();
            if k == "scoped_identifier" || k == "identifier" {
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

/// `this.<Class>` or `super.<Base>` for a constructor delegation, so the
/// receiver rules already in the resolver reach the right constructor.
///
/// A constructor is named after its class, so the name to look for is the
/// class's: `this(a)` inside `Sub` reaches `Sub::Sub`, and `super(a)` reaches
/// `Base::Base` — which the resolver finds through the `Extends` edge the
/// same file declares. `super(a)` in a class that extends nothing reaches
/// `Object`, which is not in the tree; naming it keeps the edge honest
/// (`undetermined`) rather than absent.
fn delegated_constructor(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let word = node
        .children(&mut cursor)
        .find(|c| matches!(c.kind(), "this" | "super"))?;
    let keyword = node_text(word, source);
    let class = enclosing_java_class(node)?;
    let named = match keyword {
        "this" => node_text(class.child_by_field_name("name")?, source).to_string(),
        _ => java_superclass_name(class, source)?,
    };
    Some(format!("{keyword}.{named}"))
}

/// The `class_declaration` a node sits in, innermost first.
fn enclosing_java_class(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(current.kind(), "class_declaration" | "record_declaration") {
            return Some(current);
        }
        at = current.up();
    }
    None
}

/// The simple name of what a class extends, or `None` when it extends nothing.
fn java_superclass_name(class: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = class.walk();
    let clause = class
        .children(&mut cursor)
        .find(|c| c.kind() == "superclass")?;
    let mut inner = clause.walk();
    let written = clause
        .named_children(&mut inner)
        .find(|c| c.kind() != "extends")?;
    let text = node_text(written, source);
    let text = text.split('<').next().unwrap_or(text);
    text.rsplit('.').next().map(str::to_string)
}

/// Every name whose TYPE the source writes, with the region it holds in.
///
/// `(start line, end line, name, type)`. This is what tells `w.value(1)` from
/// `r.value(1)`: the type is written two lines up, in the declaration, and
/// muundo read that node and threw the type away.
///
/// Three shapes, and they are the three Java has: a parameter
/// (`JsonReader in`), a local (`JsonWriter w = make()`), and a field
/// (`private Gson gson`). The region is the declaring block for the first two
/// and the class body for the third — a field is in scope in every method of
/// its class.
///
/// **Not an inference.** A declaration with no written type — `var x = f()` —
/// contributes nothing, and the call on it stays `undetermined` as before.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let region = match node.kind() {
            "formal_parameter" => node.up().and_then(|p| p.up()),
            "local_variable_declaration" => enclosing_of(node, &["block"]),
            "field_declaration" => enclosing_of(node, &["class_body", "interface_body"]),
            // `for (TextNode t : textNodes)` writes the type of `t`, which
            // holds in the loop.
            "enhanced_for_statement" => Some(node),
            _ => return,
        };
        let Some(region) = region else { return };
        // A LOCAL IS IN SCOPE FROM ITS DECLARATION, not from the top of its
        // block: a `String json` written below a lambda taking `json` does
        // not type the lambda's parameter.
        let from = if node.kind() == "local_variable_declaration" {
            node
        } else {
            region
        };
        let (start, end) = (
            from.start_position().row as u32 + 1,
            region.end_position().row as u32 + 1,
        );
        // `var made = new Reader()` writes its type after the `=`. Java 10's
        // `var` names none on the left, and reading only that side left every
        // receiver declared that way without a type.
        // `var` NAMES NO TYPE, and the grammar hands it over as though it
        // did — so the right-hand side was never consulted.
        let written = written_type(node, source).filter(|found| found != "var");
        for name in declared_names(node, source) {
            let named = written
                .clone()
                .or_else(|| constructed_type_of(node, &name, source));
            let Some(named) = named else { continue };
            found.push((start, end, name, named));
        }
    });
    found
}

/// Every name declared with a generic type, and its first type ARGUMENT:
/// `(start, end, textNodes, TextNode)` for `List<TextNode> textNodes`. The
/// same shapes and regions as [`collect_typed_names`].
pub(crate) fn collect_inner_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let region = match node.kind() {
            "formal_parameter" => node.up().and_then(|p| p.up()),
            "local_variable_declaration" => enclosing_of(node, &["block"]),
            "field_declaration" => enclosing_of(node, &["class_body", "interface_body"]),
            "enhanced_for_statement" => Some(node),
            _ => return,
        };
        let Some(region) = region else { return };
        let Some(argument) = first_type_argument(node, source) else {
            return;
        };
        // `Map<K, V>` and `Map.Entry<K, V>`: the second argument rides along,
        // after a `,`, for what `get` and `getValue` hand back.
        let argument = match nth_type_argument(node, source, 1) {
            Some(second) => format!("{argument},{second}"),
            None => argument,
        };
        let from = if node.kind() == "local_variable_declaration" {
            node
        } else {
            region
        };
        for name in declared_names(node, source) {
            found.push((
                from.start_position().row as u32 + 1,
                region.end_position().row as u32 + 1,
                name,
                argument.clone(),
            ));
        }
    });
    found
}

/// Every name declared with a QUALIFIED type, and that type as written:
/// `(start, end, kv, Connection.KeyVal)`. Two classes may nest a `KeyVal`,
/// and the qualifier is what says which one the name holds.
pub(crate) fn collect_qualified_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let region = match node.kind() {
            "formal_parameter" => node.up().and_then(|p| p.up()),
            "local_variable_declaration" => enclosing_of(node, &["block"]),
            "field_declaration" => enclosing_of(node, &["class_body", "interface_body"]),
            "enhanced_for_statement" => Some(node),
            _ => return,
        };
        let Some(region) = region else { return };
        let mut cursor = node.walk();
        let Some(written) = node
            .named_children(&mut cursor)
            .find(|c| matches!(c.kind(), "scoped_type_identifier" | "generic_type"))
        else {
            return;
        };
        let text = node_text(written, source);
        let text = text.split('<').next().unwrap_or(text);
        // `Connection.@Nullable Response`: the annotation is no part of the path.
        let path: Vec<&str> = text
            .split('.')
            .map(|part| part.split_whitespace().last().unwrap_or(""))
            .collect();
        if path.len() < 2 || path.iter().any(|part| part.is_empty()) {
            return;
        }
        let from = if node.kind() == "local_variable_declaration" {
            node
        } else {
            region
        };
        for name in declared_names(node, source) {
            found.push((
                from.start_position().row as u32 + 1,
                region.end_position().row as u32 + 1,
                name,
                path.join("."),
            ));
        }
    });
    found
}

/// `(Elements, ArrayList, Element)` for `class Elements extends
/// ArrayList<Element>`: what the class's own superclass is a collection of.
pub(crate) fn collect_generic_supertypes(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "class_declaration" {
            return;
        }
        let (Some(name), Some(superclass)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("superclass"),
        ) else {
            return;
        };
        let Some(generic) = superclass
            .named_child(0)
            .filter(|g| g.kind() == "generic_type")
        else {
            return;
        };
        let (Some(outer), Some(argument)) = (
            generic.named_child(0),
            first_type_argument(superclass, source),
        ) else {
            return;
        };
        let outer = node_text(outer, source);
        found.push((
            node_text(name, source).to_string(),
            outer.rsplit('.').next().unwrap_or(outer).to_string(),
            argument,
        ));
    });
    found
}

/// The simple name of the first type argument a declaration's type writes:
/// `TextNode` for `java.util.List<org.jsoup.TextNode>`.
fn first_type_argument(node: tree_sitter::Node, source: &str) -> Option<String> {
    nth_type_argument(node, source, 0)
}

/// The simple name of the type argument at `at`.
fn nth_type_argument(node: tree_sitter::Node, source: &str, at: u32) -> Option<String> {
    let mut cursor = node.walk();
    let generic = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "generic_type")?;
    let mut cursor = generic.walk();
    let arguments = generic
        .named_children(&mut cursor)
        .find(|c| c.kind() == "type_arguments")?;
    let first = arguments.named_child(at)?;
    let first = match first.kind() {
        "generic_type" => first.named_child(0)?,
        "type_identifier" | "scoped_type_identifier" => first,
        _ => return None,
    };
    let text = node_text(first, source);
    Some(text.rsplit('.').next().unwrap_or(text).to_string())
}

/// The type the declarator for that name constructs, for a `var`.
fn constructed_type_of(node: tree_sitter::Node, name: &str, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let declarator = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "variable_declarator")
        .find(|c| {
            c.child_by_field_name("name")
                .is_some_and(|n| node_text(n, source) == name)
        })?;
    crate::parser::constructed_type_name(declarator, source)
}

/// The type a declaration writes, without its type arguments or array marks.
fn written_type(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let named = node.named_children(&mut cursor).find(|c| {
        matches!(
            c.kind(),
            "type_identifier" | "scoped_type_identifier" | "generic_type" | "array_type"
        )
    })?;
    // `byte[] data` HOLDS A `byte[]`, which no `byte` parameter takes: the
    // brackets stay for the overload pass, and the rules that read a
    // receiver's type strip them.
    let (element, brackets) = match named.kind() {
        "array_type" => (
            named
                .child_by_field_name("element")
                .or_else(|| named.named_child(0))?,
            "[]",
        ),
        _ => (named, ""),
    };
    let text = node_text(element, source);
    let text = text.split('<').next().unwrap_or(text).trim();
    // `Connection.@Nullable Response` writes an annotation inside the path:
    // the type is the last word.
    text.rsplit(['.', ' '])
        .next()
        .filter(|t| !t.is_empty())
        .map(|t| format!("{t}{brackets}"))
}

/// The names a declaration introduces: a parameter's own, or each declarator's.
fn declared_names(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut cursor = node.walk();
    let mut out: Vec<String> = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "variable_declarator")
        .filter_map(|c| c.child_by_field_name("name"))
        .map(|n| node_text(n, source).to_string())
        .collect();
    if out.is_empty() {
        if let Some(name) = node.child_by_field_name("name") {
            out.push(node_text(name, source).to_string());
        }
    }
    out
}

/// The nearest ancestor of one of these kinds.
fn enclosing_of<'t>(node: tree_sitter::Node<'t>, kinds: &[&str]) -> Option<tree_sitter::Node<'t>> {
    let mut at = node.up();
    while let Some(current) = at {
        if kinds.contains(&current.kind()) {
            return Some(current);
        }
        at = current.up();
    }
    None
}

/// `local name -> (exported name, module)` for every Java import that names
/// ONE thing.
///
/// Java, Kotlin, C# and Go used to contribute no bindings at all: a bare name
/// was resolved by same-package visibility, and anything reached through an
/// import arrived `undetermined` — or, worse, `outside`, because the weak
/// module-leaf fallback stamped it with a module nothing had resolved. gson
/// writes `import com.google.gson.internal.bind.TypeAdapters.IntegerFieldsTypeAdapter;`
/// and every use of that class came back external.
///
/// A WILDCARD binds no name — `import java.util.*;` says which package to look
/// in, not what is in it — so it is left out and those calls keep the answer
/// they had.
pub(crate) fn collect_java_import_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> super::ImportBindings {
    let mut out = super::ImportBindings::default();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "import_declaration" {
            return;
        }
        let mut cursor = node.walk();
        if node.children(&mut cursor).any(|c| c.kind() == "asterisk") {
            return;
        }
        let mut cursor = node.walk();
        let Some(path) = node
            .children(&mut cursor)
            .find(|c| matches!(c.kind(), "scoped_identifier" | "identifier"))
        else {
            return;
        };
        let module = node_text(path, source).trim().to_string();
        let Some(local) = module.rsplit('.').next().map(str::to_string) else {
            return;
        };
        if local.is_empty() {
            return;
        }
        out.symbols.insert(local.clone(), (local, module));
    });
    out
}

/// Every field with the type it is written with, as `(class, field, type)`:
/// `class JsonNull { static final JsonNull INSTANCE = …; }` gives
/// `(JsonNull, INSTANCE, JsonNull)`.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "field_declaration" {
            return;
        }
        let Some(owner) = owning_class_name(node, source) else {
            return;
        };
        let Some(written) = node.child_by_field_name("type") else {
            return;
        };
        let Some(named) = crate::parser::bare_type_name(written, source) else {
            return;
        };
        let mut cursor = node.walk();
        for declarator in node.named_children(&mut cursor) {
            if declarator.kind() != "variable_declarator" {
                continue;
            }
            if let Some(name) = declarator.child_by_field_name("name") {
                found.push((
                    owner.clone(),
                    node_text(name, source).to_string(),
                    named.clone(),
                ));
            }
        }
    });
    found
}

/// The name of the class, interface, enum or record a node sits in.
fn owning_class_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(
            current.kind(),
            "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
        ) {
            return current
                .child_by_field_name("name")
                .map(|n| node_text(n, source).to_string());
        }
        at = current.up();
    }
    None
}

/// Emit class-inheritance edges (`DependencyType::Extends`) for Java: for
/// `class Sub extends Base implements A, B`, an edge from the subclass's
/// qualified_name to each base/interface's unqualified name. (The G22 consumer
/// treats extends/implements alike, so both are `Extends`.) Over-capturing a
/// generic type argument as a base is harmless — it yields a base with no
/// matching class, hence no finding.
pub fn extract_inheritance(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    let mut scopes = java_scope_tracker(source, file_path);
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
        if !matches!(child.kind(), "superclass" | "super_interfaces") {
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

/// The types a `superclass` or `super_interfaces` clause names, each by its
/// unqualified name: `Base`, and `BookStore` for `com.lib.store.BookStore`.
///
/// A qualified name is ONE type. Walking every `type_identifier` under it
/// published `extends com.lib.service.store.BookStore` as five bases — `com`,
/// `lib`, `service`, `store`, `BookStore` — four of them names of nothing.
fn base_types(clause: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![clause];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "scoped_type_identifier" | "type_identifier" => {
                let written: String = node_text(node, source).split_whitespace().collect();
                out.push(written.rsplit('.').next().unwrap_or(&written).to_string());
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

/// Extract `method_invocation` call expressions as call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let mut scopes = java_scope_tracker(source, file_path);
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
    // `new Thing()` IS a call — to the type's constructor — and it is how a
    // Java file depends on a class. It used to reach only `argument_flows`,
    // so a tree that constructs its collaborators and calls nothing else had
    // an empty call graph. Python and Rust have always had these edges,
    // because neither spells construction with a keyword.
    if node.kind() == "object_creation_expression" {
        if let Some(created) = node.child_by_field_name("type") {
            call_edges.push(CallEdge {
                caller: scopes
                    .enclosing_function_qualified(node)
                    .unwrap_or_else(|| format!("{}::<module>", file_path)),
                // `new ` KEPT, and stripped again before the name is
                // published. It is the one thing that tells a construction
                // from a call to a method of the same name — and a test
                // method named after the class it tests is ordinary.
                callee: format!("new {}", super::called_expression_text(created, source)),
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
    // `this(...)` and `super(...)` ARE calls — to another constructor of the
    // same class, or to the base class's. javac names the constructor they
    // reach; muundo emitted nothing, which is 65 of gson's call sites and
    // every `super(message)` an exception class writes.
    if node.kind() == "explicit_constructor_invocation" {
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
    if node.kind() == "method_invocation" {
        if node.child_by_field_name("name").is_none() {
            return;
        }
        // Receiver-qualified callee text (`obj.method`, `Foo.bar`,
        // `a.b().c`), same convention as the Python/TS extractors — the
        // bare `name` field alone made `external.run()` indistinguishable
        // from a bare `run()`, so resolution bound it to any same-named
        // LOCAL method, fabricating a local call edge. Bare calls (no
        // `object` field) keep emitting just the name.
        let callee = java_method_invocation_callee(node, source);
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
    let mut scopes = java_scope_tracker(source, file_path);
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

/// Extract HTTP state-flow points from a Java parse tree.
///
/// Covers Servlet / Spring Boot idioms for state injection, extraction and
/// header reads. Pattern matching is based on `method_invocation` `name` field
/// plus a lightweight check on the receiver text — enough to distinguish
/// `request.setAttribute` from a generic `.setAttribute` on an unrelated map.
///
/// Implemented idioms:
///
/// - `request.setAttribute(key, val)` / `session.setAttribute(key, val)` /
///   `httpSession.setAttribute(...)` → [`StateFlowType::Inject`] (receiver
///   whose text contains `request`, `Request`, `session`, or `Session`).
/// - `SecurityContextHolder.getContext().setAuthentication(auth)` →
///   [`StateFlowType::Inject`] with `type_name = "Authentication"`.
/// - `request.getAttribute(key)` / `session.getAttribute(key)` →
///   [`StateFlowType::Extract`].
/// - `request.getHeader("X-Foo")` → [`StateFlowType::HeaderRead`].
///
/// Deferred / not implemented:
/// - `@RequestAttribute`, `@RequestHeader`, `@SessionAttribute`, `@FromHeader`
///   annotation-based extraction — requires walking formal parameters and
///   parsing modifier annotations. Worth a follow-up once a real Spring
///   codebase drives the requirement.
pub fn extract_state_flow(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    let mut seen: std::collections::HashSet<(u32, String)> = std::collections::HashSet::new();
    let mut scopes = java_scope_tracker(source, file_path);
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        java_state_flow_node(
            node,
            (source, file_path),
            scopes,
            &mut seen,
            state_flow_points,
        );
    });
}

/// Per-node visitor behind [`extract_state_flow`]: emit the state-flow point a
/// `method_invocation` makes, if any. `seen` keeps one point per line and kind.
fn java_state_flow_node(
    node: tree_sitter::Node,
    (source, file_path): (&str, &str),
    scopes: &crate::parser::ScopeTracker<'_>,
    seen: &mut std::collections::HashSet<(u32, String)>,
    state_flow_points: &mut Vec<StateFlowPoint>,
) {
    if node.kind() != "method_invocation" {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let method_name = node_text(name_node, source);
    let object_text = node
        .child_by_field_name("object")
        .map(|o| node_text(o, source))
        .unwrap_or("");
    let flow = if method_name == "setAuthentication" {
        java_security_context_flow(object_text)
    } else {
        java_request_attribute_flow(node, method_name, object_text, source)
    };
    let Some((flow_type, tag, type_name)) = flow else {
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
            type_name,
            file_path: file_path.to_string(),
            line_number: line,
            // A flow in `() -> request.setAttribute(…)` is the lambda's, as
            // the calls written there are.
            enclosing_function: scopes
                .enclosing_function_qualified(node)
                .unwrap_or_else(|| format!("{file_path}::<module>")),
            signals: crate::models::StateFlowSignals::typed_framework(),
        },
    );
}

/// The request / session methods that move state, with the flow each makes
/// and its dedup tag. Each names the state by its first argument.
const JAVA_REQUEST_STATE_METHODS: &[(&str, StateFlowType, &str)] = &[
    ("setAttribute", StateFlowType::Inject, "inject"),
    ("getAttribute", StateFlowType::Extract, "extract"),
    ("getHeader", StateFlowType::HeaderRead, "header_read"),
];

/// The flow of `request.setAttribute(key, …)`, `session.getAttribute(key)` or
/// `request.getHeader(key)`, named by the unquoted key. `None` for another
/// method, a receiver that is not a request or session, or no argument.
fn java_request_attribute_flow(
    node: tree_sitter::Node,
    method_name: &str,
    object_text: &str,
    source: &str,
) -> Option<(StateFlowType, &'static str, String)> {
    let (_, flow_type, tag) = JAVA_REQUEST_STATE_METHODS
        .iter()
        .find(|(name, _, _)| *name == method_name)?;
    if !object_is_request_or_session(object_text) {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let positional = positional_args(args);
    let first = positional.first()?;
    let type_name = strip_string_quotes(node_text(*first, source));
    Some((flow_type.clone(), tag, type_name))
}

/// The inject made by `SecurityContextHolder.getContext().setAuthentication(auth)`,
/// always named `Authentication`. `None` when the receiver is some other
/// object's `setAuthentication`.
fn java_security_context_flow(object_text: &str) -> Option<(StateFlowType, &'static str, String)> {
    if object_text.contains("SecurityContextHolder") || object_text.contains("getContext()") {
        Some((
            StateFlowType::Inject,
            "inject",
            "Authentication".to_string(),
        ))
    } else {
        None
    }
}

/// True when a receiver's text looks like a servlet request or session.
fn object_is_request_or_session(text: &str) -> bool {
    // Match typical identifiers: request, req, httpRequest, session, httpSession.
    let lower = text.to_ascii_lowercase();
    lower.contains("request") || lower.contains("session") || lower == "req"
}

/// The declared parameters of a Java method, in source order.
///
/// `extract_java_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_java_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(params_node) = func_node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut params: Vec<String> = Vec::new();
    let mut cur = params_node.walk();
    for child in params_node.children(&mut cur) {
        match child.kind() {
            "formal_parameter" | "spread_parameter" => {
                // `Object... rest` is a `spread_parameter`, and it has no
                // `name` field: the name sits one level down, inside a
                // `variable_declarator`. Reading only the direct children
                // finds nothing, and a method that returns its varargs
                // parameter is then reported as returning nothing.
                let mut inner = child.walk();
                let declared = child
                    .children(&mut inner)
                    .find(|c| c.kind() == "variable_declarator")
                    .and_then(|d| d.child_by_field_name("name"));
                let name = child.child_by_field_name("name").or(declared);
                params.push(
                    name.map(|n| node_text(n, source).to_string())
                        .unwrap_or_default(),
                );
            }
            _ => {}
        }
    }
    params
}

/// §M5 — Java: detect when a method returns one of its parameters.
///
/// Java grammar: `method_declaration` has a `parameters` field
/// (`formal_parameters`) containing `formal_parameter` children with a
/// `name` field. Walks `return_statement` nodes for `return <ident>;` and
/// returns the indices, into [`extract_java_parameters`], of every parameter
/// returned that way.
pub(crate) fn extract_java_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    let params = extract_java_parameters(func_node, source);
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
                "method_declaration" | "constructor_declaration" | "class_declaration"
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
                    "lambda_expression" | "method_declaration" | "constructor_declaration"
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

/// §M2 + §M3 + §M4 — Java method-body feature extraction.
///
/// One pruned walk of the body feeds three collectors, one per fact family:
/// control shape (loops, numeric comparisons, swallowed catches), calls
/// (recursion, `Pattern.compile` literals, argument flows) and use-def chains.
pub(crate) fn extract_java_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    let Some(body) = func_node.child_by_field_name("body") else {
        return BodyFeatures::default();
    };
    let mut features = BodyFeatures::default();
    let mut use_defs = JavaUseDefs::default();

    // Prune nested NAMED callables/types; lambdas stay attributed to the parent.
    crate::parser::walk_tree_pruned_with_parent(
        body,
        &|n| {
            matches!(
                n.kind(),
                "method_declaration" | "constructor_declaration" | "class_declaration"
            )
        },
        &mut |n, n_parent| {
            collect_java_control_shape(&mut features, n, source);
            collect_java_call_facts(&mut features, n, func_name, source);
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
        &extract_java_parameters(func_node, source),
    );

    features
}

/// Control-shape facts of one body node: a loop (count and span), a numeric
/// comparison, or a catch that swallows its exception.
fn collect_java_control_shape(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    match n.kind() {
        "for_statement" | "while_statement" | "do_statement" | "enhanced_for_statement" => {
            features.loop_count += 1;
            features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
        }
        "binary_expression" => {
            if is_java_numeric_comparison(n) {
                features.numeric_comparisons += 1;
            }
        }
        "catch_clause" if is_java_swallowed_catch(n, source) => {
            features.swallowed_exceptions += 1;
        }
        _ => {}
    }
}

/// True when a `binary_expression` compares a variable-like operand with a
/// numeric literal (`count > 10`), the shape of a hard-coded bound.
fn is_java_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        match child.kind() {
            "identifier" | "field_access" | "array_access" => has_ident = true,
            "decimal_integer_literal"
            | "hex_integer_literal"
            | "octal_integer_literal"
            | "binary_integer_literal"
            | "decimal_floating_point_literal" => has_num = true,
            ">" | "<" | ">=" | "<=" | "==" | "!=" => is_compare = true,
            _ => {}
        }
    }
    is_compare && has_ident && has_num
}

/// Call facts of one body node: a method invocation or an object creation.
fn collect_java_call_facts(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
) {
    match n.kind() {
        "method_invocation" => record_java_invocation(features, n, func_name, source),
        "object_creation_expression" => record_java_object_creation(features, n, source),
        _ => {}
    }
}

/// Record a `method_invocation`: recursion when it calls the function being
/// measured, a literal `Pattern.compile` pattern, and the flow of its arguments.
fn record_java_invocation(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
) {
    let callee_text = java_method_invocation_callee(n, source);
    let tail = callee_text.rsplit('.').next().unwrap_or(&callee_text);
    if tail == func_name {
        features.recursive = true;
    }
    let Some(args) = n.child_by_field_name("arguments") else {
        return;
    };
    // `Pattern.compile("…")` — the canonical Java regex API (was blind to
    // ReDoS on the JVM). Capture the literal pattern; a non-literal
    // (variable) pattern is intentionally skipped.
    if callee_text.ends_with("Pattern.compile") {
        if let Some(lit) = first_java_string_arg(args, source) {
            features.regex_literals.push(RegexLiteral {
                pattern: super::truncate_chars(&lit, 200),
                flags: String::new(),
                line: n.start_position().row as u32 + 1,
                origin: RegexOrigin::CompileCall,
            });
        }
    }
    let flow = extract_java_arg_flow(&callee_text, n, args, source);
    features.argument_flows.push(flow);
}

/// Record an `object_creation_expression` with arguments: the flow of its
/// arguments, as a call to `new <Type>`.
fn record_java_object_creation(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    let ctor = n
        .child_by_field_name("type")
        .map(|t| node_text(t, source).to_string())
        .unwrap_or_default();
    if ctor.is_empty() {
        return;
    }
    if let Some(args) = n.child_by_field_name("arguments") {
        let callee = format!("new {}", ctor);
        let flow = extract_java_arg_flow(&callee, n, args, source);
        features.argument_flows.push(flow);
    }
}

/// §M5 — the Java binding of [`crate::parser::contained_with_paths`].
fn java_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_java_contained_identifiers,
        java_dotted_path,
        &["field_access"],
    )
}

/// §M8 — Java dotted-path builder for `field_access` chains.
pub(crate) fn java_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent — a long field_access chain would otherwise recurse per
    // segment and overflow the worker stack.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" | "this" | "super" => {
                parts.push(node_text(cur, source));
                break;
            }
            "field_access" => {
                let field = cur.child_by_field_name("field")?;
                let fname = node_text(field, source);
                if !is_java_identifier(fname) {
                    return None;
                }
                parts.push(fname);
                cur = cur.child_by_field_name("object")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// First string-literal argument inside an `arguments` node (checking direct
/// children and one wrapper level), unquoted. `None` when the first regex arg is
/// not a literal — we only capture literal patterns.
fn first_java_string_arg(args: tree_sitter::Node, source: &str) -> Option<String> {
    let mut c = args.walk();
    for child in args.children(&mut c) {
        if child.kind() == "string_literal" {
            return Some(node_text(child, source).trim_matches('"').to_string());
        }
        let mut gc = child.walk();
        for g in child.children(&mut gc) {
            if g.kind() == "string_literal" {
                return Some(node_text(g, source).trim_matches('"').to_string());
            }
        }
    }
    None
}

/// Receiver-qualified callee text of a `method_invocation` (`obj.method`,
/// `a.b().c`), or just the method name for a bare call.
fn java_method_invocation_callee(n: tree_sitter::Node, source: &str) -> String {
    let name = n
        .child_by_field_name("name")
        .map(|nn| node_text(nn, source).to_string())
        .unwrap_or_default();
    match n.child_by_field_name("object") {
        Some(obj) => match the_type_a_cast_writes(obj, source) {
            Some(cast) => format!("{cast}.{name}"),
            None => format!("{}.{}", super::called_expression_text(obj, source), name),
        },
        None => name,
    }
}

/// `((com.lib.store.BookStore) o).all()` calls `all` on the type the cast
/// writes, which is where javac looks it up. Read as text, the receiver is
/// no name at all and the call came out as a bare `all`, which nothing
/// could place. The type, without its arguments: `Box` of `(Box<T>) o`.
fn the_type_a_cast_writes(receiver: tree_sitter::Node, source: &str) -> Option<String> {
    let mut inner = receiver;
    while inner.kind() == "parenthesized_expression" {
        inner = inner.named_child(0)?;
    }
    if inner.kind() != "cast_expression" {
        return None;
    }
    let written: String = node_text(inner.child_by_field_name("type")?, source)
        .split_whitespace()
        .collect();
    let head = written.split('<').next().unwrap_or(&written);
    (!head.is_empty()
        && head
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '$')))
    .then(|| head.to_string())
}

/// True when a `catch_clause` body is empty, or only prints the stack trace
/// (at most three lines mentioning `printStackTrace`).
fn is_java_swallowed_catch(catch: tree_sitter::Node, source: &str) -> bool {
    let block = match catch.child_by_field_name("body") {
        Some(b) => b,
        None => return false,
    };
    let text = node_text(block, source).trim();
    text == "{}" || text == "{ }" || (text.lines().count() <= 3 && text.contains("printStackTrace"))
}

/// True when `s` is a plain Java identifier: a letter, `_` or `$`, then
/// letters, digits, `_` or `$`.
fn is_java_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// What each positional argument of a call carries: the bare identifier when
/// the argument is one, and every identifier the argument expression reads.
fn extract_java_arg_flow(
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
        match child.kind() {
            "(" | ")" | "," => continue,
            "identifier" => {
                let name = node_text(child, source).to_string();
                if is_java_identifier(&name) {
                    positional.push(Some(name.clone()));
                    positional_contained.push(vec![name]);
                } else {
                    positional.push(None);
                    positional_contained.push(Vec::new());
                }
            }
            _ => {
                positional.push(None);
                let mut idents = collect_java_contained_identifiers(child, source);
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

/// Every variable-like identifier inside `node`, in walk order, leaving out
/// the names of invoked methods and the field segment of `a.b`.
fn collect_java_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            let pk = parent.kind();
            if pk == "method_invocation"
                && parent
                    .child_by_field_name("name")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
            if pk == "field_access"
                && parent
                    .child_by_field_name("field")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
        }
        let text = node_text(n, source).to_string();
        if is_java_identifier(&text) {
            out.push(text);
        }
    });
    out
}

/// The argument nodes of an `argument_list`, without parentheses, commas or
/// comments.
fn positional_args(args: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut out = Vec::new();
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        match child.kind() {
            "(" | ")" | "," | "comment" | "line_comment" | "block_comment" => continue,
            _ => out.push(child),
        }
    }
    out
}

/// A state key without its surrounding double quotes; anything unquoted comes
/// back trimmed.
fn strip_string_quotes(s: &str) -> String {
    let trimmed = s.trim();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.java", &mut es);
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
    fn two_nested_types_with_one_name_are_two_entities_and_their_edges_point_at_them() {
        // A nested type's identity is its OWNER plus its name. Drop the owner
        // and `Outer.Inner` and `Other.Inner` collapse into one entity: one of
        // the two disappears from the model, and every metric keyed on that
        // identity is the sum of two unrelated types.
        //
        // Inheritance extraction has always carried the scope, so the entity
        // had to carry it too — otherwise the edge names a source that is not
        // in the entity list, and the graph has an edge from nowhere.
        let src = "public class Outer {\n\
                   \x20   class Inner extends Base {}\n\
                   }\n\
                   class Other {\n\
                   \x20   class Inner {}\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.java", &mut entities);

        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();
        assert!(names.contains(&"A.java::Outer::Inner"), "{names:?}");
        assert!(names.contains(&"A.java::Other::Inner"), "{names:?}");
        assert_eq!(
            names.iter().filter(|n| n.ends_with("::Inner")).count(),
            2,
            "two owners, two types: {names:?}",
        );

        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "A.java", &mut deps);
        let edge = deps
            .iter()
            .find(|d| d.target == "Base")
            .unwrap_or_else(|| panic!("no edge to Base: {deps:?}"));
        assert_eq!(
            edge.source, "A.java::Outer::Inner",
            "the edge names the entity it comes from",
        );
        assert!(
            names.contains(&edge.source.as_str()),
            "every inheritance source is an emitted entity: {names:?}",
        );
    }

    #[test]
    fn a_record_is_a_scope_so_its_methods_are_keyed_under_it() {
        // A Java record holds methods like any other type. If it is not a
        // scope, its methods are keyed as if they sat at file level — where a
        // same-named method of another type already sits, so the two share one
        // key and one complexity number.
        let src = "public record Rec(int x) {\n\
                   \x20   int calc(int n) {\n\
                   \x20       if (n > 0) {\n\
                   \x20           return 1;\n\
                   \x20       }\n\
                   \x20       return 2;\n\
                   \x20   }\n\
                   }\n\
                   class Helper {\n\
                   \x20   int calc(int n) {\n\
                   \x20       return n;\n\
                   \x20   }\n\
                   }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "R.java", &mut entities);

        let names: Vec<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();
        assert!(names.contains(&"R.java::Rec::calc"), "{names:?}");
        assert!(names.contains(&"R.java::Helper::calc"), "{names:?}");

        // The complexity metric keys the same way, so the record's method and
        // the class's do not share a number.
        let by_name = crate::metrics::cyclomatic::compute_all_cyclomatic(
            &tree,
            src,
            "R.java",
            crate::parser::Language::Java,
        );
        assert_eq!(
            by_name.get("R.java::Rec::calc").copied(),
            Some(2),
            "the record's method branches once: {by_name:?}",
        );
        assert_eq!(
            by_name.get("R.java::Helper::calc").copied(),
            Some(1),
            "the class's method does not: {by_name:?}",
        );
    }

    #[test]
    fn java_a_field_write_and_one_local_read_in_anothers_initialiser() {
        // Two shapes the plain fixtures cannot reach.
        //
        // `this.user = req` writes a FIELD. The chain is keyed on the whole
        // path, because that is what a later read matches — recording `this`
        // or `user` alone invents a variable the code does not have.
        //
        // `int b = a;` READS `a`. The guard that skips a declared NAME must
        // not also skip what the declaration reads, or the ordinary way a
        // value moves inside a method is never recorded.
        let src = "public class A {\n    Object user;\n    Object other;\n    void f(Object req, int n) {\n        other = req;\n        this.user = req;\n        int a = n;\n        int b = a;\n        b = a;\n        sink(this.user);\n        sink(b);\n        sink(other);\n    }\n}\n";
        let bf = body_of(src, "f");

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
    fn java_a_body_records_a_swallow_a_construction_and_what_each_call_receives() {
        // One method, six things nothing was holding.
        let src = "public class A {\n    void f(int n, Rec r) {\n        int total = 0;\n        try { g(); } catch (Exception e) {}\n        Foo x = new Foo(n);\n        sink(r.field);\n        sink(g(n));\n        total = n;\n        sink(total);\n    }\n}\n";
        let bf = body_of(src, "f");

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
            flow(6, "sink").positional_contained,
            vec![vec!["r".to_string()]]
        );

        // A nested call contributes its ARGUMENTS, not its callee.
        assert_eq!(
            flow(7, "sink").positional_contained,
            vec![vec!["n".to_string()]]
        );
        assert_eq!(
            flow(7, "g").positional,
            vec![Some("n".to_string())],
            "and is a call itself"
        );

        // A call with NO arguments has empty lists, not a phantom position.
        assert_eq!(flow(4, "g").positional, Vec::<Option<String>>::new());
        assert_eq!(flow(4, "g").positional_contained, Vec::<Vec<String>>::new());
    }

    #[test]
    fn java_static_class_state_is_tracked_and_an_instance_field_is_not() {
        // A `static` field is state shared by every instance and reachable from
        // every method in the class — the widest path a value can take through
        // a Java type. These chains are what says where it is set and where it
        // is read.
        //
        // An INSTANCE field is not that: it belongs to one object, and
        // recording it here would put something scoped to an instance into
        // chains a consumer reads as class-wide.
        let src = "public class A {\n    static int limit = 10;\n    int inst = 5;\n    void f() {\n        limit = 1;\n        int x = limit;\n        Sink(x);\n    }\n}\n";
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
        let src = "public class A {\n    int inst = 5;\n    void f() { inst = 1; }\n}\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert!(
            chains.is_empty(),
            "an instance field is not class state: {chains:?}"
        );

        // Three shapes the simple fixture cannot separate, each one a guard
        // that would otherwise be free to disappear.
        let chains_of = |src: &str| {
            let tree = parse(src);
            let mut c = Vec::new();
            extract_module_chains(&tree, src, &mut c);
            c
        };

        // A QUALIFIED access `A.limit` is not counted here — the bare name on
        // the next line is. Counting both would report one write twice.
        let c = chains_of("public class A {\n    static int limit = 10;\n    void f() {\n        A.limit = 2;\n        int x = limit;\n    }\n}\n");
        assert_eq!(
            c[0].use_lines,
            vec![5],
            "the qualified access is not a second use: {c:?}"
        );

        // The declaration attributes itself to its FIRST line, so a name on
        // the next one differs from it — and the "same line as the definition"
        // check stops covering for the guard that skips a declared name.
        let c = chains_of("public class A {\n    static int\n        limit = 10;\n    void f() { int x = limit; }\n}\n");
        assert_eq!(
            c[0].def_line, 2,
            "attributed to the declaration's first line"
        );
        assert_eq!(
            c[0].use_lines,
            vec![4],
            "line 3 is the name being declared, not a read"
        );

        // A METHOD may share a static field's name in Java. Declaring it is
        // not a read of the field.
        let c = chains_of("public class A {\n    static int limit = 10;\n    void limit() {}\n    void f() { int x = limit; }\n}\n");
        assert_eq!(
            c[0].use_lines,
            vec![4],
            "the method's own name is not a read: {c:?}"
        );
    }

    #[test]
    fn java_an_identifier_may_start_with_a_letter_underscore_or_dollar() {
        // The gate every name passes before becoming a variable in the chains
        // and the flows. Java allows `$` — generated and inner-class names use
        // it — so refusing it drops real symbols; accepting punctuation makes
        // fragments into "variables".
        for ok in [
            "x",
            "_",
            "$",
            "_x",
            "$gen",
            "buf2",
            "MAX_LEN",
            "a1_b2",
            "Outer$Inner",
        ] {
            assert!(is_java_identifier(ok), "{ok:?} is a Java identifier");
        }
        for bad in ["", "2x", "1", "a-b", "a b", "a.b", "x;", "(x)", "-"] {
            assert!(!is_java_identifier(bad), "{bad:?} is not a Java identifier");
        }
    }

    #[test]
    fn java_a_quoted_string_gives_up_exactly_its_quotes() {
        // Route paths and annotation values arrive quoted. Keeping the quotes
        // makes every comparison against them fail; stripping a character from
        // something NOT quoted eats a real one.
        assert_eq!(strip_string_quotes("\"/health\""), "/health");
        assert_eq!(
            strip_string_quotes("  \"padded\"  "),
            "padded",
            "outer space first"
        );
        assert_eq!(strip_string_quotes("bare"), "bare");
        assert_eq!(strip_string_quotes("\"unbalanced"), "\"unbalanced");
        assert_eq!(strip_string_quotes("unbalanced\""), "unbalanced\"");
        // A LONE quote is one character, not a pair.
        assert_eq!(strip_string_quotes("\""), "\"");
        assert_eq!(strip_string_quotes(""), "");
        assert_eq!(
            strip_string_quotes("\"\""),
            "",
            "two quotes is a pair, and empty inside"
        );
    }

    #[test]
    fn java_a_catch_that_does_nothing_is_a_swallow_and_one_that_acts_is_not() {
        // A swallowed exception is a finding: the error is caught and the
        // program carries on as if nothing happened. Miss it and the finding
        // never appears; raise it on a real handler and every codebase looks
        // careless.
        let swallowed = [
            "public class A { void f() { try { g(); } catch (Exception e) {} } }",
            "public class A { void f() { try { g(); } catch (Exception e) { } } }",
            "public class A { void f() { try { g(); } catch (Exception e) { e.printStackTrace(); } } }",
        ];
        for src in swallowed {
            let bf = body_of(src, "f");
            assert_eq!(bf.swallowed_exceptions, 1, "swallowed: {src}");
        }

        // A handler that DOES something is not a swallow.
        let handled = body_of(
            "public class A { void f() { try { g(); } catch (Exception e) { report(e); } } }",
            "f",
        );
        assert_eq!(handled.swallowed_exceptions, 0, "a handler that acts");
    }

    #[test]
    fn java_visibility_follows_the_modifier_except_inside_an_interface() {
        // Visibility decides what an API surface reports. Java's twist: an
        // interface member with NO modifier is implicitly PUBLIC, while a
        // class or a method with none is package-private. Applying the class
        // rule to interface members hides an entire public API; applying the
        // interface rule everywhere publishes internals.
        let src = "public class A {\n\
                   \x20   private int a;\n\
                   \x20   protected int b;\n\
                   \x20   public int c;\n\
                   \x20   int d;\n\
                   \x20   private void hidden() {}\n\
                   \x20   public void shown() {}\n\
                   }\n\
                   interface I {\n\
                   \x20   void m();\n\
                   }\n\
                   enum E { RED, GREEN }\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.java", &mut es);
        let find = |n: &str| {
            es.iter()
                .find(|e| e.name == n)
                .unwrap_or_else(|| panic!("no {n}"))
        };

        assert_eq!(find("A").visibility, Visibility::Public, "declared public");
        assert_eq!(find("hidden").visibility, Visibility::Private);
        assert_eq!(find("shown").visibility, Visibility::Public);

        // `protected` is its own level: neither private nor public. Reading it
        // as public publishes a member only subclasses may touch; as private,
        // it hides a real part of the type's contract.
        let prot = "public class P {\n    protected void guarded() {}\n}\n";
        let t = parse(prot);
        let mut e2 = Vec::new();
        extract_entities(&t, prot, "P.java", &mut e2);
        assert_eq!(
            e2.iter()
                .find(|e| e.name == "guarded")
                .expect("guarded")
                .visibility,
            Visibility::Protected,
        );

        // An explicitly `private` INTERFACE member (legal since Java 9) is
        // private, not public. The interface default only applies when there
        // is no modifier at all — otherwise a private helper inside an
        // interface is published as part of its API.
        let privint = "interface J {\n    private void helper() {}\n    void api();\n}\n";
        let t = parse(privint);
        let mut e5 = Vec::new();
        extract_entities(&t, privint, "J.java", &mut e5);
        assert_eq!(
            e5.iter()
                .find(|e| e.name == "helper")
                .expect("helper")
                .visibility,
            Visibility::Private,
            "an explicit modifier beats the interface default",
        );
        assert_eq!(
            e5.iter().find(|e| e.name == "api").expect("api").visibility,
            Visibility::Public,
        );

        // Each entity kind carries the line it is declared on.
        assert_eq!(find("A").line_number, 1, "the class");
        assert_eq!(find("I").line_number, 9, "the interface");
        assert_eq!(find("E").line_number, 12, "the enum");

        // A RECORD is its own declaration kind, and every component is
        // implicitly public — accessor methods are generated for all of them,
        // so `pub_fields` equals `fields`. Emitting it as a plain class with
        // no public fields hides a record's entire surface.
        let rec = "public record R(int x, String name) {}\n";
        let t = parse(rec);
        let mut e4 = Vec::new();
        extract_entities(&t, rec, "R.java", &mut e4);
        let r = e4.iter().find(|e| e.name == "R").expect("the record");
        assert_eq!(r.line_number, 1);
        let fields = r
            .metadata
            .get("fields")
            .and_then(|v| v.as_array())
            .expect("fields");
        let pubs = r
            .metadata
            .get("pub_fields")
            .and_then(|v| v.as_array())
            .expect("pub_fields");
        assert_eq!(fields.len(), 2, "both components: {fields:?}");
        assert_eq!(pubs.len(), fields.len(), "every component is public");

        // No modifier: package-private on a type…
        assert_eq!(
            find("I").visibility,
            Visibility::Private,
            "an interface with no modifier"
        );
        assert_eq!(
            find("E").visibility,
            Visibility::Private,
            "an enum with no modifier"
        );
        // …but PUBLIC on an interface member.
        assert_eq!(
            find("m").visibility,
            Visibility::Public,
            "an interface member with no modifier is implicitly public",
        );

        // Fields are listed, and only the public ones are also `pub_fields` —
        // that pair is what an API surface is computed from.
        let a = find("A");
        assert_eq!(
            a.metadata
                .get("fields")
                .and_then(|v| v.as_array())
                .map(|x| x.len()),
            Some(4),
            "all four fields: {:?}",
            a.metadata,
        );
        let pubs = a
            .metadata
            .get("pub_fields")
            .and_then(|v| v.as_array())
            .expect("pub_fields");
        assert_eq!(pubs.len(), 1, "only `c` is public: {pubs:?}");
        assert_eq!(pubs[0].as_str(), Some("c"));

        assert_eq!(find("E").entity_type, EntityKind::Enum);
        assert!(find("E").metadata.contains_key("variants"));

        // A CLASS nested inside an interface is still a class: its members
        // follow the class rule, not the interface one. Walking up and
        // stopping at the first interface without noticing the class in
        // between publishes every package-private member of every helper class
        // declared inside an interface.
        let nested =
            "interface Outer {\n    class Inner {\n        void pkgPrivate() {}\n    }\n}\n";
        let t = parse(nested);
        let mut e3 = Vec::new();
        extract_entities(&t, nested, "O.java", &mut e3);
        assert_eq!(
            e3.iter()
                .find(|e| e.name == "pkgPrivate")
                .expect("pkgPrivate")
                .visibility,
            Visibility::Private,
            "a class member with no modifier is package-private, even inside an interface",
        );
    }

    #[test]
    fn java_a_method_body_yields_loops_bounds_recursion_and_local_chains() {
        // The five things a body is read for, in one method. Each fails
        // silently on its own: a loop nobody counted, a bound check nobody
        // saw, a recursion nobody reported, a local whose reads are lost, an
        // argument nobody can follow.
        let src = "public class A {\n\
                   \x20   private int limit = 10;\n\
                   \x20   public int run(int n) {\n\
                   \x20      int total = 0;\n\
                   \x20      for (int i = 0; i < n; i++) { total += i; }\n\
                   \x20      while (total < 5) { total++; }\n\
                   \x20      if (n > 100000) { return run(n - 1); }\n\
                   \x20      sink(total, n + 1);\n\
                   \x20      return total;\n\
                   \x20   }\n\
                   }\n";
        let bf = body_of(src, "run");

        assert_eq!(bf.loop_count, 2, "the `for` and the `while`");
        assert_eq!(
            bf.loop_spans
                .iter()
                .map(|s| (s.start_line, s.end_line))
                .collect::<Vec<_>>(),
            vec![(5, 5), (6, 6)],
            "each loop spanned where it is written",
        );

        // `total < 5` and `n > 100000` are name-against-number checks;
        // `i < n` compares two names and is not one.
        assert_eq!(bf.numeric_comparisons, 2);

        assert!(bf.recursive, "`run` calls itself");

        // Locals: declared once, read afterwards. The assignment target is a
        // write, not a read.
        assert_eq!(
            uses_of(&bf, "total"),
            Some(vec![6, 8, 9]),
            "condition, argument, return"
        );
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "total")
                .map(|c| c.def_line),
            Some(4),
        );

        // Argument flow, per position. Losing an entry shifts every later
        // argument onto the wrong parameter.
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
            "`n + 1` is not one variable, but `n` flows into it",
        );

        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "A.java", &mut es);
        let a = es.iter().find(|e| e.name == "A").expect("the class");
        let run = es.iter().find(|e| e.name == "run").expect("the method");
        assert_eq!(a.line_number, 1);
        assert_eq!(run.line_number, 3, "the method, not the class above it");
        assert_eq!(run.visibility, Visibility::Public);
    }

    #[test]
    fn java_class_inheritance_emitted_as_extends() {
        let src = "class Base {} class Sub extends Base implements Runnable {}";
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_inheritance(&tree, src, "M.java", &mut deps);
        let targets: Vec<&str> = deps
            .iter()
            .filter(|d| {
                matches!(d.dep_type, DependencyType::Extends) && d.source.ends_with("::Sub")
            })
            .map(|d| d.target.as_str())
            .collect();
        assert!(targets.contains(&"Base"), "extends Base, got {targets:?}");
        assert!(
            targets.contains(&"Runnable"),
            "implements Runnable, got {targets:?}"
        );
    }

    #[test]
    fn java_pattern_compile_regex_captured() {
        let src = "class C { void f() { Pattern.compile(\"^[a-z]+$\"); } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "C.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert_eq!(
            bf.regex_literals.len(),
            1,
            "Pattern.compile literal must be captured"
        );
        assert!(bf.regex_literals[0].pattern.contains("[a-z]"));
        assert_eq!(bf.regex_literals[0].origin, RegexOrigin::CompileCall);
    }

    #[test]
    fn java_body_features_loop_spans_parallel_with_count() {
        let src = "public class R {\n    public int countAll(java.util.List<Integer> xs) {\n        int sum = 0;\n        for (int x : xs) {\n            sum += x;\n        }\n        while (sum < 100) {\n            sum++;\n        }\n        return sum;\n    }\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "R.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "countAll").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        assert_eq!(bf.loop_count, 2);
        assert_eq!(bf.loop_spans.len(), 2);
        // `for (int x : xs) {` at line 4, `}` at line 6.
        assert_eq!(bf.loop_spans[0].start_line, 4);
        assert_eq!(bf.loop_spans[0].end_line, 6);
        assert!(!bf.is_async, "Java has no native async");
    }

    #[test]
    fn java_m8_this_field_tracked() {
        let src =
            "public class H { public void set(String req) { this.user = req; log(this.user); } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "H.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "set").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "this.user")
            .expect("this.user tracked");
        assert_eq!(chain.def_line, 1);
        assert_eq!(chain.use_lines, vec![1]);
    }

    #[test]
    fn java_m5_returns_arg_bare_identifier() {
        let src = "public class A { public String id(String x) { return x; } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn java_m5_returns_arg_second_param() {
        let src = "public class A { public int pick(int a, int b) { return b; } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(f.returns_args, vec![1]);
    }

    #[test]
    fn java_m5_returns_both_alternate_params() {
        let src = "public class A { public int pick(int a, int b) { if (a > 0) { return b; } return a; } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(
            f.returns_args,
            vec![0, 1],
            "both directly-returned params recorded, sorted"
        );
    }

    #[test]
    fn java_m5_no_returns_arg_when_transformed() {
        let src = "public class A { public String up(String x) { return x.toUpperCase(); } }";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "A.java", &mut entities);
        let f = entities.iter().find(|e| e.name == "up").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn java_extract_entities_class_and_method() {
        let src = r#"
public class Greeter {
    public String hello(String name) { return "hi"; }
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Greeter.java", &mut entities);
        assert!(entities.iter().any(|e| e.name == "Greeter"));
        assert!(entities.iter().any(|e| e.name == "hello"));
    }

    #[test]
    fn java_class_named_fields_in_metadata() {
        // Class fields (incl. a multi-declarator line) and interface constants
        // must land in `metadata["fields"]`.
        let src = r#"
public class Account {
    private long id;
    private String owner, label;
}
public interface Limits {
    int MAX = 10;
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Account.java", &mut entities);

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
        assert_eq!(fields, vec!["id", "owner", "label"]);

        let lim = entities.iter().find(|e| e.name == "Limits").unwrap();
        let lim_fields: Vec<&str> = lim
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(lim_fields, vec!["MAX"]);
    }

    #[test]
    fn java_enum_variants_in_metadata() {
        // Plain constants → "unit"; a constant with constructor args → "struct".
        let src = r#"
public enum Planet {
    EARTH,
    MARS,
    NAMED(5.97);
    Planet() {}
    Planet(double mass) {}
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Planet.java", &mut entities);
        let e = entities.iter().find(|e| e.name == "Planet").unwrap();
        assert_eq!(e.entity_type, EntityKind::Enum);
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
        assert_eq!(by_name.get("EARTH"), Some(&"unit"));
        assert_eq!(by_name.get("MARS"), Some(&"unit"));
        assert_eq!(by_name.get("NAMED"), Some(&"struct"));
    }

    #[test]
    fn java_record_components_in_metadata() {
        let src = "public record Point(int x, int y) {}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Point.java", &mut entities);
        let e = entities.iter().find(|e| e.name == "Point").unwrap();
        assert_eq!(e.entity_type, EntityKind::Class);
        let fields: Vec<&str> = e
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["x", "y"]);
    }

    #[test]
    fn java_extract_imports() {
        let src = r#"
import java.util.List;
import java.util.Map;

public class X {}
"#;
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_imports(&tree, src, "X.java", &mut deps);
        assert!(deps.iter().any(|d| d.target == "java.util.List"));
        assert!(deps.iter().any(|d| d.target == "java.util.Map"));
    }

    #[test]
    fn java_a_bare_call_is_not_a_read_of_a_variable_of_the_same_name() {
        // Java keeps methods and variables in separate namespaces: `helper()`
        // is a call, and a field or local called `helper` is a different
        // thing. Counting the call as a read puts a line in the chain where
        // nothing reads the variable — and a chain that points at the wrong
        // line is worse than one that points nowhere.
        //
        // The other half: a nested declaration's NAME is a declaration, not a
        // use, even when a local of the same name is in scope.
        let src = "public class R {\n\
                   \x20   static int helper = 1;\n\
                   \x20   void f(int x) {\n\
                   \x20       int local = x;\n\
                   \x20       class Inner { void local() {} }\n\
                   \x20       sink(local);\n\
                   \x20       local();\n\
                   \x20   }\n\
                   \x20   void g() {\n\
                   \x20       helper();\n\
                   \x20   }\n\
                   }\n";

        let bf = body_of(src, "f");
        assert_eq!(
            uses_of(&bf, "local"),
            Some(vec![6]),
            "line 5 declares a method of that name, line 7 calls one: {:?}",
            bf.use_def_chains,
        );

        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let c = chains
            .iter()
            .find(|c| c.variable == "helper")
            .expect("the static field");
        assert_eq!(c.def_line, 2);
        assert!(
            c.use_lines.is_empty(),
            "`helper()` calls a method: {chains:?}"
        );
    }

    #[test]
    fn java_a_static_field_chain_stops_where_a_method_redeclares_the_name() {
        // §M7 tracks CLASS-level static fields. A method that declares its own
        // `LIMIT` — as a parameter or as a local — is talking about its own
        // variable. Counting those lines says the static field is read from
        // two methods that in fact never touch it, and that invented coupling
        // is exactly what a reader of the chain acts on.
        let src = "public class R {\n\
                   \x20   static int LIMIT = 3;\n\
                   \x20   int shadowedByParam(int LIMIT) {\n\
                   \x20       return LIMIT + 1;\n\
                   \x20   }\n\
                   \x20   int shadowedByLocal() {\n\
                   \x20       int LIMIT = 9;\n\
                   \x20       return LIMIT;\n\
                   \x20   }\n\
                   \x20   int readsTheField(int unrelated) {\n\
                   \x20       return LIMIT + unrelated;\n\
                   \x20   }\n\
                   }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let c = chains
            .iter()
            .find(|c| c.variable == "LIMIT")
            .expect("the static field");
        assert_eq!(c.def_line, 2);
        assert_eq!(
            c.use_lines,
            vec![11],
            "only the method that does NOT redeclare it reads it — having SOME \
             parameter is not redeclaring THIS name: {chains:?}",
        );

        // A `catch` parameter and a for-each variable are declarations too.
        let more = "public class C {\n\
                    \x20   static int LIMIT = 3;\n\
                    \x20   void caught() {\n\
                    \x20       try { io(); } catch (Exception LIMIT) { log(LIMIT); }\n\
                    \x20   }\n\
                    \x20   void looped(int[] xs) {\n\
                    \x20       for (int LIMIT : xs) { log(LIMIT); }\n\
                    \x20   }\n\
                    }\n";
        let t = parse(more);
        let mut c2 = Vec::new();
        extract_module_chains(&t, more, &mut c2);
        let f = c2
            .iter()
            .find(|c| c.variable == "LIMIT")
            .expect("the static field");
        assert!(
            f.use_lines.is_empty(),
            "neither method touches the static field: {c2:?}",
        );
    }

    #[test]
    fn java_returns_arg_covers_a_varargs_parameter_and_ignores_a_lambdas_return() {
        // `Object... rest` is a different grammar node from a plain parameter
        // and its name sits one level deeper. Missing it means a method that
        // hands its varargs straight back is reported as returning nothing —
        // the pass-through §M5 exists to find.
        let vararg = "class Z {\n    Object r(String head, Object... rest) {\n        return rest;\n    }\n}\n";
        let t = parse(vararg);
        let mut es = Vec::new();
        extract_entities(&t, vararg, "Z.java", &mut es);
        assert_eq!(
            es.iter().find(|e| e.name == "r").expect("r").returns_args,
            vec![1],
            "the second parameter, the varargs one",
        );

        // A `return` inside a LAMBDA returns from the lambda, not from the
        // method. Attributing it to the method reports a pass-through that
        // does not exist.
        let lam = "class L {\n\
                   \x20   String keep(String s, String t) {\n\
                   \x20       java.util.function.Supplier<String> g = () -> { return t; };\n\
                   \x20       g.get();\n\
                   \x20       return s;\n\
                   \x20   }\n\
                   }\n";
        let t = parse(lam);
        let mut e2 = Vec::new();
        extract_entities(&t, lam, "L.java", &mut e2);
        assert_eq!(
            e2.iter()
                .find(|e| e.name == "keep")
                .expect("keep")
                .returns_args,
            vec![0],
            "the method returns `s`; the lambda's `return t` is the lambda's",
        );
    }

    #[test]
    fn java_a_call_a_regex_and_an_argument_each_report_their_own_line_and_names() {
        // Four things a reader follows back into the code, all of which were
        // free to be wrong: the line of a call edge, the line of a captured
        // regex, whether a method calls ITSELF, and which variables an
        // argument expression touches.
        let src = "package p;\n\
                   \x20\n\
                   public class R {\n\
                   \x20   void keep(String user) {\n\
                   \x20       sink(user.getName());\n\
                   \x20       helper(user);\n\
                   \x20       java.util.regex.Pattern.compile(PRE + \"\\\\d+\");\n\
                   \x20   }\n\
                   \x20   void helper(String n) {}\n\
                   }\n";
        let tree = parse(src);

        let mut edges = Vec::new();
        extract_calls(&tree, src, "R.java", &mut edges);
        let helper = edges
            .iter()
            .find(|e| e.callee == "helper")
            .expect("the helper call");
        assert_eq!(helper.line_number, 6, "the line the call is on: {edges:?}");
        assert_eq!(helper.caller, "R.java::R::keep");

        let bf = body_of(src, "keep");

        // `keep` calls `sink`, `helper` and `Pattern.compile` — and none of
        // them is `keep`. Reporting recursion here would flag every method
        // that calls anything.
        assert!(!bf.recursive, "keep calls three other methods, not itself");

        // The regex line sends a reader to the compile call.
        assert_eq!(bf.regex_literals.len(), 1, "{:?}", bf.regex_literals);
        assert_eq!(bf.regex_literals[0].line, 7);
        assert_eq!(
            bf.regex_literals[0].pattern, "\\\\d+",
            "the literal, not the variable next to it",
        );

        // `sink(user.getName())` reads `user`. The method NAME is not a
        // variable, but the receiver is — dropping it loses the one name that
        // says where the argument came from.
        let sink = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "sink")
            .expect("sink");
        assert_eq!(sink.line, 5);
        assert_eq!(sink.positional_contained, vec![vec!["user".to_string()]]);
        assert_eq!(
            sink.positional,
            vec![None],
            "not a bare identifier: it is a call"
        );
    }

    #[test]
    fn java_a_field_read_on_the_right_of_an_assignment_is_a_use() {
        // `this.a = this.b;` does two things at once. The left side is a
        // WRITE and must not be counted as a read of itself; the right side is
        // a read and must be. Treating the whole statement as a write loses
        // every field-to-field copy — the shape data actually moves in.
        let src = "public class A {\n\
                   \x20   Object a;\n\
                   \x20   Object b;\n\
                   \x20   void f(Object src) {\n\
                   \x20       this.b = src;\n\
                   \x20       this.a = this.b;\n\
                   \x20   }\n\
                   }\n";
        let bf = body_of(src, "f");
        assert_eq!(
            uses_of(&bf, "this.b"),
            Some(vec![6]),
            "written on 5, read on 6: {:?}",
            bf.use_def_chains,
        );
        assert_eq!(uses_of(&bf, "this.a"), Some(vec![]), "written, never read");
    }

    #[test]
    fn java_state_flow_needs_the_right_receiver_and_reports_the_right_line() {
        // A state-flow point says "here, request-scoped state was written or
        // read". The method NAME alone does not say that: plenty of objects
        // have a `setAttribute` / `getAttribute` / `getHeader`. Accepting any
        // receiver floods the report with points that are not request state,
        // and a flooded report is one nobody reads.
        //
        // `req` is the other half: it matches EXACTLY, not as a prefix of
        // something longer, so the common parameter name still works.
        let src = "public class S {\n\
                   \x20   void handle(HttpServletRequest req, Cache cache) {\n\
                   \x20       cache.setAttribute(\"NotAFlow\", v);\n\
                   \x20       cache.getAttribute(\"NotAFlow\");\n\
                   \x20       cache.getHeader(\"NotAFlow\");\n\
                   \x20       req.setAttribute(\"User\", u);\n\
                   \x20       req.getHeader(\"X-Real\");\n\
                   \x20       SecurityContextHolder.setAuthentication(auth);\n\
                   \x20   }\n\
                   }\n";
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "S.java", &mut sfps);

        let seen: Vec<(String, u32)> = sfps
            .iter()
            .map(|p| (p.type_name.clone(), p.line_number))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("User".to_string(), 6),
                ("X-Real".to_string(), 7),
                ("Authentication".to_string(), 8),
            ],
            "only the three request-scoped calls, each on its own line: {sfps:?}",
        );

        // The line is what sends a reader to the code. Off by one and it points
        // at the line above.
        assert!(
            !sfps.iter().any(|p| p.type_name == "NotAFlow"),
            "`cache` is not request state: {sfps:?}",
        );

        // `SecurityContextHolder.setAuthentication(auth)` — the direct form,
        // without `getContext()` in between — is still an injection. Requiring
        // both spellings at once means neither real form is reported.
        let auth = sfps
            .iter()
            .find(|p| p.type_name == "Authentication")
            .expect("the auth inject");
        assert!(matches!(auth.flow_type, StateFlowType::Inject));
        assert_eq!(auth.enclosing_function, "S.java::S::handle");
    }

    #[test]
    fn java_state_flow_request_set_attribute_inject() {
        let src = r#"
public class Filter {
    public void doFilter(HttpServletRequest request) {
        request.setAttribute("tenant", "acme");
    }
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "Filter.java", &mut sfps);
        let injects: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Inject))
            .collect();
        assert_eq!(injects.len(), 1, "{:?}", sfps);
        assert_eq!(injects[0].type_name, "tenant");
    }

    #[test]
    fn java_state_flow_request_get_attribute_extract() {
        let src = r#"
public class Handler {
    public Object handle(HttpServletRequest request) {
        return request.getAttribute("tenant");
    }
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "Handler.java", &mut sfps);
        let extracts: Vec<_> = sfps
            .iter()
            .filter(|p| matches!(p.flow_type, StateFlowType::Extract))
            .collect();
        assert_eq!(extracts.len(), 1, "{:?}", sfps);
        assert_eq!(extracts[0].type_name, "tenant");
    }

    #[test]
    fn java_state_flow_header_read_and_security_context() {
        let src = r#"
public class AuthFilter {
    public void doFilter(HttpServletRequest request) {
        String tenant = request.getHeader("X-Tenant-Id");
        SecurityContextHolder.getContext().setAuthentication(auth);
    }
}
"#;
        let tree = parse(src);
        let mut sfps = Vec::new();
        extract_state_flow(&tree, src, "AuthFilter.java", &mut sfps);
        assert!(
            sfps.iter()
                .any(|p| matches!(p.flow_type, StateFlowType::HeaderRead)
                    && p.type_name == "X-Tenant-Id"),
            "header read missing: {:?}",
            sfps
        );
        assert!(
            sfps.iter()
                .any(|p| matches!(p.flow_type, StateFlowType::Inject)
                    && p.type_name == "Authentication"),
            "auth inject missing: {:?}",
            sfps
        );
    }

    #[test]
    fn java_extract_calls() {
        let src = r#"
public class X {
    public void run() {
        System.out.println("hi");
    }
}
"#;
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "X.java", &mut calls);
        // Receiver-qualified: the receiver (`System.out`) is evidence the call
        // is NOT on a local `println`.
        assert!(calls.iter().any(|c| c.callee == "System.out.println"));
    }

    #[test]
    fn java_calls_keep_receiver_and_bare_calls_stay_bare() {
        let src = r#"
public class Svc {
    private Client client;
    public void run() {}
    public void handle() {
        client.run();
        run();
        this.run();
        helper.execute().run();
    }
}
"#;
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "Svc.java", &mut calls);
        let callees: Vec<&str> = calls.iter().map(|c| c.callee.as_str()).collect();
        // Member call keeps its receiver — `client.run` must NOT collapse to
        // the bare `run` that would bind to the local method.
        assert!(callees.contains(&"client.run"), "{callees:?}");
        // A bare call stays bare.
        assert!(callees.contains(&"run"), "{callees:?}");
        // `this.` receiver is preserved (resolution treats it as self).
        assert!(callees.contains(&"this.run"), "{callees:?}");
        // Chained call keeps the full receiver expression as evidence.
        assert!(callees.contains(&"helper.execute().run"), "{callees:?}");
        assert!(callees.contains(&"helper.execute"), "{callees:?}");
    }

    #[test]
    fn java_visibility_and_pub_fields() {
        // Real (not hardcoded) visibility: a `private` method reports
        // `Private`, a `public` one `Public`, and a method with no access
        // modifier (package-private) also `Private`. `pub_fields` must INCLUDE
        // the public field and EXCLUDE the private one, while `fields` keeps
        // BOTH (its contract is unchanged).
        let src = r#"
public class Bank {
    public String owner;
    private long secret;
    private void audit() {}
    public void deposit() {}
    void internalOnly() {}
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Bank.java", &mut entities);

        let audit = entities.iter().find(|e| e.name == "audit").unwrap();
        assert_eq!(audit.visibility, Visibility::Private);
        let deposit = entities.iter().find(|e| e.name == "deposit").unwrap();
        assert_eq!(deposit.visibility, Visibility::Public);
        // Package-private default maps to Private (enum has no Package).
        let internal = entities.iter().find(|e| e.name == "internalOnly").unwrap();
        assert_eq!(internal.visibility, Visibility::Private);

        let bank = entities.iter().find(|e| e.name == "Bank").unwrap();
        let pub_fields: Vec<&str> = bank
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pub_fields, vec!["owner"]);

        // `fields` is unchanged: it still lists every declared field.
        let fields: Vec<&str> = bank
            .metadata
            .get("fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["owner", "secret"]);
    }

    #[test]
    fn java_interface_members_are_public_by_default() {
        // Interface methods/constants carry no access modifier but are
        // implicitly public — the security invariant must not downgrade them.
        let src = r#"
public interface Repo {
    int MAX = 10;
    void save(String id);
}
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "Repo.java", &mut entities);

        let save = entities.iter().find(|e| e.name == "save").unwrap();
        assert_eq!(save.visibility, Visibility::Public);

        let repo = entities.iter().find(|e| e.name == "Repo").unwrap();
        let pub_fields: Vec<&str> = repo
            .metadata
            .get("pub_fields")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(pub_fields, vec!["MAX"]);
    }
}
