"""Regression tests for `MuundoAnalyzer` caching behaviour.

Multiple method calls on the same analyzer instance must reuse a single
underlying analysis result, not re-parse the codebase each time. The cache
is tied to the instance's immutable options; callers wanting a fresh
analysis construct a new analyzer.

Run with: `pytest python/muundo/tests/test_analyzer_cache.py`
Requires: the compiled extension module (`maturin develop`).
"""

from __future__ import annotations

import datetime
import importlib.util
import os
import time

import pytest

# Decide whether the compiled extension is PRESENT independently of WHERE it
# lives. The old check globbed for `muundo*.so` beside `__file__` in the
# SOURCE tree — which is empty when the wheel is INSTALLED into site-packages
# (the CI path). A broken installed wheel then hit the `_EXT_PRESENT = False`
# branch and SKIPPED, so the job passed while testing nothing.
#
# `importlib.util.find_spec` locates the extension module (`muundo.muundo`)
# wherever it is installed — editable (`maturin develop`) or wheel. If it is
# found, the extension is present and an `ImportError` is a BROKEN BUILD that
# must fail, never a skip.
def _extension_present() -> bool:
    try:
        return importlib.util.find_spec("muundo.muundo") is not None
    except (ImportError, ValueError):
        # A partially-installed `muundo` package can raise while resolving the
        # submodule spec — treat that as "present but broken", not "absent".
        return True


# A CI run that set up the environment on purpose must NEVER be allowed to skip
# — a skip there is a silent green. Either signal marks "the extension is
# expected": the workspace-root override the CI job passes, or an explicit flag.
_REQUIRE_EXTENSION = bool(
    os.environ.get("MUUNDO_REQUIRE_EXTENSION")
    or os.environ.get("MUUNDO_TEST_WORKSPACE_ROOT")
)

try:
    from muundo import MuundoAnalyzer
except ImportError:
    if _REQUIRE_EXTENSION or _extension_present():
        raise  # installed/expected but broken → do not mask it with a skip
    pytest.skip(
        "muundo extension not built; run `maturin develop` first",
        allow_module_level=True,
    )


def _workspace_root() -> str:
    # CI installs the wheel and runs this file from a scratch dir, so the
    # source-tree-relative path below is wrong there — honor an explicit
    # override first. Locally (run in-tree), the relative path still holds.
    env = os.environ.get("MUUNDO_TEST_WORKSPACE_ROOT")
    if env:
        return env
    here = os.path.dirname(os.path.abspath(__file__))
    # python/muundo/tests -> python/muundo -> python -> muundo workspace
    return os.path.abspath(os.path.join(here, "..", "..", ".."))


def test_is_analyzed_flips_after_first_call():
    analyzer = MuundoAnalyzer(_workspace_root(), ["rs"])
    assert analyzer.is_analyzed() is False
    _ = analyzer.analyze()
    assert analyzer.is_analyzed() is True


def test_repeated_calls_do_not_reanalyze():
    """Second call must be dramatically faster than the first because the
    cached report is reused rather than re-computed."""
    analyzer = MuundoAnalyzer(_workspace_root(), ["rs"])

    t0 = time.perf_counter()
    _ = analyzer.analyze()
    cold = time.perf_counter() - t0

    # Warm calls read straight from the cached report — no re-parse. `to_json`
    # is deliberately EXCLUDED from this measurement: it re-serialises the whole
    # report to a JSON string on every call by design (an O(N) cost unrelated to
    # the analysis cache), which would otherwise dominate the warm timing and
    # mask what this test asserts — that the codebase is not re-parsed.
    t1 = time.perf_counter()
    _ = analyzer.analyze()
    _ = analyzer.fragility()
    _ = analyzer.hotspots(5)
    warm = time.perf_counter() - t1

    # Warm reuses the cache: it must be at least an order of magnitude
    # faster than cold. A generous 5x threshold tolerates CI noise while
    # still failing if the cache regresses.
    assert warm * 5 < cold, (
        f"cached calls re-ran analysis: cold={cold:.3f}s warm={warm:.3f}s"
    )

    # The serialisation path still works — just not part of the cache timing.
    assert analyzer.to_json()


