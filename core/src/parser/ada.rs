//! Ada-specific tree-sitter extraction.
//!
//! Minimal extractor modelled on `go.rs`. Extracts subprogram bodies
//! (procedures/functions) and package declarations/bodies as entities,
//! `with_clause` statements as import dependencies, and
//! `procedure_call_statement` / `function_call` expressions as call edges.
//! State-flow / FFI extraction is out of scope.
//!
//! Node kinds in `tree-sitter-ada 0.1`:
//! - `subprogram_body` with child `procedure_specification` or
//!   `function_specification`; the name is an `identifier` child of the spec.
//! - `package_body` and `package_declaration` have a direct `identifier` child
//!   for the package name.
//! - `with_clause` contains a `selected_component` or `identifier` for the
//!   imported unit name.
//! - `procedure_call_statement` has an `identifier` or `selected_component`
//!   for the callee.
//! - `function_call` is not always emitted as a distinct node in the probed
//!   grammar; many function calls appear parsed as `name` / identifier inside
//!   an expression. We therefore additionally scan `procedure_call_statement`
//!   and skip synthesising function-call edges for now (revisit when grammar
//!   exposes them explicitly).

use super::{node_text, qualified_name, walk_tree};
use crate::models::{
    ArgumentFlow, BodyFeatures, CallEdge, Dependency, DependencyStrength, DependencyType, Entity,
    EntityKind, LoopSpan, UseDefChain, Visibility,
};
use crate::parser::parents::Up;

/// First direct child of `node` (named or not) whose kind is one of `kinds`.
fn first_child_of_kind<'a>(
    node: tree_sitter::Node<'a>,
    kinds: &[&str],
) -> Option<tree_sitter::Node<'a>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .find(|&child| kinds.contains(&child.kind()));
    found
}

/// Recover the callable name from an Ada spec node (procedure_specification or
/// function_specification).
fn spec_name<'a>(spec: tree_sitter::Node<'a>, source: &'a str) -> Option<String> {
    spec_name_and_unit(spec, source).map(|(name, _)| name)
}

/// The name a subprogram spec declares, and the unit a dotted name puts it in.
///
/// `procedure Aaa_Tests.Processes.Run is` is a child unit: `Run`, in
/// `Aaa_Tests.Processes`. `function "+" (Left, Right : Block) return Block` is
/// an operator, named `"+"`. Reading an `identifier` alone, neither had an
/// entity: the child procedure's calls belonged to its file, out of reach of
/// what its parent declares, and every call of a user operator to nothing.
pub(crate) fn spec_name_and_unit(
    spec: tree_sitter::Node,
    source: &str,
) -> Option<(String, Option<String>)> {
    let named = first_child_of_kind(
        spec,
        &["identifier", "selected_component", "string_literal"],
    )?;
    let text = node_text(named, source).trim();
    if named.kind() == "selected_component" {
        let (unit, leaf) = text.rsplit_once('.')?;
        return Some((leaf.trim().to_string(), Some(unit.trim().to_string())));
    }
    Some((text.to_string(), None))
}

/// The scope a subprogram is filed under: the package around it, else the
/// unit its dotted name writes.
pub(crate) fn subprogram_scope(
    node: tree_sitter::Node,
    spec: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    find_enclosing_package_name(node, source)
        .or_else(|| spec_name_and_unit(spec, source)?.1)
        .or_else(|| the_child_unit_around(node, source))
}

/// The child unit a nested subprogram sits in: `procedure Check_Equality`
/// inside `procedure Aaa_Tests.Strings.Check_Vector_Equality` is in
/// `Aaa_Tests.Strings.Check_Vector_Equality`, and sees what that unit's
/// parents declare — `Assert` of `Aaa_Tests`.
fn the_child_unit_around(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut current = node.up();
    while let Some(parent) = current {
        if parent.kind() == "subprogram_body" {
            let spec = first_child_of_kind(
                parent,
                &["procedure_specification", "function_specification"],
            )?;
            if let (name, Some(unit)) = spec_name_and_unit(spec, source)? {
                return Some(format!("{unit}.{name}"));
            }
        }
        current = parent.up();
    }
    None
}

/// Find the enclosing package name (body or declaration) for a node, if any.
/// Also used by `metrics::cyclomatic` so metric keys are built from the SAME
/// scope the entity extractor uses — the two must agree or the
/// metrics-by-entity join silently misses.
pub(crate) fn find_enclosing_package_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut current = node.up();
    while let Some(parent) = current {
        if parent.kind() == "package_body" || parent.kind() == "package_declaration" {
            // A DOTTED NAME IS A NAME. `package body Util.Streams.Buffered.Parts`
            // hangs a `selected_component` where a one-word package hangs an
            // `identifier`, and Ada names almost every real package that way:
            // looking only for the identifier left every subprogram of a
            // hierarchical package with NO package scope at all — 2 458 of
            // ada-util's entities were `file::Name`, so `same_ada_package` and
            // every `with`-based visibility rule had nothing to compare.
            if let Some(ident) = first_child_of_kind(parent, &["identifier", "selected_component"])
            {
                return Some(node_text(ident, source).to_string());
            }
        }
        current = parent.up();
    }
    None
}

/// Find the enclosing subprogram (caller) qualified name for a node.
fn find_enclosing_subprogram_qualified(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> Option<String> {
    let mut current = node.up();
    while let Some(parent) = current {
        if WRITES_A_SUBPROGRAM.contains(&parent.kind()) {
            let spec = first_child_of_kind(
                parent,
                &["procedure_specification", "function_specification"],
            )?;
            let name = spec_name(spec, source)?;
            let pkg = subprogram_scope(parent, spec, source);
            return Some(qualified_name(file_path, pkg.as_deref(), &name));
        }
        current = parent.up();
    }
    None
}

/// The declarations whose text holds calls a subprogram makes or promises: a
/// body, an expression function — `function Is_Valid (This : Holder) return
/// Boolean is (not This.Is_Empty)` — and a declaration's contract, `with Pre
/// => not From.Is_Empty`. Filed under the spec's file and no subprogram, the
/// calls of the last two had no package to see anything from.
const WRITES_A_SUBPROGRAM: &[&str] = &[
    "subprogram_body",
    "expression_function_declaration",
    "subprogram_declaration",
    "null_procedure_declaration",
];

/// Enumeration-literal names for a `full_type_declaration` whose definition is
/// an `enumeration_type_definition`, as JSON objects `{ "name": "...", "arity":
/// "unit" }`. Ada enumeration literals are always unit (no payload). Stored in
/// the entity's `metadata["variants"]`, mirroring the Rust parser so a consumer
/// gets the full literal set STRUCTURALLY rather than re-parsing a possibly
/// truncated `source_snippet`. Returns empty if the definition is not an
/// enumeration type.
fn ada_enum_literals(type_decl: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(def) = first_child_of_kind(type_decl, &["enumeration_type_definition"]) else {
        return out;
    };
    let mut cursor = def.walk();
    for child in def.named_children(&mut cursor) {
        // Enumeration literals are `identifier`s (or `character_literal`s).
        if matches!(child.kind(), "identifier" | "character_literal") {
            let name = node_text(child, source).to_string();
            out.push(serde_json::json!({ "name": name, "arity": "unit" }));
        }
    }
    out
}

/// Record-component names for a `full_type_declaration` whose definition is a
/// `record_type_definition` (`record_type_definition` → `record_definition` →
/// `component_list` → `component_declaration`+). Each `component_declaration`
/// lists one or more component `identifier`s before the `:` (e.g. `A, B : T`).
/// Stored in `metadata["fields"]` as a JSON array of strings. Returns empty if
/// the definition is not a record type.
fn ada_record_fields(type_decl: tree_sitter::Node, source: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Some(rec_def) = first_child_of_kind(type_decl, &["record_type_definition"]) else {
        return out;
    };
    let Some(record) = first_child_of_kind(rec_def, &["record_definition"]) else {
        return out;
    };
    let Some(comp_list) = first_child_of_kind(record, &["component_list"]) else {
        return out;
    };
    let mut list_cursor = comp_list.walk();
    for comp in comp_list.named_children(&mut list_cursor) {
        if comp.kind() != "component_declaration" {
            continue;
        }
        // The component name(s) are the direct `identifier` children; the type
        // sits inside `component_definition` and any default in `expression`.
        let mut comp_cursor = comp.walk();
        for child in comp.children(&mut comp_cursor) {
            if child.kind() == "identifier" {
                out.push(serde_json::Value::String(
                    node_text(child, source).to_string(),
                ));
            }
        }
    }
    out
}

/// Extract subprogram and package entities from an Ada parse tree.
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

/// Per-node visitor behind the focused extractor — also dispatched by the
/// single-pass [`extract_core_facts`] traversal so each fact family keeps
/// exactly one implementation.
pub(crate) fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    let entity = ada_callable_entity(node, source, file_path)
        .or_else(|| ada_named_entity(node, source, file_path));
    if let Some(entity) = entity {
        entities.push(entity);
    }
}

/// Every Ada node that declares something a call can reach.
fn ada_callable_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    match node.kind() {
        "subprogram_body" => ada_subprogram_entity(node, source, file_path),
        // AN EXPRESSION FUNCTION IS A DECLARATION. `function Is_File_Excluded
        // (R : Filter_Result) return Boolean is (…);` is Ada 2012's one-line
        // form, and nothing was recorded for it — so every call to one looked
        // for a declaration that did not exist.
        "subprogram_declaration" | "expression_function_declaration" => {
            ada_declared_subprogram_entity(node, source, file_path)
        }
        "generic_instantiation" if instantiates_a_subprogram(node, source) => {
            ada_named_subprogram_entity(node, source, file_path)
        }
        "subprogram_renaming_declaration" | "formal_subprogram_declaration" => {
            ada_renamed_subprogram_entity(node, source, file_path)
        }
        "entry_declaration" | "entry_body" => ada_entry_entity(node, source, file_path),
        _ => None,
    }
}

/// Every Ada node that declares a package or a type.
///
/// A PROTECTED TYPE AND A TASK TYPE ARE TYPES. `Into.Buffer.Enqueue (Item)`
/// reaches an entry through the component `Buffer`, whose type is `protected
/// type Protected_Fifo`, and nothing was recorded under that name — so the
/// package declaring the entry could not be found.
fn ada_named_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    match node.kind() {
        "package_body" | "package_declaration" => ada_package_entity(node, source, file_path),
        "full_type_declaration" => ada_type_entity(node, source, file_path),
        "private_type_declaration"
        | "incomplete_type_declaration"
        | "protected_type_declaration"
        | "task_type_declaration" => ada_named_type_entity(node, source, file_path),
        _ => None,
    }
}

/// Build an Ada entity with the fields every kind shares: position and
/// snippet, Public visibility, and no metadata, body features or parameters
/// until the caller adds them for its kind.
fn make_ada_entity(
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
        parameters: Vec::new(),
        returns_args: Vec::new(),
    }
}

/// The entity of a `subprogram_body`: a Method inside a package, a Function
/// outside one, with its body features, parameters and pass-through returns.
fn ada_subprogram_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let spec = first_child_of_kind(node, &["procedure_specification", "function_specification"])?;
    let name = spec_name(spec, source)?;
    let pkg = subprogram_scope(node, spec, source);
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    let kind = if pkg.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    let body_features = Some(extract_ada_body_features(node, &name, source));
    let returns_args = extract_ada_returns_args(node, source);
    let mut entity = make_ada_entity(name, qname, kind, file_path, node, source);
    entity.body_features = body_features;
    entity.parameters = extract_ada_parameters(node, source);
    entity.returns_args = returns_args;
    Some(entity)
}

/// The entity of a subprogram a spec declares by RENAMING another.
///
/// `function To_Upper_Case (…) return String renames TR.To_Upper_Case;` is how
/// `Util.Strings.Transforms` offers what its inner instantiation computes, and
/// it is the only declaration of that name in the package. Reading only bodies
/// and specs missed every call written against one.
fn ada_renamed_subprogram_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> Option<Entity> {
    // A GENERIC FORMAL is declared the same way, one level down: `with
    // function To_Object (…) is <>;` is the only declaration of that name the
    // generic has, and every call to it inside the generic names it.
    let holder =
        first_child_of_kind(node, &["formal_concrete_subprogram_declaration"]).unwrap_or(node);
    let spec = first_child_of_kind(
        holder,
        &["procedure_specification", "function_specification"],
    )?;
    let name = spec_name(spec, source)?;
    let pkg = subprogram_scope(node, spec, source);
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    let kind = if pkg.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    Some(make_ada_entity(name, qname, kind, file_path, node, source))
}

