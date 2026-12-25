//! PHP closures kept in an array, typed by the one site that calls them.
//!
//! PHP-Parser's generated `Php8` keeps a closure per grammar rule,
//! `$this->reduceCallbacks = [1 => static function ($self, $stackPos) { … }]`,
//! and `$self` is written with no type: 450 calls on it, `$self->getAttributes(…)`
//! and the like, were left unplaced. The one site calling those closures,
//! `$callback($this, $stackPos)` in `ParserAbstract::doParse`, passes
//! `$this`: `$self` is a `ParserAbstract`. Before the calls are resolved, a
//! closure's parameter is typed by what that site passes — where exactly one
//! site calls an element of an array held under that property's name, the
//! class keeping the closures is the calling one or below it, and the
//! argument is `$this`.

use std::collections::HashMap;

use crate::parser::php::{ElementCall, KeptClosure};
use crate::parser::{Language, ParsedFile};

/// Give each kept closure's parameters the classes its one caller passes.
pub(crate) fn type_what_the_one_caller_passes(
    files: &mut [ParsedFile],
    hierarchy: &HashMap<String, Vec<String>>,
) {
    let mut calls: HashMap<String, Vec<ElementCall>> = HashMap::new();
    for pf in files.iter().filter(|pf| pf.language == Language::Php) {
        for call in &pf.facts.php_element_calls {
            calls
                .entry(call.property.clone())
                .or_default()
                .push(call.clone());
        }
    }
    if calls.is_empty() {
        return;
    }
    for pf in files.iter_mut().filter(|pf| pf.language == Language::Php) {
        let rows: Vec<(u32, u32, String, String)> = pf
            .facts
            .php_kept_closures
            .iter()
            .filter_map(|kept| what_its_caller_passes(kept, &calls, hierarchy))
            .flatten()
            .collect();
        pf.facts.typed_names.extend(rows);
    }
}

/// `(from, to, parameter, class)` for each parameter of `kept` the one call
/// of its array decides.
fn what_its_caller_passes(
    kept: &KeptClosure,
    calls: &HashMap<String, Vec<ElementCall>>,
    hierarchy: &HashMap<String, Vec<String>>,
) -> Option<Vec<(u32, u32, String, String)>> {
    // TWO SITES CALLING ONE ARRAY may pass two different things.
    let [call] = calls.get(&kept.property)?.as_slice() else {
        return None;
    };
    if !is_or_extends(&kept.class, &call.class, hierarchy, 0) {
        return None;
    }
    Some(
        kept.parameters
            .iter()
            .zip(&call.arguments)
            .filter_map(|(name, class)| Some((kept.from, kept.to, name.clone(), class.clone()?)))
            .collect(),
    )
}

/// Is `class` the class `base`, or one below it? Both are bare names; a
/// base is written whole, and compared by the name it ends with.
pub(crate) fn is_or_extends(
    class: &str,
    base: &str,
    hierarchy: &HashMap<String, Vec<String>>,
    depth: u8,
) -> bool {
    if class == base {
        return true;
    }
    depth < 16
        && hierarchy.get(class).is_some_and(|bases| {
            bases.iter().any(|written| {
                let leaf = written.rsplit(['.', ':', '\\']).next().unwrap_or(written);
                is_or_extends(leaf, base, hierarchy, depth + 1)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_is_below_the_base_its_bases_reach() {
        let hierarchy: HashMap<String, Vec<String>> = [
            (
                "Php8".to_string(),
                vec!["PhpParser.ParserAbstract".to_string()],
            ),
            (
                "ParserAbstract".to_string(),
                vec!["PhpParser.Parser".to_string()],
            ),
        ]
        .into_iter()
        .collect();
        assert!(is_or_extends("Php8", "ParserAbstract", &hierarchy, 0));
        assert!(is_or_extends("Php8", "Php8", &hierarchy, 0));
        assert!(!is_or_extends("ParserAbstract", "Php8", &hierarchy, 0));
    }
}
