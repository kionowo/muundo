//! Public synthetic external modules: test the file-stem opt-in end to end.
use muundo_core::languages::{self, ExtractInput, FileFacts, LanguageModule};
use muundo_core::models::{Dependency, DependencyResolution, DependencyStrength, DependencyType};
use muundo_core::{analyze, AnalyzeOptions};
use std::path::PathBuf;

struct TestStemModule {
    folded: bool,
}
impl LanguageModule for TestStemModule {
    fn name(&self) -> &'static str {
        if self.folded {
            "foldstem"
        } else {
            "exactstem"
        }
    }
    fn extensions(&self) -> &'static [&'static str] {
        if self.folded {
            &["fst"]
        } else {
            &["est"]
        }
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
    fn case_insensitive_file_stem_imports(&self) -> bool {
        self.folded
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
                    out.dependencies.push(Dependency::declared(
                        input.file_path,
                        raw,
                        DependencyType::Imports,
                        DependencyStrength::Strong,
                    ));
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
fn casefold_opt_in_is_unique_language_scoped_and_preserves_authored_names() {
    languages::register(vec![
        Box::new(TestStemModule { folded: true }),
        Box::new(TestStemModule { folded: false }),
    ])
    .unwrap();
    let root = TempTree(std::env::temp_dir().join(format!(
            "muundo-file-stem-imports-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    std::fs::create_dir_all(root.0.join("Pack")).unwrap();
    std::fs::create_dir_all(root.0.join("One")).unwrap();
    std::fs::create_dir_all(root.0.join("Two")).unwrap();
    for path in [
        "Helper.fst",
        "Pack/Member.fst",
        "One/Clash.fst",
        "Two/clash.fst",
        "OAuth.fst",
        "Foreign.est",
        "Exact.est",
        "Plain.py",
    ] {
        std::fs::write(root.0.join(path), "pass\n").unwrap();
    }
    std::fs::write(
        root.0.join("driver.fst"),
        concat!(
            "ref(\"HELPER\")\n",
            "ref(\"hElPeR\")\n",
            "ref(\"pack/MEMBER\")\n",
            "ref(\"CLASH\")\n",
            "ref(\"MISSING\")\n",
            "ref(\"AUTH\")\n",
            "ref(\"FOREIGN\")\n",
            "ref(\"PLAIN\")\n",
            "ref(\"WRONG/MEMBER\")\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.0.join("driver.est"),
        "ref(\"Exact\")\nref(\"EXACT\")\n",
    )
    .unwrap();
    let report = analyze(&AnalyzeOptions {
        root: root.0.clone(),
        languages: vec!["foldstem".into(), "exactstem".into(), "python".into()],
        ..Default::default()
    })
    .unwrap();
    let dependency = |source: &str, target: &str| {
        report
            .dependencies
            .iter()
            .find(|d| d.source == source && d.target == target)
            .unwrap_or_else(|| panic!("missing {source} {target}: {:?}", report.dependencies))
    };
    for (target, path) in [
        ("HELPER", "Helper.fst"),
        ("hElPeR", "Helper.fst"),
        ("pack/MEMBER", "Pack/Member.fst"),
    ] {
        let d = dependency("driver.fst", target);
        assert_eq!(d.resolution, Some(DependencyResolution::InTree));
        assert_eq!(d.resolved_target.as_deref(), Some(path));
    }
    for target in [
        "CLASH",
        "MISSING",
        "AUTH",
        "FOREIGN",
        "PLAIN",
        "WRONG/MEMBER",
    ] {
        let d = dependency("driver.fst", target);
        assert_eq!(
            d.resolution,
            Some(DependencyResolution::Unresolved),
            "{target}: {d:?}"
        );
        assert!(d.resolved_target.is_none());
    }
    let d = dependency("driver.est", "Exact");
    assert_eq!(d.resolved_target.as_deref(), Some("Exact.est"));
    assert_eq!(d.resolution, Some(DependencyResolution::InTree));
    let d = dependency("driver.est", "EXACT");
    assert_eq!(d.resolution, Some(DependencyResolution::Outside));
    assert!(d.resolved_target.is_none());
}
