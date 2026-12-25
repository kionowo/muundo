//! The names muundo gives what the source does not name.
//!
//! A closure has no name, and an entity needs one: `parent::<closure#N>`,
//! where `N` ranks the closure among every closure of the parents of that
//! QUALIFIED name in the file — two overloads `f(int)` and `f(String)` share
//! a qualified name, and a rank per parent would give both a `<closure#1>`.
//! A closure outside any function is `file::<closure#N>`. One generator, for
//! the parser, the extractors and the cyclomatic pass alike, so that the
//! name an edge carries and the name a metric is keyed by cannot drift.
//!
//! A synthetic segment is `<…>`: `<closure#3>`, Python's `<lambda2>`, the
//! JavaScript `<route_handler#10>`, and `<module>` for what a file runs at
//! its top. Its number is a POSITION, which an insertion above it moves.

use std::collections::HashMap;

/// The rank each closure takes, by file and parent: PHP's closures are
/// named by it (`crate::parser::php::OpenCallables`), Java's, Kotlin's, C#'s,
/// Go's, Rust's and C++'s through the scope tracker
/// (`ScopeTracker::naming_closures`).
#[derive(Debug, Default)]
pub(crate) struct ClosureNames {
    taken: HashMap<(String, String, &'static str), u32>,
}

impl ClosureNames {
    /// The name of the next closure written in `parent`, the qualified name
    /// of the function around it, or at the top of `file` where there is
    /// none. Ranks start at 1, in the order the closures are asked for.
    pub(crate) fn next(&mut self, file: &str, parent: Option<&str>) -> String {
        self.next_labelled("closure", file, parent)
    }

    /// [`Self::next`] for a body of another `label`, ranked apart from the
    /// closures: Kotlin's `init {}` blocks are `C::<init#1>`, `C::<init#2>`,
    /// a lambda in the class's property `C::<closure#1>`.
    pub(crate) fn next_labelled(
        &mut self,
        label: &'static str,
        file: &str,
        parent: Option<&str>,
    ) -> String {
        let scope = parent.unwrap_or(file);
        let rank = self
            .taken
            .entry((file.to_string(), scope.to_string(), label))
            .or_insert(0);
        *rank += 1;
        format!("{scope}::<{label}#{rank}>")
    }

