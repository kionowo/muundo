"""Version 3 of the corpus measurement contract (standard library only).

Recall counts every known internal expectation, including blind/partial misses.

Precision counts ANSWERS, not expectations (v3). Its unit is one distinct
in-tree target muundo placed at a site the oracle judged: CONFIRMED when it
covers a target the oracle saw there (or a spelling the harness already accepts
as the same call), UNCONFIRMED otherwise. v2 counted expectations, so an extra
answer on a site whose expectations were all matched cost nothing, and 50 wrong
answers beside one unmatched expectation were `ambiguous`, a miss: PHP-Parser
with 963 closure targets invented at one line scored 1.0. The v2 figure is kept
as `precision_matched` for one release, so a before/after stays readable.

Sites the oracle never judged (`not_compiled`, `not_analysed`, `extra`) stay
out of both rates: the oracle is silent about them. An answer of a kind the
oracle provably cannot see is `oracle_blind`, counted apart and never scored.
"""
from collections import Counter

VERSION = 3
UNKNOWN = {"unknown", "undetermined", "unresolved", "unclassified", "parameter", "local", "macro"}
MISSES = {"honest", "missing", "partial", "ambiguous"}
ERRORS = {"wrong_class", "wrong_target"}
EXCLUDED = {"desugared", "not_written", "out_of_scope"}


def targets(value):
    """Flatten both one-target rows and the multi-target missing-site rows."""
    if isinstance(value, str):
        return [(value,)]
    if not value:
        return []
    if all(isinstance(v, str) and v in UNKNOWN | {"in_tree", "outside"} for v in value):
        return [(v,) for v in value]
    if isinstance(value[0], str):
        return [tuple(value)]
    return [target for group in value for target in targets(group)]


UNCONFIRMED = {"not_compiled", "not_analysed", "extra", "unconfirmed"}

# One row per ANSWER, not per expectation: `(site, answer)`. The harness files
# each in-tree target it placed at a judged site under one of these, and the
# counter each feeds is what `precision` divides.
ANSWERS = {
    "answer_confirmed": "answers_confirmed",
    "answer_unconfirmed": "answers_unconfirmed",
    "answer_oracle_blind": "answers_oracle_blind",
}


OUTCOME = {"agreed": "correct"}


def outcome_of(bucket):
    """correct, missed or wrong — the three things a judged expectation can be."""
    if bucket in OUTCOME:
        return OUTCOME[bucket]
    if bucket in MISSES:
        return "missed"
    if bucket in ERRORS:
        return "wrong"
    raise ValueError(f"unscored bucket: {bucket}")


def judged(counts, bucket, kind):
    """Can the oracle judge this expectation at all? Count why not, if not."""
    if bucket in EXCLUDED:
        counts["excluded_expectations"] += 1
        return False
    if kind in UNKNOWN or bucket == "oracle_unknown":
        counts["oracle_unknown"] += 1
        return False
    if kind not in {"in_tree", "outside"}:
        raise ValueError(f"unknown oracle target: {kind!r}")
    return True


def named_the_method_only(row):
    """Did the answer place the call and leave only the overload open?"""
    return any(a[0] == "overload_unnamed" for a in targets(row[2] if len(row) > 2 else []))


def claimed_in_tree(row):
    """Did the answer DRAW an edge? Only a drawn edge can be a false one.

    Saying `outside` about an internal call draws nothing, so it costs recall and
    never precision.
    """
    return any(a[0] == "in_tree" for a in targets(row[2] if len(row) > 2 else []))


def claimed_outside(row):
    """Did the answer say the call LEFT the tree?

    `outside` is an assertion too: a consumer drops that call from the graph on
    the strength of it. Said about an internal call it is a false claim, and it
    draws no edge, so `precision` cannot see it. `outside_precision` can.
    """
    return any(a[0] == "outside" for a in targets(row[2] if len(row) > 2 else []))


