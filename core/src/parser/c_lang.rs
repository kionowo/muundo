//! C-specific tree-sitter extraction.
//!
//! Minimal extractor mirroring `javascript.rs`. Extracts function definitions,
//! struct declarations, #include directives, and call_expression edges.
//! State-flow / FFI extraction is out of scope for this tranche.

use super::{node_text, qualified_name, walk_tree};
use crate::models::{
    ArgumentFlow, BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity,
    EntityKind, LoopSpan, RegexLiteral, RegexOrigin, UseDefChain, Visibility,
};
use crate::parser::parents::Up;

/// Recursively unwrap a function_declarator's nested declarators to find the
/// innermost identifier / field_identifier naming the function.
fn extract_declarator_name<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    // Iterative unwrap — deeply-nested declarators (`int ****…x`, arrays of
    // pointers) would otherwise recurse per level and overflow the worker stack.
    let mut cur = node;
    loop {
        let kind = cur.kind();
        if kind == "identifier" || kind == "field_identifier" || kind == "type_identifier" {
            return Some(cur);
        }
        if let Some(inner) = cur.child_by_field_name("declarator") {
            cur = inner;
            continue;
        }
        // qualified_identifier: name field holds the unqualified identifier.
        if kind == "qualified_identifier" {
            if let Some(n) = cur.child_by_field_name("name") {
                cur = n;
                continue;
            }
        }
        return None;
    }
}

/// The node naming a C function definition: the innermost identifier of its
/// declarator chain, or `None` when the definition has no declarator.
fn function_name<'a>(func_def: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let declarator = func_def.child_by_field_name("declarator")?;
    if let Some(name) = extract_declarator_name(declarator) {
        return Some(name);
    }
    macro_swallowed_function_name(func_def, declarator)
}

/// The name of a function whose signature carries a MACRO between its return
/// type and its name — `int CJSON_CDECL main(void)`, `void EXPORT f(int)`.
///
/// C cannot tell that apart from a declaration followed by a call, so the
/// grammar splits it: `int CJSON_CDECL` becomes a `declaration` and what
/// remains is a `function_definition` whose `type` field holds the NAME and
/// whose declarator is a bare `(void)`. The ordinary declarator walk finds no
/// identifier there, so the whole function used to vanish — with its body's
/// calls re-attributed to file scope. cJSON's `main` was exactly that.
///
/// `void WINAPI cb(int)` and `static FORCE_INLINE int helper(void)` parse
/// normally and never reach here; only the `TYPE MACRO name(...)` shape does.
fn macro_swallowed_function_name<'a>(
    func_def: tree_sitter::Node<'a>,
    declarator: tree_sitter::Node<'a>,
) -> Option<tree_sitter::Node<'a>> {
    if declarator.kind() != "parenthesized_declarator" {
        return None;
    }
    let ty = func_def.child_by_field_name("type")?;
    (ty.kind() == "type_identifier").then_some(ty)
}

/// A declarator's name, following parentheses as well as the `declarator`
/// chain — which is what a FUNCTION POINTER is written with.
///
/// `void (*cb)(int)` nests the name inside a `parenthesized_declarator`, a node
/// with no `declarator` field, so the ordinary walk stops there and the
/// parameter came out nameless. muundo recorded `via_pointer`'s parameters as
/// `[""]`, and the one name it needed to tell a pointer call from a call that
/// left the tree was the one it threw away.
///
/// Deliberately NOT folded into [`extract_declarator_name`]: on a
/// `function_definition` whose grammar swallowed a macro, the declarator is a
/// bare `(void)` and following it would name the function `void`.
fn declarator_name_through_parens<'a>(
    node: tree_sitter::Node<'a>,
) -> Option<tree_sitter::Node<'a>> {
    let mut cur = node;
    loop {
        cur = match cur.kind() {
            "identifier" | "field_identifier" | "type_identifier" => return Some(cur),
            // The one step `extract_declarator_name` does not take.
            "parenthesized_declarator" => cur.named_child(0)?,
            _ => cur.child_by_field_name("declarator")?,
        };
    }
}

/// The name a declaration binds as a VARIABLE, or `None` for a prototype.
///
/// `void (*cb)(int);` binds a variable holding a function; `memcpy(d, s, n);`
/// is read by the grammar as an implicit-`int` function DECLARATION, and its
/// declarator carries the name `memcpy`. Binding that one made every libc call
/// in sds.c look like a call through a local. The shapes differ exactly here: a
/// prototype's `function_declarator` holds the identifier directly, a function
/// pointer's holds a parenthesised declarator.
fn declared_variable_name<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let mut cur = node;
    loop {
        if cur.kind() == "function_declarator"
            && cur.child_by_field_name("declarator")?.kind() == "identifier"
        {
            return None;
        }
        cur = match cur.kind() {
            "identifier" | "field_identifier" | "type_identifier" => return Some(cur),
            "parenthesized_declarator" => cur.named_child(0)?,
            _ => cur.child_by_field_name("declarator")?,
        };
    }
}

/// Every name a function binds ITSELF: its parameters and its local
/// declarations, per function of one file.
///
/// `cb(1)` and `free(p)` are written identically. The first is a call through
/// a pointer nobody can follow; the second is a call that left the tree. The
/// difference is whether the caller binds the name — a lexical question, and
/// the only thing needed to stop answering `undetermined` to both.
pub(crate) fn local_call_bindings(
    root: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let mut bound = std::collections::HashMap::new();
    walk_tree(root, &mut |node| {
        if node.kind() != "function_definition" {
            return;
        }
        let Some(name_node) = function_name(node) else {
            return;
        };
        let qname = qualified_name(file_path, None, node_text(name_node, source));
        let mut names: std::collections::HashSet<String> =
            extract_c_family_parameters(node, source)
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect();
        collect_declared_names(node, source, &mut names);
        bound.insert(qname, names);
    });
    bound
}

