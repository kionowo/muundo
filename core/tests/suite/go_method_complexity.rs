//! A Go method is measured as a function is: its complexity is keyed by the
//! name its entity carries, the receiver's type in front.

#[test]
fn a_go_method_is_measured_as_a_function_is() {
    let dir = std::env::temp_dir().join(format!("muundo-go-method-cc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("a.go"),
        "package main\n\ntype S struct{}\n\nfunc (s *S) M(x bool) {\n\tif x {\n\t\treturn\n\t}\n}\n\nfunc F(x bool) {\n\tif x {\n\t\treturn\n\t}\n}\n",
    )
    .expect("write");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let cc = |qn: &str| report.metrics_by_entity[qn].cyclomatic_complexity;
    assert_eq!((cc("a.go::S::M"), cc("a.go::F")), (2, 2));
    let _ = std::fs::remove_dir_all(&dir);
}
