#!/usr/bin/env python3
"""Are the ArkTS call edges right? The TypeScript checker is the oracle — for
the files it can read.

ArkTS is TypeScript plus nine node kinds, and one of them, ArkUI's declarative
body, the TypeScript grammar cannot read at all:

    build() { Column() { Text(this.name).fontSize(18); } }

So the checker is given a copy of the tree with `.ets` renamed to `.ts`, and
ONLY the files that parse with no syntax error are read back. In a HarmonyOS
application that is the models, the services and the utilities — everything
that is not a screen. The screens are covered by the probes instead.

    NODE_PATH=<where typescript is> scripts/corpus_arkts.py <tree>

muundo is asked about the ORIGINAL tree, with its own ArkTS grammar, and the
file names are mapped back. What each call expects of it is what the
TypeScript harness expects — see `corpus_ts.py`.
"""

import argparse
import corpus_protocol as protocol
import json
import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)


def as_typescript(source, work):
    """A copy of the tree with every `.ets` renamed `.ts`.

    Returns the set of files that WERE renamed, relative to the tree and with
    their new names. A HarmonyOS application is a mix — OpenHarmony's photos
    app is 157 `.ts` beside 131 `.ets` — so mapping every `.ts` back would
    rename 157 files that were never `.ets`, and muundo's answer about
    `utils/Log.ts` was compared with the checker's about `utils/Log.ets`.
    A name already taken by a real `.ts` is left alone.
    """
    if os.path.exists(work):
        shutil.rmtree(work)
    shutil.copytree(source, work, symlinks=True)
    renamed = set()
    for directory, _, files in os.walk(work):
        for name in files:
            if not name.endswith(".ets"):
                continue
            at = os.path.join(directory, name)
            now = at[: -len(".ets")] + ".ts"
            if os.path.exists(now):
                continue
            os.rename(at, now)
            renamed.add(os.path.relpath(now, work))
    return renamed


def oracle_edges(work, root, script, renamed):
    """`{(file, line, name): {targets}}`, keyed by the ORIGINAL `.ets` names.

    `.ts` and `.tsx` only: a HarmonyOS project ships a MINIFIED `hvigor`
    wrapper as JavaScript, and a whole build system on one line is 1 000 calls
    at line 1 that nobody wrote.
    """
    done = subprocess.run(
        ["node", script, work, ".ts", ".tsx", "--clean-only"],
        capture_output=True, text=True, timeout=3600,
    )
    if done.returncode != 0:
        raise RuntimeError(f"the checker failed: {done.stderr[-400:]}")
    sites = {}
    for row in done.stdout.splitlines():
        call = json.loads(row)
        key = (back_to_ets(call["file"], renamed), call["line"], call["name"])
        sites.setdefault(key, set()).add(target_of(call, work, renamed))
    return sites


def target_of(call, work, renamed):
    """One call's expected answer, placed against the RENAMED copy and then
    named the way muundo named it.

    The checker prints an absolute path, and it is a path inside the copy: made
    relative to the original tree it came out as `../../photos-as-ts/…`, which
    matched nothing and made every one of 1 601 sites a wrong target.
    """
    if call["target"] is None:
        return ("unknown",)
    if not call.get("targetOwned"):
        return ("outside",)
    inside = os.path.relpath(os.path.realpath(call["target"]), os.path.realpath(work))
    return ("in_tree", back_to_ets(inside, renamed), call["targetLine"])


def back_to_ets(path, renamed):
    """`view/Page.ts` → `view/Page.ets`, for the files this harness renamed."""
    return path[: -len(".ts")] + ".ets" if path in renamed else path


def main():
    """Measure one ArkTS tree against the TypeScript checker."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument("--only", default=None, help="one rule family (placed_by)")
    parser.add_argument("--work", default=None, help="where to put the renamed copy")
    parser.add_argument(
        "--checker",
        default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "ts_callgraph.js"),
    )
    args = parser.parse_args()

    root = os.path.abspath(args.tree)
    work = args.work or root.rstrip("/") + "-as-ts"
    renamed = as_typescript(root, work)
    oracle = oracle_edges(work, root, args.checker, renamed)
    aliases = {}
    said, declarations = ir.muundo_answer(
        os.path.abspath(args.bin),
        root,
        args.lsp,
        by_name=True,
        only={args.only} if args.only else None,
        aliases=aliases,
    )
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations,
                       aliases=aliases)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"] + counts["wrong_target"]
    unplaced = counts["honest"] + counts["wrong_class"] + counts["wrong_target"]
    json.dump(
        {
            "measurement": dict(protocol.summarize(
                found, unit="file_line_name_target_set", target_domain="declared_symbol"),
                oracle_scope="TypeScript-parseable files; ArkUI excluded"),
            "call_sites_in_checker": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "wrong_target_sample": found["wrong_target"][:6],
            "missing_sample": found["missing"][:4],
            # Every row, as the TypeScript harness gives it: a sample says
            # what kinds of miss there are, not how many of each.
            "comparison": found,
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
