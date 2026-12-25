//! CommonJS members resolve from exports, not from coincidentally matching names.
use std::sync::atomic::{AtomicUsize, Ordering};

fn analyze(files: &[(&str, &str)]) -> muundo_core::AnalysisReport {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-cjs-member-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    for (name, source) in files {
        std::fs::write(root.join(name), source).unwrap();
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        ..Default::default()
    })
    .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    report
}

fn check_exports(source: &str, expected: Option<&str>) {
    let report = analyze(&[
        ("utils.js", source),
        (
            "main.js",
            "const renamed = require('./utils');\nrenamed.etag();\n",
        ),
    ]);
    let edges: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "main.js" && e.line_number == 2)
        .collect();
    assert_eq!(edges.len(), 1);
    let targets: Vec<_> = edges
        .iter()
        .filter(|e| format!("{:?}", e.resolution) == "Some(InTree)")
        .map(|e| e.callee.as_str())
        .collect();
    assert_eq!(
        targets,
        expected.into_iter().collect::<Vec<_>>(),
        "{source}: {edges:?}"
    );
}

#[test]
fn explicitly_exported_properties_keep_their_actual_function_identity() {
    for (source, target) in [
        (
            "function actual(){}; exports.etag=actual;",
            "utils.js::actual",
        ),
        (
            "function actual(){}; module.exports.etag=actual;",
            "utils.js::actual",
        ),
        ("exports.etag=function() {};", "utils.js::exports::etag"),
        (
            "module.exports.etag=()=>{};",
            "utils.js::module::exports::etag",
        ),
        (
            "function actual(){}; module.exports={etag:actual};",
            "utils.js::actual",
        ),
        (
            "function etag(){}; module.exports={etag};",
            "utils.js::etag",
        ),
        ("module.exports={etag(){}};", "utils.js::etag"),
    ] {
        check_exports(source, Some(target));
    }
}

#[test]
fn private_overwritten_and_detached_exports_are_not_callable_proofs() {
    for source in [
        "function etag(){}; module.exports={};",
        "function actual(){}; exports.etag=actual; exports.etag=unknown;",
        "function actual(){}; exports.etag=actual; module.exports={};",
        "function actual(){}; module.exports={}; exports.etag=actual;",
        "function actual(){}; exports.etag=actual; if (flag) module.exports={};",
        "function actual(){}; exports.etag=actual; delete exports.etag;",
        "function actual(){}; exports.etag=actual; exports[key]=unknown;",
    ] {
        check_exports(source, None);
    }
}

#[test]
fn a_long_forwarding_chain_has_no_arbitrary_depth_limit() {
    let mut files = vec![
        (
            "main.js".to_string(),
            "const renamed = require('./hop0');\nrenamed.etag();\n".to_string(),
        ),
        (
            "utils.js".to_string(),
            "function actual(){}; exports.etag=actual;".to_string(),
        ),
    ];
    for i in 0..8 {
        let next = if i == 7 {
            "utils".to_string()
        } else {
            format!("hop{}", i + 1)
        };
        files.push((
            format!("hop{i}.js"),
            format!("module.exports = require('./{next}');"),
        ));
    }
    let borrowed: Vec<_> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let report = analyze(&borrowed);
    assert!(
        report.call_edges.iter().any(|e| e.file_path == "main.js"
            && e.callee == "utils.js::actual"
            && format!("{:?}", e.resolution) == "Some(InTree)"),
        "{:?}",
        report.call_edges
    );
}

#[test]
fn a_forwarding_cycle_terminates_without_borrowing_a_private_function() {
    let report = analyze(&[
        (
            "main.js",
            "const renamed = require('./a');\nrenamed.etag();\n",
        ),
        ("a.js", "module.exports=require('./b'); function etag(){}"),
        ("b.js", "module.exports=require('./a');"),
    ]);
    assert!(
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "main.js")
            .all(|e| format!("{:?}", e.resolution) != "Some(InTree)"),
        "{:?}",
        report.call_edges
    );
}

