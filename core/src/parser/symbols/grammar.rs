//! What one language's grammar has to say to the shared builder.
//!
//! A grammar does not walk the tree. It is asked, node by node, three
//! questions — does this node open a scope, what names does it bind, what does
//! it do to a name it does not bind — and answers from the node kinds its
//! grammar writes. The walk, the scope stack and the table are the builder's,
//! and the same for every language.

use super::{BindingKind, EffectKind, Pos, ScopeKind, Value};
use crate::parser::node_text;
use crate::parser::parents::Up;
use tree_sitter::Node;

/// A scope a node opens.
#[derive(Clone, Copy, Debug)]
pub(super) struct Opens {
    pub kind: ScopeKind,
    pub binds: bool,
    /// Whether the scope runs only on some paths. Read by nothing yet: a
    /// branch's effect on what a name holds is decided by dominance and by
    /// the arm it is, and this stays as the grammar's own statement of it.
    #[allow(dead_code)]
    pub conditional: bool,
    pub repeats: bool,
    pub members_visible: bool,
}

impl Opens {
    /// A function body: binds, runs when called.
    pub(super) const FUNCTION: Opens = Opens {
        kind: ScopeKind::Function,
        binds: true,
        conditional: false,
        repeats: false,
        members_visible: true,
    };
    /// A class body.
    pub(super) const CLASS: Opens = Opens {
        kind: ScopeKind::Class,
        binds: true,
        conditional: false,
        repeats: false,
        members_visible: true,
    };
    /// A namespace or module body.
    pub(super) const NAMESPACE: Opens = Opens {
        kind: ScopeKind::Namespace,
        binds: true,
        conditional: false,
        repeats: false,
        members_visible: true,
    };
    /// A plain block that binds its own declarations.
    pub(super) const BLOCK: Opens = Opens {
        kind: ScopeKind::Block,
        binds: true,
        conditional: false,
        repeats: false,
        members_visible: true,
    };

    /// The same scope, run only on some paths.
    pub(super) const fn conditional(self) -> Opens {
        Opens {
            conditional: true,
            ..self
        }
    }

    /// The same scope, run again and again.
    pub(super) const fn repeating(self) -> Opens {
        Opens {
            conditional: true,
            repeats: true,
            ..self
        }
    }

    /// The same scope, binding nothing itself: Python's branch bodies.
    pub(super) const fn without_bindings(self) -> Opens {
        Opens {
            binds: false,
            ..self
        }
    }

    /// The same scope, whose names a nested function cannot see bare: a
    /// Python or JavaScript class body.
    pub(super) const fn members_hidden(self) -> Opens {
        Opens {
            members_visible: false,
            ..self
        }
    }
}

/// One arm of an alternation: which alternation, and whether its arms cover
/// every path (an `else`, a `default`, an exhaustive `match`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Arm {
    pub group: usize,
    pub complete: bool,
}

/// Where a binding a node introduces is placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Placement {
    /// In the innermost binding scope at the name.
    Here,
    /// In the scope around the one the node opens: a function's own name.
    Enclosing,
    /// In the nearest function or file scope: a JavaScript `var`.
    Function,
}

/// One name a node binds.
#[derive(Debug)]
pub(super) struct Bound<'t> {
    pub name: Node<'t>,
    pub kind: BindingKind,
    pub value: Value,
    pub hoisted: bool,
    pub placement: Placement,
    /// The name to bind where it is not the node's text: Go's `import "a/b"`
    /// binds `b`, and the only node to point at is the quoted path.
    pub spelled: Option<String>,
}

impl<'t> Bound<'t> {
    /// A declaration bound where it is written, visible from there on.
    pub(super) fn here(name: Node<'t>, kind: BindingKind, value: Value) -> Self {
        Bound {
            name,
            kind,
            value,
            hoisted: false,
            placement: Placement::Here,
            spelled: None,
        }
    }

    /// The same, under a name other than the node's text.
    pub(super) fn spelled(self, name: String) -> Self {
        Bound {
            spelled: Some(name),
            ..self
        }
    }

    /// The same, visible from the start of its scope.
    pub(super) fn hoisted(self) -> Self {
        Bound {
            hoisted: true,
            ..self
        }
    }

    /// The same, bound in the scope AROUND the node that opens one.
    pub(super) fn enclosing(self) -> Self {
        Bound {
            placement: Placement::Enclosing,
            ..self
        }
    }

    /// The same, bound in the nearest function scope.
    pub(super) fn function_wide(self) -> Self {
        Bound {
            placement: Placement::Function,
            ..self
        }
    }
}

/// A later assignment to a name.
#[derive(Debug)]
pub(super) struct Assigned<'t> {
    pub name: Node<'t>,
    pub value: Value,
}

/// Something done to a name.
#[derive(Debug)]
pub(super) struct Touched<'t> {
    pub name: Node<'t>,
    pub kind: EffectKind,
}

/// What a language tells the builder.
pub(super) trait Grammar {
    /// The scope this node opens, if it opens one.
    fn opens(&self, node: Node) -> Option<Opens>;

