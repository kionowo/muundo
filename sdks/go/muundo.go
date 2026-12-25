// Package muundo is a thin HTTP client for the Muundo code-analysis server.
//
// It wraps the seven endpoints — Health, Info, Analyze, Verify, Snapshot, Query
// and Architecture — sends the X-API-Key header, and returns a typed *Error
// carrying the server's stable reason code on any non-2xx response. Every answer
// comes back as a decoded map; a report's shape is versioned by its "version"
// field.
//
//	client := muundo.New("http://localhost:8080", muundo.WithAPIKey("secret"))
//	report, err := client.Analyze(context.Background(), muundo.AnalyzeRequest{
//		Root:      "/path/to/repo",
//		Languages: []string{"go", "python"},
//	})
//	if err != nil { log.Fatal(err) }
//	fmt.Println(report["repository_name"], len(report["entities"].([]any)))
package muundo

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"
)

// Client talks to one muundo server.
type Client struct {
	baseURL string
	apiKey  string
	http    *http.Client
}

// Option configures a Client.
type Option func(*Client)

// WithAPIKey sets the X-API-Key sent with Analyze.
func WithAPIKey(key string) Option {
	return func(c *Client) { c.apiKey = key }
}

// WithHTTPClient supplies a custom *http.Client (for timeouts, proxies, TLS).
func WithHTTPClient(h *http.Client) Option {
	return func(c *Client) { c.http = h }
}

// New builds a client for the server at baseURL. The default timeout is 60s.
func New(baseURL string, opts ...Option) *Client {
	c := &Client{
		baseURL: strings.TrimRight(baseURL, "/"),
		http:    &http.Client{Timeout: 60 * time.Second},
	}
	for _, opt := range opts {
		opt(c)
	}
	return c
}

// Error is a refused or failed request. Reason is the server's stable machine
// code (empty when the refusal carries none); Message is the human sentence.
type Error struct {
	Status  int
	Reason  string
	Message string
}

func (e *Error) Error() string {
	reason := e.Reason
	if reason == "" {
		reason = "error"
	}
	return fmt.Sprintf("%d %s: %s", e.Status, reason, e.Message)
}

// AnalyzeRequest is the body of an Analyze call. Languages empty means all.
// The IncludeCallGraph and IncludeDocCoverage pointers default to true when nil.
type AnalyzeRequest struct {
	Root               string
	Languages          []string
	IncludeCallGraph   *bool
	IncludeDocCoverage *bool
}

// Report is a decoded analysis report; its shape is versioned by "version".
type Report = map[string]any

// Health returns the liveness probe.
func (c *Client) Health(ctx context.Context) (map[string]any, error) {
	return c.do(ctx, http.MethodGet, "/health", nil, false)
}

// Info returns the server's identity and the languages it can parse.
func (c *Client) Info(ctx context.Context) (map[string]any, error) {
	return c.do(ctx, http.MethodGet, "/info", nil, false)
}

// Analyze analyses req.Root and returns the report, or a *Error on failure.
func (c *Client) Analyze(ctx context.Context, req AnalyzeRequest) (Report, error) {
	languages := req.Languages
	if languages == nil {
		languages = []string{}
	}
	body := map[string]any{
		"root":                 req.Root,
		"languages":            languages,
		"include_call_graph":   boolOrTrue(req.IncludeCallGraph),
		"include_doc_coverage": boolOrTrue(req.IncludeDocCoverage),
	}
	return c.do(ctx, http.MethodPost, "/analyze", body, true)
}

// Verify checks report against the tree at root. A tree that no longer matches
// is "verified": false — an answer; a *Error means nothing was checked.
func (c *Client) Verify(ctx context.Context, root string, report Report) (map[string]any, error) {
	return c.do(ctx, http.MethodPost, "/verify", map[string]any{"root": root, "report": report}, true)
}