/// Add every name the declarations inside `func` bind.
fn collect_declared_names(
    func: tree_sitter::Node,
    source: &str,
    names: &mut std::collections::HashSet<String>,
) {
    walk_tree(func, &mut |inner| {
        if inner.kind() != "declaration" {
            return;
        }
        // ONLY the `declarator` children. A declaration's TYPE is a name too,
        // and taking it bound `memcpy` in sds.c — where tree-sitter reads
        // `memcpy(d, s, n);` as a declaration of type `memcpy`, C's oldest
        // ambiguity. Every libc call in that file then looked like a call
        // through a local, and stayed `undetermined`.
        let mut cursor = inner.walk();
        if !cursor.goto_first_child() {
            return;
        }
        loop {
            if cursor.field_name() == Some("declarator") {
                if let Some(id) = declared_variable_name(cursor.node()) {
                    names.insert(node_text(id, source).to_string());
                }
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    });
}

/// The qualified name of the function a node sits inside, used as the caller
/// of a call edge. `None` at file scope.
fn find_enclosing_c_function(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> Option<String> {
    let mut current = node.up();
    while let Some(parent) = current {
        if parent.kind() == "function_definition" {
            if let Some(name_node) = function_name(parent) {
                let name = node_text(name_node, source);
                return Some(qualified_name(file_path, None, name));
            }
        }
        current = parent.up();
    }
    None
}

/// Enumerator names for an `enum_specifier`, as JSON objects
/// `{ "name": "...", "arity": "unit" }` (C enumerators are always unit).
/// Stored in `metadata["variants"]` so a consumer gets the full variant set
/// STRUCTURALLY — never re-parsing a possibly-truncated `source_snippet`.
fn c_enum_variants(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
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

/// Field names for a `struct_specifier` / `union_specifier`, as JSON strings.
/// A `field_declaration` may carry multiple declarators (`int a, b;`); each
/// declared `field_identifier` is collected. Stored in `metadata["fields"]`.
fn c_struct_fields(node: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    // The body is the `field_declaration_list`.
    let Some(body) = node.child_by_field_name("body") else {
        return out;
    };
    let mut cur = body.walk();
    for child in body.named_children(&mut cur) {
        if child.kind() == "field_declaration" {
            push_c_field_declarators(child, source, &mut out);
        }
    }
    out
}

/// Push the name of every `declarator` of one `field_declaration` that names a
/// data field (`int a, b;` gives two).
fn push_c_field_declarators(
    declaration: tree_sitter::Node,
    source: &str,
    out: &mut Vec<serde_json::Value>,
) {
    let mut tc = declaration.walk();
    if !tc.goto_first_child() {
        return;
    }
    loop {
        if tc.field_name() == Some("declarator") {
            if let Some(nn) = extract_declarator_name(tc.node()) {
                if nn.kind() == "field_identifier" {
                    out.push(serde_json::Value::String(node_text(nn, source).to_string()));
                }
            }
        }
        if !tc.goto_next_sibling() {
            break;
        }
    }
}

/// Every function, struct, union and enum defined in a C file.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        entity_node(node, source, file_path, entities);
    });
}

/// True when a C/C++ `function_definition` carries the `static` storage
/// class — INTERNAL linkage: the symbol is invisible to other translation
/// units, so cross-file call resolution must never bind to it. Recorded in
/// the entity metadata as `linkage: "internal"`.
pub(crate) fn c_family_is_static(node: tree_sitter::Node, source: &str) -> bool {
    let mut cur = node.walk();
    let has_static = node
        .children(&mut cur)
        .any(|c| c.kind() == "storage_class_specifier" && node_text(c, source).trim() == "static");
    if !has_static {
        return false;
    }
    // `static` means INTERNAL LINKAGE only for a FREE function. On a C++
    // MEMBER function (`static` inside a class/struct/union body) it means
    // "no `this`" and the function keeps EXTERNAL linkage — so it is still
    // visible cross-file and must NOT be flagged internal. Detect membership
    // by a lexical class/struct/union ancestor; C has no member functions, so
    // this never fires there.
    let mut ancestor = node.up();
    while let Some(a) = ancestor {
        match a.kind() {
            "class_specifier" | "struct_specifier" | "union_specifier" => return false,
            _ => {}
        }
        ancestor = a.up();
    }
    true
}

/// Per-node visitor behind the focused extractor — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    match node.kind() {
        "function_definition" => push_c_function_entity(node, source, file_path, entities),
        "struct_specifier" | "union_specifier" | "enum_specifier" => {
            push_c_type_entity(node, source, file_path, entities)
        }
        _ => {}
    }
}

/// Push the entity for a named `function_definition`, with its body features,
/// parameters, returned parameters and `static` linkage.
fn push_c_function_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let Some(name_node) = function_name(node) else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let qname = qualified_name(file_path, None, &name);
    let body_features = Some(extract_c_body_features(node, &name, source));
    let returns_args = extract_c_family_returns_args(node, source);
    let mut metadata: std::collections::BTreeMap<String, serde_json::Value> = Default::default();
    if c_family_is_static(node, source) {
        metadata.insert(
            "linkage".to_string(),
            serde_json::Value::String("internal".to_string()),
        );
    }
    entities.push(Entity {
        name,
        qualified_name: qname,
        entity_type: EntityKind::Function,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: metadata.into(),
        body_features,
        entry_point: None,
        parameters: extract_c_family_parameters(node, source),
        returns_args,
    });
}

/// Push the entity for a struct, union or enum DEFINITION, with its fields or
/// enumerators in the metadata.
fn push_c_type_entity(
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
    let qname = qualified_name(file_path, None, &name);
    let entity_type = match node.kind() {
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
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: c_type_metadata(node, source).into(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    });
}

/// The metadata of a C type definition: `variants` for an enum, `fields` for a
/// struct or union, each left out when empty.
fn c_type_metadata(
    node: tree_sitter::Node,
    source: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut metadata = std::collections::BTreeMap::new();
    if node.kind() == "enum_specifier" {
        insert_non_empty(&mut metadata, "variants", c_enum_variants(node, source));
    } else {
        insert_non_empty(&mut metadata, "fields", c_struct_fields(node, source));
    }
    metadata
}

/// Store `values` under `key` as a JSON array, unless there are none: an empty
/// list and an absent key must read the same to a consumer. Shared with
/// `cpp.rs`.
pub(crate) fn insert_non_empty(
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
    values: Vec<serde_json::Value>,
) {
    if !values.is_empty() {
        metadata.insert(key.to_string(), serde_json::Value::Array(values));
    }
}

/// §M7 — C/C++: file-scope (global) variable use-def chains. Shared
/// across `c_lang.rs` and `cpp.rs` — covers global declarations at
/// translation_unit scope.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    if root.kind() != "translation_unit" {
        return;
    }
    let mut use_defs = CFamilyUseDefs::default();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "declaration" {
            use_defs.define_global_declaration(child, source);
        }
    }
    if use_defs.defs.is_empty() {
        return;
    }
    walk_tree(root, &mut |n| use_defs.record_global_read(n, source));
    chains.extend(use_defs.into_chains());
}

/// Definitions and reads collected for one C/C++ use-def scope — a function
/// body, or the globals of a whole translation unit — and turned into chains
/// at the end.
#[derive(Default)]
struct CFamilyUseDefs {
    /// First definition line of each variable or dotted path.
    defs: std::collections::HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: std::collections::HashMap<String, Vec<String>>,
    /// Every line a defined name is read on.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl CFamilyUseDefs {
    /// One node of a function-body walk: define declarations and assignments,
    /// record reads of names already defined.
    fn visit(&mut self, n: tree_sitter::Node, source: &str) {
        match n.kind() {
            // `Type name = expr;` — walk init_declarators for names.
            "declaration" => self.define_local_declaration(n, source),
            "assignment_expression" => self.define_assignment(n, source),
            "identifier" => self.record_identifier_read(n, source),
            // §M8 — C/C++ `field_expression` uses (`obj.field`, `p->field`).
            "field_expression" => self.record_field_read(n, source),
            _ => {}
        }
    }

    /// Define every `init_declarator` of a body `declaration`, at the
    /// declaration's line.
    fn define_local_declaration(&mut self, declaration: tree_sitter::Node, source: &str) {
        let line = declaration.start_position().row as u32 + 1;
        let mut cur = declaration.walk();
        for child in declaration.children(&mut cur) {
            if child.kind() == "init_declarator" {
                self.define_init_declarator(child, line, source);
            }
        }
    }

    /// Define every name a file-scope `declaration` introduces: its
    /// `init_declarator`s, and a bare declared identifier (`int limit;`).
    fn define_global_declaration(&mut self, declaration: tree_sitter::Node, source: &str) {
        let line = declaration.start_position().row as u32 + 1;
        let mut inner = declaration.walk();
        for sub in declaration.children(&mut inner) {
            match sub.kind() {
                "init_declarator" => self.define_init_declarator(sub, line, source),
                "identifier" | "field_identifier" => self.define_bare_name(sub, line, source),
                _ => {}
            }
        }
    }

    /// Define the name one `init_declarator` declares, with what its
    /// initialiser reads.
    fn define_init_declarator(&mut self, init: tree_sitter::Node, line: u32, source: &str) {
        let Some(decl) = init.child_by_field_name("declarator") else {
            return;
        };
        let Some(name_node) = extract_declarator_name(decl) else {
            return;
        };
        let name = node_text(name_node, source).to_string();
        if !is_c_identifier(&name) {
            return;
        }
        // §M5 — the initialiser, kept for the FIRST definition of the name
        // (matching `or_insert`).
        if !self.defs.contains_key(&name) {
            if let Some(value) = init.child_by_field_name("value") {
                self.add_sources(&name, c_family_def_sources(value, source));
            }
        }
        self.defs.entry(name).or_insert(line);
    }

