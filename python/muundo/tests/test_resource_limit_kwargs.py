"""Tests for the resource-limit kwargs on `MuundoAnalyzer`.

The Python binding used to hardcode `AnalyzeOptions::default()` for the
resource limits, so a host (an orchestrator, CI) could not configure them — a repo
over the 512 MiB default just errored with no recourse from Python, and the
`MUUNDO_MAX_TOTAL_BYTES` / `MUUNDO_MAX_FILE_COUNT` env vars (read only by the
CLI/direct-Rust path) had no effect on the binding.

These tests pin the new behaviour: `max_total_bytes` / `max_file_count` /
`max_file_size` are optional constructor kwargs that override the engine
defaults. Crossing the byte / file-count ceiling stays a hard `MuundoError`
(fail-closed) — a global resource breach truncates to a non-deterministic
subset, so it is refused, not served partial.

Run with: `pytest python/muundo/tests/test_resource_limit_kwargs.py`
Requires: the compiled extension module (`maturin develop` / installed wheel).
"""

from __future__ import annotations

import importlib.util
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
    from muundo import MuundoAnalyzer, MuundoError
except ImportError:
    if _REQUIRE_EXTENSION or _extension_present():
        raise
    pytest.skip(
        "muundo extension not built; run `maturin develop` first",
        allow_module_level=True,
    )


@pytest.fixture()
def repo(tmp_path):
    for i in range(3):
        (tmp_path / f"m{i}.py").write_text(f"def f{i}():\n    return {i}\n", encoding="utf-8")
    return str(tmp_path)


def test_default_limits_analyze_full(repo):
    rep = MuundoAnalyzer(repo).analyze()
    assert len(list(rep.entities or [])) == 3


def test_max_file_count_is_honoured(repo):
    # Ceiling below the file count -> hard error (fail-closed), not partial.
    with pytest.raises(MuundoError) as exc:
        MuundoAnalyzer(repo, max_file_count=1).analyze()
    assert "max_file_count" in str(exc.value)


def test_max_total_bytes_is_honoured(repo):
    with pytest.raises(MuundoError) as exc:
        MuundoAnalyzer(repo, max_total_bytes=5).analyze()
    assert "max_total_bytes" in str(exc.value)


def test_generous_limits_analyze_full(repo):
    rep = MuundoAnalyzer(
        repo, max_file_count=1000, max_total_bytes=10_000_000
    ).analyze()
    assert len(list(rep.entities or [])) == 3


def test_kwargs_are_keyword_only_and_optional(repo):
    # Positional signature stays (root, languages, ts_stateflow_strategy);
    # the limits are additional optional kwargs.
    rep = MuundoAnalyzer(repo, ["python"], None, max_file_size=1_000_000).analyze()
    assert len(list(rep.entities or [])) == 3


def test_source_files_with_status_reports_skips_and_completeness(repo):
    # A generous walk: everything admitted, nothing skipped, complete.
    files, notes, skipped, is_complete = MuundoAnalyzer(repo).source_files_with_status()
    assert len(files) == 3
    assert notes == []
    assert list(skipped) == []
    assert is_complete is True


def test_source_files_with_status_surfaces_an_oversized_skip(repo):
    # A tiny per-file cap skips every file — surfaced, not dropped, and the
    # listing says it is incomplete. The skips used to vanish here.
    files, notes, skipped, is_complete = MuundoAnalyzer(
        repo, max_file_size=1
    ).source_files_with_status()
    assert files == []
    assert notes == [], "a per-file skip is not a walker error"
    assert is_complete is False
    assert len(list(skipped)) >= 1
    assert any(s.reason_code == "file_too_large" for s in skipped), (
        f"the oversized file is surfaced with its reason code: "
        f"{[s.reason_code for s in skipped]}"
    )


def test_source_files_with_status_refuses_an_unknown_language_filter(repo):
    # A filter a full analysis rejects must not be silently accepted here.
    with pytest.raises(MuundoError):
        MuundoAnalyzer(repo, ["nonsense"]).source_files_with_status()


def test_source_files_returns_the_set_when_the_walk_is_complete(repo):
    # The bare listing is for the common case: every file admitted, so the
    # returned set IS the whole tree and can be trusted as a cache key.
    files = MuundoAnalyzer(repo).source_files()
    assert len(files) == 3
    assert files == sorted(files), "paths come back sorted"


def test_source_files_raises_when_the_listing_is_incomplete(repo):
    # A tiny per-file cap skips every file. The bare listing has no field for
    # "some files were left out", so returning a silent subset would let a
    # digest keyed on it match a stale cache entry — it raises instead. The
    # caller who wants the partial set uses source_files_with_status().
    with pytest.raises(MuundoError) as exc:
        MuundoAnalyzer(repo, max_file_size=1).source_files()
    message = str(exc.value).lower()
    assert "incomplete" in message
    assert "source_files_with_status" in message, (
        "the refusal points at the API that returns the partial set + reasons"
    )


def test_max_call_text_bytes_reads_a_file_in_part(tmp_path):
    # Each call of a chain keeps the whole chain before it; a small budget is
    # spent part way, and the file is named as read in part.
    chain = "".join(f".step({i})" for i in range(50))
    (tmp_path / "b.py").write_text(f"def make(b):\n    return b{chain}\n", encoding="utf-8")
    rep = MuundoAnalyzer(str(tmp_path), max_call_text_bytes=200).analyze()
    notes = [n for n in rep.partial_analysis if n.stage == "call_text_budget"]
    assert [n.file for n in notes] == ["b.py"]
    whole = MuundoAnalyzer(str(tmp_path)).analyze()
    assert [n for n in whole.partial_analysis if n.stage == "call_text_budget"] == []
