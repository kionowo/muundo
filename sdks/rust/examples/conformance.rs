//! The conformance scenario (`sdks/conformance/`), through the Rust SDK.
//!
//! Run by `sdks/conformance/run.sh`, which starts the server and sets
//! `MUUNDO_URL` and `MUUNDO_DECLARATION`.

use muundo_client::{
    ArchitectureOptions, MuundoClient, MuundoError, QueryKind, QueryOptions, SnapshotOptions,
};

/// Stop on the first answer that is not the expected one.
fn expect(condition: bool, what: &str) {
    if !condition {
        eprintln!("rust: {what}");
        std::process::exit(1);
    }
}

/// A refusal with this status and code, and nothing else.
fn refused(outcome: Result<serde_json::Value, MuundoError>, want_status: u16, want_reason: &str) {
    match outcome {
        Err(MuundoError::Api { status, reason, .. }) => expect(
            status == want_status && reason.as_deref() == Some(want_reason),
            &format!("refusal {status} {reason:?}"),
        ),
        other => expect(
            false,
            &format!("no refusal where {want_reason} was expected: {other:?}"),
        ),
    }
}

fn main() -> Result<(), MuundoError> {
    let url = std::env::var("MUUNDO_URL").expect("MUUNDO_URL");
    let declaration = std::env::var("MUUNDO_DECLARATION").expect("MUUNDO_DECLARATION");
    let c = MuundoClient::new(url.clone()).with_api_key("secret");
    expect(c.health()?["status"] == "ok", "health");
    expect(c.info()?["name"] == "muundo-server", "info");
    let report = c.analyze("tree", &[], true, true)?;
    expect(
        report["entities"].as_array().map_or(0, Vec::len) == 2,
        "analyze",
    );
    expect(c.verify("tree", &report)?["verified"] == true, "verify");
    let saved = c.snapshot(
        "tree",
        &SnapshotOptions {
            ref_name: Some("head".into()),
            ..SnapshotOptions::default()
        },
    )?;
    expect(
        saved["complete"] == true && saved["ref"] == "head",
        "snapshot",
    );
    let search = c.query(
        QueryKind::Search,
        &QueryOptions {
            words: Some("load".into()),
            excerpts: true,
            ..QueryOptions::default()
        },
    )?;
    let found = &search["result"][0];
    let excerpt = found["excerpt"]["text"].as_str().unwrap_or_default();
    expect(
        found["qualified_name"] == "db/store.py::load" && excerpt.starts_with("def load"),
        "search",
    );
    let callers = c.query(
        QueryKind::Callers,
        &QueryOptions {
            name: Some("load".into()),
            ..QueryOptions::default()
        },
    )?;
    expect(
        callers["result"][0]["entity"] == "web/page.py::show",
        "query",
    );
    let impact = c.query(
        QueryKind::Impact,
        &QueryOptions {
            name: Some("db/store.py".into()),
            ..QueryOptions::default()
        },
    )?;
    expect(
        impact["result"]["files_to_recheck"] == serde_json::json!(["db/store.py", "web/page.py"]),
        "impact",
    );
    let verdict = c.architecture(
        &declaration,
        "toml",
        &ArchitectureOptions {
            draw: Some("mermaid".into()),
            ..ArchitectureOptions::default()
        },
    )?;
    let diagram = verdict["diagram"].as_str().unwrap_or_default();
    expect(
        verdict["verdict"] == "violated" && diagram.contains("muundo_observed"),
        "architecture",
    );
    refused(
        c.architecture("version = 2", "toml", &ArchitectureOptions::default()),
        400,
        "invalid_declaration",
    );
    refused(
        MuundoClient::new(url)
            .with_api_key("wrong")
            .analyze("tree", &[], true, true),
        401,
        "invalid_api_key",
    );
    println!("rust: ok");
    Ok(())
}