    /// Define a declared identifier that has no initialiser.
    fn define_bare_name(&mut self, name_node: tree_sitter::Node, line: u32, source: &str) {
        let name = node_text(name_node, source);
        if is_c_identifier(name) {
            self.defs.entry(name.to_string()).or_insert(line);
        }
    }

    /// Define the target of an `assignment_expression`: a plain identifier or
    /// a dotted member path.
    fn define_assignment(&mut self, assignment: tree_sitter::Node, source: &str) {
        let Some(lhs) = assignment.child_by_field_name("left") else {
            return;
        };
        let Some(target) = c_family_assignment_target(lhs, source) else {
            return;
        };
        let def_line = assignment.start_position().row as u32 + 1;
        // §M5 — the right-hand side, kept for the FIRST definition of the
        // target (matching `or_insert`).
        if !self.defs.contains_key(&target) {
            let sources = assignment
                .child_by_field_name("right")
                .map(|rhs| c_family_def_sources(rhs, source))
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

    /// Record a body identifier as a read when it names a defined variable.
    fn record_identifier_read(&mut self, n: tree_sitter::Node, source: &str) {
        if let Some(parent) = n.up() {
            if c_identifier_is_not_a_local_read(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if !is_c_identifier(text) {
            return;
        }
        if self.defs.contains_key(text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(text.to_string()).or_default().push(line);
        }
    }

    /// Record the outermost `field_expression` of a chain (`p->a.b`, not
    /// `p->a`) as a read when that path was defined in the body.
    fn record_field_read(&mut self, n: tree_sitter::Node, source: &str) {
        if let Some(parent) = n.up() {
            if c_field_expression_is_not_a_read(n, parent) {
                return;
            }
        }
        let Some(path) = c_family_dotted_path(n, source) else {
            return;
        };
        if self.defs.contains_key(&path) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(path).or_default().push(line);
        }
    }

    /// Record a file-wide identifier as a read of a global, unless it is on
    /// the global's own definition line or a function re-declares the name.
    fn record_global_read(&mut self, n: tree_sitter::Node, source: &str) {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            if c_identifier_is_not_a_global_read(n, parent) {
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
            &["function_definition"],
            &["parameter_declaration", "declaration", "init_declarator"],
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

/// The name an assignment defines: a plain identifier, or the dotted path of
/// a member access (§M8 — `obj.field = value` / `ptr->field = value`). `None`
/// for any other target, such as a subscript or a dereference.
fn c_family_assignment_target(lhs: tree_sitter::Node, source: &str) -> Option<String> {
    match lhs.kind() {
        "identifier" | "field_identifier" => {
            let name = node_text(lhs, source);
            if is_c_identifier(name) {
                Some(name.to_string())
            } else {
                None
            }
        }
        "field_expression" => c_family_dotted_path(lhs, source),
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

/// True when a body identifier, seen from its parent, is not a read of a
/// variable: an assignment target, a name being declared, or a segment of a
/// member access (the whole path is handled as one read).
fn c_identifier_is_not_a_local_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "assignment_expression" => is_field_child(parent, "left", n),
        "init_declarator" => is_field_child(parent, "declarator", n),
        // The NAME being declared is not a read of itself, and it is
        // not always the init_declarator's direct child: `int *p = q;`
        // wraps it in a `pointer_declarator` and `int a[4];` in an
        // `array_declarator`. The check above missed both, so a
        // pointer or a buffer declared and never read still showed a
        // read — on its own declaration line. In C that is most of the
        // variables worth asking about.
        "pointer_declarator" | "array_declarator" => is_field_child(parent, "declarator", n),
        // §M8 — identifiers inside `field_expression` are
        // handled at the outer field_expression.
        "field_expression" => true,
        _ => false,
    }
}

/// True when a `field_expression`, seen from its parent, is not a read of its
/// own path: an inner segment of a longer chain, an assignment target, or the
/// callee of `obj.method(args)`.
fn c_field_expression_is_not_a_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "field_expression" => true,
        "assignment_expression" => is_field_child(parent, "left", n),
        // Skip when used as callee: `obj.method(args)`.
        "call_expression" => is_field_child(parent, "function", n),
        _ => false,
    }
}

/// True when a file-wide identifier, seen from its parent, is not a read of a
/// global: the name a declarator or function declarator declares, or a segment
/// of a member access.
fn c_identifier_is_not_a_global_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "init_declarator" | "function_declarator" => is_field_child(parent, "declarator", n),
        "field_expression" => true,
        _ => false,
    }
}

/// Every `#include` of a C file, as an import dependency.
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

/// Every call in a C file, as a call edge from its enclosing function.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    let locals = local_call_bindings(tree.root_node(), source, file_path);
    walk_tree(tree.root_node(), &mut |node| {
        call_node(node, source, file_path, call_edges, &locals);
    });
}

/// Per-node visitor behind the focused extractor — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
    locals: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) {
    if node.kind() == "call_expression" {
        let Some(func_node) = node.child_by_field_name("function") else {
            return;
        };
        let callee = super::called_expression_text(func_node, source);
        let caller = find_enclosing_c_function(node, source, file_path)
            .unwrap_or_else(|| format!("{}::<module>", file_path));
        // A bare name the CALLER binds is a function pointer, and where it
        // points is not written down. Saying so here is what lets a name the
        // caller does NOT bind be read as a call that left the tree.
        let through_a_pointer = func_node.kind() == "identifier"
            && locals
                .get(&caller)
                .is_some_and(|names| names.contains(&callee));
        call_edges.push(CallEdge {
            caller,
            callee,
            file_path: file_path.to_string(),
            line_number: super::call_site_line(node),
            resolution: through_a_pointer.then_some(crate::models::CallResolution::Undetermined),
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: Some(super::call_site_column(node)),
            declaration_line: None,
            open_reason: None,
        });
    }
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
    match call_edges {
        Some(calls) => {
            // The bound-name map first, the way the TypeScript extractor builds
            // its inline-route map: a per-node visitor cannot climb for it.
            let locals = local_call_bindings(tree.root_node(), source, file_path);
            walk_tree(tree.root_node(), &mut |node| {
                entity_node(node, source, file_path, entities);
                import_node(node, source, file_path, dependencies);
                call_node(node, source, file_path, calls, &locals);
            })
        }
        None => walk_tree(tree.root_node(), &mut |node| {
            entity_node(node, source, file_path, entities);
            import_node(node, source, file_path, dependencies);
        }),
    }
}

/// The first string-literal argument of a C/C++ argument list.
///
/// Mirrors the C# and Java helpers: a concatenated or macro-built pattern still
/// yields its literal part, so `regex r(PRE "\\d+")` is not silently blind
/// where the same shape is read in another language.
fn first_c_string_arg(args: tree_sitter::Node, source: &str) -> Option<String> {
    let is_str = |k: &str| matches!(k, "string_literal" | "raw_string_literal");
    let mut c = args.walk();
    for child in args.children(&mut c) {
        if is_str(child.kind()) {
            return Some(node_text(child, source).trim_matches('"').to_string());
        }
        let mut gc = child.walk();
        for g in child.children(&mut gc) {
            if is_str(g.kind()) {
                return Some(node_text(g, source).trim_matches('"').to_string());
            }
        }
    }
    None
}

/// §M2 + §M3 + §M4 — C function body feature extraction. Shared with
/// C++ (`cpp.rs`) via a companion helper to avoid duplication.
pub(crate) fn extract_c_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    extract_c_family_body_features(func_node, func_name, source, false)
}