def test_concurrent_first_callers_do_not_deadlock_and_agree():
    """Many threads hitting a fresh analyzer simultaneously must (1) not
    deadlock — the single-flight lock releases the GIL while waiting, so a
    waiter never blocks the thread that released the GIL to analyse — and (2)
    all observe the one cached report. Single-flight (analyse runs exactly once)
    is guaranteed by the double-checked lock; this guards the GIL-safe locking
    and concurrency contract against regressions."""
    import threading

    analyzer = MuundoAnalyzer(_workspace_root(), ["rs"])
    n = 8
    barrier = threading.Barrier(n)
    scores: list[float | None] = [None] * n
    errors: list[BaseException | None] = [None] * n

    def worker(i: int) -> None:
        try:
            barrier.wait(timeout=30)
            scores[i] = analyzer.analyze().fragility.score
        except BaseException as exc:  # noqa: BLE001
            errors[i] = exc

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(n)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=60)

    assert not any(t.is_alive() for t in threads), "threads deadlocked on the init lock"
    assert all(e is None for e in errors), f"worker errors: {errors}"
    assert len(set(scores)) == 1, f"threads saw inconsistent reports: {scores}"
    assert analyzer.is_analyzed() is True


def test_repeated_analyze_returns_the_same_object():
    """analyze() memoises the built report as a refcounted handle, so repeated
    calls return the SAME Python object (identity), not a freshly rebuilt clone.
    Guards the round-2 #9 optimisation against regression."""
    analyzer = MuundoAnalyzer(_workspace_root(), ["rs"])
    first = analyzer.analyze()
    second = analyzer.analyze()
    assert first is second, "analyze() must return the memoised report object"


def test_cross_method_calls_share_identical_report():
    """Every method pulls from the same cached report, so their payloads
    must be consistent across calls — fragility from `.fragility()` must
    equal fragility from `.analyze().fragility`."""
    analyzer = MuundoAnalyzer(_workspace_root(), ["rs"])
    report = analyzer.analyze()
    frag = analyzer.fragility()
    assert frag.score == report.fragility.score
    assert frag.level == report.fragility.level


def test_large_report_properties_keep_native_container_types():
    """The report collections keep their PUBLIC Python container contract: native
    list / dict / set (not tuple / mappingproxy / frozenset). The expensive
    element/value objects are cached internally; each access returns a fresh
    shallow copy, so reading them repeatedly does not re-analyze."""
    analyzer = MuundoAnalyzer(_workspace_root(), ["rs"])
    report = analyzer.analyze()

    list_props = [
        "entities",
        "dependencies",
        "call_edges",
        "hotspots",
        "bridge_nodes",
        "state_flow_points",
        "advisory_points",
        "skipped_files",
        "partial_analysis",
        "config_inputs",
        "config_selections",
    ]
    for prop in list_props:
        assert isinstance(getattr(report, prop), list), f"{prop} must stay a list"
    for prop in ["metrics_by_entity", "metadata", "file_hashes", "module_use_def_chains"]:
        assert isinstance(getattr(report, prop), dict), f"{prop} must stay a dict"
    assert isinstance(report.reachable_from_entry, set), "reachable_from_entry must stay a set"

    # Reading the collections repeatedly must not trigger a re-analysis.
    for _ in range(5):
        _ = report.entities
        _ = report.metrics_by_entity
    assert analyzer.is_analyzed() is True


def test_returned_containers_are_isolated_from_the_cache():
    """A caller mutating a returned container (the OUTER list/dict/set) must not
    affect the cache or any subsequent read of the same property — each access
    returns a fresh shallow copy. No changed concrete type and no shared
    outer-container identity are required. Guards the round-11 #2 fix."""
    report = MuundoAnalyzer(_workspace_root(), ["rs"]).analyze()

    # list property: append does not leak.
    n = len(report.entities)
    got = report.entities
    got.append("INJECTED")
    assert len(got) == n + 1, "the returned list is a real, mutable list"
    assert len(report.entities) == n, "mutation must not affect a subsequent read"

    # dict property: item assignment does not leak.
    report.metrics_by_entity["INJECTED"] = 1
    assert "INJECTED" not in report.metrics_by_entity, "dict mutation must not leak"

    # set property: add does not leak.
    report.reachable_from_entry.add("INJECTED")
    assert "INJECTED" not in report.reachable_from_entry, "set mutation must not leak"


