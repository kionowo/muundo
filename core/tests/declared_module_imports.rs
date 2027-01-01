//! Public synthetic module imports: file names need not be module names.
use muundo_core::languages::{
    self, entity, qualified_name, ExtractInput, FileFacts, LanguageModule, ModuleNameCase,
};
use muundo_core::models::{
    Dependency, DependencyResolution, DependencyStrength, DependencyType, EntityKind,
};
use muundo_core::{
    analyze_with_parse_cache, AnalysisReport, AnalyzeOptions, CancellationToken, ParseCache,
};
use std::path::PathBuf;

struct SymbolModule {
    folded: bool,
}
impl LanguageModule for SymbolModule {
    fn name(&self) -> &'static str {
        if self.folded {
            "foldmodule"
        } else {
            "exactmodule"
        }
    }
    fn extensions(&self) -> &'static [&'static str] {
        if self.folded {
            &["fmod"]
        } else {
            &["emod"]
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
    fn declared_module_imports(&self) -> Option<ModuleNameCase> {
        Some(if self.folded {
            ModuleNameCase::AsciiInsensitive
        } else {
            ModuleNameCase::Exact
        })
    }
    fn is_known_external_import(&self, target: &str) -> bool {
        if self.folded {
            target.eq_ignore_ascii_case("Standard")
        } else {
            target == "Standard"
        }
    }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) {
        let mut stack = vec![input.tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "call" {
                let f = node.child_by_field_name("function").unwrap();
                let args = node.child_by_field_name("arguments").unwrap();
                let value = args.named_child(0).unwrap();
                if value.kind() == "string" {
                    let name = input.source[value.byte_range()].trim_matches('"');
                    let verb = &input.source[f.byte_range()];
                    match verb {
                        "ref" => out.dependencies.push(
                            Dependency::declared(
                                input.file_path,
                                name.to_owned(),
                                DependencyType::Imports,
                                DependencyStrength::Strong,
                            )
                            .at_line(node.start_position().row as u32 + 1),
                        ),
                        "declare" | "callable" => {
                            let qualified = qualified_name(input.file_path, None, name);
                            let kind = if verb == "declare" {
                                EntityKind::Module
                            } else {
                                EntityKind::Function
                            };
                            let mut declaration = entity(
                                name.to_owned(),
                                qualified.clone(),
                                kind,
                                input.file_path,
                                node,
                                input.source,
                            );
                            // Synthetic declaration syntax has no documentation.
                            declaration.documented = Some(false);
                            out.entities.push(declaration);
                            out.export(name, qualified.clone());
                            // Repeat identical offer, still one dependency file.
                            out.export(name, qualified);
                        }
                        "dangling" => out.export(name, format!("{}::absent", input.file_path)),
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
fn declared_imports_only_resolve_unique_real_module_exports() {
    languages::register(vec![
        Box::new(SymbolModule { folded: true }),
        Box::new(SymbolModule { folded: false }),
    ])
    .unwrap();
    let root = TempTree(std::env::temp_dir().join(format!(
            "muundo-declared-module-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    let dir = root.0.join("src");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("driver.fmod"),"ref(\"library\")\nref(\"LIBRARY\")\nref(\"Missing\")\nref(\"Ghost\")\nref(\"callable\")\nref(\"standard\")\nref(\"Cross\")\nref(\"arbitrary.fmod\")\nref(\"./pieces/leaf.fmod\")\nref(\"missing/leaf.fmod\")\nref(\"leaf.fmod\")\nref(\"unrelated.emod\")\nref(\"Missing.fmod\")\n").unwrap();
    std::fs::write(dir.join("arbitrary.fmod"),"declare(\"Library\")\ndeclare(\"Standard\")\ndangling(\"Ghost\")\ncallable(\"callable\")\n").unwrap();
    std::fs::create_dir(dir.join("pieces")).unwrap();
    std::fs::write(dir.join("pieces/leaf.fmod"), "pass\n").unwrap();
    let cache = ParseCache::open(root.0.join("cache")).unwrap();
    let options = AnalyzeOptions {
        root: dir.clone(),
        languages: vec!["foldmodule".into(), "exactmodule".into()],
        ..Default::default()
    };
    let run =
        || analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache)).unwrap();
    fn assert_dep(
        report: &AnalysisReport,
        source: &str,
        target: &str,
        resolution: DependencyResolution,
        path: Option<&str>,
    ) {
        let d = report
            .dependencies
            .iter()
            .find(|d| d.source == source && d.target == target)
            .expect("authored import");
        assert_eq!(d.resolution, Some(resolution), "{d:?}");
        assert_eq!(d.resolved_target.as_deref(), path, "{d:?}");
    }
    let first = run();
    assert!(
        first.is_complete(),
        "partial={:?}, skipped={:?}",
        first.partial_analysis,
        first.skipped_files
    );
    for key in ["library", "LIBRARY"] {
        assert_dep(
            &first,
            "driver.fmod",
            key,
            DependencyResolution::InTree,
            Some("arbitrary.fmod"),
        );
    }
    for key in ["Missing", "Ghost", "callable", "Cross"] {
        assert_dep(
            &first,
            "driver.fmod",
            key,
            DependencyResolution::Unresolved,
            None,
        );
    }
    assert_dep(
        &first,
        "driver.fmod",
        "standard",
        DependencyResolution::InTree,
        Some("arbitrary.fmod"),
    );
    // An explicit file matches its exact path, never a basename elsewhere.
    for (target, path) in [
        ("arbitrary.fmod", "arbitrary.fmod"),
        ("./pieces/leaf.fmod", "pieces/leaf.fmod"),
    ] {
        assert_dep(
            &first,
            "driver.fmod",
            target,
            DependencyResolution::InTree,
            Some(path),
        );
    }
    for target in [
        "missing/leaf.fmod",
        "leaf.fmod",
        "unrelated.emod",
        "Missing.fmod",
    ] {
        assert_dep(
            &first,
            "driver.fmod",
            target,
            DependencyResolution::Unresolved,
            None,
        );
    }
    // A filename decoy and a foreign-language declaration cannot create an import.
    std::fs::write(dir.join("Missing.fmod"), "pass\n").unwrap();
    std::fs::write(
        dir.join("unrelated.emod"),
        "declare(\"Cross\")\ndeclare(\"Mixed\")\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("driver.emod"),
        "ref(\"Mixed\")\nref(\"MIXED\")\nref(\"Standard\")\n",
    )
    .unwrap();
    let second = run();
    assert!(cache.reused() > 0);
    assert_dep(
        &second,
        "driver.fmod",
        "Missing.fmod",
        DependencyResolution::InTree,
        Some("Missing.fmod"),
    );
    assert_dep(
        &second,
        "driver.fmod",
        "unrelated.emod",
        DependencyResolution::Unresolved,
        None,
    );
    for key in ["Missing", "Cross"] {
        assert_dep(
            &second,
            "driver.fmod",
            key,
            DependencyResolution::Unresolved,
            None,
        );
    }
    assert_dep(
        &second,
        "driver.emod",
        "Mixed",
        DependencyResolution::InTree,
        Some("unrelated.emod"),
    );
    assert_dep(
        &second,
        "driver.emod",
        "MIXED",
        DependencyResolution::Unresolved,
        None,
    );
    assert_dep(
        &second,
        "driver.emod",
        "Standard",
        DependencyResolution::Outside,
        None,
    );
    // A second exported declaration in a different file invalidates the
    // previous unique answer even when the importing file was cached.
    std::fs::write(
        dir.join("second.fmod"),
        "declare(\"library\")\ndeclare(\"STANDARD\")\n",
    )
    .unwrap();
    let third = run();
    for key in ["library", "LIBRARY", "standard"] {
        assert_dep(
            &third,
            "driver.fmod",
            key,
            DependencyResolution::Unresolved,
            None,
        );
    }
    // Rename the first declaration and the formerly ambiguous symbol can
    // resolve to the remaining actual declaration.
    std::fs::write(dir.join("arbitrary.fmod"), "declare(\"Renamed\")\n").unwrap();
    let fourth = run();
    assert_dep(
        &fourth,
        "driver.fmod",
        "library",
        DependencyResolution::InTree,
        Some("second.fmod"),
    );
    assert_dep(
        &fourth,
        "driver.fmod",
        "standard",
        DependencyResolution::InTree,
        Some("second.fmod"),
    );
    // Only when the last verified declaration goes away can the standard
    // library policy answer outside, even with a matching file stem.
    std::fs::write(dir.join("second.fmod"), "declare(\"library\")\n").unwrap();
    std::fs::write(dir.join("Standard.fmod"), "pass\n").unwrap();
    std::fs::write(
        dir.join("unrelated.emod"),
        "declare(\"Cross\")\ndeclare(\"Mixed\")\ndeclare(\"Standard\")\n",
    )
    .unwrap();
    let fifth = run();
    assert_dep(
        &fifth,
        "driver.fmod",
        "standard",
        DependencyResolution::Outside,
        None,
    );
    assert_dep(
        &fifth,
        "driver.emod",
        "Standard",
        DependencyResolution::InTree,
        Some("unrelated.emod"),
    );
}
