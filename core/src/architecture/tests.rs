//! One architecture in every spelling reads as one model, and each reader
//! refuses what it cannot read rather than skipping it.

use super::*;

/// What a declaration says, without the names of its relationships: the
/// part every spelling must agree on.
fn shape(d: &Declaration) -> (Vec<String>, Vec<String>, Unruled) {
    let id = |e: Option<usize>| e.map_or("-".to_string(), |e| d.elements[e].id.clone());
    let mut elements: Vec<String> = d
        .elements
        .iter()
        .map(|e| {
            format!(
                "{} {:?} {:?} in {} paths={:?} tables={:?} serves={:?} modules={:?}",
                e.id,
                e.level,
                e.kind,
                id(e.parent),
                e.paths,
                e.tables,
                e.serves,
                e.modules
            )
        })
        .collect();
    elements.sort();
    let end = |end: End| match end {
        End::Any => "*".to_string(),
        End::Element(e) => d.elements[e].id.clone(),
    };
    let mut relations: Vec<String> = d
        .relations
        .iter()
        .map(|r| format!("{} -> {} allowed={}", end(r.from), end(r.to), r.allowed))
        .collect();
    relations.sort();
    (elements, relations, d.unruled)
}

/// Read, or fail the test with every problem.
fn read_ok(text: &str, format: Format) -> Declaration {
    read(text, format).unwrap_or_else(|p| panic!("{format:?} refused: {p:?}"))
}

/// The codes a refused declaration was refused with.
fn refused(text: &str, format: Format) -> Vec<&'static str> {
    match read(text, format) {
        Ok(d) => panic!("{format:?} accepted: {:?}", shape(&d)),
        Err(problems) => problems.iter().map(|p| p.code).collect(),
    }
}

const TOML: &str = r#"
version = 1

[[system]]
name = "shop"

[[container]]
name = "web"
system = "shop"
paths = ["frontend/**"]

[[container]]
name = "api"
system = "shop"
paths = ["backend/**"]
serves = ["/api/**"]

[[container]]
name = "db"
system = "shop"
kind = "database"
tables = ["*"]

[[external]]
name = "stripe"
modules = ["stripe"]

[[rule]]
from = "web"
to = "db"
allowed = false

[[rule]]
from = "api"
to = "db"
allowed = true

[policy]
unruled = "forbid"
"#;

const JSON5: &str = r#"{
  // the same architecture
  version: 1,
  systems: [{ name: "shop" }],
  containers: [
    { name: "web", system: "shop", paths: ["frontend/**"] },
    { name: "api", system: "shop", paths: ["backend/**"], serves: ["/api/**"] },
    { name: "db", system: "shop", kind: "database", tables: ["*"] },
  ],
  externals: [{ name: "stripe", modules: ["stripe"] }],
  rules: [
    { from: "web", to: "db", allowed: false },
    { from: "api", to: "db", allowed: true },
  ],
  policy: { unruled: "forbid" },
}"#;

const YAML: &str = r#"
version: 1
systems:
  - name: shop
containers:
  - name: web
    system: shop
    paths: ["frontend/**"]
  - name: api
    system: shop
    paths: ["backend/**"]
    serves: ["/api/**"]
  - name: db
    system: shop
    kind: database
    tables: ["*"]
externals:
  - name: stripe
    modules: [stripe]
rules:
  - { from: web, to: db, allowed: false }
  - { from: api, to: db, allowed: true }
policy:
  unruled: forbid
"#;

const STRUCTURIZR: &str = r#"
workspace "Shop" {
    !identifiers hierarchical
    properties {
        "muundo.unruled" "forbid"
    }
    model {
        # a comment
        shop = softwareSystem "Shop" {
            web = container "Web" "" "React" {
                properties {
                    "muundo.paths" "frontend/**"
                }
            }
            group "Back end" {
                api = container "API" {
                    properties {
                        "muundo.paths" "backend/**"
                        "muundo.serves" "/api/**"
                    }
                }
            }
            db = container "Database" "" "PostgreSQL" "Database" {
                properties {
                    "muundo.tables" "*"
                }
            }
        }
        stripe = softwareSystem "Stripe" {
            tags "External"
            properties {
                "muundo.modules" "stripe"
            }
        }
        shop.web -> shop.db "reads" "" "forbidden"
        api -> db "reads"
    }
    views {
        systemContext shop {
            include *
            autolayout lr
        }
        styles {
            element "Database" { shape cylinder }
        }
    }
}
"#;

const PLANTUML: &str = r#"
@startuml
!include <C4/C4_Container>
' muundo unruled forbid
System_Boundary(shop, "Shop") {
    AddProperty("muundo.paths", "frontend/**")
    Container(web, "Web", "React")
    ' muundo api paths backend/**
    ' muundo api serves /api/**
    Container(api, "API", "Rust")
    ContainerDb(db, "Database", "PostgreSQL")
}
System_Ext(stripe, "Stripe")
' muundo stripe modules stripe
' muundo db tables *
Rel(web, db, "reads", $tags="forbidden")
Rel_D(api, db, "reads")
@enduml
"#;