def test_inner_module_chain_list_is_isolated_from_the_cache():
    """`module_use_def_chains` is a cached dict whose VALUES are lists (a nested
    mutable container). Mutating an inner value list must not corrupt the cache or
    a subsequent read — every nesting level is recursively isolated. Guards the
    round-12 #2 fix. Uses Python sources so the map is populated."""
    report = MuundoAnalyzer(_workspace_root(), ["rs", "py"]).analyze()
    chains = report.module_use_def_chains
    assert isinstance(chains, dict) and chains, "need a populated dict-of-lists"

    key = next(iter(chains))
    inner = chains[key]
    assert isinstance(inner, list), "inner chain value must be a native list"
    n = len(inner)

    # Mutate the INNER list, then re-read the property from scratch.
    inner.append("INJECTED")
    assert len(inner) == n + 1, "the inner list is a real, mutable list"
    reread = report.module_use_def_chains[key]
    assert len(reread) == n, "inner-list mutation must not leak into the cache"


def test_metadata_dict_and_nested_containers_are_isolated():
    """The cached `metadata` mapping is returned as a fresh, recursively isolated
    dict: mutating it — or a nested dict/list placed inside the returned copy —
    cannot reach the cache. (Report-level `metadata` is empty in current analyses,
    so this exercises the same recursive isolation the module-chain test proves on
    real nested data.)"""
    report = MuundoAnalyzer(_workspace_root(), ["rs"]).analyze()
    assert isinstance(report.metadata, dict)

    # Outer mutation: adding a nested value must not appear on a subsequent read.
    report.metadata["INJECTED"] = {"inner": [1, 2, 3]}
    assert "INJECTED" not in report.metadata, "metadata dict must be an isolated copy"

    # And each access is a distinct object (fresh copy), not the shared master.
    assert report.metadata is not report.metadata


def test_immutable_views_are_constant_time_and_do_not_rebuild():
    """The opt-in *_view() getters return a deeply-immutable snapshot built once
    and reused (same object every call) — O(1) to obtain, unlike the copying
    getters. Guards the round-14 #8 zero-copy view API."""
    import time

    analyzer = MuundoAnalyzer(_workspace_root(), ["rs", "py"])
    report = analyzer.analyze()

    # Views are immutable native-ish snapshots (tuple / read-only mapping).
    assert isinstance(report.entities_view(), tuple)
    assert isinstance(report.dependencies_view(), tuple)
    assert isinstance(report.call_edges_view(), tuple)
    assert isinstance(report.metrics_by_entity_view(), type(type.__dict__))  # mappingproxy
    assert isinstance(report.module_use_def_chains_view(), type(type.__dict__))

    # Constant-time to obtain: every call returns the SAME cached object.
    first = report.entities_view()
    for _ in range(1000):
        assert report.entities_view() is first, "view must be a cached, reused object"

    # A view is immutable (cannot corrupt the cache).
    with pytest.raises(AttributeError):
        report.entities_view().append("x")  # tuple has no append

    # The mutable getter is unchanged (native list, fresh isolated copy).
    assert isinstance(report.entities, list)
    assert report.entities is not report.entities

    # Repeated view access must not re-analyze.
    assert analyzer.is_analyzed() is True

    # Sanity on the O(1)-vs-O(N) intent: 2000 view fetches are not dramatically
    # slower than 2000 mutable-getter fetches would predict per-element; a loose
    # bound (views finish quickly) that fails only on an accidental per-access
    # rebuild of the view.
    t0 = time.perf_counter()
    for _ in range(2000):
        _ = report.entities_view()
    view_elapsed = time.perf_counter() - t0
    assert view_elapsed < 1.0, f"2000 constant-time view fetches took {view_elapsed:.3f}s"


