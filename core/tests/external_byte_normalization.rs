//! Synthetic registered language: invalid bytes may be blanked in comments
//! without changing any valid source bytes or the raw file's identity.
use muundo_core::languages::{
    self, entity, qualified_name, ExtractInput, FileFacts, LanguageModule,
};
use muundo_core::{
    analyze_with_parse_cache, AnalyzeOptions, CancellationToken, EntityKind, ParseCache,
};
use std::path::PathBuf;

struct ByteLang;

impl LanguageModule for ByteLang {
    fn name(&self) -> &'static str {
        "byte_test"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["btx"]
    }
    fn grammar(&self) -> languages::tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }
    fn version(&self) -> &'static str {
        "1+test"
    }
    fn grammar_version(&self) -> &'static str {
        "1+test"
    }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) {
        let mut cursor = input.tree.root_node().walk();
        for n in input.tree.root_node().named_children(&mut cursor) {
            if n.kind() == "function_definition" {
                let name =
                    input.source[n.child_by_field_name("name").unwrap().byte_range()].to_string();
                let qname = qualified_name(input.file_path, None, &name);
                out.entities.push(entity(
                    name,
                    qname,
                    EntityKind::Function,
                    input.file_path,
                    n,
                    input.original,
                ));
            }
        }
    }
    fn normalize_invalid_utf8(&self, source: &[u8], file_path: &str) -> Option<Vec<u8>> {
        let mut result = source.to_vec();
        let mut offset = 0;
        for line in source.split_inclusive(|&b| b == b'\n') {
            let mut at = 0;
            while let Err(e) = std::str::from_utf8(&line[at..]) {
                if !line.starts_with(b"#") {
                    return None;
                }
                let invalid = at + e.valid_up_to();
                let end = invalid + e.error_len().unwrap_or(line.len() - invalid);
                result[offset + invalid..offset + end].fill(b' ');
                at = end;
            }
            offset += line.len();
        }
        // Deliberately faulty external implementation must be rejected.
        if file_path.contains("mutate") {
            result[0] = b' ';
        }
        if file_path.contains("grow") {
            result.push(b' ');
        }
        if file_path.contains("newline") {
            result[2] = b'\n';
        }
        Some(result)
    }
}

struct DefaultLang;
impl LanguageModule for DefaultLang {
    fn name(&self) -> &'static str {
        "byte_default"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["bdx"]
    }
    fn grammar(&self) -> languages::tree_sitter::Language {
        tree_sitter_python::LANGUAGE.into()
    }
    fn version(&self) -> &'static str {
        "1+test"
    }
    fn grammar_version(&self) -> &'static str {
        "1+test"
    }
    fn extract(&self, _: &ExtractInput<'_>, _: &mut FileFacts) {}
}

#[test]
fn raw_hash_positions_cache_and_refusals() {
    languages::register(vec![Box::new(ByteLang), Box::new(DefaultLang)]).unwrap();
    let root = std::env::temp_dir().join(format!("muundo-byte-hook-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cache_dir = root.join("cache");
    let file = project.join("a.btx");
    let raw = b"# \xff \xc3\xa9\r\ndef f():\r\n    pass\r\n";
    std::fs::write(&file, raw).unwrap();
    let pf = muundo_core::parser::parse_file(&file).unwrap();
    assert_eq!(pf.source_hash, blake3::hash(raw).to_hex().to_string());
    assert_eq!(
        pf.source_text.as_bytes(),
        b"#   \xc3\xa9\r\ndef f():\r\n    pass\r\n"
    );
    assert_eq!(pf.entities[0].line_number, 2);
    assert_eq!(std::fs::read(&file).unwrap(), raw);

    let cache = ParseCache::open(&cache_dir).unwrap();
    let run = || {
        analyze_with_parse_cache(
            &AnalyzeOptions {
                root: project.clone(),
                ..AnalyzeOptions::default()
            },
            &CancellationToken::new(),
            Some(&cache),
        )
        .unwrap()
    };
    let first = run();
    assert_eq!(
        first.file_hashes["a.btx"],
        blake3::hash(raw).to_hex().to_string()
    );
    let again = run();
    assert_eq!(again.file_hashes["a.btx"], first.file_hashes["a.btx"]);
    assert!(cache.reused() > 0);
    let used = cache.reused();
    let other = b"# \xfe \xc3\xa9\r\ndef f():\r\n    pass\r\n";
    std::fs::write(&file, other).unwrap();
    let changed = run();
    assert_ne!(changed.file_hashes["a.btx"], first.file_hashes["a.btx"]);
    assert_eq!(
        cache.reused(),
        used,
        "same normalized text, different raw bytes must miss"
    );

    let write = |name: &str, bytes: &[u8]| -> PathBuf {
        let p = root.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };
    for name in ["mutate.btx", "grow.btx", "newline.btx", "a.bdx", "a.py"] {
        assert!(
            muundo_core::parser::parse_file(&write(name, raw)).is_err(),
            "{name}"
        );
    }
    assert!(
        muundo_core::parser::parse_file(&write("code.btx", b"def f\xff():\n    pass\n")).is_err()
    );
    let _ = std::fs::remove_dir_all(&root);
}
