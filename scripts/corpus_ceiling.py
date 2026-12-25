#!/usr/bin/env python3
"""How many misses could muundo still answer, and how many could it never?

`corpus_score.py` says a language names 90.9 % of the calls that land in its own
tree. It does not say whether the remaining 9 % are work or a wall. This asks one
question of each miss: **does muundo declare anything at the position the oracle
names?**

    scripts/corpus_ceiling.py <language> <corpus> [--bin <muundo>]

Where it declares nothing, there is nothing muundo could have answered. That is
not a resolution failure; it is a call whose target is not in muundo's
vocabulary. The commonest one, by far:

    new Promise((resolve) => { … resolve(value) … })
    const DebugFooter = ({ onChange }: { onChange: () => void }) => { … onChange() … }

`resolve` and `onChange` are PARAMETERS. The TypeScript compiler resolves the
call to the parameter's own declaration, and muundo's model has entities for
declarations — functions, classes, members — not for a parameter holding a
callback. A report cannot name what it does not carry.

So the output is two numbers and a ceiling: the coverage muundo would reach if
every remaining miss it *can* name were named. Everything between that ceiling and
100 % is a model question, not a resolution one, and answering it means deciding
that a parameter is a declaration — which is a different product.
"""
import argparse
import collections
import os
import sys

sys.path.insert(0, "scripts")


def declaration_starts(report):
    """Every line a declaration starts on, per file."""
    starts = collections.defaultdict(set)
    for entity in report["entities"]:
        starts[entity["file_path"]].add(entity["line_number"])
    return starts


def measured(language, root, binary):
    """The published row for this corpus, and its comparison buckets.

    The same call `corpus_score.py` makes, so the ceiling is computed against the
    figure that is published and not a second derivation of it.
    """
    import corpus_score as score

    row, audit = score.by_position(language, root, binary)
    found = audit["comparison"]
    return row, found["honest"] + found["partial"] + found["missing"]


def in_tree_targets(answer):
    """The targets of one oracle expectation that land inside the tree."""
    from corpus_protocol import targets

    return [t for t in targets(answer) if t and t[0] == "in_tree"]


def split(rows, starts):
    """Each miss under `reachable` or `outside_the_model`, counted by name."""
    tally = {"reachable": collections.Counter(), "outside_the_model": collections.Counter()}
    for site, answer, *_ in rows:
        wanted = site[2] if len(site) > 2 else "?"
        for target in in_tree_targets(answer):
            line = target[2] if len(target) > 2 else None
            where = "reachable" if line in starts.get(target[1], ()) else "outside_the_model"
            tally[where][wanted] += 1
    return tally


def ceiling(named, wrong, tally):
    """The coverage muundo would reach with every reachable miss named."""
    reachable = sum(tally["reachable"].values())
    impossible = sum(tally["outside_the_model"].values())
    total = named + wrong + reachable + impossible
    if total == 0:
        return None
    return round((named + reachable) / total, 4)


def main():
    """Print the split, the ceiling, and the biggest block on each side."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language")
    parser.add_argument("corpus")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--top", type=int, default=12)
    args = parser.parse_args()

    import corpus_misses as misses

    root = os.path.realpath(args.corpus)
    report = misses.report_of(args.bin, root)
    row, rows = measured(args.language, root, args.bin)
    tally = split(rows, declaration_starts(report))

    print(f"named              {row['named']}")
    print(f"coverage           {row['coverage']}")
    print(f"reachable          {sum(tally['reachable'].values())}")
    print(f"outside the model  {sum(tally['outside_the_model'].values())}")
    print(f"ceiling            {ceiling(row['named'], row['wrong'], tally)}")
    for where in ("reachable", "outside_the_model"):
        print(f"=== {where}")
        for name, count in tally[where].most_common(args.top):
            print(f"{count:6d}  {name}")


if __name__ == "__main__":
    main()
