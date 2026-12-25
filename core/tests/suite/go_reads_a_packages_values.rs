//! What a Go name holds, read where the package writes it — each case a
//! wrong or missing answer against `callgraph` on pflag and uuid.
//!
//! A package variable filled by the package's own function, used from
//! another file. A type written with another package's name, `*goflag.FlagSet`,
//! which is not the tree's `FlagSet`. A loop over a named collection, whose
//! variable is named like the package.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A module of files, analysed: `callee [resolution]` for every edge.
fn answers(files: &[(&str, &str)]) -> BTreeSet<String> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-go-package-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in [("go.mod", "module example.com/pflag\n\ngo 1.21\n")]
        .iter()
        .chain(files)
    {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
    .collect()
}

const FLAG_GO: &str = "package pflag\n\nimport (\n\tgoflag \"flag\"\n\t\"os\"\n)\n\ntype FlagSet struct {\n\tadded []*goflag.FlagSet\n}\n\nfunc NewFlagSet(name string) *FlagSet {\n\treturn &FlagSet{}\n}\n\nvar CommandLine = NewFlagSet(os.Args[0])\n\nfunc (f *FlagSet) Parse(arguments []string) error {\n\tfor _, goFlagSet := range f.added {\n\t\t_ = goFlagSet.Parse(nil)\n\t}\n\treturn nil\n}\n\nfunc (f *FlagSet) BoolP(name string) bool {\n\treturn false\n}\n\nfunc AddGo(newSet *goflag.FlagSet) {\n\tnewSet.Parse(nil)\n}\n";

/// `CommandLine.BoolP(…)` in another file of the package is `FlagSet`'s,
/// `NewFlagSet` returning one; `goFlagSet.Parse` and `newSet.Parse` are the
/// standard library's, written `*goflag.FlagSet`.
#[test]
fn a_package_variable_and_another_packages_type() {
    let found = answers(&[
        ("flag.go", FLAG_GO),
        ("bool.go", "package pflag\n\nfunc BoolP(name string) bool {\n\treturn CommandLine.BoolP(name)\n}\n"),
    ]);
    assert!(
        found.contains("flag.go::FlagSet::BoolP [Some(InTree)]"),
        "{found:?}"
    );
    let parsed: Vec<&String> = found.iter().filter(|e| e.contains("Parse")).collect();
    assert!(
        parsed
            .iter()
            .all(|edge| !edge.contains("FlagSet::Parse [Some(InTree)]")),
        "{parsed:?}"
    );
}

/// `for i, uuid := range uuids` where `uuids` is a `UUIDs`, declared `type
/// UUIDs []UUID`: `uuid.String()` is `UUID`'s, though the package is called
/// `uuid` too.
#[test]
fn a_loop_over_a_named_collection_takes_its_element() {
    let found = answers(&[(
        "uuid.go",
        "package uuid\n\ntype UUID [16]byte\n\nfunc (u UUID) String() string {\n\treturn \"\"\n}\n\ntype UUIDs []UUID\n\nfunc (uuids UUIDs) Strings() []string {\n\tout := make([]string, len(uuids))\n\tfor i, uuid := range uuids {\n\t\tout[i] = uuid.String()\n\t}\n\treturn out\n}\n",
    )]);
    assert!(
        found.contains("uuid.go::UUID::String [Some(InTree)]"),
        "{found:?}"
    );
}
