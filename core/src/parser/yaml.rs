//! YAML-specific tree-sitter extraction.
//!
//! Minimal extractor: entities only. YAML has no imports, calls, or control flow
//! in the tree-sitter sense, so those extractors are not implemented.
//!
//! Entity model:
//! - Every top-level `block_mapping_pair` key becomes an Entity (EntityKind::Module).
//! - Second-level keys (children of a top-level pair whose value is a block_mapping)
//!   also become Entities with dotted qualified names, e.g. `services.web`.
//!
//! Rationale: this is enough for structural rules to reason about config files
//! like `docker-compose.yml` (enumerate services) or GitHub Actions workflows
//! (enumerate jobs). Deeper structure is read directly via yaml.safe_load on the
//! Python side — we only need Muundo to surface the shape.
//!
//! We intentionally skip deeper levels (3+) because (a) the entity count would
//! explode on real-world configs, and (b) rules that need leaf values re-read
//! the file anyway.
//!
//! Reference: tree-sitter-yaml 0.7 (tree-sitter-grammars/tree-sitter-yaml).

use super::{node_text, qualified_name};
use crate::models::{Entity, EntityKind, Visibility};

/// Extract top-level and second-level mapping keys from a YAML parse tree.
pub fn extract_entities(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
) {
    // The document's TOP-LEVEL value must itself be a mapping. A top-level
    // SEQUENCE (or scalar) has no named top-level keys — and descending into it
    // (as a blind first-descendant search would) mis-promotes a sequence item's
    // mapping keys as top-level entities.
    let root = tree.root_node();
    let Some(top_mapping) = top_level_mapping(root) else {
        return;
    };

    let mut cursor = top_mapping.walk();
    for pair in top_mapping.children(&mut cursor) {
        if pair.kind() != "block_mapping_pair" {
            continue;
        }
        let Some(key_node) = pair.child_by_field_name("key") else {
            continue;
        };
        let key_text = extract_scalar_text(key_node, source);
        if key_text.is_empty() {
            continue;
        }

        // Top-level entity.
        let qname = qualified_name(file_path, None, &key_text);
        entities.push(Entity {
            name: key_text.clone(),
            qualified_name: qname,
            entity_type: EntityKind::Module,
            file_path: file_path.to_string(),
            line_number: pair.start_position().row as u32 + 1,
            end_line: Some(pair.end_position().row as u32 + 1),
            source_snippet: None,
            content_digest: None,
            visibility: Visibility::Public,
            documented: None,
            non_production: None,
            metadata: Default::default(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: Vec::new(),
        });

        // Second-level: emit an entity for each key ONLY when the value is a
        // DIRECT mapping (unwrapping just transparent block_node/flow_node
        // wrappers). A sequence value — or a mapping nested inside one — is NOT a
        // second level and must not be descended into.
        let Some(value_node) = pair.child_by_field_name("value") else {
            continue;
        };
        let Some(nested_mapping) = direct_mapping(value_node) else {
            continue;
        };

        let mut nc = nested_mapping.walk();
        for nested_pair in nested_mapping.children(&mut nc) {
            // Block- and flow-style mapping pairs both count; anything else
            // (a sequence item, a comment) does not.
            if !matches!(nested_pair.kind(), "block_mapping_pair" | "flow_pair") {
                continue;
            }
            let Some(nested_key) = nested_pair.child_by_field_name("key") else {
                continue;
            };
            let nested_key_text = extract_scalar_text(nested_key, source);
            if nested_key_text.is_empty() {
                continue;
            }
            let dotted = format!("{}.{}", key_text, nested_key_text);
            let nested_qname = qualified_name(file_path, Some(&key_text), &nested_key_text);
            entities.push(Entity {
                name: dotted,
                qualified_name: nested_qname,
                entity_type: EntityKind::Module,
                file_path: file_path.to_string(),
                line_number: nested_pair.start_position().row as u32 + 1,
                end_line: Some(nested_pair.end_position().row as u32 + 1),
                source_snippet: None,
                content_digest: None,
                visibility: Visibility::Public,
                documented: None,
                non_production: None,
                metadata: Default::default(),
                body_features: None,
                entry_point: None,
                parameters: Vec::new(),
                returns_args: Vec::new(),
            });
        }
    }
}

/// The mapping that is the DIRECT value of a mapping pair, unwrapping ONLY
/// transparent YAML grammar wrappers (`block_node` / `flow_node`, skipping any
/// leading anchor / tag / comment). Returns `None` when the value is a SEQUENCE,
/// a scalar, an alias, or a mapping nested inside a collection — so extraction
/// never descends through a collection value and mis-promotes deeper keys.
fn direct_mapping<'a>(value_node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let mut node = value_node;
    // Bounded unwrap: a pathological chain of empty wrappers cannot loop forever.
    for _ in 0..16 {
        match node.kind() {
            "block_mapping" | "flow_mapping" => return Some(node),
            // Transparent wrapper → descend to the single contained VALUE node,
            // skipping anchors/tags/comments. If that value is not itself a
            // wrapper or a mapping (e.g. a sequence, a scalar, an alias), stop.
            "block_node" | "flow_node" => {
                let mut c = node.walk();
                let inner = node
                    .named_children(&mut c)
                    .find(|ch| !matches!(ch.kind(), "anchor" | "tag" | "comment"));
                {
                    let v = inner?;
                    node = v
                }
            }
            _ => return None,
        }
    }
    None
}

