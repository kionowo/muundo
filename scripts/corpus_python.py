#!/usr/bin/env python3
"""Are the Python call edges right? The program itself is the oracle.

Python has no compiler to ask, and the reviewed PyCG corpus this repository
also measures is a catalogue of HARD CASES by construction — a fair test of the
limit and an unfair one of ordinary code. This measures ordinary code: a real
project's own test suite is run under `sys.monitoring`, which reports every
call with the object called and the function that started, and what it
recorded is compared with what muundo read from the source.

    scripts/py_runtime_calls.py <tree> <out.json> pytest -q tests
    scripts/corpus_python.py <tree> --calls <out.json>

# Why a run is a fair oracle here, and where it is not

It is the strongest evidence there is for a call that HAPPENED: no inference,
no approximation, the interpreter's own answer. It is silent about branches the
run never took, so it is a lower bound — and the comparison only judges sites
it recorded, never counting muundo's answer at a site the run never reached.

A call into the standard library is not recorded: only files under the tree
are, on both ends, which is the same rule every other harness here uses.
"""

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_protocol as protocol  # noqa: E402  (the path is set just above)
import corpus_rust as ir  # noqa: E402


def oracle_edges(calls_file, tests="tests"):
    """`{(file, line): {targets}}` for every call the source writes and the run
    recorded, and how many sites were set aside, by why.

    Only the `written` calls are judged: a function started by what the line
    called (`str(x)` running `__str__`) or by no call at all (a property, a
    `for` over a generator) is a call no reader of that line can point at,
    the same rule the Rust harness applies to a `?` or a `Deref`.

    A call written in the package that reaches a function of its TEST SUITE is
    a substitution the run made — `monkeypatch.setattr(time, "time", fake)`,
    or a callback a test handed in. The source names `time.time`, and the
    answer it supports is the standard library's; the run cannot judge it.
    """
    with open(calls_file, encoding="utf-8") as handle:
        recorded = json.load(handle)
    aside = {
        kind: len(sites) for kind, sites in recorded.items() if kind not in ("written", "overrides")
    }
    aside["substituted"] = 0
    found = {}
    for site, targets in recorded["written"].items():
        path, line = site.rsplit(":", 1)
        kept = {
            ("outside",) if target == ["outside"] else ("in_tree", target[0], int(target[1]))
            for target in targets
            if target == ["outside"] or in_tests(path, tests) or not in_tests(target[0], tests)
        }
        aside["substituted"] += len(targets) - len(kept)
        if kept:
            found[(path, int(line))] = kept
    return found, aside


def in_tests(path, tests):
    """Is this file part of the test suite?"""
    return path == tests or path.startswith(tests.rstrip("/") + "/")


def below_the_decorators(oracle, root):
    """A decorated function's position, moved from its first decorator to its
    `def`.

    The interpreter starts a function's code at its FIRST DECORATOR — `@click.
    command()` above `def cli():` — and that is the line the run records for
    every call into it. muundo, like `ast`, puts the declaration on the `def`.
    Compared as they were, 902 of click's targets could match no declaration
    at all, whatever the engine answered. The position is normalised, the
    expectation kept, as `corpus_rust.below_the_attributes` does for a
    `#[derive]`. A decorator may run over several lines, so the walk goes to
    the first line that starts the definition.
    """
    lines_of = {}

    def lines(path):
        """The file's lines, read once."""
        if path not in lines_of:
            try:
                with open(os.path.join(root, path), encoding="utf-8", errors="replace") as fh:
                    lines_of[path] = fh.read().split("\n")
            except OSError:
                lines_of[path] = []
        return lines_of[path]

    def moved(target):
        """The target, at its `def` when it stood on a decorator."""
        if target[0] != "in_tree":
            return target
        body = lines(target[1])
        line = target[2]
        if not (0 < line <= len(body) and body[line - 1].lstrip().startswith("@")):
            return target
        while 0 < line <= len(body) and not body[line - 1].lstrip().startswith(
            ("def ", "async def ", "class ")
        ):
            line += 1
        return target if line > len(body) else (target[0], target[1], line)

    return {site: {moved(t) for t in wanted} for site, wanted in oracle.items()}, moved


