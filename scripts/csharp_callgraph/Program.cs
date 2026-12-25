// Where does every call in a C# tree go? Roslyn's own binder answers.
//
// `SemanticModel.GetSymbolInfo` names the member a call resolves to, and the
// symbol's `DeclaringSyntaxReferences` name where it is WRITTEN — file and
// line, the same key the Rust, C++, Go, TypeScript and Java harnesses use, so
// no name has to be matched between two vocabularies.
//
// One JSON object per line on stdout: {file, line, name, target, targetLine}.
// `target` is null when the call reaches something this compilation has no
// source for: a package, the base class library.
//
//   csharp_callgraph <tree-root>

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;

internal static class Program
{
    private static readonly string[] Skipped = { "bin", "obj", "node_modules", ".git" };

    private static int Main(string[] args)
    {
        if (args.Length < 1)
        {
            Console.Error.WriteLine("usage: csharp_callgraph <tree-root>");
            return 2;
        }
        var root = Path.GetFullPath(args[0]);
        var sources = Sources(root).ToList();
        if (sources.Count == 0)
        {
            Console.Error.WriteLine($"no .cs under {root}");
            return 2;
        }
        var owned = new HashSet<string>(sources, StringComparer.Ordinal);
        var trees = sources.ToDictionary(
            path => path,
            path => CSharpSyntaxTree.ParseText(File.ReadAllText(path), path: path));
        var compilation = CSharpCompilation.Create(
            "muundo",
            trees.Values,
            RuntimeReferences(),
            new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary));

