//! "Defines", in the graph layer: from a function or a method to each
//! function or method declared inside it.
//!
//! `A::outer` holds the anonymous `Runnable` whose `run` is `A::outer::run`;
//! nothing calls `run` by name, and a call edge to it would be one no source
//! writes. Reaching `outer` still makes `run` reachable, and a change to `run`
//! still reaches whoever calls `outer`: this is that relation, derived from
//! the entities alone, read by reachability (down), and by impact and a
//! diff's revalidation (up), never written into `call_edges`, the fans or the
//! hotspots. A class defines none of its methods — they are reached by the
//! calls that name them — so what a class reaches does not move.

use std::collections::{BTreeMap, HashMap};

use crate::caller_scope;
use crate::models::{Entity, EntityKind};

/// One declaration, as the relation reads it.
pub(crate) struct Declared<'e> {
    /// Its qualified name.
    pub qualified_name: &'e str,
    /// Its kind.
    pub kind: &'e EntityKind,
    /// The file it is declared in.
    pub file_path: &'e str,
    /// The lines it spans.
    pub lines: (u32, u32),
}

/// The declarations of a report, as the relation reads them.
pub(crate) fn of_entities(entities: &[Entity]) -> Vec<Declared<'_>> {
    entities
        .iter()
        .map(|e| Declared {
            qualified_name: &e.qualified_name,
            kind: &e.entity_type,
            file_path: &e.file_path,
            lines: (e.line_number, e.end_line.unwrap_or(e.line_number)),
        })
        .collect()
}

/// Whether a declaration of this kind defines or is defined.
fn a_callable(kind: &EntityKind) -> bool {
    matches!(kind, EntityKind::Function | EntityKind::Method)
}

/// Child → the function or method that defines it, every function and method
/// of the tree that has one. One lookup per scope around each, so linear in
/// the entities for any nesting a source writes.
///
/// AN ANONYMOUS ENTITY NAMED AT ITS FILE'S TOP is defined by the function
/// its lines are inside: express's `test/express.raw.js::<route_handler#2>`
/// is written in `createApp`, and its name says nothing of it.
pub(crate) fn definers<'e>(entities: &[Declared<'e>]) -> BTreeMap<&'e str, &'e str> {
    let kinds: HashMap<&str, EntityKind> =
        caller_scope::kinds_by_name(entities.iter().map(|d| (d.qualified_name, d.kind)));
    let kind_of = |qn: &str| kinds.get(qn).cloned();
    let mut by_file: HashMap<&str, Vec<&Declared<'e>>> = HashMap::new();
    for d in entities.iter().filter(|d| a_callable(d.kind)) {
        by_file.entry(d.file_path).or_default().push(d);
    }
    entities
        .iter()
        .filter(|d| a_callable(d.kind))
        .filter_map(|d| {
            let named = caller_scope::definer(d.qualified_name, kind_of);
            let parent = named.or_else(|| the_function_around(d, &by_file))?;
            Some((d.qualified_name, parent))
        })
        .collect()
}

/// The innermost function of its file whose lines hold an anonymous one
/// named at the top of the file.
fn the_function_around<'e>(
    d: &Declared<'e>,
    by_file: &HashMap<&str, Vec<&Declared<'e>>>,
) -> Option<&'e str> {
    let leaf = d
        .qualified_name
        .rsplit("::")
        .next()
        .unwrap_or(d.qualified_name);
    let at_the_top = d.qualified_name.matches("::").count() == 1;
    if !crate::synthetic::is_anonymous_name(leaf) || !at_the_top {
        return None;
    }
    by_file
        .get(d.file_path)?
        .iter()
        .filter(|f| f.qualified_name != d.qualified_name)
        .filter(|f| f.lines.0 <= d.lines.0 && d.lines.1 <= f.lines.1 && f.lines != d.lines)
        .min_by_key(|f| f.lines.1 - f.lines.0)
        .map(|f| f.qualified_name)
}

/// Every function a declaration is inside, innermost first: its definer,
/// the definer's, and so on up the chain.
pub(crate) fn ancestors<'d, 'e>(
    definers: &'d BTreeMap<&'e str, &'e str>,
    qualified: &str,
) -> impl Iterator<Item = &'e str> + 'd {
    let mut at = definers.get(qualified).copied();
    std::iter::from_fn(move || {
        let here = at?;
        at = definers.get(here).copied();
        Some(here)
    })
}

/// Parent → the functions and methods it defines, sorted.
pub(crate) fn defined_by<'e>(
    definers: &BTreeMap<&'e str, &'e str>,
) -> BTreeMap<&'e str, Vec<&'e str>> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (child, parent) in definers {
        children.entry(parent).or_default().push(child);
    }
    children
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared<'e>(qn: &'e str, kind: &'e EntityKind, lines: (u32, u32)) -> Declared<'e> {
        Declared {
            qualified_name: qn,
            kind,
            file_path: qn.split("::").next().unwrap(),
            lines,
        }
    }

    /// A function defines what is declared inside it, through an object
    /// literal too; a class defines none of its methods; a route callback
    /// named at the top of its file is defined by the function holding it;
    /// and the chain climbs to the outermost.
    #[test]
    fn a_function_defines_what_is_declared_inside_it_and_a_class_nothing() {
        use EntityKind::{Class, Function, Method};
        let entities = [
            declared("A.java::A", &Class, (1, 20)),
            declared("A.java::A::outer", &Method, (2, 10)),
            declared("A.java::A::outer::run", &Method, (4, 6)),
            declared("ky.js::outer", &Function, (1, 9)),
            declared("ky.js::outer::k", &Method, (3, 7)),
            declared("ky.js::outer::k::inner", &Function, (4, 4)),
            declared("ky.js::outer::obj::j", &Method, (8, 8)),
            declared("app.js::createApp", &Function, (1, 9)),
            declared("app.js::<route_handler#1>", &Function, (3, 5)),
        ];
        let up = definers(&entities);
        assert_eq!(
            up.iter().map(|(c, p)| (*c, *p)).collect::<Vec<_>>(),
            vec![
                ("A.java::A::outer::run", "A.java::A::outer"),
                ("app.js::<route_handler#1>", "app.js::createApp"),
                ("ky.js::outer::k", "ky.js::outer"),
                ("ky.js::outer::k::inner", "ky.js::outer::k"),
                ("ky.js::outer::obj::j", "ky.js::outer"),
            ]
        );
        assert_eq!(
            ancestors(&up, "ky.js::outer::k::inner").collect::<Vec<_>>(),
            vec!["ky.js::outer::k", "ky.js::outer"]
        );
        let down = defined_by(&up);
        assert_eq!(
            down["ky.js::outer"],
            vec!["ky.js::outer::k", "ky.js::outer::obj::j"]
        );
        assert!(!down.contains_key("A.java::A"));
    }
}
