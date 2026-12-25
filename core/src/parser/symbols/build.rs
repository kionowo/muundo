//! The one walk that builds a [`FileSymbols`] from any grammar.

use super::grammar::{Assigned, Bound, Grammar, Opens, Placement, Touched};
use super::{Binding, BindingKind, Effect, FileSymbols, Pos, Scope, ScopeKind, Write};
use crate::parser::{node_text, Language};
use tree_sitter::Node;

/// Build the table for one file, or an empty one for a language without a
/// grammar here.
pub(crate) fn build(tree: &tree_sitter::Tree, source: &str, language: Language) -> FileSymbols {
    let Some(grammar) = super::langs::grammar_for(language) else {
        return FileSymbols::default();
    };
    let root = tree.root_node();
    let mut builder = Builder {
        grammar: grammar.as_ref(),
        source,
        table: FileSymbols::default(),
        open: Vec::new(),
        declared: std::collections::HashSet::new(),
    };
    builder.open_scope(
        root,
        Opens {
            kind: ScopeKind::File,
            binds: true,
            conditional: false,
            repeats: false,
            members_visible: true,
        },
    );
    builder.walk(root);
    builder.table.index();
    builder.table
}

/// The walk's state: the table so far and the scopes still open.
struct Builder<'g, 's> {
    grammar: &'g dyn Grammar,
    source: &'s str,
    table: FileSymbols,
    /// `(scope index, end position)` of every scope the walk is inside.
    open: Vec<(usize, Pos)>,
    /// `(scope, name)` of every binding made so far, so an assignment asks
    /// whether its name is already bound without reading every binding: a
    /// Python file of 26 000 functions made that read 2.6 billion times.
    declared: std::collections::HashSet<(usize, String)>,
}

impl Builder<'_, '_> {
    /// Pre-order over the tree with an explicit stack, closing scopes as the
    /// walk leaves them.
    fn walk(&mut self, root: Node) {
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            self.close_scopes_ending_before(Pos::of(node.start_position()));
            self.visit(node);
            let mut cursor = node.walk();
            let children: Vec<Node> = node.named_children(&mut cursor).collect();
            pending.extend(children.into_iter().rev());
        }
    }

    /// Ask the grammar its three questions about one node.
    fn visit(&mut self, node: Node) {
        let mut bound = Vec::new();
        self.grammar.binds(node, self.source, &mut bound);
        // The node's own name — a function's — is bound OUTSIDE the scope the
        // node opens, so it is recorded before that scope is.
        let (outside, inside): (Vec<Bound>, Vec<Bound>) = bound
            .into_iter()
            .partition(|b| b.placement == Placement::Enclosing);
        for b in outside {
            self.bind(b);
        }
        if let Some(opens) = self.grammar.opens(node) {
            self.open_scope(node, opens);
            if let Some(arm) = self.grammar.arm(node) {
                if let Some(last) = self.table.scopes.last_mut() {
                    last.arm = Some((arm.group, arm.complete));
                }
            }
        }
        for b in inside {
            self.bind(b);
        }
        let mut assigned = Vec::new();
        self.grammar.assigns(node, self.source, &mut assigned);
        for a in assigned {
            self.assign(a);
        }
        let mut touched = Vec::new();
        self.grammar.touches(node, self.source, &mut touched);
        for t in touched {
            self.touch(t);
        }
    }

    /// Open a scope for this node, nested in the innermost open one.
    fn open_scope(&mut self, node: Node, opens: Opens) {
        let parent = self.open.last().map(|(i, _)| *i);
        let end = Pos::of(node.end_position());
        self.table.scopes.push(Scope {
            kind: opens.kind,
            parent,
            start: Pos::of(node.start_position()),
            end,
            binds: opens.binds,
            repeats: opens.repeats,
            members_visible: opens.members_visible,
            arm: None,
        });
        self.open.push((self.table.scopes.len() - 1, end));
    }

    /// Pop every open scope that ended at or before this position.
    fn close_scopes_ending_before(&mut self, at: Pos) {
        while let Some((_, end)) = self.open.last() {
            if *end <= at && self.open.len() > 1 {
                self.open.pop();
            } else {
                break;
            }
        }
    }

    /// The innermost open scope.
    fn current(&self) -> usize {
        self.open.last().map(|(i, _)| *i).unwrap_or(0)
    }

    /// The scope a binding with this placement goes in.
    fn scope_for(&self, placement: Placement) -> usize {
        let scopes = &self.table.scopes;
        let mut at = self.current();
        loop {
            let s = &scopes[at];
            let fits = match placement {
                Placement::Here | Placement::Enclosing => s.binds,
                Placement::Function => {
                    matches!(s.kind, ScopeKind::Function | ScopeKind::File)
                }
            };
            match (fits, s.parent) {
                (true, _) | (false, None) => return at,
                (false, Some(p)) => at = p,
            }
        }
    }

    /// Record one binding.
    fn bind(&mut self, b: Bound) {
        let name = b
            .spelled
            .clone()
            .unwrap_or_else(|| node_text(b.name, self.source).to_string());
        if name.is_empty() {
            return;
        }
        let scope = self.scope_for(b.placement);
        self.declared.insert((scope, name.clone()));
        self.table.bindings.push(Binding {
            name,
            kind: b.kind,
            scope,
            at: Pos::of(b.name.start_position()),
            value: b.value,
            hoisted: b.hoisted,
            written_in: self.current(),
        });
    }

    /// Record an assignment: a write to a name already bound, or — where the
    /// language says an assignment declares — a new local.
    fn assign(&mut self, a: Assigned) {
        let name = node_text(a.name, self.source);
        let at = Pos::of(a.name.start_position());
        let scope = self.current();
        let bound_here = self.scope_for(Placement::Here);
        let already = self.declared.contains(&(bound_here, name.to_string()));
        if self.grammar.assignment_declares() && !already {
            self.declared.insert((bound_here, name.to_string()));
            self.table.bindings.push(Binding {
                name: name.to_string(),
                kind: BindingKind::Local,
                scope: bound_here,
                at,
                value: a.value,
                // A Python local belongs to its function throughout.
                hoisted: true,
                written_in: scope,
            });
            return;
        }
        self.table.writes.push(Write {
            name: name.to_string(),
            scope,
            at,
            value: a.value,
        });
    }

    /// Record an effect on a name.
    fn touch(&mut self, t: Touched) {
        let name = node_text(t.name, self.source);
        self.table.effects.push(Effect {
            name: name.to_string(),
            at: Pos::of(t.name.start_position()),
            kind: t.kind,
        });
    }
}
