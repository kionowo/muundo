"""What an analyzer keeps between analyses changes how long one takes, never
what it reports.

`MuundoAnalyzer(..., cache=True)` — the default — keeps what each file says
about itself and what each call was resolved to, and gives a full report
whose every input is unchanged again rather than analysing. Each case here
compares that against `cache=False`, which analyses from nothing.

Run with: `pytest python/muundo/tests/test_cache_between_analyses.py`
Requires: the compiled extension module (`maturin develop`).
"""

from __future__ import annotations

import json
import os
import pathlib

import pytest

try:
    from muundo import MuundoAnalyzer
except ImportError:
    if os.environ.get("MUUNDO_REQUIRE_EXTENSION") or os.environ.get("MUUNDO_TEST_WORKSPACE_ROOT"):
        raise
    pytest.skip("muundo extension not built; run `maturin develop` first", allow_module_level=True)


def _tree(root: pathlib.Path) -> pathlib.Path:
    """A small tree: one module calling another's function."""
    (root / "pkg").mkdir(parents=True)
    (root / "pkg" / "__init__.py").write_text("", encoding="utf-8")
    (root / "pkg" / "helpers.py").write_text("def helper(x):\n    return x + 1\n", encoding="utf-8")
    (root / "pkg" / "main.py").write_text(
        "from pkg.helpers import helper\n\n\ndef run():\n    return helper(1)\n",
        encoding="utf-8",
    )
    return root


def _report(root: pathlib.Path, cache: bool) -> dict:
    """The full report of `root`, without the time it was made."""
    report = json.loads(MuundoAnalyzer(str(root), cache=cache).to_json())
    report["extracted_at"] = None
    report["analyzer_provenance"]["analyzed_at"] = None
    return report


def test_a_report_through_the_cache_is_the_report_from_nothing(tmp_path):
    root = _tree(tmp_path / "tree")
    fresh = _report(root, cache=False)
    assert _report(root, cache=True) == fresh, "the first analysis through the cache"
    assert _report(root, cache=True) == fresh, "the report given again"


def test_an_edit_is_in_the_next_report(tmp_path):
    root = _tree(tmp_path / "tree")
    before = _report(root, cache=True)
    _report(root, cache=True)
    (root / "pkg" / "helpers.py").write_text(
        "def helper(x):\n    return x + 1\n\n\ndef other():\n    return 2\n",
        encoding="utf-8",
    )
    after = _report(root, cache=True)
    assert after != before, "the edit is not in the report"
    assert after == _report(root, cache=False)
