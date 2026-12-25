//! A C file written with the tree's own decoration macros is read whole.
//!
//! Modelica's C sources write `MODELICA_EXPORT void f(…)` and `_In_z_ const
//! char *name` with the macros defined in a header, nothing at all or
//! `extern "C"`. No grammar reads them, and 21 of its 25 files were read
//! partially for that. The header says what each is: the word goes, the
//! function is found, and its calls are seen.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-c-decoration-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_function_written_with_decoration_macros_is_found_and_its_calls_are_seen() {
    let dir = scratch();
    std::fs::write(
        dir.join("decor.h"),
        "#ifndef DECOR_H\n#define DECOR_H\n\
         #ifdef __cplusplus\n#define MODELICA_EXPORT extern \"C\"\n#else\n#define MODELICA_EXPORT\n#endif\n\
         #define MODELICA_NORETURN __declspec(noreturn)\n\
         #define MODELICA_NONNULLATTR __attribute__((nonnull))\n\
         #define _In_z_\n#define _Out_\n\
         MODELICA_EXPORT void helper(void) MODELICA_NONNULLATTR;\n#endif\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("decor.c"),
        "#include \"decor.h\"\n\
         MODELICA_NORETURN static void fail(_In_z_ const char *message) { helper(); }\n\
         MODELICA_EXPORT void helper(void) { }\n\
         MODELICA_EXPORT int load(_In_z_ const char *name, _Out_ int *dim) {\n\
         \x20   fail(name);\n\
         \x20   return 0;\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let entities: Vec<&str> = report.entities.iter().map(|e| e.name.as_str()).collect();
    for name in ["fail", "helper", "load"] {
        assert!(entities.contains(&name), "{name} in {entities:?}");
    }
    let calls: Vec<(&str, &str)> = report
        .call_edges
        .iter()
        .map(|e| (e.caller.as_str(), e.callee.as_str()))
        .collect();
    assert!(
        calls.iter().any(|(_, callee)| callee.ends_with("fail")),
        "load calls fail: {calls:?}"
    );
    assert!(
        calls.iter().any(|(_, callee)| callee.ends_with("helper")),
        "fail calls helper: {calls:?}"
    );
    assert!(
        !report
            .partial_analysis
            .iter()
            .any(|note| note.stage == "parse_recovery"),
        "{:?}",
        report.partial_analysis
    );
}
