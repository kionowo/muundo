#!/usr/bin/env python3
"""The trait a Rust symbol names, and the declaration the harness accepts for it.

The symbols are what rustc 1.99 wrote, v0 mangling, for this crate `demo`:

    pub mod hook {
        pub trait Hook { fn d(&self) -> u8 { 1 } fn r(&self) -> u8; }
        pub trait Blanket { fn b(&self) -> u8; }
        impl<X: Copy> Blanket for X { fn b(&self) -> u8 { 2 } }
    }
    pub struct S;
    impl S { pub fn inh(&self) -> u8 { 3 } }
    impl hook::Hook for S { fn r(&self) -> u8 { let f = || 4; f() } }

Run: python3 scripts/test_rust_symbols.py
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_protocol as protocol  # noqa: E402  (the path is set just above)
import corpus_python as by_its_run  # noqa: E402
import corpus_rust as ir  # noqa: E402
import rust_symbols  # noqa: E402

IMPL_R = "_RNvXs_CshOIydForGIp_4demoNtB4_1SNtNtB4_4hook4Hook1r"
BLANKET_B = "_RNvXNtCshOIydForGIp_4demo4hookmNtB2_7Blanket1bB4_"
DEFAULT_D = "_RNvYNtCshOIydForGIp_4demo1SNtNtB4_4hook4Hook1dB4_"
INHERENT = "_RNvMCshOIydForGIp_4demoNtB2_1S3inh"
CLOSURE_IN_R = "_RNCNvXs_CshOIydForGIp_4demoNtB6_1SNtNtB6_4hook4Hook1r0B6_"
GENERIC_FN = "_RINvCshOIydForGIp_4demo3runNtB2_1SEB2_"
# similar's `<Replace<Capture> …>` hook: generics, back-references, nesting.
SIMILAR = ("_RNvXNtNtCs9T0WYkwXbEp_7similar10algorithms4hookQINtB2_12NoFinishHookQIBL_QINtNtB4_"
           "7compact7CompactINtNtB6_4text12TextDiffSideeEB1y_INtNtB4_7replace7ReplaceNtNtB4_"
           "7capture7CaptureEEEENtB2_8DiffHook5equalB6_")


def test_a_trait_impl_names_its_trait():
    assert rust_symbols.from_v0(IMPL_R) == (["demo", "hook", "Hook"], "r")
    assert rust_symbols.from_v0(SIMILAR) == (["similar", "algorithms", "hook", "DiffHook"], "equal")


def test_a_blanket_impl_names_its_trait():
    """`impl<X: Copy> Blanket for X`, instantiated for `u32`."""
    assert rust_symbols.from_v0(BLANKET_B) == (["demo", "hook", "Blanket"], "b")


def test_what_is_no_trait_impl_method_reads_none():
    """A DEFAULT method's body is the trait's own declaration, so it needs no
    mapping; an inherent method, a closure inside an impl method and a free
    function name no trait method."""
    for symbol in (DEFAULT_D, INHERENT, CLOSURE_IN_R, GENERIC_FN, "_RNotAPath", "_R"):
        assert rust_symbols.from_v0(symbol) is None, symbol


def test_a_closure_s_empty_name_is_one_zero():
    """`s_00`: a disambiguated empty name, then another — `0` is a whole length."""
    assert rust_symbols.V0("s_00E").identifier() == ""


def test_legacy_mangling_is_read_off_cxxfilt():
    assert rust_symbols.from_legacy(
        "<similar::x::Foo as similar::DiffHook>::finish::h0123456789abcdef") == (
        ["similar", "DiffHook"], "finish")
    assert rust_symbols.from_legacy("similar::x::Foo::new::h0123456789abcdef") is None


REPORT = {"entities": [
    {"qualified_name": "src/hook.rs::Hook", "name": "Hook", "type": "trait",
     "file_path": "src/hook.rs", "line_number": 1, "end_line": 9},
    {"qualified_name": "src/hook.rs::Hook::r", "name": "r", "type": "method",
     "file_path": "src/hook.rs", "line_number": 3, "end_line": 3},
    {"qualified_name": "src/s.rs::S::r", "name": "r", "type": "method",
     "file_path": "src/s.rs", "line_number": 20, "end_line": 22},
]}


def test_the_impl_that_ran_is_also_the_trait_method():
    """`h.r()` reached `<S as Hook>::r`; muundo named `Hook::r`: one call.

    Through the shared comparison: the expectation is spelled as muundo
    spelled it, coverage and precision both count it, and an answer naming
    a stranger stays unconfirmed."""
    site, ran = ("src/run.rs", 5), ("in_tree", "src/s.rs", 20)
    callees = {site: {ran: {IMPL_R}}}
    overrides = ir.trait_overrides(callees, REPORT, {"demo"})
    assert overrides == {"src/run.rs:5": [[["src/s.rs", 20], [["src/hook.rs", 3]]]]}, overrides
    said = {site: {("in_tree", "src/hook.rs", 3, 3), ("in_tree", "src/x.rs", 40, 44)}}
    oracle = by_its_run.as_declared({site: {ran}}, overrides, said, lambda t: t)
    found = protocol.summarize(ir.compare(oracle, said, {"src/run.rs": ["x\n"] * 9}, {}))
    assert (found["coverage"], found["answers_confirmed"], found["answers_unconfirmed"]) == (1.0, 1, 1)


def test_a_trait_of_another_crate_is_never_the_tree_s():
    """`core::iter::Iterator::next` is no `Iterator` the tree declares."""
    assert ir.the_trait_method((["core", "iter", "Iterator"], "next"), {"demo"}) is None
    assert ir.trait_overrides({("a.rs", 1): {("in_tree", "src/s.rs", 20): {IMPL_R}}},
                              REPORT, {"other"}) == {}


def test_a_module_is_the_file_it_is_written_in():
    assert ir.module_of("src/algorithms/hook.rs") == ("algorithms", "hook")
    assert ir.module_of("clap_builder/src/builder/mod.rs") == ("builder",)
    assert ir.module_of("src/lib.rs") == ()


if __name__ == "__main__":
    for name, test in sorted(globals().items()):
        if name.startswith("test_"):
            test()
            print(f"ok  {name}")
