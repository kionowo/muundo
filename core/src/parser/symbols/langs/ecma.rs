//! JavaScript, TypeScript, TSX and ArkTS.

use super::super::grammar::{
    if_chain_arm, switch_arm, value_of, Arm, Assigned, Bound, Grammar, Opens, Touched,
};
use super::super::{BindingKind, Value};
use super::{block_under, children, unquoted, Touch};
use crate::parser::parents::Up;
use crate::parser::{node_text, DEFAULT_EXPORT_SENTINEL};
use tree_sitter::Node;

/// The grammar of the ECMAScript family, as the shared builder asks it.
pub(super) struct Ecma;

const NAMES: &[&str] = &["identifier", "shorthand_property_identifier_pattern"];
const FUNCTIONS: &[&str] = &[
    "function_declaration",
    "function_expression",
    "generator_function_declaration",
    "generator_function",
    "arrow_function",
    "method_definition",
];
const CLASSES: &[&str] = &[
    "class_declaration",
    "class",
    "abstract_class_declaration",
    "struct_declaration",
];
const BRANCHES: &[&str] = &[
    "if_statement",
    "else_clause",
    "try_statement",
    "catch_clause",
    "finally_clause",
];
const CASES: &[&str] = &["switch_case", "switch_default"];
const LOOPS: &[&str] = &[
    "for_statement",
    "for_in_statement",
    "while_statement",
    "do_statement",
];

const TOUCH: Touch = Touch {
    arguments: &["arguments"],
    argument_wrappers: &["spread_element"],
    assignments: &["assignment_expression", "augmented_assignment_expression"],
    left: "left",
    right: "right",
    accesses: &["member_expression", "subscript_expression"],
    returns: &["return_statement", "yield_expression"],
    literals: &["array", "pair", "object"],
    declarators: &[("variable_declarator", "value")],
    updates: &["update_expression", "unary_expression"],
    names: &["identifier", "shorthand_property_identifier"],
};

impl Grammar for Ecma {
    /// The scopes the ECMAScript family opens.
    fn opens(&self, node: Node) -> Option<Opens> {
        let kind = node.kind();
        if FUNCTIONS.contains(&kind) {
            return Some(Opens::FUNCTION);
        }
        if CLASSES.contains(&kind) {
            return Some(Opens::CLASS.members_hidden());
        }
        match kind {
            "module" | "internal_module" => Some(Opens::NAMESPACE),
            "statement_block" => Some(block_under(node.up(), BRANCHES, LOOPS)),
            "for_statement" | "for_in_statement" => Some(Opens::BLOCK.repeating()),
            "catch_clause" => Some(Opens::BLOCK.conditional()),
            k if CASES.contains(&k) => Some(Opens::BLOCK.conditional()),
            _ => None,
        }
    }

    /// The alternation a branch written in the ECMAScript family is an arm of.
    fn arm(&self, node: Node) -> Option<Arm> {
        match node.kind() {
            "statement_block" => if_chain_arm(node, "if_statement", Some("else_clause")),
            k if CASES.contains(&k) => switch_arm(node, &["switch_default"]),
            _ => None,
        }
    }