/// Where a declaration says what its INITIALISER returns: `(line, type mark)`.
///
/// `Log : constant Logger := Create ("log");` names the one `Create` that
/// returns a `Logger`, and ada-util has thirty-seven of them. Ada allows two
/// subprograms to differ by their result type alone, so the declaration on the
/// left is the only thing that tells them apart — and it is written, three
/// characters from the call.
pub(crate) fn collect_initialised_types(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "object_declaration" {
            return;
        }
        let text = node_text(node, source);
        if !text.contains(":=") {
            return; // declared and not initialised: nothing is called here
        }
        let Some(mark) = written_type_mark(node, source) else {
            return;
        };
        found.push((crate::parser::call_site_line(node), mark));
    });
    found
}

/// Every type that DERIVES from another: `(the type, the type it extends)`.
///
/// `type Output_Stream is new Util.Serialize.IO.Output_Stream with private;`
/// inherits every primitive operation of its parent, and `Stream.Write (…)`
/// on a variable of the derived type reaches one of them — declared in the
/// parent's package and nowhere else.
///
/// **A type may have SEVERAL parents and the pair repeats for each.** Ada
/// writes them with `and`: `is new Print_Stream and IO.Output_Stream with
/// private` derives from one type and implements an interface, and the call
/// may reach either. An interface derives the same way — `is limited
/// interface and Util.Streams.Output_Stream` — and `Util.Streams::Write` is
/// two of those steps away from the type the source writes.
///
/// **A private extension is a derivation.** `is new P with private` is its own
/// declaration in the grammar, not a `derived_type_definition`, and reading
/// only the second kind missed every type whose parent a package hides — which
/// is how a library writes them.
pub(crate) fn collect_derived_types(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let Some(ident) = first_child_of_kind(node, &["identifier"]) else {
            return;
        };
        let named = node_text(ident, source).to_string();
        for parent in parents_written(node, source) {
            found.push((named.clone(), parent));
        }
    });
    found
}

/// Every type mark one declaration derives from, in the order written.
fn parents_written(node: tree_sitter::Node, source: &str) -> Vec<String> {
    if node.kind() == "private_extension_declaration" {
        return marks_after(node, source, "new");
    }
    // A SUBTYPE IS ITS BASE TYPE for every operation. `subtype Ref is IR.Ref;`
    // inside a generic is how Ada re-exports a type from the instantiation it
    // wraps, and a call on a `Ref` reaches a primitive declared two packages
    // away — reachable only by following that one line.
    if node.kind() == "subtype_declaration" {
        return marks_after(node, source, "is");
    }
    if node.kind() != "full_type_declaration" {
        return Vec::new();
    }
    if let Some(derived) = first_child_of_kind(node, &["derived_type_definition"]) {
        return marks_after(derived, source, "new");
    }
    match first_child_of_kind(node, &["interface_type_definition"]) {
        Some(interfaces) => marks_after(interfaces, source, "interface"),
        None => Vec::new(),
    }
}

/// The type marks written after a keyword, as direct children.
///
/// Direct children only: a `with record … end record` that follows holds the
/// component names, and they are not parents.
fn marks_after(node: tree_sitter::Node, source: &str, keyword: &str) -> Vec<String> {
    let mut walker = node.walk();
    node.children(&mut walker)
        .skip_while(|child| child.kind() != keyword)
        .filter(|child| matches!(child.kind(), "selected_component" | "identifier"))
        .map(|child| node_text(child, source).to_string())
        .collect()
}

/// Does this instantiation declare a subprogram rather than a package?
fn instantiates_a_subprogram(node: tree_sitter::Node, source: &str) -> bool {
    let text = node_text(node, source).trim_start().to_ascii_lowercase();
    text.starts_with("procedure") || text.starts_with("function")
}

/// The entity of a subprogram made by instantiating a generic.
///
/// `procedure Free is new Ada.Unchecked_Deallocation (…);` declares `Free`,
/// and nothing else in the tree does — 64 of ada-util's calls named something
/// muundo had never heard of because the declaration is an instantiation and
/// not a body.
fn ada_named_subprogram_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> Option<Entity> {
    let ident = node.child_by_field_name("name")?;
    let written = node_text(ident, source);
    // A LIBRARY-LEVEL INSTANTIATION WRITES ITS WHOLE PATH. `procedure
    // Util.Encoders.KDF.PBKDF2_HMAC_SHA256 is new …;` is a compilation unit of
    // its own, and no package encloses it — so the prefix is the package and
    // the last segment is the name a caller writes.
    let (pkg, name) = match written.rsplit_once('.') {
        Some((prefix, leaf)) => (Some(prefix.to_string()), leaf.to_string()),
        None => (
            find_enclosing_package_name(node, source),
            written.to_string(),
        ),
    };
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    let kind = if pkg.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    Some(make_ada_entity(name, qname, kind, file_path, node, source))
}

/// The entity of a type a spec NAMES and does not show.
///
/// `type Logger is tagged private;` declares the type every client of the
/// package writes, and the full declaration that follows is hidden below
/// `private` — often in another file. Reading only the full one meant `Log :
/// Logger` named a type muundo had never heard of, so it could not say which
/// package `Log.Info (…)` reaches.
///
/// It carries no fields and no variants: a private type shows none, which is
/// the point of it.
fn ada_named_type_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let ident = first_child_of_kind(node, &["identifier"])?;
    let name = node_text(ident, source).to_string();
    let pkg = find_enclosing_package_name(node, source);
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    Some(make_ada_entity(
        name,
        qname,
        EntityKind::Class,
        file_path,
        node,
        source,
    ))
}

/// The entity of a subprogram DECLARED in a spec and given no body here.
///
/// A `.ads` writes `function Curl_Easy_Strerror (Code : CURL_Code) return
/// Chars_Ptr;` and, right after, `pragma Import (C, …)`. There is no body
/// anywhere in the tree and muundo saw no declaration either, so 403 of
/// ada-util's calls named something it had never heard of.
///
/// A subprogram that also has a body is declared TWICE, once per file; the
/// resolver prefers the body — see `one_ada_declaration`.
fn ada_declared_subprogram_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
) -> Option<Entity> {
    let spec = first_child_of_kind(node, &["procedure_specification", "function_specification"])?;
    let name = spec_name(spec, source)?;
    let pkg = subprogram_scope(node, spec, source);
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    let kind = if pkg.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    let mut entity = make_ada_entity(name, qname, kind, file_path, node, source);
    entity.parameters = extract_ada_parameters(node, source);
    Some(entity)
}

/// A protected `entry` is a declaration a call can reach.
///
/// `entry Enqueue (Item : in Element_Type);` inside a protected type is how
/// Ada writes an operation that may block, and nothing was extracted for it —
/// so `Into.Buffer.Enqueue (…)` looked for a declaration that did not exist.
/// The spec writes the name under an `entry_name` field and the body writes it
/// as a plain identifier.
fn ada_entry_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let ident = node
        .child_by_field_name("entry_name")
        .or_else(|| first_child_of_kind(node, &["identifier"]))?;
    let name = node_text(ident, source).to_string();
    let pkg = find_enclosing_package_name(node, source);
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    let kind = if pkg.is_some() {
        EntityKind::Method
    } else {
        EntityKind::Function
    };
    let mut entity = make_ada_entity(name, qname, kind, file_path, node, source);
    entity.parameters = extract_ada_parameters(node, source);
    Some(entity)
}

/// The Module entity of a `package_body` / `package_declaration`, qualified by
/// the file alone.
fn ada_package_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let ident = first_child_of_kind(node, &["identifier"])?;
    let name = node_text(ident, source).to_string();
    let qname = qualified_name(file_path, None, &name);
    Some(make_ada_entity(
        name,
        qname,
        EntityKind::Module,
        file_path,
        node,
        source,
    ))
}

/// The entity of a `full_type_declaration` that defines an enumeration (Enum,
/// with its literals) or a record (Class, with its components). Any other
/// type definition yields `None`.
fn ada_type_entity(node: tree_sitter::Node, source: &str, file_path: &str) -> Option<Entity> {
    let ident = first_child_of_kind(node, &["identifier"])?;
    let name = node_text(ident, source).to_string();
    let variants = ada_enum_literals(node, source);
    let fields = ada_record_fields(node, source);
    // Only create an entity for the enum/record cases; other type
    // definitions (derived, array, access, …) are skipped to keep
    // the type-entity set tight.
    // EVERY TYPE DECLARATION NAMES A TYPE. Only enums and records used to
    // become entities, so `type Output_Stream is new … with private;` — a
    // derived type, which is how Ada writes most of its hierarchies — declared
    // nothing muundo could see, and `Stream : in out Output_Stream` then named
    // a type it had never heard of. 116 of ada-util's calls.
    let kind = if !variants.is_empty() {
        EntityKind::Enum
    } else {
        EntityKind::Class
    };
    let pkg = find_enclosing_package_name(node, source);
    let qname = qualified_name(file_path, pkg.as_deref(), &name);
    let mut entity = make_ada_entity(name, qname, kind, file_path, node, source);
    if !variants.is_empty() {
        entity
            .metadata
            .insert("variants".to_string(), serde_json::Value::Array(variants));
    }
    if !fields.is_empty() {
        entity
            .metadata
            .insert("fields".to_string(), serde_json::Value::Array(fields));
    }
    Some(entity)
}

/// §M7 — Ada: package-level variable use-def chains.
///
/// Ada's module equivalent is the package. A variable declared at the
/// top of a `package_body` (outside any subprogram) is package-scope.
/// This scans `package_body`'s direct children for `object_declaration`
/// and records every subsequent identifier use.
pub fn extract_module_chains(
    tree: &tree_sitter::Tree,
    source: &str,
    chains: &mut Vec<crate::models::UseDefChain>,
) {
    let root = tree.root_node();
    let mut use_defs = AdaUseDefs::default();
    walk_tree(root, &mut |n| {
        // Only record object_declarations whose direct parent is a
        // `package_body` declarative part (package-level state).
        if n.kind() != "object_declaration" || !ada_object_is_package_level(n) {
            return;
        }
        use_defs.define_object(n, source);
    });
    if use_defs.defs.is_empty() {
        return;
    }
    walk_tree(root, &mut |n| use_defs.record_package_read(n, source));
    chains.extend(use_defs.into_chains());
}

/// True when an `object_declaration` sits directly in the declarative part of
/// a package body, specification or declaration — package-level state rather
/// than a subprogram's local.
fn ada_object_is_package_level(decl: tree_sitter::Node) -> bool {
    let Some(part) = decl.up() else {
        return false;
    };
    matches!(
        part.kind(),
        "non_empty_declarative_part" | "declarative_part"
    ) && part
        .up()
        .map(|pp| {
            matches!(
                pp.kind(),
                "package_body" | "package_specification" | "package_declaration"
            )
        })
        .unwrap_or(false)
}

/// Definitions and reads collected for one Ada use-def scope — a subprogram
/// body, or the package-level objects of a whole file — and turned into chains
/// at the end. Names are matched case-insensitively and stored under the
/// casing of their first definition, because Ada identifiers are.
#[derive(Default)]
struct AdaUseDefs {
    /// First definition line of each name or dotted path.
    defs: std::collections::HashMap<String, u32>,
    /// §M5 — what each definition was built FROM, keyed like `defs`.
    def_sources: std::collections::HashMap<String, Vec<String>>,
    /// Every line a defined name is read on.
    uses: std::collections::HashMap<String, Vec<u32>>,
}

