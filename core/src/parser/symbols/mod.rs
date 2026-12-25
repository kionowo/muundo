//! The symbol table of one file: its scopes, the names each one binds, and what
//! those names hold where.
//!
//! Built in the parse worker while the tree is hot, from the same tree the
//! entities come from, and kept after the tree is dropped. It answers the
//! questions the resolver used to answer from file-wide facts keyed on a bare
//! name — "is `utils` at this call the module the file required, or a
//! parameter of the function around it?" — with a lookup from the call's own
//! position outward through the scopes that enclose it.
//!
//! Three things are deliberately NOT here. It is not a type checker: a binding
//! records what the source WROTE on its right-hand side, as a `Value`, and
//! nothing it would take inference to know. It is not a control-flow graph:
//! `FileSymbols::holds` decides what a name holds at a position by a rule over
//! scopes — a write dominates a use when its scope encloses the use's; a write in
//! a branch the use is not in proves nothing unless it agrees with the
//! dominating one; a write later in a loop the use is in, or anywhere in a
//! closure, makes the answer unknown. That is the rule Python's dispatch proofs
//! were written to, made the same for every language. And it does not resolve
//! across files: an import is a binding whose value names a module and a name
//! in it, and the resolver follows that.
//!
//! Positions are `(line, column)`, both 1-based, column in bytes — the pair a
//! [`crate::models::CallEdge`] carries — so a lookup needs nothing the edge
//! does not have.

pub(crate) mod build;
mod grammar;
mod langs;
#[cfg(test)]
mod tests;

use std::cmp::Ordering;

/// A place in a file: 1-based line and 1-based byte column.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) struct Pos {
    pub line: u32,
    pub column: u32,
}

impl Pos {
    /// The position a tree-sitter point names.
    pub(crate) fn of(point: tree_sitter::Point) -> Self {
        Pos {
            line: point.row as u32 + 1,
            column: point.column as u32 + 1,
        }
    }

    /// The first position of a line — where a call whose column is unknown is
    /// taken to be.
    #[cfg(test)]
    pub(crate) fn line_start(line: u32) -> Self {
        Pos { line, column: 1 }
    }
}

/// What a scope is, which decides what it may bind and how it is looked through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum ScopeKind {
    /// The whole file.
    File,
    /// A function, method, lambda or closure: parameters live here.
    Function,
    /// A class, struct, interface, impl or trait body.
    Class,
    /// A namespace, module or package body.
    Namespace,
    /// A block: a brace body, a branch arm, a loop body.
    Block,
}

/// One lexical scope.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Scope {
    pub kind: ScopeKind,
    /// The scope this one is written inside; `None` for the file.
    pub parent: Option<usize>,
    /// Where it starts, inclusive.
    pub start: Pos,
    /// Where it ends, exclusive.
    pub end: Pos,
    /// Whether a declaration written in it is bound HERE. Python's `if` body
    /// binds in the function around it; a JavaScript block binds `let`.
    pub binds: bool,
    /// Whether the code in it may run again after a position inside it.
    pub repeats: bool,
    /// Whether a name bound in this scope is visible, bare, from a function
    /// nested inside it. A Java method sees its class's fields; a Python or
    /// JavaScript method does not — those need `self.` or `this.`.
    pub members_visible: bool,
    /// The alternation this scope is one arm of — the arms of one `if … else
    /// if … else`, the cases of one `match` — and whether that alternation
    /// covers every path: `(group, complete)`.
    pub arm: Option<(usize, bool)>,
}

