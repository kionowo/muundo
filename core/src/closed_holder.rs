//! A closed holder, in the graph layer: from the function calling a closure
//! a holder hands back to each closure the holder may hold.
//!
//! PHP-Parser's `ParserAbstract::doParse` runs a grammar rule's reduction
//! as `$callback($this, $stackPos)`, after `$reduceCallbacks =
//! $this->reduceCallbacks;` and `$callback = $reduceCallbacks[$rule];`.
//! Which closure runs is the rule, which the source does not decide, and no
//! call edge names one: the edge stays what it is. But every write of
//! `reduceCallbacks` is `$this->reduceCallbacks = [0 => static function
//! ($self, $stackPos) {…}, …]` in `Php7::initReduceCallbacks` and
//! `Php8::initReduceCallbacks`: whichever runs is one of those closures, and
//! reaching `doParse` reaches them all — and `Node\Expr\Variable::__construct`
//! that one of them builds.
//!
//! THE WORLD IS CLOSED ON THE HOLDER'S WRITERS: every write of the property
//! is in the analysed tree, and each one is an array literal of closures the
//! tree declares. That is a new assumption, not the one typing `$self`
//! (`crate::php_closures`), which reads the site's arguments. A holder is
//! refused, and nothing is drawn, where any write of it is something else —
//! `array_merge(…)`, a parameter, an element, a reference, `unset`, a string
//! or an array callable, `$this->m(...)` — where it is written through
//! another object than `$this`, in a trait, or under a computed name, or
//! from a closure, which `Closure::bind` or `bindTo` may give any `$this`;
//! and where the locals between the property and the call are written by
//! anything but their one assignment. The writers kept are the classes of
//! the site's hierarchy: a `Php7` and a `Php8` are both `ParserAbstract`s,
//! and a class beside them writing a property of that name holds its own.
//!
//! The relation is followed by reachability, impact and a diff's
//! revalidation; it is never written into `call_edges`, the fans or the
//! hotspots. The report keeps it as the site's `metadata.closed_holder`,
//! the closures it may run: impact and a diff read a snapshot, never the
//! parse.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::models::Entity;
use crate::parser::php::{ElementCall, HolderWrite};
use crate::parser::{Language, ParsedFile};
use crate::php_closures::is_or_extends;

/// The function calling what a closed holder hands back → every closure
/// the holder may hold, sorted.
pub(crate) type Held = BTreeMap<String, Vec<String>>;

/// The metadata key a closed holder's site carries: the closures it may run.
pub(crate) const KEY: &str = "closed_holder";

/// Each site, marked with the closures it may run.
///
/// A SNAPSHOT KEEPS THE REPORT, NOT THE PARSE: the facts this relation is
/// derived from are gone by the time `impact` or a diff asks, and a change
/// to a closure of PHP-Parser's `$reduceCallbacks` reached nobody through
/// `ParserAbstract::doParse`, which runs it. The report keeps it on
/// `doParse`.
pub(crate) fn mark_the_sites(entities: &mut [Entity], held: &Held) {
    for entity in entities.iter_mut() {
        if let Some(members) = held.get(&entity.qualified_name) {
            entity
                .metadata
                .insert(KEY.to_string(), serde_json::json!(members));
        }
    }
}

/// The relation as a report records it: see [`mark_the_sites`].
pub(crate) fn recorded(entities: &[Entity]) -> Held {
    let mut held = Held::new();
    for entity in entities {
        let Some(members) = entity.metadata.get(KEY).and_then(|m| m.as_array()) else {
            continue;
        };
        held.entry(entity.qualified_name.clone())
            .or_default()
            .extend(
                members
                    .iter()
                    .filter_map(|m| m.as_str().map(str::to_string)),
            );
    }
    held
}

/// The closures each closed holder's call sites may run.
pub(crate) fn members_called(
    files: &[ParsedFile],
    hierarchy: &HashMap<String, Vec<String>>,
) -> Held {
    let php = || files.iter().filter(|pf| pf.language == Language::Php);
    let writes: Vec<&HolderWrite> = php()
        .flat_map(|pf| pf.facts.php_holder_writes.iter())
        .collect();
    let declared: Vec<&(String, String, bool)> = php()
        .flat_map(|pf| pf.facts.php_declared_properties.iter())
        .collect();
    let mut held = Held::new();
    for call in php()
        .flat_map(|pf| pf.facts.php_element_calls.iter())
        .filter(|call| call.closed && !call.caller.is_empty())
    {
        if let Some(members) = what_the_holder_holds(call, &writes, &declared, hierarchy) {
            held.entry(call.caller.clone()).or_default().extend(members);
        }
    }
    for members in held.values_mut() {
        members.sort();
        members.dedup();
    }
    held
}

/// The closures the property a site reads may hold, where every write of
/// it the site's hierarchy makes is a literal of closures and none is made
/// through another object; `None` otherwise.
///
/// A PROPERTY DECLARED `private` OR `protected` in the site's hierarchy is
/// written only from the hierarchy of the class DECLARING it: PHP-Parser's
/// `NodeTraverser` writes `$node->$name = …`, a computed name on another
/// object, and cannot write `ParserAbstract`'s `protected array
/// $reduceCallbacks` — but a `Two extends Base` beside the site's `One`
/// can write `$one->callbacks` when `Base` declares it. A related class
/// redeclaring it `public` opens it to every class. A write from a closure,
/// which `bindTo` may give that scope, or from a trait, is still one that
/// may.
fn what_the_holder_holds(
    call: &ElementCall,
    writes: &[&HolderWrite],
    declared: &[&(String, String, bool)],
    hierarchy: &HashMap<String, Vec<String>>,
) -> Option<BTreeSet<String>> {
    let related = |class: &str| related(class, &call.class, hierarchy);
    let declaring = declaring_classes(call, declared, hierarchy);
    let mut members = BTreeSet::new();
    for write in writes {
        if !may_write_the_holder(write, &call.property, &declaring, hierarchy) {
            continue;
        }
        match (write.class.as_deref(), &write.members) {
            (None, _) => return None,
            (Some(class), _) if !related(class) => {}
            (Some(_), None) => return None,
            (Some(_), Some(closures)) => members.extend(closures.iter().cloned()),
        }
    }
    (!members.is_empty()).then_some(members)
}

