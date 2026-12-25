#!/usr/bin/env python3
"""The measurement contract, checked on hand-written comparisons.

Two properties matter more than any number this produces.

**Giving FEWER answers can never raise recall.** The v1 score divided by
`named + honest + wrong`, and a site where muundo produced no edge at all landed
in `missing`, which was not in that sum — so deleting an edge could remove the
site from the score and lift the percentage. Here the denominator is every
expectation the oracle can judge, so it does not move when the answers do.

**An external call cannot pay for an internal one.** The class-based adapters
counted agreement about a call that LEAVES the tree in the same total as one that
lands in it, which reads as "what muundo found" and is not.

Run: python3 scripts/test_corpus_protocol.py
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_protocol as protocol
import corpus_python as by_its_run
import corpus_rust as ir


def checked(name, got, want):
    """One assertion, named, so a failure says which property broke."""
    assert got == want, f"{name}: got {got!r}, want {want!r}"


def a_site(kind, file="a.rs", line=1):
    """One oracle expectation at one position."""
    return ((file, line), (kind, "b.rs", 7))


def fewer_answers_never_raise_recall():
    """The denominator is the ORACLE's, so it cannot shrink when answers do."""
    every = [a_site("in_tree", line=n) for n in range(1, 11)]
    full = protocol.summarize({"agreed": every})
    checked("all named", (full["named"], full["in_tree_edges"], full["coverage"]),
            (10, 10, 1.0))

    # Now muundo places four of them and says nothing at all about the rest —
    # `missing` is a site the oracle has and muundo has no edge on.
    fewer = protocol.summarize({"agreed": every[:4], "missing": every[4:]})
    checked("same denominator", fewer["in_tree_edges"], full["in_tree_edges"])
    checked("recall fell", fewer["coverage"], 0.4)
    assert fewer["coverage"] < full["coverage"], "fewer answers must never score higher"

    # And the same four placed, the rest answered `undetermined` rather than
    # dropped: identical score, because honesty and absence cost the same.
    honest = protocol.summarize({"agreed": every[:4], "honest": every[4:]})
    checked("absence and undetermined agree", honest["coverage"], fewer["coverage"])


def an_external_call_cannot_pay_for_an_internal_one():
    """`outside` has its own denominator and never enters the in-tree rate."""
    mixed = protocol.summarize({
        "agreed": [a_site("in_tree", line=1), *[a_site("outside", line=n) for n in range(2, 100)]],
        "honest": [a_site("in_tree", line=200)],
    })
    checked("in-tree recall", mixed["coverage"], 0.5)
    checked("external agreement counted apart", mixed["left"], 98)
    checked("and not in the in-tree population", mixed["in_tree_edges"], 2)


def only_a_drawn_edge_can_be_a_false_one():
    """Answering `outside` about an internal call costs recall, not precision."""
    oracle = {("a.rs", 1): {("in_tree", "b.rs", 7)}, ("a.rs", 2): {("in_tree", "b.rs", 20)}}
    said_outside = protocol.summarize(ir.compare(oracle, {
        ("a.rs", 1): {("outside",)}, ("a.rs", 2): {("in_tree", "b.rs", 20, 25)}}, {}, {}))
    checked("recall paid", said_outside["coverage"], 0.5)
    checked("precision untouched", said_outside["precision"], 1.0)

    drew_the_wrong_edge = protocol.summarize(ir.compare(oracle, {
        ("a.rs", 1): {("in_tree", "c.rs", 9, 12)}, ("a.rs", 2): {("in_tree", "b.rs", 20, 25)}},
        {}, {}))
    checked("precision paid", drew_the_wrong_edge["precision"], 0.5)
    checked("v2 paid too", drew_the_wrong_edge["precision_matched"], 0.5)
    checked("outside said nothing false", drew_the_wrong_edge["outside_precision"], None)


def saying_outside_about_an_internal_call_is_a_false_claim_of_its_own():
    """`outside` is an assertion a consumer acts on, so it has its own precision.

    One internal call called `outside` beside one external call called `outside`:
    `precision` stays 1.0, because no false edge was drawn, and `outside_precision`
    reads 0.5, because one of the two `outside` claims was false. A wrong CLASS
    about an external call — saying `in_tree` of it — is a false edge, not a
    false `outside`, and lands in `precision` instead.
    """
    found = protocol.summarize({
        "wrong_class": [((("a.rs", 1)), ("in_tree", "b.rs", 7), [("outside",)])],
        "agreed": [((("a.rs", 2)), ("outside",), [("outside",)])],
    })
    checked("precision untouched", found["precision_matched"], None)
    checked("one false outside", found["false_outside"], 1)
    checked("outside precision paid", found["outside_precision"], 0.5)
    checked("left counts the right ones only", found["left"], 1)

    only_internal = protocol.summarize({
        "wrong_class": [((("a.rs", 1)), ("in_tree", "b.rs", 7), [("outside",)])],
        "agreed": [a_site("in_tree", line=2)],
    })
    checked("still counted", only_internal["false_outside"], 1)
    checked("undefined where the oracle sees no external call",
            only_internal["outside_precision"], None)


