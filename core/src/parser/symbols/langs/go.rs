//! Go: `:=` declares, `=` assigns, and a package-level name is visible
//! throughout its file.

use super::super::grammar::{
    if_chain_arm, switch_arm, value_of, Arm, Assigned, Bound, Grammar, Opens, Touched,
};
use super::super::{BindingKind, Value};
use super::{block_under, children, unquoted, Touch};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// The grammar of Go, as the shared builder asks it.
pub(super) struct Go;

const BRANCHES: &[&str] = &["if_statement"];
const CASES: &[&str] = &[
    "expression_case",
    "type_case",
    "communication_case",
    "default_case",
];
const LOOPS: &[&str] = &["for_statement"];

const TOUCH: Touch = Touch {
    arguments: &["argument_list"],
    argument_wrappers: &["variadic_argument"],
    assignments: &["assignment_statement"],
    left: "left",
    right: "right",
    accesses: &["selector_expression", "index_expression"],
    returns: &["return_statement"],
    literals: &["literal_element", "keyed_element"],
    declarators: &[],
    updates: &[],
    names: &["identifier"],
};

impl Grammar for Go {
    /// The scopes Go opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        match node.kind() {
            "function_declaration" | "method_declaration" | "func_literal" => Some(Opens::FUNCTION),
            "block" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_statement" => Some(Opens::BLOCK.repeating()),
            k if CASES.contains(&k) => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in Go is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        match node.kind() {
            "block" => if_chain_arm(node, "if_statement", None),
            k if CASES.contains(&k) => switch_arm(node, &["default_case"]),
            _ => None,
        }
    }

    /// The names a node written in Go binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        match node.kind() {
            "function_declaration" => named(node, BindingKind::Function, true, out),
            "type_spec" => named(node, BindingKind::Class, false, out),
            "parameter_declaration" | "variadic_parameter_declaration" => {
                each_identifier(node, BindingKind::Parameter, Value::Declaration, out)
            }
            "short_var_declaration" | "var_spec" | "const_spec" => declared(node, source, out),
            "range_clause" => range_variables(node, source, out),
            "import_spec" => imported(node, source, out),
            _ => {}
        }
    }

    /// The assignments Go writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        match node.kind() {
            "assignment_statement" => {
                let (names, values) = sides(node);
                for (i, name) in names.into_iter().enumerate() {
                    let value = values
                        .get(i)
                        .map(|v| value_of(*v, source))
                        .unwrap_or(Value::Opaque);
                    out.push(Assigned { name, value });
                }
            }
            "inc_statement" | "dec_statement" => {
                if let Some(name) = node.named_child(0).filter(|n| n.kind() == "identifier") {
                    out.push(Assigned {
                        name,
                        value: Value::Opaque,
                    });
                }
            }
            _ => {}
        }
    }

    /// What a node written in Go does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// `for i, c := range xs`: the LAST name holds an element of `xs`, and the
/// first — an index, or a key — nothing readable. One name alone is the
/// index, or the key of a map.
fn range_variables<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let Some(left) = node.child_by_field_name("left") else {
        return;
    };
    let names: Vec<Node<'t>> = children(left)
        .into_iter()
        .filter(|c| c.kind() == "identifier")
        .collect();
    let element = node
        .child_by_field_name("right")
        .map(|right| Value::Element(Box::new(value_of(right, source))));
    let last = names.len().saturating_sub(1);
    for (i, name) in names.into_iter().enumerate() {
        let value = match (i == last && last > 0, &element) {
            (true, Some(held)) => held.clone(),
            _ => Value::Opaque,
        };
        out.push(Bound::here(name, BindingKind::Local, value));
    }
}

/// A declaration's `name`, visible throughout the file; a function's is
/// bound in the scope around it.
fn named<'t>(node: Node<'t>, kind: BindingKind, enclosing: bool, out: &mut Vec<Bound<'t>>) {
    if let Some(name) = node.child_by_field_name("name") {
        let bound = Bound::here(name, kind, Value::Declaration).hoisted();
        out.push(if enclosing { bound.enclosing() } else { bound });
    }
}

/// Every plain name directly under a node, bound as this kind.
fn each_identifier<'t>(node: Node<'t>, kind: BindingKind, value: Value, out: &mut Vec<Bound<'t>>) {
    for name in identifiers_under(node) {
        out.push(Bound::here(name, kind, value.clone()));
    }
}

/// The plain names directly under a node.
fn identifiers_under(node: Node) -> Vec<Node> {
    children(node)
        .into_iter()
        .filter(|c| c.kind() == "identifier")
        .collect()
}

/// `q, r := g(), h` and `var w = 1`: each name with the value in its
/// position; a package-level `var` or `const` is visible throughout the file.
fn declared<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let (names, values) = sides(node);
    let hoisted = node.kind() != "short_var_declaration" && at_file_level(node);
    for (i, name) in names.into_iter().enumerate() {
        let value = values
            .get(i)
            .map(|v| value_of(*v, source))
            .unwrap_or(Value::Opaque);
        let bound = Bound::here(name, BindingKind::Local, value);
        out.push(if hoisted { bound.hoisted() } else { bound });
    }
}

/// The plain names on the left of a declaration or assignment, and the
/// expressions on its right. A left side that is not a plain name — a
/// selector, an index — is dropped, and its position with it.
fn sides(node: Node) -> (Vec<Node>, Vec<Node>) {
    let names = list_under(node, "left").unwrap_or_else(|| identifiers_under(node));
    let values = list_under(node, "right")
        .or_else(|| list_under(node, "value"))
        .unwrap_or_default();
    let values = if names.len() == values.len() {
        values
    } else {
        Vec::new()
    };
    let kept: Vec<(Node, Option<Node>)> = names
        .into_iter()
        .enumerate()
        .filter(|(_, n)| n.kind() == "identifier")
        .map(|(i, n)| (n, values.get(i).copied()))
        .collect();
    let all_valued = kept.iter().all(|(_, v)| v.is_some());
    let names = kept.iter().map(|(n, _)| *n).collect();
    let values = if all_valued {
        kept.into_iter().filter_map(|(_, v)| v).collect()
    } else {
        Vec::new()
    };
    (names, values)
}

/// A field that is an expression list, as its items; any other node, alone.
fn list_under<'t>(node: Node<'t>, field: &str) -> Option<Vec<Node<'t>>> {
    let found = node.child_by_field_name(field)?;
    Some(if found.kind() == "expression_list" {
        children(found)
    } else {
        vec![found]
    })
}

/// Whether a declaration sits at the top of the file rather than in a body.
fn at_file_level(node: Node) -> bool {
    let mut at = node.up();
    while let Some(current) = at {
        if current.kind() == "block" {
            return false;
        }
        at = current.up();
    }
    true
}

/// `import x "a/b"` binds `x`; `import "a/b"` binds `b`.
fn imported<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let Some(path) = node.child_by_field_name("path") else {
        return;
    };
    let module = unquoted(path, source).to_string();
    let value = Value::Import {
        module: module.clone(),
        name: "*".to_string(),
    };
    match node.child_by_field_name("name") {
        Some(name) if !matches!(node_text(name, source), "_" | ".") => {
            out.push(Bound::here(name, BindingKind::Import, value).hoisted())
        }
        Some(_) => {}
        // The package name is the path's last segment, and the name node is
        // the path itself: a binding has to point at some token.
        None => {
            let leaf = module.rsplit('/').next().unwrap_or(&module).to_string();
            out.push(
                Bound::here(path, BindingKind::Import, value)
                    .spelled(leaf)
                    .hoisted(),
            )
        }
    }
}
