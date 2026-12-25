# Muundo client SDKs

Thin HTTP clients for the muundo analysis server, one per language. Every SDK wraps the same seven endpoints and the same error contract;
none of them re-implements the engine.

## What the server exposes

| Method & path | Auth | Returns |
|---|---|---|
| `GET /health` | none | `{ "status": "ok", "version": "…" }` |
| `GET /info` | none | name, version, description, `supported_languages` |
| `POST /analyze` | `X-API-Key` | the analysis report (a large JSON object) |
| `POST /verify` | `X-API-Key` | whether a report still describes its tree |
| `POST /snapshot` | `X-API-Key` | analyse a tree and keep it in the server's store |
| `POST /query` | `X-API-Key` | one question asked of a stored snapshot |
| `POST /architecture` | `X-API-Key` | a stored snapshot checked against a declared architecture |

`POST /analyze` takes `{ "root", "languages"?, "include_call_graph"?,
"include_doc_coverage"? }`. `languages` empty means every supported language;
the two `include_*` flags default to `true`. `root` is confined to the server's
workspace base when one is configured.

A refusal is `{ "error": "<sentence>", "reason": "<stable code>" }` with an HTTP
status. `error` is a human sentence and may be reworded; **`reason` is a stable
machine code** a client can branch on (`invalid_api_key`, `invalid_request`,
`root_outside_boundary`, `capacity_unavailable`, …) and is never re-spelled once
published. It carries no filesystem path. Every SDK surfaces `status` and
`reason` on its error type.

`verify`, `query` and `architecture` take what their endpoint takes —
`architecture` the declaration's text and its `format`, `query` a `kind` and
the subject that kind needs — and answer parsed JSON. **A verdict is not an
error**: a tree that no longer matches is `verified: false`, a broken rule is
`verdict: "violated"`, both with a 200. An SDK error means the question was not
answered.

Every call is **safe to retry** on a transient network error. `analyze`,
`verify`, `query` and `architecture` read and write nothing; `snapshot` writes
to the server's store, and storing the same tree again answers the same `id`
with `reused: true`. The SDKs do no automatic retry; add your own policy if you
want one.

`openapi.yaml` is the single source of truth for all of the above.

## The SDKs

| Language | Location | HTTP / JSON | Verified here |
|---|---|---|---|
| Python | `python/muundo_client.py` | `urllib` (stdlib only) | ✅ conformance |
| TypeScript / JavaScript | `typescript/` | `fetch` (stdlib) | ✅ typechecked + conformance |
| Rust | `rust/` | `ureq` + `serde_json` | ✅ clippy + conformance |
| Go | `go/` | `net/http` (stdlib only) | ✅ `go vet` + conformance (Go 1.27.2) |
| C# | `csharp/` | `HttpClient` + `System.Text.Json` (BCL) | ✅ warnings as errors + conformance (.NET 8) |
| Java | `java/` | `java.net.http` + Jackson | ✅ `javac --release 11 -Xlint:all -Werror` + conformance (JDK 21, Jackson 2.17.2) |

### Where each one is published

| Language | Registry | Package | Install |
|---|---|---|---|
| Python | PyPI | `muundo-client` (import `muundo_client`) | `pip install muundo-client` |
| TypeScript / JavaScript | npm | `@muundo/client` | `npm install @muundo/client` |
| Rust | crates.io | `muundo-client` | `cargo add muundo-client` |
| Go | Go module proxy | `github.com/kionowo/muundo/sdks/go` | `go get github.com/kionowo/muundo/sdks/go@v0.1.0` |
| C# | NuGet | `Muundo.Client` | `dotnet add package Muundo.Client` |
| Java / Kotlin | Maven Central | `dev.muundo:muundo-client` | `implementation("dev.muundo:muundo-client:0.1.0")` |

The PyPI name `muundo` is the engine's own Python bindings, which run the
analysis in-process; `muundo-client` is this HTTP client. Each SDK directory has
a short README with its install line and a first example.

**Verified here** means `conformance/run.sh` passed for it: one scenario,
written once per SDK, run against a live muundo server — all seven endpoints,
and two refusals (`400 invalid_declaration`, `401 invalid_api_key`) reaching the
SDK's error type. See `conformance/README.md`.

**Kotlin** (on the JVM) uses the Java SDK directly — Kotlin calls Java without a
shim. For Kotlin/Native or Android below API 34, generate a client from
`openapi.yaml` instead.

**C, C++, Ada, or any other language** generate from `openapi.yaml` with your
usual OpenAPI generator, for example:

```sh
openapi-generator-cli generate -i openapi.yaml -g cpp-restsdk -o ./cpp-client
openapi-generator-cli generate -i openapi.yaml -g ada        -o ./ada-client
```

## Usage at a glance

Python:

```python
from muundo_client import MuundoClient
client = MuundoClient("http://localhost:8080", api_key="secret")
report = client.analyze("/path/to/repo", languages=["python", "rust"])
print(report["repository_name"], len(report["entities"]))
```

TypeScript:

```ts
import { MuundoClient } from "@muundo/client";
const client = new MuundoClient("http://localhost:8080", { apiKey: "secret" });
const report = await client.analyze("/path/to/repo", { languages: ["typescript"] });
```

Go:

```go
client := muundo.New("http://localhost:8080", muundo.WithAPIKey("secret"))
report, err := client.Analyze(context.Background(), muundo.AnalyzeRequest{Root: "/path/to/repo"})
```

A stored snapshot, then the architecture checked against it (Python):

```python
client.snapshot("/path/to/repo", ref="head")
print(client.query("search", words="connect db", excerpts=True)["result"])
print(client.query("callers", name="Pool.connect")["result"])
verdict = client.architecture(open("architecture.toml").read(), "toml", draw="mermaid")
print(verdict["verdict"], verdict["diagram"])
```

Rust, C# and Java follow the same shape — see each SDK's own doc comment, and
`conformance/` for the whole scenario in every language.

## Why thin clients, not generated typed reports

The request is tiny and the report is large and evolving, so every SDK types the
**request** and returns the **report as parsed JSON** (a `dict`, `JsonNode`,
`JsonElement`, `serde_json::Value`, …). The report's shape is versioned by its
`version` field; consult the report schema in the muundo documentation for its
members. This keeps the SDKs small and keeps them working across report-schema
additions.
