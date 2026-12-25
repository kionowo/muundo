#!/usr/bin/env python3
"""Are the call edges right? Measured against a prepared corpus.

The change corpus (`corpus_change.py`) asks git whether the right declarations
were named. Git cannot answer "who calls this", so that half was unmeasured.
This one uses a corpus somebody else prepared and reviewed: the PyCG
micro-benchmark — 112 minimal Python programs in 16 categories, each with the
expected call graph written down and checked by two professional Python
developers. Apache-2.0, like muundo, so it can be measured against without
being vendored.

    git clone --depth 1 https://github.com/vitsalis/PyCG
    scripts/corpus_calls.py PyCG/micro-benchmark/snippets

# What is being measured, and what is NOT

PyCG resolves things muundo deliberately does not — value flow, dynamic
dispatch, decorator rewriting. Scoring muundo against all of it would measure
a promise it never made. What it DOES promise is:

* an edge it calls `in_tree` really is one — measured here as **precision**;
* what it cannot place, it says it cannot place — measured here as **honesty**:
  of the expected edges it did not resolve, how many have an `undetermined`
  edge from the same caller (it saw the call and said so) against how many have
  no trace at all (it did not see the call).

Recall is reported too, and a low recall is not by itself a defect: it is the
size of the gap between a tree-sitter graph and a value-flow analysis, which is
what the specialist adapters on the roadmap exist to close.

# Two normalisations, both stated

* Names. muundo writes `main.py::MyClass::func`, the corpus writes
  `main.MyClass.func`. Module-level code is `main.py::<module>` here and `main`
  there.
* Constructors. A call to a class is written as a call to the class by muundo
  and as a call to its `__init__` by the corpus. They mean the same call.
"""

import argparse
import corpus_protocol as protocol
import json
import os
import subprocess
import sys

MODULE_CALLER = "<module>"


def muundo_report(binary, root):
    """Analyse one case and return its report."""
    done = subprocess.run(
        [binary, "analyze", "--root", root, "--output", "compact"],
        capture_output=True,
        text=True,
    )
    if done.returncode != 0:
        raise RuntimeError(f"analyze exited {done.returncode}: {done.stderr[:300]}")
    return json.loads(done.stdout)["data"]


def to_corpus_name(name):
    """A muundo qualified name in the corpus's spelling.

    `main.py::MyClass::func` -> `main.MyClass.func`; `pkg/mod.py::f` ->
    `pkg.mod.f`; `main.py::<module>` -> `main`.
    """
    if "::" not in name:
        return name
    path, rest = name.split("::", 1)
    # A package's `__init__.py` IS the package: `nested/__init__.py::func` is
    # `nested.func`, not `nested.__init__.func`.
    module = path.removesuffix("/__init__.py").removesuffix(".py").replace("/", ".")
    if rest == MODULE_CALLER:
        return module
    return f"{module}.{rest.replace('::', '.')}"


def expected_edges(case):
    """The corpus's own answer: a set of (caller, callee) pairs.

    A `<builtin>.x` target is DROPPED. It names no node of the tree — `len` is
    the interpreter's — so muundo cannot answer it with an in-tree edge, and
    `outside` is the right answer rather than a miss. Counting the nine of them
    the corpus lists made the Python figure a score against an impossible bar.
    """
    with open(os.path.join(case, "callgraph.json"), encoding="utf-8") as handle:
        graph = json.load(handle)
    return {
        (caller, callee)
        for caller, callees in graph.items()
        for callee in callees
        if not callee.startswith("<") and names_a_node_of(case, callee)
    }


def names_a_node_of(case, callee):
    """Whether a callee's module is a file of the case.

    `ext.function` under `from ext import function` names a module the case
    does not hold — PyCG lists it as a node all the same. muundo cannot
    answer it with an in-tree edge, and `outside` is the right answer rather
    than a miss: the same ground on which `<builtin>` is dropped above.
    """
    head = callee.split(".")[0]
    return (
        os.path.exists(os.path.join(case, head + ".py"))
        or os.path.isdir(os.path.join(case, head))
    )


def bases_of(report):
    """Each class's bases as muundo reported them, in the order written."""
    found = {}
    for d in report.get("dependencies", []):
        if d.get("type") == "extends":
            found.setdefault(d["source"], []).append(d["target"])
    return found


def parents_of(cls, declared, bases):
    """A class's bases as classes of the case, in order; `None` where one is
    not exactly one class of it."""
    parents = []
    for base in bases.get(cls, []):
        leaf = base.rsplit(".", 1)[-1]
        named = [q for q, kind in declared.items()
                 if kind in {"class", "Class"} and q.rsplit("::", 1)[-1] == leaf]
        if len(named) != 1:
            return None
        parents.append(named[0])
    return parents


def c3_merge(orders):
    """Python's merge of the parents' orders; `None` where none is consistent."""
    merged = []
    while any(orders):
        heads = [o[0] for o in orders if o and not any(o[0] in other[1:] for other in orders)]
        if not heads:
            return None
        merged.append(heads[0])
        orders = [[c for c in order if c != heads[0]] for order in orders]
    return merged


def linearised(cls, declared, bases, depth=0):
    """A class's C3 order over the bases muundo reported. `None` where a base
    is not one class of the case: the order is then not known, and neither is
    which `__init__` a construction runs."""
    parents = parents_of(cls, declared, bases) if depth <= 8 else None
    if parents is None:
        return None
    orders = [linearised(parent, declared, bases, depth + 1) for parent in parents]
    if any(order is None for order in orders):
        return None
    merged = c3_merge(orders + [list(parents)])
    return None if merged is None else [cls] + merged


