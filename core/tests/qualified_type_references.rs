//! Public synthetic module: explicit qualified type exports support Extends.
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
struct Module {
    imported: bool,
}
impl LanguageModule for Module {
    fn name(&self) -> &'static str {
        if self.imported {
            "importedproof"
        } else {
            "qualifiedproof"
        }
    }
    fn extensions(&self) -> &'static [&'static str] {
        if self.imported {
            &["imod"]
        } else {
            &["qmod"]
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
        Some(ModuleNameCase::AsciiInsensitive)
    }
    fn qualified_type_references(&self) -> bool {
        true
    }
    fn imported_type_references(&self) -> bool {
        self.imported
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
                    let verb = &input.source[f.byte_range()];
                    match verb {
                        "module" | "type" | "func" => {
                            let (scope, leaf) = if verb == "module" {
                                (None, name)
                            } else {
                                let (s, n) = name.split_once('.').unwrap();
                                (Some(s), n)
                            };
                            let q = qualified_name(input.file_path, scope, leaf);
                            let kind = match verb {
                                "module" => EntityKind::Module,
                                "type" => EntityKind::Class,
                                _ => EntityKind::Function,
                            };
                            let mut declaration = entity(
                                leaf.into(),
                                q.clone(),
                                kind,
                                input.file_path,
                                node,
                                input.source,
                            );
                            declaration.documented = Some(false);
                            out.entities.push(declaration);
                            out.export(name, q);
                        }
                        "dangling" => out.export(name, format!("{}::absent", input.file_path)),
                        "uses" => out.dependencies.push(
                            Dependency::declared(
                                input.file_path,
                                name,
                                DependencyType::Imports,
                                DependencyStrength::Strong,
                            )
                            .at_line(node.start_position().row as u32 + 1),
                        ),
                        "extends" | "explicit" => {
                            let source = qualified_name(input.file_path, Some("App"), "TApp");
                            let mut dep = Dependency::declared(
                                source,
                                name,
                                DependencyType::Extends,
                                DependencyStrength::Strong,
                            )
                            .at_line(node.start_position().row as u32 + 1);
                            if verb == "explicit" {
                                dep.resolution = Some(DependencyResolution::Unresolved);
                            }
                            out.dependencies.push(dep);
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
fn register_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        languages::register(vec![
            Box::new(Module { imported: false }),
            Box::new(Module { imported: true }),
        ])
        .unwrap()
    });
}
#[test]
fn qualified_extends_needs_unique_real_type_export_in_unique_module() {
    register_once();
    let root = TempTree(std::env::temp_dir().join(format!(
            "muundo-qualified-type-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    let dir = root.0.join("src");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.qmod"),"module(\"App\")\ntype(\"App.TApp\")\nextends(\"Lib.TBase\")\nextends(\"LIB.tbase\")\nextends(\"Lib.Ghost\")\nextends(\"Lib.NoType\")\nextends(\"Lib.Foreign\")\nextends(\"TBase\")\nexplicit(\"Lib.TBase\")\n").unwrap();
    std::fs::write(
        dir.join("arbitrary.qmod"),
        "module(\"Lib\")\ntype(\"Lib.TBase\")\nfunc(\"Lib.NoType\")\ndangling(\"Lib.Ghost\")\n",
    )
    .unwrap();
    let options = AnalyzeOptions {
        root: dir.clone(),
        languages: vec!["qualifiedproof".into()],
        ..Default::default()
    };
    let cache = ParseCache::open(root.0.join("cache")).unwrap();
    let run =
        || analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache)).unwrap();
    fn check(
        r: &AnalysisReport,
        line: u32,
        target: &str,
        resolution: Option<DependencyResolution>,
        path: Option<&str>,
    ) {
        let d = r
            .dependencies
            .iter()
            .find(|d| d.line == Some(line) && d.source == "app.qmod::App::TApp")
            .unwrap();
        assert_eq!(d.target, target);
        assert_eq!(d.dep_type, DependencyType::Extends);
        assert_eq!(d.resolution, resolution, "{d:?}");
        assert_eq!(d.resolved_target.as_deref(), path, "{d:?}");
    }
    let first = run();
    assert!(first.is_complete());
    check(
        &first,
        3,
        "Lib.TBase",
        Some(DependencyResolution::InTree),
        Some("arbitrary.qmod"),
    );
    check(
        &first,
        4,
        "LIB.tbase",
        Some(DependencyResolution::InTree),
        Some("arbitrary.qmod"),
    );
    for (line, target) in [(5, "Lib.Ghost"), (6, "Lib.NoType"), (7, "Lib.Foreign")] {
        check(
            &first,
            line,
            target,
            Some(DependencyResolution::Unresolved),
            None,
        );
    }
    check(&first, 8, "TBase", None, None);
    check(
        &first,
        9,
        "Lib.TBase",
        Some(DependencyResolution::Unresolved),
        None,
    );
    assert!(first.dependency_cycles.is_empty());
    assert_eq!(first.risk_index.as_ref().unwrap().components.coupling, 0.0);
    // Same-qualified export from a file without the qualifier module is not proof.
    std::fs::write(
        dir.join("foreign.qmod"),
        "module(\"Other\")\ntype(\"Lib.Foreign\")\n",
    )
    .unwrap();
    let second = run();
    assert!(cache.reused() > 0);
    check(
        &second,
        7,
        "Lib.Foreign",
        Some(DependencyResolution::Unresolved),
        None,
    );
    // Distinct files offering the same module make even a real type unresolved.
    std::fs::write(
        dir.join("duplicate.qmod"),
        "module(\"LIB\")\ntype(\"LIB.TBase\")\n",
    )
    .unwrap();
    let third = run();
    check(
        &third,
        3,
        "Lib.TBase",
        Some(DependencyResolution::Unresolved),
        None,
    );
    // One file remains, but duplicate declarations of its type are not proof.
    std::fs::write(dir.join("duplicate.qmod"), "module(\"Renamed\")\n").unwrap();
    std::fs::write(
        dir.join("arbitrary.qmod"),
        "module(\"Lib\")\ntype(\"Lib.TBase\")\ntype(\"Lib.TBase\")\n",
    )
    .unwrap();
    let fourth = run();
    check(
        &fourth,
        3,
        "Lib.TBase",
        Some(DependencyResolution::Unresolved),
        None,
    );
    assert_eq!(fourth.risk_index.as_ref().unwrap().components.coupling, 0.0);
}