def test_immutable_views_share_model_objects_with_mutable_getters():
    """Round-23 #4: each immutable view derives from the already-cached mutable
    MASTER container, so `freeze_immutable` reuses the SAME model objects and
    only swaps the container shell (list->tuple). A view element must be the
    exact same Python object as the corresponding mutable-getter element — not
    an independently rebuilt duplicate."""
    analyzer = MuundoAnalyzer(_workspace_root(), ["rs", "py"])
    report = analyzer.analyze()

    # List-shaped collections: element identity must be shared.
    for getter, view in [
        (report.entities, report.entities_view()),
        (report.dependencies, report.dependencies_view()),
        (report.call_edges, report.call_edges_view()),
    ]:
        assert len(getter) == len(view)
        if not getter:
            continue
        # The mutable getter isolates the CONTAINER but reuses elements; the
        # view freezes the same master. Every element is the identical object.
        for a, b in zip(getter, view):
            assert a is b, "view element must be the same object as the mutable getter element"

    # Dict-shaped collections: value identity must be shared too.
    m_getter = report.metrics_by_entity
    m_view = report.metrics_by_entity_view()
    assert set(m_getter.keys()) == set(m_view.keys())
    for k in m_getter:
        assert m_getter[k] is m_view[k], "metrics view value must be the shared object"

    chains_getter = report.module_use_def_chains
    chains_view = report.module_use_def_chains_view()
    assert set(chains_getter.keys()) == set(chains_view.keys())
    for k in chains_getter:
        for a, b in zip(chains_getter[k], chains_view[k]):
            assert a is b, "use-def chain view element must be the shared object"


def test_large_report_views_do_not_duplicate_wrappers_memory():
    """Round-23 #4 memory regression: building every immutable view of a large
    report must NOT materially grow tracemalloc-tracked Python memory beyond
    the mutable masters, because the views reuse those masters' element objects
    rather than allocating an independent parallel set of wrappers."""
    import tracemalloc
    import gc

    analyzer = MuundoAnalyzer(_workspace_root(), ["rs", "py"])
    report = analyzer.analyze()

    # Materialise the mutable masters first (this is the unavoidable cost).
    _ = report.entities
    _ = report.dependencies
    _ = report.call_edges
    _ = report.metrics_by_entity
    _ = report.module_use_def_chains
    n_elems = (
        len(report.entities)
        + len(report.dependencies)
        + len(report.call_edges)
    )
    if n_elems < 200:
        pytest.skip(f"workspace too small for a meaningful memory check ({n_elems} elements)")

    gc.collect()
    tracemalloc.start()
    before = tracemalloc.take_snapshot()
    # Build every immutable view. If they rebuilt independent wrappers, this
    # would allocate a second copy of every element (~n_elems objects).
    views = [
        report.entities_view(),
        report.dependencies_view(),
        report.call_edges_view(),
        report.metrics_by_entity_view(),
        report.module_use_def_chains_view(),
    ]
    after = tracemalloc.take_snapshot()
    tracemalloc.stop()
    assert views  # keep alive

    grew = sum(s.size_diff for s in after.compare_to(before, "filename") if s.size_diff > 0)
    # A duplicate wrapper set would be on the order of hundreds of bytes per
    # element. Reusing the masters, only the container SHELLS (a handful of
    # tuples / proxies) are allocated. Bound at a small fraction of what a full
    # duplicate would cost.
    per_element_floor = 100  # conservative bytes/wrapper if duplicated
    assert grew < n_elems * per_element_floor, (
        f"building views grew tracked memory by {grew} bytes for {n_elems} elements "
        f"(~{grew / n_elems:.0f} B/element) — views appear to duplicate wrappers"
    )


# --- Copying getters vs immutable views: identity and allocation --------------
#
# The two read paths have DIFFERENT costs, and the docs used to claim otherwise
# ("every later access is a refcount bump returning the SAME object" was written
# of the mutable getters, which in fact copy on every access). These tests pin
# the real contract for both, across every large collection.

# (getter name, view name) for every large collection the report exposes.
_COLLECTIONS = [
    ("entities", "entities_view"),
    ("dependencies", "dependencies_view"),
    ("call_edges", "call_edges_view"),
    ("metrics_by_entity", "metrics_by_entity_view"),
    ("module_use_def_chains", "module_use_def_chains_view"),
    ("hotspots", "hotspots_view"),
    ("bridge_nodes", "bridge_nodes_view"),
    ("state_flow_points", "state_flow_points_view"),
    ("advisory_points", "advisory_points_view"),
    ("metadata", "metadata_view"),
    ("file_hashes", "file_hashes_view"),
    ("reachable_from_entry", "reachable_from_entry_view"),
    ("skipped_files", "skipped_files_view"),
    ("partial_analysis", "partial_analysis_view"),
    ("config_inputs", "config_inputs_view"),
    ("config_selections", "config_selections_view"),
]


