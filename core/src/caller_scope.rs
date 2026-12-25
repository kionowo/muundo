//! What a call's CALLER says, read three ways.
//!
//! A caller is a qualified name, `A.java::A::outer::run`, and three
//! different questions are asked of it. Each reader of `caller` asks one:
//!
//! * IDENTITY — which declaration the call is written in. The edge, the
//!   fans, a graph walk, the store and the sites of one caller read the name
//!   whole, and nothing here is needed.
//! * CLASS, TEST, VISIBILITY — which type the call is written in: what
//!   `this` and `self` are, which members a bare call sees, which fixture a
//!   test builds. [`enclosing_class`] reads it from the tree of entities.
//!   Cutting the name at its last `::` answered `outer` for Java's anonymous
//!   `new Runnable() { public void run() { … } }` inside `A::outer`, and
//!   for Python's `C::outer::<lambda1>`: both are written in a class, `A`
//!   and `C`, and `outer` is a method of it.
//! * LEXICAL SCOPE — which functions the call is written inside, innermost
//!   first: where its names may be parameters or captures, and which named
//!   function a test is. [`lexical_chain`] reads it.
//!
//! The kinds come from the entities; a segment's spelling decides nothing.

use crate::models::EntityKind;

/// The scopes around a qualified name, innermost first, without the file:
/// `f::A::outer` and `f::A` for `f::A::outer::run`.
fn scopes_around(qualified: &str) -> impl Iterator<Item = &str> + Clone {
    std::iter::successors(qualified.rsplit_once("::").map(|(s, _)| s), |s| {
        s.rsplit_once("::").map(|(outer, _)| outer)
    })
    .filter(|s| s.contains("::"))
}

/// Whether an entity of this kind is a type a call can be written in.
pub(crate) fn a_type(kind: &EntityKind) -> bool {
    matches!(
        kind,
        EntityKind::Class
            | EntityKind::Struct
            | EntityKind::Interface
            | EntityKind::Enum
            | EntityKind::Trait
    )
}

/// Whether an entity of this kind is a function or a method.
fn a_callable(kind: &EntityKind) -> bool {
    matches!(kind, EntityKind::Function | EntityKind::Method)
}

/// Whether a qualified name is declared in a JavaScript-family file, where
/// `this` is bound by how a function is written rather than where.
fn in_a_javascript_file(qualified: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".ets",
    ];
    let file = qualified.split("::").next().unwrap_or(qualified);
    EXTENSIONS.iter().any(|ext| file.ends_with(ext))
}

/// The innermost scope a call written in `caller` treats as its CLASS, as
/// its qualified path: `A.java::A` for `A.java::A::outer::run`.
///
/// Walking out from the caller, a TYPE is the answer and a FUNCTION or a
/// METHOD is walked past, being lexical scope. A scope that names no entity
/// is the answer where no function is around it — the Rust `impl Thing`
/// written in another file than its struct, `src/inner.rs::Thing`, or a C++
/// method defined out of its class. A module, and the file, are none.
///
/// JAVASCRIPT BINDS `this` BY HOW A FUNCTION IS WRITTEN, and the extractor's
/// names say which: in `make() { const api = { k() { this.z(); }, j: () =>
/// { this.z(); } } }` of a class `App`, the method `k` is named
/// `App::make::k` — a method straight inside a method — and its `this` is
/// the literal, no class; the arrow property is `App::make::api::j` — under
/// a scope naming no entity — and its `this` is `make`'s, `App`. Elsewhere,
/// a scope naming no entity inside a function is no class either.
pub(crate) fn enclosing_class(
    caller: &str,
    kind_of: impl Fn(&str) -> Option<EntityKind>,
) -> Option<&str> {
    let javascript = in_a_javascript_file(caller);
    let caller = the_function_this_is_read_from(caller, javascript);
    if javascript && a_member_of_an_object_literal(caller, &kind_of) {
        return None;
    }
    let mut around = scopes_around(caller);
    while let Some(scope) = around.next() {
        match kind_of(scope) {
            Some(kind) if a_type(&kind) => return Some(scope),
            Some(kind) if a_callable(&kind) => {}
            Some(_) => return None,
            None if javascript => {}
            None if around
                .clone()
                .any(|outer| kind_of(outer).is_some_and(|k| a_callable(&k))) =>
            {
                return None
            }
            None => return Some(scope),
        }
    }
    None
}