/// The declared parameters of a C-family function, in source order.
///
/// `extract_c_family_returns_args` indexes against exactly this list, so both come from
/// one walk: a second copy would drift and the indices would then point at
/// something else.
pub(crate) fn extract_c_family_parameters(
    func_node: tree_sitter::Node,
    source: &str,
) -> Vec<String> {
    // Walk down `declarator` field until we hit a node with a
    // `parameters` field.
    let mut cursor = Some(func_node);
    let mut params_node: Option<tree_sitter::Node> = None;
    while let Some(n) = cursor {
        if let Some(pl) = n.child_by_field_name("parameters") {
            params_node = Some(pl);
            break;
        }
        cursor = n.child_by_field_name("declarator");
    }
    let Some(params_node) = params_node else {
        return Vec::new();
    };

    let mut params: Vec<String> = Vec::new();
    let mut cur = params_node.walk();
    for child in params_node.children(&mut cur) {
        if child.kind() == "parameter_declaration" {
            let name = child
                .child_by_field_name("declarator")
                .and_then(declarator_name_through_parens)
                .map(|id| node_text(id, source).to_string())
                .unwrap_or_default();
            params.push(name);
        }
    }
    params
}

/// §M5 — C/C++: detect when a function returns one of its parameters.
/// Shared across `c_lang.rs` and `cpp.rs`.
///
/// Navigates the `declarator` chain to find the `parameters` list (the
/// name hangs off the innermost identifier, parameters hang off the
/// closest `function_declarator`), pulls the parameter names via
/// `extract_declarator_name`, then walks `return_statement` nodes. Returns the sorted indices of
/// every parameter returned directly.
pub(crate) fn extract_c_family_returns_args(
    func_node: tree_sitter::Node,
    source: &str,
) -> Vec<u32> {
    let params = extract_c_family_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let Some(body) = func_node.child_by_field_name("body") else {
        return Vec::new();
    };
    // BTreeSet → sorted + deduplicated set of EVERY directly-returned param index.
    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    // Prune nested callables — a nested function/method's `return param` is not
    // this function's return.
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "function_definition" | "class_specifier" | "struct_specifier"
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
                if matches!(p.kind(), "function_definition" | "lambda_expression") {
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

/// True when a C++ `catch_clause`'s body is empty (`{}` / `{ }`) — a swallowed
/// exception. Best-effort, mirrors the Java/Kotlin swallow heuristic.
fn is_cpp_swallowed_catch(catch: tree_sitter::Node, source: &str) -> bool {
    match catch.child_by_field_name("body") {
        Some(body) => matches!(node_text(body, source).trim(), "{}" | "{ }"),
        None => false,
    }
}

/// §M2 + §M3 + §M4 — body features of a C or C++ function.
///
/// One pruned walk of the body feeds three collectors, one per fact family:
/// control shape (loops, numeric comparisons, swallowed catches, coroutines),
/// calls (recursion, regex constructions, argument flows) and use-def chains.
/// `is_cpp` unlocks the C++-only constructs; plain C never emits them.
pub(crate) fn extract_c_family_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
    is_cpp: bool,
) -> BodyFeatures {
    let Some(body) = func_node.child_by_field_name("body") else {
        return BodyFeatures::default();
    };
    let mut features = BodyFeatures::default();
    let mut use_defs = CFamilyUseDefs::default();

    // Prune nested NAMED callables/types (local class methods, GCC nested
    // functions); C++ lambdas are anonymous and stay attributed to the parent.
    crate::parser::walk_tree_pruned(
        body,
        &|n| {
            matches!(
                n.kind(),
                "function_definition" | "class_specifier" | "struct_specifier"
            )
        },
        &mut |n| {
            collect_c_control_shape(&mut features, n, source, is_cpp);
            collect_c_call_facts(&mut features, n, func_name, source, is_cpp);
            use_defs.visit(n, source);
        },
    );
    features.use_def_chains = use_defs.into_chains();

    // Where each parameter is READ — the companion of `Entity.parameters`,
    // which only says what the function accepts. Walks the BODY, so a
    // parameter's own declaration is not counted as a use of it.
    features.parameter_uses = crate::parser::parameter_use_lines(
        body,
        source,
        &extract_c_family_parameters(func_node, source),
    );

    features
}

/// Control-shape facts of one body node: a loop (count and span), a numeric
/// comparison, a C++ catch that swallows its exception, or a C++ coroutine
/// keyword.
fn collect_c_control_shape(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    source: &str,
    is_cpp: bool,
) {
    match n.kind() {
        // `for_range_loop` is C++ range-based-for; benign on plain C
        // (never emitted). Adding it here keeps C and C++ on the same
        // loop-span taxonomy without a separate extractor.
        "for_statement" | "while_statement" | "do_statement" | "for_range_loop" => {
            features.loop_count += 1;
            features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
        }
        // C++ `catch (...) {}` with an empty body swallows the exception. Plain C
        // has no exceptions and never emits `catch_clause`; the `is_cpp` guard
        // documents that intent (and is a no-op safety net).
        "catch_clause" if is_cpp && is_cpp_swallowed_catch(n, source) => {
            features.swallowed_exceptions += 1;
        }
        "binary_expression" => {
            if is_c_numeric_comparison(n) {
                features.numeric_comparisons += 1;
            }
        }
        // C++20 coroutines. `is_async` was false for every C++ function,
        // including one that suspends — the field exists, the language has
        // the construct, and nothing filled it. A coroutine is any function
        // whose body contains `co_await`, `co_yield` or `co_return`.
        "co_await_expression" | "co_yield_statement" | "co_return_statement" if is_cpp => {
            features.is_async = true;
        }
        _ => {}
    }
}

/// True when a `binary_expression` compares a variable-like operand (a name,
/// a field or a subscript) with a numeric literal (`buf[i] < 256`), the shape
/// of a hard-coded bound.
fn is_c_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        match child.kind() {
            "identifier" | "field_expression" | "subscript_expression" => {
                has_ident = true;
            }
            "number_literal" => has_num = true,
            ">" | "<" | ">=" | "<=" | "==" | "!=" => is_compare = true,
            _ => {}
        }
    }
    is_compare && has_ident && has_num
}

/// Call facts of one body node: a call, a C++ `new`, or a declaration that
/// constructs a `std::regex`.
fn collect_c_call_facts(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name: &str,
    source: &str,
    is_cpp: bool,
) {
    match n.kind() {
        "call_expression" => record_c_call(features, n, func_name, source),
        "new_expression" if is_cpp => record_cpp_new(features, n, source),
        "declaration" => record_cpp_regex_declaration(features, n, source),
        _ => {}
    }
}

/// Record a `call_expression`: recursion when its callee's last segment is the
/// function being measured (`fact`, `ns::fact`, `self->fact`), and the flow of
/// its arguments.
fn record_c_call(features: &mut BodyFeatures, n: tree_sitter::Node, func_name: &str, source: &str) {
    let callee_text = n
        .child_by_field_name("function")
        .map(|f| node_text(f, source).to_string())
        .unwrap_or_default();
    let tail = callee_text.rsplit("::").next().unwrap_or(&callee_text);
    let tail = tail.rsplit('.').next().unwrap_or(tail);
    let tail = tail.rsplit("->").next().unwrap_or(tail);
    if tail == func_name {
        features.recursive = true;
    }
    if let Some(args) = n.child_by_field_name("arguments") {
        let flow = extract_c_arg_flow(&callee_text, n, args, source);
        features.argument_flows.push(flow);
    }
}

/// Record a C++ `new T(args)` as the flow of its arguments into `new T`.
fn record_cpp_new(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    // C++ `new T(args)` — mirror JS §M3.5 with the `new ` prefix.
    let ctor = n
        .child_by_field_name("type")
        .map(|t| node_text(t, source).to_string())
        .unwrap_or_default();
    if ctor.is_empty() {
        return;
    }
    if let Some(args) = n.child_by_field_name("arguments") {
        let callee = format!("new {}", ctor);
        let flow = extract_c_arg_flow(&callee, n, args, source);
        features.argument_flows.push(flow);
    }
}