def score_one(counts, bucket, kind, row):
    """File ONE oracle expectation under the bucket its comparison put it in."""
    if not judged(counts, bucket, kind):
        return
    result = outcome_of(bucket)
    counts[kind + "_expected"] += 1
    counts[f"{kind}_{result}"] += 1
    if result == "wrong" and claimed_in_tree(row):
        counts["false_in_tree"] += 1
    if result == "wrong" and kind == "in_tree" and claimed_outside(row):
        counts["false_outside"] += 1
    if result == "missed" and named_the_method_only(row):
        # A miss, and a readable one: the answer reached the right type and the
        # right method name, and only which OVERLOAD stayed open.
        counts[kind + "_overload_unnamed"] += 1


def summarize(found, *, unit="site_target", target_domain="declaration_position"):
    """Reduce a comparison without mixing external calls into internal recall."""
    counts = Counter()
    buckets = {}
    for bucket, rows in found.items():
        if bucket in ANSWERS:
            counts[ANSWERS[bucket]] += len(rows)
            buckets[bucket] = {"in_tree": len(rows)}
            continue
        bucket_counts = Counter()
        for row in rows:
            if bucket in UNCONFIRMED:
                counts["unconfirmed_sites"] += 1
                continue
            for target in targets(row[1]):
                bucket_counts[target[0]] += 1
                score_one(counts, bucket, target[0], row)
        buckets[bucket] = dict(bucket_counts)
    result = finish(counts)
    result.update(unit=unit, target_domain=target_domain, buckets=buckets,
                  precision_scope="oracle_judged_answers",
                  oracle_status="observed")
    return result


def rate(part, whole):
    """`part / whole` to four places, `None` where there is nothing to divide."""
    return round(part / whole, 4) if whole else None


def finish(counts):
    """Rates have separate denominators; wrong external calls cannot hurt recall."""
    counts = Counter(counts)
    named = counts["in_tree_correct"]
    expected = counts["in_tree_expected"]
    false = counts["false_in_tree"]
    left = counts["outside_correct"]
    false_outside = counts["false_outside"]
    confirmed = counts["answers_confirmed"]
    unconfirmed = counts["answers_unconfirmed"]
    return {
        "protocol_version": VERSION,
        "counts": dict(counts),
        "named": named,
        "missed": counts["in_tree_missed"],
        "wrong": counts["in_tree_wrong"],
        "false_in_tree": false,
        "left": left,
        "false_outside": false_outside,
        "in_tree_edges": expected,
        "overload_unnamed": counts["in_tree_overload_unnamed"],
        "coverage": rate(named, expected),
        # OF THE ANSWERS, not of the expectations: see the module's docstring.
        "precision": rate(confirmed, confirmed + unconfirmed),
        "answers_confirmed": confirmed,
        "answers_unconfirmed": unconfirmed,
        "oracle_blind": counts["answers_oracle_blind"],
        # v2's figure, for one release: matched expectations against the false
        # edges a 1-vs-1 leftover pairing could see.
        "precision_matched": rate(named, named + false),
        # Undefined where the oracle records no external call at all — javac
        # and GNAT — because every `outside` is then judged against an internal
        # target and the column would read 0.000 about a rule that may be right.
        "outside_precision": (round(left / (left + false_outside), 4)
                              if counts["outside_expected"] and left + false_outside else None),
    }


def combine(measurements, *, unit, target_domain):
    """One measurement out of several — the counts add, the rates are rederived.

    Averaging two percentages would weight a small corpus like a large one.
    """
    counts = Counter()
    for measurement in measurements:
        counts.update(measurement["counts"])
    result = finish(counts)
    result.update(unit=unit, target_domain=target_domain,
                  precision_scope="oracle_judged_answers", oracle_status="observed")
    return result


def build_scope(measurement, built, skipped):
    """A partial build has an observed rate, never an unqualified headline."""
    result = dict(measurement)
    result.update(units_built=built, units_skipped=skipped,
                  observed_coverage=measurement["coverage"])
    if skipped or not built:
        result.update(oracle_status="partial" if built else "empty", coverage=None)
    return result