/// The function whose `this` a call written in `caller` reads.
///
/// AN ARROW'S `this` IS ITS DEFINER'S, and a JavaScript closure is named
/// under the function around it: `A::outer::<closure#1>`, the callback of
/// `[1].forEach((v) => { this.helper(); })`, reads `outer`'s class. Read
/// from the closure itself, it was a method straight inside a method — the
/// shape of an object literal's member — and had none.
fn the_function_this_is_read_from(caller: &str, javascript: bool) -> &str {
    if javascript {
        crate::synthetic::named_definer(caller)
    } else {
        caller
    }
}

/// Whether a JavaScript caller is a method written straight inside a
/// function or a method: the shorthand member of an object literal, whose
/// `this` is the literal. See [`enclosing_class`].
fn a_member_of_an_object_literal(
    caller: &str,
    kind_of: &impl Fn(&str) -> Option<EntityKind>,
) -> bool {
    kind_of(caller) == Some(EntityKind::Method)
        && scopes_around(caller)
            .next()
            .and_then(kind_of)
            .is_some_and(|k| a_callable(&k))
}

/// The last segment of [`enclosing_class`]: `A` for `A.java::A::outer::run`,
/// where the readers compared it with a name the source writes.
pub(crate) fn enclosing_class_name(
    caller: &str,
    kind_of: impl Fn(&str) -> Option<EntityKind>,
) -> Option<&str> {
    enclosing_class(caller, kind_of).map(|class| class.rsplit("::").next().unwrap_or(class))
}

/// The functions a call written in `caller` is inside, innermost first: the
/// caller, then each function or method around it, up to the first type or
/// module. A scope that names no entity — an object literal — is walked
/// past. `[C::outer::<lambda1>, C::outer]` for a Python lambda in a method.
pub(crate) fn lexical_chain(
    caller: &str,
    kind_of: impl Fn(&str) -> Option<EntityKind>,
) -> Vec<&str> {
    let mut chain = vec![caller];
    for scope in scopes_around(caller) {
        match kind_of(scope) {
            Some(kind) if a_callable(&kind) => chain.push(scope),
            Some(_) => break,
            None => {}
        }
    }
    chain
}

/// The innermost function of the lexical chain that has a NAME the source
/// wrote: a lambda in `test_parse` is test code, and a lambda in
/// `TEST_F(DBTest, Put)` is in that test, whatever its own `<lambda1>` says.
pub(crate) fn named_function_around(
    caller: &str,
    kind_of: impl Fn(&str) -> Option<EntityKind>,
) -> &str {
    lexical_chain(caller, kind_of)
        .into_iter()
        .find(|qn| {
            !qn.rsplit("::")
                .next()
                .is_some_and(|leaf| leaf.starts_with('<'))
        })
        .unwrap_or(caller)
}

/// The function or method that DEFINES a function or a method: the nearest
/// one around it, an object literal between them walked past, none past a
/// type or a module. `A.java::A::outer` defines `A.java::A::outer::run`;
/// a class defines none of its methods.
pub(crate) fn definer(
    qualified: &str,
    kind_of: impl Fn(&str) -> Option<EntityKind>,
) -> Option<&str> {
    lexical_chain(qualified, kind_of).get(1).copied()
}

