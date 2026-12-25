#!/usr/bin/env python3
"""What is each RULE worth, in one language, against its own compiler?

Every call edge carries `placed_by`: the family of rule that placed it. This
keeps one family's answers, reads every other placement as `undetermined`, and
runs the language's own comparison — so each family's precision comes out on
the same oracle as everything else.

    scripts/corpus_rules.py <language> <corpus> [--bin PATH]

The oracle is built ONCE and muundo runs ONCE; only the comparison is repeated,
twelve times. Building the oracle per family costs nine minutes a pass on fmt.

Precision counts ALL of a family's answers, `in_tree` and `outside` together,
because some families only ever give one of the two — and a precision computed
over the wrong population is the mistake this whole instrument exists to make
visible. `nothing_declares_it` only ever says `outside`, so against an oracle
that records only in-tree calls it can read 0.000 while being right everywhere
it was asked a question it answers.
"""

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)
import corpus_score as score  # noqa: E402

FAMILIES = [
    "callers_file",
    "local_scope",
    "import",
    "package",
    "self_receiver",
    "inheritance",
    "written_type",
    "return_type",
    "visible_unique",
    "unique_name",
    "bare_name",
    "nothing_declares_it",
]


# An oracle target NO FAMILY CAN CLAIM. Where the compiler itself says it does
# not know — an indirect call through a register — muundo's `undetermined`
# matches it whatever rule was or was not applied, so every family scored the
# same trivial agreements and families that answer nothing read 8 · 1.000.
NOBODY_S = ("undetermined", "unresolved", "unclassified", "unknown")


def tally(oracle, said, source, declarations):
    """One family's answers, judged: right, wrong."""
    found = ir.compare(oracle, said, source, declarations)
    claimable = lambda rows: [r for r in rows if score.where(r) not in NOBODY_S]  # noqa: E731
    right = len(claimable(found["agreed"]))
    wrong = len(claimable(found["wrong_target"])) + len(claimable(found["wrong_class"]))
    in_tree = len([r for r in found["agreed"] if score.where(r) == "in_tree"])
    return right, wrong, in_tree


def main():
    """Measure every rule family of one language and print them as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language")
    parser.add_argument("corpus")
    parser.add_argument("--bin", default="./target/release/muundo")
    args = parser.parse_args()

    root = os.path.realpath(args.corpus)
    if args.language in score.OWN_TALLY:
        raise SystemExit(
            f"{args.language} compares by CLASS through its own harness; "
            f"use `scripts/corpus_{args.language}.py --only <family>`"
        )
    oracle, by_name = score.oracle_of(args.language, root, None)
    report = ir.muundo_report(os.path.abspath(args.bin), root)
    source = ir.read_sources(root, oracle)
    rows = []
    for family in FAMILIES:
        said, declarations = ir.muundo_answer(
            args.bin, root, by_name=by_name, only={family}, report=report
        )
        right, wrong, in_tree = tally(oracle, said, source, declarations)
        if right + wrong == 0:
            continue
        rows.append({
            "rule": family,
            "answers": right + wrong,
            "right": right,
            "wrong": wrong,
            "in_tree": in_tree,
            "precision": round(right / (right + wrong), 4),
        })
    json.dump({"language": args.language, "corpus": os.path.basename(root),
               "rules": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
