//! Rust: every block is a scope, items are visible throughout theirs, and a
//! `let` shadows rather than assigns.

use super::super::grammar::{
    if_chain_arm, value_of, Arm, Assigned, Bound, Grammar, Opens, Touched,
};
use super::super::{BindingKind, Value};
use super::{block_under, children, Touch};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of Rust, as the shared builder asks it.
pub(super) struct Rust;

const BRANCHES: &[&str] = &["if_expression", "else_clause", "match_arm"];
const LOOPS: &[&str] = &["for_expression", "while_expression", "loop_expression"];

const TOUCH: Touch = Touch {
    arguments: &["arguments"],
    argument_wrappers: &["reference_expression"],
    assignments: &["assignment_expression", "compound_assignment_expr"],
    left: "left",
    right: "right",
    accesses: &["field_expression", "index_expression"],
    returns: &["return_expression"],
    literals: &["array_expression", "tuple_expression", "field_initializer"],
    declarators: &[("let_declaration", "value")],
    updates: &[],
    names: &["identifier"],
};

impl Grammar for Rust {
    /// The scopes Rust opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        match node.kind() {
            "function_item" | "closure_expression" | "function_signature_item" => {
                Some(Opens::FUNCTION)
            }
            "impl_item" | "trait_item" => Some(Opens::CLASS.members_hidden()),
            "mod_item" => Some(Opens::NAMESPACE),
            "block" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_expression" | "while_expression" | "loop_expression" => {
                Some(Opens::BLOCK.repeating())
            }
            "match_arm" => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in Rust is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        match node.kind() {
            "block" => if_chain_arm(node, "if_expression", Some("else_clause")),
            // A `match` is exhaustive, or it does not compile.
            "match_arm" => node.up().and_then(|b| b.up()).map(|m| Arm {
                group: m.id(),
                complete: true,
            }),
            _ => None,
        }
    }

    /// The names a node written in Rust binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        match node.kind() {
            "function_item" | "function_signature_item" => named(node, BindingKind::Function, out),
            "struct_item" | "enum_item" | "union_item" | "type_item" | "trait_item" => {
                named(node, BindingKind::Class, out)
            }
            "mod_item" => named(node, BindingKind::Namespace, out),
            "parameters" | "closure_parameters" => parameters(node, out),
            "let_declaration" => {
                let value = node
                    .child_by_field_name("value")
                    .map(|v| value_of(v, source))
                    .unwrap_or(Value::Opaque);
                bind_pattern(
                    node.child_by_field_name("pattern"),
                    value,
                    BindingKind::Local,
                    out,
                );
            }
            "let_condition" | "for_expression" | "match_arm" => {
                bind_pattern(
                    node.child_by_field_name("pattern"),
                    Value::Opaque,
                    BindingKind::Local,
                    out,
                );
            }
            "use_declaration" => {
                if let Some(argument) = node.child_by_field_name("argument") {
                    imported(argument, "", source, out);
                }
            }
            _ => {}
        }
    }

    /// The assignments Rust writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        if !matches!(
            node.kind(),
            "assignment_expression" | "compound_assignment_expr"
        ) {
            return;
        }
        if let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) {
            if left.kind() == "identifier" {
                let opaque = node.kind() == "compound_assignment_expr";
                out.push(Assigned {
                    name: left,
                    value: if opaque {
                        Value::Opaque
                    } else {
                        value_of(right, source)
                    },
                });
            }
        }
    }

    /// What a node written in Rust does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// An item's name: bound outside the item, visible throughout the scope.
fn named<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(
            Bound::here(name, kind, Value::Declaration)
                .enclosing()
                .hoisted(),
        );
    }
}

/// The names a parameter list binds; `self` is not one of them.
fn parameters<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    for child in children(node) {
        match child.kind() {
            "parameter" => bind_pattern(
                child.child_by_field_name("pattern"),
                Value::Declaration,
                BindingKind::Parameter,
                out,
            ),
            "identifier" => out.push(Bound::here(
                child,
                BindingKind::Parameter,
                Value::Declaration,
            )),
            _ => {}
        }
    }
}

