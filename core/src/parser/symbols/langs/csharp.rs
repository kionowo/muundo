//! C#: members throughout their type, locals from their declaration, and a
//! `using` alias as the one import that binds a name.

use super::super::grammar::{
    if_chain_arm, value_of, Arm, Assigned, Bound, Grammar, Opens, Touched,
};
use super::super::{BindingKind, Value};
use super::{block_under, children, Touch};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of C#, as the shared builder asks it.
pub(super) struct CSharp;

const FUNCTIONS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "destructor_declaration",
    "local_function_statement",
    "lambda_expression",
    "anonymous_method_expression",
    "operator_declaration",
    "conversion_operator_declaration",
    "accessor_declaration",
];
const CLASSES: &[&str] = &[
    "class_declaration",
    "struct_declaration",
    "interface_declaration",
    "record_declaration",
    "enum_declaration",
];
const BRANCHES: &[&str] = &[
    "if_statement",
    "try_statement",
    "catch_clause",
    "finally_clause",
];
const LOOPS: &[&str] = &[
    "for_statement",
    "foreach_statement",
    "while_statement",
    "do_statement",
];

const TOUCH: Touch = Touch {
    arguments: &["argument_list"],
    argument_wrappers: &["argument"],
    assignments: &["assignment_expression"],
    left: "left",
    right: "right",
    accesses: &["member_access_expression", "element_access_expression"],
    returns: &["return_statement"],
    literals: &["initializer_expression", "collection_expression"],
    declarators: &[],
    updates: &[],
    names: &["identifier"],
};

impl Grammar for CSharp {
    /// The scopes C# opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        let kind = node.kind();
        if FUNCTIONS.contains(&kind) {
            return Some(Opens::FUNCTION);
        }
        if CLASSES.contains(&kind) {
            return Some(Opens::CLASS);
        }
        match kind {
            "namespace_declaration" | "file_scoped_namespace_declaration" => Some(Opens::NAMESPACE),
            "block" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_statement" | "foreach_statement" => Some(Opens::BLOCK.repeating()),
            "catch_clause" | "switch_section" => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in C# is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        match node.kind() {
            "block" => if_chain_arm(node, "if_statement", None),
            "switch_section" => {
                let switch = node.up()?;
                let complete = children(switch).into_iter().any(|s| {
                    children(s)
                        .iter()
                        .any(|l| l.kind() == "default_switch_label")
                });
                Some(Arm {
                    group: switch.id(),
                    complete,
                })
            }
            _ => None,
        }
    }

    /// The names a node written in C# binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        if let Some(kind) = declaring_kind(node.kind()) {
            return named(node, kind, out);
        }
        match node.kind() {
            "parameter" => named_here(node, BindingKind::Parameter, Value::Declaration, out),
            "variable_declarator" => declarator(node, source, out),
            "property_declaration" => property(node, out),
            "foreach_statement" => loop_variable(node, out),
            "catch_declaration" => named_here(node, BindingKind::Local, Value::Opaque, out),
            "using_directive" => alias(node, source, out),
            _ => {}
        }
    }

    /// The assignments C# writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        match node.kind() {
            "assignment_expression" => assignment(node, source, out),
            "postfix_unary_expression" | "prefix_unary_expression" => {
                if let Some(name) = children(node)
                    .into_iter()
                    .find(|c| c.kind() == "identifier")
                {
                    out.push(Assigned {
                        name,
                        value: Value::Opaque,
                    });
                }
            }
            _ => {}
        }
    }

    /// What a node written in C# does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// What a node declares by its `name`, where it declares something that is
/// bound around it and visible throughout: a method, a namespace, a type.
fn declaring_kind(kind: &str) -> Option<BindingKind> {
    match kind {
        "method_declaration" | "local_function_statement" => Some(BindingKind::Function),
        "namespace_declaration" | "file_scoped_namespace_declaration" => {
            Some(BindingKind::Namespace)
        }
        k if CLASSES.contains(&k) => Some(BindingKind::Class),
        _ => None,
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

/// A node's `name` field, bound where it is.
fn named_here<'t>(node: Node<'t>, kind: BindingKind, value: Value, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(Bound::here(name, kind, value));
    }
}

/// `var q = G();` — a local holding what its initialiser wrote; a field,
/// visible throughout its type.
fn declarator<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    let value = children(node)
        .into_iter()
        .rev()
        .find(|c| *c != name)
        .map(|v| value_of(initialiser(v), source))
        .unwrap_or(Value::Opaque);
    let member = super::under(
        node,
        &["field_declaration", "event_field_declaration"],
        &["block"],
    );
    let bound = Bound::here(name, BindingKind::Local, value);
    out.push(if member { bound.hoisted() } else { bound });
}

/// A property, visible throughout its type and holding nothing readable.
fn property<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(Bound::here(name, BindingKind::Local, Value::Opaque).hoisted());
    }
}

/// `foreach (var i in xs)` binds `i` in the loop.
fn loop_variable<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    if let Some(left) = node
        .child_by_field_name("left")
        .filter(|l| l.kind() == "identifier")
    {
        out.push(Bound::here(left, BindingKind::Local, Value::Opaque));
    }
}

/// `using X = A.B;` binds `X`; a plain `using A.B;` binds no name.
fn alias<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let (Some(alias), Some(path)) = (
        node.child_by_field_name("name"),
        children(node).last().copied(),
    ) else {
        return;
    };
    if alias.kind() != "identifier" || path == alias {
        return;
    }
    let value = Value::Import {
        module: node_text(path, source).to_string(),
        name: "*".to_string(),
    };
    out.push(Bound::here(alias, BindingKind::Import, value).hoisted());
}

/// `x = value` writes; `x += value` writes something unread.
fn assignment<'t>(node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
    let (Some(left), Some(right)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    if left.kind() != "identifier" {
        return;
    }
    let plain = node
        .child_by_field_name("operator")
        .is_none_or(|o| node_text(o, source) == "=");
    out.push(Assigned {
        name: left,
        value: if plain {
            value_of(right, source)
        } else {
            Value::Opaque
        },
    });
}

/// The expression inside an `= value` clause, where the grammar wraps one.
fn initialiser(node: Node) -> Node {
    if node.kind() == "equals_value_clause" {
        node.named_child(0).unwrap_or(node)
    } else {
        node
    }
}