/// Whether one class is the other or below it, either way.
fn related(a: &str, b: &str, hierarchy: &HashMap<String, Vec<String>>) -> bool {
    is_or_extends(a, b, hierarchy, 0) || is_or_extends(b, a, hierarchy, 0)
}

/// The classes of the site's hierarchy declaring its property `private` or
/// `protected`; none where one of them declares it `public`, or none does.
fn declaring_classes<'d>(
    call: &ElementCall,
    declared: &[&'d (String, String, bool)],
    hierarchy: &HashMap<String, Vec<String>>,
) -> Vec<&'d str> {
    let of_it: Vec<&(String, String, bool)> = declared
        .iter()
        .copied()
        .filter(|(class, property, _)| {
            *property == call.property && related(class, &call.class, hierarchy)
        })
        .collect();
    if of_it.iter().any(|(_, _, hidden)| !hidden) {
        return Vec::new();
    }
    of_it
        .into_iter()
        .map(|(class, _, _)| class.as_str())
        .collect()
}

/// Whether a write may be one of the holder's: of its name or of a computed
/// one, and, for a hidden property, written in the hierarchy of a class
/// declaring it, or where the scope is not known.
fn may_write_the_holder(
    write: &HolderWrite,
    property: &str,
    declaring: &[&str],
    hierarchy: &HashMap<String, Vec<String>>,
) -> bool {
    let named = write.property.as_deref().is_none_or(|p| p == property);
    let from_where_it_may = declaring.is_empty()
        || write
            .written_in
            .as_deref()
            .is_none_or(|w| declaring.iter().any(|d| related(w, d, hierarchy)));
    named && from_where_it_may
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(class: Option<&str>, property: Option<&str>, members: Option<&[&str]>) -> HolderWrite {
        HolderWrite {
            class: class.map(str::to_string),
            property: property.map(str::to_string),
            written_in: class.map(str::to_string),
            members: members.map(|m| m.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn site() -> ElementCall {
        ElementCall {
            class: "ParserAbstract".to_string(),
            property: "reduceCallbacks".to_string(),
            arguments: Vec::new(),
            caller: "P.php::ParserAbstract::doParse".to_string(),
            closed: true,
        }
    }

    /// PHP-Parser's shape: two parsers below the site's class write the
    /// holder with literals, a class beside them writes its own; one write
    /// of another kind, or through another object, refuses the holder.
    #[test]
    fn a_holder_is_closed_only_where_every_write_is_a_literal_of_closures() {
        let hierarchy: HashMap<String, Vec<String>> = [
            (
                "Php7".to_string(),
                vec!["PhpParser.ParserAbstract".to_string()],
            ),
            (
                "Php8".to_string(),
                vec!["PhpParser.ParserAbstract".to_string()],
            ),
        ]
        .into_iter()
        .collect();
        let php7 = write(
            Some("Php7"),
            Some("reduceCallbacks"),
            Some(&["a::<closure#1>"]),
        );
        let php8 = write(
            Some("Php8"),
            Some("reduceCallbacks"),
            Some(&["b::<closure#1>"]),
        );
        let beside = write(Some("Lexer"), Some("reduceCallbacks"), None);
        let held = what_the_holder_holds(&site(), &[&php7, &php8, &beside], &[], &hierarchy);
        assert_eq!(
            held.map(|m| m.into_iter().collect::<Vec<_>>()),
            Some(vec![
                "a::<closure#1>".to_string(),
                "b::<closure#1>".to_string()
            ])
        );
        let merged = write(Some("Php8"), Some("reduceCallbacks"), None);
        let open = |w: &HolderWrite, hidden: &[&(String, String, bool)]| {
            what_the_holder_holds(&site(), &[&php7, w], hidden, &hierarchy).is_none()
        };
        assert!(open(&merged, &[]));
        let elsewhere = write(None, Some("reduceCallbacks"), None);
        assert!(open(&elsewhere, &[]));
        let computed = write(Some("Php7"), None, None);
        assert!(open(&computed, &[]));
        // `$node->$name = …` in `NodeTraverser`: open for a public holder,
        // not for a protected one; from a closure, open for both.
        let traverser = HolderWrite {
            class: None,
            property: None,
            written_in: Some("NodeTraverser".to_string()),
            members: None,
        };
        let protected = (
            "ParserAbstract".to_string(),
            "reduceCallbacks".to_string(),
            true,
        );
        assert!(open(&traverser, &[]));
        assert!(!open(&traverser, &[&protected]));
        // Redeclared `public` by a class of the hierarchy: open again.
        let widened = ("Php8".to_string(), "reduceCallbacks".to_string(), false);
        assert!(open(&traverser, &[&protected, &widened]));
        let bound = HolderWrite {
            written_in: None,
            ..traverser
        };
        assert!(open(&bound, &[&protected]));
    }
}
