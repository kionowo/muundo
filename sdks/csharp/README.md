# Muundo.Client (C#)

A thin HTTP client for the muundo analysis server (`muundo-server`). It uses
`HttpClient` and `System.Text.Json` from the base library; no other
dependencies. Targets .NET 8.

```sh
dotnet add package Muundo.Client
```

```csharp
using Muundo;

using var client = new MuundoClient("http://localhost:8080", "secret");
var report = await client.AnalyzeAsync("/path/to/repo");
Console.WriteLine(report.GetProperty("entities").GetArrayLength());

try
{
    await client.ArchitectureAsync("version = 2", "toml");
}
catch (MuundoException e)
{
    Console.WriteLine($"{e.Status} {e.Reason}"); // 400 invalid_declaration
}
```

- Server API reference: https://docs.muundo.dev/REFERENCE/
- The contract every SDK follows (endpoints, errors, retries):
  [`sdks/README.md`](https://github.com/kionowo/muundo/blob/main/sdks/README.md)

Licensed under Apache-2.0.
