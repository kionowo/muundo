//! Dispatch, in the graph layer: from a method a type declares to each
//! override a type deriving from it writes, and from a class to the
//! constructor that builds it.
//!
//! A call edge names only what the source decides: `self.load_bytecode(…)`
//! in `BytecodeCache` names `BytecodeCache::load_bytecode`, and
//! `self.d.finish()` on `D: DiffHook` names `DiffHook::finish`. Which
//! override runs is the receiver's type, which the call site does not write.
//! Reachability, impact and a diff's revalidation still need to know that
//! the overrides may run there: this is that relation, derived from the
//! entities and the `extends` / `implements` dependencies of a report, and
//! never written into `call_edges`, fan-in, fan-out or the hotspots.
//!
//! A base is found by the name the source wrote for it. Written QUALIFIED —
//! `nodes.Expr`, `PhpParser.ParserAbstract`, `WriteBatch::Handler` — its
//! qualifier has to lead to the candidate, through the candidate's file path
//! or the scopes of its qualified name; `threading.Thread` leads to no
//! `Thread` of the tree, and no relation is drawn — unless the candidate is
//! in the deriving type's own file or one it imports, as a PHP namespace
//! that is no directory is. Written BARE, it is the
//! one type of the tree of that name other than the deriving type itself,
//! or — where several remain — the one in the deriving type's own file or a
//! file that file imports. Bases are kept in the order the source writes
//! them, the classes before the interfaces.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::models::{AnalysisReport, DependencyType, EntityKind};

/// One declaration, as the relation reads it.
pub(crate) struct Declared<'a> {
    /// Its qualified name.
    pub qualified_name: &'a str,
    /// Its short name.
    pub name: &'a str,
    /// The file it is declared in.
    pub file_path: &'a str,
    /// Whether it is a type something can extend or implement.
    pub is_type: bool,
    /// Whether its declaration says `static`: a method called with no
    /// instance, which builds none and overrides nothing.
    pub is_static: bool,
}

/// One `extends` or `implements`: the deriving type, as the dependency
/// writes it, and the base as the source wrote it.
pub(crate) struct Derives<'a> {
    /// The qualified name of the deriving type — a Rust `impl` written in
    /// another file than its struct is filed under that file.
    pub sub: &'a str,
    /// What the source wrote for its base.
    pub written: &'a str,
    /// An `extends`, rather than an `implements`.
    pub extends: bool,
}

/// Declared method → every override of it in a type deriving from its own,
/// however deep, sorted.
pub(crate) type Dispatch = BTreeMap<String, Vec<String>>;

/// What the relation derives.
#[derive(Debug, Clone, Default)]
pub(crate) struct Relations {
    /// Declared method → its overrides.
    pub overrides: Dispatch,
    /// A class writing no constructor → the one it inherits: the first base,
    /// left to right and depth first, that writes one.
    pub constructors: BTreeMap<String, String>,
}

/// The names a constructor is declared under, beside the class's own name.
const CONSTRUCTORS: &[&str] = &["__construct", "__init__", "constructor"];

/// The constructor names that are inherited where a class writes none.
const INHERITED_CONSTRUCTORS: &[&str] = &["__construct", "__init__"];

/// Whether a declaration of this kind is a type something derives from.
pub(crate) fn a_base_kind(kind: &EntityKind) -> bool {
    matches!(
        kind,
        EntityKind::Class
            | EntityKind::Interface
            | EntityKind::Struct
            | EntityKind::Trait
            | EntityKind::Enum
    )
}

/// The base as written, without generic arguments or a leading `\`, cut
/// into its qualifier and its last segment: `nodes.Expr` is `(["nodes"],
/// "Expr")`, `ast::Visitor<'a>` `(["ast"], "Visitor")`, `Base[T]` `([],
/// "Base")`.
fn the_name_written(written: &str) -> (Vec<&str>, &str) {
    let bare = written
        .split(['<', '(', '['])
        .next()
        .unwrap_or(written)
        .trim()
        .trim_start_matches('\\');
    let mut parts: Vec<&str> = bare
        .split([':', '.', '\\'])
        .filter(|p| !p.is_empty())
        .collect();
    let leaf = parts.pop().unwrap_or(bare);
    parts.retain(|p| !matches!(*p, "crate" | "self" | "super"));
    (parts, leaf)
}

