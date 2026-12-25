#!/usr/bin/env python3
"""What share of a tree's calls carry an ANSWER — the number a reader sees.

Every other instrument here asks: of the calls whose target the compiler says
is in this tree, how many does muundo name? That is the right question for the
resolver and the wrong one for a person looking at a graph. They see every edge
the report has, and an edge muundo said nothing about looks exactly like one it
got wrong.

    scripts/corpus_answered.py <tree> [<muundo>]

  in_tree        the call reaches a declaration in this tree, named
  outside        it reaches something else, and muundo says so
  undetermined   no answer: the shape was seen and not decided
  unresolved     a name was built and nothing carries it

`answered` is `(in_tree + outside) / all`. It is not a quality score — an
`outside` answer can be wrong — but it is what fills or empties a picture of a
codebase, and it is the only number that counts the whole report.
"""

import json
import os
import subprocess
import sys
from collections import Counter

ANSWERED = ("in_tree", "outside")


def report_of(binary, root):
    """muundo's own answer for this tree."""
    done = subprocess.run(
        [os.path.abspath(binary), "analyze", "--root", root, "--output", "compact"],
        capture_output=True,
        text=True,
    )
    if done.returncode != 0:
        raise SystemExit(f"muundo failed on {root}: {done.stderr[-300:]}")
    return json.loads(done.stdout)["data"]


def tally(report):
    """The four resolutions, and the share that is an answer."""
    counted = Counter(edge.get("resolution") or "unclassified" for edge in report["call_edges"])
    total = sum(counted.values())
    answered = sum(counted[kind] for kind in ANSWERED)
    return {
        "calls": total,
        **{kind: counted[kind] for kind in sorted(counted)},
        "answered": round(answered / total, 4) if total else None,
    }


def main():
    """Print one tree's answered share, as JSON."""
    root = os.path.realpath(sys.argv[1])
    binary = sys.argv[2] if len(sys.argv) > 2 else "./target/release/muundo"
    found = tally(report_of(binary, root))
    found["tree"] = os.path.basename(root)
    print(json.dumps(found))


if __name__ == "__main__":
    main()
