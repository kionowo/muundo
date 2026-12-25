# @muundo/client (TypeScript / JavaScript)

A thin HTTP client for the muundo analysis server (`muundo-server`). It uses
the global `fetch` (Node 18+ and browsers) and has no dependencies.

```sh
npm install @muundo/client
```

```ts
import { MuundoClient, MuundoError } from "@muundo/client";

const client = new MuundoClient("http://localhost:8080", { apiKey: "secret" });
const report = await client.analyze("/path/to/repo", { languages: ["typescript"] });
console.log(report.repository_name, report.entities.length);

try {
  await client.architecture("version = 2", "toml");
} catch (e) {
  if (e instanceof MuundoError) console.log(e.status, e.reason); // 400 invalid_declaration
}
```

- Server API reference: https://docs.muundo.dev/REFERENCE/
- The contract every SDK follows (endpoints, errors, retries):
  [`sdks/README.md`](https://github.com/kionowo/muundo/blob/main/sdks/README.md)

Licensed under Apache-2.0.