/// Whether every segment of a qualifier is a directory, the file's stem or
/// a scope of the candidate's qualified name.
fn the_qualifier_leads_to(qualifier: &[&str], candidate: &Declared<'_>) -> bool {
    let file = candidate.file_path;
    let stem = file.rsplit('/').next().unwrap_or(file);
    let stem = stem.split('.').next().unwrap_or(stem);
    let scopes: Vec<&str> = candidate.qualified_name.split("::").skip(1).collect();
    qualifier.iter().all(|part| {
        file.split('/').any(|piece| piece == *part) || stem == *part || scopes.contains(part)
    })
}

/// The relation, from what a report or an index holds.
pub(crate) fn derive<'a>(
    declared: &[Declared<'a>],
    derives: &[Derives<'a>],
    imports: &HashSet<(&'a str, &'a str)>,
) -> Relations {
    let bases = the_bases(declared, derives, imports);
    if bases.is_empty() {
        return Relations::default();
    }
    let by_name: HashMap<&str, &Declared<'a>> =
        declared.iter().map(|d| (d.qualified_name, d)).collect();
    let mut subs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (sub, each) in &bases {
        for base in each {
            subs.entry(base).or_default().push(sub);
        }
    }
    Relations {
        overrides: the_overrides(declared, &subs, &by_name),
        constructors: constructors_inherited(&bases, &by_name),
    }
}

/// Declared method → its overrides. A constructor and a `static` method are
/// no method an instance dispatches: `Base::create()` runs `Base`'s, and
/// reaching `AbstractHandler::__construct` reaches no sibling's.
fn the_overrides(
    declared: &[Declared<'_>],
    subs: &BTreeMap<&str, Vec<&str>>,
    by_name: &HashMap<&str, &Declared<'_>>,
) -> Dispatch {
    let mut members: BTreeMap<&str, Vec<&Declared<'_>>> = BTreeMap::new();
    for d in declared.iter().filter(|d| !d.is_type) {
        if let Some((owner, _)) = d.qualified_name.rsplit_once("::") {
            members.entry(owner).or_default().push(d);
        }
    }
    let dispatched = |method: &Declared<'_>, owner: &str| {
        let leaf = owner.rsplit("::").next().unwrap_or(owner);
        !method.is_static && !CONSTRUCTORS.contains(&method.name) && method.name != leaf
    };
    let mut found = Dispatch::new();
    for base in subs.keys() {
        let below = every_type_below(base, subs);
        for method in members.get(base).into_iter().flatten() {
            if !dispatched(method, base) {
                continue;
            }
            let mut each: Vec<String> = below
                .iter()
                .map(|sub| format!("{sub}::{}", method.name))
                .filter(|qn| by_name.get(qn.as_str()).is_some_and(|m| !m.is_static))
                .collect();
            if each.is_empty() {
                continue;
            }
            each.sort();
            each.dedup();
            found.insert(method.qualified_name.to_string(), each);
        }
    }
    found
}

/// The constructor a construction runs where the class writes none: `new
/// Php8(…)` runs `ParserAbstract::__construct`, which PHP-Parser's `Php8`
/// inherits. Python's `class C(A, B)` with no `__init__` runs `A`'s: the
/// bases are read left to right, depth first, the classes before the
/// interfaces — the order the method resolution starts with.
fn constructors_inherited(
    bases: &BTreeMap<&str, Vec<&str>>,
    by_name: &HashMap<&str, &Declared<'_>>,
) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for sub in bases.keys() {
        let own = INHERITED_CONSTRUCTORS
            .iter()
            .any(|name| by_name.contains_key(format!("{sub}::{name}").as_str()));
        if own {
            continue;
        }
        if let Some(inherited) = the_first_constructor_above(sub, bases, by_name) {
            found.insert(sub.to_string(), inherited);
        }
    }
    found
}

/// Left to right, depth first, the first constructor a base writes.
fn the_first_constructor_above(
    sub: &str,
    bases: &BTreeMap<&str, Vec<&str>>,
    by_name: &HashMap<&str, &Declared<'_>>,
) -> Option<String> {
    let mut stack: Vec<&str> = bases
        .get(sub)
        .into_iter()
        .flatten()
        .rev()
        .copied()
        .collect();
    let mut seen: HashSet<&str> = HashSet::from([sub]);
    while let Some(base) = stack.pop() {
        if !seen.insert(base) || seen.len() > 64 {
            continue;
        }
        let written = INHERITED_CONSTRUCTORS
            .iter()
            .map(|name| format!("{base}::{name}"))
            .find(|qn| by_name.contains_key(qn.as_str()));
        if written.is_some() {
            return written;
        }
        stack.extend(bases.get(base).into_iter().flatten().rev().copied());
    }
    None
}