def an_overload_only_answer_is_a_miss_that_says_so():
    """Naming the right method and not the right overload is its own thing.

    It is not a placement: the call graph cannot say which declaration the edge
    reaches. It is not a wrong answer either, and it is not `undetermined` — the
    answer got the type and the name. So it counts as a miss AND is reported, and
    on Newtonsoft.Json it is 80 % of what is missing.
    """
    found = protocol.summarize({
        "agreed": [a_site("in_tree", line=1)],
        "honest": [(("a.rs", 2), ("in_tree", "b.rs", 7), [("overload_unnamed",)])],
        "missing": [a_site("in_tree", line=3)],
    })
    checked("still a miss", found["missed"], 2)
    checked("and named", found["overload_unnamed"], 1)
    checked("recall unchanged by the label", found["coverage"], round(1 / 3, 4))


def a_partial_build_publishes_no_headline():
    """A rate over part of a tree is not that tree's rate."""
    whole = protocol.summarize({"agreed": [a_site("in_tree")]})
    partial = protocol.build_scope(whole, built=18, skipped=29)
    checked("no headline", partial["coverage"], None)
    checked("observed instead", partial["observed_coverage"], 1.0)
    checked("and it says why", partial["oracle_status"], "partial")

    complete = protocol.build_scope(whole, built=18, skipped=0)
    checked("a whole build still publishes", complete["coverage"], 1.0)
    checked("observed", complete["oracle_status"], "observed")


def an_unknown_target_is_never_scored():
    """What the oracle cannot judge is counted apart, never as a miss."""
    found = protocol.summarize({
        "agreed": [a_site("in_tree")],
        "oracle_unknown": [a_site("in_tree", line=2)],
        "desugared": [a_site("in_tree", line=3)],
    })
    checked("population", found["in_tree_edges"], 1)
    checked("unknown counted", found["counts"]["oracle_unknown"], 1)
    checked("excluded counted", found["counts"]["excluded_expectations"], 1)


def a_sibling_crates_call_is_set_aside_beside_its_neighbour():
    """A call rustc could not place, into a sibling crate, is not judged —
    and muundo's answer for it is not paired with the line's other calls."""
    oracle = {("a/src/p.rs", 9): {("undetermined", "lex/"), ("outside",)}}
    said = {("a/src/p.rs", 9): [("in_tree", "lex/src/lib.rs", 4, 6)]}
    found = ir.compare(oracle, said, {}, {})
    checked("no false edge", len(found["wrong_class"]), 0)
    checked("declined instead", len(found["honest"]), 1)
    # An answer in the sibling's directory that the compiler DID see stays.
    oracle = {("a/src/p.rs", 9): {("undetermined", "lex/"), ("in_tree", "lex/src/lib.rs", 5)}}
    found = ir.compare(oracle, said, {}, {})
    checked("matched where seen", len(found["agreed"]), 1)


A, B, C, D = (("in_tree", "f.php", line) for line in (10, 20, 30, 40))


def answer(target):
    """muundo's answer naming the declaration that starts at `target`."""
    return ("in_tree", target[1], target[2], target[2] + 5)


def precision_of(wanted, mine, **extra):
    """One site judged, as the shared comparison judges it."""
    site = ("f.php", 1)
    return protocol.summarize(ir.compare({site: set(wanted)}, {site: set(mine)},
                                         {"f.php": ["x\n"] * 100}, {}, **extra))


