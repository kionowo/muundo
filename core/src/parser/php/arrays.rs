//! What a class keeps in an array one of its properties holds.
//!
//! PHP-Parser's `NodeTraverser` writes `protected array $visitors = [];` and
//! fills it twice: `$this->visitors = $visitors;` from the constructor's
//! `NodeVisitor ...$visitors`, and `$this->visitors[] = $visitor;` from
//! `addVisitor(NodeVisitor $visitor)`. Every element is a `NodeVisitor`, so
//! `foreach ($this->visitors as $visitor) { $visitor->enterNode($node); }`
//! calls `NodeVisitor::enterNode` — 27 calls of `traverseArray` and
//! `traverseNode` the run saw, and the source wrote no type at the call.
//!
//! A file says how each write fills a property ([`ArrayWrite`]) and where a
//! variable holds nothing but an element of one ([`ElementRead`]); the tree
//! decides, in [`crate::php_arrays`], once every file has said.

use super::{class_of_type, node_text, type_name, FileNames, CALLABLE_KINDS};
use crate::parser::parents::Up;

/// One write of a property's array, or a use of it that may write it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ArrayWrite {
    /// The class the write is written in, by its bare name.
    pub class: Option<String>,
    /// The property's name, without its `$`.
    pub property: String,
    /// The class of what it puts there, where the source decides it: `None`
    /// for a write this reads no class from, which leaves the property's
    /// elements unknown.
    pub element: Option<String>,
}

/// A variable that holds, wherever its callable binds it, an element of an
/// array a property of `$this` holds: `foreach ($this->visitors as
/// $visitor)`, or `$visitor = $this->visitors[$i];`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ElementRead {
    /// The class the read is written in, by its bare name.
    pub class: String,
    /// The property's name, without its `$`.
    pub property: String,
    /// First line of the callable.
    pub from: u32,
    /// Last line of the callable.
    pub to: u32,
    /// The variable, without its `$`.
    pub name: String,
}

/// What one access to a property does to its array.
enum Access {
    /// Reads it, or removes from it.
    Read,
    /// Empties it: `$this->visitors = [];`.
    Empties,
    /// Writes it, with the class it puts there where that is known.
    Writes(Option<String>),
}

/// The functions that read an array passed to them and never write it.
const READ_ONLY: &[&str] = &[
    "count",
    "sizeof",
    "array_search",
    "in_array",
    "array_keys",
    "array_values",
    "array_filter",
    "array_map",
    "array_key_exists",
    "array_reverse",
    "array_slice",
    "array_merge",
    "implode",
    "is_array",
    "iterator_to_array",
];

/// Every write of a property's array in one file, and every use of one that
/// may write it.
pub(crate) fn collect_array_writes(tree: &tree_sitter::Tree, source: &str) -> Vec<ArrayWrite> {
    let names = FileNames::of(tree, source);
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        found.extend(a_declared_default(node, source));
        found.extend(a_property_named_when_it_runs(node, source));
        let Some(property) = a_property_accessed(node, source) else {
            return;
        };
        let on_this = node
            .child_by_field_name("object")
            .is_some_and(|o| node_text(o, source) == "$this");
        let element = match what_the_access_does(node, source) {
            Access::Read | Access::Empties => return,
            Access::Writes(element) => element.filter(|_| on_this),
        };
        found.push(ArrayWrite {
            class: the_named_class_around(node, source),
            property,
            element: element.map(|class| type_name(&class, &names.aliases)),
        });
    });
    found
}

/// What [`ArrayWrite::property`] says for `$this->{$p}` and `$this->$p`: a
/// property named when the code runs, which may be any of the class's.
pub(crate) const ANY_PROPERTY: &str = "*";

/// `$this->{$p}[] = new Bad();`: a write of a property the source does not
/// name, which leaves every array property of the class unknown.
fn a_property_named_when_it_runs(node: tree_sitter::Node, source: &str) -> Option<ArrayWrite> {
    let name = node.child_by_field_name("name")?;
    let dynamic = matches!(
        node.kind(),
        "member_access_expression" | "nullsafe_member_access_expression"
    ) && name.kind() != "name";
    dynamic.then(|| ArrayWrite {
        class: the_named_class_around(node, source),
        property: ANY_PROPERTY.to_string(),
        element: None,
    })
}

/// The class a node is written in, by its bare name; `None` inside an
/// anonymous class, whose `$this` is no named class.
fn the_named_class_around(node: tree_sitter::Node, source: &str) -> Option<String> {
    let class = crate::parser::enclosing_named(
        node,
        &[
            "class_declaration",
            "trait_declaration",
            "enum_declaration",
            "anonymous_class",
        ],
    )?;
    let name = class.child_by_field_name("name")?;
    (class.kind() != "anonymous_class").then(|| node_text(name, source).to_string())
}

