"""What the binding answers about a report once it has one.

`load_report`, `verify`, `diff` and `check_architecture` are the engine's own
functions — the ones the command line, the HTTP server and MCP call — so these
tests check the binding hands them through faithfully: a report object or its
JSON, a verdict as a `dict`, and a refusal as `MuundoError` ending in its code.
`module_selections` is the record of which `go.mod` governs each directory of
Go source, which a Python caller could not see before.

Run with: `pytest python/muundo/tests/test_reports.py`
Requires: the compiled extension module (`maturin develop` / installed wheel).
"""

from __future__ import annotations

import importlib.util
import json
import os

import pytest


def _extension_present() -> bool:
    try:
        return importlib.util.find_spec("muundo.muundo") is not None
    except (ImportError, ValueError):
        return True


_REQUIRE_EXTENSION = bool(
    os.environ.get("MUUNDO_REQUIRE_EXTENSION")
    or os.environ.get("MUUNDO_TEST_WORKSPACE_ROOT")
)

try:
    from muundo import (
        MuundoAnalyzer,
        MuundoError,
        check_architecture,
        diff,
        load_report,
        verify,
    )
except ImportError:
    if _REQUIRE_EXTENSION or _extension_present():
        raise
    pytest.skip(
        "muundo extension not built; run `maturin develop` first",
        allow_module_level=True,
    )


DECLARATION = """version = 1
[[container]]
name = "web"
paths = ["web/**"]
[[container]]
name = "db"
paths = ["db/**"]
[[rule]]
id = "web-keeps-off-the-db"
from = "web"
to = "db"
allowed = false
"""


def _tree(root, uses_db):
    (root / "web").mkdir(parents=True, exist_ok=True)
    (root / "db").mkdir(parents=True, exist_ok=True)
    (root / "db" / "store.py").write_text("def load():\n    return 1\n", encoding="utf-8")
    page = (
        "from db.store import load\n\n\ndef show():\n    return load()\n"
        if uses_db
        else "def show():\n    return 1\n"
    )
    (root / "web" / "page.py").write_text(page, encoding="utf-8")
    return root


def test_a_report_reads_back_from_its_json(tmp_path):
    report = MuundoAnalyzer(str(_tree(tmp_path, True))).analyze()
    again = load_report(report.to_json())
    assert again.repository_name == report.repository_name
    assert len(list(again.entities)) == len(list(report.entities))
    assert json.loads(again.to_json())["snapshot_id"] == json.loads(report.to_json())["snapshot_id"]


def test_plain_analysis_names_no_program(tmp_path):
    """Only a program built on muundo names itself; muundo and this module do not."""
    report = MuundoAnalyzer(str(_tree(tmp_path, True))).analyze()
    assert report.provenance.program is None
    assert "program" not in json.loads(report.to_json())["analyzer_provenance"]


def test_a_report_made_by_a_program_names_it(tmp_path):
    """`analyzer_provenance.program` read back from JSON is exposed, details included."""
    document = json.loads(MuundoAnalyzer(str(_tree(tmp_path, True))).analyze().to_json())
    document["analyzer_provenance"]["program"] = {
        "name": "my-analyzer",
        "version": "1.0.0",
        "details": {"application": "Ledger"},
    }
    program = load_report(json.dumps(document)).provenance.program
    assert program is not None
    assert (program.name, program.version) == ("my-analyzer", "1.0.0")
    assert program.details == {"application": "Ledger"}

    # `details` is absent from the JSON when the program records nothing.
    document["analyzer_provenance"]["program"] = {"name": "my-analyzer", "version": "1.0.0"}
    assert load_report(json.dumps(document)).provenance.program.details == {}


def test_verify_answers_whether_the_tree_moved(tmp_path):
    root = _tree(tmp_path, True)
    report = MuundoAnalyzer(str(root)).analyze()
    assert verify(report, str(root))["verified"] is True
    assert verify(report.to_json(), str(root))["verified"] is True, "the JSON works as well"
    (root / "db" / "store.py").write_text("def load():\n    return 2\n", encoding="utf-8")
    assert verify(report, str(root))["verified"] is False, "a moved tree is an answer"


def test_verify_refuses_what_is_not_a_report(tmp_path):
    with pytest.raises(MuundoError, match=r"\(invalid_report\)$"):
        verify('{"not": "a report"}', str(tmp_path))
    with pytest.raises(ValueError):
        verify(42, str(tmp_path))


def test_a_diff_names_the_dependency_a_change_adds(tmp_path):
    before = MuundoAnalyzer(str(_tree(tmp_path / "before", False))).analyze()
    after = MuundoAnalyzer(str(_tree(tmp_path / "after", True))).analyze()
    plain = diff(before, after)
    assert "architecture" not in plain
    change = diff(before, after, declaration=DECLARATION, format="toml")["architecture"]
    assert (change["verdict_before"], change["verdict_after"]) == ("held", "violated")
    pair = change["pairs"][0]
    assert (pair["from"], pair["to"], pair["before"], pair["after"]) == ("web", "db", 0, 2)
    assert change["forbidden_added"] == 2
    with pytest.raises(ValueError):
        diff(before, after, declaration=DECLARATION)


def test_a_diff_is_kept_within_the_bytes_asked(tmp_path):
    before = MuundoAnalyzer(str(_tree(tmp_path / "before", False))).analyze()
    after_root = _tree(tmp_path / "after", True)
    for n in range(20):
        (after_root / "web" / f"view_{n}.py").write_text(
            f"def view_{n}():\n    return {n}\n", encoding="utf-8"
        )
    after = MuundoAnalyzer(str(after_root)).analyze()
    whole = len(json.dumps(diff(before, after), separators=(",", ":")))
    limit = whole * 2 // 3
    fitted = diff(before, after, max_bytes=limit)
    assert len(json.dumps(fitted, separators=(",", ":"))) <= limit
    assert fitted["fitted_to_bytes"]["limit"] == limit
    assert "fitted_to_bytes" not in diff(before, after, max_bytes=whole * 2)
    with pytest.raises(MuundoError, match=r"\(answer_too_large\)$"):
        diff(before, after, max_bytes=10)


def test_the_architecture_is_checked_and_drawn(tmp_path):
    report = MuundoAnalyzer(str(_tree(tmp_path, True))).analyze()
    verdict = check_architecture(report, DECLARATION, "toml", draw="mermaid")
    assert verdict["verdict"] == "violated"
    assert verdict["rules"][0]["violations_total"] == 2
    assert "muundo_observed+muundo_violated" in verdict["diagram"]
    with pytest.raises(MuundoError, match=r"\(invalid_declaration\)$"):
        check_architecture(report, "version = 2", "toml")
    with pytest.raises(MuundoError, match=r"\(not_drawable\)$"):
        check_architecture(report, DECLARATION, "toml", draw="structurizr")
    with pytest.raises(ValueError):
        check_architecture(report, DECLARATION, "docx")


def test_the_go_mod_that_governs_each_directory_is_visible(tmp_path):
    (tmp_path / "go.mod").write_text("module example.com/depot\n\ngo 1.21\n", encoding="utf-8")
    (tmp_path / "web").mkdir()
    (tmp_path / "web" / "page.go").write_text("package web\n\nfunc Title() string { return \"\" }\n", encoding="utf-8")
    report = MuundoAnalyzer(str(tmp_path)).analyze()
    selections = list(report.module_selections)
    assert selections, "a directory of Go source records the go.mod it found"
    assert tuple(report.module_selections_view()) == tuple(selections)
    assert list(MuundoAnalyzer(str(_tree(tmp_path / "py", True))).analyze().module_selections) == []