const MERMAID: &str = r#"
C4Container
title Shop
System_Boundary(shop, "Shop") {
    Container(web, "Web", "React")
    Container(api, "API", "Rust")
    ContainerDb(db, "Database", "PostgreSQL")
}
System_Ext(stripe, "Stripe")
Rel(web, db, "reads", "", "", "", "forbidden")
Rel(api, db, "reads")
%% muundo web paths frontend/**
%% muundo api paths backend/**
%% muundo api serves /api/**
%% muundo db tables *
%% muundo stripe modules stripe
%% muundo unruled forbid
"#;

#[test]
fn one_architecture_reads_the_same_in_every_spelling() {
    let expected = shape(&read_ok(TOML, Format::Toml));
    for (text, format) in [
        (JSON5, Format::Json),
        (YAML, Format::Yaml),
        (STRUCTURIZR, Format::Structurizr),
        (PLANTUML, Format::PlantUml),
        (MERMAID, Format::Mermaid),
    ] {
        let mut got = shape(&read_ok(text, format));
        // Structurizr's hierarchical identifiers carry the system's name.
        for line in got.0.iter_mut().chain(got.1.iter_mut()) {
            *line = line.replace("shop.", "");
        }
        got.0.sort();
        got.1.sort();
        assert_eq!(got, expected, "{format:?}");
    }
}

#[test]
fn a_markdown_document_reads_its_diagrams_together() {
    let doc = "# Architecture\n\n```mermaid\nC4Context\nSystem(shop, \"Shop\")\nSystem_Ext(stripe, \"Stripe\")\n```\n\nThe containers:\n\n```mermaid\nC4Container\nSystem_Boundary(shop, \"Shop\") {\n  Container(web, \"Web\")\n  ContainerDb(db, \"Database\")\n}\nRel(web, db, \"reads\", $tags=\"forbidden\")\n```\n\n<!-- muundo web paths frontend/** -->\n<!-- muundo db tables * -->\n\n```python\nprint('not a diagram')\n```\n";
    let d = read_ok(doc, Format::Markdown);
    let (elements, relations, _) = shape(&d);
    assert_eq!(elements.len(), 4, "{elements:?}");
    assert!(
        elements
            .iter()
            .any(|e| e.starts_with("web Container Code in shop paths=[\"frontend/**\"]")),
        "{elements:?}"
    );
    assert_eq!(relations, vec!["web -> db allowed=false"]);
}

#[test]
fn a_document_without_a_c4_diagram_is_refused() {
    assert_eq!(
        refused(
            "# Notes\n\n```mermaid\ngraph TD\nA-->B\n```\n",
            Format::Markdown
        ),
        vec!["no_diagram"]
    );
}

#[test]
fn an_unknown_key_is_refused_not_ignored() {
    let text = "version = 1\n[[container]]\nname = \"web\"\npath = [\"frontend/**\"]\n";
    assert_eq!(refused(text, Format::Toml), vec!["unparsable_declaration"]);
}

#[test]
fn a_rule_naming_nothing_is_refused() {
    let text = "version = 1\n[[container]]\nname = \"web\"\n[[rule]]\nfrom = \"web\"\nto = \"dbb\"\nallowed = false\n";
    assert_eq!(refused(text, Format::Toml), vec!["unknown_element"]);
}

#[test]
fn an_element_declared_twice_is_refused() {
    let text = "version: 1\ncontainers:\n  - name: web\n  - name: web\n";
    assert_eq!(refused(text, Format::Yaml), vec!["duplicate_element"]);
}

#[test]
fn a_version_this_build_does_not_read_is_refused() {
    assert_eq!(
        refused("{version: 2}", Format::Json),
        vec!["unsupported_version"]
    );
}

#[test]
fn parents_that_hold_each_other_are_refused() {
    let text = "version = 1\n[[container]]\nname = \"a\"\nsystem = \"b\"\n[[system]]\nname = \"b\"\n[[component]]\nname = \"c\"\ncontainer = \"c\"\n";
    assert!(refused(text, Format::Toml).contains(&"parent_cycle"));
}

#[test]
fn a_pattern_that_is_not_one_is_refused() {
    let text = "version = 1\n[[container]]\nname = \"web\"\npaths = [\"front[end/**\"]\n";
    assert_eq!(refused(text, Format::Toml), vec!["invalid_pattern"]);
}

#[test]
fn an_exception_is_an_allowed_rule_of_its_own() {
    let text = "version = 1\n[[container]]\nname = \"api\"\n[[component]]\nname = \"store\"\ncontainer = \"api\"\n[[container]]\nname = \"db\"\n[[rule]]\nfrom = \"api\"\nto = \"db\"\nallowed = false\nexcept = [\"store\"]\n";
    let (_, relations, _) = shape(&read_ok(text, Format::Toml));
    assert_eq!(
        relations,
        vec!["api -> db allowed=false", "store -> db allowed=true"]
    );
}

#[test]
fn structurizr_refuses_what_it_would_have_to_fetch() {
    let text = "workspace {\n    model {\n        !include other.dsl\n    }\n}\n";
    assert_eq!(
        refused(text, Format::Structurizr),
        vec!["unsupported_directive"]
    );
    let text = "workspace extends base.dsl {\n}\n";
    assert_eq!(
        refused(text, Format::Structurizr),
        vec!["unsupported_directive"]
    );
}

#[test]
fn structurizr_refuses_a_statement_it_does_not_know() {
    let text = "workspace {\n    model {\n        x = application \"X\"\n    }\n}\n";
    assert_eq!(
        refused(text, Format::Structurizr),
        vec!["unsupported_statement"]
    );
}

#[test]
fn structurizr_reads_a_relationship_written_inside_its_source() {
    let text = "workspace {\n    model {\n        a = softwareSystem \"A\" {\n            -> b \"uses\" \"\" \"forbidden\"\n        }\n        b = softwareSystem \"B\"\n    }\n}\n";
    let (_, relations, _) = shape(&read_ok(text, Format::Structurizr));
    assert_eq!(relations, vec!["a -> b allowed=false"]);
}

#[test]
fn structurizr_reads_a_tag_set_in_the_relationship_block() {
    let text = "workspace {\n    model {\n        a = softwareSystem \"A\"\n        b = softwareSystem \"B\"\n        a -> b \"uses\" {\n            tags \"Forbidden\"\n        }\n    }\n}\n";
    let (_, relations, _) = shape(&read_ok(text, Format::Structurizr));
    assert_eq!(relations, vec!["a -> b allowed=false"]);
}

#[test]
fn an_unclosed_block_is_refused() {
    assert_eq!(
        refused("workspace {\n    model {\n", Format::Structurizr),
        vec!["unparsable_declaration"]
    );
}

#[test]
fn rel_back_is_refused_rather_than_guessed() {
    let text = "@startuml\nSystem(a, \"A\")\nSystem(b, \"B\")\nRel_Back(a, b, \"uses\")\n@enduml\n";
    assert_eq!(
        refused(text, Format::PlantUml),
        vec!["ambiguous_relationship"]
    );
}

#[test]
fn a_bidirectional_relationship_is_two() {
    let text = "@startuml\nSystem(a, \"A\")\nSystem(b, \"B\")\nBiRel(a, b, \"syncs\")\n@enduml\n";
    let (_, relations, _) = shape(&read_ok(text, Format::PlantUml));
    assert_eq!(
        relations,
        vec!["a -> b allowed=true", "b -> a allowed=true"]
    );
}

#[test]
fn plantuml_refuses_an_include_of_its_own() {
    let text = "@startuml\n!include ./more.puml\nSystem(a, \"A\")\n@enduml\n";
    assert_eq!(
        refused(text, Format::PlantUml),
        vec!["unsupported_directive"]
    );
}

#[test]
fn a_mermaid_diagram_without_its_header_is_refused() {
    assert_eq!(
        refused("System(a, \"A\")\n", Format::Mermaid),
        vec!["unparsable_declaration"]
    );
}

#[test]
fn a_directive_naming_nothing_is_refused() {
    let text = "C4Context\nSystem(a, \"A\")\n%% muundo b paths src/**\n";
    assert_eq!(refused(text, Format::Mermaid), vec!["unknown_element"]);
}

#[test]
fn a_mermaid_typed_boundary_is_the_element_it_names() {
    let text = "C4Container\nBoundary(shop, \"Shop\", \"system\") {\n  Container(web, \"Web\")\n}\nEnterprise_Boundary(e, \"Org\") {\n  System(other, \"Other\")\n}\n";
    let (elements, _, _) = shape(&read_ok(text, Format::Mermaid));
    assert!(
        elements
            .iter()
            .any(|e| e.starts_with("web Container Code in shop ")),
        "{elements:?}"
    );
    assert!(
        elements
            .iter()
            .any(|e| e.starts_with("other System Code in - ")),
        "{elements:?}"
    );
}

#[test]
fn every_format_has_its_extension() {
    for (file, format) in [
        ("a.toml", Format::Toml),
        ("a.json", Format::Json),
        ("a.json5", Format::Json),
        ("a.yml", Format::Yaml),
        ("workspace.dsl", Format::Structurizr),
        ("c4.puml", Format::PlantUml),
        ("c4.mmd", Format::Mermaid),
        ("ARCHITECTURE.md", Format::Markdown),
    ] {
        assert_eq!(
            Format::of_path(std::path::Path::new(file)),
            Some(format),
            "{file}"
        );
    }
    assert_eq!(Format::of_path(std::path::Path::new("a.txt")), None);
    assert_eq!(Format::named("Structurizr"), Some(Format::Structurizr));
}

#[test]
fn a_declaration_nested_without_end_is_refused_not_a_crash() {
    let deep = format!(
        "{{\"version\": 1, \"x\": {}1{}}}",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert_eq!(refused(&deep, Format::Json), vec!["unparsable_declaration"]);
    let deep_toml = format!(
        "version = 1\nx = {}1{}\n",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert_eq!(
        refused(&deep_toml, Format::Toml),
        vec!["unparsable_declaration"]
    );
    let deep_yaml = format!(
        "version: 1\nx: {}1{}\n",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert!(read(&deep_yaml, Format::Yaml).is_err());
}
