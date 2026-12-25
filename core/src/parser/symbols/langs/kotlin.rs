//! Kotlin, through `tree-sitter-kotlin-ng`, whose nodes carry few field names.

use super::super::grammar::{value_of, Arm, Assigned, Bound, Grammar, Opens, Touched};
use super::super::{BindingKind, Value};
use super::{block_under, children, Touch};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of Kotlin, as the shared builder asks it.
pub(super) struct Kotlin;

const FUNCTIONS: &[&str] = &[
    "function_declaration",
    "lambda_literal",
    "anonymous_function",
    "secondary_constructor",
];
const CLASSES: &[&str] = &[
    "class_declaration",
    "object_declaration",
    "companion_object",
];
const BRANCHES: &[&str] = &[
    "if_expression",
    "when_entry",
    "try_expression",
    "catch_block",
    "finally_block",
];
const LOOPS: &[&str] = &["for_statement", "while_statement", "do_while_statement"];
/// The children of a property that are not its value.
const NOT_A_VALUE: &[&str] = &[
    "variable_declaration",
    "modifiers",
    "user_type",
    "nullable_type",
    "getter",
    "setter",
    "type_parameters",
    "receiver_type",
];

const TOUCH: Touch = Touch {
    arguments: &["value_arguments"],
    argument_wrappers: &["value_argument"],
    assignments: &["assignment"],
    left: "left",
    right: "right",
    accesses: &["navigation_expression", "indexing_expression"],
    returns: &["return_expression", "jump_expression"],
    literals: &["collection_literal"],
    declarators: &[],
    updates: &[],
    names: &["identifier", "simple_identifier"],
};

impl Grammar for Kotlin {
    /// The scopes Kotlin opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        let kind = node.kind();
        if FUNCTIONS.contains(&kind) {
            return Some(Opens::FUNCTION);
        }
        if CLASSES.contains(&kind) {
            return Some(Opens::CLASS);
        }
        match kind {
            "block" | "control_structure_body" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_statement" => Some(Opens::BLOCK.repeating()),
            "catch_block" => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in Kotlin is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        if !matches!(node.kind(), "block" | "control_structure_body") {
            return None;
        }
        let parent = node.up()?;
        match parent.kind() {
            // An `if` holds its arms as direct children; a bare second block is
            // its `else`.
            "if_expression" => {
                let blocks = children(parent)
                    .into_iter()
                    .filter(|c| matches!(c.kind(), "block" | "control_structure_body"))
                    .count();
                Some(Arm {
                    group: parent.id(),
                    complete: blocks >= 2,
                })
            }
            "when_entry" => {
                let when = parent.up()?;
                let complete = children(when).iter().any(|e| {
                    e.kind() == "when_entry" && children(*e).iter().any(|c| c.kind() == "else")
                });
                Some(Arm {
                    group: when.id(),
                    complete,
                })
            }
            _ => None,
        }
    }

    /// The names a node written in Kotlin binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        let kind = node.kind();
        match kind {
            "function_declaration" => named(node, BindingKind::Function, out),
            k if CLASSES.contains(&k) => named(node, BindingKind::Class, out),
            "parameter" | "class_parameter" => parameter(node, out),
            "lambda_parameters" => declared_as(node, BindingKind::Parameter, out),
            "property_declaration" => property(node, source, out),
            "for_statement" => declared_as(node, BindingKind::Local, out),
            "import" => imported(node, source, out),
            _ => {}
        }
    }

    /// The assignments Kotlin writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        if node.kind() != "assignment" {
            return;
        }
        let parts = children(node);
        let (Some(target), Some(value)) = (parts.first(), parts.last()) else {
            return;
        };
        if parts.len() >= 2 && matches!(target.kind(), "identifier" | "simple_identifier") {
            out.push(Assigned {
                name: *target,
                value: value_of(*value, source),
            });
        }
    }

    /// What a node written in Kotlin does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// A declaration's name, bound around it and visible throughout.
fn named<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(
            Bound::here(name, kind, Value::Declaration)
                .enclosing()
                .hoisted(),
        );
    }
}

/// A parameter's name is its first identifier child.
fn parameter<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = children(node)
        .into_iter()
        .find(|c| c.kind() == "identifier")
    {
        out.push(Bound::here(
            name,
            BindingKind::Parameter,
            Value::Declaration,
        ));
    }
}

/// Every name declared under a node, as this kind: a lambda's parameters
/// hold themselves, a loop's variables hold nothing readable.
fn declared_as<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>) {
    let value = if kind == BindingKind::Parameter {
        Value::Declaration
    } else {
        Value::Opaque
    };
    for name in names_declared(node) {
        out.push(Bound::here(name, kind, value.clone()));
    }
}

/// `val q = g()`: each declared name holds what the last child that is not
/// a type or a modifier wrote; a class property is visible throughout.
fn property<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let parts = children(node);
    let value = parts
        .iter()
        .rev()
        .find(|c| !NOT_A_VALUE.contains(&c.kind()))
        .map(|v| value_of(*v, source))
        .unwrap_or(Value::Opaque);
    let member = node.up().is_some_and(|p| p.kind() == "class_body");
    for name in names_declared(node) {
        let bound = Bound::here(name, BindingKind::Local, value.clone());
        out.push(if member { bound.hoisted() } else { bound });
    }
}

/// The identifiers under this node's `variable_declaration` children: a
/// property, a lambda's parameters, a loop variable, a destructuring.
fn names_declared(node: Node) -> Vec<Node> {
    let mut found = Vec::new();
    for child in children(node) {
        match child.kind() {
            "variable_declaration" => found.extend(
                children(child)
                    .into_iter()
                    .find(|c| c.kind() == "identifier"),
            ),
            "multi_variable_declaration" => found.extend(names_declared(child)),
            _ => {}
        }
    }
    found
}

/// `import a.b.C` binds `C`; `import a.b.C as D` binds `D`.
fn imported<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let parts = children(node);
    let Some(path) = parts.iter().find(|c| c.kind() == "qualified_identifier") else {
        return;
    };
    let segments = children(*path);
    let Some(leaf) = segments.last() else {
        return;
    };
    let written = node_text(*path, source);
    if written.ends_with('*') {
        return;
    }
    let module = written
        .rsplit_once('.')
        .map(|(m, _)| m)
        .unwrap_or("")
        .to_string();
    let alias = parts
        .iter()
        .skip(1)
        .find(|c| c.kind() == "identifier")
        .copied();
    let value = Value::Import {
        module,
        name: node_text(*leaf, source).to_string(),
    };
    out.push(Bound::here(alias.unwrap_or(*leaf), BindingKind::Import, value).hoisted());
}
