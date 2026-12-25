#!/usr/bin/env python3
"""Are the Ada call edges right? GNAT's cross-references are the oracle.

Ada has no ready-made call-graph CLI the way Go has `x/tools/callgraph`, but
the information is published and always has been: GNAT writes it down itself,
and AdaCore's Libadalang resolves the same thing semantically for anyone who
wants to build the tool. This uses GNAT's own record, which is the shortest
path to it. Compiling with `-gnatc`
(check only, no code) emits an `.ali` file whose `X` sections list, for every
declaration, each place it is REFERENCED and how — and a reference marked `s`
is a subprogram call.

    gcc -c -gnatc <file>.adb
    scripts/corpus_ada.py <tree>

That gives the call SITE's file and line, which is the key the Rust, C++, Go
and TypeScript harnesses use, so no name has to be matched.

# What it sees that muundo cannot

A PARAMETERLESS Ada call is written as a bare name — `return Y + Bare;` — and
an identifier alone is indistinguishable from a variable read without knowing
what it designates. GNAT knows. This is the instrument that measures that gap
rather than estimating it.
"""

import argparse
import corpus_protocol as protocol
import json
import os
import re
import subprocess
import sys

# `2V13*Helper{integer} 2>21 2|3b13 6l8 6t14 22s12` — a declaration, then every
# reference to it. `N|` switches the file the following references are in.
DECLARATION = re.compile(r"^(\d+)([A-Za-z])(\d+)[*ic ]?([\w.]+)")
REFERENCE = re.compile(r"(?:(\d+)\|)?(\d+)([a-zA-Z])(\d+)")
SECTION = re.compile(r"^X\s+(\d+)\s+(\S+)")
# `D pkg.ads 20260921170849 2a24f09d pkg%s` — the file each number names.
DEPENDENCY = re.compile(r"^D\s+(\S+)")



def gnat_gcc():
    """The `gcc` GNAT was built with: the default `gcc` may be a newer one with
    no `gnat1` (Ubuntu ships GNAT 14 beside GCC 15). `MUUNDO_ADA_GCC` names it."""
    import re, shutil
    if os.environ.get("MUUNDO_ADA_GCC"):
        return os.environ["MUUNDO_ADA_GCC"]
    gnatmake = shutil.which("gnatmake")
    found = gnatmake and re.search(r"(.*)gnatmake(-\d+)$", os.path.realpath(gnatmake))
    if found:
        for name in (f"{os.path.basename(found.group(1))}gcc{found.group(2)}", f"gcc{found.group(2)}"):
            if shutil.which(name):
                return name
    return "gcc"

def run(args, cwd=None):
    """A command, its output, and whether it worked."""
    done = subprocess.run(args, capture_output=True, text=True, cwd=cwd)
    return done.returncode == 0, done.stdout + done.stderr


def bodies_under(root):
    """Every Ada body in a tree, skipping the usual noise."""
    skip = {".git", "obj", "build", "regtests"}
    found = []
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in skip and not d.startswith(".")]
        found += [os.path.join(base, f) for f in files if f.endswith(".adb")]
    return sorted(found)


def compile_one(source, root, out_dir, includes):
    """Check one body and return its `.ali`, or `None` when GNAT refused it.

    GNAT writes the `.ali` beside wherever it is RUN, and `-D` is gcc's macro
    flag, not an output directory — so the check runs in a directory of its
    own and the includes are absolute.
    """
    del root
    flags = [f"-I{os.path.abspath(d)}" for d in includes]
    ok, _ = run([gnat_gcc(), "-c", "-gnatc", *flags, os.path.abspath(source)], cwd=out_dir)
    ali = os.path.join(out_dir, os.path.basename(source)[:-4] + ".ali")
    return ali if ok and os.path.exists(ali) else None


def ada_files_under(root):
    """Every `.ads` and `.adb` in the tree, absolute."""
    found = []
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if not d.startswith(".") and d != "muundo-ali"]
        found.extend(
            os.path.join(base, n) for n in files if n.endswith((".ads", ".adb"))
        )
    return found


def relative_paths(root):
    """Every Ada file by its BASENAME, which is all an `.ali` records.

    Ada names a file after the package it holds, so a basename is unique in a
    well-formed tree; one that is not is left out rather than guessed at.
    """
    seen = {}
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if not d.startswith(".") and d != "muundo-ali"]
        for name in files:
            if name.endswith((".adb", ".ads")):
                seen.setdefault(name, []).append(
                    os.path.relpath(os.path.join(base, name), root)
                )
    return {name: paths[0] for name, paths in seen.items() if len(paths) == 1}


def call_sites(ali, root, paths):
    """`{(file, line): {targets}}` for every call this unit's ALI records."""
    del root
    with open(ali, encoding="utf-8", errors="replace") as handle:
        rows = handle.read().splitlines()
    files = [None] + [m.group(1) for m in map(DEPENDENCY.match, rows) if m]
    sites, current = {}, None
    for row in rows:
        current = section_of(row, current)
        if usable_row(row, current):
            add_calls(row, current, files, paths, sites)
    return sites


def section_of(row, current):
    """Which file the cross-references that follow belong to."""
    found = SECTION.match(row)
    return found.group(2) if found else current


def usable_row(row, current):
    """Is this a cross-reference row, rather than a header or a continuation?"""
    return current is not None and bool(row) and not row[0].isspace() and not SECTION.match(row)


