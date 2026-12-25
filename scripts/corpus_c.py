#!/usr/bin/env python3
"""Are the C call edges right? The compiler is the oracle.

No prepared corpus exists for C, and one does not have to: clang already knows
the answer. Compiling a translation unit to LLVM IR gives, for each function,
the calls it makes — with direct calls naming their target and indirect calls
through a function pointer visible as exactly that. That is a ground truth
nobody had to write down, on any real C project rather than on toy cases.

# What each class of IR call expects of muundo

| in the IR | what muundo should say |
|---|---|
| `call @f` where `f` is DEFINED in this unit | `in_tree` |
| `call @f` where `f` is only declared | `outside` — a call out of the tree |
| `call %reg` (through a pointer) | `undetermined` — the target is not written |

So this measures the four resolution values against something independent,
which is what the roadmap asks for and what no corpus supplied.

# What it cannot see, and says so

* **Macros.** clang reads the preprocessed unit; muundo reads the text. A call
  written once inside a macro body appears at every expansion in the IR, and a
  call written by a macro appears in the IR and nowhere in the source. Both are
  reported as `macro_only`, not as errors.
* **Anything the compiler inlines.** Avoided by compiling at `-O0`.
* **Multiplicity.** Edge SETS are compared, not call counts.

Usage:
    scripts/corpus_c.py <dir-of-c-sources> [--bin PATH] [--include DIR]...
"""

import argparse
import corpus_protocol as protocol
import json
import os
import re
import subprocess
import sys

# glibc dispatches some C99 variadics through an alias: the IR says
# `__isoc99_sscanf` where the source says `sscanf`. A renaming inside libc, not
# a call anybody wrote differently.
LIBC_ALIAS = re.compile(r"^__isoc99_")
# A comment is not code. `realloc()` appears once in an sds.c COMMENT, which was
# enough to make the macro check believe `realloc` was written in the source and
# report five macro calls as missed edges.
COMMENT = re.compile(r"/\*.*?\*/|//[^\n]*", re.S)
# `call`/`invoke` to a named global: the target is written in the instruction.
DIRECT_CALL = re.compile(r"\b(?:call|invoke)\b[^@]*@([A-Za-z_$.][\w$.]*)\s*\(")
# …to a register instead: a call through a function pointer.
INDIRECT_CALL = re.compile(r"\b(?:call|invoke)\b\s+[^@\n]*?%[\w.]+\s*\(")
# MULTILINE, because these are matched both per line and over the whole IR:
# without it `^` anchors at the start of the document and the "defined here"
# set comes back empty, which turns every internal call into an external one.
DEFINE = re.compile(r"^define\b.*?@([A-Za-z_$.][\w$.]*)\s*\(", re.M)
DECLARE = re.compile(r"^declare\b.*?@([A-Za-z_$.][\w$.]*)\s*\(", re.M)


def run(args, allow_failure=False):
    """A command, its output, and a failure that names the command."""
    done = subprocess.run(args, capture_output=True, text=True)
    if done.returncode != 0 and not allow_failure:
        raise RuntimeError(f"{args[0]} exited {done.returncode}: {done.stderr[:300]}")
    return done.stdout


def compile_to_ir(source, includes):
    """The LLVM IR of one translation unit, at -O0 so nothing is inlined."""
    flags = [f"-I{d}" for d in includes]
    return run(
        ["clang", "-S", "-emit-llvm", "-O0", "-w", *flags, "-o", "-", source],
        allow_failure=False,
    )


def calls_on(line, caller, defined, edges):
    """Add every call this IR line makes to `edges`."""
    for callee in DIRECT_CALL.findall(line):
        if callee.startswith("llvm."):
            continue  # a compiler intrinsic is not a call anyone wrote
        callee = LIBC_ALIAS.sub("", callee)
        edges.add((caller, callee, "in_tree" if callee in defined else "outside"))
    tail = line.split("call")[-1].split("(")[0]
    if INDIRECT_CALL.search(line) and "@" not in tail:
        edges.add((caller, "<indirect>", "undetermined"))


def oracle_edges(ir, defined_in_tree):
    """What the compiler says: (caller, callee, kind) plus the defined set.

    `kind` is `in_tree` for a call to a function THE TREE defines — not the
    translation unit. muundo answers about a tree, and `example.c` calling
    `linenoiseHistoryAdd` reaches a definition in `linenoise.c` that this unit
    only declares. Judging per unit made those six calls look like errors and
    they are the tool being right.
    """
    defined = set(DEFINE.findall(ir)) | defined_in_tree
    declared = set(DECLARE.findall(ir))
    edges, caller = set(), None
    for line in ir.splitlines():
        found = DEFINE.match(line)
        if found:
            caller = found.group(1)
        elif line.startswith("}"):
            caller = None
        elif caller is not None:
            calls_on(line, caller, defined, edges)
    return edges, defined | declared


