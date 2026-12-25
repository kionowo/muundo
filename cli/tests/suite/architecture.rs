//! `muundo architecture` and `muundo diff --declared` — the verdict a gate
//! keys on, the drawing beside it, and what a change does to both.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-architecture-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write the source files of a tree.
fn tree(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        std::fs::create_dir_all(root.join(path).parent().expect("dir")).expect("dir");
        std::fs::write(root.join(path), text).expect("source");
    }
}

/// Analyse `root` into `<dir>/<name>.json` and return the path.
fn analyze_to(dir: &Path, name: &str, root: &Path) -> PathBuf {
    let out = Command::new(BIN)
        .args(["analyze", "--root"])
        .arg(root)
        .output()
        .expect("run analyze");
    assert!(out.status.success(), "analyze failed: {out:?}");
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, out.stdout).expect("report");
    path
}

/// Run muundo, and return the exit code and the envelope.
fn run(args: &[&std::ffi::OsStr]) -> (i32, serde_json::Value) {
    let out = Command::new(BIN).args(args).output().expect("run muundo");
    let envelope = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or(serde_json::json!({}));
    (out.status.code().unwrap_or(-1), envelope)
}

const WEB: (&str, &str) = ("web/page.py", "def show():\n    return 1\n");
const DB: (&str, &str) = ("db/store.py", "def load():\n    return 1\n");
const WEB_USES_DB: (&str, &str) = (
    "web/page.py",
    "from db.store import load\n\n\ndef show():\n    return load()\n",
);
const DECLARATION: &str = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"web/**\"]\n[[container]]\nname = \"db\"\npaths = [\"db/**\"]\n[[rule]]\nid = \"web-keeps-off-the-db\"\nfrom = \"web\"\nto = \"db\"\nallowed = false\n";

#[test]
fn a_violation_exits_1_and_the_drawing_reads_back_as_the_declaration() {
    let dir = scratch("draw");
    let root = dir.join("tree");
    tree(&root, &[WEB_USES_DB, DB]);
    let report = analyze_to(&dir, "report", &root);
    let declared = dir.join("architecture.toml");
    std::fs::write(&declared, DECLARATION).expect("declaration");
    let drawing = dir.join("architecture.mmd");
    let (code, envelope) = run(&[
        "architecture".as_ref(),
        "--report".as_ref(),
        report.as_os_str(),
        "--declared".as_ref(),
        declared.as_os_str(),
        "--draw".as_ref(),
        drawing.as_os_str(),
    ]);
    assert_eq!(code, 1, "{envelope:#}");
    assert_eq!(envelope["data"]["verdict"], "violated", "{envelope:#}");
    assert_eq!(envelope["data"]["crossings"][0]["edges"], 2, "{envelope:#}");
    let diagram = std::fs::read_to_string(&drawing).expect("a drawing");
    assert!(
        diagram.contains("$tags=\"muundo_observed+muundo_violated\""),
        "{diagram}"
    );

    // The drawing, handed back as the declaration, answers the same: the
    // observed relationship is not read as a permission.
    let (again, envelope) = run(&[
        "architecture".as_ref(),
        "--report".as_ref(),
        report.as_os_str(),
        "--declared".as_ref(),
        drawing.as_os_str(),
    ]);
    assert_eq!(again, 1, "{envelope:#}");

    // Never over the declaration itself.
    let (code, envelope) = run(&[
        "architecture".as_ref(),
        "--report".as_ref(),
        report.as_os_str(),
        "--declared".as_ref(),
        drawing.as_os_str(),
        "--draw".as_ref(),
        drawing.as_os_str(),
    ]);
    assert_eq!(
        (code, envelope["reason"].as_str()),
        (2, Some("invalid_request")),
        "{envelope:#}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every violation of kind `import` anywhere in the envelope, as
/// `(file, line)`.
fn import_violations(value: &serde_json::Value, out: &mut Vec<(String, serde_json::Value)>) {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("kind").and_then(|k| k.as_str()) == Some("import") {
                let file = map["file"].as_str().unwrap_or_default().to_string();
                out.push((file, map.get("line").cloned().unwrap_or_default()));
            }
            map.values().for_each(|v| import_violations(v, out));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| import_violations(v, out)),
        _ => {}
    }
}

