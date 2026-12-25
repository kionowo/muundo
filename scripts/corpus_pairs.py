#!/usr/bin/env python3
"""How much of the call graph does each tool find? muundo beside another, on
one oracle.

The other harnesses key a call by its SITE — a file and a line — because that
is what debug info gives and it needs no names. A second tool may not record
sites at all: graft's wiring graph holds `gen_stat calls gen_type` with no line
anywhere. So this one compares what both CAN express, which is the **pair**:
the declaration a call is made FROM and the declaration it reaches.

    (caller file, caller line) -> (target file, target line)

Both ends are positions, so no name is matched between two vocabularies. A
tool's answer is a SPAN at each end and the oracle's is a line, and a pair
matches when each line falls inside the corresponding span — the same rule
`corpus_rust.covers` uses, for the same reason: a compiler names the line a
function's name is on and a tool names where its declaration starts.

# What is counted, and what is not

**Recall** is the question. Of the pairs the compiler compiled, how many does
the tool have? That is the number that says whether "find every caller of this"
can be answered.

**A pair the oracle does not have is NOT counted as wrong.** The debug-info
oracles see only what was compiled — a generic nobody instantiates is not in
the object at all — so a tool may hold a real pair the oracle cannot confirm.
Those are reported apart, as `unconfirmed`.

# Two more, measured when named

**A SCIP index** (`--scip`, with `--rust-analyzer` to write one) says which
declaration each name refers to, and where each declaration's whole span
is. It holds no notion of a call, so every reference to a function from
inside another counts as a pair, a function passed by name included.

**CodeQL** (`--codeql`) answers `scripts/codeql/rust/calls.ql`: each call's
static target, from its own type inference, and the callable it is written in.

Usage:
    scripts/corpus_pairs.py <crate> --oracle rust [--package NAME] [--graphify BIN]
        [--scip BIN --rust-analyzer BIN] [--codeql BIN]
"""

import argparse
import csv
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)

SPAN = re.compile(r"^L(\d+)-L(\d+)$")


def run(args, cwd=None):
    """A command, its output, and a failure that names the command."""
    done = subprocess.run(args, capture_output=True, text=True, cwd=cwd)
    if done.returncode != 0:
        raise RuntimeError(f"{args[0]} exited {done.returncode}: {done.stderr[-300:]}")
    return done.stdout


def rust_oracle_pairs(crate, package, target_dir):
    """`{((caller file, line), (target file, line))}` for what rustc compiled,
    and `{(file, line)}` of every function this crate's objects hold.

    Only pairs whose BOTH ends are written in this crate: a call into the
    standard library has no second end any tool could name.
    """
    path = ir.emit_ir(crate, target_dir, package)
    with open(path, encoding="utf-8", errors="replace") as handle:
        text = handle.read()
    subprograms, locations = ir.debug_tables(text, os.path.realpath(crate))
    defined = dict(ir.DEFINE.findall(text))
    pairs = set()
    for body in text.split("\ndefine ")[1:]:
        head, _, rest = body.partition("\n")
        named = re.match(r"[^@]*@([A-Za-z_$.][\w$.]*)", head)
        if named is None:
            continue
        caller = subprograms.get(defined.get(named.group(1)))
        if caller is None:
            continue
        for callee, _ in ir.CALL.findall(rest.split("\n}")[0]):
            if callee.startswith(("llvm.", "rust_eh_")):
                continue
            target = subprograms.get(defined.get(callee))
            if target is not None and target != caller:
                pairs.add((caller, target))
    del locations
    held = {subprograms.get(at) for at in defined.values()} - {None}
    return below_the_attributes(pairs, crate), {below(at, crate, {}) for at in held}


def below_the_attributes(pairs, crate):
    """A derived impl's target line, moved to the item it decorates.

    rustc files `Clone::clone` for `#[derive(Clone)] pub struct Id` on the
    ATTRIBUTE's line, where no declaration starts; the struct the derive
    writes code for begins below its attributes and doc comments. The same
    normalisation as `corpus_rust.below_the_attributes`.
    """
    lines = {}
    return {(caller, below(target, crate, lines)) for caller, target in pairs}


