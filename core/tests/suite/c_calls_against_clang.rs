//! Two things a C call graph got wrong, found by measuring against clang.
//!
//! No prepared call-graph corpus exists for C, so the compiler was used as the
//! oracle: `clang -S -emit-llvm -O0` names the target of every direct call.
//! Run over `sds`, `linenoise` and `cJSON` (990 calls, 10 files) it found
//! exactly two defects, both of which made whole regions of the graph vanish
//! rather than answer wrongly — the kind nothing else would have surfaced.
//!
//! Driven through `analyze`, the way a user reaches it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-ccalls-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Analyse a tree and return its report.
fn analyze(dir: &std::path::Path) -> muundo_core::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

#[test]
fn a_static_inline_in_a_header_is_reachable_from_every_file_that_includes_it() {
    // `static` is invisible outside its TRANSLATION UNIT — the `.c` plus every
    // header it includes, not the one file the definition is written in.
    // Comparing file paths rejected `static inline` in a header, which is how C
    // has written small functions since C99: 31 of sds's 43 misclassified calls
    // were `sdslen` and friends, defined in `sds.h` and called from `sds.c`.
    let dir = scratch("inline");
    std::fs::write(
        dir.join("lib.h"),
        "static inline int helper(int x) { return x + 1; }\nint exported(int x);\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("lib.c"),
        "#include \"lib.h\"\nint exported(int x) { return helper(x); }\n",
    )
    .unwrap();
    // A `static` in ANOTHER `.c` stays invisible: no include path reaches it.
    std::fs::write(
        dir.join("other.c"),
        "static int secret(void) { return 7; }\nint use(void) { return secret(); }\n",
    )
    .unwrap();

    let report = analyze(&dir);
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.caller.ends_with("lib.c::exported") && e.callee.ends_with("helper"))
        .expect("the call to the header's static inline is reported");
    assert_eq!(
        edge.resolution,
        Some(muundo_core::models::CallResolution::InTree),
        "a `static inline` in an included header is in the caller's translation \
         unit, so the call resolves: {edge:?}",
    );
    assert_eq!(
        edge.callee, "lib.h::helper",
        "and it binds to the ONE declaration, written once: {edge:?}",
    );

    // The same-file call to a `.c`-local static still resolves…
    assert!(
        report
            .call_edges
            .iter()
            .any(|e| e.caller.ends_with("other.c::use")
                && e.callee == "other.c::secret"
                && e.resolution == Some(muundo_core::models::CallResolution::InTree)),
        "a static is still reachable from its own file: {:?}",
        report.call_edges,
    );
    // …and nothing in lib.c reaches it, because no include path does.
    assert!(
        !report
            .call_edges
            .iter()
            .any(|e| e.caller.starts_with("lib.c::") && e.callee.contains("secret")),
        "a `static` in another `.c` must stay invisible: {:?}",
        report.call_edges,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_macro_between_the_return_type_and_the_name_does_not_hide_the_function() {
    // `int CJSON_CDECL main(void)`. C cannot tell that from a declaration
    // followed by a call, so the grammar splits it and the declarator is a bare
    // `(void)` with no identifier. The whole function used to vanish — and its
    // body's calls were re-attributed to file scope, which is worse than
    // missing: it invents a caller.
    let dir = scratch("macro");
    std::fs::write(
        dir.join("m.c"),
        "int target(void) { return 1; }\n\
         int CJSON_CDECL main(void)\n{\n    return target();\n}\n",
    )
    .unwrap();

    let report = analyze(&dir);
    assert!(
        report
            .entities
            .iter()
            .any(|e| e.qualified_name == "m.c::main"),
        "the function is extracted under its own name, not the macro's: {:?}",
        report
            .entities
            .iter()
            .map(|e| &e.qualified_name)
            .collect::<Vec<_>>(),
    );
    assert!(
        report
            .call_edges
            .iter()
            .any(|e| e.caller == "m.c::main" && e.callee == "m.c::target"),
        "and its body's call is attributed to IT, not to file scope: {:?}",
        report.call_edges,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_call_that_left_the_tree_says_so_and_a_pointer_call_still_does_not() {
    // 234 of the 990 calls measured against clang were `free`, `strlen`,
    // `memcpy` — out of the tree, and answered `undetermined`. muundo does not
    // read `<stdlib.h>`, but it does not have to: it records the `#include` as
    // an import that leaves the tree, and `outside` means exactly "arrives
    // through an import this analysis does not follow".
    //
    // What makes that safe is the other half. `cb(1)` on a function pointer is
    // written like `free(p)`, so the rule holds only for a name the CALLER does
    // not bind. Without it the rule would turn an incomplete answer into a
    // wrong one.
    let dir = scratch("outside");
    std::fs::write(
        dir.join("t.c"),
        "#include <stdlib.h>\n#include <string.h>\n\n\
         void via_pointer(void (*cb)(int)) { cb(1); }\n\
         void via_local(void) { void (*local)(int) = 0; local(2); }\n\
         char *via_libc(const char *s) { return malloc(strlen(s) + 1); }\n",
    )
    .unwrap();

    let report = analyze(&dir);
    let said = |callee: &str| {
        report
            .call_edges
            .iter()
            .find(|e| e.callee == callee)
            .unwrap_or_else(|| panic!("no edge for {callee}: {:?}", report.call_edges))
            .resolution
    };
    use muundo_core::models::CallResolution::{Outside, Undetermined};
    assert_eq!(said("malloc"), Some(Outside), "libc left the tree");
    assert_eq!(said("strlen"), Some(Outside), "libc left the tree");
    assert_eq!(
        said("cb"),
        Some(Undetermined),
        "a call through a PARAMETER is not external — nobody knows where it goes",
    );
    assert_eq!(
        said("local"),
        Some(Undetermined),
        "nor a call through a local",
    );

    // The parameter's name is what makes that distinction possible, and it was
    // the one thing thrown away: a function-pointer parameter came out as "".
    let pointer_fn = report
        .entities
        .iter()
        .find(|e| e.qualified_name == "t.c::via_pointer")
        .expect("the function is extracted");
    assert_eq!(
        pointer_fn.parameters,
        vec!["cb".to_string()],
        "a function-pointer parameter keeps its name",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn three_colons_in_a_comment_do_not_turn_a_c_file_into_cpp() {
    // `.h` is shared by C and C++, so its content decides — and `::` is one of
    // the markers. The test read the whole file, comments included, and applied
    // to `.c` as well. sds.c documents `sdstrim` with the example string
    // `"AA...aHelloWorld     :::"`, and those three colons switched 1 300 lines
    // of C to the C++ grammar. Nothing said so; the file simply stopped being
    // C, and every rule that asks what language a file is answered differently.
    let dir = scratch("colons");
    std::fs::write(
        dir.join("t.c"),
        "#include <string.h>\n\
         /* Example: s = trim(s, \"Aa. :\"); output \"Hello     :::\" */\n\
         unsigned long n(const char *s) { return strlen(s); }\n",
    )
    .unwrap();

    // Observed where it matters: the C rules still apply, so the libc call is
    // still reported as having left the tree.
    let report = analyze(&dir);
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.callee == "strlen")
        .expect("the call is reported");
    assert_eq!(
        edge.resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "a `.c` file is not ambiguous and keeps the C rules: {edge:?}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