    /// The names this node binds. A node that opens a scope and binds its own
    /// name — a function declaration — says so with [`Placement::Enclosing`].
    fn binds<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Bound<'t>>);

    /// The names this node assigns to, where it binds none. An assignment to a
    /// name nothing has bound yet is the builder's to turn into a binding.
    fn assigns<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Assigned<'t>>);

    /// What this node does to names it neither binds nor assigns.
    fn touches<'t>(&self, node: Node<'t>, source: &str, out: &mut Vec<Touched<'t>>);

    /// Whether an assignment to an unbound name BINDS it in the current scope,
    /// as Python's and Go's `:=` do, or writes to a global, as JavaScript's.
    fn assignment_declares(&self) -> bool {
        false
    }

    /// The alternation a scope-opening node is one arm of, if it is one.
    fn arm(&self, _node: Node) -> Option<Arm> {
        None
    }
}

/// The arm an `if` chain's block is, for grammars that chain `else if` by
/// nesting: the block's parent is the `if` (its consequence) or the else
/// wrapper (its alternative); the chain's root is the `if` nothing else
/// encloses, and the chain is complete when it ends in a bare block.
pub(super) fn if_chain_arm(block: Node, if_kind: &str, else_wrapper: Option<&str>) -> Option<Arm> {
    let mut top = block.up()?;
    if Some(top.kind()) == else_wrapper {
        top = top.up()?;
    }
    if top.kind() != if_kind {
        return None;
    }
    while let Some(parent) = top.up() {
        let outer = if Some(parent.kind()) == else_wrapper {
            parent.up()
        } else {
            Some(parent)
        };
        match outer {
            Some(o)
                if o.kind() == if_kind
                    && o.child_by_field_name("alternative").map(|a| a.id()) != Some(top.id())
                    && Some(parent.kind()) != else_wrapper =>
            {
                break
            }
            Some(o) if o.kind() == if_kind => top = o,
            _ => break,
        }
    }
    Some(Arm {
        group: top.id(),
        complete: chain_is_complete(top, if_kind, else_wrapper),
    })
}

/// Whether an `if` chain ends in an `else` that is not another `if`.
fn chain_is_complete(root: Node, if_kind: &str, else_wrapper: Option<&str>) -> bool {
    let mut current = root;
    for _ in 0..256 {
        let Some(alternative) = current.child_by_field_name("alternative") else {
            return false;
        };
        let inner = if Some(alternative.kind()) == else_wrapper {
            match first_statement(alternative) {
                Some(i) => i,
                None => return false,
            }
        } else {
            alternative
        };
        if inner.kind() == if_kind {
            current = inner;
        } else {
            return true;
        }
    }
    false
}

/// The first named child that is not a comment.
fn first_statement(node: Node) -> Option<Node> {
    let mut cursor = node.walk();
    let found = node
        .named_children(&mut cursor)
        .find(|c| !c.kind().contains("comment"));
    found
}

/// The arm a case of a switch-like statement is: the group is the statement,
/// complete when one of its cases is a default.
pub(super) fn switch_arm(case: Node, default_kinds: &[&str]) -> Option<Arm> {
    let switch = case.up()?;
    let mut cursor = switch.walk();
    let complete = switch
        .named_children(&mut cursor)
        .any(|c| default_kinds.contains(&c.kind()));
    Some(Arm {
        group: switch.id(),
        complete,
    })
}

/// The node kinds every grammar here agrees on for a called expression.
const CALLS: &[&str] = &[
    "call_expression",
    "call",
    "method_invocation",
    "invocation_expression",
    "macro_invocation",
];

/// The node kinds that construct something.
const CONSTRUCTIONS: &[&str] = &[
    "new_expression",
    "object_creation_expression",
    // Go's `Command{…}` and, under its `&`, `&Command{…}`.
    "composite_literal",
];

/// The node kinds that take one element out of a collection.
const ELEMENTS: &[&str] = &["index_expression", "subscript_expression", "array_access"];

/// The node kinds that are a function written in place.
const FUNCTION_LITERALS: &[&str] = &[
    "arrow_function",
    "function_expression",
    "function",
    "generator_function",
    "class",
    "lambda",
    "closure_expression",
    "func_literal",
    "lambda_expression",
    "anonymous_function",
    "lambda_literal",
    "anonymous_method_expression",
];

/// The node kinds that are one name.
const NAMES: &[&str] = &["identifier", "simple_identifier", "type_identifier"];

/// The node kinds that are a path through names.
const PATHS: &[&str] = &[
    "member_expression",
    "attribute",
    "field_expression",
    "selector_expression",
    "navigation_expression",
    "member_access_expression",
    "field_access",
    "scoped_identifier",
    "qualified_identifier",
    "qualified_name",
];

/// The node kinds that merely wrap the expression that matters.
const WRAPPERS: &[&str] = &[
    "parenthesized_expression",
    "non_null_expression",
    "as_expression",
    "satisfies_expression",
    "type_assertion",
    "try_expression",
    "reference_expression",
    "unary_expression",
];

/// What an initialising expression wrote, read the same way in every grammar.
pub(super) fn value_of(node: Node, source: &str) -> Value {
    a_csharp_cast(node, source).unwrap_or_else(|| value_of_at(node, source, 0))
}

