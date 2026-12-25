// The conformance scenario, through the Go SDK.
package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"strings"

	muundo "github.com/kionowo/muundo/sdks/go"
)

func expect(condition bool, what string) {
	if !condition {
		fmt.Fprintln(os.Stderr, "go:", what)
		os.Exit(1)
	}
}

func must[T any](value T, err error) T {
	expect(err == nil, fmt.Sprint(err))
	return value
}

func refused(err error, status int, reason string) {
	var e *muundo.Error
	expect(errors.As(err, &e), "no refusal where "+reason+" was expected")
	expect(e.Status == status && e.Reason == reason, fmt.Sprintf("refusal %d %s", e.Status, e.Reason))
}

func main() {
	ctx := context.Background()
	url, declaration := os.Getenv("MUUNDO_URL"), os.Getenv("MUUNDO_DECLARATION")
	c := muundo.New(url, muundo.WithAPIKey("secret"))
	expect(must(c.Health(ctx))["status"] == "ok", "health")
	expect(must(c.Info(ctx))["name"] == "muundo-server", "info")
	report := must(c.Analyze(ctx, muundo.AnalyzeRequest{Root: "tree"}))
	expect(len(report["entities"].([]any)) == 2, "analyze")
	expect(must(c.Verify(ctx, "tree", report))["verified"] == true, "verify")
	saved := must(c.Snapshot(ctx, muundo.SnapshotRequest{Root: "tree", Ref: "head"}))
	expect(saved["complete"] == true && saved["ref"] == "head", "snapshot")
	search := must(c.Query(ctx, muundo.QueryRequest{Kind: "search", Words: "load", Excerpts: true}))
	found := search["result"].([]any)[0].(map[string]any)
	excerpt := found["excerpt"].(map[string]any)
	expect(found["qualified_name"] == "db/store.py::load" && strings.HasPrefix(excerpt["text"].(string), "def load"), "search")
	callers := must(c.Query(ctx, muundo.QueryRequest{Kind: "callers", Name: "load"}))
	first := callers["result"].([]any)[0].(map[string]any)
	expect(first["entity"] == "web/page.py::show", "query")
	impact := must(c.Query(ctx, muundo.QueryRequest{Kind: "impact", Name: "db/store.py"}))
	recheck := fmt.Sprint(impact["result"].(map[string]any)["files_to_recheck"])
	expect(recheck == "[db/store.py web/page.py]", "impact")
	verdict := must(c.Architecture(ctx, muundo.ArchitectureRequest{Declaration: declaration, Format: "toml", Draw: "mermaid"}))
	expect(verdict["verdict"] == "violated" && strings.Contains(verdict["diagram"].(string), "muundo_observed"), "architecture")
	_, err := c.Architecture(ctx, muundo.ArchitectureRequest{Declaration: "version = 2", Format: "toml"})
	refused(err, 400, "invalid_declaration")
	_, err = muundo.New(url, muundo.WithAPIKey("wrong")).Analyze(ctx, muundo.AnalyzeRequest{Root: "tree"})
	refused(err, 401, "invalid_api_key")
	fmt.Println("go: ok")
}
