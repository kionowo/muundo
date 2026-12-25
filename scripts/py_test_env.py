#!/usr/bin/env python3
"""Make a Python corpus's test environment without running any of its code.

    scripts/py_test_env.py NAME [NAME …] [--root DIR]

The manifest's `setup` installs a corpus with `pip install -e .`, which runs
the project's build backend — code from the network, outside any sandbox. This
makes the same environment, `<tree>-venv` beside the checkout, by steps that
run nothing the corpus wrote:

* the dependencies its `pyproject.toml` declares, and the packages its
  `setup` names besides the project itself, from binary wheels only
  (`--only-binary=:all:`), so no `setup.py` is run;
* a `.pth` file putting the project's source on the path — `src/` where it
  has one, the checkout otherwise — which is what an editable install does;
* the install metadata `importlib.metadata` reads, written from the
  `[project]` table of its `pyproject.toml`: click asks for its own version.

The test suite then runs in a sandbox: scripts/e2e_in_sandbox.sh.
Downloading wheels needs the network, so this runs outside it.
"""

import argparse
import json
import os
import pathlib
import subprocess
import sys
import tomllib

HERE = pathlib.Path(__file__).resolve().parent


def packages_of(setup):
    """The packages a manifest `setup` installs besides the project itself."""
    wanted = []
    for step in setup:
        if "install" not in step:
            continue
        wanted += [part for part in step[step.index("install") + 1:]
                   if not part.startswith("-") and part != "."]
    return wanted


def project_of(tree):
    """The `[project]` table of the corpus's `pyproject.toml`."""
    return tomllib.loads((tree / "pyproject.toml").read_text(encoding="utf-8")).get("project", {})


def metadata_of(tree):
    """`(name, version)` from the `[project]` table; a version the project
    computes at build time is written `0`."""
    project = project_of(tree)
    return project["name"], project.get("version", "0")


def make(tree, packages):
    """The environment at `<tree>-venv`, as the module docstring says."""
    venv = pathlib.Path(f"{tree}-venv")
    subprocess.run([sys.executable, "-m", "venv", str(venv)], check=True)
    python = venv / "bin" / "python"
    subprocess.run([str(python), "-m", "pip", "install", "-q", "--only-binary=:all:", *packages],
                   check=True)
    purelib = subprocess.run([str(python), "-c",
                              "import sysconfig; print(sysconfig.get_paths()['purelib'])"],
                             capture_output=True, text=True, check=True).stdout.strip()
    site = pathlib.Path(purelib)
    source = tree / "src" if (tree / "src").is_dir() else tree
    (site / "_corpus_tree.pth").write_text(f"{source.resolve()}\n", encoding="utf-8")
    name, version = metadata_of(tree)
    info = site / f"{name.replace('-', '_')}-{version}.dist-info"
    info.mkdir(exist_ok=True)
    (info / "METADATA").write_text(f"Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n",
                                encoding="utf-8")
    (info / "RECORD").write_text("", encoding="utf-8")
    return venv


def main():
    """Make each named corpus's environment."""
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("names", nargs="+")
    parser.add_argument("--root", default=None, help="where the corpora live")
    args = parser.parse_args()
    manifest = json.loads((HERE / "corpora.json").read_text(encoding="utf-8"))
    root = pathlib.Path(os.path.expanduser(args.root or os.environ.get("MUUNDO_CORPUS_ROOT") or manifest["root"]))
    entries = {entry["name"]: entry for entry in manifest["corpora"]}
    for name in args.names:
        entry = entries[name]
        tree = root / name
        wanted = project_of(tree).get("dependencies", []) + packages_of(entry.get("setup", []))
        venv = make(tree, wanted)
        print(f"{name}: {venv}")


if __name__ == "__main__":
    main()
