//! `onChange()` inside a function that takes `onChange`: the call reaches the
//! parameter, and the code that runs is whatever each caller passed.
//!
//! Before, this was `undetermined` — true, and less than the file says. The
//! symbol table binds the name to the parameter at the call's own position,
//! so the edge says `parameter` and carries the parameter's line, which is
//! what the TypeScript checker answers for the same call. No entity is
//! invented and no metric edge is drawn: a parameter is not a declaration of
//! code, and the graph must not count it as one.

use muundo_core::models::{CallResolution, Placement};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-parameter-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_bare_call_on_a_parameter_resolves_to_the_parameter_and_draws_no_edge() {
    let dir = scratch();
    std::fs::write(
        dir.join("footer.ts"),
        "export function onChange() {}\n\
         export const Footer = (props: { onChange: () => void }, cb: (n: number) => void) => {\n\
         \x20 cb(1);\n\
         \x20 onChange();\n\
         };\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("handler.py"),
        "def handler():\n    pass\n\ndef run(handler, fallback):\n    handler()\n    fallback()\n\ndef main():\n    run(handler, handler)\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let at = |file: &str, line: u32, leaf: &str| {
        report
            .call_edges
            .iter()
            .find(|e| e.file_path == file && e.line_number == line && e.callee.ends_with(leaf))
            .unwrap_or_else(|| panic!("no edge calling {leaf} at {file}:{line}"))
            .clone()
    };
    // `cb` is a parameter declared on line 2: the call reaches it.
    let cb = at("footer.ts", 3, "cb");
    assert_eq!(cb.resolution, Some(CallResolution::Parameter), "{cb:?}");
    assert_eq!(cb.placed_by, Some(Placement::Parameter));
    assert_eq!(cb.declaration_line, Some(2));
    // `onChange()` is the module's own function here — `props.onChange` is a
    // property, not a binding of the bare name — and the file's rules win.
    let own = at("footer.ts", 4, "onChange");
    assert_eq!(own.callee, "footer.ts::onChange");
    // Python: every caller passes `handler` for both parameters, so the chain
    // names the function; a parameter the callers fill is not left as one.
    let filled = at("handler.py", 5, "handler");
    assert_eq!(filled.callee, "handler.py::handler", "{filled:?}");
    assert_eq!(filled.resolution, Some(CallResolution::InTree));
    // And no metric edge is drawn to a parameter.
    assert!(
        report
            .call_edges
            .iter()
            .filter(|e| e.resolution == Some(CallResolution::Parameter))
            .all(|e| !report.entities.iter().any(|n| n.qualified_name == e.callee)),
        "a parameter is not an entity"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