/// A property declared with a default other than an empty array or `null`,
/// or promoted from a constructor's parameter: a write no assignment shows.
fn a_declared_default(node: tree_sitter::Node, source: &str) -> Option<ArrayWrite> {
    let name = match node.kind() {
        "property_promotion_parameter" => node.child_by_field_name("name")?,
        "property_element" => {
            let default = node.named_child(1)?;
            if matches!(node_text(default, source), "[]" | "array()" | "null") {
                return None;
            }
            node.named_child(0)?
        }
        _ => return None,
    };
    Some(ArrayWrite {
        class: the_named_class_around(node, source),
        property: node_text(name, source).trim_start_matches('$').to_string(),
        element: None,
    })
}

/// `$x->name`, written with a plain name: the name.
fn a_property_accessed(node: tree_sitter::Node, source: &str) -> Option<String> {
    if !matches!(
        node.kind(),
        "member_access_expression" | "nullsafe_member_access_expression"
    ) {
        return None;
    }
    let name = node.child_by_field_name("name")?;
    (name.kind() == "name").then(|| node_text(name, source).to_string())
}

/// Is `node` the left side of the assignment `parent`?
fn is_the_left_of(node: tree_sitter::Node, parent: tree_sitter::Node) -> bool {
    parent.kind().ends_with("assignment_expression")
        && parent
            .child_by_field_name("left")
            .is_some_and(|left| left.id() == node.id())
}

/// What one access to a property does to the array it holds.
fn what_the_access_does(access: tree_sitter::Node, source: &str) -> Access {
    let Some(parent) = access.up() else {
        return Access::Read;
    };
    if is_the_left_of(access, parent) {
        return match parent.kind() {
            "assignment_expression" => what_a_whole_write_puts(parent, source),
            _ => Access::Writes(None),
        };
    }
    match parent.kind() {
        "subscript_expression" if parent.named_child(0).is_some_and(|a| a.id() == access.id()) => {
            what_an_element_access_does(parent, source)
        }
        "argument" => what_passing_it_does(parent, source),
        "by_ref" | "reference_assignment_expression" => Access::Writes(None),
        "foreach_statement" => what_a_loop_over_it_does(parent, access),
        _ if written_into_by_a_pattern(access) => Access::Writes(None),
        _ => Access::Read,
    }
}

/// Is `access` written by a pattern: an element of the left of a
/// destructuring assignment — `[$x, $this->vs] = [1, [new Bad()]]` — or
/// the variable a `foreach` binds, `foreach ($all as $this->vs)`?
pub(super) fn written_into_by_a_pattern(access: tree_sitter::Node) -> bool {
    let mut at = access;
    while let Some(parent) = at.up() {
        if is_the_left_of(at, parent) {
            return true;
        }
        if parent.kind() == "foreach_statement" {
            let iterated = parent.named_child(0).is_some_and(|i| i.id() == at.id());
            let body = parent
                .child_by_field_name("body")
                .is_some_and(|b| b.id() == at.id());
            return !iterated && !body;
        }
        if parent.kind().ends_with("_statement") || CALLABLE_KINDS.contains(&parent.kind()) {
            return false;
        }
        at = parent;
    }
    false
}

/// `foreach ($this->visitors as $visitor)` reads the array; `as &$visitor`,
/// or `as $i => &$visitor`, may write each element; and `foreach ($all as
/// $this->visitors)` writes it.
fn what_a_loop_over_it_does(loop_: tree_sitter::Node, access: tree_sitter::Node) -> Access {
    if loop_
        .named_child(0)
        .is_none_or(|iterated| iterated.id() != access.id())
    {
        return Access::Writes(None);
    }
    let bound = loop_.named_child(1);
    let value = match bound.map(|b| b.kind()) {
        Some("pair") => bound.and_then(|pair| pair.named_child(1)),
        _ => bound,
    };
    match value.map(|v| v.kind()) {
        Some("by_ref") => Access::Writes(None),
        _ => Access::Read,
    }
}

/// `$this->visitors = …`: emptied, or filled from a typed variadic
/// parameter — `NodeVisitor ...$visitors` is an array of `NodeVisitor`.
fn what_a_whole_write_puts(assignment: tree_sitter::Node, source: &str) -> Access {
    let Some(right) = assignment.child_by_field_name("right") else {
        return Access::Writes(None);
    };
    if matches!(node_text(right, source), "[]" | "array()") {
        return Access::Empties;
    }
    Access::Writes(the_typed_parameter_passed(
        right,
        "variadic_parameter",
        source,
    ))
}