impl AdaUseDefs {
    /// One node of a subprogram-body walk: define declared objects and
    /// assignment targets, record reads of names and paths already defined.
    fn visit_local(
        &mut self,
        n: tree_sitter::Node,
        n_parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        match n.kind() {
            "object_declaration" => self.define_object(n, source),
            "assignment_statement" => self.define_assignment(n, source),
            // §M8 — `selected_component` (`Rec.Field`) uses.
            "selected_component" => self.record_path_read(n, n_parent, source),
            "identifier" => self.record_local_read(n, n_parent, source),
            _ => {}
        }
    }

    /// Define every name of an `object_declaration` at its line.
    ///
    /// `X : T := Expr;` or `X, Y : T;`. Names are the first
    /// `defining_identifier_list` / `identifier` children.
    /// §M5 — the initialiser is the declaration's `expression` child, shared by
    /// every name it introduces; a declaration without one contributes nothing.
    fn define_object(&mut self, n: tree_sitter::Node, source: &str) {
        let sources = first_child_of_kind(n, &["expression"])
            .map(|e| ada_def_sources(e, source))
            .unwrap_or_default();
        let line = n.start_position().row as u32 + 1;
        crate::parser::define_with_sources(
            &mut self.defs,
            &mut self.def_sources,
            sources,
            |found| {
                collect_ada_declared_names(n, source, line, found);
            },
        );
    }

    /// Define the target of an `assignment_statement` — a plain identifier or,
    /// §M8, a dotted path (`Rec.Field := X;`) — with what follows `:=`.
    fn define_assignment(&mut self, n: tree_sitter::Node, source: &str) {
        // Shape: (assignment_statement target: ... expression: ...).
        let Some(target) = first_child_of_kind(
            n,
            &["identifier", "selected_component", "indexed_component"],
        ) else {
            return;
        };
        let Some(name) = ada_assignment_target_name(target, source) else {
            return;
        };
        // §M5 — what follows `:=`, kept for the FIRST definition of
        // the target (matching `or_insert`).
        let sources = first_child_of_kind(n, &["expression"])
            .map(|e| ada_def_sources(e, source))
            .unwrap_or_default();
        if !self.defs.contains_key(&name) && !sources.is_empty() {
            self.def_sources.insert(name.clone(), sources);
        }
        self.defs
            .entry(name)
            .or_insert(n.start_position().row as u32 + 1);
    }

    /// Record the outermost `selected_component` path as a read when that path
    /// was defined, skipping assignment targets and callee names.
    fn record_path_read(
        &mut self,
        n: tree_sitter::Node,
        n_parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        if let Some(parent) = n_parent {
            if ada_selected_component_is_not_a_read(n, parent) {
                return;
            }
        }
        let Some(path) = ada_dotted_path(n, source) else {
            return;
        };
        // Case-insensitive lookup.
        if let Some(canon) = self.canonical_name(&path) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(canon).or_default().push(line);
        }
    }

    /// Record a body identifier as a read of a defined name, unless it sits in
    /// a declaration position.
    fn record_local_read(
        &mut self,
        n: tree_sitter::Node,
        n_parent: Option<tree_sitter::Node>,
        source: &str,
    ) {
        if let Some(parent) = n_parent {
            // Skip def positions.
            if ada_identifier_is_declaration_name(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if !is_ada_identifier(text) {
            return;
        }
        // Case-insensitive lookup against defs; store under the canonical
        // (first-seen) casing.
        if let Some(canonical) = self.canonical_name(text) {
            let line = n.start_position().row as u32 + 1;
            self.uses.entry(canonical).or_default().push(line);
        }
    }

    /// Record a file-wide identifier as a read of a package-level object,
    /// unless it sits in a declaration position or on the object's own
    /// definition line.
    fn record_package_read(&mut self, n: tree_sitter::Node, source: &str) {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            if ada_identifier_is_declaration_name(n, parent) {
                return;
            }
        }
        let text = node_text(n, source);
        if !is_ada_identifier(text) {
            return;
        }
        let Some(canon) = self.canonical_name(text) else {
            return;
        };
        let line = n.start_position().row as u32 + 1;
        if self.defs.get(&canon).copied() == Some(line) {
            return;
        }
        self.uses.entry(canon).or_default().push(line);
    }

    /// The defined name equal to `name` ignoring ASCII case, in the casing it
    /// was defined with.
    fn canonical_name(&self, name: &str) -> Option<String> {
        self.defs
            .keys()
            .find(|k| k.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// The chains, ordered by definition line then name, each with its read
    /// lines sorted and de-duplicated.
    fn into_chains(self) -> Vec<UseDefChain> {
        super::use_def_chains_from_maps(self.defs, self.def_sources, self.uses)
    }
}

/// The name an assignment target defines: a valid identifier, or the dotted
/// path of a `selected_component`. `None` for anything else, such as an
/// `indexed_component`.
fn ada_assignment_target_name(target: tree_sitter::Node, source: &str) -> Option<String> {
    match target.kind() {
        "identifier" => {
            let name = node_text(target, source);
            is_ada_identifier(name).then(|| name.to_string())
        }
        // §M8 — `Rec.Field := X;`.
        "selected_component" => ada_dotted_path(target, source),
        _ => None,
    }
}

/// True when an `identifier` whose parent is `parent` is a declared name, not
/// a read: an object's name (flat or in an identifier list), or the name of a
/// procedure / function specification.
fn ada_identifier_is_declaration_name(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        "object_declaration" | "defining_identifier_list" | "identifier_list" => true,
        "procedure_specification" | "function_specification" => {
            first_child_of_kind(parent, &["identifier"])
                .map(|c| c.id() == n.id())
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// True when a `selected_component` whose parent is `parent` is not a read of
/// its path: an inner segment of a longer path (only the outermost counts),
/// the target of an assignment, or the callee of a call.
fn ada_selected_component_is_not_a_read(n: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    match parent.kind() {
        // Outermost only.
        "selected_component" => true,
        // Skip if it is the LHS of an assignment_statement.
        "assignment_statement" => first_child_of_kind(
            parent,
            &["identifier", "selected_component", "indexed_component"],
        )
        .map(|t| t.id() == n.id())
        .unwrap_or(false),
        // Skip if used as the callee of a procedure/function call.
        "procedure_call_statement" | "function_call" => {
            first_child_of_kind(parent, &["identifier", "selected_component"])
                .map(|f| f.id() == n.id())
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// Extract `with Foo.Bar;` clauses as dependency edges.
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
    if node.kind() == "with_clause" {
        if let Some(unit) = first_child_of_kind(node, &["selected_component", "identifier"]) {
            let target = node_text(unit, source).to_string();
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

/// Extract procedure-call and function-call edges.
pub fn extract_calls(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    call_edges: &mut Vec<CallEdge>,
) {
    walk_tree(tree.root_node(), &mut |node| {
        call_node(node, source, file_path, call_edges);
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
) {
    if node.kind() != "procedure_call_statement" && node.kind() != "function_call" {
        return;
    }
    // AN ATTRIBUTE IS NOT A CALL. `Scope_Type'Image (Scope)` parses as a
    // `function_call` whose first identifier is the TYPE, so muundo published
    // a call to `Scope_Type` — a type, called nowhere. `'Image`, `'Value`,
    // `'Access` and the rest are the language's, not this tree's, and naming
    // the type instead of the attribute is the worst of both.
    if first_child_of_kind(node, &["tick"]).is_some() {
        return;
    }
    // NOR IS AN INSTANTIATION. `procedure Other is new Pkg.Basic (Basic);`
    // parses its template as a `function_call`; it names a generic unit and
    // calls nothing.
    if has_ancestor(node, "generic_instantiation") {
        return;
    }
    let callee_node = first_child_of_kind(node, &["identifier", "selected_component"]);
    let callee = match callee_node {
        Some(n) => node_text(n, source).to_string(),
        None => return,
    };
    let caller = find_enclosing_subprogram_qualified(node, source, file_path)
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

/// Every operator an expression writes, with the plain names on either side:
/// `(caller, operator, line, left, right)`. `Text := Text + Ks.Subkey (I)`
/// gives `"+"`, `Text` and nothing — the right is not a plain name.
///
/// An operator is a call only where the tree declares it for the operands'
/// type, `function "+" (Left, Right : Block) return Block`; the resolver
/// decides that from the names' written types, and makes no edge otherwise.
pub(crate) fn collect_operators(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
) -> Vec<super::AdaOperatorUse> {
    // `and`, `or` and `xor` are words the grammar leaves unnamed, between the
    // two relations they join; the others are nodes of their own.
    const OPERATORS: &[&str] = &[
        "binary_adding_operator",
        "multiplying_operator",
        "relational_operator",
        "unary_adding_operator",
        "and",
        "or",
        "xor",
    ];
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |expression| {
        // Read once: an expression of n operators would otherwise read its
        // n children again for each of them.
        let mut every = expression.walk();
        let children: Vec<tree_sitter::Node> = expression.children(&mut every).collect();
        for (at, node) in children.iter().enumerate() {
            if OPERATORS.contains(&node.kind()) {
                push_one_operator(&children, at, source, file_path, &mut found);
            }
        }
    });
    found
}

/// One operator use, `siblings[at]`, with the plain names on either side: the
/// nearest named sibling before it and after it.
fn push_one_operator(
    siblings: &[tree_sitter::Node],
    at: usize,
    source: &str,
    file_path: &str,
    found: &mut Vec<super::AdaOperatorUse>,
) {
    let node = siblings[at];
    let plain = |n: Option<&tree_sitter::Node>| n.and_then(|n| a_plain_name(*n, source));
    let left = if node.kind() == "unary_adding_operator" {
        None
    } else {
        plain(siblings[..at].iter().rev().find(|s| s.is_named()))
    };
    let right = plain(siblings[at + 1..].iter().find(|s| s.is_named()));
    if left.is_none() && right.is_none() {
        return;
    }
    let caller = find_enclosing_subprogram_qualified(node, source, file_path)
        .unwrap_or_else(|| format!("{}::<module>", file_path));
    found.push((
        caller,
        format!(
            "\"{}\"",
            node_text(node, source).trim().to_ascii_lowercase()
        ),
        super::call_site_line(node),
        left,
        right,
    ));
}

/// The one name a `term` is — `Text`, or a path to a component,
/// `Left.Denominator` — or the name itself.
fn a_plain_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let inner = if node.kind() == "term" && node.named_child_count() == 1 {
        node.named_child(0)?
    } else {
        node
    };
    if matches!(inner.kind(), "identifier" | "selected_component") {
        return Some(node_text(inner, source).split_whitespace().collect());
    }
    an_indexed_name(inner, source)
}

/// `List (I)` or `To_Fixed'Result (I)`: the name or the function result an
/// operand indexes, written `List[]` or `To_Fixed'Result[]` for the resolver
/// to type as the array's element.
fn an_indexed_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    if node.kind() != "function_call" {
        return None;
    }
    let text: String = node_text(node, source).split_whitespace().collect();
    let (prefix, _) = text.split_once('(')?;
    let name = prefix.strip_suffix("'Result").unwrap_or(prefix);
    let plain = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    plain.then(|| format!("{prefix}[]"))
}

/// Every array type a file declares, with its component type: `type Fixed is
/// array (Index range <>) of Element;` — a generic's formal one included.
pub(crate) fn collect_array_types(source: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let flat: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    for part in flat.split("type ").skip(1) {
        let Some((name, rest)) = part.split_once(" is array ") else {
            continue;
        };
        if !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let Some((_, after)) = rest.split_once(") of ") else {
            continue;
        };
        let component = after
            .trim_start_matches("aliased ")
            .split([';', ' '])
            .next()
            .unwrap_or_default();
        if !component.is_empty() {
            found.push((name.to_string(), component.to_string()));
        }
    }
    found
}

/// Every bare name that MIGHT be a parameterless call, with the subprogram it
/// sits in and the line it is written on.
///
/// Ada writes a parameterless call as a bare name — `Len := Get_Length;`,
/// `Data := Curl_Easy_Init;` — and an identifier alone is indistinguishable
/// from a variable read. GNAT's cross-references say 76 of ada-util's 1 975
/// call sites are written that way, and muundo saw none of them.
///
/// So BOTH readings are kept and the one that cannot be completed is dropped.
/// This half narrows the field to names the file does not declare as an
/// object; the analyser resolves what is left as a call and keeps only what
/// binds to a subprogram of this tree. A name that is neither — a type, a
/// constant from another package — reaches nothing and disappears, so no edge
/// is invented and no `undetermined` noise is added.
///
/// The object set is FILE-WIDE and not scope-exact: a name declared as an
/// object anywhere in the file kills the reading here too. That errs towards
/// silence, which is the safe half of the mistake.
pub(crate) fn collect_bare_names(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
) -> Vec<(String, String, u32, bool)> {
    let objects = collect_object_names(tree, source);
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(node.kind(), "identifier" | "selected_component") {
            return;
        }
        // IN A VALUE POSITION AND ALONE. A `term` holding three children is
        // `Natural'Last`, whose identifier is an attribute's prefix; one
        // holding a `function_call` is a call already extracted. `factor_not`
        // is `not X`, which is the same position with a word in front.
        let Some(parent) = node.up() else { return };
        if !matches!(parent.kind(), "term" | "factor_not") || parent.named_child_count() != 1 {
            return;
        }
        // NOR A GENERIC'S ACTUAL PARAMETER, NOR A PRAGMA'S ARGUMENT.
        // `procedure Test_Lt_Gt is new Test_Basic_Object (Test_Lt_Gt);` passes
        // a subprogram as a formal and `pragma Inline_Always (To_Unsigned_32)`
        // names one for the compiler; both name a subprogram and call nothing.
        if has_ancestor(node, "generic_instantiation") || has_ancestor(node, "pragma_g") {
            return;
        }
        let text = node_text(node, source);
        let Some(name) = candidate_name(text, &objects) else {
            return;
        };
        let caller = find_enclosing_subprogram_qualified(node, source, file_path)
            .unwrap_or_else(|| format!("{}::<module>", file_path));
        // PREFIXED when the name was cut out of `Obj.Name`. Ada reaches a
        // primitive operation that way with a `with` alone and no `use`,
        // which is a visibility the bare form does not have.
        let prefixed = name != text;
        found.push((
            caller,
            name.to_string(),
            super::call_site_line(node),
            prefixed,
        ));
    });
    found
}

/// Is one of this node's ancestors of that kind?
fn has_ancestor(node: tree_sitter::Node, kind: &str) -> bool {
    let mut at = node.up();
    while let Some(current) = at {
        if current.kind() == kind {
            return true;
        }
        at = current.up();
    }
    false
}

/// What a bare name would be calling, or `None` when it is not a call.
///
/// Two shapes. A NAME ALONE is a call unless the file declares an object of
/// that name — `Len := Get_Length;` against `Len := Total;`.
///
/// `Obj.Name` IS ALSO A CALL when `Obj` is an object: Ada's prefixed notation
/// makes `File.Is_Null` exactly `Is_Null (File)`, the receiver being the first
/// argument, so the name to resolve is the LEAF.
///
/// `Pkg.Thing` — the prefix naming no object — keeps its whole path: that is a
/// package-qualified call and the path is what resolves it. Three segments or
/// more is left alone: in `File.Value.Output` the call is `Value` and `Output`
/// is a field of what it returns, which is a chain this cannot read.
///
/// THE LEAF MAY STILL BE A COMPONENT. `Position.Data` and `Info.Test_Name`
/// have the same shape and are record components, declared in the package's
/// SPEC while the use is in its body — which a file-wide object set cannot
/// see. The analyser finishes the test against the companion spec's objects;
/// see `ada_parameterless_calls`.
fn candidate_name<'a>(
    text: &'a str,
    objects: &std::collections::HashSet<String>,
) -> Option<&'a str> {
    let segments: Vec<&str> = text.split('.').collect();
    match segments.as_slice() {
        [alone] => (!objects.contains(&alone.to_ascii_lowercase())).then_some(*alone),
        // A PREFIXED name KEEPS ITS PREFIX, however many segments it has.
        // `C.Describe` needs the type of `C` to find `Describe`, and returning
        // the leaf alone threw that away — so a parameterless call written
        // prefixed, which is most of how Ada calls a getter, reached only what
        // a bare name reaches. `H.Part.Deep` has three segments and reached
        // nothing at all.
        [.., leaf] => (!objects.contains(&leaf.to_ascii_lowercase())).then_some(text),
        [] => None,
    }
}

/// Every name this file declares as an object, lowercased — Ada ignores case.
pub(crate) fn collect_object_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> std::collections::HashSet<String> {
    let mut objects: std::collections::HashSet<String> = Default::default();
    walk_tree(tree.root_node(), &mut |node| {
        if DECLARES_AN_OBJECT.contains(&node.kind()) {
            for name in declared_object_names(node, source) {
                objects.insert(name.to_ascii_lowercase());
            }
        }
    });
    objects
}

/// Every object whose TYPE the source writes, with the region it holds in.
///
/// `Log : constant Util.Log.Loggers.Logger` is what tells `Log.Error (…)` that
/// the call reaches package `Util.Log.Loggers`. Ada scopes a subprogram by its
/// PACKAGE and not by a type, so what is recorded here is the type MARK as
/// written; the resolver turns it into a package.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !DECLARES_AN_OBJECT.contains(&node.kind()) {
            return;
        }
        let Some(region) = crate::parser::enclosing_region(
            node,
            &[
                "subprogram_body",
                "package_body",
                "package_declaration",
                "block_statement",
            ],
        ) else {
            return;
        };
        let Some(mark) = written_type_mark(node, source) else {
            return;
        };
        for name in declared_object_names(node, source) {
            found.push((region.0, region.1, name.to_string(), mark.clone()));
        }
    });
    found
}

/// The type an object declaration writes, as a dotted name.
///
/// `constant`, `in out`, `access` and an array bound all sit in the same node,
/// so the LAST dotted run of the declaration's text after the `:` is taken —
/// which is where Ada writes the type mark.
fn written_type_mark(node: tree_sitter::Node, source: &str) -> Option<String> {
    let text = node_text(node, source);
    let after = text.split_once(':')?.1;
    let after = after.split(":=").next()?;
    let after = after.split(['(', ')', ';']).next()?;
    // `Print_Stream'Class` NAMES `Print_Stream`. An attribute is written with
    // a tick and reading the last word gave `Class`, which is a type nothing
    // declares — 133 of ada-util's calls are on a class-wide parameter.
    let after = after.split('\'').next()?;
    let word = after
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .find(|part| !part.is_empty())?;
    let word = word.trim_matches('.');
    // `constant`, `aliased` and the mode words stand where a type would.
    const NOT_A_MARK: &[&str] = &["constant", "aliased", "access", "in", "out", "not", "null"];
    (!word.is_empty() && !NOT_A_MARK.contains(&word.to_ascii_lowercase().as_str()))
        .then(|| word.to_string())
}

/// The first ARGUMENT of every bare Ada call: `(line, name, the argument)`.
///
/// `Initialize (Factory, "samples/")` and `Factory.Initialize ("samples/")`
/// are the same call written two ways — Ada finds a primitive operation
/// through the type of its first parameter, and the prefixed spelling is
/// sugar for the other. muundo read the prefix and not the argument, so half
/// of how Ada is written went unanswered: 385 of ada-util's calls are bare.
///
/// POSITIONAL ONLY. `Q (Path => Factory)` names a formal, and which formal is
/// FIRST is not what the source writes there.
pub(crate) fn collect_first_arguments(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(node.kind(), "procedure_call_statement" | "function_call") {
            return;
        }
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let called = node_text(name, source);
        if called.contains('.') {
            return; // not bare: the prefix already says where to look
        }
        let Some(actual) = first_positional_actual(node, source) else {
            return;
        };
        found.push((
            crate::parser::call_site_line(node),
            called.to_string(),
            actual,
        ));
    });
    found
}