    /// The names a node written in the ECMAScript family binds.
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
        match node.kind() {
            "function_declaration" | "generator_function_declaration" => {
                named(node, BindingKind::Function, out, true)
            }
            "class_declaration" | "abstract_class_declaration" | "struct_declaration" => {
                named(node, BindingKind::Class, out, false)
            }
            "module" | "internal_module" => named(node, BindingKind::Namespace, out, true),
            "formal_parameters" => parameters(node, source, out),
            "lexical_declaration" | "variable_declaration" => declared(node, source, out),
            "import_statement" => imported(node, source, out),
            "catch_clause" => local_pattern(node.child_by_field_name("parameter"), out),
            "for_in_statement" => loop_variables(node, source, out),
            _ => {}
        }
    }

    /// The assignments the ECMAScript family writes to a name already bound.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>) {
        match node.kind() {
            "assignment_expression" => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    if left.kind() == "identifier" {
                        out.push(Assigned {
                            name: left,
                            value: value_of(right, source),
                        });
                    }
                }
            }
            "augmented_assignment_expression" | "update_expression" => {
                let target = node
                    .child_by_field_name("left")
                    .or_else(|| node.child_by_field_name("argument"));
                if let Some(t) = target.filter(|t| t.kind() == "identifier") {
                    out.push(Assigned {
                        name: t,
                        value: Value::Opaque,
                    });
                }
            }
            _ => {}
        }
    }

    /// What a node written in the ECMAScript family does to a name it does not bind.
    fn touches<'t>(&self, node: Node<'t>, _source: &str, out: &mut Vec<Touched<'t>>) {
        TOUCH.read(node, out);
    }
}

/// A declaration's own name, bound in the scope around it.
fn named<'t>(node: Node<'t>, kind: BindingKind, out: &mut Vec<Bound<'t>>, hoisted: bool) {
    if let Some(name) = node.child_by_field_name("name") {
        let bound = Bound::here(name, kind, Value::Declaration).enclosing();
        out.push(if hoisted { bound.hoisted() } else { bound });
    }
}

/// Every name a pattern binds, as a local holding nothing readable: a
/// `catch` parameter, a `for … of` variable.
fn local_pattern<'t>(node: Option<Node<'t>>, out: &mut Vec<Bound<'t>>) {
    if let Some(node) = node {
        pattern(node, |n| {
            out.push(Bound::here(n, BindingKind::Local, Value::Opaque))
        });
    }
}

/// `for (const hook of hooks)` binds an element of the iterable: unreadable
/// here, and the binding is what a call on it reaches. Over a LITERAL —
/// `for (const [name, guard] of [[…, isHTTPError], …])` — the element is one
/// of several values written in place, and the binding names none of them.
/// `[...hooks]` writes no value in place: it copies the iterable, and the
/// binding is an element of it as above.
fn loop_variables<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let a_copy = |right: Node| {
        right.kind() == "array"
            && !children(right).is_empty()
            && children(right).iter().all(|c| c.kind() == "spread_element")
    };
    let over_a_literal = node
        .child_by_field_name("right")
        .filter(|right| !a_copy(*right))
        .map(|right| value_of(right, source))
        .is_some_and(|v| v == Value::Opaque);
    if let Some(left) = node.child_by_field_name("left") {
        pattern(left, |n| {
            let value = if over_a_literal {
                Value::Member {
                    of: Box::new(Value::Opaque),
                    name: node_text(n, source).to_string(),
                }
            } else {
                Value::Opaque
            };
            out.push(Bound::here(n, BindingKind::Local, value))
        });
    }
}

/// Every name a parameter list binds, skipping default values; a parameter
/// whose type is written carries it, and so does every name destructured
/// out of such a parameter.
fn parameters<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let context = the_types_the_context_gives(node, source);
    for (at, child) in children(node).into_iter().enumerate() {
        let annotation = child
            .child_by_field_name("type")
            .map(|t| {
                node_text(t, source)
                    .trim_start_matches(':')
                    .trim()
                    .to_string()
            })
            .or_else(|| context.get(at).cloned().flatten());
        pattern(child, |n| {
            let value = match &annotation {
                Some(written) => Value::Annotated(written.clone()),
                None => Value::Declaration,
            };
            out.push(Bound::here(n, BindingKind::Parameter, value))
        });
    }
}