/// Deriving type → its bases, in the order the source writes them, the
/// `extends` before the `implements`.
fn the_bases<'a>(
    declared: &[Declared<'a>],
    derives: &[Derives<'a>],
    imports: &HashSet<(&'a str, &'a str)>,
) -> BTreeMap<&'a str, Vec<&'a str>> {
    let mut types_named: HashMap<&str, Vec<&Declared<'a>>> = HashMap::new();
    for d in declared.iter().filter(|d| d.is_type) {
        types_named.entry(d.name).or_default().push(d);
    }
    let mut written: BTreeMap<&'a str, Vec<(bool, &'a str)>> = BTreeMap::new();
    for one in derives {
        if let Some(base) = the_base(one, &types_named, imports) {
            written
                .entry(one.sub)
                .or_default()
                .push((!one.extends, base));
        }
    }
    written
        .into_iter()
        .map(|(sub, mut each)| {
            // Stable: the source's order within each kind.
            each.sort_by_key(|(implements, _)| *implements);
            let mut bases: Vec<&str> = Vec::new();
            for (_, base) in each {
                if !bases.contains(&base) {
                    bases.push(base);
                }
            }
            (sub, bases)
        })
        .collect()
}

/// The type of the tree one `extends` or `implements` names, by the rule of
/// the module's documentation.
fn the_base<'a>(
    one: &Derives<'a>,
    types_named: &HashMap<&str, Vec<&Declared<'a>>>,
    imports: &HashSet<(&'a str, &'a str)>,
) -> Option<&'a str> {
    let (qualifier, leaf) = the_name_written(one.written);
    let candidates: Vec<&&Declared<'a>> = types_named
        .get(leaf)
        .into_iter()
        .flatten()
        .filter(|d| d.qualified_name != one.sub)
        .collect();
    let sub_file = one.sub.split("::").next().unwrap_or(one.sub);
    let near: Vec<&&Declared<'a>> = candidates
        .iter()
        .copied()
        .filter(|b| b.file_path == sub_file || imports.contains(&(sub_file, b.file_path)))
        .collect();
    let sole = |found: &[&&Declared<'a>]| match found {
        [only] => Some(only.qualified_name),
        _ => None,
    };
    if qualifier.is_empty() {
        return sole(&candidates).or_else(|| sole(&near));
    }
    // A PHP namespace need not be a directory: the candidate the deriving
    // file declares or imports is the one its qualifier names as well.
    let led_to: Vec<&&Declared<'a>> = candidates
        .iter()
        .copied()
        .filter(|d| the_qualifier_leads_to(&qualifier, d))
        .collect();
    sole(&led_to).or_else(|| sole(&near))
}

/// Every type deriving from `base`, however deep, in the order the bases
/// were written; a cycle is walked once.
fn every_type_below<'a>(base: &str, subs: &BTreeMap<&'a str, Vec<&'a str>>) -> Vec<&'a str> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: std::collections::VecDeque<&str> =
        subs.get(base).into_iter().flatten().copied().collect();
    let mut below = Vec::new();
    while let Some(sub) = queue.pop_front() {
        if sub == base || !seen.insert(sub) {
            continue;
        }
        below.push(sub);
        queue.extend(subs.get(sub).into_iter().flatten().copied());
    }
    below
}

/// The overrides of a whole report, and what its closed holders hand back
/// (`crate::closed_holder`): a diff's revalidation walks both back up, so a
/// change to a closure of PHP-Parser's `$reduceCallbacks` reaches the
/// callers of `ParserAbstract::doParse`, which runs it.
pub(crate) fn of_report(report: &AnalysisReport) -> Dispatch {
    let mut followed = of_parts(&report.entities, &report.dependencies).overrides;
    with_the_closed_holders(
        &mut followed,
        crate::closed_holder::recorded(&report.entities),
    );
    followed
}

/// A relation, with each closed holder's site reaching the closures it may
/// run, as an override reaches its implementations.
pub(crate) fn with_the_closed_holders(followed: &mut Dispatch, held: crate::closed_holder::Held) {
    for (site, members) in held {
        let each = followed.entry(site).or_default();
        each.extend(members);
        each.sort();
        each.dedup();
    }
}

/// What reachability follows besides the call edges: the overrides, the
/// inherited constructors, and [`instances_built`]. Impact and a diff's
/// revalidation read the overrides and the closed holders only — a changed
/// constructor is not a change to every method.
pub(crate) fn for_reachability(
    entities: &[crate::models::Entity],
    dependencies: &[crate::models::Dependency],
) -> Dispatch {
    let relations = of_parts(entities, dependencies);
    let declared = declared_of(entities);
    let built = instances_built(&declared, &relations.constructors);
    let mut followed = relations.overrides;
    for (class, constructor) in own_constructors(&declared) {
        followed.entry(class).or_default().push(constructor);
    }
    for (class, constructor) in relations.constructors {
        followed.entry(class).or_default().push(constructor);
    }
    for (method, constructor) in built {
        followed.entry(method).or_default().extend(constructor);
    }
    followed
}