def test_every_large_collection_has_an_immutable_view():
    """A view must exist for each copying getter — otherwise a caller who wants
    the cheap read path simply has none for that field."""
    analyzer = MuundoAnalyzer(_workspace_root())
    report = analyzer.analyze()
    for getter, view in _COLLECTIONS:
        assert hasattr(report, getter), f"missing getter {getter}"
        assert hasattr(report, view), f"missing view {view}"


def test_views_are_identical_across_calls_getters_are_not():
    """The identity contract, stated per accessor.

    A view is cached and immutable, so it is the SAME object every time. A
    mutable getter must hand back a FRESH container each access — that is what
    makes it safe to mutate, and it is also why it cannot be constant-time.
    """
    analyzer = MuundoAnalyzer(_workspace_root())
    report = analyzer.analyze()
    for getter, view in _COLLECTIONS:
        v1 = getattr(report, view)()
        v2 = getattr(report, view)()
        assert v1 is v2, f"{view}() must return the same cached object"

        g1 = getattr(report, getter)
        g2 = getattr(report, getter)
        # Only containers can be isolated; a non-container value (should not
        # occur for these fields) would legitimately compare identical.
        if isinstance(g1, (list, dict, set)):
            assert g1 is not g2, (
                f"{getter} must return a fresh mutable container each access — "
                f"mutating it must not corrupt the cache"
            )


def test_views_do_not_allocate_after_the_first_call_but_getters_do():
    """Allocation-sensitive counterpart to the identity test.

    Repeated view access must allocate nothing measurable; repeated getter
    access must keep allocating, because it copies. This is the claim the old
    documentation got backwards.
    """
    import tracemalloc

    analyzer = MuundoAnalyzer(_workspace_root())
    report = analyzer.analyze()
    entities = report.entities
    if len(entities) < 50:
        pytest.skip("workspace too small to measure copy cost")

    # Warm both paths so first-build cost is excluded.
    report.entities_view()
    _ = report.entities

    tracemalloc.start()
    base = tracemalloc.take_snapshot()
    for _ in range(20):
        report.entities_view()
    after_views = tracemalloc.take_snapshot()
    for _ in range(20):
        _ = report.entities
    after_getters = tracemalloc.take_snapshot()
    tracemalloc.stop()

    view_growth = sum(
        s.size_diff for s in after_views.compare_to(base, "filename") if s.size_diff > 0
    )
    getter_growth = sum(
        s.size_diff
        for s in after_getters.compare_to(after_views, "filename")
        if s.size_diff > 0
    )
    assert getter_growth > view_growth, (
        "repeated getter access must allocate more than repeated view access "
        f"(getters grew {getter_growth} B, views {view_growth} B) — if these are "
        "equal the getter is no longer isolating its result"
    )


# --- Fragility fast path -------------------------------------------------------

def test_fragility_fast_matches_full_verdict_but_skips_full_only_data():
    """The advertised fast path must be reachable and equivalent in verdict.

    A fragility-only call runs the fast plan (no call edges / metrics / hotspots
    / reachability), yet returns the SAME fragility score as the full analysis.
    """
    root = _workspace_root()
    fast_analyzer = MuundoAnalyzer(root)
    fast = fast_analyzer.fragility()  # fast plan by default

    full_analyzer = MuundoAnalyzer(root)
    full = full_analyzer.fragility(full=True)

    assert fast.score == full.score, "fast and full fragility verdicts must match"
    assert fast.level == full.level

    # A fast fragility query must NOT have triggered a full analysis: the
    # full-report cache stays empty, so a subsequent analyze() is still needed.
    assert not fast_analyzer.is_analyzed(), (
        "a fragility fast call must not populate the full-report cache"
    )


def test_full_analysis_after_a_fast_fragility_is_still_complete():
    """A prior fragility query must not leave analyze() serving a partial report."""
    root = _workspace_root()
    analyzer = MuundoAnalyzer(root)

    # Fast fragility first…
    _ = analyzer.fragility()
    # …then a full analysis. It must be COMPLETE: full-only collections present.
    report = analyzer.analyze()
    assert analyzer.is_analyzed()

    # The full plan populates call_edges, metrics and hotspots; the fast plan
    # does not. If the fast report had leaked into the full cache these would be
    # empty despite a real workspace.
    assert len(report.entities) > 0
    # call_edges + metrics_by_entity are full-only; at least one must be present
    # for a workspace with real functions calling each other.
    has_full_only = (
        len(report.call_edges) > 0
        or len(report.metrics_by_entity_view()) > 0
    )
    assert has_full_only, (
        "a full analysis after a fast fragility must contain full-only data"
    )