// SnapshotRequest is the body of a Snapshot call. Ref names the snapshot
// ("base", "head"); Revision is context, never identity. Empty means left out.
type SnapshotRequest struct {
	Root     string `json:"root"`
	Ref      string `json:"ref,omitempty"`
	Label    string `json:"label,omitempty"`
	Revision string `json:"revision,omitempty"`
}

// Snapshot analyses req.Root and keeps it in the server's store. It answers
// "id", "reused", "ref" and "complete".
func (c *Client) Snapshot(ctx context.Context, req SnapshotRequest) (map[string]any, error) {
	return c.do(ctx, http.MethodPost, "/snapshot", req, true)
}

// QueryRequest is one question for a stored snapshot. Kind is "search" (with
// Words), "entity", "callers", "callees" or "impact" (with Name — "Class.method" is
// enough), "file" (with Path), "files" (every file read, under Path when
// given), "summary", or "freshness" (with Root). Snapshot defaults to "head" on
// the server; Excerpts adds the code at each place; Offset is a cut list's
// next_offset, for its next page; a zero field is left out.
type QueryRequest struct {
	Kind     string `json:"kind"`
	Name     string `json:"name,omitempty"`
	Path     string `json:"path,omitempty"`
	Root     string `json:"root,omitempty"`
	Snapshot string `json:"snapshot,omitempty"`
	Depth    int    `json:"depth,omitempty"`
	MaxItems int    `json:"max_items,omitempty"`
	MaxBytes int64  `json:"max_bytes,omitempty"`
	Offset   int    `json:"offset,omitempty"`
	Top      int    `json:"top,omitempty"`
	Words    string `json:"words,omitempty"`
	Excerpts bool   `json:"excerpts,omitempty"`
}

// Query asks a stored snapshot one question, without analysing again.
func (c *Client) Query(ctx context.Context, req QueryRequest) (map[string]any, error) {
	return c.do(ctx, http.MethodPost, "/query", req, true)
}

// ArchitectureRequest checks a stored snapshot against a declaration given as
// text. Format is "toml", "json", "yaml", "structurizr", "plantuml", "mermaid"
// or "markdown"; Draw ("mermaid", "plantuml", "structurizr", "markdown") adds
// "diagram" to the answer. A zero field is left out.
type ArchitectureRequest struct {
	Declaration string `json:"declaration"`
	Format      string `json:"format"`
	Snapshot    string `json:"snapshot,omitempty"`
	MaxItems    int    `json:"max_items,omitempty"`
	Draw        string `json:"draw,omitempty"`
}

// Architecture checks a stored snapshot against a declared architecture. A
// violated rule is "verdict": "violated" — an answer, not an error.
func (c *Client) Architecture(ctx context.Context, req ArchitectureRequest) (map[string]any, error) {
	return c.do(ctx, http.MethodPost, "/architecture", req, true)
}

func boolOrTrue(p *bool) bool {
	if p == nil {
		return true
	}
	return *p
}

func (c *Client) do(ctx context.Context, method, path string, body any, authenticated bool) (map[string]any, error) {
	var reader io.Reader
	if body != nil {
		encoded, err := json.Marshal(body)
		if err != nil {
			return nil, err
		}
		reader = bytes.NewReader(encoded)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, reader)
	if err != nil {
		return nil, err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if authenticated && c.apiKey != "" {
		req.Header.Set("X-API-Key", c.apiKey)
	}

	resp, err := c.http.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()

	data, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, errorFromBody(resp.StatusCode, data)
	}
	var out map[string]any
	if err := json.Unmarshal(data, &out); err != nil {
		return nil, err
	}
	return out, nil
}

func errorFromBody(status int, data []byte) *Error {
	var envelope struct {
		Error  string `json:"error"`
		Reason string `json:"reason"`
	}
	_ = json.Unmarshal(data, &envelope)
	message := envelope.Error
	if message == "" {
		message = "request failed"
	}
	return &Error{Status: status, Reason: envelope.Reason, Message: message}
}