/// Record the literal pattern of a `std::regex r("x+");` declaration.
fn record_cpp_regex_declaration(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    // `std::regex r("x+");` — the C++ regex API. Every other
    // language with a constructor-style regex was detected
    // (`new Regex` in C#, `Regex(...)` in Kotlin, `Regex::new` in
    // Rust, `regexp.MustCompile` in Go, `Pattern.compile` in Java);
    // C and C++ were the only ones with nothing, so a ReDoS-prone
    // pattern in C++ was invisible where the same pattern in any
    // other language was reported.
    let declared_type = n
        .child_by_field_name("type")
        .map(|t| node_text(t, source).to_string())
        .unwrap_or_default();
    let type_tail = declared_type
        .rsplit("::")
        .next()
        .unwrap_or(&declared_type)
        .trim();
    if !matches!(type_tail, "regex" | "wregex" | "basic_regex") {
        return;
    }
    let mut dc = n.walk();
    for child in n.children(&mut dc) {
        if child.kind() != "init_declarator" {
            continue;
        }
        // `std::regex r("x+")` parses as
        //   (declaration (qualified_identifier) (init_declarator
        //     (identifier) (argument_list (string_literal))))
        // — the pattern is a direct `argument_list` child, not a
        // `parameters` field and not an initialiser. Read off the
        // parse tree; the first guess looked for a field that
        // does not exist here and found nothing, silently.
        let mut ac = child.walk();
        let args = child
            .children(&mut ac)
            .find(|c| c.kind() == "argument_list");
        let Some(lit) = args.and_then(|args| first_c_string_arg(args, source)) else {
            continue;
        };
        features.regex_literals.push(RegexLiteral {
            pattern: super::truncate_chars(&lit, 200),
            flags: String::new(),
            line: n.start_position().row as u32 + 1,
            origin: RegexOrigin::NewRegexp,
        });
    }
}

/// §M8 — C/C++ dotted-path builder. Unifies `.` and `->` as `.` in the
/// path key (so `obj.field` and `p->field` produce the same canonical
/// string for taint tracking). Shared by c_lang.rs and cpp.rs.
pub(crate) fn c_family_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Iterative descent — a long field_expression chain would otherwise recurse
    // per segment and overflow the worker stack.
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" | "field_identifier" | "this" => {
                parts.push(node_text(cur, source));
                break;
            }
            "field_expression" => {
                let field = cur.child_by_field_name("field")?;
                let fname = node_text(field, source);
                if !is_c_identifier(fname) {
                    return None;
                }
                parts.push(fname);
                cur = cur.child_by_field_name("argument")?;
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts.join("."))
}

/// True when `s` is a plain C identifier: a letter or `_`, then letters,
/// digits or `_`.
fn is_c_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// What each positional argument of a call carries: the bare identifier when
/// the argument is one, and every identifier the argument expression reads.
fn extract_c_arg_flow(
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
                if is_c_identifier(&name) {
                    positional.push(Some(name.clone()));
                    positional_contained.push(vec![name]);
                } else {
                    positional.push(None);
                    positional_contained.push(Vec::new());
                }
            }
            _ => {
                positional.push(None);
                let mut idents = collect_c_contained_identifiers(child, source);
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

/// §M5 — the C/C++ binding of [`crate::parser::contained_with_paths`].
/// `field_expression` is the one member access in the C grammar: it spells both
/// `a.b` and `a->b`, and it is the only kind `c_family_dotted_path` walks.
fn c_family_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_c_contained_identifiers,
        c_family_dotted_path,
        &["field_expression"],
    )
}

