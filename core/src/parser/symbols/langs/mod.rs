//! One grammar per language family, and what they share.

mod c;
mod csharp;
mod ecma;
mod go;
mod java;
mod kotlin;
mod python;
mod rust;

use super::grammar::{head_name, Grammar, Opens, Touched};
use super::EffectKind;
use crate::parser::parents::Up;
use crate::parser::Language;
use tree_sitter::Node;

/// The grammar for a language, or `None` for one the table does not read yet.
pub(super) fn grammar_for(language: Language) -> Option<Box<dyn Grammar>> {
    Some(match language {
        Language::JavaScript | Language::TypeScript | Language::Tsx | Language::ArkTs => {
            Box::new(ecma::Ecma)
        }
        Language::Python => Box::new(python::Python),
        Language::Rust => Box::new(rust::Rust),
        Language::Go => Box::new(go::Go),
        Language::Java => Box::new(java::Java),
        Language::Kotlin => Box::new(kotlin::Kotlin),
        Language::CSharp => Box::new(csharp::CSharp),
        Language::C | Language::Cpp => Box::new(c::C),
        Language::Ada | Language::Yaml | Language::Php | Language::External(_) => return None,
    })
}

/// A block scope, conditional or repeating by what its parent is.
pub(super) fn block_under(parent: Option<Node>, branches: &[&str], loops: &[&str]) -> Opens {
    let kind = parent.map(|p| p.kind()).unwrap_or("");
    if loops.contains(&kind) {
        Opens::BLOCK.repeating()
    } else if branches.contains(&kind) {
        Opens::BLOCK.conditional()
    } else {
        Opens::BLOCK
    }
}

/// Where a language writes the things an effect is read off.
pub(super) struct Touch {
    /// The node that holds a call's arguments; a name directly under it is
    /// handed to the callee.
    pub arguments: &'static [&'static str],
    /// The node an argument is wrapped in, where the grammar wraps one.
    pub argument_wrappers: &'static [&'static str],
    /// Assignments, with `left` and `right` fields.
    pub assignments: &'static [&'static str],
    /// The field the assigned-to side is under.
    pub left: &'static str,
    /// The field the value is under.
    pub right: &'static str,
    /// A member or element access: assigning through one mutates its head.
    pub accesses: &'static [&'static str],
    /// Statements that hand a value out.
    pub returns: &'static [&'static str],
    /// Literals that hold a value: a list, a map entry, a struct literal.
    pub literals: &'static [&'static str],
    /// The initialiser side of a declaration: `(declarator kind, value field)`.
    pub declarators: &'static [(&'static str, &'static str)],
    /// `++x`, `delete x.p` and their kin, with the operand under `argument`.
    pub updates: &'static [&'static str],
    /// What a plain name is spelled as.
    pub names: &'static [&'static str],
}

impl Touch {
    /// Everything this node does to a name, read off the node and its parent.
    pub(super) fn read<'t>(&self, node: Node<'t>, out: &mut Vec<Touched<'t>>) {
        let kind = node.kind();
        if self.assignments.contains(&kind) {
            self.assignment(node, out);
            return;
        }
        if self.updates.contains(&kind) {
            if let Some(target) = node
                .child_by_field_name("argument")
                .or_else(|| node.named_child(0))
            {
                if self.accesses.contains(&target.kind()) {
                    self.mutated(target, out);
                }
            }
            return;
        }
        if let Some((_, field)) = self.declarators.iter().find(|(k, _)| *k == kind) {
            if let Some(value) = node.child_by_field_name(field) {
                self.escaped_name(value, out);
            }
            return;
        }
        if self.names.contains(&kind) {
            self.name_in_place(node, out);
        }
    }

    /// An assignment: through an access it mutates the head; a bare name on
    /// its right escapes into the left.
    fn assignment<'t>(&self, node: Node<'t>, out: &mut Vec<Touched<'t>>) {
        if let Some(left) = node.child_by_field_name(self.left) {
            if self.accesses.contains(&left.kind()) {
                self.mutated(left, out);
            }
        }
        if let Some(right) = node.child_by_field_name(self.right) {
            self.escaped_name(right, out);
        }
    }

    /// A name where it stands: an argument, a returned value, a literal's
    /// element.
    fn name_in_place<'t>(&self, node: Node<'t>, out: &mut Vec<Touched<'t>>) {
        let Some(parent) = node.up() else {
            return;
        };
        let mut holder = parent;
        if self.argument_wrappers.contains(&holder.kind()) {
            match holder.up() {
                Some(p) => holder = p,
                None => return,
            }
        }
        let kind = holder.kind();
        if self.arguments.contains(&kind)
            || self.returns.contains(&kind)
            || self.literals.contains(&kind)
        {
            out.push(Touched {
                name: node,
                kind: EffectKind::Escaped,
            });
        }
    }

    /// The head of an access that was assigned through.
    fn mutated<'t>(&self, access: Node<'t>, out: &mut Vec<Touched<'t>>) {
        if let Some(head) = head_name(access, self.names) {
            out.push(Touched {
                name: head,
                kind: EffectKind::Mutated,
            });
        }
    }

    /// A bare name used as a whole value.
    fn escaped_name<'t>(&self, value: Node<'t>, out: &mut Vec<Touched<'t>>) {
        if self.names.contains(&value.kind()) {
            out.push(Touched {
                name: value,
                kind: EffectKind::Escaped,
            });
        }
    }
}

/// The leaf identifier a declarator wraps: through pointers, references,
/// arrays, parentheses and function declarators down to the name.
pub(super) fn declarator_name<'t>(node: Node<'t>, names: &[&str]) -> Option<Node<'t>> {
    let mut current = node;
    for _ in 0..32 {
        if names.contains(&current.kind()) {
            return Some(current);
        }
        if current.kind() == "qualified_identifier" {
            current = current.child_by_field_name("name")?;
            continue;
        }
        current = current
            .child_by_field_name("declarator")
            .or_else(|| current.named_child(0))?;
    }
    None
}

/// Whether some ancestor of the node is of one of these kinds, stopping at
/// the first ancestor of one of the `until` kinds.
pub(super) fn under(node: Node, kinds: &[&str], until: &[&str]) -> bool {
    let mut at = node.up();
    while let Some(current) = at {
        if kinds.contains(&current.kind()) {
            return true;
        }
        if until.contains(&current.kind()) {
            return false;
        }
        at = current.up();
    }
    false
}

/// The children of a node, named only.
pub(super) fn children<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// The text of a string literal node without its quotes.
pub(super) fn unquoted<'a>(node: Node, source: &'a str) -> &'a str {
    crate::parser::node_text(node, source).trim_matches(|c| c == '"' || c == '\'' || c == '`')
}
