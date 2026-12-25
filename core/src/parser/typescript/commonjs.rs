//! Explicit CommonJS property exports read in module execution order.
use crate::parser::node_text;
use crate::parser::parents::Up;
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

/// Export names mapped to the identities already emitted by the parser.
type Members = HashMap<String, String>;

/// Read only direct assignments; control flow or mutations with unknown effects
/// clear the proof. Replacing module.exports detaches the original exports alias.
pub(super) fn members(tree: &Tree, source: &str) -> Option<Members> {
    let mut found = None;
    let mut alias_live = true;
    let mut cursor = tree.root_node().walk();
    for statement in tree.root_node().named_children(&mut cursor) {
        if !mentions_exports(statement, source) {
            continue;
        }
        let map = found.get_or_insert_with(Members::new);
        if let Some(assignment) = the_assignment_of(statement) {
            apply_assignment(assignment, source, map, &mut alias_live);
        } else if !only_symbol_keys_written(statement, source) {
            map.clear();
            return found;
        }
    }
    found
}

/// The assignment a top-level statement makes: `module.exports = {…}`, or the
/// one a declaration's value chains — `const proto = module.exports = {…}`,
/// how koa's `context.js` exports its methods while keeping a local name.
fn the_assignment_of(statement: Node) -> Option<Node> {
    match statement.kind() {
        "expression_statement" => statement
            .named_child(0)
            .filter(|n| n.kind() == "assignment_expression"),
        "lexical_declaration" | "variable_declaration" if statement.named_child_count() == 1 => {
            statement
                .named_child(0)?
                .child_by_field_name("value")
                .filter(|n| n.kind() == "assignment_expression")
        }
        _ => None,
    }
}

/// `if (util.inspect.custom) { module.exports[util.inspect.custom] = … }`
/// writes a key no call can name with a dot: the members stand.
fn only_symbol_keys_written(statement: Node, source: &str) -> bool {
    let mut writes = 0;
    let mut other = false;
    crate::parser::walk_tree(statement, &mut |n| {
        if n.kind() != "assignment_expression" {
            return;
        }
        let Some(left) = n.child_by_field_name("left") else {
            return;
        };
        let target = crate::parser::called_expression_text(left, source);
        if !target.starts_with("module.exports") && !target.starts_with("exports") {
            return;
        }
        let computed = left.kind() == "subscript_expression"
            && left
                .child_by_field_name("index")
                .is_some_and(|i| !matches!(i.kind(), "string" | "template_string" | "number"));
        if computed {
            writes += 1;
        } else {
            other = true;
        }
    });
    writes > 0 && !other
}

/// Whether a statement can touch the CommonJS export objects.
fn mentions_exports(node: Node, source: &str) -> bool {
    let mut found = false;
    crate::parser::walk_tree(node, &mut |n| {
        if matches!(
            n.kind(),
            "identifier" | "property_identifier" | "string_fragment"
        ) && node_text(n, source) == "exports"
        {
            found = true;
        }
    });
    found
}

/// Apply a known property write, whole-object replacement, or alias detachment.
fn apply_assignment(node: Node, source: &str, map: &mut Members, alias_live: &mut bool) {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        map.clear();
        return;
    };
    match crate::parser::called_expression_text(left, source).as_str() {
        "module.exports" => {
            map.clear();
            *alias_live = false;
            object_members(right, source, map);
        }
        "exports" => {
            map.clear();
            *alias_live = crate::parser::called_expression_text(right, source) == "module.exports";
        }
        _ => write_property(left, right, source, map, *alias_live),
    }
}

/// A property belongs to the export object only through its actual receiver.
fn write_property(left: Node, right: Node, source: &str, map: &mut Members, alias_live: bool) {
    let Some(object) = left.child_by_field_name("object") else {
        map.clear();
        return;
    };
    let owner = crate::parser::called_expression_text(object, source);
    if owner == "exports" && !alias_live {
        return;
    }
    if !matches!(owner.as_str(), "exports" | "module.exports") {
        map.clear();
        return;
    }
    let Some(property) = left.child_by_field_name("property") else {
        map.clear();
        return;
    };
    let name = node_text(property, source);
    map.remove(name);
    let identity = format!("{}::{name}", owner.replace('.', "::"));
    if let Some(target) = value_name(right, source, &identity) {
        map.insert(name.to_string(), target);
    }
}

/// Named functions and inline callables have exact parser identities.
fn value_name(value: Node, source: &str, inline_name: &str) -> Option<String> {
    match value.kind() {
        "identifier" => Some(node_text(value, source).to_string()),
        "function_expression" | "arrow_function" | "generator_function" | "method_definition" => {
            Some(inline_name.to_string())
        }
        _ => None,
    }
}

/// Read a literal export object; an unknown spread or computed key clears prior
/// properties, while a later explicit property can establish its own fact again.
fn object_members(node: Node, source: &str, map: &mut Members) {
    if node.kind() != "object" {
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some((key, target)) = object_member(child, source) {
            map.remove(&key);
            if let Some(target) = target {
                map.insert(key, target);
            }
        } else if child.kind() != "comment" {
            map.clear();
        }
    }
}

/// One literal object's key and its optional callable identity.
fn object_member(node: Node, source: &str) -> Option<(String, Option<String>)> {
    if node.kind() == "shorthand_property_identifier" {
        let name = node_text(node, source).to_string();
        return Some((name.clone(), Some(name)));
    }
    let key = node
        .child_by_field_name("key")
        .or_else(|| node.child_by_field_name("name"))?;
    if !matches!(key.kind(), "property_identifier" | "identifier") {
        return None;
    }
    let name = node_text(key, source).to_string();
    let value = node.child_by_field_name("value").unwrap_or(node);
    Some((name.clone(), value_name(value, source, &name)))
}