/// Each qualified name's kind, a TYPE where one of the declarations under
/// the name is one: Kotlin's `fun JsonObject(…)` factory and its `class
/// JsonObject` share a name, and a call inside the class is in the class.
pub(crate) fn kinds_by_name<'e>(
    entities: impl IntoIterator<Item = (&'e str, &'e EntityKind)>,
) -> std::collections::HashMap<&'e str, EntityKind> {
    let mut kinds = std::collections::HashMap::new();
    for (qualified, kind) in entities {
        let held = kinds.entry(qualified).or_insert_with(|| kind.clone());
        if a_type(kind) {
            *held = kind.clone();
        }
    }
    kinds
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// The kinds of the entities the extractors really write for a few
    /// shapes.
    fn kinds() -> HashMap<&'static str, EntityKind> {
        HashMap::from([
            // Java: an anonymous `Runnable` in a method of `A`.
            ("A.java::A", EntityKind::Class),
            ("A.java::A::outer", EntityKind::Method),
            ("A.java::A::outer::run", EntityKind::Method),
            // TypeScript, in `App::make`: `k() {…}` and `j: () => {…}` of an
            // object literal `api`, and `const inner = () => …`.
            ("app.ts::App", EntityKind::Class),
            ("app.ts::App::make", EntityKind::Method),
            ("app.ts::App::make::k", EntityKind::Method),
            ("app.ts::App::make::api::j", EntityKind::Method),
            ("app.ts::App::make::inner", EntityKind::Function),
            // JavaScript, in a function: the same two members.
            ("ky.js::outer", EntityKind::Function),
            ("ky.js::outer::k", EntityKind::Method),
            ("ky.js::outer::obj::j", EntityKind::Method),
            // Python: a lambda in a method of `C`.
            ("c.py::C", EntityKind::Class),
            ("c.py::C::outer", EntityKind::Method),
            ("c.py::C::outer::<lambda1>", EntityKind::Method),
            // Rust: `impl Thing` in another file than the struct.
            ("src/inner.rs::Thing::helper", EntityKind::Method),
            // A module.
            ("m.rs::tests", EntityKind::Module),
            ("m.rs::tests::helper", EntityKind::Function),
        ])
    }

    fn kind_of<'m>(
        map: &'m HashMap<&'static str, EntityKind>,
    ) -> impl Fn(&str) -> Option<EntityKind> + 'm {
        move |qn| map.get(qn).cloned()
    }

    /// The class of each nested caller is the type around it, never the
    /// function it sits in; a JavaScript literal's shorthand method is in
    /// none, its arrow property in the class `this` comes from.
    #[test]
    fn the_class_of_a_nested_caller_is_the_type_around_it() {
        let map = kinds();
        let class = |caller| enclosing_class(caller, kind_of(&map));
        assert_eq!(class("A.java::A::outer::run"), Some("A.java::A"));
        assert_eq!(class("A.java::A::outer"), Some("A.java::A"));
        assert_eq!(class("c.py::C::outer::<lambda1>"), Some("c.py::C"));
        assert_eq!(class("app.ts::App::make::k"), None);
        assert_eq!(class("app.ts::App::make::api::j"), Some("app.ts::App"));
        assert_eq!(class("app.ts::App::make::inner"), Some("app.ts::App"));
        assert_eq!(class("ky.js::outer::k"), None);
        assert_eq!(class("ky.js::outer::obj::j"), None);
        assert_eq!(
            class("src/inner.rs::Thing::helper"),
            Some("src/inner.rs::Thing")
        );
        assert_eq!(class("m.rs::tests::helper"), None);
        assert_eq!(class("ky.js::<module>"), None);
        assert_eq!(
            enclosing_class_name("A.java::A::outer::run", kind_of(&map)),
            Some("A")
        );
    }

    /// The lexical chain climbs the functions, and the definer is the first
    /// of them: a class defines none of its methods. A test's name is the
    /// named function around a lambda.
    #[test]
    fn the_lexical_chain_climbs_the_functions_and_names_the_definer() {
        let map = kinds();
        assert_eq!(
            lexical_chain("c.py::C::outer::<lambda1>", kind_of(&map)),
            vec!["c.py::C::outer::<lambda1>", "c.py::C::outer"]
        );
        assert_eq!(
            named_function_around("c.py::C::outer::<lambda1>", kind_of(&map)),
            "c.py::C::outer"
        );
        assert_eq!(
            definer("A.java::A::outer::run", kind_of(&map)),
            Some("A.java::A::outer")
        );
        assert_eq!(
            definer("ky.js::outer::obj::j", kind_of(&map)),
            Some("ky.js::outer")
        );
        assert_eq!(definer("A.java::A::outer", kind_of(&map)), None);
        assert_eq!(definer("m.rs::tests::helper", kind_of(&map)), None);
    }
}
