//! A C or C++ tree that still has errors, repaired where they are.
//!
//! MONOTONE, LOCALIZED, ERROR-DRIVEN. Every rewrite replaces bytes by spaces
//! in place, line breaks kept, so a position in the tree is a position in the
//! file and the extractors read their text from the original. No rewrite is
//! ever kept unless the bytes read as errors ([`errors_in`]) DECREASE, so the
//! result is never worse than [`without_the_conditionals`] gave, which is
//! where this starts.
//!
//! 1. Step 0, deterministic: every use of a decoration macro the tree defines
//!    (`MODELICA_EXPORT`, `_In_z_`, …, see [`crate::c_decoration`]) is
//!    blanked. Kept unless errors rise.
//! 2. Step 1, a loop over the file's errors, first to last. Each is given
//!    rewrites LOCAL to its lines — an `#if` chain reduced to one branch, the
//!    inside of a macro call blanked, the macros that open or trail a
//!    declaration blanked — and the one that removes the most errors is kept. An error no
//!    candidate lessens is marked stuck, and the loop goes on to the next.
//!
//! FEWER ERRORS IS NOT ENOUGH. Blanking a whole branch makes the errors in it
//! vanish, and the code with them: `#ifdef NO_FILE_SYSTEM` around the whole of
//! `ModelicaInternal.c` read as its stub branch had no error at all and 32 of
//! the file's entities. So a rewrite is kept only if the bytes the tree reads
//! as function bodies do not fall by more than [`SLACK_PERCENT`] — a function
//! blanked away is code unread — and among rewrites that remove the same
//! errors the one that reads more function bytes wins. The inside of a macro
//! call that itself calls something is never blanked: `CHECK_THROWS_WITH_AS(_ =
//! json::from_cbor(v), "…")` read that way mended its file and cost nlohmann's
//! `unit-cbor.cpp` 105 calls.

use std::collections::HashSet;
use std::ops::Range;

use super::Language;
use super::{blank_declaration_macros, errors_in, parse_cancellable, without_the_conditionals};
use crate::c_decoration::{
    balanced_code, blank, blank_decoration_uses, branch_to_read, classify, conditional_chains,
    is_word, reduced_to, Class, TreeMacros,
};

/// The most parses the repair may make for one file, over and above the
/// readings [`without_the_conditionals`] already made.
pub(super) const EXTRA_PARSES: usize = 64;

/// How far, in percent, the bytes read as function definitions may fall for a
/// rewrite to be kept.
const SLACK_PERCENT: usize = 5;

/// How many lines past an error's first line its window reaches, at most.
const WINDOW_LINES: usize = 12;

/// How many enclosing `#if` chains, innermost first, an error tries.
const CHAINS_PER_ERROR: usize = 2;

/// How many branches of each such chain an error tries, the one the rules
/// pick first.
const BRANCHES_PER_CHAIN: usize = 3;

/// How many single macro calls an error tries, besides all of them at once.
const CALLS_PER_ERROR: usize = 4;

/// Where tree-sitter gave up.
#[derive(Debug, Clone, Copy)]
struct Spot {
    start: usize,
    first_row: usize,
    last_row: usize,
}

/// The tree of the best reading of a C or C++ text that has errors: what
/// [`without_the_conditionals`] reads, repaired where that can be done.
pub(super) fn recover(
    parser: &mut tree_sitter::Parser,
    source: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
    first: tree_sitter::Tree,
    language: Language,
    tree: Option<&TreeMacros>,
) -> tree_sitter::Tree {
    let empty = TreeMacros::default();
    let tree = tree.unwrap_or(&empty);
    let (best, variant) = without_the_conditionals(parser, source, cancel, first, language);
    let bytes = variant.unwrap_or_else(|| source.to_vec());
    let mut reading = Reading::of(best, bytes);
    let mut budget = EXTRA_PARSES;
    without_the_decoration(parser, source, cancel, tree, &mut budget, &mut reading);
    repair_each_error(parser, cancel, tree, &mut budget, &mut reading);
    reading.tree
}

/// A reading of the file: its tree, the bytes it was made from, and what it
/// reads.
struct Reading {
    tree: tree_sitter::Tree,
    bytes: Vec<u8>,
    errors: usize,
    functions: usize,
    /// Where each call read outside any error is: its start, and where its
    /// callee ends.
    calls: HashSet<(usize, usize)>,
}

