#!/usr/bin/env python3
"""The PyCG micro-benchmark, asked of muundo, graft, graphify, CodeQL and a
SCIP index alike.

PyCG's ground truth is a set of (caller, callee) pairs per case, in dotted
names (`main.MyClass.func`, `main` for module code), written by hand and
complete for the tree. muundo is read with `corpus_calls.py`'s own
normalisation; graft and graphify name a node by file and line, which `ast`
turns into the same dotted name. A call to a class is a call to its
`__init__`, for every tool. Each case is copied first, because the tools
write into the tree they read.

    scripts/corpus_calls_versus.py PyCG/micro-benchmark/snippets \\
        --bin target/release/muundo --graft --graphify <graphify executable> \\
        --codeql <codeql executable> --scip-python <scip-python> --scip <scip>

Each other tool is measured only when named. graft lists files through git,
so each copy is made a repository.

CodeQL is asked which function each call may run (`viableCallable`, what its
data flow uses) by `codeql/python/calls.ql`; a SCIP index says which
declaration each name refers to, and holds no notion of a call, so a
reference counts only where this script's own `ast` sees a call written: the
name a call expression ends in, or a decorator. Both are given that help;
the scope a call is written in is found the same way for every tool.
"""

import argparse
import ast
import csv
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_calls as cc  # noqa: E402

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("cases", help="a directory of cases, each with callgraph.json")
parser.add_argument("--bin", default="./target/release/muundo")
parser.add_argument("--graft", action="store_true", help="also measure graft, from the PATH")
parser.add_argument("--graphify", default=None, metavar="BIN")
parser.add_argument("--codeql", default=None, metavar="BIN")
parser.add_argument("--scip-python", default=None, metavar="BIN")
parser.add_argument("--scip", default=None, metavar="BIN", help="the scip CLI, which reads an index")
parser.add_argument("--work", default=None, help="where the copies go (a fresh temporary directory)")
args = parser.parse_args()
MUUNDO, GRAPHIFY = os.path.abspath(args.bin), args.graphify
ROOT = os.path.join(args.work or tempfile.mkdtemp(prefix="muundo-versus-"), "cases")
shutil.copytree(args.cases, ROOT)


def index(case):
    """Per file: every def and class as (start, end, dotted name, kind, own __init__)."""
    found = {}
    for folder, _, files in os.walk(case):
        if "/graft" in folder or "graphify-out" in folder:
            continue
        for f in files:
            if not f.endswith(".py"):
                continue
            path = os.path.relpath(os.path.join(folder, f), case)
            module = path.removesuffix("/__init__.py").removesuffix(".py").replace("/", ".")
            rows = [(1, 10**9, module, "module", None)]
            try:
                tree = ast.parse(open(os.path.join(case, path), encoding="utf-8").read())
            except SyntaxError:
                continue

            def walk(node, prefix):
                """Record each def and class under `node`, named below `prefix`."""
                for child in ast.iter_child_nodes(node):
                    if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                        name = f"{prefix}.{child.name}"
                        start = min([child.lineno] + [d.lineno for d in child.decorator_list])
                        kind = "class" if isinstance(child, ast.ClassDef) else "def"
                        init = None
                        if kind == "class" and any(
                            isinstance(b, (ast.FunctionDef, ast.AsyncFunctionDef)) and b.name == "__init__"
                            for b in child.body
                        ):
                            init = f"{name}.__init__"
                        rows.append((start, child.end_lineno, name, kind, init))
                        walk(child, name)

            walk(tree, module)
            found[path] = rows
    return found


def name_at(idx, path, line, name=None):
    """The innermost def or class of `path` holding `line`, by name when given."""
    best = None
    for start, end, dotted, kind, init in idx.get(path, ()):
        if name and kind != "module" and dotted.rsplit(".", 1)[-1] != name:
            continue
        if start <= line <= end and (best is None or end - start < best[1] - best[0]):
            best = (start, end, dotted, kind, init)
    return best


def module_of(idx, path):
    """The module row of a file: what code written at its top level is."""
    rows = idx.get(path)
    return rows[0] if rows else None


