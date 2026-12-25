# muundo-client (Rust)

A thin, blocking HTTP client for the muundo analysis server (`muundo-server`),
built on `ureq` and `serde_json`.

```sh
cargo add muundo-client
```

```rust
use muundo_client::{MuundoClient, MuundoError};

fn main() -> Result<(), MuundoError> {
    let client = MuundoClient::new("http://localhost:8080").with_api_key("secret");
    let report = client.analyze("/path/to/repo", &[], true, true)?;
    let entities = report["entities"].as_array().map_or(0, Vec::len);
    println!("{}: {entities} entities", report["repository_name"]);
    Ok(())
}
```

A refusal is `MuundoError::Api { status, reason, message }`, where `reason` is
the server's stable code (`invalid_api_key`, `invalid_declaration`, …).

- Server API reference: https://docs.muundo.dev/REFERENCE/
- The contract every SDK follows (endpoints, errors, retries):
  [`sdks/README.md`](https://github.com/kionowo/muundo/blob/main/sdks/README.md)

Licensed under Apache-2.0.