/// Every name a pattern binds. A pattern's `type` is a path, not a name it
/// binds, so `Some(x)` binds `x` alone.
fn bind_pattern<'t>(
    pattern: Option<Node<'t>>,
    value: Value,
    kind: BindingKind,
    out: &mut Vec<Bound<'t>>,
) {
    let Some(pattern) = pattern else {
        return;
    };
    if pattern.kind() == "identifier" {
        out.push(Bound::here(pattern, kind, value));
        return;
    }
    let mut pending = vec![pattern];
    while let Some(current) = pending.pop() {
        if current.kind() == "identifier" {
            out.push(Bound::here(current, kind, Value::Opaque));
        } else {
            pending.extend(parts_of_a_pattern(current).into_iter().rev());
        }
    }
}

/// The children of a pattern node that may bind names.
fn parts_of_a_pattern(node: Node) -> Vec<Node> {
    match node.kind() {
        "tuple_struct_pattern" | "struct_pattern" => children(node)
            .into_iter()
            .filter(|child| node.child_by_field_name("type") != Some(*child))
            .collect(),
        "field_pattern" => node
            .child_by_field_name("pattern")
            .or_else(|| node.child_by_field_name("name"))
            .into_iter()
            .collect(),
        "mut_pattern" | "ref_pattern" | "reference_pattern" | "tuple_pattern" | "slice_pattern"
        | "or_pattern" | "match_pattern" | "captured_pattern" => children(node),
        _ => Vec::new(),
    }
}

/// `use a::b::{c as d, e}`: each leaf, under the path above it.
fn imported<'t>(node: Node<'t>, prefix: &str, source: &str, out: &mut Vec<Bound<'t>>) {
    match node.kind() {
        "identifier" => {
            let name = node_text(node, source);
            if name != "self" {
                out.push(import(node, prefix, name).hoisted());
            }
        }
        "scoped_identifier" => scoped(node, prefix, source, out),
        "use_as_clause" => aliased(node, prefix, source, out),
        "scoped_use_list" => {
            let module = node
                .child_by_field_name("path")
                .map(|p| joined(prefix, node_text(p, source)))
                .unwrap_or_else(|| prefix.to_string());
            if let Some(list) = node.child_by_field_name("list") {
                imported(list, &module, source, out);
            }
        }
        "use_list" => {
            for child in children(node) {
                imported(child, prefix, source, out);
            }
        }
        _ => {}
    }
}

/// `a::b::c`: `c` bound under `a::b`, itself under the path written before.
fn scoped<'t>(node: Node<'t>, prefix: &str, source: &str, out: &mut Vec<Bound<'t>>) {
    let (Some(path), Some(name)) = (
        node.child_by_field_name("path"),
        node.child_by_field_name("name"),
    ) else {
        return;
    };
    let module = joined(prefix, node_text(path, source));
    out.push(import(name, &module, node_text(name, source)).hoisted());
}

/// `c as d`: `d` bound to `c`, under the path written before it.
fn aliased<'t>(node: Node<'t>, prefix: &str, source: &str, out: &mut Vec<Bound<'t>>) {
    let (Some(path), Some(alias)) = (
        node.child_by_field_name("path"),
        node.child_by_field_name("alias"),
    ) else {
        return;
    };
    let written = node_text(path, source);
    let (module, name) = match written.rsplit_once("::") {
        Some((m, n)) => (joined(prefix, m), n),
        None => (prefix.to_string(), written),
    };
    out.push(import(alias, &module, name).hoisted());
}

/// A path under a prefix, or the path alone where there is none.
fn joined(prefix: &str, tail: &str) -> String {
    if prefix.is_empty() {
        tail.to_string()
    } else {
        format!("{prefix}::{tail}")
    }
}

/// One imported name.
fn import<'t>(bound: Node<'t>, module: &str, name: &str) -> Bound<'t> {
    Bound::here(
        bound,
        BindingKind::Import,
        Value::Import {
            module: module.to_string(),
            name: name.to_string(),
        },
    )
}
