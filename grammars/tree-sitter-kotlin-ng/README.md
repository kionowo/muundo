# tree-sitter-kotlin-ng, vendored

Upstream: https://github.com/tree-sitter-grammars/tree-sitter-kotlin at
`3dea6df` (release 1.1.0, the crates.io crate `tree-sitter-kotlin-ng` 1.1.0).
`parser.c` and `grammar.json` are upstream's, unchanged; `grammar.js` is kept
for reference.

Two changes, both in `src/scanner.c`.

The first: a `constructor` on the line after a nested
class's name is read as that class's PRIMARY constructor when its parameter
list declares a `val` or `var`, or when it is followed by `:` and a supertype
other than `this`/`super`. Upstream inserts an automatic semicolon there, as
if a secondary constructor of the enclosing class followed, which ends the
nested class early and throws the rest of the enclosing class into an
`ERROR` node — every call and declaration under it unread. KotlinPoet writes
every builder that way; seven of its files lost half their lines.

The second: a class body closed on the line of its last member —
`companion object { const val X = 1 }`, `object X { val a = 1 }`,
`class C { init { f() } }`, `enum class E { A, B; fun f() = 1 }`. The grammar
wants a `_class_member_semi` after every member, the last one included, and
upstream's scanner supplies it before a newline or a `;` but returns nothing
before a `}` on the same line. tree-sitter then invents the token as a hidden
MISSING node: the tree reads right, but carries an error, and muundo reported
the file as recovered and the analysis as incomplete. The scanner now gives
the zero-width semicolon before such a `}` when a class-member semicolon is
what the parser expects there. Over the 418 Kotlin files of the KotlinPoet,
klaxon and colormath corpora, 417 trees are identical byte for byte and the
one that differs is the one that had the error.

The crate's version is `1.1.0-muundo.2` — upstream's number, then muundo's
patch as a pre-release — which is what a report's `grammar_versions` names, so
a report parsed by this copy cannot pass for one parsed by upstream's. A new
patch here takes the next number (`-muundo.3`), never build metadata, which
Cargo and crates.io ignore: see `docs/contributing/RELEASING.md`.

Regenerating `parser.c` is not needed for a scanner change. To take a newer
upstream, copy its `src/` here and re-apply the two scanner patches: the
block that mentions `is_a_primary_constructor_header`, and the `case '}'`
marked `muundo:` in the semicolon scan.
