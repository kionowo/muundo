//! Muundo HTTP client for Rust.
//!
//! A thin blocking client over the muundo analysis server, built on [`ureq`]. It
//! wraps the seven endpoints — [`MuundoClient::health`], [`MuundoClient::info`],
//! [`MuundoClient::analyze`], [`MuundoClient::verify`],
//! [`MuundoClient::snapshot`], [`MuundoClient::query`] and
//! [`MuundoClient::architecture`] — sends the `X-API-Key` header, and turns a
//! refusal into a typed [`MuundoError`] carrying the server's stable `reason`
//! code. Every answer comes back as [`serde_json::Value`]; a report's shape is
//! versioned by its `version` field.
//!
//! A Rust program that runs in the same process as the engine should prefer the
//! `muundo-core` crate directly; this client is for talking to a REMOTE server.
//!
//! ```no_run
//! use muundo_client::MuundoClient;
//! let client = MuundoClient::new("http://localhost:8080").with_api_key("secret");
//! let report = client.analyze("/path/to/repo", &["python".into()], true, true)?;
//! println!("{}", report["repository_name"]);
//! # Ok::<(), muundo_client::MuundoError>(())
//! ```

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

/// A client for one muundo server.
pub struct MuundoClient {
    base_url: String,
    api_key: Option<String>,
    agent: ureq::Agent,
}

/// A refused or failed request.
#[derive(Debug)]
pub enum MuundoError {
    /// The server refused or failed the request. `reason` is its stable machine
    /// code (`None` when the refusal carries none); `message` is the sentence.
    Api {
        /// The HTTP status.
        status: u16,
        /// The stable machine code, or `None`.
        reason: Option<String>,
        /// The human-readable sentence.
        message: String,
    },
    /// The request never completed (connection, timeout, or a malformed body).
    Transport(String),
}

impl std::fmt::Display for MuundoError {
    /// One line naming the failure and, for an API refusal, its code.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MuundoError::Api {
                status,
                reason,
                message,
            } => write!(
                f,
                "{status} {}: {message}",
                reason.as_deref().unwrap_or("error")
            ),
            MuundoError::Transport(detail) => write!(f, "transport error: {detail}"),
        }
    }
}

impl std::error::Error for MuundoError {}

/// The body of a `POST /analyze` request.
#[derive(Serialize)]
struct AnalyzeRequest<'a> {
    root: &'a str,
    languages: &'a [String],
    include_call_graph: bool,
    include_doc_coverage: bool,
}

/// Options for [`MuundoClient::snapshot`]; every field may be left out.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SnapshotOptions {
    /// A name to point at the snapshot, e.g. `base` or `head`.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
    /// A word for a person reading the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The source revision. Context, never identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// The questions a stored snapshot answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryKind {
    /// Every declaration whose name holds the `words`.
    Search,
    /// A declaration, by `name`.
    Entity,
    /// Who calls `name`.
    Callers,
    /// What `name` calls.
    Callees,
    /// What a change to `name` — a declaration, or a file — reaches.
    Impact,
    /// What the file at `path` declares.
    File,
    /// Every file the snapshot read, under `path` when given.
    Files,
    /// What the tree adds up to.
    Summary,
    /// Whether the snapshot still matches the tree at `root`.
    Freshness,
}

/// Options for [`MuundoClient::query`]; which ones a kind needs is in
/// [`QueryKind`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct QueryOptions {
    /// The declaration, for `Entity`, `Callers`, `Callees` and `Impact` —
    /// `Class.method` is enough; `Impact` also takes a file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The file, for `File`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The tree to check against, for `Freshness`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Which snapshot; the server's default is `head`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// How many hops to walk, for `Callers` and `Callees`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Keep at most this many items; every cut is declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// The largest answer wanted, in bytes of its JSON: the most items per
    /// list that fit are kept and named in `fitted_to_bytes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// How many items of each list to pass over: a cut list's `next_offset`,
    /// for its next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// How many hubs and hotspots to name, for `Summary`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top: Option<u32>,
    /// For `Search`: the words a name would hold, e.g. `load go mod`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub words: Option<String>,
    /// Give each place the code there, from a file that still hashes the same.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub excerpts: bool,
}

/// Options for [`MuundoClient::architecture`]; every field may be left out.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ArchitectureOptions {
    /// Which snapshot; the server's default is `head`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// Evidence listed per rule, 1 to 1000 (default 20).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// Also answer `diagram`, drawn in `mermaid`, `plantuml`, `structurizr`
    /// or `markdown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draw: Option<String>,
}