/// The document's top-level mapping, if its root value IS a mapping. Unwraps the
/// `stream` → `document` → node wrappers only; a top-level sequence or scalar
/// yields `None` (no named top-level keys).
fn top_level_mapping<'a>(root: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    let mut rc = root.walk();
    let doc = root
        .named_children(&mut rc)
        .find(|n| n.kind() == "document")?;
    let mut dc = doc.walk();
    let value = doc.named_children(&mut dc).find(|n| {
        matches!(
            n.kind(),
            "block_node" | "flow_node" | "block_mapping" | "flow_mapping"
        )
    })?;
    direct_mapping(value)
}

/// Strip quotes/markers from a YAML scalar node to get the raw key string.
///
/// Handles:
/// - `flow_node > plain_scalar > string_scalar` → use inner text verbatim
/// - `flow_node > double_quote_scalar` → strip surrounding `"`
/// - `flow_node > single_quote_scalar` → strip surrounding `'`
fn extract_scalar_text(node: tree_sitter::Node<'_>, source: &str) -> String {
    // Drill into flow_node → plain_scalar → string_scalar if present.
    let target = if node.kind() == "flow_node" {
        node.child(0).unwrap_or(node)
    } else {
        node
    };

    let raw = node_text(target, source).trim();
    // Strip surrounding quotes for quoted scalars.
    if ((raw.starts_with('"') && raw.ends_with('"'))
        || (raw.starts_with('\'') && raw.ends_with('\'')))
        && raw.len() >= 2
    {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_yaml::LANGUAGE.into())
            .unwrap();
        parser.parse(source, None).unwrap()
    }

    #[test]
    fn yaml_a_key_gives_up_exactly_its_quotes() {
        // Keys arrive plain, double-quoted or single-quoted, and the name is
        // what a reader searches for. Keeping the quotes makes every lookup
        // miss; stripping a character from an unquoted key eats a real one.
        let cases = [
            ("plain: 1\n", "plain"),
            ("\"quoted\": 1\n", "quoted"),
            ("'single': 1\n", "single"),
            ("\"with space\": 1\n", "with space"),
        ];
        for (src, want) in cases {
            let tree = parse(src);
            let mut es = Vec::new();
            extract_entities(&tree, src, "d.yml", &mut es);
            assert_eq!(es.len(), 1, "{src:?}");
            assert_eq!(es[0].name, want, "{src:?}");
        }

        // Mismatched quotes are not a quoted scalar. A key that merely ENDS
        // with a quote keeps it: removing one end and not the other invents a
        // name that appears nowhere in the file, and a search for it finds
        // nothing.
        for (src, want) in [("half\": 1\n", "half\""), ("half': 1\n", "half'")] {
            let tree = parse(src);
            let mut es = Vec::new();
            extract_entities(&tree, src, "d.yml", &mut es);
            assert_eq!(es.len(), 1, "{src:?}");
            assert_eq!(es[0].name, want, "an unbalanced quote is kept: {src:?}");
        }
    }

    #[test]
    fn yaml_top_and_second_level_keys_are_entities_and_a_sequence_root_is_not() {
        // A YAML file's entities are its top-level keys, plus the second-level
        // keys under any of them whose value is a MAPPING. That second level is
        // where the things worth naming live — one service, one job, one rule —
        // and the dotted name is how a reader finds them.
        let src = "services:\n  web:\n    image: nginx\n  db:\n    image: pg\nversion: \"3\"\n";
        let tree = parse(src);
        let mut es = Vec::new();
        extract_entities(&tree, src, "d.yml", &mut es);

        let names: Vec<&str> = es.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["services", "services.web", "services.db", "version"]
        );
        assert_eq!(es[1].qualified_name, "d.yml::services::web");

        // Each carries the lines it spans — the only thing pointing a reader
        // at it in a file with no other structure.
        assert_eq!(
            (es[0].line_number, es[0].end_line),
            (1, Some(5)),
            "services"
        );
        assert_eq!(
            (es[1].line_number, es[1].end_line),
            (2, Some(3)),
            "services.web"
        );
        assert_eq!((es[3].line_number, es[3].end_line), (6, Some(6)), "version");

        // A document whose top level is a SEQUENCE has no top-level keys.
        // Descending into it anyway would promote a sequence item's keys as
        // if they were the document's own — inventing entities that a reader
        // cannot find at the top of the file.
        for (shape, src) in [
            ("sequence", "- a: 1\n- b: 2\n"),
            ("scalar", "just a string\n"),
        ] {
            let tree = parse(src);
            let mut es = Vec::new();
            extract_entities(&tree, src, "d.yml", &mut es);
            assert!(
                es.is_empty(),
                "a {shape} root has no top-level keys: {es:?}"
            );
        }
    }

    #[test]
    fn top_level_keys_become_entities() {
        let src = "version: \"3.8\"\nname: myapp\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "config.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"version"),
            "expected 'version', got {:?}",
            names
        );
        assert!(names.contains(&"name"), "expected 'name', got {:?}", names);
    }

    #[test]
    fn nested_mapping_emits_dotted_names() {
        let src = "services:\n  web:\n    image: nginx\n  db:\n    image: postgres\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "docker-compose.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"services"), "got {:?}", names);
        assert!(names.contains(&"services.web"), "got {:?}", names);
        assert!(names.contains(&"services.db"), "got {:?}", names);
        // No third-level entities.
        assert!(
            !names.iter().any(|n| n.matches('.').count() > 1),
            "got {:?}",
            names
        );
    }

    #[test]
    fn real_docker_compose_snippet() {
        let src = r#"version: "3.8"
services:
  archon-server:
    image: archon/server
    ports:
      - "8000:8000"
  archon-mcp:
    image: archon/mcp
"#;
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "docker-compose.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"services"));
        assert!(names.contains(&"services.archon-server"));
        assert!(names.contains(&"services.archon-mcp"));
        assert!(names.contains(&"version"));
    }

    #[test]
    fn top_level_sequence_of_mappings_has_no_promoted_keys() {
        // A top-level LIST: its items' mapping keys are NOT top-level (or any
        // level) entities — the document has no named top-level keys.
        let src = "- name: a\n  value: 1\n- name: b\n  value: 2\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "list.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.is_empty(),
            "a top-level sequence must promote no keys, got {names:?}",
        );
    }

    #[test]
    fn mapping_key_whose_value_is_a_sequence_of_mappings_has_no_second_level() {
        // `items` value is a SEQUENCE; the sequence items' keys (name/value) must
        // NOT be promoted as `items.name` / `items.value`.
        let src = "items:\n  - name: a\n    value: 1\n  - name: b\n    value: 2\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "cfg.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"items"),
            "top-level key still emitted: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("items.")),
            "a sequence value has no second-level mapping keys, got {names:?}",
        );
    }

    #[test]
    fn flow_style_mapping_second_level_is_extracted() {
        // Flow-style value `{web: ..., db: ...}` still yields second-level keys.
        let src = "services: { web: nginx, db: postgres }\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "cfg.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"services"), "got {names:?}");
        assert!(
            names.contains(&"services.web"),
            "flow-style second level: {names:?}"
        );
        assert!(
            names.contains(&"services.db"),
            "flow-style second level: {names:?}"
        );
    }

    #[test]
    fn aliased_value_does_not_promote_the_anchored_mapping_keys() {
        // `defaults` is a mapping (its keys are second-level). `web` VALUE is an
        // ALIAS `*def` — the alias must NOT be followed to re-promote def's keys
        // as `web.*`; `web` has no direct mapping value.
        let src = "\
defaults: &def\n  image: nginx\n  restart: always\nweb: *def\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "cfg.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"defaults"), "got {names:?}");
        assert!(
            names.contains(&"defaults.image"),
            "anchored mapping's keys: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("web.")),
            "an alias value must not promote the aliased mapping's keys, got {names:?}",
        );
    }

    #[test]
    fn third_level_mappings_are_not_promoted_as_second_level() {
        // `a.b` is second-level; `c` (under b) is THIRD-level and must NOT appear.
        let src = "a:\n  b:\n    c: 1\n    d: 2\n";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "cfg.yml", &mut entities);
        let names: Vec<&str> = entities.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"a") && names.contains(&"a.b"),
            "got {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.matches('.').count() > 1),
            "third-level keys must not be promoted, got {names:?}",
        );
    }

    #[test]
    fn empty_yaml_does_not_panic() {
        let src = "";
        let tree = parse(src);
        let mut entities = Vec::new();
        extract_entities(&tree, src, "empty.yaml", &mut entities);
        assert!(entities.is_empty());
    }
}