/// What a declaration's right-hand side wrote.
#[derive(Clone, Debug, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Value {
    /// The declaration itself: a function, a class, a parameter — the name IS
    /// the thing.
    Declaration,
    /// The result of a call, with the called expression as written —
    /// `const x = make()` records `make`, `let x = a.b()` records `a.b` —
    /// and where the call's own NAME is, which is where the resolver placed
    /// it. Two calls spelled the same are the same value here: what they
    /// return is, which is all a value is read for.
    ///
    /// `keywords` says whether the call passes an argument by name or by
    /// `**` — Python's `json.loads(s, cls=Decoder)`, whose result is then
    /// whatever `Decoder` makes.
    Call {
        called: String,
        at: Pos,
        keywords: bool,
    },
    /// Another name, written bare: `x = handler`.
    Name(String),
    /// A dotted or scoped path: `x = mod.handler`, `x = A::B`.
    Path(String),
    /// A construction, with the type as written: `x = new T()`.
    Construction(String),
    /// A function written in place: an arrow, a lambda, a closure. The name
    /// is then a declaration under another spelling.
    Function,
    /// A parameter whose TYPE the source wrote, with that type as written:
    /// `cb: (n: number) => void`. What a call on it reaches is the parameter
    /// itself, as a checker answers, unless the type names a declared
    /// function (`typeof f`).
    Annotated(String),
    /// A name brought in from a module: `(the module as written, the name in
    /// it)`. The name is `*` for a whole-module import and the default-export
    /// sentinel for a default import.
    Import { module: String, name: String },
    /// ONE MEMBER of another value, taken by destructuring: `const { t } =
    /// useI18n()` binds `t` to the member `t` of what `useI18n()` returned.
    Member { of: Box<Value>, name: String },
    /// ONE ELEMENT of a collection another value holds: `for _, c := range
    /// cmd.Commands()` binds `c` to an element of what the call returned, and
    /// `first := cmds[0]` the same.
    Element(Box<Value>),
    /// A value written in the language's own notation for one of its own
    /// types, with that type: Python's `[]` (`list`), `{}` (`dict`), `"s"`
    /// (`str`), `(a, b)` (`tuple`), a comprehension. Python only; elsewhere a
    /// literal is [`Value::Opaque`].
    Literal(String),
    /// Anything else, or nothing: a literal, an arithmetic expression, a
    /// declaration without an initialiser.
    Opaque,
}

impl PartialEq for Value {
    /// Two values are one when they are spelled the same; a call's position
    /// is where it was placed, not what it is.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Call { .. }, Value::Call { .. }) => same_call(self, other),
            (Value::Declaration, Value::Declaration)
            | (Value::Function, Value::Function)
            | (Value::Opaque, Value::Opaque) => true,
            (Value::Name(a), Value::Name(b))
            | (Value::Path(a), Value::Path(b))
            | (Value::Construction(a), Value::Construction(b))
            | (Value::Annotated(a), Value::Annotated(b))
            | (Value::Literal(a), Value::Literal(b)) => a == b,
            (
                Value::Import { module: m, name: n },
                Value::Import {
                    module: m2,
                    name: n2,
                },
            ) => m == m2 && n == n2,
            (Value::Member { of: a, name: n }, Value::Member { of: b, name: n2 }) => {
                a == b && n == n2
            }
            (Value::Element(a), Value::Element(b)) => a == b,
            _ => false,
        }
    }
}

/// Two calls are one when they call the same thing the same way.
fn same_call(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (
            Value::Call {
                called: a,
                keywords: k,
                ..
            },
            Value::Call {
                called: b,
                keywords: k2,
                ..
            },
        ) => a == b && k == k2,
        _ => false,
    }
}

impl Value {
    /// A call value by its spelling alone, for tests and comparisons.
    #[cfg(test)]
    pub(crate) fn call(called: &str) -> Self {
        Value::Call {
            called: called.to_string(),
            at: Pos::default(),
            keywords: false,
        }
    }
}

/// How a name came to be bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum BindingKind {
    Function,
    Class,
    Namespace,
    Parameter,
    Local,
    Import,
}

/// A name bound in a scope.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Binding {
    pub name: String,
    pub kind: BindingKind,
    pub scope: usize,
    /// Where the name is written in its declaration.
    pub at: Pos,
    pub value: Value,
    /// Whether the name is visible from the start of its scope rather than
    /// from `at`: a JavaScript `function` or `var`, a Rust item, an import.
    pub hoisted: bool,
    /// The innermost scope the declaration is WRITTEN in, which is `scope`
    /// unless the binding was hoisted out of a branch: a `var` inside an `if`
    /// belongs to the function and is assigned only on that branch.
    pub written_in: usize,
}

/// A later assignment to a name that is already bound.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Write {
    pub name: String,
    pub scope: usize,
    pub at: Pos,
    pub value: Value,
}

/// What happened to a bound object besides being read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum EffectKind {
    /// A property or element of it was assigned, deleted or updated.
    Mutated,
    /// It was handed to something that may mutate it: passed as an argument,
    /// copied into another name, returned, put in a literal.
    Escaped,
}

