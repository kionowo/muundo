//! TypeScript: a member typed `typeof X` IS the `X` its declaring file names.
//! ky's `KyInstance` writes `readonly retry: typeof retry`, and `ky.retry(…)`
//! reaches the `retry` that file imports — as the checker names it. A type
//! alias of an object type names its members as an interface does.

use muundo_core::models::CallResolution;

fn edges_at(
    report: &muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
) -> Vec<(String, Option<CallResolution>)> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| (e.callee.clone(), e.resolution))
        .collect()
}

#[test]
fn ky_retry_reaches_the_retry_its_instance_type_names() {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-typeof-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in [
        (
            "source/core/constants.ts",
            "export const retry = (options?: {limit: number}) => ({options});\n\
             export function stop() { return 1; }\n",
        ),
        (
            "source/types/ky.ts",
            "import {type stop, type retry} from '../core/constants.js';\n\
             export type KyInstance = {\n\
             \tget: (url: string) => string;\n\
             \treadonly stop: typeof stop;\n\
             \treadonly retry: typeof retry;\n\
             \treadonly fetch: typeof fetch;\n\
             };\n",
        ),
        (
            "source/index.ts",
            "import type {KyInstance} from './types/ky.js';\n\
             const createInstance = (): KyInstance => ({} as KyInstance);\n\
             const ky = createInstance();\n\
             export default ky;\n",
        ),
        (
            "test/hooks.ts",
            "import ky from '../source/index.js';\n\
             ky.retry({limit: 1});\n\
             ky.stop();\n\
             ky.get('x');\n\
             ky.fetch('y');\n",
        ),
    ] {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let in_tree = |line: u32, callee: &str| {
        let found = edges_at(&report, "test/hooks.ts", line);
        assert!(
            found
                .iter()
                .any(|(c, r)| c == callee && *r == Some(CallResolution::InTree)),
            "line {line}: expected {callee}, got {found:?}"
        );
    };
    in_tree(2, "source/core/constants.ts::retry");
    in_tree(3, "source/core/constants.ts::stop");
    in_tree(4, "source/types/ky.ts::KyInstance::get");
    // `typeof fetch` names a global no file here declares: nothing in-tree.
    let fetch = edges_at(&report, "test/hooks.ts", 5);
    assert!(
        fetch
            .iter()
            .all(|(_, r)| *r != Some(CallResolution::InTree)),
        "{fetch:?}"
    );
}
