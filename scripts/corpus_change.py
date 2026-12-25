#!/usr/bin/env python3
"""Is the change evidence RIGHT? Measured against real commits.

Everything measured so far says how fast an answer is, how small, and how
honest about its own limits. Nothing says it is correct. This asks the only
question a customer will: when a real commit lands, does `muundo diff` name the
declarations that really changed — and only those?

# The oracle

Git is the oracle, and it is independent of muundo's diff. For a commit, `git
diff --unified=0` gives the line ranges that changed IN THE NEW FILE. A
declaration whose span intersects one of those ranges had its source text
changed; a declaration whose span does not, did not — whatever moved above it.
That is exactly the claim `entities.changed` makes, so the comparison is
well-posed.

Declaration spans come from muundo, through its own command line (`query
file`). That is deliberate: this measures the DIFF, not the parser. A parser
that misplaces a span would show up as noise here, and the report says so
rather than pretending otherwise.

# What it reports

Per repository and per commit: the files git changed against the files muundo
reported, and then, for declarations present in both snapshots, true positives,
false positives and false negatives on "this declaration changed". A false
negative is the dangerous one — a real change reported as a move, or not at
all — so it is listed by name, not just counted.

Usage:
    scripts/corpus_change.py <repo-path> [--commits N] [--bin PATH]
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

# Every extension muundo reads. `.cc`, `.cxx` and `.hh` were missing, so every
# C++ file fmt writes them in was invisible to this oracle: the FILE was counted
# as one muundo invented, its hunks never reached `expected`, and each of its
# changed declarations came back a false positive. Four of them, in a 334-commit
# campaign, and all four were this list.
SOURCE_SUFFIXES = (
    ".py", ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".go",
    ".java", ".kt", ".kts", ".cs", ".c", ".h", ".cpp", ".hpp", ".cc",
    ".cxx", ".hh", ".hxx", ".ads", ".adb", ".ets",
)


def run(args, allow_failure=False, **kwargs):
    """A command, its output, and a failure that says which command failed."""
    done = subprocess.run(args, capture_output=True, text=True, **kwargs)
    if done.returncode != 0 and not allow_failure:
        raise RuntimeError(f"{' '.join(args[:4])} … exited {done.returncode}: {done.stderr[:400]}")
    return done.stdout


def source_commits(repo, count):
    """The most recent non-merge commits that touch source files."""
    log = run(["git", "-C", repo, "log", "--no-merges", "--format=%H", "-n", str(count * 6)])
    picked = []
    for sha in log.split():
        files = run(["git", "-C", repo, "show", "--name-only", "--format=", sha]).split()
        if any(f.endswith(SOURCE_SUFFIXES) for f in files) and len(files) <= 25:
            picked.append(sha)
        if len(picked) == count:
            break
    return picked


def hunk_span(header, side):
    """The `-` or `+` span of one hunk header, or None when it is empty."""
    found = re.search(rf"{re.escape(side)}(\d+)(?:,(\d+))?", header)
    if not found:
        return None
    start, length = int(found.group(1)), int(found.group(2) or 1)
    return (start, start + length - 1) if length else None


def changed_ranges(repo, before, after):
    """Line ranges git changed, on BOTH sides, per path.

    BOTH SIDES, because a declaration can change by losing lines. `click`
    394088a09a21 inserts a top-level `def` right after `test_multiple_envvar`,
    and twenty-two lines that belonged to it now belong to the new function. An
    oracle that looks only at the `+` side calls that a false positive and
    blames the tool for being right.

    Returns (added, removed): added keyed by the NEW path and numbered in the
    new file, removed keyed by the OLD path and numbered in the old one.
    """
    diff = run([
        "git", "-C", repo, "diff", "--unified=0", "--no-color",
        "--diff-filter=ACMRD", before, after,
    ])
    added, removed, path = {}, {}, {"a": None, "b": None}
    for line in diff.splitlines():
        if line.startswith("--- "):
            path["a"] = line[6:] if line.startswith("--- a/") else None
        elif line.startswith("+++ "):
            path["b"] = line[6:] if line.startswith("+++ b/") else None
        elif line.startswith("@@"):
            for side, key, into in (("-", "a", removed), ("+", "b", added)):
                span = hunk_span(line, side)
                if span and path[key]:
                    into.setdefault(path[key], []).append(span)
    return added, removed


def muundo(binary, store, args):
    """One muundo command, through its published interface."""
    out = run([binary, *args, "--store", store])
    return json.loads(out)["data"]


def snapshot_at(repo, sha, binary, store, name, work):
    """Analyse the tree at one commit, in a worktree of its own."""
    tree = os.path.join(work, name)
    shutil.rmtree(tree, ignore_errors=True)
    run(["git", "-C", repo, "worktree", "add", "--detach", "--force", tree, sha])
    saved = muundo(binary, store, ["snapshot", "save", "--root", tree, "--ref", name])
    return tree, saved["id"], saved["complete"]


def declarations(binary, store, ref, path):
    """What muundo says a file declares, with spans."""
    answer = muundo(binary, store, ["query", "file", path, "--snapshot", ref])
    return answer["result"]["declarations"]


# How far above a declaration its own text can reach, for CLASSIFYING a
# disagreement — never for deciding what to expect. A decorator, an
# attribute or an annotation sits above the `def`/`fn` line and IS part of the
# declaration — muundo's snippet and digest cover it, its recorded span does
# not. `click` 394088a09a21 adds three cases to a `@pytest.mark.parametrize`
# list four lines above the test it parameterises: the test really did change,
# and an oracle reading only the span calls that a false positive.
DECORATOR_BAND = 10


def overlaps(entity, ranges, band=0):
    """Does this declaration's span — optionally widened above — meet a change?

    A hunk that ENDS on the declaration's first line and touches nothing else
    is an insertion ABOVE it, not a change to it. Newtonsoft 5cdbd73612a2 adds
    a method just before `ReadOid`; git's `+531,22` reaches line 552, which is
    where `ReadOid` begins, and the declaration's own bytes are untouched —
    same content digest before and after. Counting that as expected asked the
    oracle for a change nobody made.
    """
    start = entity["line_number"]
    end = entity.get("end_line") or start
    for lo, hi in ranges:
        if end < lo or start - band > hi:
            continue
        if band == 0 and hi == start and lo < start:
            continue  # an insertion that stops where this declaration starts
        return True
    return False


def expected_changes(binary, store, trees, ranges, skip):
    """The declarations git says changed, and the ones it changed just above.

    Two sets. The first is the answer: a hunk inside the declaration's own
    span. The second is the decorator band — a hunk in the few lines above it,
    which muundo's snippet and digest cover and its recorded span does not.
    Widening the span to include the band was tried and is wrong: a hunk ten
    lines above a declaration usually belongs to the one before it, and recall
    fell from 1.000 to 0.375. So the band is CLASSIFIED, never expected.
    """
    expected, adjacent, checked = set(), set(), 0
    for ref, tree, ranges_by_path in (
        ("head", trees["head"], ranges["added"]),
        ("base", trees["base"], ranges["removed"]),
    ):
        for path, spans in ranges_by_path.items():
            if not path.endswith(SOURCE_SUFFIXES):
                continue
            if not os.path.exists(os.path.join(tree, path)):
                continue
            for entity in declarations(binary, store, ref, path):
                name = entity["qualified_name"]
                if name in skip:
                    continue  # appearing or going is not changing
                checked += 1
                if overlaps(entity, spans):
                    expected.add(name)
                elif overlaps(entity, spans, DECORATOR_BAND):
                    adjacent.add(name)
    return expected, adjacent, checked


def spans_of(binary, store, trees, paths):
    """How long each declaration is on each side, and which names collide.

    A NAME THAT DESIGNATES TWO DECLARATIONS IS NOT AN IDENTITY. `click`'s
    `test_multiple_envvar` holds three nested `cmd` functions, all named
    `tests/test_options.py::test_multiple_envvar::cmd`; a diff keyed on the
    name keeps one of the three. That is muundo's, and it is counted as its own
    thing rather than as a wrong answer.
    """
    spans, seen = {}, {}
    for ref, tree in (("base", trees["base"]), ("head", trees["head"])):
        for path in paths:
            if not path.endswith(SOURCE_SUFFIXES):
                continue
            if not os.path.exists(os.path.join(tree, path)):
                continue
            for entity in declarations(binary, store, ref, path):
                start = entity["line_number"]
                end = entity.get("end_line") or start
                name = entity["qualified_name"]
                spans.setdefault(name, {})[ref] = end - start
                seen[(ref, name)] = seen.get((ref, name), 0) + 1
    duplicated = {name for (_, name), count in seen.items() if count > 1}
    return spans, duplicated


# `<route_handler#10>` — a SYNTHETIC name numbered by where it sits. A
# TypeScript private field is `#decorateResponse`, which is a perfectly stable
# identity; matching any `#` excused those too, and excusing a stable name is
# how a real error hides.
POSITIONAL = re.compile(r"<[^<>]*#\d+>$")


def classify(unexpected, spans, adjacent, duplicated):
    """Split what the oracle did not expect into three honest buckets.

    WHAT THE ORACLE CANNOT SEE gets its own name rather than being counted as
    an error: a declaration re-attributed when something was inserted beside it
    really did change. A SYNTHETIC name — `<route_handler#10>` — is not a
    stable identity, and that one is muundo's own weakness.
    """
    unstable = {n for n in unexpected if POSITIONAL.search(n)} | (unexpected & duplicated)
    rest = unexpected - unstable
    decorated = rest & adjacent
    reattributed = {
        n
        for n in rest - decorated
        if spans.get(n, {}).get("base") != spans.get(n, {}).get("head")
    }
    return rest - decorated - reattributed, reattributed, unstable, decorated


def measure_commit(repo, sha, binary, store, work):
    """One commit: what git says changed, against what muundo says."""
    parent = run(["git", "-C", repo, "rev-parse", f"{sha}^"]).strip()
    base_tree, _, base_complete = snapshot_at(repo, parent, binary, store, "base", work)
    head_tree, _, head_complete = snapshot_at(repo, sha, binary, store, "head", work)
    diff = muundo(binary, store, ["diff", "--before", "@base", "--after", "@head"])

    added_ranges, removed_ranges = changed_ranges(repo, parent, sha)
    trees = {"base": base_tree, "head": head_tree}
    ranges = {"added": added_ranges, "removed": removed_ranges}
    said_changed = {c["qualified_name"] for c in diff["entities"]["changed"]}
    said_added = set(diff["entities"]["added"])
    said_removed = set(diff["entities"]["removed"])

    # FILES: git knows exactly, so any disagreement is muundo's — but ask it
    # for the NAMES, not for the hunks. An empty file that was added has no
    # hunk at all, and counting it as "git did not change this" made the oracle
    # blame muundo for seeing it.
    listed = run([
        "git", "-C", repo, "diff", "--name-status", "--diff-filter=ACMR", parent, sha,
    ])
    git_files = {
        line.split("\t")[-1]
        for line in listed.splitlines()
        if line.strip() and line.split("\t")[-1].endswith(SOURCE_SUFFIXES)
    }
    muundo_files = set(diff["files"]["changed"]) | set(diff["files"]["added"])

    spans, duplicated = spans_of(binary, store, trees, set(added_ranges) | set(removed_ranges))
    # A name that APPEARED or WENT is not a change — unless it also changed.
    # Since the diff pairs same-named declarations, one `Flush` can be removed
    # while its sibling changes, and skipping the whole name then asked the
    # oracle to expect nothing and blamed muundo for seeing the survivor. The
    # oracle had the very defect it was built to find.
    expected, adjacent, checked = expected_changes(
        binary, store, trees, ranges, (said_added | said_removed) - said_changed
    )
    # NOT `said_changed - said_added`. Since the diff pairs same-named
    # declarations, one name can be both: click 3b16957cba71 adds two `@overload`
    # stubs beside `prompt` AND changes the implementation, so subtracting the
    # added ones threw away a change muundo had correctly reported and called it
    # a miss. `changed` only ever holds declarations that were PAIRED.
    surviving = said_changed
    # A NAME THAT DESIGNATES SEVERAL DECLARATIONS USED TO BE OUT OF THE
    # QUESTION, because the diff kept a map keyed by name and therefore kept
    # whichever declaration came last. It pairs them now, so the cases it used
    # to hide are measured here like any other. `duplicated` is still read, and
    # only to say how many such names the commit touched.
    colliding = (expected | (surviving - expected)) & duplicated
    wrong, reattributed, unstable, decorated = classify(
        surviving - expected, spans, adjacent, set()
    )

    return {
        "commit": sha[:12],
        "files_git": len(git_files),
        "files_missing": sorted(git_files - muundo_files),
        "files_extra": sorted(muundo_files - git_files),
        "declarations_checked": checked,
        "expected_changed": len(expected),
        "true_positives": len(expected & surviving),
        "false_negatives": sorted(expected - surviving)[:8],
        "false_negative_count": len(expected - surviving),
        "false_positives": sorted(wrong)[:8],
        "false_positive_count": len(wrong),
        "reattributed": len(reattributed),
        "unstable_names": len(unstable),
        "unstable_sample": sorted(unstable)[:6],
        "colliding_names": len(colliding),
        "decorator_band": len(decorated),
        "added": len(said_added),
        "removed": len(said_removed),
        "moved": diff["entities"]["moved"],
        "revalidate": len(diff["revalidate"]["entities"]),
        "revalidate_complete": diff["revalidate"]["complete"],
        "unexplained": diff["unexplained_fields"],
        "snapshots_complete": base_complete and head_complete,
    }


def totals_of(repo, measured):
    """What the commits add up to, with the two rates spelled out."""
    # A TABLE, not eight sums. Each generator expression is a branch to the
    # complexity this project measures on its own source, and this function was
    # over the ceiling the day it was written.
    fields = (
        ("expected_changed", "expected_changed"),
        ("true_positives", "true_positives"),
        ("false_negatives", "false_negative_count"),
        ("false_positives", "false_positive_count"),
        ("reattributed", "reattributed"),
        ("unstable_names", "unstable_names"),
        ("decorator_band", "decorator_band"),
        ("files_missing", "files_missing"),
        ("files_extra", "files_extra"),
    )
    totals = {"repo": os.path.basename(repo), "commits": len(measured)}
    for name, field in fields:
        totals[name] = sum(count_of(r[field]) for r in measured)
    # `None`, not 0.0, when there was nothing to measure. A shallow clone has
    # one commit and therefore no change at all, and a rate of 0.0 there reads
    # as "the tool found nothing" when the truth is "nobody asked it anything".
    expected = totals["expected_changed"]
    claimed = totals["true_positives"] + totals["false_positives"]
    totals["recall"] = round(totals["true_positives"] / expected, 4) if expected else None
    totals["precision"] = round(totals["true_positives"] / claimed, 4) if claimed else None
    return totals


def count_of(value):
    """A count, whether the field holds one or the things it counted."""
    return len(value) if isinstance(value, list) else value


def main():
    """Measure one repository and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo")
    parser.add_argument("--commits", type=int, default=5)
    parser.add_argument("--bin", default="./target/release/muundo")
    args = parser.parse_args()

    binary = os.path.abspath(args.bin)
    repo = os.path.abspath(args.repo)
    work = tempfile.mkdtemp(prefix="muundo-corpus-")
    store = os.path.join(work, "store")
    results = []
    try:
        for sha in source_commits(repo, args.commits):
            try:
                results.append(measure_commit(repo, sha, binary, store, work))
            except Exception as error:  # a commit whose tree will not build
                results.append({"commit": sha[:12], "error": str(error)[:200]})
    finally:
        run(["git", "-C", repo, "worktree", "prune"], allow_failure=True)
        shutil.rmtree(work, ignore_errors=True)

    measured = [r for r in results if "error" not in r]
    json.dump({"totals": totals_of(repo, measured), "commits": results}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