/// `$this->visitors[…]`: written where it is the left of an assignment —
/// with a typed parameter or a construction — and read otherwise.
fn what_an_element_access_does(element: tree_sitter::Node, source: &str) -> Access {
    let Some(above) = element.up() else {
        return Access::Read;
    };
    if is_the_left_of(element, above) {
        if above.kind() != "assignment_expression" {
            return Access::Writes(None);
        }
        let right = above.child_by_field_name("right");
        return Access::Writes(right.and_then(|right| what_an_element_written_is(right, source)));
    }
    match above.kind() {
        "by_ref" | "reference_assignment_expression" | "subscript_expression" => {
            Access::Writes(None)
        }
        _ if written_into_by_a_pattern(element) => Access::Writes(None),
        _ => Access::Read,
    }
}

/// The class of a value written into a property: a parameter's type, or
/// what `new` builds.
pub(super) fn the_class_a_value_is(right: tree_sitter::Node, source: &str) -> Option<String> {
    what_an_element_written_is(right, source)
}

/// The class of an element written: a parameter's type, or what `new` builds.
fn what_an_element_written_is(right: tree_sitter::Node, source: &str) -> Option<String> {
    if right.kind() != "object_creation_expression" {
        return the_typed_parameter_passed(right, "simple_parameter", source);
    }
    let mut cursor = right.walk();
    let created = right
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
    match node_text(created, source) {
        "self" | "static" | "parent" => None,
        written => Some(super::last_segment(written.trim_start_matches('\\')).to_string()),
    }
}

/// `$visitor`, where it is a parameter of the callable around it of this
/// kind, written with a class, and never assigned: that class.
pub(super) fn the_typed_parameter_passed(
    value: tree_sitter::Node,
    kind: &str,
    source: &str,
) -> Option<String> {
    if value.kind() != "variable_name" {
        return None;
    }
    let variable = node_text(value, source);
    let callable = crate::parser::enclosing_named(value, CALLABLE_KINDS)?;
    let list = callable.child_by_field_name("parameters")?;
    let mut cursor = list.walk();
    let parameter = list.named_children(&mut cursor).find(|p| {
        p.child_by_field_name("name")
            .is_some_and(|n| node_text(n, source) == variable)
    })?;
    let body = callable.child_by_field_name("body")?;
    if parameter.kind() != kind || super::writes_the_variable(body, variable, source) {
        return None;
    }
    class_of_type(parameter.child_by_field_name("type")?, source)
}

/// The property passed to a function that reads it and writes nothing:
/// `count($this->visitors)`, and `array_splice($this->visitors, $i, 1, [])`,
/// which only removes. Anything else may take it by reference.
fn what_passing_it_does(argument: tree_sitter::Node, source: &str) -> Access {
    let call = argument.up().and_then(|list| list.up());
    let Some(call) = call.filter(|c| c.kind() == "function_call_expression") else {
        return Access::Writes(None);
    };
    let function = call.child_by_field_name("function").map(|f| {
        node_text(f, source)
            .trim_start_matches('\\')
            .to_ascii_lowercase()
    });
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return Access::Writes(None);
    };
    let mut cursor = arguments.walk();
    let passed: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let first = passed.first().is_some_and(|a| a.id() == argument.id());
    // `array_pop($this->stack)` and `array_shift` take the array by
    // reference, and only ever take an element out of it.
    let removes = match function.as_deref() {
        Some("array_splice") => {
            first
                && passed
                    .get(3)
                    .is_none_or(|inserted| matches!(node_text(*inserted, source), "[]" | "array()"))
        }
        Some("array_pop" | "array_shift") => first && passed.len() == 1,
        _ => false,
    };
    let reads = function.is_some_and(|f| READ_ONLY.contains(&f.as_str()));
    if removes || reads {
        Access::Read
    } else {
        Access::Writes(None)
    }
}

/// How a callable binds one variable: to an element of a property's array,
/// or to anything else.
type Binding = Option<String>;

/// Every variable of a callable that holds an element of one property's
/// array wherever the callable binds it.
pub(crate) fn collect_element_reads(tree: &tree_sitter::Tree, source: &str) -> Vec<ElementRead> {
    let mut found = Vec::new();
    crate::parser::walk_tree(tree.root_node(), &mut |node| {
        if CALLABLE_KINDS.contains(&node.kind()) {
            found.extend(the_elements_a_callable_reads(node, source));
        }
    });
    found
}

