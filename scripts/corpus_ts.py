#!/usr/bin/env python3
"""Are the TypeScript and JavaScript call edges right? The compiler is the oracle.

`scripts/ts_callgraph.js` asks the TypeScript type checker, for every call in a
tree, which declaration it resolves to and where that declaration is written.
That answers for `.ts`, `.tsx`, `.js` and `.jsx` at once, and by FILE AND LINE —
the same key the Rust, C++ and Go harnesses use, so no name is matched between
two vocabularies.

    (mkdir -p ~/corpus/.tools/tsc && cd ~/corpus/.tools/tsc && npm install typescript@5)
    NODE_PATH=~/corpus/.tools/tsc/node_modules scripts/corpus_ts.py <tree>

# What each call expects of muundo

| where the checker puts the declaration | what muundo should say |
|---|---|
| inside this tree | `in_tree`, at that declaration |
| outside it — a `lib.*.d.ts`, a dependency | `outside` |
| nowhere: the checker has no answer | `undetermined` |

`undetermined` and `unresolved` both count as muundo saying it could not place
the call, which is what honesty measures.
"""

import argparse
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)


def oracle_edges(root, script):
    """`{(file, line, name): {targets}}` for every call the checker resolved.

    THE NAME IS PART OF THE KEY, which it is in no other harness here. The
    others read debug info, which offers no name; this one reads the source
    through the compiler's own checker, and JavaScript writes several calls on
    one line more than any other language — `await ky(url).text()` is two.
    Keyed by line alone, the checker's answer about `.text` was paired with
    muundo's answer about `ky`, and both being right came out as two errors.

    It is not a name matched between two vocabularies: both sides read the
    same token out of the same source line.
    """
    done = subprocess.run(
        ["node", script, root], capture_output=True, text=True, timeout=1800
    )
    if done.returncode != 0:
        raise RuntimeError(f"the checker failed: {done.stderr[-400:]}")
    sites = {}
    for row in done.stdout.splitlines():
        call = json.loads(row)
        key = (call["file"], call["line"], call["name"])
        sites.setdefault(key, set()).add(target_of(call, root))
    return sites



def target_of(call, root):
    """One call's expected answer, placed against the tree."""
    if call["target"] is None:
        # The checker has NO ANSWER, which is ignorance and not a fact: muundo
        # may legitimately know more, from an import the checker did not follow.
        return ("unknown",)
    # OWNED, not merely contained. `node_modules` sits inside the root and is
    # not part of the tree muundo reads; so do `dist`, `build` and `target`.
    # The checker walks into all of them.
    if not call.get("targetOwned"):
        return ("outside",)
    # AN AMBIENT MODULE IS A PACKAGE'S TYPES, written by the tree: `declare
    # module "png-chunks-extract" { … }` in a `.d.ts` holds no code, and what
    # a call through it runs is the package's.
    if in_an_ambient_module(call["target"], call["targetLine"]):
        return ("outside",)
    return ("in_tree", os.path.relpath(call["target"], root), call["targetLine"])


AMBIENT_MODULES = {}


def in_an_ambient_module(path, line):
    """Is this line of a `.d.ts` file inside a `declare module "…" { }`?"""
    if not path.endswith(".d.ts"):
        return False
    if path not in AMBIENT_MODULES:
        AMBIENT_MODULES[path] = ambient_module_lines(path)
    return any(first <= line <= last for first, last in AMBIENT_MODULES[path])


def ambient_module_lines(path):
    """The line spans of the `declare module "…" { … }` blocks of a file."""
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            lines = fh.read().split("\n")
    except OSError:
        return []
    spans, start, depth = [], None, 0
    for number, text in enumerate(lines, 1):
        if start is None and re.match(r"\s*declare\s+module\s+['\"]", text):
            start, depth = number, 0
        if start is not None:
            depth += text.count("{") - text.count("}")
            if depth <= 0 and "{" in "".join(lines[start - 1:number]):
                spans.append((start, number))
                start = None
    return spans


def main():
    """Measure one tree against the TypeScript checker and print it as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument(
        "--checker",
        default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "ts_callgraph.js"),
    )
    args = parser.parse_args()

    root = os.path.abspath(args.tree)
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
            "call_sites_in_checker": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "wrong_target_sample": found["wrong_target"][:8],
            "missing_sample": found["missing"][:4],
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
