#!/usr/bin/env python3
"""Are the PHP call edges right? The program itself is the oracle.

PHP has no compiler that names what a call reaches, so a project's own test
suite is run under Xdebug's function trace (`php_runtime_calls.py`), and what
it recorded is compared with what muundo read from the source — by the rules
`corpus_python.py` applies to a Python run, which this reuses:

    scripts/php_runtime_calls.py <tree> <out.json> vendor/bin/phpunit
    scripts/corpus_php.py <tree> --calls <out.json> --tests tests

A run is the interpreter's own answer for the calls that happened, and silent
about the branches it never took: only the sites it recorded are judged.
`vendor/` is what Composer installed, outside the tree on both sides.

**What the trace cannot see by construction.** Xdebug traces a FUNCTION
STARTING. `new X` on a class that, with every ancestor, declares no
constructor starts none, so a line like monolog's `new TestFoo` beside an
`fopen(…)` holds the `fopen` and nothing for `TestFoo`. muundo naming the
class there is counted `oracle_blind`: neither confirmed nor against it.
"""

import argparse
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_protocol as protocol  # noqa: E402  (the path is set just above)
import corpus_python as by_its_run  # noqa: E402
import corpus_rust as ir  # noqa: E402

# `use SomeTrait;` in a class body: a trait may bring a constructor in, and
# the report says nothing of which, so such a class is never called silent.
TRAIT_USE = re.compile(r"^\s*use\s+[\\\w]", re.M)


def silent_classes(report):
    """The spans `(file, start, end)` of the classes whose `new` runs no PHP
    function at all: neither they nor any ancestor declares `__construct`,
    every ancestor is a class of the tree, and none uses a trait.

    A parent outside the tree is never assumed silent: `RandomSourceException
    extends \\RuntimeException` runs PHP's own constructor, which the trace does
    record, as an `outside` start.
    """
    names = {e["qualified_name"] for e in report["entities"]}
    classes = {e["qualified_name"]: e for e in report["entities"] if e.get("type") == "class"}
    by_short = {}
    for name in classes:
        by_short.setdefault(name.rsplit("::", 1)[-1], []).append(name)
    parent = {d["source"]: d["target"] for d in report.get("dependencies", [])
              if d.get("type") == "extends"}

    def silent(name, depth=0):
        """Does constructing this class start no function?"""
        entity = classes.get(name)
        if entity is None or depth > 16 or f"{name}::__construct" in names:
            return False
        body = entity.get("source_snippet", "").split("\n", 1)[-1]
        if TRAIT_USE.search(body):
            return False
        if name not in parent:
            return True
        found = by_short.get(re.split(r"[.\\]", parent[name])[-1], [])
        return len(found) == 1 and silent(found[0], depth + 1)

    return {(e["file_path"], e["line_number"], e.get("end_line") or e["line_number"])
            for name, e in classes.items() if silent(name)}


def blind_to(report):
    """`blind(site, spellings)` for `corpus_rust.compare`: is this answer a
    class whose construction the trace cannot see?"""
    silent = silent_classes(report)
    return lambda site, spellings: any(tuple(s[1:4]) in silent for s in spellings)


def main():
    """Measure one PHP tree against its own run and print the result."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--calls", required=True, help="what the run recorded")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--tests", default="tests", help="the test suite's directory")
    args = parser.parse_args()

    root = os.path.realpath(args.tree)
    oracle, aside = by_its_run.oracle_edges(args.calls, args.tests)
    report = ir.muundo_report(os.path.abspath(args.bin), root)
    aliases = {}
    said, declarations = ir.muundo_answer(os.path.abspath(args.bin), root, by_name=False,
                                          report=report, aliases=aliases)
    with open(args.calls, encoding="utf-8") as handle:
        recorded = json.load(handle)
    also = by_its_run.spellings_that_ran(recorded, lambda t: t)
    oracle = by_its_run.as_declared(oracle, recorded.get("overrides", {}), said, lambda t: t)
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations,
                       aliases=aliases, blind=blind_to(report), also=also)

    measurement = protocol.summarize(
        found, unit="file_line_target_set", target_domain="executed_target")
    aside.pop("set_aside", None)
    aside.update(recorded.get("set_aside", {}))
    measurement.update(
        language="php",
        oracle="the run",
        call_sites_in_the_run=len(oracle),
        call_sites_muundo=len(said),
        set_aside=aside,
    )
    json.dump(measurement, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