def below(where, crate, lines):
    """One `(file, line)` moved past the attributes and doc comments on it;
    `lines` keeps each file read once."""
    path, line = where
    if path not in lines:
        with open(os.path.join(crate, path), encoding="utf-8", errors="replace") as handle:
            lines[path] = handle.read().splitlines()
    written = lines[path]
    while 0 < line <= len(written) and written[line - 1].lstrip().startswith(("#[", "///", "//!")):
        line += 1
    return path, line


def java_oracle_pairs(root, work):
    """The same, from javac: `scripts/java_callgraph` prints where the call is
    made from and where the member it reaches is written."""
    import corpus_java  # noqa: PLC0415  (only this branch needs it)

    out = os.path.join(work, "java-pairs.jsonl")
    os.makedirs(work, exist_ok=True)
    corpus_java.oracle_edges(root, None, out)
    pairs = set()
    with open(out, encoding="utf-8") as handle:
        for row in handle:
            call = json.loads(row)
            if call["target"] is None or call["callerLine"] < 0 or call["targetLine"] < 0:
                continue
            target = os.path.realpath(call["target"])
            if not target.startswith(root + os.sep):
                continue
            caller = (os.path.relpath(os.path.realpath(call["file"]), root), call["callerLine"])
            reached = (os.path.relpath(target, root), call["targetLine"])
            if caller != reached:
                pairs.add((caller, reached))
    return pairs


def spans_by_qualified_name(report):
    """`qualified name -> [(file, start, end)]` for every declaration muundo has.

    A LIST, not one span. Java's `Gson` declares `fromJson` eight times and
    muundo names all eight `Gson.java::Gson::fromJson` — its qualified name
    does not carry a signature. Keeping the last one picked an overload at
    random and called the answer wrong 1 375 times on gson, while the
    site-keyed harness, which already offers every position a name designates,
    found one wrong target in 8 748.
    """
    where = {}
    for entity in report["entities"]:
        where.setdefault(entity["qualified_name"], []).append(
            (
                entity["file_path"],
                entity["line_number"],
                entity.get("end_line") or entity["line_number"],
            )
        )
    return where


def named(spans, edge):
    """The one declaration `declaration_line` names among those sharing the
    callee's name — an overload, or one `impl From` of several — and all of
    them where the edge names none."""
    line = edge.get("declaration_line")
    if line is None:
        return spans
    return [s for s in spans if s[1] <= line <= s[2]]


def around(spans, edge):
    """The declarations of the caller's name that hold the call: one of five
    `fn from` of a type, not the five."""
    line = edge.get("line_number")
    if line is None:
        return spans
    holding = [s for s in spans if s[0] == edge.get("file_path") and s[1] <= line <= s[2]]
    return holding or spans


def muundo_pairs(binary, root, unique=False):
    """The pairs muundo holds, each end a SPAN."""
    extra = ["--bind-unique-names"] if unique else []
    report = json.loads(
        run([binary, "analyze", "--root", root, "--output", "compact"] + extra)
    )["data"]
    where = spans_by_qualified_name(report)
    answers = set()
    for edge in report["call_edges"]:
        caller = tuple(sorted(around(where.get(edge["caller"], ()), edge)))
        target = tuple(sorted(named(where.get(edge["callee"], ()), edge)))
        if caller and target and caller != target:
            answers.add((caller, target))
    return answers


def graft_pairs(root):
    """The pairs graft holds, each end a SPAN.

    `graft build` writes `graft/.graph/wiring.json`: nodes carry a path and a
    span, edges carry `calls` between node ids. No line anywhere, which is why
    this harness compares pairs.
    """
    run(["graft", "build", root])
    with open(os.path.join(root, "graft", ".graph", "wiring.json"), encoding="utf-8") as handle:
        graph = json.load(handle)
    where = {}
    for node in graph["nodes"]:
        found = SPAN.match(node.get("span") or "")
        if found and node.get("path"):
            where[node["id"]] = (node["path"], int(found.group(1)), int(found.group(2)))
    answers = set()
    for edge in graph["edges"]:
        if edge.get("relation") != "calls":
            continue
        caller, target = where.get(edge["source"]), where.get(edge["target"])
        if caller is not None and target is not None and caller != target:
            answers.add(((caller,), (target,)))
    return answers


