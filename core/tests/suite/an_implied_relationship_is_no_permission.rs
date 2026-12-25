//! Structurizr implies `shop -> stripe` from `billing -> stripe`, for
//! drawing: the shop uses Stripe because a part of it does. As a description
//! that is true; as a permission it is not, and the check reads relationships
//! as permissions. Read, it would let every element of the shop reach Stripe
//! — the worker included — under a declaration that allowed billing alone.

use muundo_core::architecture::check::{self, Outcome, Verdict};
use muundo_core::architecture::{self, Format};
use std::path::Path;

/// The reference shop's source, under a fresh root.
fn shop_report() -> muundo_core::models::AnalysisReport {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/architecture/shop/shop");
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "muundo-implied-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    copy(&fixture, &root.join("shop"));
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: root.clone(),
        extract_boundary_contracts: true,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&root);
    report
}

/// Copy the Python files of a directory.
fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("read").flatten() {
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            copy(&path, &target);
        } else if path.extension().is_some_and(|e| e == "py") {
            std::fs::copy(&path, &target).expect("copy");
        }
    }
}

/// The shop as a whitelist: only what is drawn is allowed.
fn whitelist(extra: &str) -> String {
    format!(
        r#"workspace {{
    properties {{
        "muundo.unruled" "forbid"
    }}
    model {{
        shop = softwareSystem "Shop" {{
            properties {{
                "muundo.paths" "shop/**"
            }}
            api = container "API" {{
                properties {{
                    "muundo.paths" "shop/api/**"
                }}
                billing = component "Billing" {{
                    properties {{
                        "muundo.paths" "shop/api/billing/**"
                    }}
                }}
            }}
            worker = container "Worker" {{
                properties {{
                    "muundo.paths" "shop/worker/**"
                }}
            }}
        }}
        stripe = softwareSystem "Stripe" "" "External" {{
            properties {{
                "muundo.modules" "stripe"
            }}
        }}
        billing -> stripe "Charges"
        {extra}
    }}
}}
"#
    )
}

/// Whether the worker's import of Stripe is reported as undeclared.
fn worker_reaching_stripe_is_refused(v: &Verdict) -> bool {
    v.rules
        .iter()
        .filter(|r| r.id == "unruled")
        .flat_map(|r| &r.violations)
        .any(|e| e.from == "worker" && e.to == "stripe")
}

#[test]
fn only_what_was_drawn_is_allowed() {
    let declared = architecture::read(&whitelist(""), Format::Structurizr).expect("reads");
    let v = check::check(&shop_report(), &declared).expect("runs");
    assert!(worker_reaching_stripe_is_refused(&v), "{v:#?}");
    assert_eq!(v.verdict, Outcome::Violated);
}

#[test]
fn the_implied_relationship_written_out_would_have_allowed_the_worker() {
    // What reading Structurizr's implied `shop -> stripe` would amount to.
    let declared = architecture::read(&whitelist("shop -> stripe \"Uses\""), Format::Structurizr)
        .expect("reads");
    let v = check::check(&shop_report(), &declared).expect("runs");
    assert!(!worker_reaching_stripe_is_refused(&v), "{v:#?}");
}
