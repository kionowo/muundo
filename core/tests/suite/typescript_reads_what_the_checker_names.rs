//! TypeScript and JavaScript calls the way immer and excalidraw write them —
//! each case a call muundo missed, or misplaced, against the TypeScript
//! checker.
//!
//! In a JavaScript file a destructured name is its binding, whatever filled
//! it, and a local hides an import of its name. A module constant filled by a
//! factory that returns its own function by name runs that function. An
//! exported constant naming another value's member is a declaration a call
//! reaches. A class field wrapping its function is that function, and a
//! field written with an indexed access type is the member it names.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-ts-checker-{}-{}",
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
            e.declaration_line,
        )
    })
    .collect()
}

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String, Option<u32>)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _, _)| f == file && *l == line)
        .map(|(_, _, c, r, d)| format!("{c} [{r}] @{d:?}"))
        .collect();
    named.sort();
    named
}

const IMMER: &str = "class Immer {\n  produce = (base, recipe) => base\n}\nconst immer = new Immer()\nexport const produce = immer.produce\n";

/// `produce(…)` imported from a module exporting `const produce =
/// immer.produce` reaches that constant; `const {produce} = new Immer()`
/// inside a test hides the import and is the binding.
#[test]
fn an_exported_member_is_a_declaration_and_a_local_hides_it() {
    let found = answers(&[
        ("src/immer.ts", IMMER),
        (
            "tests/a.js",
            "import {produce} from \"../src/immer\"\n\nproduce(1)\n\nfunction t() {\n  const {produce} = new Immer()\n  produce(2)\n}\n",
        ),
    ]);
    assert_eq!(
        on(&found, "tests/a.js", 3),
        vec!["src/immer.ts::produce [Some(InTree)] @None".to_string()]
    );
    assert_eq!(
        on(&found, "tests/a.js", 7),
        vec!["produce [Some(Local)] @Some(6)".to_string()]
    );
}

/// `const immerReducer = createImmerReducer(produce)`, where the factory
/// returns its own `immerReducer`: a call to the constant runs the inner one.
#[test]
fn a_factory_constant_runs_what_the_factory_returns() {
    let found = answers(&[(
        "tests/u.js",
        "const createImmerReducer = produce => {\n  const immerReducer = (state, action) => produce(state)\n  return immerReducer\n}\n\nconst immerReducer = createImmerReducer(p => p)\nimmerReducer(1, 2)\n",
    )]);
    assert_eq!(
        on(&found, "tests/u.js", 7),
        vec!["tests/u.js::createImmerReducer::immerReducer [Some(InTree)] @None".to_string()]
    );
}

/// `public updateScene = withBatchedUpdates((data) => …)` is a method
/// `App.updateScene`, and `API.updateScene`, written `InstanceType<typeof
/// App>["updateScene"]`, is that method to the checker.
#[test]
fn a_wrapped_field_and_an_indexed_type_name_the_method() {
    let found = answers(&[
        (
            "src/App.tsx",
            "const withBatchedUpdates = (f: any) => f\nexport class App {\n  public updateScene = withBatchedUpdates(\n    (data: number) => data,\n  )\n}\n",
        ),
        (
            "tests/api.ts",
            "import type { App } from \"../src/App\"\nexport class API {\n  static updateScene: InstanceType<typeof App>[\"updateScene\"] = (...args) => {\n    return 1\n  }\n}\n",
        ),
        ("tests/use.test.ts", "import { API } from \"./api\"\nAPI.updateScene(1)\n"),
    ]);
    assert!(
        on(&found, "tests/use.test.ts", 2)
            .iter()
            .any(|a| a.starts_with("src/App.tsx::App::updateScene [Some(InTree)]")),
        "{:?}",
        on(&found, "tests/use.test.ts", 2)
    );
}