/// File-wide bindings cannot prove a receiver that another scope or assignment
/// also binds. Record these conflicts until imports carry lexical scope ranges.
pub(super) fn shadowed_names(tree: &Tree, source: &str) -> std::collections::HashSet<String> {
    let mut blocked = std::collections::HashSet::new();
    let mut declared = std::collections::HashSet::new();
    let receivers = super::collect_required_modules(tree, source)
        .into_iter()
        .filter(|(_, exported, _)| exported == crate::parser::DEFAULT_EXPORT_SENTINEL)
        .map(|(name, _, _)| name)
        .collect();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        block_receiver_effects(node, source, &receivers, &mut blocked);
        match node.kind() {
            "formal_parameters" => add_identifiers(node, source, &mut blocked),
            "function_declaration" => block_custom_require(node, source, &mut blocked),
            "assignment_expression" | "augmented_assignment_expression" => {
                if let Some(left) = node.child_by_field_name("left") {
                    add_identifiers(left, source, &mut blocked);
                }
            }
            "variable_declarator" => {
                block_conflicting_declaration(node, source, &mut declared, &mut blocked)
            }
            _ => {}
        }
    });
    blocked
}

/// Module objects may be mutated through a copied reference or an argument.
/// Only imported receivers are invalidated by escaping values: publishing a
/// local function as exports.etag does not itself reassign that function.
fn block_receiver_effects(
    node: Node,
    source: &str,
    receivers: &std::collections::HashSet<String>,
    blocked: &mut std::collections::HashSet<String>,
) {
    let value = match node.kind() {
        "assignment_expression" | "augmented_assignment_expression" => {
            node.child_by_field_name("right")
        }
        "variable_declarator" => node.child_by_field_name("value"),
        "call_expression" | "new_expression" => node.child_by_field_name("arguments"),
        "update_expression" => node.child_by_field_name("argument"),
        "unary_expression"
            if node
                .child_by_field_name("operator")
                .is_some_and(|op| node_text(op, source) == "delete") =>
        {
            node.child_by_field_name("argument")
        }
        "return_statement" | "yield_expression" => Some(node),
        _ => None,
    };
    if let Some(value) = value {
        let mut mentioned = std::collections::HashSet::new();
        add_escaping_identifiers(value, source, &mut mentioned);
        blocked.extend(
            mentioned
                .into_iter()
                .filter(|name| receivers.contains(name)),
        );
    }
}

/// A call result is not an alias of its receiver. Its arguments are handled
/// separately by the outer walk; literal containers still expose their values.
fn add_escaping_identifiers(
    node: Node,
    source: &str,
    names: &mut std::collections::HashSet<String>,
) {
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        if matches!(current.kind(), "call_expression" | "new_expression") {
            continue;
        }
        if matches!(
            current.kind(),
            "identifier" | "shorthand_property_identifier"
        ) {
            names.insert(node_text(current, source).to_string());
            continue;
        }
        let mut cursor = current.walk();
        pending.extend(current.named_children(&mut cursor));
    }
}

/// Add names from a binding pattern; extra property names only reduce certainty.
fn add_identifiers(node: Node, source: &str, names: &mut std::collections::HashSet<String>) {
    crate::parser::walk_tree(node, &mut |child| {
        if matches!(
            child.kind(),
            "identifier" | "shorthand_property_identifier_pattern"
        ) {
            names.insert(node_text(child, source).to_string());
        }
    });
}

/// A nested or repeated declaration cannot share a file-wide import binding.
fn block_conflicting_declaration(
    node: Node,
    source: &str,
    declared: &mut std::collections::HashSet<String>,
    blocked: &mut std::collections::HashSet<String>,
) {
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    let mut names = std::collections::HashSet::new();
    add_identifiers(name, source, &mut names);
    for name in names {
        if name == "require"
            || !declared.insert(name.clone())
            || !node
                .up()
                .and_then(|p| p.up())
                .is_some_and(|p| p.kind() == "program")
        {
            blocked.insert(name);
        }
    }
}

/// A locally declared require function is not the CommonJS loader.
fn block_custom_require(node: Node, source: &str, blocked: &mut std::collections::HashSet<String>) {
    if node
        .child_by_field_name("name")
        .is_some_and(|name| node_text(name, source) == "require")
    {
        blocked.insert("require".to_string());
    }
}

/// Only the current whole-module assignment can forward an import. An earlier
/// require followed by replacement or conditional writes is no forwarding proof.
pub(super) fn forwarded_module(tree: &Tree, source: &str) -> Option<String> {
    let mut forwarded = None;
    let mut cursor = tree.root_node().walk();
    for statement in tree.root_node().named_children(&mut cursor) {
        if mentions_exports(statement, source) {
            forwarded = direct_forward(statement, source);
        }
    }
    forwarded
}

/// The literal require in a direct module.exports assignment, if present.
fn direct_forward(statement: Node, source: &str) -> Option<String> {
    if statement.kind() != "expression_statement" {
        return None;
    }
    let assignment = statement.named_child(0)?;
    if assignment.kind() != "assignment_expression" {
        return None;
    }
    let left = assignment.child_by_field_name("left")?;
    if crate::parser::called_expression_text(left, source) != "module.exports" {
        return None;
    }
    super::required_module(assignment.child_by_field_name("right")?, source)
}