/// What the context types an arrow function's parameters as, by position:
/// `function keyed(key: string): RouteSpec['message'] { return (r, t) =>
/// t(key); }` — the function says what it returns, and an arrow returned is
/// checked against that type, so `t` is the second parameter of the
/// function type `RouteSpec['message']` names. Read in the file alone: a
/// function type written there, or `X['p']` where the file declares `X`
/// with a member `p` of a function type. Empty where the context says none.
fn the_types_the_context_gives(node: Node, source: &str) -> Vec<Option<String>> {
    let arrow = node.up().filter(|arrow| arrow.kind() == "arrow_function");
    if arrow.is_some_and(|arrow| a_promise_executor(arrow, source)) {
        return vec![Some(EXECUTOR_PARAMETER.to_string()); 2];
    }
    let expected = arrow
        .and_then(|arrow| a_returned_arrows_type(arrow, source))
        .or_else(|| arrow.and_then(|arrow| an_object_members_type(arrow, source)));
    let Some(function_type) = expected else {
        return Vec::new();
    };
    let Some(list) = function_type.child_by_field_name("parameters") else {
        return Vec::new();
    };
    children(list)
        .into_iter()
        .map(|p| {
            p.child_by_field_name("type").map(|t| {
                node_text(t, source)
                    .trim_start_matches(':')
                    .trim()
                    .to_string()
            })
        })
        .collect()
}

/// The type the platform gives `resolve` and `reject`.
const EXECUTOR_PARAMETER: &str = "(value?: unknown) => void";

/// `new Promise((resolve, reject) => …)`: the arrow is the executor, and its
/// two parameters are the functions the promise hands it.
fn a_promise_executor(arrow: Node, source: &str) -> bool {
    let Some(arguments) = arrow.up().filter(|a| a.kind() == "arguments") else {
        return false;
    };
    let first = children(arguments).into_iter().next();
    arguments
        .up()
        .filter(|n| n.kind() == "new_expression" && first == Some(arrow))
        .and_then(|n| n.child_by_field_name("constructor"))
        .is_some_and(|c| node_text(c, source) == "Promise")
}

/// The function type an arrow is checked against where a function returns
/// it: that function's written return type.
fn a_returned_arrows_type<'t>(arrow: Node<'t>, source: &str) -> Option<Node<'t>> {
    Some(arrow)
        .and_then(|arrow| arrow.up())
        .filter(|returned| returned.kind() == "return_statement")
        .and_then(|returned| {
            std::iter::successors(returned.up(), |n| n.up()).find(|n| {
                matches!(
                    n.kind(),
                    "function_declaration"
                        | "function_expression"
                        | "arrow_function"
                        | "method_definition"
                )
            })
        })
        .and_then(|function| function.child_by_field_name("return_type"))
        .and_then(|written| written.named_child(0))
        .and_then(|written| a_function_type(written, source))
}

/// The function type an arrow is checked against where it is the value of a
/// key in an object literal the source types: `{ message: (r, t) => … } as
/// const satisfies RouteSpec`, `const x: RouteSpec = { … }`, `{ … } as
/// RouteSpec`. The member of that name, where the file declares the type.
fn an_object_members_type<'t>(arrow: Node<'t>, source: &str) -> Option<Node<'t>> {
    let pair = arrow.up().filter(|p| p.kind() == "pair")?;
    if pair.child_by_field_name("value") != Some(arrow) {
        return None;
    }
    let key = node_text(pair.child_by_field_name("key")?, source).trim_matches(['\'', '"', '`']);
    let mut at = pair.up().filter(|o| o.kind() == "object")?;
    let owner = loop {
        let up = at.up()?;
        match up.kind() {
            "as_expression" if node_text(up, source).trim_end().ends_with("as const") => at = up,
            "parenthesized_expression" => at = up,
            "satisfies_expression" | "as_expression" => break crate::parser::last_named_child(up)?,
            "variable_declarator" => {
                break up.child_by_field_name("type")?.named_child(0)?;
            }
            _ => return None,
        }
    };
    if owner.kind() != "type_identifier" {
        return None;
    }
    a_member_function_type(owner, node_text(owner, source), key, source)
}