def as_declared(oracle, overrides, said, moved):
    """Where the run named an override and muundo the method it overrides,
    the expectation names the overridden one.

    `self.convert(…)` written in `ParamType.__call__` runs the `convert` of
    whichever subclass `self` is. The source names `ParamType.convert`, which
    is also what javac records for the same call — so the Java harness would
    accept that answer and this one counted it wrong. Either spelling is the
    call; the expectation is not removed, only spelled as muundo spelled it
    when muundo named one of the two.
    """
    for site_key, by_ran in overrides.items():
        path, line = site_key.rsplit(":", 1)
        site = (path, int(line))
        wanted = oracle.get(site)
        if not wanted:
            continue
        answers = said.get(site) or []
        ran_itself = set(wanted)
        for ran, below in by_ran:
            ran = moved(("in_tree", ran[0], int(ran[1])))
            named = the_one_muundo_named(ran, below, answers, moved)
            # NEVER TWO INTO ONE: where the overridden method ran at this site
            # itself, both ran, and both stay expected. Several overrides of
            # one method are one call the source writes, and fold into it.
            if ran in wanted and named is not None and named not in ran_itself:
                wanted.discard(ran)
                wanted.add(named)
    return oracle


RAN = ("written", "via", "implicit")


def spellings_that_ran(recorded, moved):
    """`{site: {targets}}`: what precision accepts at a site — every in-tree
    function the run started from it, and every declaration one of those
    overrides.

    WIDER THAN THE EXPECTATIONS ON PURPOSE. Coverage judges only the calls
    the line writes, kept off the test suite; an answer is false only if
    nothing it names ran there. monolog's `FirePHPHandler.php:159` writes
    `$this->sendHeader(…)`, the run started the test double's override, and
    `oracle_edges` sets that aside as a substitution — yet muundo naming
    `FirePHPHandler::sendHeader` names what the double overrides. And
    `as_declared` rewrites an expectation to ONE overridden method, the
    first muundo named; an answer naming another, the interface above it,
    is the same call.
    """
    found = {}
    for kind in RAN:
        for site_key, targets in recorded.get(kind, {}).items():
            path, line = site_key.rsplit(":", 1)
            found.setdefault((path, int(line)), set()).update(
                moved(("in_tree", t[0], int(t[1]))) for t in targets if t != ["outside"])
    for site_key, by_ran in recorded.get("overrides", {}).items():
        path, line = site_key.rsplit(":", 1)
        for _, below in by_ran:
            found.setdefault((path, int(line)), set()).update(
                moved(("in_tree", b[0], int(b[1]))) for b in below)
    return found


def the_one_muundo_named(ran, below, answers, moved):
    """The overridden method muundo's answers name, where they do not name
    the override that ran."""
    if any(ir.covers(a, ran) for a in answers):
        return None
    for b in below:
        alt = moved(("in_tree", b[0], int(b[1])))
        if any(ir.covers(a, alt) for a in answers):
            return alt
    return None


def main():
    """Measure one Python tree against its own run and print the result."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--calls", required=True, help="what the run recorded")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument("--tests", default="tests", help="the test suite's directory")
    args = parser.parse_args()

    root = os.path.realpath(args.tree)
    edges, aside = oracle_edges(args.calls, args.tests)
    oracle, moved = below_the_decorators(edges, root)
    aliases = {}
    said, declarations = ir.muundo_answer(
        os.path.abspath(args.bin), root, args.lsp, by_name=False, aliases=aliases
    )
    with open(args.calls, encoding="utf-8") as handle:
        recorded = json.load(handle)
    also = spellings_that_ran(recorded, moved)
    oracle = as_declared(oracle, recorded.get("overrides", {}), said, moved)
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations,
                       aliases=aliases, also=also)

    measurement = protocol.summarize(
        found, unit="file_line_target_set", target_domain="executed_target")
    measurement.update(
        language="python",
        oracle="the run",
        call_sites_in_the_run=len(oracle),
        call_sites_muundo=len(said),
        set_aside=aside,
    )
    json.dump(measurement, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
