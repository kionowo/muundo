//! A C++ definition in a `.cc` keeps what its header declared.
//!
//! The header writes the default argument and the access specifier; the
//! definition in the source file repeats neither. A call passing fewer
//! arguments than the definition names still reaches it, and a method of the
//! class reaches the class's private constructor from the `.cc`, whatever the
//! deleted copy constructor beside it would accept.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cpp-header-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_default_in_the_header_and_a_private_constructor_are_honoured() {
    let dir = scratch();
    std::fs::write(
        dir.join("table.h"),
        "class Iterator;\n\
         class Table {\n\
         \x20public:\n\
         \x20 static Table* Open(int n);\n\
         \x20 Table(const Table&) = delete;\n\
         \x20private:\n\
         \x20 struct Rep;\n\
         \x20 explicit Table(Rep* rep);\n\
         };\n\
         class TableCache {\n\
         \x20public:\n\
         \x20 Iterator* NewIterator(int a, int b, Table** tableptr = nullptr);\n\
         };\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("table.cc"),
        "#include \"table.h\"\n\
         Table::Table(Rep* rep) {}\n\
         Table* Table::Open(int n) {\n\
         \x20 Rep* rep = nullptr;\n\
         \x20 return new Table(rep);\n\
         }\n\
         Iterator* TableCache::NewIterator(int a, int b, Table** tableptr) {\n\
         \x20 return nullptr;\n\
         }\n\
         void Build(TableCache* table_cache) {\n\
         \x20 Iterator* it = table_cache->NewIterator(1, 2);\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let at = |line: u32, leaf: &str| {
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "table.cc" && e.line_number == line)
            .find(|e| e.callee.ends_with(leaf) || e.wrote.as_deref() == Some(leaf))
            .map(|e| (e.callee.clone(), e.resolution, e.declaration_line))
            .expect(leaf)
    };
    // Two arguments reach the definition that names three: the third has
    // its default in the header.
    let (callee, resolution, _) = at(11, "NewIterator");
    assert!(callee.ends_with("TableCache::NewIterator"), "{callee}");
    assert_eq!(resolution, Some(CallResolution::InTree));
    // `new Table(rep)` from `Table::Open` is not the deleted copy constructor.
    let (_, _, declared) = at(5, "Table");
    assert_ne!(declared, Some(5), "the deleted copy constructor was named");
}