/// A class → the constructor it writes itself: `new Base()` resolved to the
/// class `Base` runs `Base::__construct`.
fn own_constructors(declared: &[Declared<'_>]) -> BTreeMap<String, String> {
    let exists: HashSet<&str> = declared.iter().map(|d| d.qualified_name).collect();
    declared
        .iter()
        .filter(|d| d.is_type)
        .filter_map(|class| {
            let own = CONSTRUCTORS
                .iter()
                .chain(std::iter::once(&class.name))
                .map(|name| format!("{}::{name}", class.qualified_name))
                .find(|qn| exists.contains(qn.as_str()))?;
            Some((class.qualified_name.to_string(), own))
        })
        .collect()
}

/// The declarations of a report's entities, as the relation reads them.
fn declared_of(entities: &[crate::models::Entity]) -> Vec<Declared<'_>> {
    entities
        .iter()
        .map(|e| Declared {
            qualified_name: &e.qualified_name,
            name: &e.name,
            file_path: &e.file_path,
            is_type: a_base_kind(&e.entity_type),
            is_static: e.source_snippet.as_deref().is_some_and(declared_static),
        })
        .collect()
}

/// Whether a declaration's head — up to its parameters — says `static`.
pub(crate) fn declared_static(snippet: &str) -> bool {
    let head = snippet.split('(').next().unwrap_or(snippet);
    head.split_whitespace().any(|word| word == "static")
}

/// The relations for a report's entities and dependencies.
pub(crate) fn of_parts(
    entities: &[crate::models::Entity],
    dependencies: &[crate::models::Dependency],
) -> Relations {
    let declared = declared_of(entities);
    let derives: Vec<Derives<'_>> = dependencies
        .iter()
        .filter(|d| {
            matches!(
                d.dep_type,
                DependencyType::Extends | DependencyType::Implements
            )
        })
        .map(|d| Derives {
            sub: &d.source,
            written: &d.target,
            extends: d.dep_type == DependencyType::Extends,
        })
        .collect();
    let imports: HashSet<(&str, &str)> = dependencies
        .iter()
        .filter(|d| d.dep_type == DependencyType::Imports)
        .filter_map(|d| Some((d.source.as_str(), d.resolved_target.as_deref()?)))
        .collect();
    derive(&declared, &derives, &imports)
}

/// An instance method reached means an instance was BUILT: the method → its
/// class's constructor, its own or the one it inherits (`constructors`).
/// PHP-Parser's `ParserAbstract::parse` is reached and its `__construct` is
/// not — `new Php8(…)` is written in a factory nothing reaches — yet the
/// constructor ran, and its `initReduceCallbacks` with it. A `static` method
/// builds nothing; a constructor is its own.
pub(crate) fn instances_built(
    declared: &[Declared<'_>],
    constructors: &BTreeMap<String, String>,
) -> Dispatch {
    let exists: HashSet<&str> = declared.iter().map(|d| d.qualified_name).collect();
    let types: HashSet<&str> = declared
        .iter()
        .filter(|d| d.is_type)
        .map(|d| d.qualified_name)
        .collect();
    let mut found = Dispatch::new();
    for method in declared.iter().filter(|d| !d.is_type && !d.is_static) {
        let Some((class, _)) = method.qualified_name.rsplit_once("::") else {
            continue;
        };
        let leaf = class.rsplit("::").next().unwrap_or(class);
        if !types.contains(class) || CONSTRUCTORS.contains(&method.name) || method.name == leaf {
            continue;
        }
        let own = CONSTRUCTORS
            .iter()
            .chain(std::iter::once(&leaf))
            .map(|name| format!("{class}::{name}"))
            .find(|qn| exists.contains(qn.as_str()));
        if let Some(built) = own.or_else(|| constructors.get(class).cloned()) {
            found.insert(method.qualified_name.to_string(), vec![built]);
        }
    }
    found
}

/// Implementation → the declared methods it implements: the relation read
/// the other way, for a walk up the callers.
pub(crate) fn implemented(dispatch: &Dispatch) -> BTreeMap<&str, Vec<&str>> {
    let mut up: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (declared, each) in dispatch {
        for implementation in each {
            up.entry(implementation.as_str())
                .or_default()
                .push(declared.as_str());
        }
    }
    up
}
