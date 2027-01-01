//! Public synthetic module: authors structured metadata on an ordinary import.
use muundo_core::diff::{diff, DiffSpec};
use muundo_core::languages::{self, ExtractInput, FileFacts, LanguageModule};
use muundo_core::models::{Dependency, DependencyResolution, DependencyStrength, DependencyType};
use muundo_core::verify::{verify, VerifyLimits};
use muundo_core::{
    analyze_with_parse_cache, AnalysisReport, AnalyzeOptions, CancellationToken, ParseCache,
};
use serde_json::{json, Value};
use std::path::PathBuf;

struct EvidenceModule;
impl LanguageModule for EvidenceModule {
    fn name(&self) -> &'static str {
        "evidence"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["evm"]
    }
    fn grammar(&self) -> languages::tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }
    fn version(&self) -> &'static str {
        "1.0.0-test"
    }
    fn grammar_version(&self) -> &'static str {
        "1.0.0-test"
    }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) {
        let mut stack = vec![input.tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "call" {
                let function = node.child_by_field_name("function").unwrap();
                let args = node.child_by_field_name("arguments").unwrap();
                let value = args.named_child(0).unwrap();
                if &input.source[function.byte_range()] == "ref" && value.kind() == "string" {
                    let raw = input.source[value.byte_range()].trim_matches('"');
                    let mut edge = Dependency::declared(
                        input.file_path,
                        raw,
                        DependencyType::Imports,
                        DependencyStrength::Strong,
                    )
                    .at_line(node.start_position().row as u32 + 1);
                    if let Some(name) = args.named_child(1) {
                        let name = input.source[name.byte_range()].trim_matches('"');
                        edge.metadata.insert(
                            "names".into(),
                            json!([{"name":name,"alias":"local","flags":[true,null,7]}]),
                        );
                        // Deliberately pass a machine-local path to exercise the same
                        // report redaction rule that protects entity metadata.
                        edge.metadata
                            .insert("location".into(), json!({"file":input.file_path}));
                    }
                    out.dependencies.push(edge);
                }
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }
}
struct TempTree(PathBuf);
impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn dependency_metadata_survives_cache_report_resolution_verification_and_diff() {
    languages::register(vec![Box::new(EvidenceModule)]).unwrap();
    let root = TempTree(std::env::temp_dir().join(format!(
            "muundo-dependency-evidence-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    let src = root.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("driver.evm"),
        "ref(\"module\", \"first\")\nref(\"module\", \"second\")\nref(\"module\")\n",
    )
    .unwrap();
    std::fs::write(src.join("module.evm"), "pass\n").unwrap();
    let cache = ParseCache::open(root.0.join("cache")).unwrap();
    let options = AnalyzeOptions {
        root: src.clone(),
        languages: vec!["evidence".into()],
        ..Default::default()
    };
    let run =
        || analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache)).unwrap();
    let report = run();
    assert!(report.is_complete());
    let deps = |r: &AnalysisReport| serde_json::to_value(&r.dependencies).unwrap();
    assert_eq!(report.dependencies.len(), 3);
    for i in 0..3 {
        let d = report
            .dependencies
            .iter()
            .find(|d| d.line == Some(i as u32 + 1))
            .expect("dep at source line");
        assert_eq!(d.source, "driver.evm");
        assert_eq!(d.target, "module");
        assert_eq!(d.resolved_target.as_deref(), Some("module.evm"));
        assert_eq!(d.resolution, Some(DependencyResolution::InTree));
        assert_eq!(d.line, Some(i as u32 + 1));
        if i < 2 {
            let name = if i == 0 { "first" } else { "second" };
            assert_eq!(
                d.metadata.get("names"),
                Some(&json!([{"name":name,"alias":"local","flags":[true,null,7]}]))
            );
            assert_eq!(
                d.metadata.get("location"),
                Some(&json!({"file":"driver.evm"}))
            );
        } else {
            assert!(d.metadata.is_empty());
        }
    }
    let fresh = deps(&report);
    assert!(fresh
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["line"] == 3)
        .unwrap()
        .get("metadata")
        .is_none());
    assert!(cache.parsed() > 0);
    let warm = run();
    assert!(cache.reused() > 0);
    assert_eq!(deps(&warm), fresh);
    let encoded = serde_json::to_vec(&report).unwrap();
    let roundtrip: AnalysisReport = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(deps(&roundtrip), fresh);
    let check = |r: &AnalysisReport| {
        verify(
            r,
            &src,
            None,
            VerifyLimits::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert!(check(&roundtrip).verified);
    let mut changed = roundtrip.clone();
    changed
        .dependencies
        .iter_mut()
        .find(|d| d.line == Some(1))
        .unwrap()
        .metadata
        .insert("names".into(), json!([{"name":"changed"}]));
    let verdict = check(&changed);
    assert!(!verdict.verified);
    assert!(verdict.divergent_fields.iter().any(|f| f == "dependencies"));
    let delta = diff(&report, &changed, &DiffSpec::default());
    assert!(delta.dependencies.added.is_empty());
    assert!(delta.dependencies.removed.is_empty());
    assert_eq!(
        delta.dependencies.metadata_changed,
        ["driver.evm -> module"]
    );
    let bounded = diff(
        &report,
        &changed,
        &DiffSpec {
            max_items: Some(0),
            ..Default::default()
        },
    );
    assert!(bounded.dependencies.metadata_changed.is_empty());
    assert!(bounded
        .truncated
        .iter()
        .any(|t| t.field == "dependencies.metadata_changed"));
    let unchanged = serde_json::to_value(diff(&report, &warm, &DiffSpec::default())).unwrap();
    assert!(unchanged["dependencies"].get("metadata_changed").is_none());
}

#[test]
fn absent_metadata_is_backwards_readable_and_nonempty_json_roundtrips() {
    let edge = Dependency::declared(
        "a",
        "b",
        DependencyType::Imports,
        DependencyStrength::Strong,
    );
    let old_wire = serde_json::to_value(&edge).unwrap();
    assert!(old_wire.get("metadata").is_none());
    let decoded: Dependency = serde_json::from_value(old_wire.clone()).unwrap();
    assert!(decoded.metadata.is_empty());
    assert_eq!(serde_json::to_value(decoded).unwrap(), old_wire);
    let mut supplied = old_wire.clone();
    supplied["metadata"] = json!({"named":[{"name":"item","as":"alias"}],"scalar":false});
    let decoded: Dependency = serde_json::from_value(supplied.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), supplied);
    let mut malformed = old_wire;
    malformed["metadata"] = Value::Array(vec![]);
    assert!(serde_json::from_value::<Dependency>(malformed).is_err());
}