def add_calls(row, current, files, paths, sites):
    """Add every CALL this row records, keyed by the site it was made from."""
    declared = declaration_of(row, current, paths)
    if declared is None:
        return
    for where, kind in references_of(row, current, files):
        # `s` is GNAT's mark for a subprogram call; `r` is a plain read, `m` a
        # modification, `b` a body. Only the first is an edge.
        if kind == "s" and where[0] in paths:
            sites.setdefault((paths[where[0]], where[1]), set()).add(declared)


def declaration_of(row, current, paths):
    """The declaration a cross-reference row is about, as (file, line)."""
    found = DECLARATION.match(row)
    if found is None or current not in paths:
        return None
    return ("in_tree", paths[current], int(found.group(1)))


def references_of(row, current, files):
    """Every reference on a row, as ((file, line), kind)."""
    body = row[row.find(" ") :] if " " in row else ""
    here = current
    for block in body.split():
        if "|" in block:
            number = block.split("|", 1)[0]
            here = files[int(number)] if number.isdigit() and int(number) < len(files) else here
        for _, line, kind, _ in REFERENCE.findall(block):
            yield (here, int(line)), kind


def muundo_answer(binary, root, lsp=None, only=None):
    """`{(file, line): {classes}}`, keyed exactly as the oracle is.

    `only` keeps the answers of ONE rule family (`placed_by`) and reads every
    other placement as `undetermined`, so a family's own precision can be
    measured.
    """
    extra = ["--lsp", lsp, "--lsp-budget", "20000"] if lsp else []
    out = subprocess.run(
        [binary, "analyze", "--root", root, "--output", "compact"] + extra,
        capture_output=True, text=True,
    ).stdout
    report = json.loads(out)["data"]
    sites = {}
    for edge in report["call_edges"]:
        said = edge.get("resolution") or "unclassified"
        if only is not None and edge.get("placed_by") not in only:
            said = "undetermined"
        sites.setdefault((edge["file_path"], edge["line_number"]), set()).add(said)
    return sites


def compare(oracle, said):
    """Line up the two answers: did muundo place a call GNAT recorded?"""
    found = {k: [] for k in ("agreed", "honest", "wrong_class", "missing", "extra",
                             "answer_confirmed")}
    for site, targets in sorted(oracle.items()):
        mine = said.get(site)
        if mine is None:
            found["missing"].append((site, sorted(targets)))
        elif "in_tree" in mine:
            found["agreed"].append((site, sorted(targets)))
            # THE UNIT IS THE CLASS here, and GNAT records only references to
            # declarations of the tree: every judged site holds an in-tree call,
            # so an in-tree answer at one is confirmed by construction. A call
            # muundo invents on a line GNAT recorded nothing on is `extra`.
            found["answer_confirmed"].append((site, "in_tree"))
        elif mine & {"undetermined", "unresolved"}:
            found["honest"].append((site, sorted(targets)))
        else:
            found["wrong_class"].append((site, sorted(targets), sorted(mine)))
    for site in sorted(set(said) - set(oracle)):
        found["extra"].append((site, sorted(said[site])))
    return found


def every_call_gnat_recorded(root, out_dir, includes):
    """`(oracle, units built, units skipped)` across every body in the tree.

    A unit that does not compile is COUNTED, not ignored: its calls are missing
    from the oracle, so a score over what is left is a score over part of the
    tree and has to say so.
    """
    paths = relative_paths(root)
    oracle, built, skipped = {}, 0, 0
    for source in bodies_under(root):
        ali = compile_one(source, root, out_dir, includes)
        if ali is None:
            skipped += 1
            continue
        built += 1
        for site, targets in call_sites(ali, root, paths).items():
            oracle.setdefault(site, set()).update(targets)
    return oracle, built, skipped



def main():
    """Measure one Ada tree against GNAT and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None)
    parser.add_argument("--include", action="append", default=[])
    parser.add_argument("--only", default=None, help="one rule family (placed_by)")
    args = parser.parse_args()

    root = os.path.abspath(args.tree)
    out_dir = os.path.join(root, "muundo-ali")
    os.makedirs(out_dir, exist_ok=True)
    # EVERY DIRECTORY HOLDING AN ADA FILE, not just the ones holding bodies.
    # ada-util keeps `util-systems.ads` in a directory with no `.adb` at all,
    # and five units failed to compile for want of it — reported as units this
    # oracle cannot see, when the file was sitting in the tree.
    includes = args.include or sorted(
        {os.path.dirname(f) for f in ada_files_under(root)}
    )
    oracle, built, skipped = every_call_gnat_recorded(root, out_dir, includes)
    only = {args.only} if args.only else None
    said = muundo_answer(os.path.abspath(args.bin), root, args.lsp, only)
    found = compare(oracle, said)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"]
    json.dump(
        {
            "measurement": protocol.build_scope(protocol.summarize(
                {key: [(row[0], "in_tree", *row[2:]) for row in rows]
                 for key, rows in found.items()},
                unit="file_line_class", target_domain="resolution_class"), built, skipped),
            "units_built": built,
            "units_skipped": skipped,
            "call_sites_in_ali": len(oracle),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "missing_sample": found["missing"][:6],
            "wrong_class_sample": found["wrong_class"][:6],
            # Every row: a sample says what kinds of miss there are, not how
            # many of each.
            "comparison": found,
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