/// Every variable-like identifier inside `node`, in walk order, leaving out
/// callee names and the field of `obj.field` / `obj->field`.
fn collect_c_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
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
            // `obj.field` / `obj->field` — contributes `obj`, not field.
            if matches!(pk, "field_expression")
                && parent
                    .child_by_field_name("field")
                    .map(|f| f.id() == n.id())
                    .unwrap_or(false)
            {
                return;
            }
        }
        let text = node_text(n, source).to_string();
        if is_c_identifier(&text) {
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
            .set_language(&tree_sitter_c::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    /// The body features of one function in a C source — the shape every rule
    /// below is stated against.
    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        entities
            .into_iter()
            .find(|e| e.name == name)
            .and_then(|e| e.body_features)
            .unwrap_or_else(|| panic!("no body_features for {name}"))
    }

    /// The use lines recorded for one variable, or `None` when the variable
    /// has no chain at all.
    fn uses_of(bf: &BodyFeatures, variable: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable == variable)
            .map(|c| c.use_lines.clone())
    }

    /// A type is an entity once, where it is defined — never where it is named.
    ///
    /// `struct X;`, `typedef struct X X_t;` and the `struct X *p` of a
    /// parameter all parse to the same node kind as the definition, and each
    /// used to become an entity of its own. Two consequences, both wrong in
    /// opposite directions: a mention of a type defined in the same tree got
    /// the definition's qualified name, and `metrics_by_entity` is keyed by
    /// that, so one of the two kept the numbers; and a mention of a type from
    /// OUTSIDE the tree — `struct tm`, `struct timespec` — made the report say
    /// this codebase defines it.
    ///
    /// Measured on one C SDK: 107 bodyless entities, 103 duplicating a real
    /// definition and 4 belonging to libc or libcurl.
    #[test]
    fn a_forward_declaration_is_not_a_second_entity() {
        let src = "\
struct Widget;
typedef struct Widget Widget_t;

struct Widget {
    int width;
};

void resize(struct Widget *w, struct timespec *at);
";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);

        let widgets: Vec<_> = entities.iter().filter(|e| e.name == "Widget").collect();
        assert_eq!(
            widgets.len(),
            1,
            "one definition, three mentions: {:?}",
            widgets.iter().map(|e| e.line_number).collect::<Vec<_>>(),
        );
        assert_eq!(widgets[0].line_number, 4, "the entity is the definition");

        assert!(
            !entities.iter().any(|e| e.name == "timespec"),
            "a type this tree only names is not a type this tree defines",
        );
    }

    #[test]
    fn c_body_features_loop_spans_populated() {
        let src = "int loop_all(int n) {\n    int sum = 0;\n    for (int i = 0; i < n; i++) {\n        sum += i;\n    }\n    return sum;\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        let bf = entities
            .iter()
            .find(|e| e.name == "loop_all")
            .and_then(|e| e.body_features.as_ref())
            .expect("loop_all body_features");
        assert_eq!(bf.loop_count, 1);
        assert_eq!(bf.loop_spans.len(), 1);
        // `for (...) {` at line 3, `}` at line 5.
        assert_eq!(bf.loop_spans[0].start_line, 3);
        assert_eq!(bf.loop_spans[0].end_line, 5);
    }

    #[test]
    fn c_every_loop_form_is_counted_and_spanned() {
        // The loop spans are what a reader is pointed at when a loop is
        // reported as unbounded. A form that is not counted is a loop the tool
        // says nothing about — silence that reads as "checked and fine".
        let src = "int f(int n) {\n\
                   \x20   int s = 0;\n\
                   \x20   for (int i = 0; i < n; i++) { s += i; }\n\
                   \x20   while (s < 10) { s++; }\n\
                   \x20   do { s--; } while (s > 0);\n\
                   \x20   return s;\n\
                   }\n";
        let bf = body_of(src, "f");
        assert_eq!(bf.loop_count, 3, "for + while + do");
        assert_eq!(
            bf.loop_spans.len(),
            3,
            "one span per loop: {:?}",
            bf.loop_spans
        );
        // Every span must name real lines, in order, and enclose its own body.
        for sp in &bf.loop_spans {
            assert!(sp.start_line >= 3 && sp.end_line >= sp.start_line, "{sp:?}");
        }
        assert_eq!(bf.loop_spans[0].start_line, 3, "the `for` is on line 3");
        assert_eq!(bf.loop_spans[1].start_line, 4, "the `while` is on line 4");
        assert_eq!(bf.loop_spans[2].start_line, 5, "the `do` is on line 5");
    }

    #[test]
    fn c_a_numeric_comparison_needs_a_name_a_number_and_a_relational_operator() {
        // This counter is the "has at least one upper-bound check" signal: a
        // loop or a buffer walk with none is what gets reported. Counting the
        // wrong expressions makes unguarded code look guarded — the failure
        // that matters, because it silences a finding rather than adding one.
        let guarded = body_of(
            "int f(int n) {\n    if (n > 100000) { return 0; }\n    return 1;\n}\n",
            "f",
        );
        assert_eq!(guarded.numeric_comparisons, 1, "`n > 100000` is the signal");

        // All three parts are required. Remove one at a time.
        let no_number = body_of(
            "int f(int a, int b) {\n    if (a > b) { return 0; }\n    return 1;\n}\n",
            "f",
        );
        assert_eq!(
            no_number.numeric_comparisons, 0,
            "`a > b` compares two names"
        );

        let no_name = body_of(
            "int f(void) {\n    if (1 > 0) { return 0; }\n    return 1;\n}\n",
            "f",
        );
        assert_eq!(
            no_name.numeric_comparisons, 0,
            "`1 > 0` compares two numbers"
        );

        let not_relational = body_of(
            "int f(int n) {\n    int x = n + 100000;\n    return x;\n}\n",
            "f",
        );
        assert_eq!(
            not_relational.numeric_comparisons, 0,
            "`n + 100000` is arithmetic, not a check"
        );

        // Counted once per comparison, not per operand or per visit.
        let two = body_of(
            "int f(int n) {\n    if (n > 10) { return 0; }\n    if (n < 99) { return 1; }\n    return 2;\n}\n",
            "f",
        );
        assert_eq!(two.numeric_comparisons, 2);

        // A field or a subscript is a name too — `buf[i] < 256` is exactly the
        // bounds check this signal exists to find.
        let subscript = body_of(
            "int f(char *buf, int i) {\n    if (buf[i] < 256) { return 0; }\n    return 1;\n}\n",
            "f",
        );
        assert_eq!(
            subscript.numeric_comparisons, 1,
            "a subscript counts as a name"
        );
    }

    #[test]
    fn c_direct_self_recursion_is_recognised_through_any_call_form() {
        // Recursion without a guard is unbounded depth. Missing it drops the
        // finding; claiming it on a same-named call to something else raises a
        // false one.
        let plain = body_of(
            "int fact(int n) {\n    return n <= 1 ? 1 : n * fact(n - 1);\n}\n",
            "fact",
        );
        assert!(plain.recursive, "`fact` calls itself");

        let other = body_of("int fact(int n) {\n    return helper(n);\n}\n", "fact");
        assert!(
            !other.recursive,
            "a call to another function is not recursion"
        );

        // The callee's own name is what matters, not the path it is written
        // through: `self->fact(n)` is still `fact`.
        let through_arrow = body_of(
            "int fact(struct S *self, int n) {\n    return self->fact(n);\n}\n",
            "fact",
        );
        assert!(
            through_arrow.recursive,
            "the tail after `->` is the callee name"
        );
    }

    #[test]
    fn c_a_local_is_defined_once_and_its_later_reads_are_recorded() {
        // The use-def chain is what says a value is read after it is set —
        // and, by its absence, that a variable is written and never used.
        // Losing the definition loses every use with it, because a use is only
        // recorded for a name already defined.
        let src = "int f(int n) {\n\
                   \x20   int total = 0;\n\
                   \x20   total = total + n;\n\
                   \x20   return total;\n\
                   }\n";
        let bf = body_of(src, "f");
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "total")
            .expect("a chain for `total`");
        assert_eq!(chain.def_line, 2, "defined by the declaration on line 2");
        // Line 3 reads it on the right-hand side, line 4 returns it. The
        // assignment TARGET on line 3 is a write, not a read, and must not be
        // counted as one — otherwise every variable looks read.
        assert_eq!(chain.use_lines, vec![3, 4], "reads on 3 and 4");

        // A variable that is only ever written has an empty use list, which is
        // the signal itself — and the name being DECLARED is not a read of
        // itself, whatever shape the declarator takes. A pointer wraps the name
        // in a `pointer_declarator` and an array in an `array_declarator`;
        // both used to record a read on the declaration line, so a pointer or
        // a buffer declared and never read looked read. In C that is most of
        // the variables worth asking about.
        for (shape, src) in [
            (
                "value",
                "int f(int q) {\n    int unused = q;\n    return 0;\n}\n",
            ),
            (
                "pointer",
                "int f(int *q) {\n    int *unused = q;\n    return 0;\n}\n",
            ),
            (
                "array",
                "int f(void) {\n    int unused[4] = {0};\n    return 0;\n}\n",
            ),
        ] {
            let dead = body_of(src, "f");
            assert_eq!(
                uses_of(&dead, "unused"),
                Some(vec![]),
                "{shape}: written, never read — the declaration is not a read",
            );
        }
        let dead = body_of(
            "int f(void) {\n    int unused = 7;\n    return 0;\n}\n",
            "f",
        );

        // A name that was never defined in this body is not a local at all.
        assert_eq!(uses_of(&dead, "printf"), None);

        // One local read in ANOTHER's initialiser. The guard that skips a
        // declared name must not also skip what the declaration reads, or the
        // chain between two locals — the ordinary way a value moves inside a
        // function — is never recorded.
        let bf = body_of(
            "int f(void) {\n    int a = 1;\n    int b = a;\n    return b;\n}\n",
            "f",
        );
        assert_eq!(uses_of(&bf, "a"), Some(vec![3]), "`a` is read on line 3");
        assert_eq!(uses_of(&bf, "b"), Some(vec![4]), "`b` is read on line 4");
    }

    #[test]
    fn c_a_member_is_tracked_as_one_path_and_its_receiver_is_not_a_variable() {
        // `p->count` is the thing that gets written and read, so the chain is
        // keyed on the whole path. Recording the pieces instead — a chain for
        // `p`, another for `count` — invents variables the code does not have
        // and splits the real one's reads across them, so a member written and
        // never read stops looking that way.
        //
        // A parameter assigned without a declaration is also a definition:
        // `n = 0;` is where `n` starts, and nothing else says so.
        let src = "void f(struct S *p, int n) {\n\
                   \x20   n = 0;\n\
                   \x20   p->count = 0;\n\
                   \x20   p->count = p->count + n;\n\
                   \x20   use(p->count);\n\
                   }\n";
        let bf = body_of(src, "f");
        let names: Vec<&str> = bf
            .use_def_chains
            .iter()
            .map(|c| c.variable.as_str())
            .collect();

        assert_eq!(names, vec!["n", "p.count"], "one chain per real variable");

        // The parameter: defined by the bare assignment on line 2, read on 4.
        let n = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "n")
            .unwrap();
        assert_eq!(n.def_line, 2, "the assignment is the definition");
        assert_eq!(n.use_lines, vec![4], "read once, on the right-hand side");

        // The member: written on 3, read on 4 and 5. The write on line 4 is
        // not a read of itself, and the call on line 5 is.
        let m = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "p.count")
            .unwrap();
        assert_eq!(m.def_line, 3);
        assert_eq!(m.use_lines, vec![4, 5]);

        // Neither piece of the path is a variable of its own.
        assert_eq!(uses_of(&bf, "p"), None, "the receiver is not a local");
        assert_eq!(uses_of(&bf, "count"), None, "the field is not a local");

        // And when the receiver IS a local, the member access still belongs to
        // the path alone. `p` is defined on line 2 and its reads are recorded
        // against `p.count`, not against `p` — one access, one chain, counted
        // once. Splitting it would double every member read.
        let owned = "void f(struct S *q) {\n\
                     \x20   struct S *p = q;\n\
                     \x20   p->count = 0;\n\
                     \x20   use(p->count);\n\
                     }\n";
        let bf = body_of(owned, "f");
        assert_eq!(
            uses_of(&bf, "p"),
            Some(vec![]),
            "a receiver's reads belong to the member path, not to the receiver",
        );
        assert_eq!(
            uses_of(&bf, "p.count"),
            Some(vec![4]),
            "the member is read once, on line 4"
        );

        // A path with more than one hop is still ONE variable. `p->a.b` is a
        // field_expression inside a field_expression; recording the inner one
        // too would give `p.a` a life of its own and count the same access
        // twice.
        let nested = body_of(
            "void f(struct S *p) {\n    p->a.b = 0;\n    use(p->a.b);\n    return;\n}\n",
            "f",
        );
        let names: Vec<&str> = nested
            .use_def_chains
            .iter()
            .map(|c| c.variable.as_str())
            .collect();
        assert_eq!(names, vec!["p.a.b"], "one chain for the whole path");
        assert_eq!(uses_of(&nested, "p.a.b"), Some(vec![3]));

        // And when BOTH hops are variables in their own right, reading the
        // longer path is not also a read of the shorter one. `use(p->a.b)`
        // reads `p.a.b`; counting it as a read of `p.a` as well would hide a
        // member that is written and never read behind its own children.
        let both = body_of(
            "void f(struct S *p) {\n\
             \x20   p->a = 0;\n\
             \x20   p->a.b = 1;\n\
             \x20   use(p->a.b);\n\
             }\n",
            "f",
        );
        assert_eq!(
            uses_of(&both, "p.a"),
            Some(vec![]),
            "`p.a` is written and never read"
        );
        assert_eq!(
            uses_of(&both, "p.a.b"),
            Some(vec![4]),
            "the longer path is what was read"
        );
    }

    #[test]
    fn c_a_file_scope_variable_is_tracked_across_the_whole_file() {
        // A global in C is the widest thing a value can travel through: every
        // function in the translation unit can read or write it. These chains
        // are what says where it is set and where it is read, so a consumer can
        // ask whether a value reaching a sink came from one.
        //
        // Both declaration forms define it — with an initialiser and without —
        // and the declaration itself is never a read of what it declares.
        for (shape, src) in [
            (
                "with initialiser",
                "int limit = 100;\nint f(void) { return limit; }\n",
            ),
            ("without", "int limit;\nint f(void) { return limit; }\n"),
        ] {
            let tree = parse(src);
            let mut chains = Vec::new();
            extract_module_chains(&tree, src, &mut chains);
            assert_eq!(chains.len(), 1, "{shape}: one global");
            assert_eq!(chains[0].variable, "limit");
            assert_eq!(chains[0].def_line, 1, "{shape}: declared on line 1");
            assert_eq!(
                chains[0].use_lines,
                vec![2],
                "{shape}: read on line 2, and only there"
            );
        }

        // A write from inside a function is a use of the global, not a new
        // definition of a local.
        let src = "int reset;\nvoid reset_it(void) { reset = 1; }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(
            chains[0].use_lines,
            vec![2],
            "a write from a function reaches the global"
        );

        // A LOCAL is not file-scope. Recording it here would put a variable
        // that cannot leave its function into the file-wide chains, where a
        // consumer reads them as reachable from anywhere.
        let src = "int f(void) { int local = 1; return local; }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert!(
            chains.is_empty(),
            "a local is not a file-scope variable: {chains:?}"
        );

        // A member that happens to share a global's name is not that global.
        // `s.limit` reads the field of `s`; counting it as a read of the global
        // `limit` invents a flow between two unrelated things.
        let src = "int limit;\nstruct S s;\nint f(void) { return s.limit; }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let limit = chains
            .iter()
            .find(|c| c.variable == "limit")
            .expect("the global");
        assert_eq!(
            limit.use_lines,
            Vec::<u32>::new(),
            "`s.limit` is not a read of `limit`"
        );
        // Nor is it a read of the RECEIVER. `s` is itself a global here, and
        // the identifier naming it inside `s.limit` belongs to the member
        // access — the chain for `s` alone must stay empty, or every member
        // read doubles as a read of the struct it hangs off.
        let s_chain = chains
            .iter()
            .find(|c| c.variable == "s")
            .expect("the struct global");
        assert_eq!(
            s_chain.use_lines,
            Vec::<u32>::new(),
            "the receiver is not read on its own"
        );

        // The name being DECLARED is not a read, even when it does not sit on
        // the line the declaration starts on. A declaration is attributed to
        // its first line, so `int` on one line and the name on the next makes
        // the two differ — and a "same line as the definition" check, which is
        // what otherwise covers this, stops matching.
        let src = "int\nlimit = 100;\nint f(void) { return limit; }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(chains[0].def_line, 1, "the declaration starts on line 1");
        assert_eq!(
            chains[0].use_lines,
            vec![3],
            "line 2 is the name being declared, not a read"
        );

        // Same rule for a FUNCTION's name: declaring `int handler(void)` is not
        // a read of a global called `handler`. Counting it would make every
        // global look read by the function that shares its name.
        let src = "int handler;\nint handler(void) { return 0; }\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(
            chains[0].use_lines,
            Vec::<u32>::new(),
            "a function's own name is not a read of the global it shadows",
        );

        // A global read inside ANOTHER declaration's initialiser IS a read.
        // The guard that skips a declared NAME must not also skip what the
        // declaration reads: `int dst = src_global;` sets one piece of
        // file-wide state from another, and losing that edge hides the
        // dependency between them.
        let src = "int src_global;\nint dst = src_global;\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let g = chains
            .iter()
            .find(|c| c.variable == "src_global")
            .expect("the source global");
        assert_eq!(g.use_lines, vec![2], "read in `dst`'s initialiser");
        let d = chains
            .iter()
            .find(|c| c.variable == "dst")
            .expect("the target global");
        assert_eq!(
            d.use_lines,
            Vec::<u32>::new(),
            "`dst` is written, never read"
        );
    }

    #[test]
    fn c_what_flows_into_a_call_argument_is_recorded_per_position() {
        // This is what says a value reached a call. `positional` names the
        // argument when it is a bare variable; `positional_contained` lists
        // every variable inside it whatever its shape, which is what lets a
        // consumer follow a tainted value through `a + b` or `p->field` into a
        // sink. Both are per POSITION, so losing one entry shifts every later
        // argument onto the wrong parameter.
        let src = "void f(int a, int b, struct S *p) {\n\
                   \x20   sink(a);\n\
                   \x20   sink(a + b);\n\
                   \x20   sink(p->field);\n\
                   \x20   sink(g(a));\n\
                   \x20   sink(42);\n\
                   }\n";
        let bf = body_of(src, "f");
        let at = |line: u32| -> &crate::models::ArgumentFlow {
            bf.argument_flows
                .iter()
                .find(|f| f.line == line && f.callee == "sink")
                .unwrap_or_else(|| panic!("no `sink` call recorded on line {line}"))
        };

        // A bare variable: named, and listed.
        assert_eq!(at(2).positional, vec![Some("a".to_string())]);
        assert_eq!(at(2).positional_contained, vec![vec!["a".to_string()]]);

        // An expression has no single name, but everything in it flows.
        assert_eq!(at(3).positional, vec![None], "`a + b` is not one variable");
        assert_eq!(
            at(3).positional_contained,
            vec![vec!["a".to_string(), "b".to_string()]],
            "both operands flow into the argument",
        );

        // A member access contributes the RECEIVER, not the field name. The
        // field is not a variable, and listing it would put a name into the
        // flow that no assignment can ever match.
        assert_eq!(at(4).positional_contained, vec![vec!["p".to_string()]]);

        // A nested call contributes its ARGUMENTS, not its callee. `g` is a
        // function, not a value flowing into `sink`.
        assert_eq!(at(5).positional_contained, vec![vec!["a".to_string()]]);

        // A literal carries nothing — an empty list, not a missing position.
        assert_eq!(at(6).positional, vec![None]);
        assert_eq!(at(6).positional_contained, vec![Vec::<String>::new()]);

        // The nested call is recorded in its own right, on the same line.
        let inner = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "g")
            .expect("the nested call is a call too");
        assert_eq!(inner.line, 5);
        assert_eq!(inner.positional, vec![Some("a".to_string())]);
    }

    #[test]
    fn c_an_identifier_is_a_letter_or_underscore_then_letters_digits_underscores() {
        // Everything that becomes a variable in the chains and the flows passes
        // through here. Accept too much and punctuation, keywords fragments or
        // whole expressions become "variables"; accept too little and real
        // locals vanish from the analysis without a trace.
        for ok in ["x", "_", "_x", "buf2", "MAX_LEN", "a1_b2", "Z"] {
            assert!(is_c_identifier(ok), "{ok:?} is a C identifier");
        }
        for bad in ["", "2x", "1", "a-b", "a b", "p->f", "a.b", "x;", "(x)", "-"] {
            assert!(!is_c_identifier(bad), "{bad:?} is not a C identifier");
        }
    }

    #[test]
    fn c_an_entity_carries_its_line_its_linkage_and_the_parameter_it_returns() {
        let src = "static int Pick(int a, int b) {\n\
                   \x20   log_it(a);\n\
                   \x20   return b;\n\
                   }\n\
                   int Pub(void) { return 0; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);

        let pick = entities.iter().find(|e| e.name == "Pick").expect("Pick");
        let pubf = entities.iter().find(|e| e.name == "Pub").expect("Pub");

        // Line numbers are 1-based and point at the declaration.
        assert_eq!(pick.line_number, 1);
        assert_eq!(pubf.line_number, 5, "the second function, not the first");

        // `static` on a FREE function is INTERNAL linkage: the symbol does not
        // exist outside this translation unit, so cross-file resolution must
        // never bind to it. Losing the mark lets every same-named `static`
        // helper in the tree become one another's call target — the forged
        // edges the C visibility gate exists to prevent.
        assert_eq!(
            pick.metadata.get("linkage").and_then(|v| v.as_str()),
            Some("internal"),
            "a static free function has internal linkage: {:?}",
            pick.metadata,
        );
        assert!(
            !pubf.metadata.contains_key("linkage"),
            "a non-static function is not marked: {:?}",
            pubf.metadata,
        );

        // It is the WORD that matters, not the presence of a storage class.
        // `extern` and `inline` are storage-class specifiers too, and neither
        // makes a symbol internal — marking them would hide functions that ARE
        // callable from other translation units, dropping their edges.
        for (word, src) in [
            ("extern", "extern int E(void) { return 0; }\n"),
            ("inline", "inline int E(void) { return 0; }\n"),
        ] {
            let t = parse(src);
            let mut es = Vec::new();
            extract_entities(&t, src, "a.c", &mut es);
            let e = es.iter().find(|e| e.name == "E").expect("E");
            assert!(
                !e.metadata.contains_key("linkage"),
                "`{word}` is not `static`: {:?}",
                e.metadata,
            );
        }
        // `static inline` still is static.
        {
            let si_src = "static inline int S(void) { return 0; }\n";
            let si_tree = parse(si_src);
            let mut es = Vec::new();
            extract_entities(&si_tree, si_src, "a.c", &mut es);
            assert_eq!(
                es.iter()
                    .find(|e| e.name == "S")
                    .and_then(|e| e.metadata.get("linkage"))
                    .and_then(|v| v.as_str()),
                Some("internal"),
                "`static inline` is still internal",
            );
        }

        // §M5 — which PARAMETER the function hands back. `return b;` is index
        // 1. This carries a value THROUGH the function; an empty list reads as
        // "returns something of its own", which stops the trace.
        assert_eq!(pick.returns_args, vec![1]);
        assert_eq!(
            pubf.returns_args,
            Vec::<u32>::new(),
            "a literal is not a parameter"
        );

        // A call carries the line it is written on.
        let mut calls: Vec<CallEdge> = Vec::new();
        extract_calls(&tree, src, "a.c", &mut calls);
        let log = calls
            .iter()
            .find(|c| c.callee == "log_it")
            .expect("the call");
        assert_eq!(log.line_number, 2);
        assert_eq!(
            log.caller, "a.c::Pick",
            "attributed to the function it sits in"
        );
    }

    #[test]
    fn c_a_type_declaration_becomes_an_entity_of_the_right_kind() {
        // An enum and a struct are different kinds, and a consumer filters on
        // that. Reading an enum as a struct loses its variants from every
        // question asked about enums, silently — the entity is still there.
        let src = "enum Color { RED, GREEN };\n\
                   struct Point { int x; int y; };\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "a.c", &mut es);

        let color = es.iter().find(|e| e.name == "Color").expect("the enum");
        assert_eq!(
            color.entity_type,
            EntityKind::Enum,
            "an enum is not a struct"
        );
        assert_eq!(color.line_number, 1);
        assert!(
            color.metadata.contains_key("variants"),
            "{:?}",
            color.metadata
        );

        let point = es.iter().find(|e| e.name == "Point").expect("the struct");
        assert_eq!(point.entity_type, EntityKind::Struct);
        assert_eq!(
            point.line_number, 2,
            "the second declaration, not the first"
        );
    }

    #[test]
    fn c_extract_entities() {
        let src = r#"
struct Point { int x; int y; };
int add(int a, int b) { return a + b; }
int main(void) { return 0; }
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        assert!(entities.iter().any(|e| e.name == "add"));
        assert!(entities.iter().any(|e| e.name == "main"));
        assert!(entities.iter().any(|e| e.name == "Point"));
    }

    #[test]
    fn c_extract_imports() {
        let src = r#"
#include <stdio.h>
#include "local.h"
"#;
        let tree = parse(src);
        let mut deps = Vec::new();
        extract_imports(&tree, src, "a.c", &mut deps);
        assert!(deps.iter().any(|d| d.target == "stdio.h"));
        assert!(deps.iter().any(|d| d.target == "local.h"));
    }

    #[test]
    fn c_m8_struct_field_tracked() {
        let src = "struct P { int user; };\nvoid f(int req) {\n    struct P ctx;\n    ctx.user = req;\n    log(ctx.user);\n}\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        let f = entities.iter().find(|e| e.name == "f").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable == "ctx.user")
            .expect("ctx.user tracked");
        assert_eq!(chain.def_line, 4);
        assert_eq!(chain.use_lines, vec![5]);
    }

    #[test]
    fn c_m5_returns_arg_bare_identifier() {
        let src = "int id(int x) { return x; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        let f = entities.iter().find(|e| e.name == "id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn c_m5_returns_arg_second_param() {
        let src = "int pick(int a, int b) { return b; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(f.returns_args, vec![1]);
    }

    #[test]
    fn c_m5_returns_both_alternate_params() {
        let src = "int pick(int a, int b) { if (a) { return b; } return a; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        let f = entities.iter().find(|e| e.name == "pick").unwrap();
        assert_eq!(
            f.returns_args,
            vec![0, 1],
            "both directly-returned params recorded, sorted"
        );
    }

    #[test]
    fn c_m5_no_returns_arg_when_transformed() {
        let src = "int dbl(int x) { return x * 2; }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);
        let f = entities.iter().find(|e| e.name == "dbl").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn c_enum_variants_and_struct_fields_in_metadata() {
        let src = r#"
enum Color { Red, Green, Blue };
struct Point { int x; int y; };
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "a.c", &mut entities);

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
        assert_eq!(fields, vec!["x", "y"]);
    }

    #[test]
    fn c_extract_calls() {
        let src = r#"
int main(void) { printf("hi"); return 0; }
"#;
        let tree = parse(src);
        let mut calls = Vec::new();
        extract_calls(&tree, src, "a.c", &mut calls);
        assert!(calls.iter().any(|c| c.callee == "printf"));
    }
}
