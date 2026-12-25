//! A call left `undetermined` says why it stayed open, and a call to a macro
//! the tree defines is answered as one.
//!
//! `undetermined` alone said nothing was decided; a reader asking what would
//! decide it had to read the source. And 38 000 calls of nine C and C++
//! trees were macros — `EXPECT_EQ`, `JSON_THROW` — counted among the calls
//! muundo could not place.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::{CallEdge, CallResolution, OpenReason};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-open-why-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The call edges of a tree made of `files`.
fn edges(files: &[(&str, &str)]) -> Vec<CallEdge> {
    let dir = scratch();
    for (name, text) in files {
        std::fs::write(dir.join(name), text).expect("write");
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    report.call_edges
}

/// The edge whose written name ends with `name`.
fn the<'e>(edges: &'e [CallEdge], name: &str) -> &'e CallEdge {
    edges
        .iter()
        .find(|e| e.wrote.as_deref().unwrap_or(&e.callee).ends_with(name))
        .unwrap_or_else(|| panic!("an edge for {name}: {edges:?}"))
}

#[test]
fn a_macro_the_tree_defines_names_its_define() {
    let found = edges(&[
        (
            "check.h",
            "#pragma once\n#define CHECK(x) do { if (!(x)) abort(); } while (0)\n",
        ),
        (
            "use.cc",
            "#include \"check.h\"\nvoid go(int a) {\n  CHECK(a > 0);\n}\n",
        ),
    ]);
    let check = the(&found, "CHECK");
    assert_eq!(check.resolution, Some(CallResolution::Macro));
    assert_eq!(check.callee, "check.h::CHECK");
    assert_eq!(check.declaration_line, Some(2));
    assert_eq!(
        check.open_reason, None,
        "an answered call has no open reason"
    );
}

#[test]
fn a_macro_in_a_header_the_grammar_recovers_from_is_still_named() {
    // googlemock's `MATCHER` is no C++ the grammar reads, and leveldb's
    // `ASSERT_LEVELDB_OK` is defined right after it.
    let found = edges(&[
        (
            "testutil.h",
            "namespace leveldb {\nnamespace test {\n\nMATCHER(IsOK, \"\") { return arg.ok(); }\n\n\
             #define EXPECT_LEVELDB_OK(expression) \\\n  EXPECT_THAT(expression, leveldb::test::IsOK())\n\
             #define ASSERT_LEVELDB_OK(expression) \\\n  ASSERT_THAT(expression, leveldb::test::IsOK())\n",
        ),
        ("use.cc", "#include \"testutil.h\"\nvoid go() {\n  ASSERT_LEVELDB_OK(f());\n}\n"),
    ]);
    let ok = the(&found, "ASSERT_LEVELDB_OK");
    assert_eq!(ok.resolution, Some(CallResolution::Macro));
    assert_eq!(ok.callee, "testutil.h::ASSERT_LEVELDB_OK");
    assert_eq!(ok.declaration_line, Some(8));
}

#[test]
fn each_open_call_carries_the_reason_it_stayed_open() {
    let found = edges(&[(
        "app.ts",
        "export function go(res: any, o: any) {\n\
         \x20 res.end();\n\
         \x20 make().send();\n\
         \x20 Unknown.run();\n\
         \x20 o[\"m\"]();\n\
         \x20 eval('1');\n\
         }\n\
         function make(): any { return 1; }\n\
         // The tree declares each name, so none of the calls left it.\n\
         export class Here { end() {} send() {} run() {} }\n",
    )]);
    let reason = |name: &str| the(&found, name).open_reason;
    assert_eq!(reason("end"), Some(OpenReason::ReceiverTypeUnknown));
    assert_eq!(reason("send"), Some(OpenReason::ReturnTypeUnknown));
    assert_eq!(reason("run"), Some(OpenReason::QualifierNotDeclared));
    assert_eq!(reason("[\"m\"]"), Some(OpenReason::ComputedName));
    assert_eq!(reason("eval"), Some(OpenReason::Eval));
    for edge in &found {
        assert_eq!(
            edge.open_reason.is_some(),
            edge.resolution == Some(CallResolution::Undetermined),
            "a reason exactly on an open call: {edge:?}",
        );
    }
}

#[test]
fn a_python_member_of_self_and_an_implicit_call_say_so() {
    let found = edges(&[(
        "t.py",
        "class T:\n    def go(self, xs):\n        self.missing()\n        self.box.put()\n        for x in xs:\n            pass\n\n\
         class Box:\n    def put(self):\n        pass\n\n    def __iter__(self):\n        return self\n",
    )]);
    assert_eq!(
        the(&found, "self.missing").open_reason,
        Some(OpenReason::SelfMemberNotDeclared)
    );
    assert_eq!(
        the(&found, "self.box.put").open_reason,
        Some(OpenReason::FieldTypeUnknown)
    );
    assert_eq!(
        the(&found, "__iter__").open_reason,
        Some(OpenReason::ImplicitCall)
    );
}

#[test]
fn a_bare_name_says_where_it_may_come_from() {
    let found = edges(&[
        (
            "Use.cs",
            "class Use {\n  void Go() {\n    Helper();\n  }\n}\n",
        ),
        (
            "star.py",
            "from elsewhere import *\n\ndef go():\n    helper()\n",
        ),
        ("plain.py", "def go():\n    nobody()\n"),
    ]);
    assert_eq!(
        the(&found, "Helper").open_reason,
        Some(OpenReason::ImplicitReceiver),
        "inside a C# class, a bare name may be a member of `this`",
    );
    assert_eq!(
        the(&found, "helper").open_reason,
        Some(OpenReason::WildcardImport)
    );
    assert_eq!(
        the(&found, "nobody").open_reason,
        Some(OpenReason::NameNotDeclared)
    );
}