impl MuundoClient {
    /// A client for the server at `base_url`, with a 60-second timeout.
    pub fn new(base_url: impl Into<String>) -> Self {
        // `timeout_global` bounds the whole call, as ureq 2's `timeout` did. A
        // 4xx/5xx must come back as a response, not an error, so that
        // `into_result` can read the server's error envelope from its body.
        // TLS runs on ring, as it did under ureq 2: ureq is built without a
        // provider so that no C toolchain is forced on the SDK's users.
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(ring_provider())
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: None,
            agent,
        }
    }

    /// Set the `X-API-Key` sent with every authenticated request.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// The liveness probe: `{"status": "ok", "version": ...}`.
    pub fn health(&self) -> Result<Value, MuundoError> {
        self.get("/health")
    }

    /// The server's identity and the languages it can parse.
    pub fn info(&self) -> Result<Value, MuundoError> {
        self.get("/info")
    }

    /// Analyse `root` and return the report. `languages` empty means all.
    pub fn analyze(
        &self,
        root: &str,
        languages: &[String],
        include_call_graph: bool,
        include_doc_coverage: bool,
    ) -> Result<Value, MuundoError> {
        let body = AnalyzeRequest {
            root,
            languages,
            include_call_graph,
            include_doc_coverage,
        };
        self.post("/analyze", body)
    }

    /// Check `report` against the tree at `root`. A tree that no longer
    /// matches is `"verified": false` — an answer; an error means nothing was
    /// checked.
    pub fn verify(&self, root: &str, report: &Value) -> Result<Value, MuundoError> {
        self.post(
            "/verify",
            serde_json::json!({ "root": root, "report": report }),
        )
    }

    /// Analyse `root` and keep it in the server's store. Answers `id`,
    /// `reused`, `ref` and `complete`.
    pub fn snapshot(&self, root: &str, options: &SnapshotOptions) -> Result<Value, MuundoError> {
        let mut body = serde_json::to_value(options).unwrap_or_default();
        body["root"] = Value::from(root);
        self.post("/snapshot", body)
    }

    /// Ask a stored snapshot one question, without analysing again.
    pub fn query(&self, kind: QueryKind, options: &QueryOptions) -> Result<Value, MuundoError> {
        let mut body = serde_json::to_value(options).unwrap_or_default();
        body["kind"] = serde_json::to_value(kind).unwrap_or_default();
        self.post("/query", body)
    }

    /// Check a stored snapshot against a declared architecture, given as
    /// text in `format` (`toml`, `json`, `yaml`, `structurizr`, `plantuml`,
    /// `mermaid`, `markdown`). A violated rule is `"verdict": "violated"` — an
    /// answer, not an error.
    pub fn architecture(
        &self,
        declaration: &str,
        format: &str,
        options: &ArchitectureOptions,
    ) -> Result<Value, MuundoError> {
        let mut body = serde_json::to_value(options).unwrap_or_default();
        body["declaration"] = Value::from(declaration);
        body["format"] = Value::from(format);
        self.post("/architecture", body)
    }

    /// An authenticated POST of a JSON body.
    fn post(&self, path: &str, body: impl Serialize) -> Result<Value, MuundoError> {
        let mut request = self.agent.post(format!("{}{}", self.base_url, path));
        if let Some(key) = &self.api_key {
            request = request.header("X-API-Key", key);
        }
        into_result(request.send_json(serde_json::to_value(body).unwrap_or(Value::Null)))
    }

    /// A GET that needs no authentication.
    fn get(&self, path: &str) -> Result<Value, MuundoError> {
        into_result(self.agent.get(format!("{}{}", self.base_url, path)).call())
    }
}

/// rustls' ring provider. rustls deprecates it because ring has no
/// post-quantum key exchange; that is the trade for a build without a C
/// toolchain, and the same key exchanges ureq 2 negotiated.
#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Read a response body as JSON. ureq 3 caps a body read at 10 MB unless told
/// otherwise; a report of a large tree is bigger, and ureq 2 never capped it.
fn read_json(response: &mut ureq::http::Response<ureq::Body>) -> Result<Value, ureq::Error> {
    response
        .body_mut()
        .with_config()
        .limit(u64::MAX)
        .read_json::<Value>()
}

/// Convert a `ureq` outcome into a JSON value or a typed error, reading the
/// error envelope on a non-2xx status.
fn into_result(
    outcome: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Value, MuundoError> {
    let mut response = outcome.map_err(|e| MuundoError::Transport(e.to_string()))?;
    let status = response.status();
    if status.is_success() {
        return read_json(&mut response).map_err(|e| MuundoError::Transport(e.to_string()));
    }
    let envelope = read_json(&mut response).unwrap_or(Value::Null);
    let reason = envelope
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    let message = envelope
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("request failed")
        .to_string();
    Err(MuundoError::Api {
        status: status.as_u16(),
        reason,
        message,
    })
}