def test_report_identity_getters_carry_the_analysis_own_values():
    """The three plain getters say WHICH analysis this report is.

    `repository_name`, `version` and `extracted_at` are the only fields that
    identify a report once it leaves the process — in a cache key, a filename,
    a comparison between two runs. Each returns a String built in Rust, and
    each was free to return an empty string or a constant with no test
    noticing: two different repositories would then produce reports that look
    identical, and a stale one would never be detected as stale.
    """
    root = _workspace_root()
    report = MuundoAnalyzer(root).analyze()

    name = report.repository_name
    assert isinstance(name, str) and name, "a report names its repository"
    assert name == os.path.basename(os.path.normpath(root)), (
        f"the repository name comes from the analysed root, got {name!r}"
    )

    version = report.version
    assert isinstance(version, str) and version, "a report states the version that made it"
    assert version[0].isdigit(), f"a version starts with a number, got {version!r}"

    extracted = report.extracted_at
    assert isinstance(extracted, str) and extracted, "a report states when it was made"
    # RFC 3339 / ISO 8601: the one shape a consumer can parse.
    datetime.datetime.fromisoformat(extracted.replace("Z", "+00:00"))

    # Two reports of the SAME root agree on identity — the values come from the
    # analysis, not from whatever was in the object last.
    again = MuundoAnalyzer(root).analyze()
    assert again.repository_name == name
    assert again.version == version


def test_cache_info_says_which_work_was_done_and_under_which_plan():
    """A promise about work AVOIDED is worth nothing to a caller who cannot check it.

    `functools.lru_cache.cache_info()` is the precedent. Two promises here are
    of exactly that kind:

      * `analyze()` is expensive and cached for the instance's lifetime, so a
        tool built on top wants to know whether the next call pays for it;
      * `fragility()` advertises a FAST, partial pipeline. If it silently ran
        the full one instead, every answer would still be correct and only the
        cost would change — a failure no verdict can reveal.
    """
    root = _workspace_root()
    analyzer = MuundoAnalyzer(root)

    info = analyzer.cache_info()
    assert info == {
        "full_cached": False,
        "fragility_cached": False,
        "fragility_plan": None,
    }, f"a fresh analyzer has done nothing: {info}"

    # The fast path runs the FRAGILITY plan and fills only its own slot.
    analyzer.fragility()
    info = analyzer.cache_info()
    assert info["fragility_cached"] is True
    assert info["fragility_plan"] == "fragility", (
        f"the advertised fast path must run the fast plan, not {info['fragility_plan']!r}"
    )
    assert info["full_cached"] is False, (
        "a fast fragility call must not populate the full-report cache"
    )
    assert analyzer.is_analyzed() is False, "and is_analyzed() must agree with it"

    # A full analysis fills the other slot, and leaves the fast one as it was.
    analyzer.analyze()
    info = analyzer.cache_info()
    assert info["full_cached"] is True
    assert analyzer.is_analyzed() is True
    assert info["fragility_plan"] == "fragility", "the fast slot keeps its own record"

    # Asking for full fragility goes through the FULL path, so a fresh analyzer
    # that only ever does that has no fast-slot record at all.
    other = MuundoAnalyzer(root)
    other.fragility(full=True)
    info = other.cache_info()
    assert info["full_cached"] is True, f"fragility(full=True) runs the full plan: {info}"
    assert info["fragility_plan"] is None, (
        f"and never touches the fast slot: {info}"
    )


