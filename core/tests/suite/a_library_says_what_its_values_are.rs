//! The types a library declares, read where the analysis is told the library
//! is installed — and only there.
//!
//! * `session.info.get(…)` where `session: Session` and the library declares
//!   `info` a `Dict[Any, Any]`: outside. Where it declares `info` an `Any`,
//!   as SQLAlchemy's `AsyncSession` does, the answer stays open.
//! * `for index in table.indexes` where `indexes: Set[Index]`: a call on
//!   `index` is the library's.
//! * `inspect.signature(f).parameters.get(…)`: what `signature` returns is
//!   written in the standard library's stub.
//! * `response.headers.get(…)` where `response: Response`: `lib.dom.d.ts`
//!   says `headers` is a `Headers`.
//!
//! Without the environment, each of these keeps the answer it had.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-library-types-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write one file, making the directories it needs.
fn put(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
}

/// A virtualenv holding one library and the stub of `inspect`.
fn environment(dir: &Path) -> PathBuf {
    let env = dir.join("env");
    let site = "lib/python3.12/site-packages";
    put(
        &env,
        &format!("{site}/fakesql/__init__.py"),
        "from .session import Session, AsyncSession\nfrom .schema import Table\n",
    );
    put(
        &env,
        &format!("{site}/fakesql/_typing.py"),
        "from typing import Any, Dict\n_InfoType = Dict[Any, Any]\n",
    );
    put(
        &env,
        &format!("{site}/fakesql/session.py"),
        "from typing import Any, TYPE_CHECKING\n\
         if TYPE_CHECKING:\n\
         \x20   from ._typing import _InfoType\n\
         class Session:\n\
         \x20   @property\n\
         \x20   def info(self) -> _InfoType: ...\n\
         class AsyncSession:\n\
         \x20   sync_session: Session\n\
         \x20   @property\n\
         \x20   def info(self) -> Any: ...\n",
    );
    put(
        &env,
        &format!("{site}/fakesql/schema.py"),
        "from typing import Set\n\
         class Index:\n\
         \x20   def create(self, bind) -> None: ...\n\
         class Table:\n\
         \x20   indexes: Set[Index]\n",
    );
    put(
        &env,
        &format!("{site}/fakesql-2.0.1.dist-info/METADATA"),
        "Name: fakesql\nVersion: 2.0.1\n",
    );
    put(
        &env,
        &format!("{site}/mypy/typeshed/stdlib/inspect.pyi"),
        "import sys\nimport types\n\
         if sys.version_info >= (3, 10):\n\
         \x20   def signature(obj) -> Signature: ...\n\
         class Signature:\n\
         \x20   @property\n\
         \x20   def parameters(self) -> types.MappingProxyType[str, Parameter]: ...\n",
    );
    env
}

/// The tree, beside the environment and not inside it: one module using the
/// library, and a class declaring every name the calls are spelled with.
fn tree(dir: &Path) -> PathBuf {
    let dir = &dir.join("tree");
    put(
        dir,
        "app/homonyms.py",
        "class Homonyms:\n\
         \x20   def get(self, key):\n\
         \x20       return key\n\
         \x20   def create(self, bind):\n\
         \x20       return bind\n",
    );
    put(
        dir,
        "app/use.py",
        "import inspect\n\
         from fakesql import Session, AsyncSession, Table\n\
         def sync(session: Session):\n\
         \x20   return session.info.get('k')\n\
         def asynchronous(session: AsyncSession):\n\
         \x20   session.sync_session.info.get('k')\n\
         \x20   return session.info.get('k')\n\
         def upgrade(table: Table, bind):\n\
         \x20   for index in table.indexes:\n\
         \x20       index.create(bind)\n\
         def has_tenant(factory):\n\
         \x20   return inspect.signature(factory).parameters.get('tenant_id')\n",
    );
    dir.to_path_buf()
}

/// The answer on each line of `app/use.py`, by the name the call ends with.
fn answers(dir: &Path, python_env: Option<PathBuf>) -> Vec<(u32, String, String)> {
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        python_env,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "app/use.py")
        .map(|e| {
            let wrote = e.wrote.clone().unwrap_or_else(|| e.callee.clone());
            (e.line_number, wrote, format!("{:?}", e.resolution))
        })
        .collect()
}

/// The answer to the call on `line` written ending in `name`.
fn on(found: &[(u32, String, String)], line: u32, name: &str) -> String {
    found
        .iter()
        .find(|(l, wrote, _)| *l == line && wrote.ends_with(name))
        .map(|(_, _, answer)| answer.clone())
        .unwrap_or_else(|| panic!("no `{name}` on line {line}: {found:?}"))
}