        var stdout = Console.Out;
        foreach (var (path, tree) in trees)
        {
            var model = compilation.GetSemanticModel(tree);
            var text = tree.GetText();
            foreach (var node in tree.GetRoot().DescendantNodes())
            {
                var called = Called(node);
                if (called is null) continue;
                var symbol = model.GetSymbolInfo(node).Symbol;
                Emit(stdout, root, owned, path, text, called.Value.at, called.Value.name,
                     symbol, node is ObjectCreationExpressionSyntax);
            }
        }
        stdout.Flush();
        return 0;
    }

    /// <summary>The name a call site writes, and the node that carries it.</summary>
    private static (SyntaxNode at, string name)? Called(SyntaxNode node)
    {
        switch (node)
        {
            case InvocationExpressionSyntax invocation:
            {
                var named = Named(invocation.Expression);
                return (named, SimpleName(named));
            }
            // `new Thing()` IS a call, and muundo names the TYPE it builds.
            case ObjectCreationExpressionSyntax creation:
                return (creation.Type, SimpleName(creation.Type));
            // `: base(…)` / `: this(…)` — the constructor a constructor
            // delegates to. muundo names it after the class, as it names
            // every other constructor.
            case ConstructorInitializerSyntax initializer:
                return (initializer.ThisOrBaseKeyword.Parent, null);
            default:
                return null;
        }
    }

    /// <summary>`a.b.Run` is written at `Run`.</summary>
    private static SyntaxNode Named(ExpressionSyntax expression) => expression switch
    {
        MemberAccessExpressionSyntax member => member.Name,
        MemberBindingExpressionSyntax binding => binding.Name,
        _ => expression,
    };

    private static string SimpleName(SyntaxNode node)
    {
        var text = node.ToString();
        var angle = text.IndexOf('<');
        if (angle >= 0) text = text.Substring(0, angle);
        var dot = text.LastIndexOf('.');
        return dot >= 0 ? text.Substring(dot + 1) : text;
    }

    /// <summary>One row, or nothing when the site has no line.</summary>
    private static void Emit(
        TextWriter stdout, string root, HashSet<string> owned, string path,
        Microsoft.CodeAnalysis.Text.SourceText text, SyntaxNode at, string name,
        ISymbol symbol, bool constructingAType)
    {
        var line = text.Lines.GetLineFromPosition(at.SpanStart).LineNumber + 1;
        // A CONSTRUCTOR IS NAMED AFTER ITS CLASS on both sides, so `: base(…)`
        // is keyed by the base class and not by the keyword.
        name ??= symbol?.ContainingType?.Name ?? "base";
        string target = null;
        var targetLine = -1;
        // `new Thing()` resolves to the CONSTRUCTOR; the TYPE is what muundo
        // names, and an inherited constructor would otherwise point at the
        // base. `: base(…)` keeps the constructor: that call reaches the
        // constructor itself, which muundo names after its class.
        var declared = constructingAType && symbol is IMethodSymbol m
            ? m.ContainingType
            : symbol;
        // THE IDENTIFIER, not the declaration's span. Roslyn's span for a
        // class starts at its ATTRIBUTES — `[DataContract]` two lines above —
        // and muundo's entity starts at the `class` keyword, so the same
        // class came out as a wrong target on every decorated type.
        var written = declared?.Locations.FirstOrDefault(l => l.IsInSource);
        if (written is not null)
        {
            var where = written.SourceTree;
            target = where.FilePath;
            if (owned.Contains(where.FilePath))
            {
                targetLine = written.GetLineSpan().StartLinePosition.Line + 1;
            }
        }
        else if (declared is not null && declared.Locations.Length > 0)
        {
            // A SYMBOL WITH NO SOURCE came from metadata — the base class
            // library, a package. That is a FACT, not ignorance: the call left
            // the tree, which is what `outside` means. Reported as `null` it
            // would be excused instead of checked.
            target = "<metadata>";
        }
        var row = new StringBuilder("{\"file\":");
        Quote(row, Path.GetRelativePath(root, path));
        row.Append(",\"line\":").Append(line).Append(",\"name\":");
        Quote(row, name);
        row.Append(",\"target\":");
        if (target is null) row.Append("null");
        else Quote(row, owned.Contains(target) ? Path.GetRelativePath(root, target) : target);
        row.Append(",\"targetOwned\":").Append(target is not null && owned.Contains(target) ? "true" : "false");
        row.Append(",\"targetLine\":").Append(targetLine);
        // A PARTIAL TYPE IS ONE TYPE written in several files, and which of
        // its parts comes first is the order the files were handed over in.
        // Every part is listed, and any of them is that type.
        if (declared is INamedTypeSymbol && declared.Locations.Count(l => l.IsInSource) > 1)
        {
            row.Append(",\"targetParts\":[");
            var first = true;
            foreach (var part in declared.Locations.Where(l => l.IsInSource && owned.Contains(l.SourceTree.FilePath)))
            {
                if (!first) row.Append(',');
                first = false;
                row.Append('[');
                Quote(row, Path.GetRelativePath(root, part.SourceTree.FilePath));
                row.Append(',').Append(part.GetLineSpan().StartLinePosition.Line + 1).Append(']');
            }
            row.Append(']');
        }
        row.Append('}');
        stdout.WriteLine(row.ToString());
    }

    /// <summary>A JSON string, escaped for what a path or a name can hold.</summary>
    private static void Quote(StringBuilder into, string text)
    {
        into.Append('"');
        foreach (var c in text)
        {
            if (c is '"' or '\\') into.Append('\\').Append(c);
            else if (c < 0x20) into.Append("\\u").Append(((int)c).ToString("x4"));
            else into.Append(c);
        }
        into.Append('"');
    }

    /// <summary>Every `.cs` under a tree, skipping what is not source.</summary>
    private static IEnumerable<string> Sources(string root)
    {
        foreach (var path in Directory.EnumerateFiles(root, "*.cs", SearchOption.AllDirectories))
        {
            var relative = Path.GetRelativePath(root, path);
            var parts = relative.Split(Path.DirectorySeparatorChar);
            if (parts.Any(p => Skipped.Contains(p) || p.StartsWith("."))) continue;
            yield return Path.GetFullPath(path);
        }
    }

    /// <summary>The assemblies of the running runtime, so external symbols bind.</summary>
    private static IEnumerable<MetadataReference> RuntimeReferences()
    {
        var dir = Path.GetDirectoryName(typeof(object).Assembly.Location);
        if (dir is null) yield break;
        foreach (var dll in Directory.EnumerateFiles(dir, "*.dll"))
        {
            MetadataReference reference = null;
            try { reference = MetadataReference.CreateFromFile(dll); }
            catch (Exception) { }
            if (reference is not null) yield return reference;
        }
    }
}
