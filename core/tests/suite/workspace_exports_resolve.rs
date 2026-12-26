//! A named workspace export is evidence for an inter-package import.

use muundo_core::models::{CallResolution, DependencyResolution};
use muundo_core::{analyze, AnalyzeOptions};

#[test]
fn a_workspace_export_reaches_its_source_across_packages() {
    let root = std::env::temp_dir().join(format!("muundo-workspace-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("packages/core/src")).unwrap();
    std::fs::create_dir_all(root.join("packages/workflows/src")).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    std::fs::write(root.join("packages/workflows/package.json"),
        r#"{"name":"@archon/workflows","exports":{"./attention-watch":"./src/attention-watch.ts"}}"#).unwrap();
    std::fs::write(
        root.join("packages/core/package.json"),
        r#"{"name":"@archon/core"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("packages/workflows/src/attention-watch.ts"),
        "export function watchAttentionQueue(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/workflows/src/private.ts"),
        "export function hidden(): number { return 2; }\n",
    )
    .unwrap();
    std::fs::write(root.join("packages/core/src/use.ts"),
        "import { watchAttentionQueue } from '@archon/workflows/attention-watch';\nexport function run(): number { return watchAttentionQueue(); }\n").unwrap();
    std::fs::write(root.join("packages/core/src/bad.ts"),
        "import { hidden } from '@archon/workflows/private';\nexport function bad(): number { return hidden(); }\n").unwrap();

    let report = analyze(&AnalyzeOptions {
        root: root.clone(),
        ..AnalyzeOptions::default()
    })
    .unwrap();
    assert!(
        report
            .call_edges
            .iter()
            .any(|e| e.file_path == "packages/core/src/use.ts"
                && e.callee == "packages/workflows/src/attention-watch.ts::watchAttentionQueue"
                && e.resolution == Some(CallResolution::InTree)),
        "edges: {:?}",
        report.call_edges
    );
    assert!(
        report
            .dependencies
            .iter()
            .any(|d| d.source == "packages/core/src/use.ts"
                && d.resolution == Some(DependencyResolution::InTree)),
        "dependencies: {:?}",
        report.dependencies
    );
    assert!(report
        .dependencies
        .iter()
        .any(|d| d.source == "packages/core/src/bad.ts"
            && d.target == "@archon/workflows/private"
            && d.resolution == Some(DependencyResolution::Unresolved)));
    let _ = std::fs::remove_dir_all(root);
}
