//! A bare call reaches a free function, never a member — where the language
//! says a member needs a receiver.
//!
//! Python, TypeScript, JavaScript, Go and Rust all require `self.`, `this.` or
//! a receiver to reach a member, and muundo bound a bare call to the member
//! whenever the member sat in the caller's own file. That is a WRONG edge, not
//! a vague one. Java, C#, Kotlin and C++ do reach a member through an implicit
//! receiver and keep the old behaviour.
//!
//! Found on clap's `command.rs:940` by the rustc oracle, then confirmed by hand
//! in the other three.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-bare-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn python_typescript_and_go_all_reach_the_free_function() {
    let dir = scratch("three");
    std::fs::write(
        dir.join("m.py"),
        "def write_help():\n    return 2\n\n\nclass Cmd:\n    def write_help(self):\n        return 1\n\n    def caller(self):\n        return write_help()\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("m.ts"),
        "export function writeHelp(): number { return 2; }\n\n\
         export class Cmd {\n    writeHelp(): number { return 1; }\n\
         \x20   caller(): number { return writeHelp(); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("m.go"),
        "package main\n\nfunc writeHelp() int { return 2 }\n\ntype Cmd struct{}\n\n\
         func (c Cmd) writeHelp() int { return 1 }\n\
         func (c Cmd) caller() int    { return writeHelp() }\n",
    )
    .unwrap();

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    for (file, expected) in [
        ("m.py", "m.py::write_help"),
        ("m.ts", "m.ts::writeHelp"),
        ("m.go", "m.go::writeHelp"),
    ] {
        let edge = report
            .call_edges
            .iter()
            .find(|e| e.file_path == file && e.caller.ends_with("caller"))
            .unwrap_or_else(|| panic!("no edge in {file}: {:?}", report.call_edges));
        assert_eq!(
            (edge.callee.as_str(), edge.resolution),
            (expected, Some(muundo_core::models::CallResolution::InTree)),
            "in {file} a bare call is the free function, never the member: {edge:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
