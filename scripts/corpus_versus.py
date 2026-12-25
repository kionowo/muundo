#!/usr/bin/env python3
"""The same probe laws, asked of another tool.

`corpus_probe.py` twists a tree — a call site renamed to a name that exists once
in the universe, then declared in a place chosen in advance — and reads muundo's
answer. The twist is not muundo's: any tool that answers "who calls this" can be
asked the same question about the same tree, and the law is absolute either way.

This runs the twisted tree past **graft** (`graft build`, then `graft callers`
on each fresh name), so the two can be compared on identical work rather than on
their authors' descriptions.

**What a comparison like this is worth.** The two tools are not aimed at the
same thing — graft retrieves context for an agent, muundo produces a graph you
can verify — so this measures the overlap and not either one's worth. It does
say, exactly, which of them sees a declaration that is provably there.

    scripts/corpus_versus.py <tree> --lang c
"""

import argparse
import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_probe as probe  # noqa: E402  (the path is set just above)


def graft_build(tree):
    """Index a tree with graft; `False` when it will not build."""
    done = subprocess.run(
        ["graft", "build", "."], cwd=tree, capture_output=True, text=True, timeout=1800
    )
    return done.returncode == 0


def graft_sees(tree, name):
    """Does graft report a caller for this symbol?"""
    done = subprocess.run(
        ["graft", "callers", name], cwd=tree, capture_output=True, text=True, timeout=120
    )
    return "calls ←" in done.stdout


def verdict_for(probe_kind, seen):
    """The same law, read off graft's answer."""
    if probe_kind in ("same_file", "other_file", "member"):
        return "held" if seen else "broke"
    return "broke" if seen else "held"


def main():
    """Twist one tree and ask graft the laws muundo is asked."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--lang", required=True, choices=sorted(probe.LANGUAGES))
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--work", default=None)
    parser.add_argument("--limit", type=int, default=30)
    parser.add_argument("--kind", default="bare", choices=("bare", "member"))
    args = parser.parse_args()

    source = os.path.abspath(args.tree)
    work = os.path.abspath(args.work or f"{source}-versus")
    run_probe = probe.measure_members if args.kind == "member" else probe.measure
    mine = run_probe(os.path.abspath(args.bin), source, work, args.lang, args.limit)

    if not graft_build(work):
        raise SystemExit("graft could not index the twisted tree")
    # ONLY the probes that were planted. A rewrite that did not apply leaves a
    # fresh name in no tree at all, and asking about one of those scored graft
    # against declarations nobody wrote — 10 of click's 30 "failures".
    theirs = {}
    for planted in mine["applied_names"]:
        answer = verdict_for(planted["probe"], graft_sees(work, planted["fresh"]))
        theirs.setdefault(planted["probe"], {}).setdefault(answer, 0)
        theirs[planted["probe"]][answer] += 1

    json.dump({"language": args.lang, "muundo": mine, "graft": theirs}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