/// The identifier the first POSITIONAL argument starts with.
fn first_positional_actual(node: tree_sitter::Node, source: &str) -> Option<String> {
    let part = first_child_of_kind(node, &["actual_parameter_part"])?;
    let mut cursor = part.walk();
    let first = part
        .named_children(&mut cursor)
        .find(|c| c.kind() == "parameter_association")?;
    if first_child_of_kind(first, &["component_choice_list"]).is_some() {
        return None; // named: `Path => Factory`
    }
    let mut inner = first.walk();
    let mut stack: Vec<tree_sitter::Node> = first.named_children(&mut inner).collect();
    while let Some(at) = stack.first().copied() {
        // A DOTTED NAME IS A NAME. `To_Object (From.First)` passes a record
        // COMPONENT, and taking the first identifier read `From` and lost what
        // the call is actually about.
        if matches!(at.kind(), "identifier" | "selected_component") {
            return Some(node_text(at, source).to_string());
        }
        stack.remove(0);
        let mut deeper = at.walk();
        let children: Vec<tree_sitter::Node> = at.named_children(&mut deeper).collect();
        stack.splice(0..0, children);
    }
    None
}

/// Every record COMPONENT, under the type that holds it.
///
/// `Self.File.Openlog (File)` reaches a primitive of whatever `File` is, and
/// `File` is a component of the record `Self` is declared with. Recording a
/// component by its own name alone is not enough: a local variable called
/// `File` sits three lines above that call and wins the lookup.
pub(crate) fn collect_record_components(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "component_declaration" {
            return;
        }
        let Some(holder) = enclosing_type_name(node, source) else {
            return;
        };
        let Some(mark) = written_type_mark(node, source) else {
            return;
        };
        for name in declared_object_names(node, source) {
            found.push((holder.clone(), name.to_string(), mark.clone()));
        }
    });
    found
}

/// The name of the type declaration a node sits inside.
fn enclosing_type_name(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut at = node.up();
    while let Some(current) = at {
        if current.kind() == "full_type_declaration" {
            let ident = first_child_of_kind(current, &["identifier"])?;
            return Some(node_text(ident, source).to_string());
        }
        at = current.up();
    }
    None
}

/// Every LOCAL NAME this file gives another package.
///
/// `package Bool_Prop renames Util.Properties.Basic.Boolean_Property;` and
/// `package Mgr is new Util.Files.Rolling.File_Manager (…);` both introduce a
/// short name, and Ada code then writes `Bool_Prop.Get (…)` — which names a
/// package that does not exist under that spelling anywhere in the tree.
///
/// A generic instantiation is treated as a renaming of the generic. The
/// instance is a different package in the language; every subprogram it offers
/// is DECLARED in the generic, which is where a reader wants to land.
pub(crate) fn collect_package_aliases(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        let target = match node.kind() {
            "package_renaming_declaration" => node.child_by_field_name("package_name"),
            // `with package IO is new Util.Commands.IO (<>);` — a generic
            // FORMAL package. Inside the generic, `IO.Put (…)` names whatever
            // the formal stands for, and that is the generic it is new of.
            "formal_package_declaration" => node
                .child_by_field_name("generic_package_name")
                .and_then(|g| g.child_by_field_name("name").or(Some(g))),
            // `procedure Free is new Ada.Unchecked_Deallocation (…)` declares
            // a SUBPROGRAM, not a package: it is an entity of its own and
            // names nothing a call can be qualified by.
            "generic_instantiation" if instantiates_a_subprogram(node, source) => return,
            "generic_instantiation" => node
                .child_by_field_name("generic_name")
                .and_then(|g| g.child_by_field_name("name").or(Some(g))),
            _ => return,
        };
        // A FORMAL PACKAGE NAMES ITSELF WITHOUT A FIELD. `with package IO is
        // new …` writes `IO` as a plain `identifier` child and the grammar
        // gives it no `name` field, so the whole declaration was skipped and
        // every `IO.Put (…)` inside the generic reached nothing.
        let name = node
            .child_by_field_name("name")
            .or_else(|| first_child_of_kind(node, &["identifier"]));
        let (Some(name), Some(target)) = (name, target) else {
            return;
        };
        let (short, target) = (
            node_text(name, source).to_string(),
            node_text(target, source).to_string(),
        );
        // TWICE: under the short name, which is what this file writes, and
        // under the whole dotted path, which is what every OTHER file writes.
        // `package Boolean_Property is new …Discrete_Property (Boolean);`
        // inside `Util.Properties.Basic` is reached as
        // `Util.Properties.Basic.Boolean_Property` from anywhere else.
        if let Some(pkg) = find_enclosing_package_name(node, source) {
            found.push((format!("{pkg}.{short}"), target.clone()));
        }
        found.push((short, target));
    });
    found
}

