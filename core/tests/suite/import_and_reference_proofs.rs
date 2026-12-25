//! Regression proofs for imported receivers and C++ reference declarators.
use std::sync::atomic::{AtomicUsize, Ordering};

fn analyze(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-import-reference-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    for (name, source) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        ..Default::default()
    })
    .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    report
}

#[test]
fn reference_returning_methods_keep_their_owner_and_calls() {
    let report = analyze(&[(
        "main.cpp",
        r#"
struct Box {
    Box& self() { return *this; }
    const Box& view() const { return *this; }
    Box&& take() { return static_cast<Box&&>(*this); }
    Box* ptr() { return this; }
    Box& other();
};
void touch() {}
Box& Box::other() { touch(); return *this; }
int main() { Box b; b.self(); b.view(); b.take(); b.ptr(); b.other(); }
"#,
    )]);
    assert!(
        report
            .call_edges
            .iter()
            .any(|e| e.caller == "main.cpp::Box::other" && e.callee == "main.cpp::touch"),
        "{:?}",
        report.call_edges
    );
    for name in ["self", "view", "take", "ptr", "other"] {
        let qualified = format!("main.cpp::Box::{name}");
        assert!(
            report
                .entities
                .iter()
                .any(|e| e.qualified_name == qualified),
            "missing {qualified}"
        );
        assert!(
            report
                .call_edges
                .iter()
                .any(|e| e.callee == qualified && format!("{:?}", e.resolution) == "Some(InTree)"),
            "unresolved {qualified}"
        );
    }
}

#[test]
fn a_field_named_like_an_import_keeps_its_declared_type() {
    let report = analyze(&[
        (
            "app.ts",
            r####"export class ActionManager {
  executeAction(name: string): string {
    console.log('ActionManager.executeAction');
    return name;
  }
}

class App {
  actionManager: ActionManager = new ActionManager();
  refreshEditorInterface(): number {
    console.log('App.refreshEditorInterface');
    return 1;
  }
}

declare global {
  interface Window {
    h: {
      app: InstanceType<typeof App>;
      count: number;
    };
  }
}

export default App;
"####,
        ),
        (
            "main.ts",
            r####"import App from './app';

(globalThis as unknown as { window: unknown }).window = {
  h: { app: new App(), count: 0 },
};
const { h } = window;

h.app.refreshEditorInterface();
h.app.actionManager.executeAction('undo');
"####,
        ),
    ]);
    for (line, target) in [
        (8, "app.ts::App::refreshEditorInterface"),
        (9, "app.ts::ActionManager::executeAction"),
    ] {
        let answers: Vec<_> = report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "main.ts" && e.line_number == line)
            .map(|e| (e.callee.as_str(), format!("{:?}", e.resolution)))
            .collect();
        assert_eq!(answers, vec![(target, "Some(InTree)".to_string())]);
    }
}

#[test]
fn a_direct_import_receiver_still_resolves() {
    let report = analyze(&[
        ("utils.js", "export function etag() { return 1; }"),
        (
            "main.js",
            "import * as utils from './utils';\nutils.etag();\n",
        ),
    ]);
    assert!(
        report.call_edges.iter().any(|e| e.file_path == "main.js"
            && e.line_number == 2
            && e.callee.starts_with("utils.js::")
            && e.callee.ends_with("etag")
            && format!("{:?}", e.resolution) == "Some(InTree)"),
        "{:?}",
        report.call_edges
    );
}
