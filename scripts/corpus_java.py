#!/usr/bin/env python3
"""Are the Java call edges right? javac is the oracle.

`scripts/java_callgraph/CallGraph.java` is an annotation processor: it runs
inside javac, asks the compiler's own resolver what each call reaches, and
prints where that declaration is WRITTEN. File and line — the same key the
Rust, C++, Go and TypeScript harnesses use, so no name is matched between two
vocabularies.

    javac -d scripts/java_callgraph scripts/java_callgraph/CallGraph.java
    scripts/corpus_java.py <tree>

# What each call expects of muundo

| where javac puts the declaration | what muundo should say |
|---|---|
| a file of this tree | `in_tree`, at that declaration |
| anywhere else — a jar, the JDK | `outside` |
| nowhere: the compiler could not resolve it | not judged |

The last row is ignorance, not a fact: a tree compiled without its
dependencies leaves calls unresolved, and muundo may know more than javac did.

THE NAME IS PART OF THE KEY, as in the TypeScript harness and for the same
reason: `a.b(c.d())` writes two calls on one line, and a key of file and line
alone pairs the oracle's answer about one with muundo's answer about the other.
It is not a name matched between vocabularies — both sides read the same token
out of the same source line.
"""

import argparse
import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)

HERE = os.path.dirname(os.path.abspath(__file__))
PROCESSOR = os.path.join(HERE, "java_callgraph")


def java_sources(root):
    """Every `.java` file under a tree, skipping what javac cannot compile.

    `module-info.java` names a module the rest of the tree is not compiled as,
    and `package-info.java` holds annotations and no code.
    """
    found = []
    for directory, subdirs, files in os.walk(root):
        subdirs[:] = [d for d in subdirs if not d.startswith(".") and d != "target"]
        for name in files:
            if name.endswith(".java") and name not in ("module-info.java",):
                found.append(os.path.join(directory, name))
    return found


def processor_is_current():
    """Compile the processor when its class is missing or older than its source.

    The classes are not committed (`.gitignore`), so each machine builds its
    own, and a build made before the source last changed measures with the old
    rules without a word. On 2026-10-09 a class from September 23 still
    counted javac's pick for an argument whose type did not compile — 211
    calls and 60 wrong answers on gson that the current source refuses.
    """
    source = os.path.join(PROCESSOR, "CallGraph.java")
    compiled = os.path.join(PROCESSOR, "CallGraph.class")
    if os.path.exists(compiled) and os.path.getmtime(compiled) >= os.path.getmtime(source):
        return
    subprocess.run(["javac", "-d", PROCESSOR, source], check=True, capture_output=True, text=True)


def oracle_edges(root, classpath, out_file):
    """`{(file, line, name): {targets}}` for every call javac resolved."""
    processor_is_current()
    sources = java_sources(root)
    if not sources:
        raise RuntimeError(f"no .java under {root}")
    if os.path.exists(out_file):
        os.remove(out_file)
    listing = out_file + ".sources"
    with open(listing, "w", encoding="utf-8") as handle:
        handle.write("\n".join(sources))
    command = [
        "javac", "-proc:only", "-processor", "CallGraph",
        "-cp", PROCESSOR + (os.pathsep + classpath if classpath else ""),
        f"-Acallgraph.out={out_file}", "-nowarn", f"@{listing}",
    ]
    # javac REPORTS ERRORS AND KEEPS GOING. A tree compiled without its
    # dependencies still resolves everything it has the source of, and what it
    # could not resolve arrives here as `target: null` — which this harness
    # does not judge. Refusing on the exit code would measure nothing.
    subprocess.run(command, capture_output=True, text=True, timeout=3600)
    if not os.path.exists(out_file):
        raise RuntimeError("the processor wrote nothing: javac did not run it")
    owned = {os.path.realpath(path) for path in sources}
    sites = {}
    with open(out_file, encoding="utf-8") as handle:
        for row in handle:
            call = json.loads(row)
            key = (os.path.relpath(os.path.realpath(call["file"]), root),
                   call["line"], call["name"])
            sites.setdefault(key, set()).add(target_of(call, root, owned))
    return sites


def target_of(call, root, owned):
    """One call's expected answer, placed against the tree."""
    if call["target"] is None:
        return ("unknown",)
    target = os.path.realpath(call["target"])
    if target not in owned:
        return ("outside",)
    return ("in_tree", os.path.relpath(target, root), call["targetLine"])


def main():
    """Measure one tree against javac and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument("--classpath", default=None, help="jars the tree needs")
    parser.add_argument("--work", default=None, help="where to put the call listing")
    args = parser.parse_args()

    root = os.path.realpath(args.tree)
    work = args.work or os.path.join(root, ".muundo-java-calls.jsonl")
    oracle = oracle_edges(root, args.classpath, work)
    said, declarations = ir.muundo_answer(
        os.path.abspath(args.bin), root, args.lsp, by_name=True
    )
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"] + counts["wrong_target"]
    unplaced = counts["honest"] + counts["wrong_class"] + counts["wrong_target"]
    json.dump(
        {
            "call_sites_in_javac": len(oracle),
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