def graphify_pairs(root, binary):
    """The pairs graphify holds, each end a SPAN.

    `graphify update` writes `graphify-out/graph.json`: nodes carry a file and
    the line they start on, `calls` links carry both ends. A node has no end
    line, so its span is the line it starts on and the three after it — enough
    to reach a function's name past its attributes or its doc comment, and too
    short to reach the next function's.
    """
    run([binary, "update", root], cwd=root)
    with open(os.path.join(root, "graphify-out", "graph.json"), encoding="utf-8") as handle:
        graph = json.load(handle)
    where = {}
    for node in graph["nodes"]:
        found = re.match(r"^L(\d+)", node.get("source_location") or "")
        if found and node.get("source_file"):
            line = int(found.group(1))
            where[node["id"]] = (node["source_file"], line, line + 3)
    answers = set()
    for link in graph["links"]:
        if link.get("relation") != "calls":
            continue
        caller, target = where.get(link["source"]), where.get(link["target"])
        if caller is not None and target is not None and caller != target:
            answers.add(((caller,), (target,)))
    return answers


def scip_pairs(root, scip, rust_analyzer, work):
    """The pairs a SCIP index holds, each end a SPAN.

    A function is a symbol ending in `().`; its definition carries the range
    of the whole declaration. A reference to one, written inside another
    function's span — the innermost — is a pair. A reference at the very
    place something is defined (an `impl` naming the trait method it
    implements) is not.
    """
    index = os.path.join(work, "index.scip")
    os.makedirs(work, exist_ok=True)
    run([rust_analyzer, "scip", root, "--output", index])
    documents = json.loads(run([scip, "print", "--json", index]))["documents"]
    defined, functions, at_definition, references = scip_functions(documents)
    answers = set()
    for path, place, symbol in references:
        if (path, tuple(place)) in at_definition or symbol not in defined:
            continue
        line = place[0] + 1
        holding = [s for s in functions.get(path, ()) if s[1] <= line <= s[2]]
        if not holding:
            continue
        caller = (min(holding, key=lambda s: s[2] - s[1]),)
        target = tuple(sorted(defined[symbol]))
        if caller != target:
            answers.add((caller, target))
    return answers


def scip_functions(documents):
    """What an index says of functions: each symbol's spans, each file's
    spans, the places a definition is written, and every reference."""

    def lines(r):
        """A 0-based SCIP range as 1-based first and last lines."""
        return r[0] + 1, (r[2] if len(r) == 4 else r[0]) + 1

    defined, functions, at_definition, references = {}, {}, set(), []
    for doc in documents:
        path = doc["relative_path"]
        for o in doc.get("occurrences", []):
            symbol = o.get("symbol", "")
            if not symbol.endswith(")."):
                continue
            if not o.get("symbol_roles", 0) & 1:
                references.append((path, o["range"], symbol))
                continue
            at_definition.add((path, tuple(o["range"])))
            if o.get("enclosing_range"):
                span = (path, *lines(o["enclosing_range"]))
                defined.setdefault(symbol, []).append(span)
                functions.setdefault(path, []).append(span)
    return defined, functions, at_definition, references


def codeql_pairs(root, codeql, work):
    """The pairs CodeQL resolves, each end a SPAN: the callable a call is
    written in and the function its static target is."""
    db = os.path.join(work, "codeql-db")
    query = os.path.join(os.path.dirname(os.path.abspath(__file__)), "codeql", "rust", "calls.ql")
    run([codeql, "database", "create", db, "--language=rust", "--source-root", root,
         "--overwrite", "--threads", "2", "-q"])
    run([codeql, "query", "run", "-J-Xmx6g", "--threads", "2", "--database", db,
         "-o", f"{db}.bqrs", "-q", query])
    rows = run([codeql, "bqrs", "decode", "--format=csv", "--no-titles", f"{db}.bqrs"])
    answers = set()
    for file, start, end, target_file, target_start, target_end in csv.reader(rows.splitlines()):
        caller = ((file, int(start), int(end)),)
        target = ((target_file, int(target_start), int(target_end)),)
        if file and target_file and caller != target:
            answers.add((caller, target))
    return answers


def holds(spans, line):
    """Does ONE of the declarations this answer denotes contain that line?

    An answer is a SET at each end, because a tool may not be able to say
    which of several same-named declarations it means: muundo names all eight
    of Java's `Gson::fromJson` alike, since its qualified name carries no
    signature. graft names one. Counting the cross product instead would
    multiply one answer into sixty-four and score it sixty-four times.
    """
    return any(s[0] == line[0] and s[1] <= line[1] <= s[2] for s in spans)