def muundo_edges(binary, root, source, lsp=None):
    """What muundo says about one file: (caller, callee, resolution)."""
    extra = ["--lsp", lsp, "--lsp-budget", "20000"] if lsp else []
    out = run([binary, "analyze", "--root", root, "--output", "compact"] + extra)
    report = json.loads(out)["data"]
    relative = os.path.relpath(source, root)
    edges = set()
    for edge in report["call_edges"]:
        if edge["file_path"] != relative:
            continue
        caller = edge["caller"].split("::")[-1]
        callee = edge["callee"].split("::")[-1]
        edges.add((caller, callee, edge.get("resolution") or "unclassified"))
    return edges


def macro_lines(source, includes):
    """Call names that appear only after preprocessing.

    A call written inside a macro is in the IR and not in the text, so it is
    neither the tool's fault nor the oracle's.
    """
    flags = [f"-I{d}" for d in includes]
    expanded = run(["clang", "-E", "-w", *flags, source], allow_failure=True)
    text = COMMENT.sub(" ", open(source, encoding="utf-8", errors="replace").read())
    names = set(re.findall(r"\b([A-Za-z_]\w*)\s*\(", expanded))
    written = set(re.findall(r"\b([A-Za-z_]\w*)\s*\(", text))
    return names - written


def classify_expected(expected, said_by_pair, from_macros):
    """Sort every call the compiler saw into one bucket each.

    `agreed` — same pair, same class. `honest` — the oracle says `outside` and
    muundo says `undetermined`, which is NOT an error: `free` arrives through
    `#include <stdlib.h>`, which muundo does not read, and a bare `cb()` on a
    local function pointer is written the same way. `macro` — muundo has no
    such call because a macro wrote it. `missing` and `wrong_class` are the two
    that are the tool's.
    """
    buckets = {k: [] for k in ("agreed", "wrong_class", "honest", "missing", "macro")}
    for caller, callee, kind in expected:
        mine = said_by_pair.get((caller, callee))
        if mine is None:
            where = "macro" if callee in from_macros else "missing"
            buckets[where].append((caller, callee, kind))
        elif mine == kind:
            buckets["agreed"].append((caller, callee, kind))
        elif kind == "outside" and mine == "undetermined":
            buckets["honest"].append((caller, callee, mine))
        else:
            buckets["wrong_class"].append((caller, callee, kind, mine))
    return buckets


def classify_extra(said_by_pair, known_pairs, compiled):
    """Calls muundo has and the compiler does not: (invented, inactive).

    A call whose CALLER is absent from `compiled` sits in a branch the
    preprocessor cut — `sdsTest` lives under `#if defined(SDS_TEST_MAIN)`, so
    clang never saw its 18 calls while muundo read them off the text. Counting
    those as inventions would score the tool wrong for reading what is written.
    """
    extra = [(a, b, k) for (a, b), k in said_by_pair.items() if (a, b) not in known_pairs]
    return [e for e in extra if e[0] in compiled], [e for e in extra if e[0] not in compiled]


def pattern_counts(wrong_class):
    """How many misclassifications of each `expected->got` shape.

    The whole distribution, not the eight shown: a shape that appears 174 times
    and one that appears once are different findings.
    """
    counts = {}
    for _, _, expected, got in wrong_class:
        key = f"{expected}->{got}"
        counts[key] = counts.get(key, 0) + 1
    return counts


def compare(oracle, said, from_macros, compiled):
    """Line up the two answers, and split the disagreements honestly."""
    # The oracle's indirect calls are counted as a class, not by name: an
    # indirect call has no name on either side.
    direct = {(a, b, k) for a, b, k in oracle if b != "<indirect>"}
    said_by_pair = {(a, b): k for a, b, k in said}
    found = classify_expected(direct, said_by_pair, from_macros)
    extra, inactive = classify_extra(
        said_by_pair, {(x, y) for x, y, _ in direct}, compiled
    )
    in_tree = [e for e in extra if e[2] == "in_tree"]
    return {
        "expected": len(direct),
        "agreed": len(found["agreed"]),
        "honest_undetermined": len(found["honest"]),
        "wrong_class": found["wrong_class"][:8],
        "wrong_class_count": len(found["wrong_class"]),
        "wrong_class_by_pattern": pattern_counts(found["wrong_class"]),
        "missing": found["missing"][:8],
        "missing_count": len(found["missing"]),
        "macro_only": len(found["macro"]),
        # Every pair a macro wrote, for the audit to say which macros: a count
        # alone says how many calls are out of reach, not why.
        "macro": found["macro"],
        "inactive_branch": len(inactive),
        "extra": in_tree[:8],
        "extra_in_tree": len(in_tree),
        "extra_other": len(extra) - len(in_tree),
        "indirect_in_ir": len(oracle) - len(direct),
    }


def defined_across(sources, includes):
    """Every function the WHOLE TREE defines, as the compiler sees them."""
    defined = set()
    for source in sources:
        try:
            defined |= set(DEFINE.findall(compile_to_ir(source, includes)))
        except RuntimeError:
            continue  # a unit that will not compile alone contributes nothing
    return defined