def as_callee(row):
    """What a call reaching `row` reaches in PyCG's terms: a function, or a
    class's own `__init__`; `None` for a module or a class without one."""
    if row is None:
        return None
    _, _, dotted, kind, init = row
    if kind == "class":
        return init
    return dotted if kind == "def" else None


def call_sites(case):
    """`{(path, line, column)}` where a call names what it calls: the last
    name of the called expression, and each decorator's."""
    sites = set()
    for path in index(case):
        try:
            tree = ast.parse(open(os.path.join(case, path), encoding="utf-8").read())
        except SyntaxError:
            continue
        for node in ast.walk(tree):
            heads = []
            if isinstance(node, ast.Call):
                heads.append(node.func)
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                heads.extend(node.decorator_list)
            for head in heads:
                if isinstance(head, ast.Call):
                    head = head.func
                if isinstance(head, ast.Name):
                    sites.add((path, head.lineno, head.col_offset))
                elif isinstance(head, ast.Attribute):
                    sites.add((path, head.end_lineno, head.end_col_offset - len(head.attr)))
    return sites


def scip_documents(case):
    """The documents of the SCIP index scip-python writes for a case; none
    where it could write no index."""
    with open(f"{case}/scip-env.json", "w", encoding="utf-8") as handle:
        handle.write("[]")
    subprocess.run(
        [args.scip_python, "index", ".", "--project-name", "case",
         # Without it the version is read from git, and a repository with no
         # commit (graft's copy) stops the indexer with an empty index.
         "--project-version", "0", "--environment", "scip-env.json", "--output", "index.scip"],
        cwd=case, capture_output=True, timeout=600,
    )
    printed = subprocess.run(
        [args.scip, "print", "--json", "index.scip"], cwd=case, capture_output=True, timeout=600
    )
    if printed.returncode != 0:
        return []
    # An index scip-python could not write holds no document: no answer.
    return json.loads(printed.stdout).get("documents", [])


def scip_pairs(case, idx):
    """A SCIP index's references written where a call is, as dotted pairs."""
    documents = scip_documents(case)
    defined = {}
    for doc in documents:
        for o in doc.get("occurrences", []):
            if o.get("symbol_roles", 0) & 1:
                defined[o["symbol"]] = (doc["relative_path"], o["range"][0] + 1)
    found = set()
    for path, line, symbol in scip_references_at_calls(case, documents):
        target = defined.get(symbol)
        caller = name_at(idx, path, line) or module_of(idx, path)
        callee = target and as_callee(name_at(idx, target[0], target[1]))
        if caller and callee:
            found.add((caller[2], callee))
    return found


def scip_references_at_calls(case, documents):
    """`(path, line, symbol)` for each reference written where a call names
    what it calls."""
    sites = call_sites(case)
    for doc in documents:
        path = doc["relative_path"]
        for o in doc.get("occurrences", []):
            line, column = o["range"][0] + 1, o["range"][1]
            if not o.get("symbol_roles", 0) & 1 and (path, line, column) in sites:
                yield path, line, o["symbol"]


QUERY = os.path.join(os.path.dirname(os.path.abspath(__file__)), "codeql", "python", "calls.ql")


def codeql_pairs(case, idx):
    """CodeQL's resolved calls — each call site and the function it may
    run — as dotted pairs."""
    db = f"{case}.codeql-db"
    subprocess.run(
        [args.codeql, "database", "create", db, "--language=python", "--source-root", case,
         "--overwrite", "-q"],
        capture_output=True, timeout=1200,
    )
    subprocess.run(
        [args.codeql, "query", "run", "-J-Xmx4g", "--threads", "2", "--database", db,
         "-o", f"{db}.bqrs", "-q", QUERY],
        capture_output=True, timeout=1200,
    )
    decoded = subprocess.run(
        [args.codeql, "bqrs", "decode", "--format=csv", "--no-titles", f"{db}.bqrs"],
        capture_output=True, text=True, timeout=600,
    )
    found = set()
    for path, line, target_path, target_line, name in csv.reader(decoded.stdout.splitlines()):
        caller = name_at(idx, path, int(line)) or module_of(idx, path)
        callee = as_callee(name_at(idx, target_path, int(target_line), name))
        if caller and callee:
            found.add((caller[2], callee))
    return found


