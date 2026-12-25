// Muundo HTTP client for C#.
//
// A thin client over the muundo analysis server, built on the built-in
// HttpClient and System.Text.Json — no external dependencies. It wraps the seven
// endpoints (Health, Info, Analyze, Verify, Snapshot, Query, Architecture), sends
// the X-API-Key header, and throws a typed MuundoException carrying the server's
// stable reason code on any non-2xx response. Every answer comes back as a
// JsonElement; a report's shape is versioned by its "version" member.
//
//   using Muundo;
//   var client = new MuundoClient("http://localhost:8080", apiKey: "secret");
//   JsonElement report = await client.AnalyzeAsync("/path/to/repo",
//       languages: new[] { "csharp", "python" });
//   Console.WriteLine(report.GetProperty("repository_name").GetString());

using System;
using System.Collections.Generic;
using System.Net.Http;
using System.Net.Http.Json;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

namespace Muundo;

/// <summary>A refused or failed request. <see cref="Reason"/> is the server's
/// stable machine code, or null when the refusal carries none.</summary>
public sealed class MuundoException : Exception
{
    /// <summary>The HTTP status.</summary>
    public int Status { get; }

    /// <summary>The server's stable machine code, or null.</summary>
    public string? Reason { get; }

    /// <summary>A refusal with this status, code and human sentence.</summary>
    public MuundoException(int status, string? reason, string message)
        : base($"{status} {reason ?? "error"}: {message}")
    {
        Status = status;
        Reason = reason;
    }
}

/// <summary>A client for one muundo server.</summary>
public sealed class MuundoClient : IDisposable
{
    private readonly HttpClient _http;
    private readonly string? _apiKey;
    private readonly bool _ownsHttp;

    /// <summary>Create a client for the server at <paramref name="baseUrl"/>.
    /// Pass an existing <see cref="HttpClient"/> to control timeouts or proxies;
    /// otherwise one with a 60-second timeout is created and disposed with this
    /// client.</summary>
    public MuundoClient(string baseUrl, string? apiKey = null, HttpClient? http = null)
    {
        _apiKey = apiKey;
        _ownsHttp = http is null;
        _http = http ?? new HttpClient { Timeout = TimeSpan.FromSeconds(60) };
        _http.BaseAddress = new Uri(baseUrl.TrimEnd('/') + "/");
    }

    /// <summary>The liveness probe.</summary>
    public Task<JsonElement> HealthAsync(CancellationToken ct = default) =>
        SendAsync(HttpMethod.Get, "health", null, authenticated: false, ct);

    /// <summary>The server's identity and the languages it can parse.</summary>
    public Task<JsonElement> InfoAsync(CancellationToken ct = default) =>
        SendAsync(HttpMethod.Get, "info", null, authenticated: false, ct);

    /// <summary>Analyse <paramref name="root"/> and return the report. An empty
    /// or null <paramref name="languages"/> means every supported language.</summary>
    public Task<JsonElement> AnalyzeAsync(
        string root,
        IEnumerable<string>? languages = null,
        bool includeCallGraph = true,
        bool includeDocCoverage = true,
        CancellationToken ct = default)
    {
        var body = new Dictionary<string, object?>
        {
            ["root"] = root,
            ["languages"] = languages ?? Array.Empty<string>(),
            ["include_call_graph"] = includeCallGraph,
            ["include_doc_coverage"] = includeDocCoverage,
        };
        return SendAsync(HttpMethod.Post, "analyze", body, authenticated: true, ct);
    }

    /// <summary>Check <paramref name="report"/> against the tree at
    /// <paramref name="root"/>. A tree that no longer matches is
    /// <c>"verified": false</c> — an answer; an exception means nothing was
    /// checked.</summary>
    public Task<JsonElement> VerifyAsync(string root, JsonElement report, CancellationToken ct = default) =>
        SendAsync(HttpMethod.Post, "verify", Present(("root", root), ("report", report)), authenticated: true, ct);

    /// <summary>Analyse <paramref name="root"/> and keep it in the server's
    /// store. <paramref name="reference"/> names it (<c>base</c>, <c>head</c>);
    /// <paramref name="revision"/> is context, never identity.</summary>
    public Task<JsonElement> SnapshotAsync(
        string root,
        string? reference = null,
        string? label = null,
        string? revision = null,
        CancellationToken ct = default) =>
        SendAsync(
            HttpMethod.Post,
            "snapshot",
            Present(("root", root), ("ref", reference), ("label", label), ("revision", revision)),
            authenticated: true,
            ct);

