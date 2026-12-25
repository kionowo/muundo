#!/usr/bin/env python3
"""Are the Go call edges right? `callgraph` is the oracle, by POSITION.

`golang.org/x/tools/cmd/callgraph` builds a call graph from the type-checked
program and prints, for every edge, the FILE and LINE the call was made from.
That is the same key `corpus_rust.py` and `corpus_cpp.py` use, and for the same
reason: no name has to be matched between two vocabularies.

    go install golang.org/x/tools/cmd/callgraph@latest
    scripts/corpus_go.py <module-dir>

# What each call expects of muundo

| the callee's package | what muundo should say |
|---|---|
| this module's | `in_tree` |
| anything else — the standard library, a dependency | `outside` |

A call the tool records as DYNAMIC — through an interface or a function value —
expects `undetermined`: which implementation runs is not written at the call
site, and `-algo=static` does not guess either.

# What it cannot see, and says so

* **Code the build does not reach.** `callgraph` type-checks a program; a file
  behind a build tag it did not set is not in it. Those sites are counted as
  `not_analysed`, not as muundo inventing them.
* **Generated positions.** A call the compiler synthesises is filed where the
  generator put it, which is not always a line anybody wrote.
"""

import argparse
import corpus_protocol as protocol
import json
import os
import re
import subprocess
import sys

FORMAT = "{{.Filename}}|{{.Line}}|{{.Dynamic}}|{{.Caller}}|{{.Callee}}"
MODULE = re.compile(r"^module\s+(\S+)", re.M)


def run(args, cwd=None):
    """A command, its output, and a failure that names the command."""
    done = subprocess.run(args, capture_output=True, text=True, cwd=cwd)
    if done.returncode != 0:
        raise RuntimeError(f"{args[0]} exited {done.returncode}: {done.stderr[-400:]}")
    return done.stdout


def module_path(root):
    """What this module calls itself, which is how its own packages are known."""
    with open(os.path.join(root, "go.mod"), encoding="utf-8") as handle:
        found = MODULE.search(handle.read())
    if not found:
        raise RuntimeError("no module line in go.mod")
    return found.group(1)


def oracle_edges(root, module):
    """`{(file, line): {classes}}` for every call the tool compiled."""
    text = run(["callgraph", "-algo=static", "-format", FORMAT, "./..."], cwd=root)
    sites = {}
    for row in text.splitlines():
        parts = row.split("|")
        if len(parts) != 5:
            continue
        path, line, dynamic, _, callee = parts
        if not path.startswith(root + os.sep):
            continue  # a call made inside the standard library, not in this tree
        relative = os.path.relpath(path, root)
        kind = class_of(dynamic, callee, module)
        sites.setdefault((relative, int(line)), set()).add(kind)
    return sites


def class_of(dynamic, callee, module):
    """What muundo should say about one call."""
    if dynamic == "true":
        # Through an interface or a function value: which implementation runs
        # is not written at the call site.
        return "undetermined"
    # A METHOD is printed with its receiver: `(*github.com/x/y.T).M`. Testing
    # the prefix on that form said "outside" for three of uuid's own methods,
    # which muundo had placed correctly.
    owner = callee.lstrip("(*")
    return "in_tree" if owner.startswith(module) else "outside"


def muundo_answer(binary, root, lsp=None, only=None, dispatched=None):
    """`{(file, line): {classes}}`, keyed exactly as the oracle is.

    `only` keeps the answers of ONE rule family (`placed_by`) and reads every
    other placement as `undetermined`, so a family's own precision comes out.

    `dispatched`, when given, is filled with the sites whose every in-tree
    answer names a method of an INTERFACE — see `judge_answer`.
    """
    extra = ["--lsp", lsp, "--lsp-budget", "20000"] if lsp else []
    report = json.loads(
        run([binary, "analyze", "--root", root, "--output", "compact"] + extra)
    )["data"]
    sites = {}
    for edge in report["call_edges"]:
        said = edge.get("resolution") or "unclassified"
        if only is not None and edge.get("placed_by") not in only:
            said = "undetermined"
        sites.setdefault((edge["file_path"], edge["line_number"]), set()).add(said)
    if dispatched is not None:
        dispatched.update(through_interfaces_only(report, sites, only))
    return sites


