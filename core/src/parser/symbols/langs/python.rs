//! Python: a function or class body is a scope, a branch body is not, and an
//! assignment is how a name comes to exist.

use super::super::grammar::{value_of, Arm, Assigned, Bound, Grammar, Opens, Touched};
use super::super::{BindingKind, Value};
use super::{children, Touch};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of Python, as the shared builder asks it.
pub(super) struct Python;

const BRANCHES: &[&str] = &[
    "if_statement",
    "elif_clause",
    "else_clause",
    "try_statement",
    "except_clause",
    "except_group_clause",
    "finally_clause",
    "match_statement",
    "case_clause",
];
const LOOPS: &[&str] = &["for_statement", "while_statement"];

const TOUCH: Touch = Touch {
    arguments: &["argument_list", "keyword_argument"],
    argument_wrappers: &["list_splat", "dictionary_splat"],
    assignments: &["assignment", "augmented_assignment"],
    left: "left",
    right: "right",
    accesses: &["attribute", "subscript"],
    returns: &["return_statement", "yield"],
    literals: &["list", "tuple", "set", "pair", "dictionary"],
    declarators: &[],
    updates: &["delete_statement"],
    names: &["identifier"],
};

impl Grammar for Python {
    /// The scopes Python opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        match node.kind() {
            "function_definition" | "lambda" => Some(Opens::FUNCTION),
            "class_definition" => Some(Opens::CLASS.members_hidden()),
            "block" => {
                let parent = node.up().map(|p| p.kind()).unwrap_or("");
                if LOOPS.contains(&parent) {
                    Some(Opens::BLOCK.repeating().without_bindings())
                } else if BRANCHES.contains(&parent) {
                    Some(Opens::BLOCK.conditional().without_bindings())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The alternation a branch written in Python is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        if node.kind() != "block" {
            return None;
        }
        let clause = node.up()?;
        let statement = match clause.kind() {
            "if_statement" => clause,
            "elif_clause" | "else_clause" | "case_clause" => clause.up()?,
            _ => return None,
        };
        let complete = match statement.kind() {
            "if_statement" => children(statement)
                .iter()
                .any(|c| c.kind() == "else_clause"),
            // A `match` without a catch-all case may fall through every case.
            "match_statement" => children(statement).iter().any(|c| {
                c.kind() == "case_clause"
                    && children(*c).iter().any(|p| {
                        p.kind() == "case_pattern" && crate::parser::node_text(*p, "").is_empty()
                    })
            }),
            _ => return None,
        };
        Some(Arm {
            group: statement.id(),
            complete,
        })
    }

    /// The names a node written in Python binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        match node.kind() {
            "function_definition" => named(node, BindingKind::Function, out),
            "class_definition" => named(node, BindingKind::Class, out),
            "parameters" | "lambda_parameters" => parameters(node, out),
            "import_statement" => imported(node, source, out),
            "import_from_statement" => imported_from(node, source, out),
            _ => {}
        }
    }

    /// The assignments Python writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        match node.kind() {
            "assignment" | "augmented_assignment" => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    let opaque = node.kind() == "augmented_assignment";
                    assigned(left, right, source, opaque, out);
                }
            }
            "named_expression" => {
                if let (Some(name), Some(value)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("value"),
                ) {
                    out.push(Assigned {
                        name,
                        value: python_value_of(value, source),
                    });
                }
            }
            "for_statement" => loop_target(node, source, out),
            "as_pattern" => targets(node.child_by_field_name("alias"), out),
            _ => {}
        }
    }

    /// What a node written in Python does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }

    /// A Python assignment to a name nothing has bound yet declares it.
    fn assignment_declares(&self) -> bool {
        true
    }
}

/// A `def` or `class` name, bound in the scope around it and visible
/// throughout: a body may call what the module defines further down.
fn named<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        out.push(
            Bound::here(name, kind, Value::Declaration)
                .enclosing()
                .hoisted(),
        );
    }
}

/// The names a parameter list binds, without defaults or annotations.
fn parameters<'t>(node: Node<'t>, out: &mut Vec<Bound<'t>>) {
    for child in children(node) {
        let name = match child.kind() {
            "identifier" => Some(child),
            "default_parameter" | "typed_default_parameter" | "keyword_separator" => {
                child.child_by_field_name("name")
            }
            "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => {
                children(child)
                    .into_iter()
                    .find(|c| c.kind() == "identifier")
            }
            _ => None,
        };
        if let Some(n) = name {
            out.push(Bound::here(n, BindingKind::Parameter, Value::Declaration));
        }
    }
}

/// `import a.b`, binding `a`; `import a.b as c`, binding `c`.
fn imported<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    for part in children(node) {
        let (bound, module) = match part.kind() {
            "dotted_name" => match part.named_child(0) {
                Some(head) => (head, node_text(part, source)),
                None => continue,
            },
            "aliased_import" => match (
                part.child_by_field_name("alias"),
                part.child_by_field_name("name"),
            ) {
                (Some(alias), Some(name)) => (alias, node_text(name, source)),
                _ => continue,
            },
            _ => continue,
        };
        let value = Value::Import {
            module: module.to_string(),
            name: "*".to_string(),
        };
        out.push(Bound::here(bound, BindingKind::Import, value).hoisted());
    }
}