    /// The name [`Self::next_labelled`] gives next, without taking it: Go's
    /// `go func() { … }()` calls the closure before the walk reaches it, and
    /// the call's callee is the name the closure is about to take.
    pub(crate) fn peek_labelled(
        &self,
        label: &'static str,
        file: &str,
        parent: Option<&str>,
    ) -> String {
        let scope = parent.unwrap_or(file);
        let taken = self
            .taken
            .get(&(file.to_string(), scope.to_string(), label))
            .copied()
            .unwrap_or(0);
        format!("{scope}::<{label}#{}>", taken + 1)
    }
}

/// The named function an anonymous entity is written in: `Foo::bar` of
/// `Foo::bar::<closure#1>::<closure#2>`, every synthetic segment at its end
/// dropped. A C++ lambda in an out-of-line `void Foo::bar() {}` is a method
/// when `bar` turns out to be one, which only the whole tree can say.
pub(crate) fn named_definer(qualified: &str) -> &str {
    let mut at = qualified;
    while let Some((up, leaf)) = at.rsplit_once("::") {
        if !is_anonymous_name(leaf) {
            break;
        }
        at = up;
    }
    at
}

/// Whether one segment of a qualified name is synthetic: `<closure#3>`,
/// `<lambda2>`, `<route_handler#10>`, `<module>`.
pub(crate) fn is_synthetic_segment(segment: &str) -> bool {
    segment.len() > 2 && segment.starts_with('<') && segment.ends_with('>')
}

/// Whether an entity of this name is ANONYMOUS: the source wrote no name for
/// it. `<module>` is the file's own code, which is no entity of its own.
pub(crate) fn is_anonymous_name(name: &str) -> bool {
    is_synthetic_segment(name) && name != "<module>"
}

/// One segment without its number: `<closure#3>` is `<closure#>`,
/// `<lambda2>` is `<lambda>`; any other segment is itself.
fn without_its_number(segment: &str) -> &str {
    if !is_synthetic_segment(segment) {
        return segment;
    }
    let inner = &segment[1..segment.len() - 1];
    let kept = inner.trim_end_matches(|c: char| c.is_ascii_digit());
    if kept.len() == inner.len() {
        return segment;
    }
    &segment[..kept.len() + 1]
}

/// A qualified name with the number of EVERY synthetic segment dropped:
/// `f::<closure#2>::<lambda1>` is `f::<closure#>::<lambda>`. What a diff
/// pairs declarations by, where the number is a position.
pub(crate) fn family(name: &str) -> String {
    name.split("::")
        .map(|segment| {
            let kept = without_its_number(segment);
            if kept.len() == segment.len() {
                segment.to_string()
            } else {
                format!("{kept}>")
            }
        })
        .collect::<Vec<_>>()
        .join("::")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ranks run per file and per parent's qualified name, overloads sharing
    /// one, and a closure outside any function is the file's.
    #[test]
    fn a_closure_is_ranked_among_its_parents_closures_in_its_file() {
        let mut names = ClosureNames::default();
        assert_eq!(
            names.next("a.php", Some("a.php::C::f")),
            "a.php::C::f::<closure#1>"
        );
        // `f(int)` then `f(string)`: one qualified name, one sequence.
        assert_eq!(
            names.next("a.php", Some("a.php::C::f")),
            "a.php::C::f::<closure#2>"
        );
        assert_eq!(
            names.next("a.php", Some("a.php::C::g")),
            "a.php::C::g::<closure#1>"
        );
        assert_eq!(names.next("a.php", None), "a.php::<closure#1>");
        assert_eq!(names.next("b.php", None), "b.php::<closure#1>");
        // Kotlin's `init {}` blocks are ranked apart from the closures.
        assert_eq!(
            names.next_labelled("init", "a.kt", Some("a.kt::C")),
            "a.kt::C::<init#1>"
        );
        assert_eq!(names.next("a.kt", Some("a.kt::C")), "a.kt::C::<closure#1>");
        // Peeking names the next one and takes nothing.
        let parent = Some("a.go::run");
        assert_eq!(
            names.peek_labelled("closure", "a.go", parent),
            "a.go::run::<closure#1>"
        );
        assert_eq!(names.next("a.go", parent), "a.go::run::<closure#1>");
        assert_eq!(
            names.peek_labelled("closure", "a.go", parent),
            "a.go::run::<closure#2>"
        );
    }

    /// The named function under every synthetic segment at the end of a name.
    #[test]
    fn the_named_definer_drops_the_synthetic_tail() {
        assert_eq!(
            named_definer("a.cc::Foo::bar::<closure#1>::<closure#2>"),
            "a.cc::Foo::bar"
        );
        assert_eq!(named_definer("a.cc::Foo::bar"), "a.cc::Foo::bar");
        assert_eq!(named_definer("a.cc::<closure#1>"), "a.cc");
    }

    /// Every synthetic segment loses its number, wherever it is in the name;
    /// a name the source wrote keeps its digits.
    #[test]
    fn the_family_drops_every_synthetic_number_and_nothing_else() {
        assert_eq!(family("f.js::<route_handler#10>"), "f.js::<route_handler#>");
        assert_eq!(
            family("c.py::C::outer::<lambda12>"),
            "c.py::C::outer::<lambda>"
        );
        assert_eq!(
            family("a.php::f::<closure#2>::<closure#1>"),
            "a.php::f::<closure#>::<closure#>"
        );
        assert_eq!(family("a.rs::v2::parse3"), "a.rs::v2::parse3");
        assert_eq!(family("m.py::<module>"), "m.py::<module>");
        assert!(is_anonymous_name("<lambda1>") && !is_anonymous_name("<module>"));
    }
}
