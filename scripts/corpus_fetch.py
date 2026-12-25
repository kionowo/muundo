#!/usr/bin/env python3
"""Restore every measured corpus at the revision it was measured at.

    scripts/corpus_fetch.py [--only NAME]... [--root DIR] [--check]

`scripts/corpora.json` names each corpus, where it comes from and the commit a
figure in `docs/MEASUREMENTS.md` was computed on. Without that pin a corpus is
whatever its default branch held on the day somebody cloned it, and a figure
that moves cannot be attributed to the engine: express read 86.3 % and then
92.0 % with no commit in between that measured it, and the question "the
engine or the corpus?" had no answer until both were fixed.

`--check` clones nothing. It says, for each corpus, whether the checkout under
the root is at the pinned revision — the thing to run before quoting a number.

The clone is shallow at the pinned commit, so a corpus costs what its tree
costs and not its history.
"""
import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
MANIFEST = HERE / "corpora.json"


def manifest():
    """The manifest, read fresh each call so a `--check` sees an edit."""
    with open(MANIFEST, encoding="utf-8") as handle:
        return json.load(handle)


def git(args, cwd=None):
    """Run git and hand back stdout; a failure is an exception with its stderr."""
    done = subprocess.run(["git"] + args, cwd=cwd, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)}: {done.stderr.strip()}")
    return done.stdout.strip()


def head_of(path):
    """The commit a checkout is at, or `None` where there is no checkout."""
    if not (Path(path) / ".git").exists():
        return None
    return git(["rev-parse", "HEAD"], cwd=path)


def fetch_one(entry, root):
    """Bring one corpus to its pinned revision, cloning it when it is absent.

    A checkout that exists at another revision is moved, not re-cloned: the
    pinned commit is fetched by hash, which every GitHub remote allows.
    """
    path = os.path.join(root, entry["name"])
    wanted = entry["revision"]
    if head_of(path) == wanted:
        state = "pinned"
    else:
        if head_of(path) is None:
            os.makedirs(root, exist_ok=True)
            git(["init", "-q", path])
            git(["remote", "add", "origin", entry["url"]], cwd=path)
        git(["fetch", "-q", "--depth", "1", "origin", wanted], cwd=path)
        git(["checkout", "-q", "--detach", "FETCH_HEAD"], cwd=path)
        state = "fetched"
    # A C++ tree whose CMake build needs its googletest submodule: without it
    # the configuration fails, and the oracle builds nothing.
    if entry.get("submodules"):
        git(["submodule", "update", "-q", "--init", "--depth", "1"], cwd=path)
    return state


def check_one(entry, root):
    """Say where a checkout stands against its pin, without touching it."""
    found = head_of(os.path.join(root, entry["name"]))
    if found is None:
        return "absent"
    return "pinned" if found == entry["revision"] else f"drifted to {found[:12]}"


def chosen(doc, names):
    """The manifest entries asked for, or every entry; an unknown name is an error."""
    entries = [e for e in doc["corpora"] if not names or e["name"] in names]
    unknown = set(names) - {e["name"] for e in entries}
    if unknown:
        sys.exit(f"not in {MANIFEST.name}: {', '.join(sorted(unknown))}")
    return entries


def main():
    """Fetch or check the corpora named, or all of them."""
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--only", nargs="+", action="extend", default=[],
                        help="corpus names from the manifest; repeatable")
    parser.add_argument("--root", default=None,
                        help="where the corpora live (default: the manifest's root)")
    parser.add_argument("--check", action="store_true",
                        help="report each checkout's revision against its pin; clone nothing")
    args = parser.parse_args()
    doc = manifest()
    root = os.path.expanduser(args.root or os.environ.get("MUUNDO_CORPUS_ROOT") or doc["root"])
    drifted = 0
    for entry in chosen(doc, args.only):
        state = check_one(entry, root) if args.check else fetch_one(entry, root)
        drifted += state != "pinned"
        print(f"{entry['name']:<12} {entry['revision'][:12]}  {state}")
    sys.exit(1 if args.check and drifted else 0)


if __name__ == "__main__":
    main()
