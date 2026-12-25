# muundo-client (Python)

A thin HTTP client for the muundo analysis server (`muundo-server`). Standard
library only; it installs nothing else.

```sh
pip install muundo-client
```

The import name is `muundo_client`. (The PyPI name `muundo` is the engine's
own Python bindings, which run the analysis in-process.)

```python
from muundo_client import MuundoClient, MuundoError

client = MuundoClient("http://localhost:8080", api_key="secret")
report = client.analyze("/path/to/repo", languages=["python", "rust"])
print(report["repository_name"], len(report["entities"]))

client.snapshot("/path/to/repo", ref="head")
print(client.query("callers", name="Pool.connect")["result"])

try:
    client.architecture("version = 2", "toml")
except MuundoError as e:
    print(e.status, e.reason)  # 400 invalid_declaration
```

- Server API reference: https://docs.muundo.dev/REFERENCE/
- The contract every SDK follows (endpoints, errors, retries):
  [`sdks/README.md`](https://github.com/kionowo/muundo/blob/main/sdks/README.md)

Licensed under Apache-2.0.