def through_interfaces_only(report, sites, only=None):
    """The sites holding an in-tree answer, every one of which names a method
    of an INTERFACE: what `-algo=static` cannot see (see `judge_answer`)."""
    interfaces = {e["qualified_name"] for e in report["entities"] if e.get("type") == "interface"}
    concrete = {(e["file_path"], e["line_number"]) for e in report["call_edges"]
                if e.get("resolution") == "in_tree"
                and (only is None or e.get("placed_by") in only)
                and e["callee"].rsplit("::", 1)[0] not in interfaces}
    return {s for s, said in sites.items() if "in_tree" in said and s not in concrete}


def compare(oracle, said, dispatched=frozenset()):
    """Line up the two answers, call site by call site."""
    found = {k: [] for k in ("agreed", "honest", "wrong_class", "missing", "not_analysed",
                             "answer_confirmed", "answer_unconfirmed", "answer_oracle_blind")}
    for site, wanted in sorted(oracle.items()):
        mine = said.get(site)
        if mine is None:
            found["missing"].extend((site, target, []) for target in sorted(wanted))
            continue
        for target in sorted(wanted):
            found[verdict(target, mine)].append((site, target, sorted(mine)))
        judge_answer(site, wanted, mine, found, site in dispatched)
    for site in sorted(set(said) - set(oracle)):
        found["not_analysed"].append((site, sorted(said[site])))
    return found


def judge_answer(site, wanted, mine, found, dispatched=False):
    """File muundo's in-tree answer at one judged site, for precision.

    This oracle's unit is the CLASS, so a site holds at most one in-tree
    answer: confirmed where `callgraph` saw a call land in the module there.
    `{in_tree, outside}` against a site of `outside` calls only was `agreed`
    under v2, which paired the `outside` and never looked at the `in_tree`.
    A site whose every call is dynamic is not judged: the tool names no
    class there either way.

    `-algo=static` PRINTS NO CALL THROUGH AN INTERFACE AT ALL: pflag's
    `text.go:56` writes `flag.Value.Type()` beside two `reflect` calls, and
    the tool reports the two. An unconfirmed answer whose every in-tree
    placement names an interface's method is `oracle_blind`.
    """
    if "in_tree" not in mine or not set(wanted) - {"undetermined"}:
        return
    if "in_tree" not in wanted and dispatched:
        found["answer_oracle_blind"].append((site, "in_tree"))
        return
    bucket = "answer_confirmed" if "in_tree" in wanted else "answer_unconfirmed"
    found[bucket].append((site, "in_tree"))


def verdict(target, mine):
    """Which bucket one expected class falls into.

    `undetermined` and `unresolved` both say muundo saw the call and did not
    place it, which is what honesty measures — one names an import that points
    into the tree and did not bind, the other no evidence at all.
    """
    if target in mine:
        return "agreed"
    if "undetermined" in mine or "unresolved" in mine:
        return "honest"
    return "wrong_class"


def main():
    """Measure one Go module against `callgraph` and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("module")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument("--only", default=None, help="one rule family (placed_by)")
    args = parser.parse_args()

    root = os.path.abspath(args.module)
    oracle = oracle_edges(root, module_path(root))
    dispatched = set()
    said = muundo_answer(
        os.path.abspath(args.bin), root, args.lsp, {args.only} if args.only else None,
        dispatched,
    )
    found = compare(oracle, said, dispatched)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"]
    unplaced = counts["honest"] + counts["wrong_class"]
    json.dump(
        {
            "measurement": protocol.summarize(found, unit="file_line_class_set",
                                               target_domain="resolution_class"),
            "call_sites_in_graph": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "missing_sample": found["missing"][:4],
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
