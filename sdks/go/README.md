# muundo Go client

A thin HTTP client for the muundo analysis server (`muundo-server`). Standard
library only (`net/http`).

```sh
go get github.com/kionowo/muundo/sdks/go@v0.1.0
```

The Go module lives in a subdirectory, so its release tag is `sdks/go/v0.1.0`.

```go
import (
	"context"
	"errors"
	"fmt"

	muundo "github.com/kionowo/muundo/sdks/go"
)

func main() {
	ctx := context.Background()
	client := muundo.New("http://localhost:8080", muundo.WithAPIKey("secret"))
	report, err := client.Analyze(ctx, muundo.AnalyzeRequest{Root: "/path/to/repo"})
	if err != nil {
		var refusal *muundo.Error
		if errors.As(err, &refusal) {
			fmt.Println(refusal.Status, refusal.Reason) // e.g. 401 invalid_api_key
		}
		return
	}
	fmt.Println(report["repository_name"], len(report["entities"].([]any)))
}
```

- Server API reference: https://docs.muundo.dev/REFERENCE/
- The contract every SDK follows (endpoints, errors, retries):
  [`sdks/README.md`](https://github.com/kionowo/muundo/blob/main/sdks/README.md)

Licensed under Apache-2.0.