def score(pairs, oracle, held=None):
    """`(found, unconfirmed, contradicted)` for one tool.

    `contradicted` is the honest half of `unconfirmed`. A pair claimed FROM a
    function the compiler compiled, to a target it never compiled a call to, is
    one the compiler contradicts: every call a compiled body makes is in its
    object. A pair from a function the compiler never compiled — a generic
    nobody instantiates — is merely unconfirmed, and says nothing. So is a
    pair to a function this crate's objects do not hold: `clap_builder` calls
    `RawArgs::next`, which `clap_lex` compiles, so the call is not in the
    oracle. `held` lists the functions compiled; without it, those the oracle
    names at either end.
    """
    found = {w for w in oracle if any(covers_pair(p, w) for p in pairs)}
    compiled = {w[0] for w in oracle}
    held = held or compiled | {w[1] for w in oracle}
    extra = [p for p in pairs if not any(covers_pair(p, w) for w in oracle)]
    return found, len(extra), sum(1 for p in extra if both_compiled(p, compiled, held))


def both_compiled(pair, callers, held):
    """Is the pair FROM a function that was compiled TO one that was?"""
    return any(holds(pair[0], c) for c in callers) and any(holds(pair[1], h) for h in held)


def spans_of(where, name):
    """Every declaration one qualified name designates."""
    return tuple(sorted(where.get(name, ())))


def covers_pair(pair, wanted):
    """Does this tool's pair of spans hold the compiler's pair of lines?"""
    return holds(pair[0], wanted[0]) and holds(pair[1], wanted[1])


def scored(name, pairs, oracle, held=None):
    """One more tool's four numbers, under its name."""
    found, extra, against = score(pairs, oracle, held)
    return {
        f"{name}_found": len(found),
        f"{name}_recall": round(len(found) / len(oracle), 4) if oracle else None,
        f"{name}_unconfirmed": extra,
        f"{name}_contradicted": against,
    }


def main():
    """Measure both tools against one oracle and print it as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--oracle", default="rust", choices=("rust", "java"))
    parser.add_argument("--package", default=None)
    parser.add_argument("--target-dir", default="/tmp/muundo-pairs")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument(
        "--graphify",
        metavar="BIN",
        default=None,
        help="also measure graphify, run from this executable",
    )
    parser.add_argument("--scip", metavar="BIN", default=None, help="also measure a SCIP index, read with this scip CLI")
    parser.add_argument("--rust-analyzer", metavar="BIN", default="rust-analyzer", help="what writes the SCIP index")
    parser.add_argument("--codeql", metavar="BIN", default=None, help="also measure CodeQL")
    parser.add_argument(
        "--bind-unique-names",
        action="store_true",
        help="ask muundo for the rule this harness exists to judge",
    )
    args = parser.parse_args()

    root = os.path.realpath(args.tree)
    oracle, held = (
        rust_oracle_pairs(root, args.package, os.path.abspath(args.target_dir))
        if args.oracle == "rust"
        else (java_oracle_pairs(root, os.path.abspath(args.target_dir)), None)
    )
    mine, mine_extra, mine_against = score(
        muundo_pairs(os.path.abspath(args.bin), root, args.bind_unique_names), oracle, held
    )
    theirs, theirs_extra, theirs_against = score(graft_pairs(root), oracle, held)
    work = os.path.abspath(args.target_dir)
    also = {}
    for name, pairs in (
        ("graphify", args.graphify and (lambda: graphify_pairs(root, args.graphify))),
        ("scip", args.scip and (lambda: scip_pairs(root, args.scip, args.rust_analyzer, work))),
        ("codeql", args.codeql and (lambda: codeql_pairs(root, args.codeql, work))),
    ):
        if pairs:
            also.update(scored(name, pairs(), oracle, held))
    json.dump(
        {
            "oracle_pairs": len(oracle),
            "muundo_found": len(mine),
            "muundo_recall": round(len(mine) / len(oracle), 4) if oracle else None,
            "muundo_unconfirmed": mine_extra,
            "muundo_contradicted": mine_against,
            "graft_found": len(theirs),
            "graft_recall": round(len(theirs) / len(oracle), 4) if oracle else None,
            "graft_unconfirmed": theirs_extra,
            "graft_contradicted": theirs_against,
            "only_muundo": len(mine - theirs),
            "only_graft": len(theirs - mine),
            **also,
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