def graft_pairs(case, idx, which):
    """graft's `calls` edges of the given confidences, as dotted pairs."""
    # graft lists files through git; a case outside any repository has none.
    if not os.path.isdir(f"{case}/.git"):
        subprocess.run(["git", "init", "-q"], cwd=case, check=True)
    subprocess.run(["graft", "build", "."], cwd=case, capture_output=True, timeout=600)
    g = json.load(open(f"{case}/graft/.graph/wiring.json", encoding="utf-8"))
    nodes = {n["id"]: n for n in g["nodes"]}

    def place(node):
        """The def, class or module a graft node is."""
        if node["kind"] == "file":
            return module_of(idx, node["path"])
        m = re.match(r"L(\d+)", node.get("span") or "")
        return m and name_at(idx, node["path"], int(m.group(1)), node["name"].split(".")[-1])

    found = set()
    for e in g["edges"]:
        if e["relation"] != "calls" or e.get("confidence") not in which:
            continue
        s, t = nodes.get(e["source"]), nodes.get(e["target"])
        a, b = (place(s), place(t)) if s and t else (None, None)
        if a and as_callee(b):
            found.add((a[2], as_callee(b)))
    return found


def graphify_pairs(case, idx, which):
    """graphify's `calls` links of the given confidences, as dotted pairs."""
    subprocess.run([GRAPHIFY, "update", "."], cwd=case, capture_output=True, timeout=600)
    g = json.load(open(f"{case}/graphify-out/graph.json", encoding="utf-8"))
    nodes = {n["id"]: n for n in g["nodes"]}

    def place(node):
        """The def, class or module a graphify node is."""
        m = re.match(r"L(\d+)", node.get("source_location") or "")
        path = node.get("source_file")
        if not m or not path:
            return None
        label = re.sub(r"[().]", "", node.get("label", ""))
        if label.endswith(".py") or label == os.path.basename(path):
            return module_of(idx, path)
        return name_at(idx, path, int(m.group(1)), label)

    found = set()
    for e in g["links"]:
        if e["relation"] != "calls" or e.get("confidence") not in which:
            continue
        s, t = nodes.get(e["source"]), nodes.get(e["target"])
        a, b = (place(s), place(t)) if s and t else (None, None)
        if a and as_callee(b):
            found.add((a[2], as_callee(b)))
    return found


totals = {}


def add(tool, mine, expected):
    """Count one case's right, wrong and missed pairs for one tool."""
    t = totals.setdefault(tool, [0, 0, 0])
    t[0] += len(mine & expected)
    t[1] += len(mine - expected)
    t[2] += len(expected - mine)


cases = sorted(cc.cases_under(ROOT))
for case in cases:
    expected = cc.expected_edges(case)
    idx = index(case)
    report = cc.muundo_report(MUUNDO, case)
    add("muundo", cc.muundo_edges(report)[0], expected)
    if args.graft:
        add("graft (extracted)", graft_pairs(case, idx, {"extracted"}), expected)
        add("graft (extracted + inferred)", graft_pairs(case, idx, {"extracted", "inferred"}), expected)
    if args.graphify:
        add("graphify (EXTRACTED)", graphify_pairs(case, idx, {"EXTRACTED"}), expected)
        add("graphify (EXTRACTED + INFERRED)", graphify_pairs(case, idx, {"EXTRACTED", "INFERRED"}), expected)
    if args.codeql:
        add("CodeQL (viableCallable)", codeql_pairs(case, idx), expected)
    if args.scip_python and args.scip:
        add("SCIP (scip-python)", scip_pairs(case, idx), expected)

print(f"{len(cases)} cases")
for tool, (right, wrong, missed) in totals.items():
    precision = right / (right + wrong) if right + wrong else 0.0
    recall = right / (right + missed) if right + missed else 0.0
    print(f"{tool:34s} right {right:4d}  wrong {wrong:4d}  missed {missed:4d}"
          f"  precision {precision:.3f}  recall {recall:.3f}")
