//! Each node's parent, recorded once per tree.
//!
//! tree-sitter keeps no parent pointer: `Node::parent` walks down again from
//! the root to find it, so its cost grows with the node's depth. Extractors
//! climb from a node to its function or its statement, from every node, and
//! on deeply nested code — `g(g(g(…)))` eight hundred deep, a few kilobytes —
//! one file took thirty seconds, its cost growing with the cube of the depth.
//!
//! While a tree's extraction runs, [`Parents::install`] records every node's
//! parent in one walk, and [`Up::up`] answers from that record. A node of any
//! other tree is answered by `Node::parent`, as before.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::marker::PhantomData;

use tree_sitter::{Node, Tree};

/// The parents recorded for the tree whose extraction runs on this thread,
/// by node id.
///
/// THE LIFETIME IS ERASED to keep the nodes in a thread-local. It is sound
/// because the record lives no longer than the tree — the [`Parents`] guard
/// borrows it and clears the record when dropped — and because a node id is
/// the address of its subtree, unique within one tree; muundo never parses
/// with an old tree, so no two live trees share a subtree.
type Record = HashMap<usize, Node<'static>, BuildHasherDefault<IdHasher>>;

thread_local! {
    static RECORDED: RefCell<Option<Record>> = const { RefCell::new(None) };
}

/// A hasher for node ids, which are addresses: aligned, and already spread.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    /// The hash: the id, its alignment bits mixed into the high ones.
    fn finish(&self) -> u64 {
        self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    /// Only `usize` ids are hashed; bytes are folded in for completeness.
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | u64::from(b);
        }
    }

    /// The id itself.
    fn write_usize(&mut self, id: usize) {
        self.0 = id as u64;
    }
}

/// The record of one tree's parents, installed on this thread until dropped.
pub(crate) struct Parents<'t> {
    previous: Option<Record>,
    tree: PhantomData<&'t Tree>,
}

impl<'t> Parents<'t> {
    /// Record every node's parent in `tree` and answer [`Up::up`] from it on
    /// this thread until the guard is dropped. A record already installed —
    /// a tree being extracted inside another's — comes back afterwards.
    pub(crate) fn install(tree: &'t Tree) -> Self {
        let mut record = Record::default();
        let mut cursor = tree.walk();
        let mut ancestors: Vec<Node<'t>> = Vec::new();
        'walk: loop {
            let node = cursor.node();
            if let Some(&parent) = ancestors.last() {
                record.insert(node.id(), erase(parent));
            }
            if cursor.goto_first_child() {
                ancestors.push(node);
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'walk;
                }
                ancestors.pop();
            }
        }
        let previous = RECORDED.with(|r| r.borrow_mut().replace(record));
        Parents {
            previous,
            tree: PhantomData,
        }
    }
}

impl Drop for Parents<'_> {
    /// Clear this tree's record, giving back the one it replaced.
    fn drop(&mut self) {
        let previous = self.previous.take();
        RECORDED.with(|r| *r.borrow_mut() = previous);
    }
}

/// A node with its lifetime erased, to be kept in the thread-local record.
#[allow(unsafe_code)]
fn erase(node: Node<'_>) -> Node<'static> {
    // SAFETY: only stored in `RECORDED`, which the guard borrowing the tree
    // clears before the tree can be dropped; see [`Record`].
    unsafe { std::mem::transmute::<Node<'_>, Node<'static>>(node) }
}

/// The parent of a node, from the record when its tree has one.
pub(crate) trait Up<'t> {
    /// The node's parent: what `Node::parent` answers, without walking down
    /// from the root again while the tree's parents are recorded.
    fn up(&self) -> Option<Node<'t>>;
}

impl<'t> Up<'t> for Node<'t> {
    /// From the record when this node is in it, else `Node::parent`.
    #[allow(unsafe_code)]
    fn up(&self) -> Option<Node<'t>> {
        let recorded =
            RECORDED.with(|r| r.borrow().as_ref().and_then(|m| m.get(&self.id()).copied()));
        match recorded {
            // SAFETY: the id is in the record, so this node is of the recorded
            // tree, which outlives `'t`'s borrow of it; see [`Record`].
            Some(parent) => Some(unsafe { std::mem::transmute::<Node<'static>, Node<'t>>(parent) }),
            None => self.parent(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every node's recorded parent is the one tree-sitter answers, in every
    /// grammar — the record changes the cost, never the answer.
    #[test]
    fn the_recorded_parent_is_the_parent() {
        use crate::parser::Language;
        let samples = [
            (Language::Python, "class A:\n    def m(self):\n        return [g(x) for x in f(1, *a)]\n"),
            (Language::JavaScript, "const f = (a) => { if (a) { return g(a?.b ?? 1); } };\n"),
            (Language::TypeScript, "export class A<T> { m(x: T): number { return (x as any).y(); } }\n"),
            (Language::Rust, "impl<T: Clone> A<T> { fn m(&self) -> Option<T> { self.x.as_ref().map(|v| v.clone()) } }\n"),
            (Language::Go, "package p\nfunc (a *A) M() int { return f(func() int { return 1 }()) }\n"),
            (Language::Java, "class A { int m() { return new B<>(c -> c.d()).e(); } }\n"),
            (Language::Kotlin, "class A { fun m(): Int = listOf(1).map { it + 1 }.first() }\n"),
            (Language::CSharp, "class A { int M() => B.C(x => x?.D() ?? 0); }\n"),
            (Language::C, "int f(int a) { return a ? g(a, 1) : h(); }\n"),
            (Language::Cpp, "struct A { int m() { return [&]{ return g<int>(1); }(); } };\n"),
            (Language::Ada, "procedure P is begin Q (R (1)); end P;\n"),
            (Language::ArkTs, "function f(): number { return g(1); }\n"),
            (Language::Python, "def f(:\n    return (((\n"),
        ];
        for (language, source) in samples {
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(language.grammar()).expect("a grammar");
            let tree = parser.parse(source, None).expect("a tree");
            let _parents = Parents::install(&tree);
            let mut cursor = tree.walk();
            let mut seen = 0;
            'walk: loop {
                let node = cursor.node();
                assert_eq!(node.up(), node.parent(), "{language:?}: {}", node.kind());
                seen += 1;
                if cursor.goto_first_child() {
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        break 'walk;
                    }
                }
            }
            assert!(seen > 10, "{language:?}");
        }
    }

    /// A tree extracted inside another's gets its own record, and the outer
    /// one comes back after it.
    #[test]
    fn a_record_installed_inside_another_gives_it_back() {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(crate::parser::Language::Python.grammar())
            .expect("a grammar");
        let outer = parser.parse("f(g(1))\n", None).expect("a tree");
        let inner = parser.parse("h(2)\n", None).expect("a tree");
        let _outer = Parents::install(&outer);
        let leaf = outer
            .root_node()
            .descendant_for_byte_range(4, 5)
            .expect("g");
        {
            let _inner = Parents::install(&inner);
            assert_eq!(
                leaf.up(),
                leaf.parent(),
                "answered by tree-sitter meanwhile"
            );
        }
        assert!(RECORDED.with(|r| r
            .borrow()
            .as_ref()
            .is_some_and(|m| m.contains_key(&leaf.id()))));
    }
}
