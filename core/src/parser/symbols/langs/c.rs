//! C and C++: a declarator wraps its name in pointers, references and arrays,
//! and only a definition's parameters are bound.

use super::super::grammar::{
    if_chain_arm, value_of, Arm, Assigned, Bound, Grammar, Opens, Touched,
};
use super::super::{BindingKind, Value};
use super::{block_under, children, declarator_name, under, Touch};
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of C and C++, as the shared builder asks it.
pub(super) struct C;

const NAMES: &[&str] = &[
    "identifier",
    "field_identifier",
    "destructor_name",
    "operator_name",
];
const BRANCHES: &[&str] = &[
    "if_statement",
    "else_clause",
    "try_statement",
    "catch_clause",
];
const LOOPS: &[&str] = &[
    "for_statement",
    "for_range_loop",
    "while_statement",
    "do_statement",
];
const TYPES: &[&str] = &["class_specifier", "struct_specifier", "union_specifier"];
const PARAMETERS: &[&str] = &[
    "parameter_declaration",
    "optional_parameter_declaration",
    "variadic_parameter_declaration",
];
/// The declarator kinds a declaration writes its names through.
const DECLARATORS: &[&str] = &[
    "identifier",
    "field_identifier",
    "pointer_declarator",
    "reference_declarator",
    "array_declarator",
    "function_declarator",
    "parenthesized_declarator",
];

const TOUCH: Touch = Touch {
    arguments: &["argument_list"],
    argument_wrappers: &["pointer_expression"],
    assignments: &["assignment_expression"],
    left: "left",
    right: "right",
    accesses: &[
        "field_expression",
        "subscript_expression",
        "pointer_expression",
    ],
    returns: &["return_statement"],
    literals: &["initializer_list"],
    declarators: &[("init_declarator", "value")],
    updates: &["update_expression"],
    names: &["identifier"],
};

impl Grammar for C {
    /// The scopes C and C++ opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        let kind = node.kind();
        if TYPES.contains(&kind) && node.child_by_field_name("body").is_some() {
            return Some(Opens::CLASS);
        }
        match kind {
            "function_definition" | "lambda_expression" => Some(Opens::FUNCTION),
            "namespace_definition" => Some(Opens::NAMESPACE),
            "compound_statement" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_statement" | "for_range_loop" => Some(Opens::BLOCK.repeating()),
            "catch_clause" | "case_statement" => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in C and C++ is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        match node.kind() {
            "compound_statement" => if_chain_arm(node, "if_statement", Some("else_clause")),
            "case_statement" => {
                let body = node.up()?;
                let complete = children(body).iter().any(|c| {
                    c.kind() == "case_statement" && c.child_by_field_name("value").is_none()
                });
                Some(Arm {
                    group: body.id(),
                    complete,
                })
            }
            _ => None,
        }
    }

    /// The names a node written in C and C++ binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        let kind = node.kind();
        match kind {
            k if TYPES.contains(&k) => named(node, BindingKind::Class, out),
            "namespace_definition" => named(node, BindingKind::Namespace, out),
            "function_definition" => defined_function(node, out),
            k if PARAMETERS.contains(&k) => parameter(node, out),
            "declaration" | "field_declaration" => declared(node, source, out),
            "for_range_loop" => {
                if let Some(name) = leaf_of(node, &["identifier"]) {
                    out.push(Bound::here(name, BindingKind::Local, Value::Opaque));
                }
            }
            _ => {}
        }
    }

    /// The assignments C and C++ writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        match node.kind() {
            "assignment_expression" => assignment(node, source, out),
            "update_expression" => {
                if let Some(name) = node
                    .child_by_field_name("argument")
                    .filter(|a| a.kind() == "identifier")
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

    /// What a node written in C and C++ does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// A type's or namespace's name, bound around it and visible throughout.
fn named<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(
            Bound::here(name, kind, Value::Declaration)
                .enclosing()
                .hoisted(),
        );
    }
}

/// The leaf name of a node's `declarator`.
fn leaf_of<'t>(node: Node<'t>, names: &[&str]) -> Option<Node<'t>> {
    node.child_by_field_name("declarator")
        .and_then(|d| declarator_name(d, names))
}

/// A function definition's name, through its declarator.
fn defined_function<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = leaf_of(node, NAMES) {
        out.push(
            Bound::here(name, BindingKind::Function, Value::Declaration)
                .enclosing()
                .hoisted(),
        );
    }
}

/// A parameter of a DEFINITION. A prototype's parameters bind nothing: there
/// is no body for them to be visible in.
fn parameter<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    let in_a_body = under(
        node,
        &["function_definition", "lambda_expression"],
        &["declaration", "field_declaration"],
    );
    if let (true, Some(name)) = (in_a_body, leaf_of(node, &["identifier"])) {
        out.push(Bound::here(
            name,
            BindingKind::Parameter,
            Value::Declaration,
        ));
    }
}

/// The names a declaration binds: a local with its initialiser, a member
/// visible throughout its type, a function prototype or member function
/// declared by name. A declarator is read down to its leaf.
fn declared<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let member = node.kind() == "field_declaration";
    for part in children(node) {
        let (declarator, value) = match part.kind() {
            "init_declarator" => (
                part.child_by_field_name("declarator"),
                part.child_by_field_name("value"),
            ),
            k if DECLARATORS.contains(&k) => (Some(part), None),
            _ => continue,
        };
        if let Some(bound) = one_declarator(declarator, value, member, source) {
            out.push(bound);
        }
    }
}

/// One declarator's binding: a function where the chain holds a function
/// declarator, else a local holding what its value wrote.
fn one_declarator<'t>(
    declarator: Option<Node<'t>>,
    value: Option<Node<'t>>,
    member: bool,
    source: &str,
) -> Option<Bound<'t>> {
    let declarator = declarator?;
    let name = declarator_name(declarator, NAMES)?;
    let is_function = contains_kind(declarator, "function_declarator");
    let (kind, value) = match (is_function, value) {
        (true, _) => (BindingKind::Function, Value::Declaration),
        (false, Some(v)) => (BindingKind::Local, value_of(v, source)),
        (false, None) => (BindingKind::Local, Value::Opaque),
    };
    let bound = Bound::here(name, kind, value);
    Some(if member || is_function {
        bound.hoisted()
    } else {
        bound
    })
}

/// `x = value` writes; any other operator writes something unread.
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
        .is_none_or(|o| crate::parser::node_text(o, source) == "=");
    out.push(Assigned {
        name: left,
        value: if plain {
            value_of(right, source)
        } else {
            Value::Opaque
        },
    });
}

/// Whether a declarator chain contains a node of this kind.
fn contains_kind(node: Node, kind: &str) -> bool {
    let mut current = node;
    for _ in 0..32 {
        if current.kind() == kind {
            return true;
        }
        match current.child_by_field_name("declarator") {
            Some(inner) => current = inner,
            None => return false,
        }
    }
    false
}