#[test]
fn a_shadowed_or_reassigned_receiver_does_not_borrow_the_import() {
    for source in [
        "function require() { return {}; } const renamed = require('./utils');\nrenamed.etag();\n",
        "const renamed = require('./utils');\nfunction run(holder) { holder.renamed.etag(); }\n",
        "const renamed = require('./utils');\nfunction run(renamed) { renamed.etag(); }\n",
        "let renamed = require('./utils');\nrenamed = other; renamed.etag();\n",
        "const renamed = require('./utils');\nfunction run() { const renamed = other; renamed.etag(); }\n",
    ] {
        let report = analyze(&[("utils.js", "function actual(){}; exports.etag=actual;"), ("main.js", source)]);
        assert!(report.call_edges.iter().filter(|e| e.file_path == "main.js").all(|e| e.callee != "utils.js::actual"), "{source}: {:?}", report.call_edges);
    }
}

#[test]
fn a_replaced_or_conditional_forward_is_not_followed() {
    for body in [
        "module.exports=require('./utils'); module.exports={};",
        "if (flag) module.exports=require('./utils');",
        "module.exports=require('./utils'); if(flag) module.exports={};",
    ] {
        let report = analyze(&[
            ("utils.js", "function actual(){}; exports.etag=actual;"),
            ("index.js", body),
            (
                "main.js",
                "const renamed=require('./index'); renamed.etag();",
            ),
        ]);
        assert!(
            report
                .call_edges
                .iter()
                .filter(|e| e.file_path == "main.js")
                .all(|e| e.callee != "utils.js::actual"),
            "{body}: {:?}",
            report.call_edges
        );
    }
}

#[test]
fn mutated_or_escaped_module_objects_cannot_reuse_the_original_export() {
    for effect in [
        "api.etag = replacement;",
        "api['etag'] = replacement;",
        "const alias = api; alias.etag = replacement;",
        "const holder = {api}; holder.api.etag = replacement;",
        "let alias; alias = api; alias.etag = replacement;",
        "function mutate(x) { x.etag = replacement; } mutate(api);",
        "delete api.etag;",
        "api.etag++;",
    ] {
        let source = format!(
            "const api = require('./utils');\nfunction replacement() {{}}\n{effect}\napi.etag();\n"
        );
        let report = analyze(&[
            ("utils.js", "function actual(){}; exports.etag=actual;"),
            ("main.js", &source),
        ]);
        let edges: Vec<_> = report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "main.js" && e.line_number == 4)
            .collect();
        assert_eq!(edges.len(), 1, "{effect}");
        assert!(
            edges
                .iter()
                .all(|e| format!("{:?}", e.resolution) != "Some(InTree)"),
            "{effect}: {edges:?}"
        );
    }
}

#[test]
fn reading_an_unrelated_object_does_not_erase_the_import() {
    let report = analyze(&[("utils.js", "function actual(){}; exports.etag=actual;"),
        ("main.js", "const api = require('./utils');\nconst other = {}; other.x = 1; consume(other);\napi.etag();\n")]);
    assert!(
        report.call_edges.iter().any(|e| e.file_path == "main.js"
            && e.line_number == 3
            && e.callee == "utils.js::actual"),
        "{:?}",
        report.call_edges
    );
}

#[test]
fn storing_a_call_result_does_not_alias_the_module_receiver() {
    let report = analyze(&[
        (
            "utils.js",
            "function actual(){ return 1; } exports.etag=actual;",
        ),
        (
            "main.js",
            "const api = require('./utils');\nconst answer = api.etag();\napi.etag();\n",
        ),
    ]);
    let calls: Vec<_> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == "main.js")
        .collect();
    assert_eq!(calls.len(), 2);
    assert!(
        calls.iter().all(|e| e.callee == "utils.js::actual"),
        "{calls:?}"
    );
}