def measure_file(binary, root, source, includes, defined_in_tree, lsp=None):
    """One translation unit: clang's answer against muundo's."""
    ir = compile_to_ir(source, includes)
    oracle, _ = oracle_edges(ir, defined_in_tree)
    said = muundo_edges(binary, root, source, lsp)
    compiled = set(DEFINE.findall(ir))
    result = compare(oracle, said, macro_lines(source, includes), compiled)
    events = {key: [] for key in ("agreed", "missing", "wrong_class",
                                  "answer_confirmed", "answer_unconfirmed")}
    said_by_pair = {(a, b): kind for a, b, kind in said}
    for caller, callee, kind in sorted(oracle):
        if callee == "<indirect>":
            continue
        answer = said_by_pair.get((caller, callee))
        bucket = ("agreed" if answer == kind else
                  "missing" if answer in (None, "undetermined", "unresolved") else
                  "wrong_class")
        events[bucket].append(((caller, callee), (kind,), [(answer,)] if answer else []))
        # THE PAIR IS THIS ORACLE'S SITE, and it holds one answer: precision's
        # unit is that answer when it is `in_tree`. A pair clang never compiled
        # is `extra` and stays unjudged, as a site no oracle saw does elsewhere.
        if answer == "in_tree":
            verdict = "answer_confirmed" if kind == "in_tree" else "answer_unconfirmed"
            events[verdict].append(((caller, callee), answer))
    result["measurement"] = protocol.summarize(
        events, unit="caller_callee_pair_per_unit", target_domain="named_function_pair")
    result["file"] = os.path.relpath(source, root)
    return result


def totals_of(results):
    """The rates this oracle supports."""
    fields = (
        "expected", "agreed", "honest_undetermined", "wrong_class_count",
        "missing_count", "macro_only", "inactive_branch", "extra_in_tree",
        "extra_other", "indirect_in_ir",
    )
    totals = {name: sum(r[name] for r in results) for name in fields}
    totals["files"] = len(results)
    patterns = {}
    for result in results:
        for pattern, count in result.get("wrong_class_by_pattern", {}).items():
            patterns[pattern] = patterns.get(pattern, 0) + count
    totals["wrong_class_by_pattern"] = dict(
        sorted(patterns.items(), key=lambda kv: -kv[1])
    )
    claimed = totals["agreed"] + totals["wrong_class_count"] + totals["extra_in_tree"]
    totals["precision"] = round(totals["agreed"] / (claimed or 1), 4)
    totals["recall"] = round(totals["agreed"] / (totals["expected"] or 1), 4)
    # Of the calls muundo did not place, how many it SAID it could not place
    # rather than placing them wrongly. `None` when it placed them all: there
    # was nothing to be honest about, and 0.0 would read as the opposite.
    unplaced = totals["honest_undetermined"] + totals["wrong_class_count"]
    totals["honesty"] = (
        round(totals["honest_undetermined"] / unplaced, 4) if unplaced else None
    )
    return totals


def c_sources(root):
    """Every `.c` file under a tree, skipping the usual noise."""
    skip = {".git", "build", "target", "node_modules", "tests", "test"}
    found = []
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in skip and not d.startswith(".")]
        found += [os.path.join(base, f) for f in files if f.endswith(".c")]
    return sorted(found)


def an_amalgamation(source, sources):
    """Does this unit `#include` other `.c` files of the tree?

    lua's `onelua.c` includes every other source to build the interpreter as
    one unit. clang then reports every call of lua a second time, under
    `onelua.c`, where muundo — reading each function where it is written —
    has none of them: 3 558 of the 7 154 calls the oracle expected were these
    duplicates. Each call is measured once, in the file that writes it.
    """
    names = {os.path.basename(s) for s in sources}
    with open(source, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            match = re.match(r'\s*#\s*include\s+"([^"]+\.c)"', line)
            if match and os.path.basename(match.group(1)) in names:
                return True
    return False


def main():
    """Measure one C tree against clang and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--include", action="append", default=[])
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    args = parser.parse_args()

    binary = os.path.abspath(args.bin)
    root = os.path.abspath(args.root)
    includes = args.include or [root]
    sources = c_sources(root)
    defined_in_tree = defined_across(sources, includes)
    results = []
    for source in sources:
        if an_amalgamation(source, sources):
            continue
        try:
            results.append(measure_file(binary, root, source, includes, defined_in_tree, args.lsp))
        except Exception as error:  # a unit that will not compile alone
            results.append({"file": os.path.relpath(source, root), "error": str(error)[:160]})
    measured = [r for r in results if "error" not in r]
    measurement = protocol.combine(
        [r["measurement"] for r in measured],
        unit="caller_callee_pair_per_unit", target_domain="named_function_pair")
    measurement = protocol.build_scope(measurement, len(measured), len(results) - len(measured))
    measurement["indirect_pairs_excluded"] = sum(r["indirect_in_ir"] for r in measured)
    json.dump({"measurement": measurement, "totals": totals_of(measured),
               "files": results}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