#[test]
fn a_python_library_types_its_values_where_its_environment_is_given() {
    let dir = scratch();
    let root = tree(&dir);
    let env = environment(&dir);
    let found = answers(&root, Some(env));
    assert_eq!(on(&found, 4, "info.get"), "Some(Outside)", "{found:?}");
    assert_eq!(on(&found, 6, "info.get"), "Some(Outside)", "{found:?}");
    assert_ne!(
        on(&found, 7, "info.get"),
        "Some(Outside)",
        "Any keeps it open: {found:?}"
    );
    assert_eq!(on(&found, 10, "create"), "Some(Outside)", "{found:?}");
    assert_eq!(on(&found, 12, "get"), "Some(Outside)", "{found:?}");
}

#[test]
fn without_the_environment_nothing_is_read() {
    let dir = scratch();
    let root = tree(&dir);
    let found = answers(&root, None);
    for (line, name) in [(4, "info.get"), (10, "create"), (12, "get")] {
        assert_ne!(
            on(&found, line, name),
            "Some(Outside)",
            "line {line}: {found:?}"
        );
    }
}

#[test]
fn what_was_read_is_recorded_with_its_version() {
    let dir = scratch();
    let root = tree(&dir);
    let env = environment(&dir);
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root,
        python_env: Some(env),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let read = &report.analyzer_provenance.resolvers["library-types"];
    assert!(read.contains("python:fakesql=2.0.1"), "{read}");
    assert!(read.contains("python:stdlib="), "{read}");
}

#[test]
fn the_platform_types_its_objects_where_a_typescript_lib_is_given() {
    let dir = scratch();
    put(
        &dir,
        "typescript/lib/lib.dom.d.ts",
        "interface Response { readonly headers: Headers; }\n\
         interface Headers { get(name: string): string | null; }\n",
    );
    put(
        &dir,
        "typescript/package.json",
        "{ \"version\": \"5.8.3\" }\n",
    );
    let root = dir.join("web");
    put(
        &root,
        "client.ts",
        "export class Homonyms { get(): void {} }\n\
         export function id(response: Response): string | null {\n\
         \x20 return response.headers.get('X-Request-Id');\n\
         }\n",
    );
    let answer = |lib: Option<PathBuf>| {
        muundo_core::analyze(&muundo_core::AnalyzeOptions {
            root: root.clone(),
            typescript_lib: lib,
            ..muundo_core::AnalyzeOptions::default()
        })
        .expect("analysis succeeds")
        .call_edges
        .iter()
        .find(|e| e.line_number == 3)
        .map(|e| format!("{:?}", e.resolution))
        .unwrap_or_default()
    };
    assert_eq!(answer(Some(dir.join("typescript/lib"))), "Some(Outside)");
    assert_ne!(answer(None), "Some(Outside)");
}

#[test]
fn a_python_library_and_the_platform_naming_one_type_answer_each_for_its_own_language() {
    // A Python library declares a `Response` too, whose `headers` is
    // another type: the TypeScript call is judged by the platform's, and the
    // two declarations do not cancel each other out.
    let dir = scratch();
    let env = environment(&dir);
    put(
        &env,
        "lib/python3.12/site-packages/fakeweb/__init__.py",
        "class MutableHeaders:\n\
         \x20   def get(self, key): ...\n\
         class Response:\n\
         \x20   headers: MutableHeaders\n",
    );
    put(
        &dir,
        "typescript/lib/lib.dom.d.ts",
        "interface Response { readonly headers: Headers; }\n\
         interface Headers { get(name: string): string | null; }\n",
    );
    let root = dir.join("both");
    put(
        &root,
        "web/client.ts",
        "export class Homonyms { get(): void {} }\n\
         export function id(response: Response): string | null {\n\
         \x20 return response.headers.get('X-Request-Id');\n\
         }\n",
    );
    put(
        &root,
        "api/serve.py",
        "from fakeweb import Response\n\
         def header(response: Response):\n\
         \x20   return response.headers.get('k')\n",
    );
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        python_env: Some(env),
        typescript_lib: Some(dir.join("typescript/lib")),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let answer = |file: &str, line: u32| {
        report
            .call_edges
            .iter()
            .find(|e| e.file_path == file && e.line_number == line)
            .map(|e| format!("{:?}", e.resolution))
            .unwrap_or_default()
    };
    assert_eq!(answer("web/client.ts", 3), "Some(Outside)");
    assert_eq!(answer("api/serve.py", 3), "Some(Outside)");
}