/// One such event on a name.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Effect {
    pub name: String,
    pub at: Pos,
    pub kind: EffectKind,
}

/// What a name holds at a position, by the rule in the module documentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Holds {
    /// Every path that reaches the position agrees.
    Known(Value),
    /// The paths disagree, or one of them is a loop or a closure.
    Unknown,
}

/// The index of a binding in [`FileSymbols::bindings`]: a binding's identity.
pub(crate) type BindingId = usize;

/// The entries of one list grouped by a key, as `(hash of the key, index)`
/// sorted: the entries of one key sit together, in the order of the list.
/// No key is stored — the entries carry it, and a lookup checks it against
/// what it asked for, since two keys may share a hash. A map of owned names
/// held a copy of every name and a vector for each, which on a file of
/// 40 functions was a third of the table.
#[derive(Clone, Debug, Default)]
struct ByKey(Vec<(u64, usize)>);

impl ByKey {
    /// The index of a list, from each entry's key hash in list order.
    fn of(keys: impl Iterator<Item = u64>) -> Self {
        let mut entries: Vec<(u64, usize)> = keys.enumerate().map(|(i, k)| (k, i)).collect();
        entries.sort_unstable();
        Self(entries)
    }

    /// The entries whose key hashes to `key`, in list order.
    fn get(&self, key: u64) -> impl Iterator<Item = usize> + '_ {
        let start = self.0.partition_point(|&(k, _)| k < key);
        self.0[start..]
            .iter()
            .take_while(move |&&(k, _)| k == key)
            .map(|&(_, i)| i)
    }
}

/// The hash a [`ByKey`] files a name under, in a scope or in none.
fn key_of(scope: Option<usize>, name: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    scope.hash(&mut hasher);
    name.hash(&mut hasher);
    hasher.finish()
}

/// The table itself. Scopes are in pre-order, so a scope's index is greater
/// than its parent's.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSymbols {
    pub scopes: Vec<Scope>,
    pub bindings: Vec<Binding>,
    pub writes: Vec<Write>,
    pub effects: Vec<Effect>,
    /// The bindings of each name in each scope, built once by [`Self::index`]:
    /// a lookup reads a handful of bindings, not every binding in the file. A
    /// file of 26 000 functions asked the table 50 000 times, and each ask
    /// read 100 000 bindings.
    #[serde(skip)]
    bindings_by_scope_name: ByKey,
    /// The writes to each name, by index into `writes`.
    #[serde(skip)]
    writes_by_name: ByKey,
    /// The effects on each name, by index into `effects`.
    #[serde(skip)]
    effects_by_name: ByKey,
    /// Every scope's index, in order of where the scope starts.
    #[serde(skip)]
    scopes_by_start: Vec<usize>,
    /// The digest of the table, worked out once: the parse cache keeps it
    /// beside the table, and the call answers kept between analyses are
    /// checked against it (see `reads`). Nothing changes a table once it is
    /// built, which is what lets it be kept.
    #[serde(skip)]
    digest: std::sync::OnceLock<u64>,
}

impl FileSymbols {
    /// The table's digest, worked out by `compute` the first time it is asked.
    pub(crate) fn digest_or(&self, compute: impl FnOnce() -> u64) -> u64 {
        *self.digest.get_or_init(compute)
    }

    /// Take `digest` as the table's, as the parse cache kept it.
    pub(crate) fn set_digest(&self, digest: u64) {
        let _ = self.digest.set(digest);
    }