/// The declarations that introduce an OBJECT, whose name is therefore not a
/// subprogram however much it looks like one.
const DECLARES_AN_OBJECT: &[&str] = &[
    "object_declaration",
    "parameter_specification",
    "component_declaration",
    "number_declaration",
    "discriminant_specification",
    "loop_parameter_specification",
    "iterator_specification",
    "extended_return_object_declaration",
];

/// The names one such declaration introduces.
///
/// `A, B : Natural;` lists its names and then its TYPE, all as identifiers, so
/// the last one is dropped — `File : Handle;` declares `File` and not
/// `Handle`. A loop's `I in 1 .. N` has only the one, and keeps it.
fn declared_object_names<'a>(node: tree_sitter::Node, source: &'a str) -> Vec<&'a str> {
    let mut cursor = node.walk();
    let names: Vec<&str> = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "identifier")
        .map(|c| node_text(c, source))
        .collect();
    match names.len() {
        0 => Vec::new(),
        1 => names,
        n => names[..n - 1].to_vec(),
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
        Some(calls) => walk_tree(tree.root_node(), &mut |node| {
            entity_node(node, source, file_path, entities);
            import_node(node, source, file_path, dependencies);
            inheritance_node(node, source, file_path, dependencies);
            call_node(node, source, file_path, calls);
        }),
        None => walk_tree(tree.root_node(), &mut |node| {
            entity_node(node, source, file_path, entities);
            import_node(node, source, file_path, dependencies);
            inheritance_node(node, source, file_path, dependencies);
        }),
    }
}

/// Emit an `extends` edge for every type derived from another:
/// `type Sub is new Lib.Base with null record;`, a private extension, and an
/// interface's parents. The call resolver already read these to follow a
/// primitive to its parent; the report published none, so a derived type
/// was invisible to everything that walks inheritance. A `subtype` is not
/// here — it renames its base, it does not derive from it.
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
    if node.kind() == "subtype_declaration" {
        return;
    }
    let parents = parents_written(node, source);
    if parents.is_empty() {
        return;
    }
    let Some(ident) = first_child_of_kind(node, &["identifier"]) else {
        return;
    };
    let pkg = find_enclosing_package_name(node, source);
    let qname = qualified_name(file_path, pkg.as_deref(), node_text(ident, source));
    for parent in parents {
        dependencies.push(Dependency::declared(
            qname.clone(),
            parent,
            DependencyType::Extends,
            DependencyStrength::Strong,
        ));
    }
}

/// The declared parameters of an Ada subprogram, in source order.
///
/// `returns_args` below indexes against exactly this list, so the two must be
/// derived from one walk — which is why it calls this instead of collecting its
/// own copy.
pub(crate) fn extract_ada_parameters(func_node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(spec) = first_child_of_kind(
        func_node,
        &["function_specification", "procedure_specification"],
    ) else {
        return Vec::new();
    };
    let Some(formal) = first_child_of_kind(spec, &["formal_part", "parameter_list"]) else {
        return Vec::new();
    };
    let mut params: Vec<String> = Vec::new();
    let mut cur = formal.walk();
    for child in formal.children(&mut cur) {
        if child.kind() == "parameter_specification" {
            // A parameter_specification can bind multiple names:
            // `A, B : T` → two indices. Capture every leading identifier
            // before the `:` separator.
            let mut inner = child.walk();
            for sub in child.children(&mut inner) {
                match sub.kind() {
                    "identifier" => {
                        params.push(node_text(sub, source).to_string());
                    }
                    ":" | "colon" => break,
                    _ => {}
                }
            }
        }
    }
    params
}

/// §M5 — Ada: detect when a function returns one of its parameters.
///
/// Ada grammar 0.1: a `subprogram_body` carries either a
/// `procedure_specification` or `function_specification`. Only
/// `function_specification` is relevant (procedures don't return a
/// value). Each spec has a `formal_part` (optional) with
/// `parameter_specification` children.
///
/// Returns use `simple_return_statement` with a child expression. When
/// that expression is a bare `identifier` matching a parameter name,
/// record the index.
pub(crate) fn extract_ada_returns_args(func_node: tree_sitter::Node, source: &str) -> Vec<u32> {
    // A `return X;` only means something in a function specification; the
    // parameter walk also accepts a procedure, which has no return value.
    if first_child_of_kind(func_node, &["function_specification"]).is_none() {
        return Vec::new();
    }
    let params = extract_ada_parameters(func_node, source);
    if params.is_empty() {
        return Vec::new();
    }

    let mut matched: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    walk_tree(func_node, &mut |n| {
        if n.kind() != "simple_return_statement" && n.kind() != "return_statement" {
            return;
        }
        // Exclude returns inside nested subprograms.
        if ada_return_is_in_nested_subprogram(n, func_node) {
            return;
        }
        if let Some(idx) = ada_returned_parameter(n, &params, source) {
            matched.insert(idx);
        }
    });
    matched.into_iter().collect()
}

/// True when a return statement belongs to a `subprogram_body` nested inside
/// `func_node`: its return is that subprogram's, not `func_node`'s.
fn ada_return_is_in_nested_subprogram(
    ret: tree_sitter::Node,
    func_node: tree_sitter::Node,
) -> bool {
    let mut parent = ret.up();
    while let Some(p) = parent {
        if p.id() == func_node.id() {
            return false;
        }
        if p.kind() == "subprogram_body" {
            return true;
        }
        parent = p.up();
    }
    false
}

/// The 0-indexed position in `params` of the parameter a return statement
/// hands back unchanged, if its returned expression is one bare parameter name.
/// Only the first child that is not the `return` keyword, `;` or a comment is
/// the returned expression.
fn ada_returned_parameter(ret: tree_sitter::Node, params: &[String], source: &str) -> Option<u32> {
    let mut cur = ret.walk();
    let value = ret
        .children(&mut cur)
        .find(|child| !matches!(child.kind(), "return" | ";" | "comment"));
    let id = ada_return_leaf_identifier(value?)?;
    let text = node_text(id, source);
    // Ada identifiers are case-insensitive.
    params
        .iter()
        .position(|p| p.eq_ignore_ascii_case(text))
        .map(|idx| idx as u32)
}

/// The bare identifier a returned expression reduces to, or `None` when the
/// expression is composed (`X + X`) or is not a name.
///
/// Ada's `return X;` parses as:
///
/// ```text
/// simple_return_statement
///   return
///   expression
///     term
///       identifier = "X"
/// ```
///
/// We unwrap `expression` / `term` to the leaf and check whether it
/// is a bare identifier matching a parameter name.
fn ada_return_leaf_identifier(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    // Iterative unwrap — deeply-parenthesised expressions would otherwise
    // recurse per level and overflow the worker stack.
    let mut n = node;
    loop {
        match n.kind() {
            "identifier" => return Some(n),
            "expression"
            | "term"
            | "primary"
            | "factor"
            | "simple_expression"
            | "relation"
            | "parenthesized_expression" => {
                // The wrapping expression must have exactly one non-trivial
                // child — otherwise this is a composed expression (e.g.
                // `X + X`) that is not a pass-through.
                let mut cur = n.walk();
                let children: Vec<tree_sitter::Node> = n
                    .children(&mut cur)
                    .filter(|c| !matches!(c.kind(), "(" | ")" | "comment"))
                    .collect();
                if children.len() != 1 {
                    return None;
                }
                n = children[0];
            }
            _ => return None,
        }
    }
}

/// True when an Ada `exception_handler` handles with only `null;` — a swallowed
/// exception (`exception when others => null;`). Text-based (robust to grammar
/// shape): the statements after `=>` are exactly `null;`.
fn is_ada_swallowed_handler(handler: tree_sitter::Node, source: &str) -> bool {
    match node_text(handler, source).split_once("=>") {
        Some((_, body)) => {
            let b = body.trim();
            b.eq_ignore_ascii_case("null;") || b.eq_ignore_ascii_case("null ;")
        }
        None => false,
    }
}

/// §M2 + §M3 + §M4 — Ada subprogram body feature extraction.
///
/// Ada is heavily used in safety-critical systems (DO-178C avionics,
/// EN 50128 rail, IEC 62304 medical, IEC 61508 functional safety).
/// Skipping Ada would leave a gap exactly where SAST matters most.
/// Tree-sitter node kinds for Ada 0.1:
/// - Loops: `loop_statement`, `for_loop_statement`, `while_loop_statement`
/// - Calls: `procedure_call_statement`, `function_call` (when grammar
///   exposes it explicitly)
/// - Assignment: `assignment_statement` (target + expression)
/// - Object declaration: `object_declaration` (single or multi-name)
pub(crate) fn extract_ada_body_features(
    func_node: tree_sitter::Node,
    func_name: &str,
    source: &str,
) -> BodyFeatures {
    let mut features = BodyFeatures::default();
    let mut use_defs = AdaUseDefs::default();

    // Case-insensitive name compare for Ada (identifiers are
    // conventionally `Snake_Case` but the language is case-insensitive).
    let func_name_lc = func_name.to_ascii_lowercase();

    // Prune nested subprograms — their features belong to them, not the
    // enclosing subprogram. (The root `func_node` is never pruned.)
    crate::parser::walk_tree_pruned_with_parent(
        func_node,
        &|n| matches!(n.kind(), "subprogram_body"),
        &mut |n, n_parent| {
            collect_ada_control_shape(&mut features, n, source);
            collect_ada_call_facts(&mut features, n, &func_name_lc, source);
            use_defs.visit_local(n, n_parent, source);
        },
    );
    features.use_def_chains = use_defs.into_chains();
    features.parameter_uses = ada_parameter_uses(func_node, source);

    features
}

/// Where each parameter of an Ada subprogram is READ.
///
/// Ada has no separate body node in this grammar — the body-feature walk
/// prunes nested subprograms out of `func_node` itself — so the specification
/// is skipped by hand: without that, every parameter would count its own
/// declaration as a use and nothing would ever read as unused.
fn ada_parameter_uses(func_node: tree_sitter::Node, source: &str) -> Vec<UseDefChain> {
    let ada_body_start = first_child_of_kind(
        func_node,
        &["function_specification", "procedure_specification"],
    )
    .map(|spec| spec.end_position().row as u32 + 1)
    .unwrap_or(0);
    crate::parser::parameter_use_lines(
        func_node,
        source,
        &extract_ada_parameters(func_node, source),
    )
    .into_iter()
    .map(|mut chain| {
        chain.use_lines.retain(|line| *line > ada_body_start);
        chain
    })
    .collect()
}

/// Control-shape facts of one body node: a loop (count and span), a handler
/// that swallows its exception, or a numeric comparison.
fn collect_ada_control_shape(features: &mut BodyFeatures, n: tree_sitter::Node, source: &str) {
    match n.kind() {
        "loop_statement" | "for_loop_statement" | "while_loop_statement" => {
            features.loop_count += 1;
            features.loop_spans.push(LoopSpan {
                start_line: n.start_position().row as u32 + 1,
                end_line: n.end_position().row as u32 + 1,
            });
        }
        // `exception when others => null;` — the idiomatic Ada swallow.
        "exception_handler" if is_ada_swallowed_handler(n, source) => {
            features.swallowed_exceptions += 1;
        }
        "relation" | "binary_expression" | "expression" if is_ada_numeric_comparison(n) => {
            features.numeric_comparisons += 1;
        }
        _ => {}
    }
}

