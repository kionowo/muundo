//! How much call text one file may keep, and the text already built for it.
//!
//! A call records the text of what it calls: `B::new().step(1).done` for the
//! last call of a chain, which is how its receiver is typed. Each call of a
//! chain records the whole chain before it, so the text a file keeps grows with
//! the square of the chain's length: 0.9 MB for a real router of 71 `.route`
//! calls, and gigabytes for `x()()()…` fifty thousand calls long.
//!
//! While a file's extraction runs, [`CallTextBudget::install`] gives it a
//! number of bytes. Each call text is charged before it is built; once the
//! budget is spent, a call keeps only its own name behind [`CUT`], and the
//! file counts how many were cut so the report can say it was read in part.
//!
//! The budget also keeps every text it paid for. The callee of one call of a
//! chain is the call before it, whose own callee was built a moment earlier,
//! so a text is assembled from the one before it instead of walking the whole
//! chain again.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

/// What stands for the expression a call was made on, once the budget is
/// spent. Not an identifier in any language, so no receiver rule can read it
/// as one.
pub(crate) const CUT: &str = "<cut>";

/// How a rendered text begins, which decides whether a space goes before it
/// when it is placed after other text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Lead {
    /// With a piece of code whose first character was this one: a space goes
    /// before it where two words would otherwise run together.
    Checked(Option<char>),
    /// With a literal, which is placed as it is.
    Literal,
    /// Not known to be either — the text is built again in place.
    Unknown,
}

/// A text built for one node, and how it begins: a range of a text built
/// once, so the text of every expression inside a long chain costs no copy.
pub(crate) struct Rendered {
    pub(crate) whole: Rc<str>,
    pub(crate) range: Range<usize>,
    pub(crate) lead: Lead,
}

impl Rendered {
    /// The text.
    pub(crate) fn text(&self) -> &str {
        &self.whole[self.range.clone()]
    }
}

/// A node, by what makes its text: where it is and what kind it is.
type NodeKey = (usize, usize, u16);

/// The budget of the file whose extraction runs on this thread.
struct Budget {
    /// Bytes still allowed.
    left: u64,
    /// Calls that found the budget spent.
    cut: usize,
    /// The file's source, by address and length: a text is reused only for a
    /// node of this source, never for one of a tree built from other text (a
    /// macro's tokens, re-parsed).
    source: (usize, usize),
    /// The texts built so far.
    built: HashMap<NodeKey, Rendered>,
}

thread_local! {
    static BUDGET: RefCell<Option<Budget>> = const { RefCell::new(None) };
}

/// One file's call-text budget, installed on this thread until dropped.
pub(crate) struct CallTextBudget {
    previous: Option<Budget>,
}

impl CallTextBudget {
    /// Give the extraction of `source` on this thread `limit` bytes of call
    /// text.
    pub(crate) fn install(limit: u64, source: &str) -> Self {
        let previous = BUDGET.replace(Some(Budget {
            left: limit,
            cut: 0,
            source: identity(source),
            built: HashMap::new(),
        }));
        Self { previous }
    }

    /// How many calls found the budget spent so far.
    pub(crate) fn cut(&self) -> usize {
        BUDGET.with_borrow(|b| b.as_ref().map_or(0, |b| b.cut))
    }
}

impl Drop for CallTextBudget {
    /// Give back the budget that was installed before this one.
    fn drop(&mut self) {
        BUDGET.set(self.previous.take());
    }
}

/// A source, by address and length.
fn identity(source: &str) -> (usize, usize) {
    (source.as_ptr() as usize, source.len())
}

/// A node, by where it is and what kind it is.
fn key(node: tree_sitter::Node) -> NodeKey {
    (node.start_byte(), node.end_byte(), node.kind_id())
}

/// Charge `bytes` of call text. False when the budget cannot pay them, and
/// the call is then counted as cut. Without a budget installed, every charge
/// is paid.
pub(crate) fn spend(bytes: usize) -> bool {
    BUDGET.with_borrow_mut(|budget| {
        let Some(budget) = budget else {
            return true;
        };
        let bytes = bytes as u64;
        let paid = budget.left >= bytes;
        if paid {
            budget.left -= bytes;
        } else {
            budget.cut += 1;
        }
        paid
    })
}

/// Keep the texts built for nodes of `source`, so a later call can reuse
/// them: each node with its range of `whole` and how that range begins.
pub(crate) fn remember<'t>(
    source: &str,
    whole: &Rc<str>,
    built: impl IntoIterator<Item = (tree_sitter::Node<'t>, Range<usize>, Lead)>,
) {
    BUDGET.with_borrow_mut(|budget| {
        if let Some(budget) = budget.as_mut().filter(|b| b.source == identity(source)) {
            for (node, range, lead) in built {
                let whole = Rc::clone(whole);
                budget
                    .built
                    .insert(key(node), Rendered { whole, range, lead });
            }
        }
    });
}

/// Hand the text already built for `node` of `source` to `use_it`, when
/// there is one.
pub(crate) fn recall<R>(
    source: &str,
    node: tree_sitter::Node,
    use_it: impl FnOnce(&Rendered) -> R,
) -> Option<R> {
    BUDGET.with_borrow(|budget| {
        budget
            .as_ref()
            .filter(|b| b.source == identity(source))
            .and_then(|b| b.built.get(&key(node)))
            .map(use_it)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A budget pays until it is spent, then counts what it refused.
    #[test]
    fn a_spent_budget_counts_the_calls_it_refuses() {
        let budget = CallTextBudget::install(10, "");
        assert!(spend(6));
        assert!(spend(4));
        assert!(!spend(1));
        assert!(!spend(5));
        assert_eq!(budget.cut(), 2);
    }

    /// A budget installed inside another gives the outer one back intact.
    #[test]
    fn an_inner_budget_gives_the_outer_one_back() {
        let outer = CallTextBudget::install(3, "");
        {
            let inner = CallTextBudget::install(0, "");
            assert!(!spend(1));
            assert_eq!(inner.cut(), 1);
        }
        assert!(spend(3));
        assert_eq!(outer.cut(), 0);
    }

    /// Without a budget, nothing is refused.
    #[test]
    fn without_a_budget_every_charge_is_paid() {
        assert!(spend(usize::MAX));
    }

    /// A text is reused for the source it was built from, and for no other.
    #[test]
    fn a_text_is_reused_only_for_its_own_source() {
        let source = "f(x)".to_string();
        let other = "f(x)".to_string();
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(&source, None).unwrap();
        let node = tree.root_node();
        let _budget = CallTextBudget::install(100, &source);
        let whole: Rc<str> = Rc::from("f(x)");
        remember(&source, &whole, [(node, 0..4, Lead::Checked(Some('f')))]);
        let text = |s: &str| recall(s, node, |r| r.text().to_string());
        assert_eq!(text(&source), Some("f(x)".to_string()));
        assert_eq!(text(&other), None);
    }
}
