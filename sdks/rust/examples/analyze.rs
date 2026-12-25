//! Analyse a repository against a remote muundo server.
//!
//! Run with: `MUUNDO_URL=http://localhost:8080 MUUNDO_API_KEY=secret \
//!   cargo run --example analyze -- /path/to/repo [language ...]`

fn main() -> Result<(), muundo_client::MuundoError> {
    let url = std::env::var("MUUNDO_URL").unwrap_or_else(|_| "http://localhost:8080".into());
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap_or_else(|| ".".into());
    let languages: Vec<String> = args.collect();

    let mut client = muundo_client::MuundoClient::new(url);
    if let Ok(key) = std::env::var("MUUNDO_API_KEY") {
        client = client.with_api_key(key);
    }

    let report = client.analyze(&root, &languages, true, true)?;
    let entities = report["entities"].as_array().map_or(0, Vec::len);
    println!(
        "{}: {} entities (report schema {})",
        report["repository_name"], entities, report["version"],
    );
    Ok(())
}
