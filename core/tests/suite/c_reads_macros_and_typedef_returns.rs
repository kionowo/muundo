//! C the way lua writes it — each case a call muundo missed, or sent out of
//! the tree, against clang.
//!
//! `lua_pop(L, 1)` is a macro whose expansion calls `lua_settop`, and clang
//! records that call. `LUAI_FUNC lua_Unsigned luaH_getn (…);` declares
//! `luaH_getn`, the macro in front of a typedef notwithstanding.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-c-macros-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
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
    .map(|e| {
        (
            e.file_path.clone(),
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
        )
    })
    .collect()
}

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, c, r)| format!("{c} [{r}]"))
        .collect();
    named.sort();
    named
}

const LUA_H: &str = "#define LUAI_FUNC extern\ntypedef unsigned long lua_Unsigned;\ntypedef struct lua_State lua_State;\nLUAI_FUNC void lua_settop (lua_State *L, int idx);\nLUAI_FUNC lua_Unsigned luaH_getn (lua_State *L);\n#define lua_pop(L,n) lua_settop(L, -(n)-1)\n#define lua_drop(L) lua_pop(L, 1)\n";

const LAPI_C: &str = "#include \"lua.h\"\nvoid lua_settop (lua_State *L, int idx) { }\nlua_Unsigned luaH_getn (lua_State *L) { return 0; }\n";

const LAUXLIB_C: &str = "#include <stdio.h>\n#include \"lua.h\"\nvoid aux (lua_State *L) {\n  lua_pop(L, 1);\n  lua_drop(L);\n  luaH_getn(L);\n}\n";

/// A macro call is the calls its expansion makes, through the macros it
/// writes; a declaration a macro opens before a typedef return declares its
/// function.
#[test]
fn a_macro_is_what_it_expands_to() {
    let found = answers(&[
        ("lua.h", LUA_H),
        ("lapi.c", LAPI_C),
        ("lauxlib.c", LAUXLIB_C),
    ]);
    assert_eq!(
        on(&found, "lauxlib.c", 4),
        vec!["lapi.c::lua_settop [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "lauxlib.c", 5),
        vec!["lapi.c::lua_settop [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "lauxlib.c", 6),
        vec!["lapi.c::luaH_getn [Some(InTree)]".to_string()]
    );
}

/// `LUA_API lua_Number (lua_version) (lua_State *L);` declares `lua_version`,
/// though the grammar reads a call there; `checknext(ls, '{' /*}*/)` passes
/// two arguments, not three; a name two files define is undecided, never a
/// call out of the tree.
#[test]
fn a_parenthesised_typedef_a_comment_and_two_definitions() {
    let found = answers(&[
        (
            "lua.h",
            "#define LUA_API extern\ntypedef double lua_Number;\ntypedef struct lua_State lua_State;\nLUA_API lua_Number (lua_version) (lua_State *L);\nint luaopen_lib2 (lua_State *L);\n",
        ),
        ("lapi.c", "#include \"lua.h\"\nLUA_API lua_Number lua_version (lua_State *L) { return 0; }\n"),
        ("lib2.c", "#include \"lua.h\"\nint luaopen_lib2 (lua_State *L) { return 1; }\n"),
        ("lib22.c", "#include \"lua.h\"\nint luaopen_lib2 (lua_State *L) { return 2; }\n"),
        (
            "lparser.c",
            "#include <stdio.h>\n#include \"lua.h\"\nstatic void checknext (lua_State *ls, int c) { }\nint run (lua_State *L) {\n  checknext(L, '{' /*}*/);\n  lua_version(L);\n  return luaopen_lib2(L);\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "lparser.c", 5),
        vec!["lparser.c::checknext [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "lparser.c", 6),
        vec!["lapi.c::lua_version [Some(InTree)]".to_string()]
    );
    assert!(
        on(&found, "lparser.c", 7)
            .iter()
            .all(|a| !a.contains("Outside")),
        "{:?}",
        on(&found, "lparser.c", 7)
    );
}
