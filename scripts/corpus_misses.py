#!/usr/bin/env python3
"""What the misses ARE, not how many.

`corpus_score.py` says a language names 86 % of the calls that land in its own
tree. It does not say what the other 14 % look like, and a percentage points at
no work. This reads the SAME oracle and the SAME report, keeps only the calls
muundo did not name, and files each one under what it is.

    scripts/corpus_misses.py <language> <corpus> [--bin <muundo>] [--top N]

Three questions are asked of every miss, in this order, because each one rules
out a different repair:

  **Did muundo see a call at all?**  No edge at the site means the READER
  missed it — a shape of call the grammar walk does not recognise. No
  resolution rule can help.

  **Does the tree declare that name anywhere?**  If no entity carries the
  leaf muundo wrote, the DECLARATION was never extracted, and every rule that
  could place the call is looking for something that does not exist.

  **How many segments does the call write?**  `Get`, `File.Get`,
  `Self.File.Get` are three different amounts of evidence, and the rule that
  places each is a different rule.

The buckets are the same words in every language. What differs is only the
spelling the reader has to recognise, which is the point: a bucket heavy in one
language and empty in another is a rule read in one grammar and not the other.
"""
import argparse
import collections
import json
import os
import subprocess
import sys

sys.path.insert(0, "scripts")


def report_of(binary, root):
    """muundo's own answer for this tree."""
    done = subprocess.run(
        [os.path.abspath(binary), "analyze", "--root", root, "--output", "compact"],
        capture_output=True, text=True,
    )
    return json.loads(done.stdout)["data"]


def edges_by_site(report):
    """Every call edge, keyed by the file and line it was written on."""
    sites = collections.defaultdict(list)
    for edge in report["call_edges"]:
        sites[(edge["file_path"], edge["line_number"])].append(edge)
    return sites


def leaves_declared(report):
    """Every last name the tree declares, lowercased.

    The leaf, not the qualified name: the question is whether the declaration
    was EXTRACTED, and a rule that got the package wrong still found something.
    """
    return {
        entity["qualified_name"].replace("::", ".").split(".")[-1].lower()
        for entity in report["entities"]
    }


def ada_misses(root, binary):
    """Ada: GNAT's cross-references, and the sites muundo left unplaced."""
    import corpus_ada as harness
    out = os.path.join(root, "muundo-ali")
    os.makedirs(out, exist_ok=True)
    includes = sorted({os.path.dirname(f) for f in harness.ada_files_under(root)})
    paths = harness.relative_paths(root)
    oracle = {}
    for source in harness.bodies_under(root):
        ali = harness.compile_one(source, root, out, includes)
        if ali is None:
            continue
        for site, targets in harness.call_sites(ali, root, paths).items():
            oracle.setdefault(site, set()).update(targets)
    said = harness.muundo_answer(os.path.abspath(binary), root)
    found = harness.compare(oracle, said)
    return [(site, sorted(oracle[site])) for site, _ in found["honest"] + found["missing"]]


def positioned_misses(which, root, binary):
    """A language whose oracle names a POSITION: reuse the shared comparison."""
    import corpus_rust as ir
    import corpus_score as score
    oracle, by_name = score.oracle_of(which, root, None)
    said, decls = ir.muundo_answer(os.path.abspath(binary), root, None, by_name=by_name)
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), decls)
    rows = found["honest"] + found["partial"] + found["missing"]
    from corpus_protocol import targets
    return [(row[0][:2], [target]) for row in rows
            for target in targets(row[1]) if in_tree(target)]


def in_tree(target):
    """Does the oracle say this call lands inside the tree?"""
    if isinstance(target, str):
        return target == "in_tree"
    return bool(target) and target[0] == "in_tree"


# A miss is read the same way everywhere; only the harness that produces it
# differs. `positioned_misses` covers every oracle that names a file and a line.
HARNESSES = {"ada": ada_misses}


def misses_of(which, root, binary):
    """Every call the oracle recorded in this tree and muundo did not name."""
    if which in HARNESSES:
        return HARNESSES[which](root, binary)
    return positioned_misses(which, root, binary)


def written(edges):
    """The name muundo wrote at a site it could not place, or None."""
    unplaced = [e for e in edges if e.get("resolution") in ("undetermined", "unresolved")]
    chosen = unplaced[0] if unplaced else (edges[0] if edges else None)
    return chosen["callee"] if chosen else None


def segments(name):
    """How many segments the call writes, as a bucket name."""
    count = len(name.replace("::", ".").split("."))
    return {1: "bare", 2: "through_one", 3: "through_two"}.get(count, "through_many")


def bucket(edges, declared):
    """Which of the three questions this miss answers, and how."""
    name = written(edges)
    if name is None:
        return "no_edge"
    leaf = name.replace("::", ".").split(".")[-1].lower()
    known = "unplaced" if leaf in declared else "undeclared"
    return f"{known} · {segments(name)}"


def source_line(root, site):
    """The line the call is written on, for an example a reader can open."""
    try:
        with open(os.path.join(root, site[0]), encoding="utf-8", errors="replace") as fh:
            return fh.read().splitlines()[site[1] - 1].strip()
    except (OSError, IndexError):
        return "?"


def tally(root, rows, sites, declared):
    """Count every miss under its bucket, keeping a few examples of each."""
    counts = collections.Counter()
    examples = collections.defaultdict(list)
    for site, _ in rows:
        where = bucket(sites.get(site, []), declared)
        counts[where] += 1
        if len(examples[where]) < int(os.environ.get("MISSES_EXAMPLES", "3")):
            examples[where].append(f"{site[0]}:{site[1]}  {source_line(root, site)[:88]}")
    return counts, examples


def main():
    """File every miss of one corpus, and print the buckets as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language")
    parser.add_argument("corpus")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--top", type=int, default=0, help="only the N biggest buckets")
    args = parser.parse_args()

    root = os.path.realpath(args.corpus)
    report = report_of(args.bin, root)
    rows = misses_of(args.language, root, args.bin)
    counts, examples = tally(root, rows, edges_by_site(report), leaves_declared(report))
    ranked = counts.most_common(args.top or None)
    print(json.dumps({
        "language": args.language,
        "corpus": os.path.basename(root),
        "missed": len(rows),
        "buckets": [
            {"bucket": name, "count": n, "share": round(n / len(rows), 3),
             "examples": examples[name]}
            for name, n in ranked
        ],
    }, indent=2))


if __name__ == "__main__":
    main()