def every_answer_is_judged_not_only_the_paired_ones():
    """Precision counts ANSWERS: an extra one beside a matched site costs.

    v2 matched the expectations and stopped, so `{A}` answered `{A, B, C}`
    read 1.0, and `{A}` answered `{B, C}` was `ambiguous` — a miss, never a
    false edge. PHP-Parser doctored with 963 closure targets at one line kept
    precision 1.0 that way.
    """
    extra = precision_of({A}, {answer(A), answer(B), answer(C)})
    checked("{A} vs {A,B,C}", (extra["answers_confirmed"], extra["answers_unconfirmed"]), (1, 2))
    checked("precision paid", extra["precision"], round(1 / 3, 4))
    checked("v2 kept for a release, and blind", extra["precision_matched"], 1.0)
    checked("coverage unchanged", extra["coverage"], 1.0)

    half = precision_of({A, D}, {answer(A), answer(B), answer(C)})
    checked("{A,D} vs {A,B,C}", (half["answers_confirmed"], half["answers_unconfirmed"]), (1, 2))
    checked("its coverage", half["coverage"], 0.5)

    none = precision_of({A}, {answer(B), answer(C)})
    checked("{A} vs {B,C}", (none["answers_confirmed"], none["answers_unconfirmed"]), (0, 2))
    checked("no confirmed answer", none["precision"], 0.0)
    checked("v2 saw nothing to count", none["precision_matched"], None)

    declined = precision_of({A}, {answer(A), ("undetermined",), ("outside",)})
    checked("a declined answer is not an in-tree one", declined["answers_unconfirmed"], 0)


def a_site_the_oracle_never_judged_is_ignored():
    """The oracle is silent about a line it never ran or compiled."""
    oracle = {("f.php", 1): {A}}
    said = {("f.php", 1): {answer(A)}, ("f.php", 2): {answer(B), answer(C)}}
    found = protocol.summarize(ir.compare(oracle, said, {"f.php": ["x\n"] * 100}, {}))
    checked("only the judged site", (found["answers_confirmed"], found["answers_unconfirmed"]),
            (1, 0))
    checked("the other is counted apart", found["counts"]["unconfirmed_sites"], 1)


def a_constructor_and_its_class_are_one_answer():
    """`muundo_answer` offers the class beside `X::X`: one answer, two spellings."""
    ctor, cls = ("in_tree", "f.php", 12, 14), ("in_tree", "f.php", 10, 30)
    found = precision_of({("in_tree", "f.php", 10)}, {ctor, cls},
                         aliases={("f.php", 1): {cls: ctor}})
    checked("the class confirmed the constructor",
            (found["answers_confirmed"], found["answers_unconfirmed"]), (1, 0))


def an_override_that_ran_confirms_what_it_overrides():
    """`self.convert()` ran a subclass's `convert`: an answer naming the method
    it overrides, or the interface above that, is the same call.

    `as_declared` rewrites the expectation to the first one muundo named, and
    precision accepts every one the run recorded as overridden.
    """
    ran, base, interface = ("f.py", 50), ("f.py", 20), ("f.py", 5)
    site = ("f.py", 1)
    oracle = {site: {("in_tree",) + ran}}
    recorded = {"written": {"f.py:1": [list(ran)]},
                "overrides": {"f.py:1": [[list(ran), [list(base), list(interface)]]]}}
    said = {site: {("in_tree", "f.py", 20, 25), ("in_tree", "f.py", 5, 8),
                   ("in_tree", "f.py", 70, 75)}}
    also = by_its_run.spellings_that_ran(recorded, lambda t: t)
    oracle = by_its_run.as_declared(oracle, recorded["overrides"], said, lambda t: t)
    found = protocol.summarize(ir.compare(oracle, said, {"f.py": ["x\n"] * 100}, {}, also=also))
    checked("both spellings confirmed, the stranger not",
            (found["answers_confirmed"], found["answers_unconfirmed"]), (2, 1))
    checked("and the call named", found["coverage"], 1.0)


def overrides_stay_expected_where_the_declaration_ran_too():
    """`self._deserialize(…)` ran `Field._deserialize` and two overrides of
    it; muundo names `Field._deserialize`. NEVER TWO INTO ONE: the overrides
    stay expected, because folding them would only shrink the denominator —
    no call more would be named."""
    base, one, two = ("f.py", 20), ("f.py", 50), ("f.py", 80)
    site = ("f.py", 1)
    oracle = {site: {("in_tree",) + base, ("in_tree",) + one, ("in_tree",) + two}}
    overrides = {"f.py:1": [[list(one), [list(base)]], [list(two), [list(base)]]]}
    said = {site: {("in_tree", "f.py", 20, 25)}}
    oracle = by_its_run.as_declared(oracle, overrides, said, lambda t: t)
    found = protocol.summarize(ir.compare(oracle, said, {"f.py": ["x\n"] * 100}, {}))
    checked("three calls, one named", (found["in_tree_edges"], found["coverage"]),
            (3, round(1 / 3, 4)))