/// True when an Ada expression compares a name (identifier, selected or
/// indexed component) with a numeric literal (`N > 100000`), the shape of a
/// hard-coded bound.
///
/// Ada's grammar varies. `tree-sitter-ada` emits `expression` with
/// each operand wrapped in a `term` and the operator as a
/// `relational_operator` node:
///
/// ```text
///     expression
///       term -> identifier "N"
///       relational_operator -> ">"
///       term -> numeric_literal "100000"
/// ```
///
/// Matching only the direct child kinds found none of the three
/// parts, so this counter stayed at ZERO for every Ada file ever
/// analysed — `N > 100000` and `Total < 10` alike. The signal it
/// feeds is "this code checks an upper bound somewhere", so its
/// absence reads as "no bounds check here" for the whole language.
/// `relation` / `binary_expression` are kept for grammar versions
/// that emit them.
fn is_ada_numeric_comparison(n: tree_sitter::Node) -> bool {
    let mut has_ident = false;
    let mut has_num = false;
    let mut is_compare = false;
    let mut cur = n.walk();
    for child in n.children(&mut cur) {
        let inner = child.child(0).map(|c| c.kind()).unwrap_or("");
        for kind in [child.kind(), inner] {
            match kind {
                "identifier" | "selected_component" | "indexed_component" => {
                    has_ident = true;
                }
                "numeric_literal" | "integer" | "decimal_literal" | "real_literal" => {
                    has_num = true;
                }
                "<" | ">" | "<=" | ">=" | "=" | "/=" => is_compare = true,
                _ => {}
            }
        }
    }
    is_compare && has_ident && has_num
}

/// Call facts of one body node: recursion and the flow of arguments, read
/// from a `procedure_call_statement` / `function_call`. `func_name_lc` is the
/// measured subprogram's name in lower case.
fn collect_ada_call_facts(
    features: &mut BodyFeatures,
    n: tree_sitter::Node,
    func_name_lc: &str,
    source: &str,
) {
    if n.kind() != "procedure_call_statement" && n.kind() != "function_call" {
        return;
    }
    // First child of kind `identifier` / `selected_component` is
    // the callee name; arguments live in an `actual_parameter_part`
    // or similar node.
    let callee_text = first_child_of_kind(n, &["identifier", "selected_component"])
        .map(|c| super::called_expression_text(c, source))
        .unwrap_or_default();
    let tail = callee_text.rsplit('.').next().unwrap_or(&callee_text);
    if tail.to_ascii_lowercase() == func_name_lc {
        features.recursive = true;
    }
    let args = first_child_of_kind(n, &["actual_parameter_part", "argument_list"]);
    if let Some(args_node) = args {
        let flow = extract_ada_arg_flow(&callee_text, n, args_node, source);
        features.argument_flows.push(flow);
    }
}

/// Collect the names an Ada `object_declaration` declares.
///
/// `X, Y : T := E;` — the names are the identifiers BEFORE the colon.
/// tree-sitter-ada emits them as FLAT children of the declaration, with no
/// `defining_identifier_list` node to hand to a collector, so asking for the
/// first child of that kind returned the first NAME and every other name in
/// the declaration was lost: `Other` in `Limit, Other : Integer;` existed
/// nowhere in the analysis. Grammar versions that do emit a list node still
/// work — a list child is descended into.
///
/// The colon is the boundary that matters: what follows it is the TYPE, and a
/// type is an identifier too. Collecting past the colon would turn `Integer`
/// into a variable of the package.
fn collect_ada_declared_names(
    decl: tree_sitter::Node,
    source: &str,
    def_line: u32,
    defs: &mut std::collections::HashMap<String, u32>,
) {
    let mut cur = decl.walk();
    for child in decl.children(&mut cur) {
        match child.kind() {
            ":" | ":=" => return,
            "identifier" | "defining_identifier_list" | "identifier_list" => {
                collect_ada_names(child, source, def_line, defs);
            }
            _ => {}
        }
    }
}

/// Define every valid `identifier` anywhere under `node` at `def_line`,
/// keeping an earlier definition's line when a name is already known.
fn collect_ada_names(
    node: tree_sitter::Node,
    source: &str,
    def_line: u32,
    defs: &mut std::collections::HashMap<String, u32>,
) {
    // Explicit-stack DFS — a deep subtree would otherwise recurse per level.
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => {
                let name = node_text(n, source).to_string();
                if is_ada_identifier(&name) {
                    defs.entry(name).or_insert(def_line);
                }
            }
            _ => {
                let mut cur = n.walk();
                for child in n.children(&mut cur) {
                    stack.push(child);
                }
            }
        }
    }
}

/// §M8 — Ada dotted-path builder for `selected_component` chains.
pub(crate) fn ada_dotted_path(node: tree_sitter::Node, source: &str) -> Option<String> {
    // Explicit-stack in-order traversal — a deeply-nested `a.b.c.d…`
    // selected_component chain would otherwise recurse per segment and overflow.
    // A selected_component's first two identifier/selected_component children are
    // [head, tail]; pushing tail then head processes head's leaves first, so the
    // identifiers come out left-to-right.
    let mut out: Vec<&str> = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "identifier" => {
                let t = node_text(n, source);
                if !is_ada_identifier(t) {
                    return None;
                }
                out.push(t);
            }
            "selected_component" => {
                let mut cur = n.walk();
                let parts: Vec<tree_sitter::Node> = n
                    .children(&mut cur)
                    .filter(|c| matches!(c.kind(), "identifier" | "selected_component"))
                    .collect();
                if parts.len() < 2 {
                    return None;
                }
                stack.push(parts[1]);
                stack.push(parts[0]);
            }
            _ => return None,
        }
    }
    Some(out.join("."))
}

