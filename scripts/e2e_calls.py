#!/usr/bin/env python3
"""Hold muundo's call edges to a bar, corpus by corpus, end to end.

Each corpus the manifest marks `"e2e": true` is analysed by the muundo binary
as a user runs it — `muundo analyze` on the checkout — and every edge is
compared with an oracle that does not read muundo: the compiler for Rust,
C, C++, Java, C# and Kotlin, `callgraph` for Go, the TypeScript checker for
the JavaScript family and ArkTS, GNAT's cross-references for Ada, a run of
the project's own test suite or the PyCG answers for Python, and a run of the
test suite under Xdebug for PHP. The bar is the manifest's `e2e` block:

| measure | what it says |
|---|---|
| `coverage` | of the calls the oracle places in the tree, the share muundo names right |
| `precision` | of the in-tree targets muundo placed at sites the oracle judged, the share it confirms (protocol v3: answers, not expectations) |
| `false_outside` | calls muundo says leave the tree, that the oracle saw land in it |

    scripts/corpus_fetch.py --only clap click cobra PyCG
    scripts/e2e_calls.py --bin target/release/muundo [--only NAME …] [--setup]

Every oracle compiles or runs the code it reads, so run this inside a
sandbox (MUUNDO_SANDBOX names it): `scripts/e2e_in_sandbox.sh BIN OUT.json [NAME …]` does, and says what
each toolchain needs there.

It exits 1 when one corpus misses the bar or cannot be measured, and prints
one line per corpus either way. `--json FILE` keeps every measurement.

`--stress` measures the corpora marked `"stress": true` instead — projects
chosen because they are hard: templates and overloads picked by type, code
written by derive macros. Each line says where it stands against the bar,
and the run exits 0 whatever they say: they are there to show where muundo
breaks, not to gate it.

**A Python corpus judged by its run RUNS ITS TEST SUITE.** `--setup` makes
the virtualenv the manifest's `setup` describes, beside the checkout, and
installs into it from the network; the run then executes the project's tests
with this account's rights. Point it at corpora read beforehand, inside a
container — the same warning `py_runtime_calls.py` gives.

**So does a PHP corpus.** `--setup` runs the manifest's `setup` in the
checkout — Composer installing the dependencies into `vendor/`, its scripts
and plugins off — and the run executes the test suite under Xdebug. The
figures in docs/MEASUREMENTS.md were recorded inside a gVisor
sandbox; `php_runtime_calls.py` says how.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
MANIFEST = HERE / "corpora.json"
BARS = ("coverage", "precision", "false_outside")


def run(args, cwd=None, env=None):
    """A command's standard output; a failure names the command and its end."""
    done = subprocess.run(args, capture_output=True, text=True, cwd=cwd, env=env)
    if done.returncode != 0:
        tail = (done.stderr or done.stdout)[-600:]
        raise RuntimeError(f"{' '.join(map(str, args[:3]))} … exited {done.returncode}: {tail}")
    return done.stdout


def last_json(output):
    """The JSON object a harness prints: the whole output, or its last line."""
    try:
        return json.loads(output)
    except json.JSONDecodeError:
        return json.loads(output.strip().splitlines()[-1])


def by_its_run(entry, tree, binary, setup):
    """Measure a Python corpus against what its own test suite called."""
    venv = f"{tree}-venv"
    python = os.path.join(venv, "bin", "python")
    if not os.path.exists(python):
        if not setup:
            raise RuntimeError(f"no environment at {venv}: rerun with --setup")
        for step in entry["setup"]:
            run([part.replace("{venv}", venv) for part in step], cwd=tree)
    calls = f"{tree}-calls.json"
    # ONE HASH SEED, so a set is iterated in the same order on every run: with
    # Python's random seed, tomlkit's expected calls moved by 17 between two
    # runs of the same code, and its coverage with them.
    env = dict(os.environ, PYTHONHASHSEED="0")
    run([python, str(HERE / "py_runtime_calls.py"), ".", calls, *entry["run"]], cwd=tree, env=env)
    return last_json(run([sys.executable, str(HERE / "corpus_python.py"), tree,
                          "--calls", calls, "--bin", binary]))


def by_its_php_run(entry, tree, binary, setup):
    """Measure a PHP corpus against what its own test suite called."""
    if not os.path.isdir(os.path.join(tree, "vendor")):
        if not setup:
            raise RuntimeError(f"no vendor/ in {tree}: rerun with --setup")
        for step in entry["setup"]:
            run(step, cwd=tree)
    calls = f"{tree}-calls.json"
    run([sys.executable, str(HERE / "php_runtime_calls.py"), tree, calls, *entry["run"]], cwd=tree)
    return last_json(run([sys.executable, str(HERE / "corpus_php.py"), tree, "--calls", calls,
                          "--tests", entry.get("tests", "tests"), "--bin", binary]))


def the_scope(entry, tree):
    """The tree muundo and the oracle read: the checkout, or — where the
    manifest names a `scope` — a copy holding only those directories, kept at
    their paths. A multiplatform Kotlin module is compiled for the JVM from
    `commonMain` and `jvmMain`; `jsMain`'s second `actual` of each `expect`
    would leave every call to one ambiguous."""
    if "scope" not in entry:
        return tree
    scope = f"{tree}-scope"
    if not os.path.isdir(scope):
        for part in entry["scope"]:
            shutil.copytree(os.path.join(tree, part), os.path.join(scope, part))
    return scope