def a_construction_the_trace_cannot_see_is_oracle_blind():
    """Xdebug traces a function STARTING, and `new X` on a class with no
    constructor anywhere in its ancestry starts none.

    Such an answer is neither confirmed nor unconfirmed; a class whose parent
    is outside the tree, or that uses a trait, or declares a constructor, is
    never assumed silent.
    """
    import corpus_php

    def a_class(name, line, snippet="class X\n{\n}"):
        """One class entity of a report."""
        return {"qualified_name": f"f.php::{name}", "type": "class", "file_path": "f.php",
                "line_number": line, "end_line": line + 2, "source_snippet": snippet}

    report = {
        "entities": [a_class("Plain", 10), a_class("Child", 20), a_class("Built", 30),
                     {"qualified_name": "f.php::Built::__construct", "type": "method"},
                     a_class("Native", 40), a_class("Traited", 50, "class T\n{\n    use Boot;\n}")],
        "dependencies": [{"source": "f.php::Child", "target": "App.Plain", "type": "extends"},
                         {"source": "f.php::Native", "target": "RuntimeException",
                          "type": "extends"}],
    }
    checked("only the silent ones", sorted(corpus_php.silent_classes(report)),
            [("f.php", 10, 12), ("f.php", 20, 22)])
    blind = corpus_php.blind_to(report)
    found = precision_of({("outside",)}, {("in_tree", "f.php", 20, 22), ("in_tree", "f.php", 40, 42)},
                         blind=blind)
    checked("counted apart", (found["answers_confirmed"], found["answers_unconfirmed"],
                              found["oracle_blind"]), (0, 1, 1))
    checked("and kept out of precision", found["precision"], 0.0)


def a_rust_aggregate_is_oracle_blind():
    """rustc builds a struct or an enum value without a `call`, so an answer
    naming one has nothing in the IR to be confirmed by."""
    report = {"entities": [
        {"qualified_name": "a.rs::Bytes", "type": "struct", "file_path": "f.php",
         "line_number": 10, "end_line": 12},
        {"qualified_name": "a.rs::Bytes::len", "type": "method", "file_path": "f.php",
         "line_number": 20, "end_line": 22}]}
    found = precision_of({("outside",)}, {("in_tree", "f.php", 10, 12), ("in_tree", "f.php", 20, 22)},
                         blind=ir.blind_to_aggregates(report))
    checked("the struct apart, the method against",
            (found["oracle_blind"], found["answers_unconfirmed"]), (1, 1))


def a_call_compiled_but_not_written_still_confirms():
    """Coverage judges what the line writes; precision, what ran or compiled.

    `CHECK_EQ(…)` compiles `LogMessageVoidify::operator&`, which the C++
    harness sets aside as unwritten — an answer naming it is still right.
    """
    site = ("f.php", 1)
    found = precision_of({("outside",)}, {answer(A)}, also={site: {A, ("outside",)}})
    checked("confirmed by what was compiled", found["answers_confirmed"], 1)
    checked("and coverage untouched", found["in_tree_edges"], 0)


def a_go_interface_call_is_oracle_blind():
    """`callgraph -algo=static` prints no call through an interface, so an
    in-tree answer naming only an interface's method cannot be confirmed."""
    import corpus_go
    site = ("text.go", 56)
    oracle = {site: {"outside"}, ("a.go", 1): {"outside"}}
    said = {site: {"in_tree", "outside"}, ("a.go", 1): {"in_tree"}}
    found = protocol.summarize(corpus_go.compare(oracle, said, {site}))
    checked("interface apart, the concrete one against",
            (found["oracle_blind"], found["answers_unconfirmed"]), (1, 1))


if __name__ == "__main__":
    for check in (
        fewer_answers_never_raise_recall,
        an_external_call_cannot_pay_for_an_internal_one,
        only_a_drawn_edge_can_be_a_false_one,
        saying_outside_about_an_internal_call_is_a_false_claim_of_its_own,
        an_overload_only_answer_is_a_miss_that_says_so,
        a_partial_build_publishes_no_headline,
        an_unknown_target_is_never_scored,
        a_sibling_crates_call_is_set_aside_beside_its_neighbour,
        every_answer_is_judged_not_only_the_paired_ones,
        a_site_the_oracle_never_judged_is_ignored,
        a_constructor_and_its_class_are_one_answer,
        an_override_that_ran_confirms_what_it_overrides,
        overrides_stay_expected_where_the_declaration_ran_too,
        a_construction_the_trace_cannot_see_is_oracle_blind,
        a_rust_aggregate_is_oracle_blind,
        a_call_compiled_but_not_written_still_confirms,
        a_go_interface_call_is_oracle_blind,
    ):
        check()
        print(f"ok  {check.__name__}")
