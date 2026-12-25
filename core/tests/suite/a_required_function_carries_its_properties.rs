//! CommonJS: `module.exports = User` with `User.count = function (fn) {…}`
//! written beside it. A `require` of the file binds `User`, and
//! `User.count(…)` reaches that property — express's examples write their
//! models this way. A default export that is a VALUE carries nothing: ky's
//! `const ky = createInstance()` beside a `ky.create = …` written inside
//! `createInstance` must not lend it that member.

use muundo_core::models::CallResolution;

fn analyzed(files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
    // Both tests write two files and run at once: the count alone named one
    // directory for both, and each wiped the other's tree.
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cjs-default-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in files {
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
    report
}

fn at(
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
fn a_required_constructor_function_carries_the_properties_assigned_to_it() {
    let report = analyzed(&[
        (
            "user.js",
            "module.exports = User;\n\
             function User(name) {\n\
             \x20 this.name = name;\n\
             }\n\
             User.count = function (fn) {\n\
             \x20 fn(null, 1);\n\
             };\n",
        ),
        (
            "index.js",
            "var User = require('./user');\n\
             User.count(function (err, n) {});\n",
        ),
    ]);
    assert!(
        at(&report, "index.js", 2)
            .iter()
            .any(|(c, r)| c == "user.js::User::count" && *r == Some(CallResolution::InTree)),
        "{:?}",
        at(&report, "index.js", 2)
    );
}

#[test]
fn a_default_export_that_is_a_value_lends_no_member() {
    let report = analyzed(&[
        (
            "source/index.ts",
            "const createInstance = () => {\n\
             \x20 const ky: any = (input: string) => input;\n\
             \x20 ky.create = () => createInstance();\n\
             \x20 return ky;\n\
             };\n\
             const ky = createInstance();\n\
             export default ky;\n",
        ),
        (
            "test/base.ts",
            "import ky from '../source/index.js';\n\
             ky.create();\n",
        ),
    ]);
    // What `createInstance` returns may answer it; the import rule may not,
    // because the export is a value and not a declaration with members.
    let placed: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "test/base.ts" && e.line_number == 2)
        .map(|e| (e.callee.clone(), e.placed_by))
        .collect();
    assert!(
        placed
            .iter()
            .all(|(_, by)| *by != Some(muundo_core::models::Placement::Import)),
        "{placed:?}"
    );
}