    /// Whether the table was built at all: a language without a grammar here
    /// has no scopes, and every query then says nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.scopes.is_empty()
    }

    /// Build the indexes the queries read, once the scopes, bindings, writes
    /// and effects are all in.
    pub(crate) fn index(&mut self) {
        self.bindings_by_scope_name =
            ByKey::of(self.bindings.iter().map(|b| key_of(Some(b.scope), &b.name)));
        self.writes_by_name = ByKey::of(self.writes.iter().map(|w| key_of(None, &w.name)));
        self.effects_by_name = ByKey::of(self.effects.iter().map(|e| key_of(None, &e.name)));
        self.scopes_by_start = (0..self.scopes.len()).collect();
        self.scopes_by_start
            .sort_by_key(|&i| (self.scopes[i].start, i));
    }

    /// Give back the room the lists grew into.
    pub(crate) fn shrink_to_fit(&mut self) {
        self.scopes.shrink_to_fit();
        self.bindings.shrink_to_fit();
        self.writes.shrink_to_fit();
        self.effects.shrink_to_fit();
        self.scopes_by_start.shrink_to_fit();
    }

    /// The innermost scope that contains the position.
    pub(crate) fn scope_at(&self, at: Pos) -> Option<usize> {
        // Of the scopes that start at or before the position, the one that
        // starts LAST and still contains it is the innermost: an enclosed
        // scope starts after the scope enclosing it. Found from the right of
        // the start-ordered index, past the siblings that ended before.
        let upto = self
            .scopes_by_start
            .partition_point(|&i| self.scopes[i].start <= at);
        self.scopes_by_start[..upto]
            .iter()
            .rev()
            .copied()
            .find(|&i| at < self.scopes[i].end)
    }

    /// Whether `inner` is `outer` or written inside it.
    pub(crate) fn encloses(&self, outer: usize, inner: usize) -> bool {
        let mut at = Some(inner);
        while let Some(s) = at {
            if s == outer {
                return true;
            }
            at = self.scopes[s].parent;
        }
        false
    }

    /// The scope that binds names around a position: the function, class or
    /// module a name assigned there would belong to.
    pub(crate) fn function_scope_at(&self, at: Pos) -> Option<usize> {
        self.scope_at(at).map(|s| self.binding_scope(s))
    }

    /// The nearest scope at or above `scope` that binds names.
    fn binding_scope(&self, scope: usize) -> usize {
        let mut at = scope;
        while !self.scopes[at].binds {
            match self.scopes[at].parent {
                Some(p) => at = p,
                None => return at,
            }
        }
        at
    }

    /// The binding a name refers to at a position: the nearest one, looking
    /// from the scope around the position outward, that is visible there.
    pub(crate) fn lookup(&self, name: &str, at: Pos) -> Option<BindingId> {
        let start = self.binding_scope(self.scope_at(at)?);
        let mut scope = Some(start);
        while let Some(s) = scope {
            let hidden = s != start && !self.scopes[s].members_visible;
            if !hidden {
                if let Some(found) = self.visible_in(s, name, at) {
                    return Some(found);
                }
            }
            scope = self.scopes[s].parent.map(|p| self.binding_scope(p));
        }
        None
    }

    /// Whether any scope of the file binds or assigns `name`, wherever and
    /// whenever.
    pub(crate) fn binds_anywhere(&self, name: &str) -> bool {
        self.bindings.iter().any(|b| b.name == name) || self.writes.iter().any(|w| w.name == name)
    }

    /// [`Self::binds_anywhere`], less what a CLASS BODY binds where the
    /// position is not in that body itself.
    ///
    /// A Python method's body does not see its class's namespace: `def list`
    /// in a class binds `list` for the statements of the class body, and a
    /// method of that class calling `list(…)` still reaches the built-in.
    pub(crate) fn binds_where_seen_from(&self, name: &str, at: Pos) -> bool {
        let here = self.scope_at(at);
        let seen = |scope: usize| {
            self.scopes
                .get(scope)
                .is_none_or(|s| s.kind != ScopeKind::Class)
                || here == Some(scope)
        };
        self.bindings
            .iter()
            .any(|b| b.name == name && seen(b.scope))
            || self.writes.iter().any(|w| w.name == name && seen(w.scope))
    }

    /// Whether the module binds `name` once and nothing assigns it again: a
    /// function reading the name then sees that one value, once the module
    /// has run. A function's own binding of the name is its own, and does
    /// not count; a `global` declaration is not read here.
    pub(crate) fn binds_once_at_module_level(&self, name: &str) -> bool {
        let module = |scope: usize| self.scopes[self.binding_scope(scope)].parent.is_none();
        self.bindings
            .iter()
            .filter(|b| b.name == name && module(b.scope))
            .count()
            == 1
            && !self
                .writes
                .iter()
                .any(|w| w.name == name && module(w.scope))
    }

    /// Whether every binding of `name` in the file is an import, and nothing
    /// assigns it.
    pub(crate) fn only_imports_bind(&self, name: &str) -> bool {
        self.bindings
            .iter()
            .filter(|b| b.name == name)
            .all(|b| b.kind == BindingKind::Import)
            && !self.writes.iter().any(|w| w.name == name)
    }

    /// The binding under an id.
    pub(crate) fn binding(&self, id: BindingId) -> &Binding {
        &self.bindings[id]
    }

    /// The binding of `name` in exactly this scope that is visible at `at`:
    /// the latest one written before it, or a hoisted one.
    fn visible_in(&self, scope: usize, name: &str, at: Pos) -> Option<BindingId> {
        self.bindings_by_scope_name
            .get(key_of(Some(scope), name))
            .filter(|&i| {
                let b = &self.bindings[i];
                b.scope == scope && b.name == name && (b.hoisted || b.at <= at)
            })
            .max_by(|&a, &b| visibility_order(&self.bindings[a], &self.bindings[b], at))
    }

    /// What the name a binding introduces holds at a position.
    pub(crate) fn holds(&self, id: BindingId, at: Pos) -> Holds {
        match self.holds_where(id, at) {
            Some((_, value)) => Holds::Known(value),
            None => Holds::Unknown,
        }
    }

    /// The same, with WHERE the write that settles it is: the position the
    /// value's own expression was written at, which is where a call that
    /// filled the name was placed.
    pub(crate) fn holds_where(&self, id: BindingId, at: Pos) -> Option<(Pos, Value)> {
        let binding = &self.bindings[id];
        let use_scope = self.scope_at(at)?;
        let writes = self.writes_to(id);
        if self.a_loop_or_closure_may_rewrite(&writes, binding, at, use_scope) {
            return None;
        }
        let before: Vec<&(Pos, usize, &Value)> =
            writes.iter().filter(|(when, _, _)| *when <= at).collect();
        let dominating = before
            .iter()
            .filter(|(_, scope, _)| self.encloses(*scope, use_scope))
            .map(|(when, _, value)| (*when, *value))
            .max_by_key(|(when, _)| *when);
        // A complete alternation after it whose every arm settles the name
        // dominates too, from where it ends; with no write on the use's own
        // path, such an alternation is the only thing that can settle it.
        let settled = |after| self.settled_by_an_alternation(&before, after, at, use_scope);
        let (when, value, written) = match dominating {
            Some((when, value)) => settled(when).unwrap_or((when, value, when)),
            None => settled(self.scopes[binding.scope].start)?,
        };
        // Any other write after the dominating one, on a path the use may
        // not be on, proves nothing unless it agrees with it.
        let agree = before
            .iter()
            .filter(|(later, _, _)| *later > when)
            .all(|(_, _, other)| *other == value);
        agree.then(|| (written, value.clone()))
    }

    /// The latest complete alternation between `after` and `at` whose arms all
    /// end by writing the same value: `(where it ends, that value, where the
    /// last of those writes is)`.
    fn settled_by_an_alternation<'v>(
        &self,
        before: &[&(Pos, usize, &'v Value)],
        after: Pos,
        at: Pos,
        use_scope: usize,
    ) -> Option<(Pos, &'v Value, Pos)> {
        let mut groups: Vec<usize> = before
            .iter()
            .filter(|(when, _, _)| *when > after)
            .filter_map(|(_, scope, _)| self.arm_of(*scope))
            .filter_map(|(group, complete)| complete.then_some(group))
            .collect();
        groups.sort_unstable();
        groups.dedup();
        groups
            .into_iter()
            .filter_map(|group| self.settles(group, before, after, at, use_scope))
            .max_by_key(|(end, _, _)| *end)
    }

    /// The alternation a scope, or one of its ancestors below the use, is an
    /// arm of.
    fn arm_of(&self, scope: usize) -> Option<(usize, bool)> {
        let mut at = Some(scope);
        while let Some(s) = at {
            if let Some(arm) = self.scopes[s].arm {
                return Some(arm);
            }
            at = self.scopes[s].parent;
        }
        None
    }

    /// Whether every arm of an alternation lies between `after` and `at`,
    /// off the use's own path, and ends by writing one value.
    fn settles<'v>(
        &self,
        group: usize,
        before: &[&(Pos, usize, &'v Value)],
        after: Pos,
        at: Pos,
        use_scope: usize,
    ) -> Option<(Pos, &'v Value, Pos)> {
        let arms: Vec<usize> = (0..self.scopes.len())
            .filter(|i| self.scopes[*i].arm.map(|(g, _)| g) == Some(group))
            .collect();
        let mut settled: Option<&Value> = None;
        let mut end = after;
        let mut written = after;
        for arm in &arms {
            let scope = &self.scopes[*arm];
            if scope.start <= after || scope.end > at || self.encloses(*arm, use_scope) {
                return None;
            }
            // The arm's last write, which has to be directly in the arm —
            // one nested a further branch down settles nothing.
            let last = before
                .iter()
                .filter(|(_, s, _)| self.encloses(*arm, *s))
                .max_by_key(|(when, _, _)| *when)?;
            if last.1 != *arm || settled.is_some_and(|v| v != last.2) {
                return None;
            }
            settled = Some(last.2);
            end = end.max(scope.end);
            written = written.max(last.0);
        }
        settled.map(|v| (end, v, written))
    }

    /// Every write that reaches this binding, the declaration's own first:
    /// `(where, the scope it is in, the value)`.
    fn writes_to(&self, own: BindingId) -> Vec<(Pos, usize, &Value)> {
        let binding = &self.bindings[own];
        let mut all = vec![(binding.at, binding.written_in, &binding.value)];
        all.extend(
            self.writes_by_name
                .get(key_of(None, &binding.name))
                .map(|i| &self.writes[i])
                .filter(|w| w.name == binding.name && self.lookup(&w.name, w.at) == Some(own))
                .map(|w| (w.at, w.scope, &w.value)),
        );
        all
    }

    /// A write after the use inside a loop the use is in reaches the use on
    /// the next time round; a write inside a closure reaches it whenever the
    /// closure runs. Either makes the position's value unknowable here, unless
    /// every such write agrees with every other write there is.
    fn a_loop_or_closure_may_rewrite(
        &self,
        writes: &[(Pos, usize, &Value)],
        binding: &Binding,
        at: Pos,
        use_scope: usize,
    ) -> bool {
        let first = &binding.value;
        let disagreeing = writes.iter().filter(|(_, _, v)| *v != first);
        let mut reaches = disagreeing.filter(|(when, scope, _)| {
            (*when > at && self.repeating_scope_shared(*scope, use_scope))
                || self.in_a_closure_of(*scope, binding.scope)
        });
        reaches.next().is_some()
    }

    /// Whether some repeating scope encloses both scopes.
    fn repeating_scope_shared(&self, a: usize, b: usize) -> bool {
        let mut at = Some(a);
        while let Some(s) = at {
            if self.scopes[s].repeats && self.encloses(s, b) {
                return true;
            }
            at = self.scopes[s].parent;
        }
        false
    }

    /// Whether `scope` is inside a function that is itself inside `outer`:
    /// a write there is a closure's.
    fn in_a_closure_of(&self, scope: usize, outer: usize) -> bool {
        let mut at = Some(scope);
        while let Some(s) = at {
            if s == outer {
                return false;
            }
            if self.scopes[s].kind == ScopeKind::Function {
                return true;
            }
            at = self.scopes[s].parent;
        }
        false
    }

    /// Whether anything mutated the object a binding holds, or let it escape
    /// to something that could. Anywhere in the file: a conservative answer,
    /// and the one the import proofs need.
    pub(crate) fn disturbed(&self, own: BindingId) -> bool {
        self.disturbed_by(own).is_some()
    }

    /// The first thing that disturbed the object a binding holds, if any.
    pub(crate) fn disturbed_by(&self, own: BindingId) -> Option<EffectKind> {
        let binding = &self.bindings[own];
        self.effects_by_name
            .get(key_of(None, &binding.name))
            .map(|i| &self.effects[i])
            .find(|e| e.name == binding.name && self.lookup(&e.name, e.at) == Some(own))
            .map(|e| e.kind)
    }

    /// The binding a name refers to at a position, with what it holds there.
    #[cfg(test)]
    pub(crate) fn resolve(&self, name: &str, at: Pos) -> Option<(&Binding, Holds)> {
        let id = self.lookup(name, at)?;
        Some((&self.bindings[id], self.holds(id, at)))
    }
}

/// Which of two bindings of one name in one scope a position sees: the one
/// written latest before it; a hoisted one only when nothing was written
/// before.
fn visibility_order(a: &Binding, b: &Binding, at: Pos) -> Ordering {
    let rank = |x: &Binding| (x.at <= at, if x.at <= at { x.at } else { Pos::default() });
    rank(a).cmp(&rank(b))
}