/// The import violations `muundo architecture` finds in `files`.
fn import_violations_in(tag: &str, files: &[(&str, &str)]) -> Vec<(String, serde_json::Value)> {
    let dir = scratch(tag);
    let root = dir.join("tree");
    tree(&root, files);
    let report = analyze_to(&dir, "report", &root);
    let declared = dir.join("architecture.toml");
    std::fs::write(&declared, DECLARATION).expect("declaration");
    let (code, envelope) = run(&[
        "architecture".as_ref(),
        "--report".as_ref(),
        report.as_os_str(),
        "--declared".as_ref(),
        declared.as_os_str(),
    ]);
    assert_eq!(code, 1, "{envelope:#}");
    let mut found = Vec::new();
    import_violations(&envelope, &mut found);
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup();
    let _ = std::fs::remove_dir_all(&dir);
    found
}

#[test]
fn an_import_that_breaks_a_rule_names_its_line() {
    let python = import_violations_in(
        "import-line-py",
        &[
            (
                "web/page.py",
                "\"\"\"A page.\"\"\"\n\nimport os\nfrom db.store import load\n\n\ndef show():\n    return load(os.sep)\n",
            ),
            ("db/store.py", "def load(x):\n    return x\n"),
        ],
    );
    assert_eq!(
        python,
        vec![("web/page.py".to_string(), serde_json::json!(4))],
        "{python:?}"
    );

    let typescript = import_violations_in(
        "import-line-ts",
        &[
            (
                "web/page.ts",
                "// A page.\n\nimport {\n  load,\n} from '../db/store';\n\nexport function show() {\n  return load();\n}\n",
            ),
            ("db/store.ts", "export function load() {\n  return 1;\n}\n"),
        ],
    );
    assert_eq!(
        typescript,
        vec![("web/page.ts".to_string(), serde_json::json!(3))],
        "{typescript:?}"
    );
}

#[test]
fn what_cannot_be_drawn_is_refused_with_its_own_code() {
    let dir = scratch("undrawable");
    let root = dir.join("tree");
    tree(&root, &[WEB, DB]);
    let report = analyze_to(&dir, "report", &root);
    let declared = dir.join("architecture.toml");
    std::fs::write(&declared, DECLARATION).expect("declaration");
    let drawing = dir.join("architecture.dsl");
    let (code, envelope) = run(&[
        "architecture".as_ref(),
        "--report".as_ref(),
        report.as_os_str(),
        "--declared".as_ref(),
        declared.as_os_str(),
        "--draw".as_ref(),
        drawing.as_os_str(),
    ]);
    // Two containers in no system: Structurizr has no such thing.
    assert_eq!(
        (code, envelope["reason"].as_str()),
        (2, Some("not_drawable")),
        "{envelope:#}"
    );
    assert!(!drawing.exists(), "nothing half-drawn is left behind");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_diff_with_a_declaration_names_the_dependency_a_change_adds() {
    let dir = scratch("diff");
    let (before, after) = (dir.join("before"), dir.join("after"));
    tree(&before, &[WEB, DB]);
    tree(&after, &[WEB_USES_DB, DB]);
    let before = analyze_to(&dir, "before", &before);
    let after = analyze_to(&dir, "after", &after);
    let declared = dir.join("architecture.toml");
    std::fs::write(&declared, DECLARATION).expect("declaration");
    let (code, envelope) = run(&[
        "diff".as_ref(),
        "--before".as_ref(),
        before.as_os_str(),
        "--after".as_ref(),
        after.as_os_str(),
        "--declared".as_ref(),
        declared.as_os_str(),
    ]);
    assert_eq!(code, 0, "{envelope:#}");
    let change = &envelope["data"]["architecture"];
    assert_eq!(change["verdict_before"], "held", "{change:#}");
    assert_eq!(change["verdict_after"], "violated", "{change:#}");
    assert_eq!(change["forbidden_added"], 2, "{change:#}");
    let pair = &change["pairs"][0];
    assert_eq!(
        (pair["from"].as_str(), pair["to"].as_str()),
        (Some("web"), Some("db"))
    );
    assert_eq!(
        (pair["before"].as_u64(), pair["after"].as_u64()),
        (Some(0), Some(2))
    );
    assert_eq!(pair["rule"], "web-keeps-off-the-db");
    assert_eq!(change["rules"][0]["id"], "web-keeps-off-the-db");

    // Without a declaration, the diff is what it always was.
    let (_, plain) = run(&[
        "diff".as_ref(),
        "--before".as_ref(),
        before.as_os_str(),
        "--after".as_ref(),
        after.as_os_str(),
    ]);
    assert!(plain["data"].get("architecture").is_none(), "{plain:#}");
    let _ = std::fs::remove_dir_all(&dir);
}