impl Reading {
    /// The reading of a tree made from `bytes`.
    fn of(tree: tree_sitter::Tree, bytes: Vec<u8>) -> Self {
        Self {
            errors: errors_in(&tree),
            functions: function_bytes(&tree),
            calls: calls_read(&tree, &bytes),
            tree,
            bytes,
        }
    }

    /// A parse of `bytes` made by a rewrite, or `None` when it loses code.
    fn rewritten(tree: tree_sitter::Tree, bytes: Vec<u8>, before: &Self) -> Option<Self> {
        let read = Self::of(tree, bytes);
        let drops_a_call = before.calls.iter().any(|call| !read.calls.contains(call));
        (!loses_functions(before.functions, read.functions) && !drops_a_call).then_some(read)
    }
}

/// Step 0: the decoration macros of the tree blanked. On the bytes the best
/// reading used, errors may stay as they are; on the original, they must
/// fall, or the reading stands.
fn without_the_decoration(
    parser: &mut tree_sitter::Parser,
    source: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
    tree: &TreeMacros,
    budget: &mut usize,
    reading: &mut Reading,
) {
    let mut bases = vec![reading.bytes.clone()];
    if reading.bytes != source {
        bases.push(source.to_vec());
    }
    for (k, base) in bases.iter().enumerate() {
        let Some(blanked) = blank_decoration_uses(base, tree) else {
            continue;
        };
        let Some((read, _)) = parse_counted(parser, &blanked, cancel, budget) else {
            continue;
        };
        let Some(next) = Reading::rewritten(read, blanked, reading) else {
            continue;
        };
        if next.errors < reading.errors || (k == 0 && next.errors == reading.errors) {
            *reading = next;
        }
    }
}

/// Step 1: each error, first to last, given the rewrites local to it.
fn repair_each_error(
    parser: &mut tree_sitter::Parser,
    cancel: Option<&crate::cancel::CancellationToken>,
    tree: &TreeMacros,
    budget: &mut usize,
    reading: &mut Reading,
) {
    let mut stuck: HashSet<usize> = HashSet::new();
    while reading.errors > 0 && *budget > 0 {
        let Some(spot) = first_error(&reading.tree, &stuck) else {
            break;
        };
        let window = window_of(&reading.bytes, spot);
        let mut winner: Option<Reading> = None;
        for candidate in candidates(&reading.bytes, window, tree) {
            let Some((read, _)) = parse_counted(parser, &candidate, cancel, budget) else {
                break;
            };
            let Some(next) = Reading::rewritten(read, candidate, reading) else {
                continue;
            };
            let better = next.errors < reading.errors
                && winner.as_ref().is_none_or(|w| {
                    next.errors < w.errors
                        || (next.errors == w.errors && next.functions > w.functions)
                });
            if better {
                winner = Some(next);
            }
        }
        match winner {
            Some(next) => *reading = next,
            None => {
                stuck.insert(spot.start);
            }
        }
    }
}

