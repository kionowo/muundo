"""Guard against testing a STALE extension — the trap this suite fell into.

Run from the repository root, pytest puts `python/` on `sys.path`, so
`import muundo` resolves to the SOURCE package `python/muundo/` and picks up
whatever `muundo.cpython-*.so` a past `maturin develop` left inside it. That
file can be hours old. The suite then passes or fails against a binary that no
longer matches `python/src/lib.rs`, and every verdict is about the wrong build
— a fix looks unapplied, a regression looks fixed.

CI does not hit this: it installs the wheel and runs from a scratch directory
where no source package shadows it. Locally the two ways out are the same two
this file names in its message.

Checked here rather than in each test, because a stale binary invalidates the
whole session, not one case.
"""

from __future__ import annotations

import os
import pathlib

import pytest


def _find_source_tree(start: pathlib.Path) -> pathlib.Path | None:
    """The muundo checkout above `start`, recognised by what it contains."""
    for candidate in start.parents:
        if (candidate / "python" / "src").is_dir() and (candidate / "core" / "src").is_dir():
            return candidate
    return None


def _newest_source_mtime(repo: pathlib.Path) -> float | None:
    """When the extension's own sources last changed, or None if absent."""
    roots = [repo / "python" / "src", repo / "core" / "src"]
    newest: float | None = None
    for root in roots:
        if not root.is_dir():
            continue
        for rs in root.rglob("*.rs"):
            m = rs.stat().st_mtime
            if newest is None or m > newest:
                newest = m
    return newest


def pytest_sessionstart(session: pytest.Session) -> None:
    # Skip entirely when the extension is not importable: the suite's own
    # import guard already decides what that means.
    try:
        import muundo
    except ImportError:
        return

    ext = next(
        (
            p
            for p in pathlib.Path(muundo.__file__).parent.glob("muundo.*.so")
        ),
        None,
    )
    if ext is None:  # a pure-python stub, or a platform naming this differently
        return

    # Find the source tree by SHAPE, not by counting parents. CI copies this
    # file to a scratch directory, where counting raised IndexError and took
    # the whole session down — a guard that breaks the run it is meant to
    # protect. No source tree above us simply means there is nothing to
    # compare against.
    repo = _find_source_tree(pathlib.Path(__file__).resolve())
    if repo is None:
        return
    newest = _newest_source_mtime(repo)
    if newest is None:
        return

    if ext.stat().st_mtime < newest:
        raise pytest.UsageError(
            f"the imported muundo extension is OLDER than its sources:\n"
            f"  extension : {ext}  ({_stamp(ext.stat().st_mtime)})\n"
            f"  newest .rs: {_stamp(newest)}\n"
            f"\n"
            f"Every result below would be about a build that no longer "
            f"matches the code.\n"
            f"\n"
            f"Rebuild in place — `maturin develop` needs an ACTIVE virtualenv "
            f"and refuses without one:\n"
            f"    . .venv/bin/activate && maturin develop -m python/Cargo.toml\n"
            f"\n"
            f"Or test the installed wheel from outside the source tree, which "
            f"is what CI does and what no shadowing can affect:\n"
            f"    maturin build -m python/Cargo.toml\n"
            f"    pip install --force-reinstall target/wheels/muundo-*.whl\n"
            f"    cp -r python/muundo/tests /tmp/t && cd /tmp/t && pytest tests/"
        )


def _stamp(mtime: float) -> str:
    import datetime

    return datetime.datetime.fromtimestamp(mtime).strftime("%Y-%m-%d %H:%M:%S")