def test_a_failed_fast_fragility_records_nothing_at_all(tmp_path):
    """A plan recorded for an analysis that produced nothing is a lie about work.

    `fragility_plan_used` used to be set on the way IN, before `analyze()` ran.
    A failed attempt therefore left the plan behind with no report to go with
    it, and `cache_info()` reported which plan had run for an analysis that
    never finished. The failure is arranged, then repaired, so the test shows
    both halves: nothing recorded while it fails, everything recorded once it
    succeeds.
    """
    from muundo import MuundoAnalyzer

    missing = tmp_path / "not-created-yet"
    analyzer = MuundoAnalyzer(str(missing))

    # First attempt: the root does not exist, so the analysis fails.
    with pytest.raises(Exception):
        analyzer.fragility()

    info = analyzer.cache_info()
    assert info == {
        "full_cached": False,
        "fragility_cached": False,
        "fragility_plan": None,
    }, f"a failed attempt must record nothing, got {info}"

    # Repair the input and retry on the SAME analyzer. A fresh one would prove
    # nothing about the instance that failed: what matters is that a failed
    # attempt leaves the cache usable, so the next call on that very object
    # succeeds and fills it. Nothing is cached after a failure, so there is
    # nothing stale to get in the way.
    missing.mkdir()
    (missing / "m.py").write_text("def f():\n    return 1\n", encoding="utf-8")
    analyzer.fragility()

    info = analyzer.cache_info()
    assert info["fragility_cached"] is True, (
        f"the retry on the SAME instance caches: {info}"
    )
    assert info["fragility_plan"] == "fragility", (
        f"and records the plan it actually ran: {info}"
    )
    assert info["full_cached"] is False, (
        f"a fast call still does not fill the full-report slot: {info}"
    )


# --- The report says how it was made ------------------------------------------

def test_the_report_records_the_options_it_ran_with(tmp_path):
    """A filtered report and an empty project must not read the same.

    `languages=["rust"]` on a Python tree yields no entities. So does an empty
    directory. Without the configuration block a consumer cannot tell "muundo
    was told not to look" from "there is nothing there".
    """
    (tmp_path / "a.py").write_text("def f():\n    return 1\n", encoding="utf-8")

    analyzer = MuundoAnalyzer(str(tmp_path), ["rust"])
    report = analyzer.analyze()

    config = report.provenance.configuration
    # `configuration` is OPTIONAL. `None` means the report did not record its
    # options — one made by a version from before the field existed — and is
    # deliberately not filled in with defaults, which would answer "no language
    # filter" for a run that had one. A report muundo just made always records
    # them, so `None` here would be a defect.
    #
    # The `None` case itself is pinned on the Rust side
    # (`non_default_options_are_recorded_in_the_report` strips the field from
    # the wire and reads it back); Python cannot build such a report, because
    # nothing here deserializes one.
    assert config is not None, "a report muundo just made records its options"
    assert config.languages == ["rust"], (
        f"the filter must reach the report: {config.languages}"
    )
    assert list(report.entities) == [], "the filter matched nothing — the point"
    assert config.plan == "full"
    assert config.ts_stateflow_strategy == "evidence"
    assert config.include_call_graph is True
    assert config.max_file_size > 0 and config.max_total_bytes > 0

    # The containment root is a path on this machine; only its presence is said.
    assert not hasattr(config, "containment_root"), (
        "the analysing machine's path must not be exposed"
    )
    assert isinstance(config.containment_root_supplied, bool)



def test_what_the_analysis_decided_is_reachable_from_python(tmp_path):
    """The documentation verdict and the cycle members, which used to be a score
    and a count.

    `doc_coverage` fed one term of the fragility score and nothing else, so a
    Python consumer could not ask which entities are undocumented. The cycle
    detector returns the files that form each cycle; the report kept the number.
    """
    (tmp_path / "a.py").write_text(
        'from b import helper\n\n\ndef documented():\n    """It says what it does."""\n'
        "    return helper()\n",
        encoding="utf-8",
    )
    (tmp_path / "b.py").write_text(
        "import a\n\n\ndef helper():\n    return 1\n", encoding="utf-8"
    )

    report = MuundoAnalyzer(str(tmp_path)).analyze()

    verdicts = {e.name: e.documented for e in report.entities}
    assert verdicts["documented"] is True
    assert verdicts["helper"] is False
    assert abs(report.doc_coverage - 0.5) < 0.01, report.doc_coverage

    cycles = report.dependency_cycles
    assert len(cycles) == 1, cycles
    assert sorted(cycles[0]) == ["a.py", "b.py"]

    # Turning the pass off says so rather than answering zero.
    off = MuundoAnalyzer(str(tmp_path), include_doc_coverage=False).analyze()
    assert off.doc_coverage is None
    assert all(e.documented is None for e in off.entities)