/// The bytes the tree reads as function bodies, outside any error.
fn function_bytes(tree: &tree_sitter::Tree) -> usize {
    let mut total = 0;
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.is_error() {
            continue;
        }
        if node.kind() == "function_definition" {
            // The body: a decoration blanked from the header is no code lost.
            let body = node.child_by_field_name("body").unwrap_or(node);
            total += body.end_byte() - body.start_byte();
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    total
}

/// Where the calls of a tree are, outside any error, as `(start, callee
/// end)`. A macro's own call — `GUARDED_BY(mu_)` — is left out: no oracle
/// places it, and the repairs exist to blank such names.
fn calls_read(tree: &tree_sitter::Tree, bytes: &[u8]) -> HashSet<(usize, usize)> {
    let mut found = HashSet::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.is_error() {
            continue;
        }
        if node.kind() == "call_expression" {
            let callee = node.child_by_field_name("function").unwrap_or(node);
            let name = std::str::from_utf8(&bytes[callee.byte_range()]).unwrap_or_default();
            if !looks_like_a_macro(name, false) {
                found.insert((node.start_byte(), callee.end_byte()));
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    found
}

/// Whether a rewrite reads fewer function bytes than `before` by more than
/// the slack.
fn loses_functions(before: usize, after: usize) -> bool {
    after * 100 < before * (100 - SLACK_PERCENT)
}

/// A parse paid for out of the budget, with the errors it reads. `None` when
/// the budget is spent or the parse was aborted.
fn parse_counted(
    parser: &mut tree_sitter::Parser,
    bytes: &[u8],
    cancel: Option<&crate::cancel::CancellationToken>,
    budget: &mut usize,
) -> Option<(tree_sitter::Tree, usize)> {
    *budget = budget.checked_sub(1)?;
    let tree = parse_cancellable(parser, bytes, cancel)?;
    let errors = errors_in(&tree);
    Some((tree, errors))
}

/// The first error or missing node, in file order, that is not stuck.
fn first_error(tree: &tree_sitter::Tree, stuck: &HashSet<usize>) -> Option<Spot> {
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            if !stuck.contains(&node.start_byte()) {
                return Some(Spot {
                    start: node.start_byte(),
                    first_row: node.start_position().row,
                    last_row: node.end_position().row,
                });
            }
            continue;
        }
        if !node.has_error() {
            continue;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    None
}

/// The bytes of the lines an error is looked for in: two lines before it to
/// two after it, and no more than [`WINDOW_LINES`] past where it starts.
fn window_of(bytes: &[u8], spot: Spot) -> Range<usize> {
    let mut starts = vec![0usize];
    starts.extend(
        bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .map(|(at, _)| at + 1),
    );
    let first = spot.first_row.saturating_sub(2).min(starts.len() - 1);
    let last = (spot.last_row.max(spot.first_row) + 2).min(spot.first_row + WINDOW_LINES);
    let from = starts[first];
    let to = starts.get(last + 1).copied().unwrap_or(bytes.len());
    from..to.max(from)
}

/// The rewrites to try for an error, each a whole text, none equal to
/// `bytes` or to another.
fn candidates(bytes: &[u8], window: Range<usize>, tree: &TreeMacros) -> Vec<Vec<u8>> {
    let classes = classify(bytes);
    let mut found = chain_rewrites(bytes, &classes, &window, tree);
    found.extend(call_rewrites(bytes, &classes, &window, tree));

    // (c) the macros that open a declaration or trail its parameters.
    if let Some(slice) = blank_declaration_macros(&bytes[window.clone()]) {
        let mut text = bytes.to_vec();
        text[window.clone()].copy_from_slice(&slice);
        found.push(text);
    }

    let mut kept: Vec<Vec<u8>> = Vec::new();
    for text in found {
        if text != bytes && !kept.contains(&text) {
            kept.push(text);
        }
    }
    kept
}

/// (a) the `#if` chains around an error, each read as one branch.
fn chain_rewrites(
    bytes: &[u8],
    classes: &[Class],
    window: &Range<usize>,
    tree: &TreeMacros,
) -> Vec<Vec<u8>> {
    let mut chains = conditional_chains(bytes, classes);
    chains.retain(|c| {
        let span = c.span();
        span.start < window.end && span.end > window.start
    });
    chains.sort_by_key(|c| c.span().len());
    let mut found = Vec::new();
    for chain in chains.iter().take(CHAINS_PER_ERROR) {
        let chosen = branch_to_read(chain, tree);
        found.push(reduced_to(bytes, chain, chosen));
        // The rules guess; the others are tried after the one they pick, and
        // the tree decides.
        let others = (0..chain.branches.len())
            .filter(|k| Some(*k) != chosen)
            .filter(|k| {
                let b = &chain.branches[*k];
                !(b.keyword != "else" && b.condition.trim() == "0")
            })
            .take(BRANCHES_PER_CHAIN - 1);
        found.extend(others.map(|k| reduced_to(bytes, chain, Some(k))));
    }
    found
}

/// (b) the inside of the macro calls near an error blanked, one call at a
/// time and then all of them.
fn call_rewrites(
    bytes: &[u8],
    classes: &[Class],
    window: &Range<usize>,
    tree: &TreeMacros,
) -> Vec<Vec<u8>> {
    let calls = macro_calls(bytes, classes, window, tree);
    let mut found = Vec::new();
    for interior in calls.iter().take(CALLS_PER_ERROR) {
        let mut text = bytes.to_vec();
        blank(&mut text, interior.clone());
        found.push(text);
    }
    if calls.len() > 1 {
        let mut text = bytes.to_vec();
        for interior in &calls {
            blank(&mut text, interior.clone());
        }
        found.push(text);
    }
    found
}

/// What lies between the parentheses of each call of a macro in a window:
/// a name the tree defines with parameters, or one in CAPITALS with an `_`.
fn macro_calls(
    bytes: &[u8],
    classes: &[Class],
    window: &Range<usize>,
    tree: &TreeMacros,
) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut at = window.start;
    while at < window.end {
        if !(classes[at] == Class::Code && starts_a_word(bytes, at)) {
            at += 1;
            continue;
        }
        let end = at + bytes[at..].iter().take_while(|b| is_word(**b)).count();
        let word = std::str::from_utf8(&bytes[at..end]).unwrap_or_default();
        let a_macro = (tree.is_function_like(word) || looks_like_a_macro(word, true))
            && !tree.is_decoration(word);
        if let Some(interior) = a_macro
            .then(|| interior_of_a_call(bytes, classes, end))
            .flatten()
        {
            found.push(interior);
        }
        at = end;
    }
    found
}

/// What lies between the parentheses that follow `from`, when they do, and
/// hold something that is no call.
fn interior_of_a_call(bytes: &[u8], classes: &[Class], from: usize) -> Option<Range<usize>> {
    let open = from + blanks_in(&bytes[from..]);
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let close = balanced_code(bytes, classes, open)?;
    let interior = open + 1..close - 1;
    (close - open > 2 && !holds_a_call(bytes, classes, &interior)).then_some(interior)
}

/// Whether code in a range calls something: a word, then a `(`. A macro's
/// own call — `C_ADD(a, b)` inside `C_MUL(…)` — is no call here.
///
/// A macro's arguments that call are code: `CHECK_THROWS_WITH_AS(_ =
/// json::from_cbor(v), "…")` read with its inside blanked mended its file and
/// cost nlohmann's `unit-cbor.cpp` 105 calls. Those are left to the error.
fn holds_a_call(bytes: &[u8], classes: &[Class], range: &Range<usize>) -> bool {
    let mut at = range.start;
    while at < range.end {
        if classes[at] == Class::Code && starts_a_word(bytes, at) {
            let end = at + bytes[at..].iter().take_while(|b| is_word(**b)).count();
            let open = end + blanks_in(&bytes[end..]);
            let word = std::str::from_utf8(&bytes[at..end]).unwrap_or_default();
            if bytes.get(open) == Some(&b'(') && !looks_like_a_macro(word, true) {
                return true;
            }
            at = end;
        } else {
            at += 1;
        }
    }
    false
}

/// How many whitespace bytes a slice starts with.
fn blanks_in(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| b.is_ascii_whitespace()).count()
}

/// Whether the byte at `at` starts a word.
fn starts_a_word(bytes: &[u8], at: usize) -> bool {
    (bytes[at].is_ascii_alphabetic() || bytes[at] == b'_') && (at == 0 || !is_word(bytes[at - 1]))
}

/// A name written the way macros are: capitals, digits and `_`, with an `_`
/// (`needs_an_underscore`, for a call, where a bare `ASSERT(x)` is a call
/// too much to guess at) or three characters at least.
fn looks_like_a_macro(word: &str, needs_an_underscore: bool) -> bool {
    let b = word.as_bytes();
    let in_capitals = b.iter().any(u8::is_ascii_uppercase)
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
        && !b[0].is_ascii_digit();
    in_capitals
        && if needs_an_underscore {
            b.contains(&b'_')
        } else {
            b.contains(&b'_') || b.len() >= 3
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c_decoration::{defined_macros, MacroDef};

    fn tree_of(headers: &[&str]) -> TreeMacros {
        let defs: Vec<MacroDef> = headers.iter().flat_map(|h| defined_macros(h)).collect();
        TreeMacros::of(defs.iter())
    }

    /// The tree of a text as `parse_with_grammar` reads it, with the given
    /// table, and what it holds: `(function names, ERROR bytes)`.
    fn read(source: &str, tree: Option<&TreeMacros>) -> (Vec<String>, usize) {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(Language::C.grammar()).unwrap();
        let first = parser.parse(source, None).unwrap();
        let best = if first.root_node().has_error() {
            recover(
                &mut parser,
                source.as_bytes(),
                None,
                first,
                Language::C,
                tree,
            )
        } else {
            first
        };
        let mut names = Vec::new();
        let mut stack = vec![best.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "function_definition" {
                let mut declarator = node.child_by_field_name("declarator");
                while let Some(d) = declarator {
                    if d.kind() == "identifier" {
                        names.push(source[d.byte_range()].to_string());
                        break;
                    }
                    declarator = d.child_by_field_name("declarator");
                }
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        names.sort();
        (names, errors_in(&best))
    }

    /// `MODELICA_EXPORT void f(void) {…}` — the macro defined in a header the
    /// file only includes. Read alone, `f` is lost to an error; with the tree's
    /// table the word goes and `f` is found, no error left.
    #[test]
    fn an_export_macro_defined_in_another_file_is_blanked() {
        let tree = tree_of(&["#ifdef __cplusplus\n#define MODELICA_EXPORT extern \"C\"\n#else\n#define MODELICA_EXPORT\n#endif\n"]);
        let source = "#include \"m.h\"\nMODELICA_EXPORT void f(void) { g(); }\nMODELICA_EXPORT int h(int x) { return x; }\n";
        assert_eq!(read(source, Some(&tree)), (vec!["f".into(), "h".into()], 0));
    }

    /// `MODELICA_NORETURN static void f(…)` with the macro `__declspec(noreturn)`
    /// or nothing, and the trailing `) MODELICA_NONNULLATTR;` of a prototype.
    #[test]
    fn a_leading_noreturn_and_a_trailing_attribute_macro_are_blanked() {
        let tree = tree_of(&["#define MODELICA_NORETURN __declspec(noreturn)\n#define MODELICA_NONNULLATTR __attribute__((nonnull))\n"]);
        let source = "MODELICA_NORETURN static void fail(const char *m) { }\n\
                      void proto(const char *a) MODELICA_NONNULLATTR;\n\
                      void use(void) { fail(\"x\"); }\n";
        assert_eq!(
            read(source, Some(&tree)),
            (vec!["fail".into(), "use".into()], 0)
        );
    }

    /// SAL annotations — `_In_z_ const char* x`, `_Out_ int* dim` — defined
    /// empty in the tree are noise to the grammar.
    #[test]
    fn sal_annotations_defined_empty_in_the_tree_are_blanked() {
        let tree = tree_of(&["#define _In_z_\n#define _Out_\n"]);
        let source = "int f(_In_z_ const char* name, _Out_ int* dim) { return 0; }\n";
        assert_eq!(read(source, Some(&tree)), (vec!["f".into()], 0));
    }

    /// `CHECK_OVERFLOW_OP(tdc.r ,+, tdc.i);` is no expression, and the error it
    /// made swallowed every statement after it in the function, calls included.
    #[test]
    fn a_macro_call_whose_arguments_are_not_expressions_does_not_hide_what_follows() {
        let source = "void f(void) {\n    a();\n    CHECK_OVERFLOW_OP(tdc.r ,+, tdc.i);\n    b();\n}\nvoid g(void) { c(); }\n";
        let (names, errors) = read(source, None);
        assert_eq!((names, errors), (vec!["f".into(), "g".into()], 0));
    }

    /// Two alternative headers sharing one body: neither branch is balanced.
    /// One branch is read, and the function is there.
    #[test]
    fn an_if_chain_of_alternative_headers_sharing_one_body_yields_the_function() {
        let source = "#if defined(NEW)\nint f(int a, int b)\n#else\nint f(a, b) int a; int b;\n#endif\n{\n    return a + b;\n}\nint g(void) { return 1; }\n";
        let (names, errors) = read(source, None);
        assert_eq!((names, errors), (vec!["f".into(), "g".into()], 0));
    }

    /// A file that reads clean is not given to the repair at all, and a file
    /// that does not is never left reading worse than the plain parse.
    #[test]
    fn the_repair_never_reads_worse_than_the_plain_parse() {
        let clean = "int f(void) { return 1; }\n";
        assert_eq!(read(clean, None), (vec!["f".into()], 0));
        let sources = [
            "int f( { \n#if A\n}\n#endif\n",
            "FOO_BAR(1 ,+, 2);\nint g(void) { BAZ_QUX(+); return ; }\n",
            "#if X\nvoid a() {\n#else\nvoid b() {\n#endif\n}\n",
        ];
        for source in sources {
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(Language::C.grammar()).unwrap();
            let plain = parser.parse(source, None).unwrap();
            let before = errors_in(&plain);
            let (_, after) = read(source, None);
            assert!(after <= before, "{source:?}: {after} > {before}");
        }
    }

    /// The inside of a macro call is blanked only where it holds no call of
    /// its own: `CHECK_THROWS_WITH_AS(_ = json::from_cbor(v), "…")` is code the
    /// extractors want, while `CHECK_OVERFLOW_OP(a ,+, b)` and the macro calls
    /// of `C_MUL(C_ADD(a, b), c)` are not.
    #[test]
    fn a_macro_call_that_calls_something_keeps_its_inside() {
        let interior = |text: &str| {
            let bytes = text.as_bytes();
            let classes = classify(bytes);
            interior_of_a_call(bytes, &classes, text.find('(').unwrap())
        };
        assert!(interior("CHECK(_ = json::from_cbor(v), \"x\")").is_none());
        assert!(interior("CHECK_OVERFLOW_OP(a ,+, b)").is_some());
        assert!(interior("C_MUL(C_ADD(a, b), c)").is_some());
        assert!(interior("EMPTY_CALL()").is_none());
    }

    /// The calls a text is read with, as `(callee text)`, sorted.
    fn calls_of(source: &str) -> Vec<String> {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(Language::C.grammar()).unwrap();
        let first = parser.parse(source, None).unwrap();
        let best = recover(
            &mut parser,
            source.as_bytes(),
            None,
            first,
            Language::C,
            None,
        );
        let mut names = Vec::new();
        let mut stack = vec![best.root_node()];
        while let Some(node) = stack.pop() {
            if node.is_error() {
                continue;
            }
            if node.kind() == "call_expression" {
                names.push(
                    source[node.child_by_field_name("function").unwrap().byte_range()].to_string(),
                );
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        names.sort();
        names
    }

    /// Cutting an `#if` branch away mends the error in it, and the correct
    /// calls the branch held go with it — nlohmann's `exceptions.hpp` lost four
    /// edges and `unit-json_patch.cpp` twenty-six that way. A rewrite that drops
    /// a call the tree read outside an error is not kept, so the stray `}` stays
    /// an error and both calls stay read.
    #[test]
    fn a_branch_is_not_cut_away_when_it_holds_a_call_that_was_read() {
        let source = "#if A\nvoid f(void) { g(); }\n#else\nvoid f(void) { h(); } }\n#endif\n";
        let calls = calls_of(source);
        assert!(calls.contains(&"g".to_string()), "{calls:?}");
        assert!(calls.contains(&"h".to_string()), "{calls:?}");
    }

    /// A capitalised word in front of a name is not blanked on a guess. Taken
    /// for a macro in leveldb's `gtest.h`, `GTEST_API_ std::string TempDir()`
    /// let muundo read gtest.cc well enough to place `testing::TempDir()` in the
    /// tree while the oracle counts that vendored code as outside, and in fmt it
    /// exposed `fmt::format` overloads the resolver picks wrongly: five false
    /// in-tree answers in leveldb, 39 unconfirmed in fmt.
    #[test]
    fn a_capitalised_word_in_front_of_a_declaration_is_left_to_the_tree() {
        let source = "GTEST_API_ Str TempDir(void);\nint f(void) { return 0; }\n";
        let bytes = source.as_bytes();
        let window = 0..bytes.len();
        for candidate in candidates(bytes, window, &TreeMacros::default()) {
            assert!(
                candidate.starts_with(b"GTEST_API_"),
                "{}",
                String::from_utf8_lossy(&candidate)
            );
        }
    }

    /// The cap: no file costs more than [`EXTRA_PARSES`] repair parses, however
    /// many errors it has.
    #[test]
    fn a_file_of_many_errors_stops_at_the_cap() {
        let mut budget = 3usize;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(Language::C.grammar()).unwrap();
        for _ in 0..3 {
            assert!(parse_counted(&mut parser, b"int x;", None, &mut budget).is_some());
        }
        assert!(parse_counted(&mut parser, b"int x;", None, &mut budget).is_none());
        assert_eq!(EXTRA_PARSES, 64);
    }
}
