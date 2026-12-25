// The conformance scenario, through the C# SDK.
using System;
using System.Threading.Tasks;
using Muundo;

var url = Environment.GetEnvironmentVariable("MUUNDO_URL")!;
var declaration = Environment.GetEnvironmentVariable("MUUNDO_DECLARATION")!;
using var c = new MuundoClient(url, "secret");

void Expect(bool condition, string what)
{
    if (!condition)
    {
        Console.Error.WriteLine($"csharp: {what}");
        Environment.Exit(1);
    }
}

async Task Refused(Func<Task> call, int status, string reason)
{
    try
    {
        await call();
    }
    catch (MuundoException e)
    {
        Expect(e.Status == status && e.Reason == reason, $"refusal {e.Status} {e.Reason}");
        return;
    }
    Expect(false, $"no refusal where {reason} was expected");
}

Expect((await c.HealthAsync()).GetProperty("status").GetString() == "ok", "health");
Expect((await c.InfoAsync()).GetProperty("name").GetString() == "muundo-server", "info");
var report = await c.AnalyzeAsync("tree");
Expect(report.GetProperty("entities").GetArrayLength() == 2, "analyze");
Expect((await c.VerifyAsync("tree", report)).GetProperty("verified").GetBoolean(), "verify");
var saved = await c.SnapshotAsync("tree", reference: "head");
Expect(saved.GetProperty("complete").GetBoolean() && saved.GetProperty("ref").GetString() == "head", "snapshot");
var found = (await c.QueryAsync("search", words: "load", excerpts: true)).GetProperty("result")[0];
Expect(found.GetProperty("qualified_name").GetString() == "db/store.py::load"
    && found.GetProperty("excerpt").GetProperty("text").GetString()!.StartsWith("def load"), "search");
var callers = await c.QueryAsync("callers", name: "load");
Expect(callers.GetProperty("result")[0].GetProperty("entity").GetString() == "web/page.py::show", "query");
var impact = await c.QueryAsync("impact", name: "db/store.py");
Expect(impact.GetProperty("result").GetProperty("files_to_recheck").GetRawText() == "[\"db/store.py\",\"web/page.py\"]", "impact");
var verdict = await c.ArchitectureAsync(declaration, "toml", draw: "mermaid");
Expect(verdict.GetProperty("verdict").GetString() == "violated"
    && verdict.GetProperty("diagram").GetString()!.Contains("muundo_observed"), "architecture");
await Refused(() => c.ArchitectureAsync("version = 2", "toml"), 400, "invalid_declaration");
await Refused(async () =>
{
    using var bad = new MuundoClient(url, "wrong");
    await bad.AnalyzeAsync("tree");
}, 401, "invalid_api_key");
Console.WriteLine("csharp: ok");