def test_production_scores_leave_the_tests_out(tmp_path):
    """Which entities are not production code, and the scores without them.

    Most of a mature tree's entities are tests, and a test named as a sentence
    carries no doc comment, so the whole-tree coverage mostly measured the test
    suite.
    """
    (tmp_path / "app.py").write_text(
        'def parse(raw):\n    """It says what it does."""\n    return raw\n',
        encoding="utf-8",
    )
    (tmp_path / "tests").mkdir()
    (tmp_path / "tests" / "test_app.py").write_text(
        "from app import parse\n\n\ndef test_parse():\n    assert parse(1) == 1\n",
        encoding="utf-8",
    )

    report = MuundoAnalyzer(str(tmp_path)).analyze()

    reasons = {e.name: e.non_production for e in report.entities}
    assert reasons["parse"] is None
    assert reasons["test_parse"] == "path"
    assert abs(report.doc_coverage - 0.5) < 0.01, report.doc_coverage

    production = report.production
    assert production.entities == 1
    assert production.doc_coverage == 1.0
    assert production.risk_index.components.documentation == 0.0


def test_config_inputs_are_reachable_without_parsing_the_json(tmp_path):
    """A Python consumer sees the configuration manifest the way it sees every
    other collection: as objects.

    It was reachable only through `to_json()`, so the one consumer that is a
    first-class surface of this product had to re-parse the whole report — and
    hand-roll the field names — to answer "which tsconfig decided this graph?".
    The fixture is TypeScript because that is the only place a configuration
    decides anything.
    """
    (tmp_path / "src").mkdir()
    (tmp_path / "tsconfig.json").write_text(
        '{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["src/*"]}}}',
        encoding="utf-8",
    )
    (tmp_path / "src" / "db.ts").write_text(
        "export function connect(): number { return 1; }\n", encoding="utf-8"
    )
    (tmp_path / "src" / "main.ts").write_text(
        'import { connect } from "@app/db";\n'
        "export function run(): number { return connect(); }\n",
        encoding="utf-8",
    )

    import json

    analyzer = MuundoAnalyzer(str(tmp_path))
    report = analyzer.analyze()

    inputs = report.config_inputs
    assert isinstance(inputs, list) and inputs, f"the tsconfig was read: {inputs}"
    one = inputs[0]
    assert one.path == "tsconfig.json"
    assert one.kind == "ts_config"
    assert len(one.hash) == 64, f"a BLAKE3 hex digest: {one.hash}"

    # The three surfaces agree: the mutable getter, the cached view, and the
    # JSON. A field that disagrees with `to_json()` is worse than a missing one.
    document = json.loads(analyzer.to_json())
    from_json = document["config_inputs"]
    assert [(c.path, c.hash, c.kind) for c in inputs] == [
        (c["path"], c["hash"], c["kind"]) for c in from_json
    ]
    view = report.config_inputs_view()
    assert [(c.path, c.hash, c.kind) for c in view] == [
        (c.path, c.hash, c.kind) for c in inputs
    ]
    assert report.config_inputs_view() is view, "the view is cached"

    # THE OTHER HALF: where the walk looked and found nothing. It is what makes
    # the hashes above mean something a day later, so it is reachable the same
    # way and it agrees with the JSON the same way.
    selections = report.config_selections
    assert isinstance(selections, list) and selections, f"one record per dir: {selections}"
    src = next(s for s in selections if s.context == "src")
    assert src.selected == "tsconfig.json"
    assert src.candidates == ["src/tsconfig.json", "src/jsconfig.json"], (
        f"the places a nearer config would have to appear: {src.candidates}"
    )
    assert src.decided_outside_root is False
    assert [(s.context, s.candidates, s.selected) for s in selections] == [
        (s["context"], s.get("candidates", []), s.get("selected")) for s in document["config_selections"]
    ]
    sview = report.config_selections_view()
    assert report.config_selections_view() is sview, "the view is cached"
    assert [s.context for s in sview] == [s.context for s in selections]

    # And the mutable getters hand back a fresh copy each time, like every
    # other list on the report.
    n = len(inputs)
    inputs.append("INJECTED")
    assert len(report.config_inputs) == n, "mutation must not leak into the cache"
    m = len(selections)
    selections.append("INJECTED")
    assert len(report.config_selections) == m, "mutation must not leak into the cache"