/// `from m import a as b, c`.
fn imported_from<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let Some(module) = node.child_by_field_name("module_name") else {
        return;
    };
    let module = node_text(module, source);
    for part in children(node).into_iter().skip(1) {
        let (bound, name) = match part.kind() {
            "dotted_name" => match part.named_child(0) {
                Some(head) => (head, node_text(part, source)),
                None => continue,
            },
            "aliased_import" => match (
                part.child_by_field_name("alias"),
                part.child_by_field_name("name"),
            ) {
                (Some(alias), Some(name)) => (alias, node_text(name, source)),
                _ => continue,
            },
            _ => continue,
        };
        let value = Value::Import {
            module: module.to_string(),
            name: name.to_string(),
        };
        out.push(Bound::here(bound, BindingKind::Import, value).hoisted());
    }
}

/// The node kinds Python writes an object of its own types with, and the
/// type each makes. `None` is left out: a call on it calls nothing.
const LITERALS: &[(&str, &str)] = &[
    ("list", "list"),
    ("list_comprehension", "list"),
    ("dictionary", "dict"),
    ("dictionary_comprehension", "dict"),
    ("set", "set"),
    ("set_comprehension", "set"),
    ("tuple", "tuple"),
    ("expression_list", "tuple"),
    ("generator_expression", "generator"),
    ("string", "str"),
    ("concatenated_string", "str"),
    ("integer", "int"),
    ("float", "float"),
    ("true", "bool"),
    ("false", "bool"),
];

/// What an expression written in Python holds: a [`Value::Literal`] for a
/// literal of the language's own, read through parentheses, and what the
/// shared reader says for anything else. A string whose prefix holds a `b`
/// is `bytes`.
fn python_value_of(node: Node, source: &str) -> Value {
    let mut inner = node;
    while inner.kind() == "parenthesized_expression" {
        match inner.named_child(0) {
            Some(child) => inner = child,
            None => break,
        }
    }
    let Some(&(_, made)) = LITERALS.iter().find(|(kind, _)| *kind == inner.kind()) else {
        return value_of(node, source);
    };
    let prefix: String = node_text(inner, source)
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    let bytes = made == "str" && prefix.contains(['b', 'B']);
    Value::Literal(if bytes { "bytes" } else { made }.to_string())
}

/// An assignment's targets with what each receives: name for name where both
/// sides are tuples of one length, the whole right side for one name, nothing
/// readable otherwise. A target `a.b` or `a[i]` rebinds no name: it writes
/// into the object `a` holds, which the touches record.
fn assigned<'t>(
    left: Node<'t>,
    right: Node<'t>,
    source: &str,
    opaque: bool,
    out: &mut Vec<Assigned<'t>>,
) {
    if left.kind() == "identifier" {
        out.push(Assigned {
            name: left,
            value: if opaque {
                Value::Opaque
            } else {
                python_value_of(right, source)
            },
        });
        return;
    }
    if !matches!(left.kind(), "pattern_list" | "tuple_pattern") {
        rebound(left, out);
        return;
    }
    let names = children(left);
    let values = children(right);
    let paired = !opaque
        && matches!(right.kind(), "expression_list" | "tuple")
        && names.len() == values.len();
    for (i, name) in names.into_iter().enumerate() {
        if name.kind() != "identifier" {
            rebound(name, out);
            continue;
        }
        let value = if paired {
            python_value_of(values[i], source)
        } else {
            Value::Opaque
        };
        out.push(Assigned { name, value });
    }
}

/// Every name a target rebinds, each holding something unread: the target
/// itself when it is a name, the names of a nested pattern (`(a, b), c`,
/// `*rest`), none under `a.b` or `a[i]`.
fn rebound<'t>(target: Node<'t>, out: &mut Vec<Assigned<'t>>) {
    let mut pending = vec![target];
    while let Some(current) = pending.pop() {
        match current.kind() {
            "identifier" => out.push(Assigned {
                name: current,
                value: Value::Opaque,
            }),
            "attribute" | "subscript" => {}
            _ => pending.extend(children(current)),
        }
    }
}

/// `for x in parse(text):` binds `x` to an ELEMENT of what the call
/// returned, and `for x in self.items:` to an element of the field. Any other target, or any other iterable, holds nothing readable:
/// `for k, v in pairs` unpacks, and a name iterated is typed by its annotation.
fn loop_target<'t>(node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
    let left = node.child_by_field_name("left");
    let right = node.child_by_field_name("right");
    match (left, right) {
        (Some(name), Some(iterated))
            if name.kind() == "identifier" && matches!(iterated.kind(), "call" | "attribute") =>
        {
            out.push(Assigned {
                name,
                value: Value::Element(Box::new(value_of(iterated, source))),
            });
        }
        _ => targets(left, out),
    }
}

/// A target of a `for` or an `as`: every name it rebinds, holding something
/// unread.
fn targets<'t>(node: Option<Node<'t>>, out: &mut Vec<Assigned<'t>>) {
    if let Some(node) = node {
        rebound(node, out);
    }
}