/// The function type a written type is: itself, or the member `X['p']` names
/// where this file declares `X`.
fn a_function_type<'t>(written: Node<'t>, source: &str) -> Option<Node<'t>> {
    if written.kind() == "function_type" {
        return Some(written);
    }
    if written.kind() != "lookup_type" {
        return None;
    }
    let owner = node_text(written.named_child(0)?, source);
    let member = node_text(written.named_child(1)?, source).trim_matches(['\'', '"', '`']);
    a_member_function_type(written, owner, member, source)
}

/// The function type of member `member` of the interface or type alias
/// `owner` the file of `near` declares.
fn a_member_function_type<'t>(
    near: Node<'t>,
    owner: &str,
    member: &str,
    source: &str,
) -> Option<Node<'t>> {
    let mut root = near;
    while let Some(up) = root.up() {
        root = up;
    }
    let mut found = None;
    crate::parser::walk_tree(root, &mut |n| {
        if found.is_some() || n.kind() != "property_signature" {
            return;
        }
        let named = |field: &str, text: &str| {
            n.child_by_field_name(field)
                .is_some_and(|x| node_text(x, source) == text)
        };
        let declared_in = std::iter::successors(n.up(), |p| p.up())
            .find(|p| matches!(p.kind(), "interface_declaration" | "type_alias_declaration"))
            .and_then(|d| d.child_by_field_name("name"))
            .is_some_and(|d| node_text(d, source) == owner);
        if named("name", member) && declared_in {
            found = n
                .child_by_field_name("type")
                .and_then(|t| t.named_child(0))
                .filter(|t| t.kind() == "function_type")
                .map(|t| (t.start_byte(), t.end_byte()));
        }
    });
    let (start, end) = found?;
    root.descendant_for_byte_range(start, end)
        .filter(|t| t.kind() == "function_type")
}

/// The names a binding pattern introduces: through object and array patterns,
/// rest and default patterns, TypeScript's typed parameters.
fn pattern<'t>(node: Node<'t>, mut found: impl FnMut(Node<'t>)) {
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        match current.kind() {
            k if NAMES.contains(&k) => found(current),
            "assignment_pattern" => pending.extend(current.child_by_field_name("left")),
            "pair_pattern" => pending.extend(current.child_by_field_name("value")),
            "required_parameter" | "optional_parameter" => {
                pending.extend(current.child_by_field_name("pattern"))
            }
            "object_pattern" | "array_pattern" | "rest_pattern" => {
                pending.extend(children(current).into_iter().rev())
            }
            _ => {}
        }
    }
}

/// `let`, `const` and `var` declarations: each declarator binds its pattern to
/// what its value wrote; `var` belongs to the function and is hoisted.
fn declared<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let var = node.kind() == "variable_declaration";
    for declarator in children(node)
        .into_iter()
        .filter(|c| c.kind() == "variable_declarator")
    {
        let Some(name) = declarator.child_by_field_name("name") else {
            continue;
        };
        let value = declarator.child_by_field_name("value");
        for bound in declarator_bindings(name, value, source) {
            out.push(if var {
                bound.function_wide().hoisted()
            } else {
                bound
            });
        }
    }
}

/// The bindings one declarator makes: a plain name holds its value; a pattern
/// over a `require` holds the module's members; any other pattern holds
/// something unread.
fn declarator_bindings<'t>(
    name: Node<'t>,
    value: Option<Node<'t>>,
    source: &str,
) -> Vec<Bound<'t>> {
    let written = value
        .map(|v| value_of_or_require(v, source))
        .unwrap_or(Value::Opaque);
    if name.kind() == "identifier" {
        return vec![Bound::here(name, BindingKind::Local, written)];
    }
    let module = match &written {
        Value::Import { module, .. } if name.kind() == "object_pattern" => Some(module.as_str()),
        _ => None,
    };
    let mut out = Vec::new();
    for child in children(name) {
        match member_bound_by(child, source) {
            Some((bound, member)) => out.push(Bound::here(
                bound,
                BindingKind::Local,
                member_of(module, member, &written),
            )),
            None => pattern(child, |n| {
                out.push(Bound::here(n, BindingKind::Local, Value::Opaque))
            }),
        }
    }
    out
}