    /// <summary>Ask a stored snapshot one question, without analysing again.
    /// <paramref name="kind"/> is <c>search</c> (with <paramref name="words"/>),
    /// <c>entity</c>, <c>callers</c> or
    /// <c>callees</c> or <c>impact</c> (with <paramref name="name"/>), <c>file</c> (with
    /// <paramref name="path"/>), <c>files</c> (every file read, under
    /// <paramref name="path"/> when given), <c>summary</c>, or <c>freshness</c> (with
    /// <paramref name="root"/>). The snapshot defaults to <c>head</c>;
    /// <paramref name="offset"/> is a cut list's <c>next_offset</c>, for its next page.</summary>
    public Task<JsonElement> QueryAsync(
        string kind,
        string? name = null,
        string? path = null,
        string? root = null,
        string? snapshot = null,
        int? depth = null,
        int? maxItems = null,
        int? top = null,
        string? words = null,
        long? maxBytes = null,
        bool excerpts = false,
        int? offset = null,
        CancellationToken ct = default) =>
        SendAsync(
            HttpMethod.Post,
            "query",
            Present(
                ("kind", kind), ("name", name), ("path", path), ("root", root), ("snapshot", snapshot),
                ("depth", depth), ("max_items", maxItems), ("top", top), ("words", words),
                ("max_bytes", maxBytes), ("excerpts", excerpts ? true : null), ("offset", offset)),
            authenticated: true,
            ct);

    /// <summary>Check a stored snapshot against a declared architecture, given
    /// as text in <paramref name="format"/> (<c>toml</c>, <c>json</c>,
    /// <c>yaml</c>, <c>structurizr</c>, <c>plantuml</c>, <c>mermaid</c>,
    /// <c>markdown</c>). A violated rule is <c>"verdict": "violated"</c> — an
    /// answer, not an exception. <paramref name="draw"/> adds
    /// <c>diagram</c>.</summary>
    public Task<JsonElement> ArchitectureAsync(
        string declaration,
        string format,
        string? snapshot = null,
        int? maxItems = null,
        string? draw = null,
        CancellationToken ct = default) =>
        SendAsync(
            HttpMethod.Post,
            "architecture",
            Present(
                ("declaration", declaration), ("format", format), ("snapshot", snapshot),
                ("max_items", maxItems), ("draw", draw)),
            authenticated: true,
            ct);

    /// <summary>The fields that were given: the server applies its own
    /// defaults to the rest.</summary>
    private static Dictionary<string, object?> Present(params (string Key, object? Value)[] fields)
    {
        var body = new Dictionary<string, object?>();
        foreach (var (key, value) in fields)
        {
            if (value is not null)
            {
                body[key] = value;
            }
        }
        return body;
    }

    private async Task<JsonElement> SendAsync(
        HttpMethod method, string path, object? body, bool authenticated, CancellationToken ct)
    {
        using var request = new HttpRequestMessage(method, path);
        if (body is not null)
        {
            request.Content = JsonContent.Create(body);
        }
        if (authenticated && _apiKey is not null)
        {
            request.Headers.Add("X-API-Key", _apiKey);
        }

        using var response = await _http.SendAsync(request, ct).ConfigureAwait(false);
        var text = await response.Content.ReadAsStringAsync(ct).ConfigureAwait(false);
        if (!response.IsSuccessStatusCode)
        {
            throw ErrorFromBody((int)response.StatusCode, text);
        }
        using var document = JsonDocument.Parse(text);
        return document.RootElement.Clone();
    }

    private static MuundoException ErrorFromBody(int status, string text)
    {
        string? reason = null;
        string message = string.IsNullOrEmpty(text) ? "request failed" : text;
        try
        {
            using var document = JsonDocument.Parse(text);
            var root = document.RootElement;
            if (root.TryGetProperty("error", out var errorProp) &&
                errorProp.ValueKind == JsonValueKind.String)
            {
                message = errorProp.GetString() ?? message;
            }
            if (root.TryGetProperty("reason", out var reasonProp) &&
                reasonProp.ValueKind == JsonValueKind.String)
            {
                reason = reasonProp.GetString();
            }
        }
        catch (JsonException)
        {
            // Not JSON — keep the raw text as the message.
        }
        return new MuundoException(status, reason, message);
    }

    /// <summary>Dispose the internal <see cref="HttpClient"/> when this client
    /// created it.</summary>
    public void Dispose()
    {
        if (_ownsHttp)
        {
            _http.Dispose();
        }
    }
}
