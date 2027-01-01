//! Synthetic module's proven call placement must survive agreeing core rules.
use muundo_core::languages::{
    self, call_edge, entity, qualified_name, ExtractInput, FileFacts, LanguageModule,
};
use muundo_core::models::{CallResolution, EntityKind, Placement};
use muundo_core::{analyze_with_parse_cache, AnalyzeOptions, CancellationToken, ParseCache};
use std::path::PathBuf;
struct Module;
impl LanguageModule for Module {
    fn name(&self) -> &'static str {
        "placeproof"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["ppf"]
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
                let f = node.child_by_field_name("function").unwrap();
                let a = node
                    .child_by_field_name("arguments")
                    .unwrap()
                    .named_child(0)
                    .unwrap();
                if a.kind() == "string" {
                    let name = input.source[a.byte_range()].trim_matches('"');
                    match &input.source[f.byte_range()] {
                        "declare" => {
                            let (scope, leaf) = name.split_once("::").unwrap();
                            let q = qualified_name(input.file_path, Some(scope), leaf);
                            let mut declaration = entity(
                                leaf.into(),
                                q,
                                EntityKind::Method,
                                input.file_path,
                                node,
                                input.source,
                            );
                            declaration.documented = Some(false);
                            out.entities.push(declaration);
                        }
                        "typed" => {
                            let target = format!("{}::{name}", input.file_path);
                            let caller = format!("{}::<module>", input.file_path);
                            let mut edge = call_edge(caller, target, input.file_path, node);
                            edge.resolution = Some(CallResolution::InTree);
                            edge.placed_by = Some(Placement::WrittenType);
                            edge.wrote = Some(name.into());
                            out.call_edges.push(edge);
                        }
                        _ => {}
                    }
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
fn existing_target_keeps_registered_evidence_but_missing_target_does_not() {
    languages::register(vec![Box::new(Module)]).unwrap();
    let root = TempTree(std::env::temp_dir().join(format!(
            "muundo-module-placement-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    let dir = root.0.join("src");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("main.ppf"),
        "declare(\"Thing::work\")\ntyped(\"Thing::work\")\ntyped(\"Thing::missing\")\n",
    )
    .unwrap();
    let options = AnalyzeOptions {
        root: dir,
        languages: vec!["placeproof".into()],
        ..Default::default()
    };
    let cache = ParseCache::open(root.0.join("cache")).unwrap();
    let run =
        || analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache)).unwrap();
    for _ in 0..2 {
        let result = run();
        let good = result
            .call_edges
            .iter()
            .find(|e| e.line_number == 2)
            .unwrap();
        assert_eq!(good.resolution, Some(CallResolution::InTree), "{good:?}");
        assert_eq!(good.callee, "main.ppf::Thing::work");
        assert_eq!(good.placed_by, Some(Placement::WrittenType), "{good:?}");
        assert_eq!(good.wrote.as_deref(), Some("Thing::work"));
        let bad = result
            .call_edges
            .iter()
            .find(|e| e.line_number == 3)
            .unwrap();
        assert_ne!(bad.resolution, Some(CallResolution::InTree), "{bad:?}");
        assert_ne!(bad.placed_by, Some(Placement::WrittenType), "{bad:?}");
    }
    assert!(cache.reused() > 0);
}