/// [`collect_element_reads`] of one callable.
fn the_elements_a_callable_reads(callable: tree_sitter::Node, source: &str) -> Vec<ElementRead> {
    let (Some(class), Some(body)) = (
        the_named_class_around(callable, source),
        callable.child_by_field_name("body"),
    ) else {
        return Vec::new();
    };
    let mut bindings: std::collections::HashMap<String, Vec<Binding>> = Default::default();
    let mut nested: std::collections::HashSet<String> = Default::default();
    the_bindings_in(body, source, &mut bindings, &mut nested);
    if let Some(list) = callable.child_by_field_name("parameters") {
        let mut cursor = list.walk();
        for parameter in list.named_children(&mut cursor) {
            if let Some(name) = parameter.child_by_field_name("name") {
                bindings
                    .entry(node_text(name, source).to_string())
                    .or_default()
                    .push(None);
            }
        }
    }
    let (from, to) = (
        callable.start_position().row as u32 + 1,
        callable.end_position().row as u32 + 1,
    );
    bindings
        .into_iter()
        .filter(|(variable, _)| !nested.contains(variable))
        .filter_map(|(variable, bound)| {
            let property = the_one_property(&bound)?;
            Some(ElementRead {
                class: class.clone(),
                property,
                from,
                to,
                name: variable.trim_start_matches('$').to_string(),
            })
        })
        .collect()
}

/// The property every binding reads an element of, where they all read one.
fn the_one_property(bound: &[Binding]) -> Option<String> {
    let first = bound.first()?.clone()?;
    bound
        .iter()
        .all(|b| b.as_deref() == Some(first.as_str()))
        .then_some(first)
}

/// Each variable `body` binds, and how; the variables a nested callable
/// names go into `nested`, as no row of this callable may type them.
fn the_bindings_in(
    body: tree_sitter::Node,
    source: &str,
    bindings: &mut std::collections::HashMap<String, Vec<Binding>>,
    nested: &mut std::collections::HashSet<String>,
) {
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        if CALLABLE_KINDS.contains(&node.kind()) {
            every_variable_in(node, source, nested);
            continue;
        }
        for (variable, binding) in what_a_node_binds(node, source) {
            bindings.entry(variable).or_default().push(binding);
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
}

/// Every variable a node names, anywhere below it.
fn every_variable_in(
    node: tree_sitter::Node,
    source: &str,
    into: &mut std::collections::HashSet<String>,
) {
    crate::parser::walk_tree(node, &mut |n| {
        if n.kind() == "variable_name" {
            into.insert(node_text(n, source).to_string());
        }
    });
}

/// The variables one node binds: an assignment's, a loop's, a `catch`'s, a
/// `global` or `static` declaration's.
fn what_a_node_binds(node: tree_sitter::Node, source: &str) -> Vec<(String, Binding)> {
    match node.kind() {
        "foreach_statement" => what_a_loop_binds(node, source),
        kind if kind.ends_with("assignment_expression") => {
            let Some(left) = node.child_by_field_name("left") else {
                return Vec::new();
            };
            if left.kind() != "variable_name" {
                let mut inside = std::collections::HashSet::new();
                every_variable_in(left, source, &mut inside);
                return inside.into_iter().map(|v| (v, None)).collect();
            }
            let element = (kind == "assignment_expression")
                .then(|| node.child_by_field_name("right"))
                .flatten()
                .and_then(|right| an_element_of_a_property(right, source));
            vec![(node_text(left, source).to_string(), element)]
        }
        "catch_clause" | "global_declaration" | "static_variable_declaration" => {
            let mut inside = std::collections::HashSet::new();
            every_variable_in(node, source, &mut inside);
            inside.into_iter().map(|v| (v, None)).collect()
        }
        _ => Vec::new(),
    }
}

/// `foreach ($this->visitors as $i => $visitor)`: `$visitor` an element of
/// `visitors`, `$i` something else; by reference, nothing of the array.
fn what_a_loop_binds(node: tree_sitter::Node, source: &str) -> Vec<(String, Binding)> {
    let (Some(iterated), Some(bound)) = (node.named_child(0), node.named_child(1)) else {
        return Vec::new();
    };
    let property = super::a_property_of_this(iterated, source);
    let (key, value) = match bound.kind() {
        "pair" => (bound.named_child(0), bound.named_child(1)),
        _ => (None, Some(bound)),
    };
    let mut found = Vec::new();
    if let Some(key) = key {
        let mut inside = std::collections::HashSet::new();
        every_variable_in(key, source, &mut inside);
        found.extend(inside.into_iter().map(|v| (v, None)));
    }
    match value {
        Some(value) if value.kind() == "variable_name" => {
            found.push((node_text(value, source).to_string(), property));
        }
        Some(value) => {
            let mut inside = std::collections::HashSet::new();
            every_variable_in(value, source, &mut inside);
            found.extend(inside.into_iter().map(|v| (v, None)));
        }
        None => {}
    }
    found
}

/// `$this->visitors[$i]`: the property, `visitors`.
fn an_element_of_a_property(right: tree_sitter::Node, source: &str) -> Option<String> {
    if right.kind() != "subscript_expression" || right.named_child_count() < 2 {
        return None;
    }
    super::a_property_of_this(right.named_child(0)?, source)
}