/// `{ etag }` or `{ fresh: f }` inside an object pattern: the name bound and
/// the member it takes.
fn member_bound_by<'t, 's>(child: Node<'t>, source: &'s str) -> Option<(Node<'t>, &'s str)> {
    match child.kind() {
        "shorthand_property_identifier_pattern" => Some((child, node_text(child, source))),
        "pair_pattern" => {
            let key = child.child_by_field_name("key")?;
            let value = child.child_by_field_name("value")?;
            (value.kind() == "identifier").then(|| (value, node_text(key, source)))
        }
        _ => None,
    }
}

/// A member of a required module, where the pattern destructures one; a
/// member of whatever else the pattern took apart otherwise.
fn member_of(module: Option<&str>, member: &str, written: &Value) -> Value {
    match module {
        Some(m) => Value::Import {
            module: m.to_string(),
            name: member.to_string(),
        },
        None => Value::Member {
            of: Box::new(written.clone()),
            name: member.to_string(),
        },
    }
}

/// What a value wrote, reading `require('m')` as the import it is, and
/// `await import('m')` as the namespace `import * as` would bind.
fn value_of_or_require(value: Node, source: &str) -> Value {
    if let Some(module) = an_awaited_import(value, source) {
        return Value::Import {
            module,
            name: "*".to_string(),
        };
    }
    if value.kind() == "call_expression" {
        let function = value.child_by_field_name("function");
        let is_require = function.is_some_and(|f| node_text(f, source) == "require");
        let module = value
            .child_by_field_name("arguments")
            .and_then(|a| a.named_child(0))
            .filter(|a| a.kind() == "string");
        if let (true, Some(m)) = (is_require, module) {
            return Value::Import {
                module: unquoted(m, source).to_string(),
                name: DEFAULT_EXPORT_SENTINEL.to_string(),
            };
        }
    }
    value_of(value, source)
}

/// `await import('m')`: the module, when its specifier is written as a string.
fn an_awaited_import(value: Node, source: &str) -> Option<String> {
    if value.kind() != "await_expression" {
        return None;
    }
    let call = value.named_child(0)?;
    if call.kind() != "call_expression" || call.child_by_field_name("function")?.kind() != "import"
    {
        return None;
    }
    let first = call.child_by_field_name("arguments")?.named_child(0)?;
    (first.kind() == "string").then(|| unquoted(first, source).to_string())
}

/// `import a, { b as c } from './m'` and `import * as n from './m'`.
fn imported<'t>(node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>) {
    let Some(module) = node
        .child_by_field_name("source")
        .map(|s| unquoted(s, source).to_string())
    else {
        return;
    };
    let Some(clause) = children(node)
        .into_iter()
        .find(|c| c.kind() == "import_clause")
    else {
        return;
    };
    let import = |name: &str| Value::Import {
        module: module.clone(),
        name: name.to_string(),
    };
    for part in children(clause) {
        match part.kind() {
            "identifier" => out.push(
                Bound::here(part, BindingKind::Import, import(DEFAULT_EXPORT_SENTINEL)).hoisted(),
            ),
            "namespace_import" => {
                if let Some(n) = children(part)
                    .into_iter()
                    .find(|c| c.kind() == "identifier")
                {
                    out.push(Bound::here(n, BindingKind::Import, import("*")).hoisted());
                }
            }
            "named_imports" => {
                for spec in children(part)
                    .into_iter()
                    .filter(|c| c.kind() == "import_specifier")
                {
                    let Some(name) = spec.child_by_field_name("name") else {
                        continue;
                    };
                    let local = spec.child_by_field_name("alias").unwrap_or(name);
                    out.push(
                        Bound::here(local, BindingKind::Import, import(node_text(name, source)))
                            .hoisted(),
                    );
                }
            }
            _ => {}
        }
    }
}
