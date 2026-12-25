#!/usr/bin/env python3
"""Compare a reviewed call-site manifest with a Muundo report.

Usage: python scripts/corpus_call_sites.py expected.json report.json
The manifest is a list of {file_path, line_number, caller, callee, column?}
internal expectations. A column is a one-based byte offset, as in CallEdge.
Each reviewed location must enumerate all its internal occurrences. Legacy
manifests without columns retain line/caller grouping and report ambiguity;
column-aware and legacy expectations cannot overlap on the same line/caller.
Pair-based corpora remain separate measurements.
"""
import argparse
from collections import Counter, defaultdict
import json


def site_of(row):
    """A reviewed occurrence, or an explicitly columnless legacy group."""
    return row["file_path"], row["line_number"], row["caller"], row.get("column")


def what_the_manifest_wants(expected):
    """Every reviewed target per site, keeping multiplicity."""
    wanted = defaultdict(Counter)
    for row in expected:
        wanted[site_of(row)][row["callee"]] += 1
    for key in wanted:
        if key[-1] is not None and (*key[:3], None) in wanted:
            raise ValueError("Column-aware and legacy expectations overlap")
    return wanted


def what_the_report_says(report, wanted):
    """The report's in-tree targets per reviewed site.

    Also count edges in legacy groups and calls outside the reviewed locations.
    A missing report column never matches a column-aware expectation.
    """
    said, seen = defaultdict(Counter), Counter()
    unjudged = 0
    for row in report["call_edges"]:
        key = site_of(row)
        legacy = (*key[:3], None)
        if legacy in wanted:
            key = legacy
        if key not in wanted:
            unjudged += 1
            continue
        seen[key] += 1
        if row.get("resolution") == "in_tree":
            said[key][row["callee"]] += 1
    return said, seen, unjudged


def tally(wanted, said, seen):
    """Right, wrong and missing per site, with the sites that disagree."""
    counts = Counter()
    disagreements = []
    for key, targets in wanted.items():
        answers = said[key]
        false = sum((answers - targets).values())
        absent = sum((targets - answers).values())
        counts["correct"] += sum((targets & answers).values())
        counts["wrong"] += false
        counts["missed"] += absent
        counts["ambiguous"] += int(key[-1] is None and (sum(targets.values()) > 1 or seen[key] > 1))
        if false or absent:
            disagreements.append(
                {"site": key, "expected": dict(targets), "answered": dict(answers)}
            )
    return counts, disagreements


def compare_call_sites(expected, report):
    """One row: how many reviewed occurrences the report answered, and which not."""
    report = report.get("data", report)
    wanted = what_the_manifest_wants(expected)
    said, seen, unjudged = what_the_report_says(report, wanted)
    counts, disagreements = tally(wanted, said, seen)
    correct, wrong = counts["correct"], counts["wrong"]
    total = sum(sum(row.values()) for row in wanted.values())
    return {
        "unit": "caller_location_target_multiset",
        "precision_scope": "manifest_sites_only",
        "expected": total, "correct": correct, "false_in_tree": wrong,
        "missed": counts["missed"], "unjudged_calls": unjudged,
        "ambiguous_line_groups": counts["ambiguous"],
        "recall": correct / total if total else None,
        "precision": correct / (correct + wrong) if correct + wrong else None,
        "disagreements": disagreements,
    }


def main():
    """Compare one manifest against one report, and print the row as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("expected")
    parser.add_argument("report")
    args = parser.parse_args()
    with open(args.expected, encoding="utf-8-sig") as handle:
        expected = json.load(handle)
    with open(args.report, encoding="utf-8-sig") as handle:
        report = json.load(handle)
    print(json.dumps(compare_call_sites(expected, report), indent=2))


if __name__ == "__main__":
    main()