def constructor_of(cls, declared, bases):
    """The `__init__` a construction of `cls` runs: its own, or else the
    first in its order."""
    if f"{cls}::__init__" in declared:
        return f"{cls}::__init__"
    for owner in linearised(cls, declared, bases) or []:
        if f"{owner}::__init__" in declared:
            return f"{owner}::__init__"
    return None


def muundo_edges(report):
    """What muundo resolved, and where it saw a call and could not place it.

    Returns (resolved, unplaced_callers): resolved as (caller, callee) pairs in
    the corpus's spelling, and the callers that have at least one edge muundo
    could not resolve.
    """
    resolved, unplaced = set(), set()
    declared = {e["qualified_name"]: e.get("type") for e in report["entities"]}
    for edge in report["call_edges"]:
        caller = to_corpus_name(edge["caller"])
        if edge.get("resolution") != "in_tree":
            unplaced.add(caller)
            continue
        callee = edge["callee"]
        if declared.get(callee) in {"class", "Class"}:
            # A CALL TO A CLASS IS A CALL TO ITS CONSTRUCTOR — when it has one.
            # The corpus's nodes are functions, so a class with no `__init__`
            # anywhere in its order produces no edge there, and emitting one
            # would be this script inventing an answer rather than muundo
            # giving a wrong one. 29 of the 59 disagreements in the first run
            # were exactly that.
            constructor = constructor_of(callee, declared, bases_of(report))
            if constructor:
                resolved.add((caller, to_corpus_name(constructor)))
            continue
        resolved.add((caller, to_corpus_name(callee)))
    return resolved, unplaced


def measure_case(binary, case):
    """One case: what the corpus expects against what muundo answered."""
    report = muundo_report(binary, case)
    expected = expected_edges(case)
    resolved, unplaced = muundo_edges(report)
    # An expected edge the corpus lists for a caller muundo never saw at all is
    # a blind miss; one whose caller has an unplaced edge is a declared miss.
    missed = expected - resolved
    declared = {edge for edge in missed if edge[0] in unplaced}
    return {
        "case": os.path.relpath(case),
        "unit": "caller_callee_pair",
        "site_identity": "not_observed",
        "expected": len(expected),
        "resolved": len(resolved),
        "correct": len(expected & resolved),
        "wrong": sorted(resolved - expected)[:4],
        "wrong_count": len(resolved - expected),
        "missed_declared": len(declared),
        "missed_blind": len(missed - declared),
    }


def cases_under(root):
    """Every case directory: one that holds a `callgraph.json`."""
    found = []
    for base, _, files in os.walk(root):
        if "callgraph.json" in files:
            found.append(base)
    return sorted(found)


def totals_of(results):
    """The three rates this corpus can support."""
    fields = ("expected", "resolved", "correct", "wrong_count", "missed_declared", "missed_blind")
    totals = {name: sum(r[name] for r in results) for name in fields}
    totals["unit"] = "caller_callee_pair"
    totals["site_identity"] = "not_observed"
    totals["cases"] = len(results)
    totals["precision"] = round(totals["correct"] / (totals["resolved"] or 1), 4)
    totals["recall"] = round(totals["correct"] / (totals["expected"] or 1), 4)
    missed = totals["missed_declared"] + totals["missed_blind"]
    totals["honesty"] = round(totals["missed_declared"] / (missed or 1), 4)
    return totals


def by_category(results):
    """The same three rates, per corpus category."""
    grouped = {}
    for result in results:
        category = result["case"].split(os.sep)[-2]
        grouped.setdefault(category, []).append(result)
    return {name: totals_of(rows) for name, rows in sorted(grouped.items())}


def main():
    """Measure one corpus tree and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("corpus", help="a directory of cases, each with callgraph.json")
    parser.add_argument("--bin", default="./target/release/muundo")
    args = parser.parse_args()

    binary = os.path.abspath(args.bin)
    results = []
    for case in cases_under(args.corpus):
        try:
            results.append(measure_case(binary, case))
        except Exception as error:
            results.append({"case": os.path.relpath(case), "error": str(error)[:200]})
    measured = [r for r in results if "error" not in r]
    totals = totals_of(measured)
    # A CLOSED WORLD IS ALREADY STRICT: every pair muundo resolved is judged
    # against the reviewed graph, extra ones included, so its answers are the
    # pairs and v3 changes nothing here.
    measurement = protocol.finish({
        "in_tree_correct": totals["correct"],
        "in_tree_expected": totals["expected"],
        "in_tree_missed": totals["missed_declared"] + totals["missed_blind"],
        "false_in_tree": totals["wrong_count"],
        "answers_confirmed": totals["correct"],
        "answers_unconfirmed": totals["wrong_count"],
    })
    measurement.update(unit="caller_callee_pair", target_domain="reviewed_function_pair",
                       precision_scope="closed_world_expected_graph",
                       missed_blind=totals["missed_blind"],
                       missed_declared=totals["missed_declared"])
    measurement = protocol.build_scope(measurement, len(measured), len(results) - len(measured))
    json.dump(
        {
            "measurement": measurement,
            "totals": totals,
            "categories": by_category(measured),
            "cases": results,
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
