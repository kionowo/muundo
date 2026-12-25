//! PHP arrays a property holds, typed by every write of them in the tree.
//!
//! `NodeTraverser` in PHP-Parser keeps its visitors in `protected array
//! $visitors`, written only as `$this->visitors = $visitors` from a
//! `NodeVisitor ...$visitors` and `$this->visitors[] = $visitor` from a
//! `NodeVisitor $visitor`: `foreach ($this->visitors as $visitor)` then
//! holds a `NodeVisitor`. Before the calls are resolved, each variable that
//! only ever holds an element of such an array is given that class — where
//! every write of a property of that name, in every file, puts the same one
//! there, and the class reading it is the one writing it or below it. One
//! write the source does not type, a by-reference pass included, and the
//! property's elements stay unknown.

use std::collections::HashMap;

use crate::parser::php::arrays::{ArrayWrite, ElementRead, ANY_PROPERTY};
use crate::parser::{Language, ParsedFile};

/// Every write of a property of one name, each with the file it is in.
type Writes<'f> = HashMap<&'f str, Vec<(&'f str, &'f ArrayWrite)>>;

/// Give each variable holding an element of a property's array the class
/// every write of that property puts there.
pub(crate) fn type_what_an_array_property_holds(
    files: &mut [ParsedFile],
    hierarchy: &HashMap<String, Vec<String>>,
) {
    let rows: Vec<Vec<(u32, u32, String, String)>> = {
        let mut writes: Writes = HashMap::new();
        for pf in files.iter().filter(|pf| pf.language == Language::Php) {
            for write in &pf.facts.php_array_writes {
                writes
                    .entry(write.property.as_str())
                    .or_default()
                    .push((pf.file_path.as_str(), write));
            }
        }
        files
            .iter()
            .map(|pf| {
                if pf.language != Language::Php || writes.is_empty() {
                    return Vec::new();
                }
                pf.facts
                    .php_element_reads
                    .iter()
                    .filter_map(|read| {
                        let class = the_one_element(&pf.file_path, read, &writes, hierarchy)?;
                        Some((read.from, read.to, read.name.clone(), class))
                    })
                    .collect()
            })
            .collect()
    };
    for (pf, rows) in files.iter_mut().zip(rows) {
        pf.facts.typed_names.extend(rows);
    }
}

/// The one class every write of the property puts in its array, where the
/// class reading it writes it too in the same file — a class name is read in
/// the file it is written in — or is below one that does there, and no
/// class of its line writes a property it names only when it runs.
fn the_one_element(
    file: &str,
    read: &ElementRead,
    writes: &Writes,
    hierarchy: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let related = |class: &str| {
        crate::php_closures::is_or_extends(&read.class, class, hierarchy, 0)
            || crate::php_closures::is_or_extends(class, &read.class, hierarchy, 0)
    };
    let dynamic = writes
        .get(ANY_PROPERTY)
        .into_iter()
        .flatten()
        .any(|(_, w)| w.class.as_deref().is_none_or(related));
    let of_it = writes.get(read.property.as_str())?;
    let first = of_it.first()?.1.element.clone()?;
    let agreed = of_it
        .iter()
        .all(|(_, w)| w.element.as_deref() == Some(first.as_str()));
    let written_above = of_it.iter().any(|(at, w)| {
        *at == file
            && w.class.as_deref().is_some_and(|class| {
                crate::php_closures::is_or_extends(&read.class, class, hierarchy, 0)
            })
    });
    (agreed && written_above && !dynamic).then_some(first)
}
