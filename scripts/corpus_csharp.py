#!/usr/bin/env python3
"""Are the C# call edges right? Roslyn is the oracle.

`scripts/csharp_callgraph` is a small program built on Microsoft.CodeAnalysis:
it binds every call with the compiler's own semantic model and prints where the
member it reaches is WRITTEN. File and line — the same key the Rust, C++, Go,
TypeScript and Java harnesses use, so no name is matched between two
vocabularies.

    (cd scripts/csharp_callgraph && dotnet build -c Release -o <somewhere>)
    scripts/corpus_csharp.py <tree> --checker <somewhere>/csharp_callgraph

# What each call expects of muundo

| where Roslyn puts the declaration | what muundo should say |
|---|---|
| a file of this tree | `in_tree`, at that declaration |
| metadata — the base class library, a package | `outside` |
| nowhere: the binder could not resolve it | not judged |

The last row is ignorance, not a fact: a tree compiled without its package
references leaves calls unbound, and muundo may know more than Roslyn did.

THE NAME IS PART OF THE KEY, as in the TypeScript and Java harnesses and for
the same reason: `a.B(c.D())` writes two calls on one line. Both sides read the
same token out of the same source line.
"""

import argparse
import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)

DEFAULT_CHECKER = os.environ.get("MUUNDO_CSHARP_CHECKER") or os.path.join(
    os.path.expanduser(os.environ.get("MUUNDO_CORPUS_ROOT", "~/corpus")),
    ".tools", "csgraph", "csharp_callgraph")
HERE_CS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "csharp_callgraph")


def checker_is_current(checker):
    """Refuse a checker built before its source last changed.

    The checker is built by hand (`dotnet build`, above) and lives outside the
    repository, so a build older than `Program.cs` measures with rules the
    source no longer has — the Java processor did exactly that for two weeks.
    Rebuilding is a `dotnet build` and is left to the caller, named here.
    """
    sources = [
        os.path.join(HERE_CS, name)
        for name in ("Program.cs", "CallGraph.csproj")
        if os.path.exists(os.path.join(HERE_CS, name))
    ]
    newest = max(os.path.getmtime(path) for path in sources)
    built = os.path.getmtime(checker) if os.path.exists(checker) else 0
    if built < newest:
        raise RuntimeError(
            f"{checker} is older than scripts/csharp_callgraph: rebuild it with "
            f"(cd scripts/csharp_callgraph && dotnet build -c Release -o {os.path.dirname(checker)})"
        )


def oracle_edges(root, checker):
    """`{(file, line, name): {targets}}` for every call Roslyn bound."""
    checker_is_current(checker)
    done = subprocess.run([checker, root], capture_output=True, text=True, timeout=5400)
    if done.returncode != 0:
        raise RuntimeError(f"the checker failed: {done.stderr[-400:]}")
    sites = {}
    for row in done.stdout.splitlines():
        call = json.loads(row)
        key = (call["file"], call["line"], call["name"])
        sites.setdefault(key, set()).add(target_of(call))
    return sites


def target_of(call):
    """One call's expected answer, placed against the tree.

    A `partial` type's parts are noted in `corpus_rust.PARTS` under the one
    the checker reported, so that an answer naming any of them matches it.
    """
    if call["target"] is None:
        return ("unknown",)
    if not call["targetOwned"]:
        return ("outside",)
    parts = {(path, line) for path, line in call.get("targetParts", [])}
    if len(parts) > 1:
        ir.PARTS[(call["target"], call["targetLine"])] = parts
    return ("in_tree", call["target"], call["targetLine"])


def main():
    """Measure one tree against Roslyn and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument("--checker", default=DEFAULT_CHECKER)
    args = parser.parse_args()

    root = os.path.realpath(args.tree)
    oracle = oracle_edges(root, args.checker)
    said, declarations = ir.muundo_answer(
        os.path.abspath(args.bin), root, args.lsp, by_name=True
    )
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"] + counts["wrong_target"]
    unplaced = counts["honest"] + counts["wrong_class"] + counts["wrong_target"]
    json.dump(
        {
            "call_sites_in_roslyn": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "wrong_target_sample": found["wrong_target"][:6],
            "missing_sample": found["missing"][:4],
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