/// True when `s` is a plain Ada name: a letter or underscore, then letters,
/// digits or underscores. Text that fails this is never recorded as a
/// variable, a parameter use or a path segment.
fn is_ada_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// §M3/§M4 — argument-flow record for an Ada call: per argument of
/// `args_node`, the name when it is a single identifier, and every identifier
/// it contains.
fn extract_ada_arg_flow(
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
                if is_ada_identifier(&name) {
                    positional.push(Some(name.clone()));
                    positional_contained.push(vec![name]);
                } else {
                    positional.push(None);
                    positional_contained.push(Vec::new());
                }
            }
            _ => {
                // Ada's grammar wraps positional args in intermediate
                // nodes (`positional` / `term` / `expression`). When the
                // wrapper has a single identifier descendant, unwrap so
                // the argument is surfaced as a *direct* positional —
                // otherwise §M9 promotions and direct taint-reach miss
                // every Ada call site. If the wrapper is a compound
                // expression, fall back to the contained-walk path.
                let mut idents = collect_ada_contained_identifiers(child, source);
                idents.sort();
                idents.dedup();
                if idents.len() == 1 {
                    let name = idents[0].clone();
                    if is_ada_identifier(&name) {
                        positional.push(Some(name.clone()));
                        positional_contained.push(vec![name]);
                        continue;
                    }
                }
                positional.push(None);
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

/// §M5 — the Ada binding of [`crate::parser::contained_with_paths`].
fn ada_def_sources(value: tree_sitter::Node, source: &str) -> Vec<String> {
    crate::parser::contained_with_paths(
        value,
        source,
        collect_ada_contained_identifiers,
        ada_dotted_path,
        &["selected_component"],
    )
}

/// Every identifier an Ada expression reads — the §M4 deep list used to
/// answer "does tainted `x` reach this call?". Callee names of nested calls
/// and the field side of `A.B` are left out: they name code and fields, not
/// variables.
fn collect_ada_contained_identifiers(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk_tree(node, &mut |n| {
        if n.kind() != "identifier" {
            return;
        }
        if let Some(parent) = n.up() {
            let pk = parent.kind();
            // Skip callee name in nested procedure / function calls.
            if matches!(pk, "procedure_call_statement" | "function_call") {
                if let Some(first) =
                    first_child_of_kind(parent, &["identifier", "selected_component"])
                {
                    if first.id() == n.id() {
                        return;
                    }
                }
            }
            // Skip selected_component tail — `A.B` contributes `A`, not `B`.
            if pk == "selected_component" {
                let mut c = parent.walk();
                let children: Vec<_> = parent.children(&mut c).collect();
                if children.len() >= 2 && children.last().map(|x| x.id()) == Some(n.id()) {
                    return;
                }
            }
        }
        let text = node_text(n, source).to_string();
        if is_ada_identifier(&text) {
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
            .set_language(&tree_sitter_ada::LANGUAGE.into())
            .unwrap();
        parser.parse(src, None).unwrap()
    }

    /// The body features of one subprogram — the shape every rule below is
    /// stated against.
    fn body_of(src: &str, name: &str) -> BodyFeatures {
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.adb", &mut entities);
        entities
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
            .and_then(|e| e.body_features)
            .unwrap_or_else(|| panic!("no body_features for {name}"))
    }

    /// Ada has no separate body node here, so the specification is skipped by
    /// line: without that every parameter would count its own declaration as a
    /// use and nothing could ever read as unused.
    #[test]
    fn ada_a_parameter_never_read_has_no_use_lines() {
        let src = "function F (Used : Integer; Unused : Integer) return Integer is\n\
                   begin\n\
                   \x20  return Used;\n\
                   end F;\n";
        let bf = body_of(src, "F");
        let by = |n: &str| {
            bf.parameter_uses
                .iter()
                .find(|c| c.variable == n)
                .unwrap_or_else(|| panic!("no entry for {n}"))
                .clone()
        };
        assert!(!by("Used").use_lines.is_empty());
        assert!(
            by("Unused").use_lines.is_empty(),
            "its declaration is not a use of it"
        );
    }

    fn uses_of(bf: &BodyFeatures, variable: &str) -> Option<Vec<u32>> {
        bf.use_def_chains
            .iter()
            .find(|c| c.variable.eq_ignore_ascii_case(variable))
            .map(|c| c.use_lines.clone())
    }

    #[test]
    fn ada_a_type_declaration_becomes_an_entity_of_the_right_kind() {
        // Enum and record types are entities in their own right; other type
        // definitions are deliberately skipped to keep the set tight. The KIND
        // is what a consumer filters on, and the line is what points at it.
        let src = "package body P is\n\
                   \x20  type Color is (Red, Green);\n\
                   \x20  type Point is record\n\
                   \x20     X : Integer;\n\
                   \x20  end record;\n\
                   end P;\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "p.adb", &mut es);

        let color = es
            .iter()
            .find(|e| e.name == "Color")
            .expect("the enum type");
        assert_eq!(color.entity_type, EntityKind::Enum);
        assert_eq!(color.line_number, 2, "the declaration is on line 2");
        assert_eq!(
            color.qualified_name, "p.adb::P::Color",
            "named through its package"
        );
        assert!(
            color.metadata.contains_key("variants"),
            "{:?}",
            color.metadata
        );

        let point = es
            .iter()
            .find(|e| e.name == "Point")
            .expect("the record type");
        assert_eq!(
            point.entity_type,
            EntityKind::Class,
            "a record is a Class, not an Enum"
        );
        assert_eq!(point.line_number, 3);
        assert!(
            point.metadata.contains_key("fields"),
            "{:?}",
            point.metadata
        );

        // A package SPECIFICATION is a package too. Only recognising bodies
        // leaves every type declared in a spec — which is where Ada declares
        // its public types — without its package in the name, so it matches
        // the wrong entity in any join.
        let src = "package Q is\n   type Mode is (On, Off);\nend Q;\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "p.ads", &mut es);
        let mode = es
            .iter()
            .find(|e| e.name == "Mode")
            .expect("the enum in the spec");
        assert_eq!(mode.qualified_name, "p.ads::Q::Mode");
        assert_eq!(mode.line_number, 2);
    }

    #[test]
    fn ada_an_entity_carries_its_package_its_line_and_what_it_returns() {
        // One subprogram, five things about it that nothing was holding.
        let src = "package body Engine is\n\
                   \x20  function Pick (A : Integer; B : Integer) return Integer is\n\
                   \x20  begin\n\
                   \x20     Log (A);\n\
                   \x20     return B;\n\
                   \x20  exception\n\
                   \x20     when others => null;\n\
                   \x20  end Pick;\n\
                   end Engine;\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.adb", &mut entities);

        let pkg = entities
            .iter()
            .find(|e| e.name == "Engine")
            .expect("the package");
        assert_eq!(pkg.entity_type, EntityKind::Module);
        assert_eq!(pkg.line_number, 1, "line numbers are 1-based");

        let pick = entities
            .iter()
            .find(|e| e.name == "Pick")
            .expect("the function");
        // The ENCLOSING PACKAGE is part of the name. Ada overloads freely and
        // repeats subprogram names across packages, so a name without its
        // package matches the wrong entity — and the metrics-by-entity join
        // then attaches one subprogram's numbers to another's.
        assert_eq!(pick.qualified_name, "p.adb::Engine::Pick");
        assert_eq!(
            pick.line_number, 2,
            "the declaration is on line 2, not line 1"
        );

        // §M5 — which PARAMETER a function hands back. `return B;` returns the
        // second parameter, index 1. This is what lets a consumer carry taint
        // through a function instead of stopping at it; an empty list reads as
        // "returns something of its own", which is the opposite.
        assert_eq!(pick.returns_args, vec![1], "B is the parameter at index 1");

        // Case again: `return b;` returns the parameter `B`. Matching the
        // exact spelling loses the link, and the function then reads as
        // returning a value of its own — taint stops at it.
        let lower = {
            let src = "package body P is\n\
                       \x20  function Pick (A : Integer; B : Integer) return Integer is\n\
                       \x20  begin\n\
                       \x20     return b;\n\
                       \x20  end Pick;\n\
                       end P;\n";
            let tree = parse(src);
            let mut es = Vec::new();
            extract_entities(&tree, src, "p.adb", &mut es);
            es.into_iter()
                .find(|e| e.name == "Pick")
                .expect("Pick")
                .returns_args
        };
        assert_eq!(lower, vec![1], "`return b;` returns the parameter `B`");

        // `when others => null;` swallows the exception. A handler that does
        // nothing is the one worth reporting, and it is only distinguishable
        // from a real handler by looking at what follows the arrow.
        let bf = pick.body_features.as_ref().expect("body features");
        assert_eq!(bf.swallowed_exceptions, 1);

        // A handler with real code in it is NOT swallowed.
        let handled = body_of(
            "package body P is\n\
             \x20  procedure F is\n\
             \x20  begin\n\
             \x20     null;\n\
             \x20  exception\n\
             \x20     when others => Log_Error;\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        assert_eq!(
            handled.swallowed_exceptions, 0,
            "a handler that acts is not a swallow"
        );

        // A call carries the line it is written on — the only thing pointing a
        // reader at it.
        let mut calls: Vec<CallEdge> = Vec::new();
        extract_calls(&tree, src, "p.adb", &mut calls);
        let log = calls
            .iter()
            .find(|c| c.callee == "Log")
            .expect("the call to Log");
        assert_eq!(log.line_number, 4);
        assert_eq!(
            log.caller, "p.adb::Engine::Pick",
            "attributed to the subprogram it sits in"
        );
    }

    #[test]
    fn ada_what_flows_into_a_call_argument_is_recorded_per_position() {
        // What says a value reached a call. `positional` names the argument
        // when a single variable can be pinned to it; `positional_contained`
        // lists every variable inside it. Both are per POSITION, so losing one
        // entry shifts every later argument onto the wrong parameter.
        let src = "package body P is\n\
                   \x20  procedure F (A : Integer; B : Integer; R : Rec) is\n\
                   \x20  begin\n\
                   \x20     Sink (A);\n\
                   \x20     Sink (A + B);\n\
                   \x20     Sink (R.Field);\n\
                   \x20     Sink (G (A));\n\
                   \x20     Sink (42);\n\
                   \x20  end F;\n\
                   end P;\n";
        let bf = body_of(src, "F");
        let at = |line: u32| -> &crate::models::ArgumentFlow {
            bf.argument_flows
                .iter()
                .find(|f| f.line == line && f.callee == "Sink")
                .unwrap_or_else(|| panic!("no `Sink` call recorded on line {line}"))
        };

        assert_eq!(
            at(4).positional,
            vec![Some("A".to_string())],
            "a bare variable"
        );
        assert_eq!(at(4).positional_contained, vec![vec!["A".to_string()]]);

        // A compound expression has no single name; both operands flow.
        assert_eq!(at(5).positional, vec![None], "`A + B` is not one variable");
        assert_eq!(
            at(5).positional_contained,
            vec![vec!["A".to_string(), "B".to_string()]],
        );

        // Ada's grammar wraps arguments in intermediate nodes. When exactly one
        // variable is inside, it is surfaced as a DIRECT positional — without
        // that unwrapping every Ada call site looks like it received an
        // anonymous expression, and a value cannot be followed into it.
        assert_eq!(
            at(6).positional,
            vec![Some("R".to_string())],
            "`R.Field` contributes the record, and it is the only name in there",
        );
        assert_eq!(
            at(7).positional,
            vec![Some("A".to_string())],
            "`G (A)` contributes A — `G` is a subprogram, not a value",
        );

        // A literal carries nothing: an empty list, not a missing position.
        assert_eq!(at(8).positional, vec![None]);
        assert_eq!(at(8).positional_contained, vec![Vec::<String>::new()]);

        // The nested call is a call in its own right.
        let inner = bf
            .argument_flows
            .iter()
            .find(|f| f.callee == "G")
            .expect("nested call");
        assert_eq!(inner.line, 7);
        assert_eq!(inner.positional, vec![Some("A".to_string())]);
    }

    #[test]
    fn ada_an_identifier_is_a_letter_or_underscore_then_letters_digits_underscores() {
        // The gate every name passes through before becoming a variable in the
        // chains and the flows. Too permissive and punctuation or fragments
        // become "variables"; too strict and real locals vanish with no trace.
        for ok in ["X", "_", "_x", "Buf2", "MAX_LEN", "a1_b2", "Z"] {
            assert!(is_ada_identifier(ok), "{ok:?} is an Ada identifier");
        }
        for bad in ["", "2x", "1", "a-b", "a b", "A.B", "x;", "(x)", "-"] {
            assert!(!is_ada_identifier(bad), "{bad:?} is not an Ada identifier");
        }
    }

    #[test]
    fn ada_a_record_component_is_one_chain_on_the_whole_path() {
        // `R.Field := X;` writes a component. The chain is keyed on the path,
        // left to right, so a consumer can tell `R.Field` from `R.Other` — and
        // the record itself is not a separate variable being read.
        let bf = body_of(
            "package body P is\n\
             \x20  procedure F (R : Rec) is\n\
             \x20  begin\n\
             \x20     R.Field := 0;\n\
             \x20     Sink (R.Field);\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        let names: Vec<&str> = bf
            .use_def_chains
            .iter()
            .map(|c| c.variable.as_str())
            .collect();
        assert_eq!(names, vec!["R.Field"], "one chain, on the path: {names:?}");
        assert_eq!(uses_of(&bf, "R.Field"), Some(vec![5]), "read on line 5");
        assert_eq!(
            bf.use_def_chains[0].def_line, 4,
            "the assignment on line 4 is where the component starts",
        );

        // Two rules the simple shape cannot separate.
        //
        // A component used as the CALLEE of a call is not a read of a variable
        // by that name — `R.Method (1)` invokes something, it does not consume
        // a value. Counting it would create a chain for every method name in
        // the file.
        //
        // And Ada is case-insensitive here too: `r.field` is a read of
        // `R.Field`. Matching the exact spelling loses the read entirely,
        // because the path is looked up as written.
        let bf = body_of(
            "package body P is\n\
             \x20  procedure F (R : Rec) is\n\
             \x20  begin\n\
             \x20     R.Field := 0;\n\
             \x20     R.Method (1);\n\
             \x20     Sink (r.field);\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        let names: Vec<&str> = bf
            .use_def_chains
            .iter()
            .map(|c| c.variable.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["R.Field"],
            "the callee is not a variable: {names:?}"
        );
        assert_eq!(
            uses_of(&bf, "R.Field"),
            Some(vec![6]),
            "`r.field` on line 6 is a read of `R.Field`, and the call on line 5 is not",
        );
    }

    #[test]
    fn ada_a_declaration_of_several_names_declares_all_of_them() {
        // `Limit, Other : Integer := 0;` declares TWO variables. The grammar
        // emits the names as flat children of the declaration, with no list
        // node to hand to a collector, so asking for the first child of that
        // kind found the first NAME and stopped: `Other` existed nowhere in
        // the analysis — no definition, no reads, no presence at all.
        //
        // The colon is the boundary. What follows it is the TYPE, and a type
        // is an identifier too; collecting past the colon would make `Integer`
        // a variable of the package.
        let src = "package body P is\n\
                   \x20  Limit,\n\
                   \x20  Other : Integer := 0;\n\
                   \x20  procedure F is\n\
                   \x20  begin\n\
                   \x20     Other := Limit;\n\
                   \x20  end F;\n\
                   end P;\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        let names: Vec<&str> = chains.iter().map(|c| c.variable.as_str()).collect();
        assert_eq!(names, vec!["Limit", "Other"], "both names are declared");
        assert!(
            !names.contains(&"Integer"),
            "the type is not a variable: {names:?}",
        );
        for c in &chains {
            assert_eq!(
                c.def_line, 2,
                "{}: attributed to the declaration's first line",
                c.variable
            );
            assert_eq!(c.use_lines, vec![6], "{}: read on line 6", c.variable);
        }

        // Same rule for a LOCAL declaration inside a subprogram.
        let bf = body_of(
            "package body P is\n\
             \x20  procedure F is\n\
             \x20     A, B : Integer := 0;\n\
             \x20  begin\n\
             \x20     A := B;\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        let locals: Vec<&str> = bf
            .use_def_chains
            .iter()
            .map(|c| c.variable.as_str())
            .collect();
        assert!(
            locals.contains(&"A") && locals.contains(&"B"),
            "both locals: {locals:?}"
        );
        assert!(
            !locals.contains(&"Integer"),
            "the type is not a local: {locals:?}"
        );
    }

    #[test]
    fn ada_package_level_state_is_tracked_and_a_local_is_not() {
        // Package-level variables are Ada's shared state: every subprogram in
        // the body can read or write them, so these chains are what a consumer
        // reads to ask whether a value reaching a sink came from one.
        let src = "package body P is\n\
                   \x20  Limit : Integer := 100;\n\
                   \x20  procedure F (N : Integer) is\n\
                   \x20  begin\n\
                   \x20     if N > Limit then\n\
                   \x20        Limit := 0;\n\
                   \x20     end if;\n\
                   \x20  end F;\n\
                   end P;\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(chains.len(), 1, "one package-level variable: {chains:?}");
        assert_eq!(chains[0].variable, "Limit");
        assert_eq!(chains[0].def_line, 2, "declared on line 2");
        assert_eq!(
            chains[0].use_lines,
            vec![5, 6],
            "read in the condition and written from the body — and the declaration is neither",
        );

        // Ada is case-insensitive: `LIMIT` and `Limit` are the same variable.
        // Matching on the exact spelling splits one variable into several and
        // loses every read written in another case — which, in a language
        // where that is a matter of house style, can be all of them.
        let src = "package body P is\n\
                   \x20  Limit : Integer := 100;\n\
                   \x20  procedure F is\n\
                   \x20  begin\n\
                   \x20     LIMIT := 1;\n\
                   \x20  end F;\n\
                   end P;\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(
            chains.len(),
            1,
            "one variable, not two spellings: {chains:?}"
        );
        assert_eq!(
            chains[0].use_lines,
            vec![5],
            "`LIMIT` is a write to `Limit`"
        );

        // A package variable read inside a subprogram SPECIFICATION — as a
        // parameter default — is a read. The guard that skips the subprogram's
        // own NAME must not also skip what its specification reads, or a
        // default that depends on package state stops linking to it.
        let src = "package body P is\n\
                   \x20  Limit : Integer := 0;\n\
                   \x20  procedure F (X : Integer := Limit) is\n\
                   \x20  begin\n\
                   \x20     null;\n\
                   \x20  end F;\n\
                   end P;\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert_eq!(
            chains
                .iter()
                .find(|c| c.variable == "Limit")
                .map(|c| c.use_lines.clone()),
            Some(vec![3]),
            "the parameter default on line 3 reads the package variable: {chains:?}",
        );

        // A variable declared INSIDE a subprogram is not package state.
        // Recording it here puts something that cannot leave its subprogram
        // into the package-wide chains, where a consumer reads them as
        // reachable from anywhere in the package.
        let src = "package body P is\n\
                   \x20  procedure F is\n\
                   \x20     Local : Integer := 1;\n\
                   \x20  begin\n\
                   \x20     Local := 2;\n\
                   \x20  end F;\n\
                   end P;\n";
        let tree = parse(src);
        let mut chains = Vec::new();
        extract_module_chains(&tree, src, &mut chains);
        assert!(
            chains.is_empty(),
            "a subprogram local is not package state: {chains:?}"
        );
    }

    #[test]
    fn ada_a_numeric_comparison_is_seen_through_the_grammars_wrappers() {
        // This counter is the "checks an upper bound somewhere" signal, and it
        // read ZERO for every Ada file ever analysed: the grammar wraps each
        // operand in a `term` and the operator in a `relational_operator`, so
        // none of the three parts matched. An avionics corpus is Ada, and the
        // whole corpus looked like it contained no bounds check at all.
        let guarded = body_of(
            "package body P is\n\
             \x20  procedure F (N : Integer) is\n\
             \x20  begin\n\
             \x20     if N > 100000 then\n\
             \x20        null;\n\
             \x20     end if;\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        assert_eq!(guarded.numeric_comparisons, 1, "`N > 100000` is the signal");

        // All three parts are still required.
        let two_names = body_of(
            "package body P is\n   procedure F (A : Integer; B : Integer) is\n   begin\n      if A > B then\n         null;\n      end if;\n   end F;\nend P;\n",
            "F",
        );
        assert_eq!(
            two_names.numeric_comparisons, 0,
            "`A > B` compares two names"
        );

        let arithmetic = body_of(
            "package body P is\n   procedure F (N : Integer) is\n      X : Integer;\n   begin\n      X := N + 100000;\n   end F;\nend P;\n",
            "F",
        );
        assert_eq!(
            arithmetic.numeric_comparisons, 0,
            "`N + 100000` is arithmetic, not a check"
        );

        // Counted once per comparison.
        let two = body_of(
            "package body P is\n\
             \x20  procedure F (N : Integer) is\n\
             \x20  begin\n\
             \x20     if N > 10 then\n\
             \x20        null;\n\
             \x20     end if;\n\
             \x20     if N < 99 then\n\
             \x20        null;\n\
             \x20     end if;\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        assert_eq!(two.numeric_comparisons, 2);
    }

    #[test]
    fn ada_loops_recursion_and_locals_are_recorded() {
        // The same three rules the C extractor states, in Ada. Each fails
        // silently: a loop nobody counted, a recursion nobody reported, a
        // local whose reads are not recorded.
        let src = "package body P is\n\
                   \x20  procedure F (N : Integer) is\n\
                   \x20     Total : Integer := 0;\n\
                   \x20  begin\n\
                   \x20     for I in 1 .. N loop\n\
                   \x20        Total := Total + I;\n\
                   \x20     end loop;\n\
                   \x20     while Total < 10 loop\n\
                   \x20        Total := Total + 1;\n\
                   \x20     end loop;\n\
                   \x20     if Total > 100000 then\n\
                   \x20        F (N - 1);\n\
                   \x20     end if;\n\
                   \x20  end F;\n\
                   end P;\n";
        let bf = body_of(src, "F");

        assert_eq!(bf.loop_count, 2, "the `for` and the `while`");
        assert_eq!(
            bf.loop_spans
                .iter()
                .map(|s| (s.start_line, s.end_line))
                .collect::<Vec<_>>(),
            vec![(5, 7), (8, 10)],
            "each loop is spanned where it is written",
        );

        assert!(bf.recursive, "`F` calls itself");

        // `Total` is declared on line 3 and read on 6, 8, 9 and 11. The
        // assignment TARGET is a write; only the right-hand sides and the
        // condition are reads.
        assert_eq!(
            uses_of(&bf, "Total"),
            Some(vec![6, 8, 9, 11]),
            "every read of the local, and nothing else",
        );
        assert_eq!(
            bf.use_def_chains
                .iter()
                .find(|c| c.variable == "Total")
                .map(|c| c.def_line),
            Some(3),
            "the declaration on line 3 is where it starts",
        );

        // A subprogram that calls something else is not recursive.
        let other = body_of(
            "package body P is\n   procedure F (N : Integer) is\n   begin\n      Helper (N);\n   end F;\nend P;\n",
            "F",
        );
        assert!(
            !other.recursive,
            "a call to another subprogram is not recursion"
        );

        // A local first defined by a bare ASSIGNMENT, not a declaration: the
        // assignment is where it starts, and nothing else says so.
        let assigned = body_of(
            "package body P is\n\
             \x20  procedure F (N : Integer) is\n\
             \x20  begin\n\
             \x20     X := N;\n\
             \x20     Sink (X);\n\
             \x20  end F;\n\
             end P;\n",
            "F",
        );
        assert_eq!(
            assigned
                .use_def_chains
                .iter()
                .find(|c| c.variable == "X")
                .map(|c| c.def_line),
            Some(4),
            "the assignment on line 4 defines it: {:?}",
            assigned.use_def_chains,
        );

        // Ada distinguishes a procedure CALL STATEMENT from a FUNCTION CALL in
        // an expression, and they are different nodes. A recursive function
        // whose call sits on the right of an assignment is the ordinary shape;
        // recognising only the statement form misses every one of them.
        let func = body_of(
            "package body P is\n\
             \x20  function G (N : Integer) return Integer is\n\
             \x20     X : Integer;\n\
             \x20  begin\n\
             \x20     X := G (N - 1);\n\
             \x20     return X;\n\
             \x20  end G;\n\
             end P;\n",
            "G",
        );
        assert!(
            func.recursive,
            "a function calling itself in an expression is recursive"
        );
    }

    #[test]
    fn ada_body_features_loop_spans_populated() {
        let src = "package body P is\n   procedure Iter (Items : Int_Array) is\n   begin\n      for I in Items'Range loop\n         Put_Line (Integer'Image (Items (I)));\n      end loop;\n   end Iter;\nend P;\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.adb", &mut entities);
        let bf = entities
            .iter()
            .find(|e| e.name == "Iter")
            .and_then(|e| e.body_features.as_ref())
            .expect("Iter has body_features");
        assert_eq!(bf.loop_count, 1);
        assert_eq!(bf.loop_spans.len(), 1);
        // `for I in … loop` at line 4, matching `end loop;` at line 6.
        assert_eq!(bf.loop_spans[0].start_line, 4);
        assert_eq!(bf.loop_spans[0].end_line, 6);
        assert!(!bf.is_async, "Ada has no language-level async");
    }

    #[test]
    fn ada_body_features_swallowed_exception() {
        let src = "package body P is\n   procedure Risky_Op is\n   begin\n      Do_Thing;\n   exception\n      when others => null;\n   end Risky_Op;\nend P;\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.adb", &mut entities);
        let bf = entities
            .iter()
            .find(|e| e.name == "Risky_Op")
            .and_then(|e| e.body_features.as_ref())
            .expect("Risky_Op has body_features");
        assert_eq!(
            bf.swallowed_exceptions, 1,
            "`when others => null;` must count as swallowed, got {bf:?}"
        );
    }

    #[test]
    fn ada_enum_variants_and_record_fields_in_metadata() {
        let src = r#"package P is
   type Color is (Red, Green, Blue);
   type Point is record
      X : Integer;
      Y : Integer;
      Label : String (1 .. 8);
   end record;
end P;
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "p.ads", &mut entities);

        let color = entities
            .iter()
            .find(|e| e.name == "Color")
            .expect("Color enum entity created");
        assert_eq!(color.entity_type, EntityKind::Enum);
        let variants = color
            .metadata
            .get("variants")
            .and_then(|v| v.as_array())
            .expect("Color has metadata[variants]");
        let names: Vec<&str> = variants
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Red", "Green", "Blue"]);
        assert!(variants.iter().all(|v| v["arity"] == "unit"));
        assert!(
            !color.metadata.contains_key("fields"),
            "enum must not carry an empty fields key"
        );

        let point = entities
            .iter()
            .find(|e| e.name == "Point")
            .expect("Point record entity created");
        assert_eq!(point.entity_type, EntityKind::Class);
        let fields: Vec<&str> = point
            .metadata
            .get("fields")
            .and_then(|v| v.as_array())
            .expect("Point has metadata[fields]")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(fields, vec!["X", "Y", "Label"]);
        assert!(
            !point.metadata.contains_key("variants"),
            "record must not carry an empty variants key"
        );
    }

    const SAMPLE: &str = r#"with Ada.Text_IO; use Ada.Text_IO;

package body Hello is
   procedure Greet (Name : String) is
   begin
      Put_Line ("Hello, " & Name);
   end Greet;

   function Add (A, B : Integer) return Integer is
   begin
      return A + B;
   end Add;
end Hello;
"#;

    const PASS_THROUGH: &str = r#"package body P is
   function Id (X : Integer) return Integer is
   begin
      return X;
   end Id;

   function Pick (A, B : Integer) return Integer is
   begin
      return B;
   end Pick;

   function Dbl (X : Integer) return Integer is
   begin
      return X + X;
   end Dbl;
end P;
"#;

    const M8_SRC: &str = r#"package body P is
   procedure Set (Req : String) is
      Ctx : Context;
   begin
      Ctx.User := Req;
      Use_Value (Ctx.User);
   end Set;
end P;
"#;

    #[test]
    fn ada_m8_record_field_tracked() {
        let tree = parse(M8_SRC);
        let mut entities = Vec::new();
        extract_entities(&tree, M8_SRC, "p.adb", &mut entities);
        let f = entities.iter().find(|e| e.name == "Set").unwrap();
        let bf = f.body_features.as_ref().unwrap();
        let chain = bf
            .use_def_chains
            .iter()
            .find(|c| c.variable.eq_ignore_ascii_case("Ctx.User"))
            .expect("Ctx.User tracked");
        assert!(chain.def_line > 0);
        assert!(!chain.use_lines.is_empty());
    }

    #[test]
    fn ada_m5_returns_arg_bare_identifier() {
        let tree = parse(PASS_THROUGH);
        let mut entities = Vec::new();
        extract_entities(&tree, PASS_THROUGH, "p.adb", &mut entities);
        let f = entities.iter().find(|e| e.name == "Id").unwrap();
        assert_eq!(f.returns_args, vec![0]);
    }

    #[test]
    fn ada_m5_returns_arg_second_param() {
        let tree = parse(PASS_THROUGH);
        let mut entities = Vec::new();
        extract_entities(&tree, PASS_THROUGH, "p.adb", &mut entities);
        let f = entities.iter().find(|e| e.name == "Pick").unwrap();
        // `Pick (A, B : Integer)` — two names in one specification.
        // `return B;` → index 1.
        assert_eq!(f.returns_args, vec![1]);
    }

    #[test]
    fn ada_m5_no_returns_arg_when_transformed() {
        let tree = parse(PASS_THROUGH);
        let mut entities = Vec::new();
        extract_entities(&tree, PASS_THROUGH, "p.adb", &mut entities);
        let f = entities.iter().find(|e| e.name == "Dbl").unwrap();
        assert!(f.returns_args.is_empty());
    }

    #[test]
    fn ada_extract_entities() {
        let tree = parse(SAMPLE);
        let mut entities = Vec::new();
        extract_entities(&tree, SAMPLE, "hello.adb", &mut entities);
        assert!(
            entities.iter().any(|e| e.name == "Hello"),
            "expected package Hello, got {:?}",
            entities
        );
        assert!(
            entities.iter().any(|e| e.name == "Greet"),
            "expected procedure Greet, got {:?}",
            entities
        );
        assert!(
            entities.iter().any(|e| e.name == "Add"),
            "expected function Add, got {:?}",
            entities
        );
    }

    #[test]
    fn ada_extract_imports() {
        let tree = parse(SAMPLE);
        let mut deps = Vec::new();
        extract_imports(&tree, SAMPLE, "hello.adb", &mut deps);
        assert!(
            deps.iter().any(|d| d.target.contains("Ada.Text_IO")),
            "expected import of Ada.Text_IO, got {:?}",
            deps
        );
    }

    #[test]
    fn ada_extract_calls() {
        let tree = parse(SAMPLE);
        let mut calls = Vec::new();
        extract_calls(&tree, SAMPLE, "hello.adb", &mut calls);
        assert!(
            calls.iter().any(|c| c.callee == "Put_Line"),
            "expected call to Put_Line, got {:?}",
            calls
        );
    }
}