#[test]
fn bare_extends_needs_unique_actual_imported_type_not_global_guess() {
    // Registry is process-global. Both tests share these same declarations.
    register_once();
    let root = TempTree(std::env::temp_dir().join(format!(
            "muundo-imported-type-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
    let dir = root.0.join("src");
    std::fs::create_dir_all(&dir).unwrap();
    let app = |imports: &str, more: &str| {
        format!("module(\"App\")\ntype(\"App.TApp\")\nextends(\"TBase\")\n{imports}{more}")
    };
    std::fs::write(dir.join("app.imod"), app("uses(\"Lib\")\n", "")).unwrap();
    std::fs::write(
        dir.join("arbitrary.imod"),
        "module(\"Lib\")\ntype(\"Lib.TBase\")\n",
    )
    .unwrap();
    let options = AnalyzeOptions {
        root: dir.clone(),
        languages: vec!["importedproof".into()],
        ..Default::default()
    };
    let cache = ParseCache::open(root.0.join("cache")).unwrap();
    let run =
        || analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache)).unwrap();
    let check = |report: &AnalysisReport, expected: Option<&str>| {
        let d = report
            .dependencies
            .iter()
            .find(|d| d.dep_type == DependencyType::Extends && d.source == "app.imod::App::TApp")
            .unwrap();
        assert_eq!(d.target, "TBase");
        assert_eq!(d.resolved_target.as_deref(), expected, "{d:?}");
        assert_eq!(
            d.resolution,
            Some(if expected.is_some() {
                DependencyResolution::InTree
            } else {
                DependencyResolution::Unresolved
            }),
            "{d:?}"
        );
    };
    let first = run();
    check(&first, Some("arbitrary.imod"));
    assert!(first.dependency_cycles.is_empty());
    // The only coupling comes from the actual Uses edge, not Extends.
    assert!((first.risk_index.as_ref().unwrap().components.coupling - 0.125).abs() < 1e-6);
    // A type declaration elsewhere cannot answer without an actual import.
    std::fs::write(
        dir.join("other.imod"),
        "module(\"Other\")\ntype(\"Other.TBase\")\n",
    )
    .unwrap();
    check(&run(), Some("arbitrary.imod"));
    assert!(cache.reused() > 0);
    std::fs::write(
        dir.join("app.imod"),
        app("uses(\"Lib\")\nuses(\"Other\")\n", ""),
    )
    .unwrap();
    check(&run(), None);
    // A missing module cannot silently disappear from the proof.
    std::fs::write(
        dir.join("app.imod"),
        app("uses(\"Lib\")\nuses(\"Missing\")\n", ""),
    )
    .unwrap();
    check(&run(), None);
    // A local type of the same name can shadow imports.
    std::fs::write(
        dir.join("app.imod"),
        app("uses(\"Lib\")\n", "type(\"App.TBase\")\n"),
    )
    .unwrap();
    check(&run(), None);
    std::fs::write(
        dir.join("app.imod"),
        app("uses(\"Lib\")\nuses(\"Other\")\n", ""),
    )
    .unwrap();
    // Two actual but ambiguous declarations in the imported module are not
    // treated as absence, so the other imported candidate cannot falsely win.
    std::fs::write(
        dir.join("other.imod"),
        "module(\"Other\")\ntype(\"Other.TBase\")\ntype(\"Other.TBase\")\n",
    )
    .unwrap();
    check(&run(), None);
    std::fs::write(
        dir.join("other.imod"),
        "module(\"Other\")\ntype(\"Other.Unrelated\")\n",
    )
    .unwrap();
    check(&run(), Some("arbitrary.imod"));
    std::fs::write(dir.join("app.imod"), app("", "")).unwrap();
    check(&run(), None);
}
