//! Java: members are visible throughout their class, locals from where they
//! are declared.

use super::super::grammar::{
    if_chain_arm, value_of, Arm, Assigned, Bound, Grammar, Opens, Touched,
};
use super::super::{BindingKind, Value};
use super::{block_under, children, Touch};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of Java, as the shared builder asks it.
pub(super) struct Java;

const FUNCTIONS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "compact_constructor_declaration",
    "lambda_expression",
    "static_initializer",
];
const CLASSES: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
];
const BRANCHES: &[&str] = &[
    "if_statement",
    "try_statement",
    "try_with_resources_statement",
    "catch_clause",
    "finally_clause",
];
const CASES: &[&str] = &["switch_block_statement_group", "switch_rule"];
const LOOPS: &[&str] = &[
    "for_statement",
    "enhanced_for_statement",
    "while_statement",
    "do_statement",
];

const TOUCH: Touch = Touch {
    arguments: &["argument_list"],
    argument_wrappers: &[],
    assignments: &["assignment_expression"],
    left: "left",
    right: "right",
    accesses: &["field_access", "array_access"],
    returns: &["return_statement"],
    literals: &["array_initializer"],
    declarators: &[("variable_declarator", "value")],
    updates: &[],
    names: &["identifier"],
};

impl Grammar for Java {
    /// The scopes Java opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        let kind = node.kind();
        if FUNCTIONS.contains(&kind) {
            return Some(Opens::FUNCTION);
        }
        if CLASSES.contains(&kind) {
            return Some(Opens::CLASS);
        }
        match kind {
            "class_body"
                if node
                    .up()
                    .is_some_and(|p| p.kind() == "object_creation_expression") =>
            {
                Some(Opens::CLASS)
            }
            "block" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_statement" | "enhanced_for_statement" => Some(Opens::BLOCK.repeating()),
            "catch_clause" => Some(Opens::BLOCK.conditional()),
            k if CASES.contains(&k) => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in Java is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        match node.kind() {
            "block" => if_chain_arm(node, "if_statement", None),
            k if CASES.contains(&k) => {
                let has_default = |c: Node| {
                    children(c)
                        .iter()
                        .any(|l| l.kind() == "switch_label" && children(*l).is_empty())
                };
                let switch = node.up()?;
                let complete = children(switch).into_iter().any(has_default);
                Some(Arm {
                    group: switch.id(),
                    complete,
                })
            }
            _ => None,
        }
    }

    /// The names a node written in Java binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        let kind = node.kind();
        match kind {
            "method_declaration" => named(node, BindingKind::Function, out),
            k if CLASSES.contains(&k) => named(node, BindingKind::Class, out),
            "formal_parameter" => named_here(node, BindingKind::Parameter, source, out),
            "catch_formal_parameter" | "resource" => {
                named_here(node, BindingKind::Local, source, out)
            }
            "enhanced_for_statement" => loop_variable(node, out),
            "spread_parameter" | "inferred_parameters" | "lambda_expression" => {
                lambda_or_spread_parameters(node, out)
            }
            "local_variable_declaration" | "field_declaration" => {
                declarators(node, kind == "field_declaration", source, out)
            }
            "import_declaration" => imported(node, source, out),
            _ => {}
        }
    }

    /// The assignments Java writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        match node.kind() {
            "assignment_expression" => assignment(node, source, out),
            "update_expression" => {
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

    /// What a node written in Java does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// A member or type name, bound around its declaration and visible throughout.
fn named<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(
            Bound::here(name, kind, Value::Declaration)
                .enclosing()
                .hoisted(),
        );
    }
}

/// A LOOP VARIABLE HOLDS AN ELEMENT of the iterable, never the iterable:
/// `for (Factory f : factories)` binds `f` to something the `value` field —
/// `factories` — does not say.
fn loop_variable<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(Bound::here(name, BindingKind::Local, Value::Opaque));
    }
}

/// A node's `name` field, bound where it is: a parameter holds itself, a
/// local what its `value` wrote, or nothing readable.
fn named_here<'t>(node: Node<'t>, kind: BindingKind, source: &str, out: &mut Vec<Bound<'t>>) {
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    let fallback = if kind == BindingKind::Parameter {
        Value::Declaration
    } else {
        Value::Opaque
    };
    let value = node
        .child_by_field_name("value")
        .map(|v| value_of(v, source))
        .unwrap_or(fallback);
    out.push(Bound::here(name, kind, value));
}

/// `String... rest`, `(a, b) -> …` and `a -> …`: parameters written without
/// a `formal_parameter` node.
fn lambda_or_spread_parameters<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    let names: Vec<Node<'t>> = match node.kind() {
        "spread_parameter" => children(node)
            .into_iter()
            .find(|c| c.kind() == "variable_declarator")
            .and_then(|d| d.child_by_field_name("name"))
            .into_iter()
            .collect(),
        "inferred_parameters" => children(node)
            .into_iter()
            .filter(|c| c.kind() == "identifier")
            .collect(),
        _ => node
            .child_by_field_name("parameters")
            .filter(|p| p.kind() == "identifier")
            .into_iter()
            .collect(),
    };
    for name in names {
        out.push(Bound::here(
            name,
            BindingKind::Parameter,
            Value::Declaration,
        ));
    }
}

/// Each declarator of a local or field declaration, with what filled it; a
/// field is visible throughout its class.
fn declarators<'t>(node: Node<'t>, member: bool, source: &str, out: &mut Vec<Bound<'t>>) {
    for d in children(node)
        .into_iter()
        .filter(|c| c.kind() == "variable_declarator")
    {
        let Some(name) = d.child_by_field_name("name") else {
            continue;
        };
        let value = d
            .child_by_field_name("value")
            .map(|v| value_of(v, source))
            .unwrap_or(Value::Opaque);
        let bound = Bound::here(name, BindingKind::Local, value);
        out.push(if member { bound.hoisted() } else { bound });
    }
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

/// `import a.b.C` binds `C`; `import static a.b.D.m` binds `m`; a `.*` import
/// binds no name.
fn imported<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let parts = children(node);
    if parts.iter().any(|c| c.kind() == "asterisk") {
        return;
    }
    let Some(path) = parts.into_iter().find(|c| c.kind() == "scoped_identifier") else {
        return;
    };
    let (Some(scope), Some(name)) = (
        path.child_by_field_name("scope"),
        path.child_by_field_name("name"),
    ) else {
        return;
    };
    let value = Value::Import {
        module: node_text(scope, source).to_string(),
        name: node_text(name, source).to_string(),
    };
    out.push(Bound::here(name, BindingKind::Import, value).hoisted());
}