/// C#'s `x as T` holds a `T` or nothing. The field `right` is C#'s spelling
/// alone; TypeScript's assertion is read through, as a wrapper.
fn a_csharp_cast(node: Node, source: &str) -> Option<Value> {
    let named = (node.kind() == "as_expression")
        .then(|| node.child_by_field_name("right"))
        .flatten()?;
    Some(Value::Annotated(node_text(named, source).to_string()))
}

/// [`value_of`] at a depth: `a[0][0]…` twenty thousand deep is an element of
/// an element, one stack frame each, and past the nesting limit every reader
/// holds to it is a value nothing reads.
fn value_of_at(node: Node, source: &str, depth: usize) -> Value {
    if depth >= crate::parser::MAX_NESTING_DEPTH {
        return Value::Opaque;
    }
    let node = unwrapped(node);
    let kind = node.kind();
    // AN AWAITED CALL YIELDS WHAT THE PROMISE RESOLVES TO, which no
    // declaration in this tree need name: `const r = await ky.get(url)` is a
    // `Response`, not the `ResponsePromise` the call returns, and reading it
    // as the call sent 25 of ky's calls to the wrong declaration.
    if matches!(kind, "await_expression" | "await") {
        return Value::Opaque;
    }
    if ELEMENTS.contains(&kind) {
        let of = node
            .child_by_field_name("operand")
            .or_else(|| node.child_by_field_name("object"))
            .or_else(|| node.child_by_field_name("array"))
            .or_else(|| node.named_child(0))
            .map(|inner| value_of_at(inner, source, depth + 1))
            .unwrap_or(Value::Opaque);
        return Value::Element(Box::new(of));
    }
    if CALLS.contains(&kind) {
        return Value::Call {
            called: called_text(node, source),
            at: Pos {
                line: crate::parser::call_site_line(node),
                column: crate::parser::call_site_column(node),
            },
            keywords: passes_by_keyword(node),
        };
    }
    if FUNCTION_LITERALS.contains(&kind) {
        return Value::Function;
    }
    if CONSTRUCTIONS.contains(&kind) {
        return node
            .child_by_field_name("constructor")
            .or_else(|| node.child_by_field_name("type"))
            .map(|t| Value::Construction(node_text(t, source).to_string()))
            .unwrap_or(Value::Opaque);
    }
    if NAMES.contains(&kind) {
        return Value::Name(node_text(node, source).to_string());
    }
    if PATHS.contains(&kind) {
        return Value::Path(node_text(node, source).split_whitespace().collect());
    }
    Value::Opaque
}

/// The expression inside the wrappers that do not change what it is.
fn unwrapped(node: Node) -> Node {
    let mut current = node;
    for _ in 0..8 {
        if !WRAPPERS.contains(&current.kind()) {
            return current;
        }
        match current.named_child(0) {
            Some(inner) => current = inner,
            None => return current,
        }
    }
    current
}

/// Whether a call passes an argument by name or by `**`: Python's
/// `keyword_argument` and `dictionary_splat`.
fn passes_by_keyword(call: Node) -> bool {
    call.child_by_field_name("arguments")
        .is_some_and(|arguments| {
            let mut cursor = arguments.walk();
            let passes = arguments
                .named_children(&mut cursor)
                .any(|a| matches!(a.kind(), "keyword_argument" | "dictionary_splat"));
            passes
        })
}

/// The called expression of a call node, as written and without whitespace.
pub(super) fn called_text(call: Node, source: &str) -> String {
    let callee = call
        .child_by_field_name("function")
        .or_else(|| call.child_by_field_name("macro"))
        .or_else(|| {
            // Java's `method_invocation` writes `object` and `name` apart;
            // Kotlin's `call_expression` writes the callee as its first child.
            call.child_by_field_name("name")
                .filter(|_| call.kind() == "method_invocation")
        })
        .or_else(|| call.named_child(0));
    let Some(callee) = callee else {
        return String::new();
    };
    let written: String = node_text(callee, source).split_whitespace().collect();
    match (call.kind(), call.child_by_field_name("object")) {
        ("method_invocation", Some(object)) => {
            let receiver: String = node_text(object, source).split_whitespace().collect();
            format!("{receiver}.{written}")
        }
        _ => written,
    }
}

/// The identifier at the HEAD of an expression: `a` in `a.b.c`, `a[0].d`,
/// `a()`; `None` where the head is not a plain name.
pub(super) fn head_name<'t>(node: Node<'t>, name_kinds: &[&str]) -> Option<Node<'t>> {
    let mut current = node;
    for _ in 0..64 {
        if name_kinds.contains(&current.kind()) {
            return Some(current);
        }
        current = current
            .child_by_field_name("object")
            .or_else(|| current.child_by_field_name("value"))
            .or_else(|| current.child_by_field_name("operand"))
            .or_else(|| current.child_by_field_name("function"))
            .or_else(|| current.child_by_field_name("expression"))
            .or_else(|| current.child_by_field_name("argument"))
            .or_else(|| current.named_child(0))?;
    }
    None
}