def the_environment(entry, tree, scope):
    """What the oracle of this corpus needs set, and built, before it runs."""
    env = dict(os.environ)
    # A Rust workspace is compiled one package at a time: the manifest names it.
    if "package" in entry:
        env["MUUNDO_RUST_PACKAGE"] = entry["package"]
    cpp = entry.get("cpp", {})
    env["MUUNDO_CPP_CMAKE"] = " ".join(cpp.get("cmake", []))
    env["MUUNDO_CPP_VENDORED"] = " ".join(cpp.get("vendored", []))
    if entry["language"] == "kotlin":
        sys.path.insert(0, str(HERE))
        import corpus_kotlin
        kotlin = entry.get("kotlin", {})
        classes = f"{tree}-classes"
        if not any(f.endswith(".class") for _, _, fs in os.walk(classes) for f in fs):
            jars = corpus_kotlin.maven_jars(kotlin.get("jars", []), f"{tree}-jars")
            corpus_kotlin.compile_classes(scope, classes, kotlin.get("common", []),
                                          kotlin.get("args", []), jars)
        env["MUUNDO_KOTLIN_CLASSES"] = classes
    return env


def measured(entry, root, binary, setup):
    """One corpus's measurement, by the oracle its language has."""
    tree = os.path.join(root, entry["name"])
    if not os.path.isdir(tree):
        raise RuntimeError(f"{tree} is absent: scripts/corpus_fetch.py --only {entry['name']}")
    if entry.get("oracle") == "run":
        if entry["language"] == "php":
            return by_its_php_run(entry, tree, binary, setup)
        return by_its_run(entry, tree, binary, setup)
    scope = the_scope(entry, tree)
    env = the_environment(entry, tree, scope)
    return last_json(run([sys.executable, str(HERE / "corpus_score.py"),
                          entry["language"], scope, binary], env=env))


def coverage_of(measurement):
    """The coverage to hold to the bar, and what it was measured on.

    An oracle that compiled only some units — GNAT on ada-util builds 193 of
    223 — gives no coverage of the whole tree, only of the units it read. That
    is still a number to hold to the bar, said for what it is; skipping it
    would let the corpus pass on no measurement at all.
    """
    if measurement.get("coverage") is not None:
        return measurement["coverage"], ""
    observed = measurement.get("observed_coverage")
    if observed is None:
        return None, ""
    built, skipped = measurement.get("units_built"), measurement.get("units_skipped")
    on = f" (observed on {built} of {built + skipped} units)" if built is not None and skipped is not None else " (observed)"
    return observed, on


def misses(measurement, bar):
    """Which parts of the bar a measurement falls short of, in words."""
    found = []
    for name in BARS:
        got, wanted = measurement.get(name), bar[name]
        if name == "coverage":
            got = coverage_of(measurement)[0]
        if got is None:
            found.append(f"{name} not measured")
            continue
        short = got > wanted if name == "false_outside" else got < wanted
        if short:
            found.append(f"{name} {got} (bar {wanted})")
    return found


def judged(entry, bars, root, binary, setup, kept):
    """Measure one corpus, print its line, and say whether it holds the bar."""
    bar = {name: entry.get(name, bars[name]) for name in BARS}
    try:
        measurement = measured(entry, root, binary, setup)
    except (RuntimeError, ValueError, KeyError) as error:
        print(f"{entry['name']:<10} {entry['language']:<7} NOT MEASURED  {error}")
        return False
    kept[entry["name"]] = measurement
    short = misses(measurement, bar)
    verdict = "below the bar: " + ", ".join(short) if short else "holds"
    coverage, on = coverage_of(measurement)
    print(f"{entry['name']:<10} {entry['language']:<7} coverage {coverage}{on}"
          f"  precision {measurement.get('precision')}"
          f" ({measurement.get('answers_unconfirmed')} unconfirmed,"
          f" v2 {measurement.get('precision_matched')})"
          f"  false outside {measurement.get('false_outside')}  {verdict}")
    return not short


def corpus_root(given, doc):
    """Where the corpora live: `--root`, else MUUNDO_CORPUS_ROOT, else the manifest's."""
    return os.path.expanduser(given or os.environ.get("MUUNDO_CORPUS_ROOT") or doc["root"])


def main():
    """Measure each corpus of the suite and say which ones hold the bar."""
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", default="target/release/muundo")
    parser.add_argument("--root", default=None, help="where the corpora live")
    parser.add_argument("--only", nargs="+", default=[], help="corpus names")
    parser.add_argument("--setup", action="store_true",
                        help="make a Python corpus's environment, or install a PHP corpus's "
                             "dependencies, when it is missing")
    parser.add_argument("--json", help="write every measurement to this file")
    parser.add_argument("--stress", action="store_true",
                        help='measure the "stress" corpora instead, held to no bar')
    args = parser.parse_args()
    doc = json.loads(MANIFEST.read_text(encoding="utf-8"))
    root = corpus_root(args.root, doc)
    binary = os.path.abspath(args.bin)
    chosen = "stress" if args.stress else "e2e"
    suite = [e for e in doc["corpora"] if e.get(chosen) and (not args.only or e["name"] in args.only)]
    kept = {}
    held = [judged(entry, doc["e2e"], root, binary, args.setup, kept) for entry in suite]
    if args.json:
        Path(args.json).write_text(json.dumps(kept, indent=1) + "\n", encoding="utf-8")
    # A STRESS CORPUS IS A MEASUREMENT, NOT A GATE: it is there to be below.
    sys.exit(0 if args.stress or all(held) else 1)


if __name__ == "__main__":
    main()
