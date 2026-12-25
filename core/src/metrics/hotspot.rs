//! Hotspot detection: entities with high combined metric scores.

use std::collections::BTreeMap;

use crate::models::{GraphMetrics, Hotspot};

/// Default weights for hotspot scoring, in HUNDREDTHS.
///
/// Integers, because the gate is an equality in disguise. The three weights sum
/// to one and the metrics are counts, so a score lands exactly on the threshold
/// often: `fan_out 6, cyclomatic 1, depth 2` is 2.10 + 0.40 + 0.50 = 3.00. In
/// `f32` that comparison keeps the entity and in `f64` it drops it
/// (2.999 999 999 999 999 6), so an auditor recomputing the list in another
/// language got a different list — on a report whose whole purpose is to be
/// checked by somebody else. Measured: one entity of 12 218 in a real tree.
///
/// Hundredths are exact for these weights in every language that has integers,
/// and the published `score` stays the decimal a reader expects.
const WEIGHT_FAN_OUT: u32 = 35;
const WEIGHT_CYCLOMATIC: u32 = 40;
const WEIGHT_DEPTH: u32 = 25;
const SCORE_SCALE: f32 = 100.0;

/// Per-metric trigger thresholds for the advisory `reasons` strings (do not
/// affect the score or the `threshold` gate — named so they are tunable in one
/// place instead of buried as inline literals).
///
/// ONE PER TERM OF THE SCORE, and no other. A reason says why an entity is on
/// the list; fan-in is not in the score, and a reason citing it named a cause
/// that put nothing there.
const REASON_FAN_OUT: u32 = 10;
const REASON_CYCLOMATIC: u32 = 10;
const REASON_DEPTH: u32 = 5;

/// Compute hotspots from per-entity graph metrics.
///
/// Scores each entity by a weighted combination of fan-out, cyclomatic complexity, and depth.
/// Returns entities sorted by descending score.
pub fn compute_hotspots(
    metrics_by_entity: &BTreeMap<String, GraphMetrics>,
    threshold: f32,
) -> Vec<Hotspot> {
    // The caller still names the gate in the units a reader thinks in.
    //
    // UPWARD, so every threshold keeps ordering against a score that can only
    // be a whole number of hundredths: `12.5001` must still exclude `12.50`,
    // and rounding to nearest would have made it include it.
    let threshold_hundredths = (threshold * SCORE_SCALE).ceil().max(0.0) as u32;
    let mut hotspots: Vec<Hotspot> = metrics_by_entity
        .iter()
        .filter_map(|(name, m)| {
            // Saturating, because a metric is a count read off an untrusted
            // report and the product must not wrap into a low score.
            let hundredths = m
                .fan_out
                .saturating_mul(WEIGHT_FAN_OUT)
                .saturating_add(m.cyclomatic_complexity.saturating_mul(WEIGHT_CYCLOMATIC))
                .saturating_add(m.depth.saturating_mul(WEIGHT_DEPTH));
            if hundredths < threshold_hundredths {
                return None;
            }
            let score = hundredths as f32 / SCORE_SCALE;

            let mut reasons = Vec::new();
            if m.fan_out > REASON_FAN_OUT {
                reasons.push(format!("high fan-out ({})", m.fan_out));
            }
            if m.cyclomatic_complexity > REASON_CYCLOMATIC {
                reasons.push(format!(
                    "high cyclomatic complexity ({})",
                    m.cyclomatic_complexity
                ));
            }
            if m.depth > REASON_DEPTH {
                reasons.push(format!("deep call depth ({})", m.depth));
            }

            Some(Hotspot {
                entity: name.clone(),
                score,
                reasons,
            })
        })
        .collect();

    hotspots.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hotspots
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build metrics with every field named, so a test that cares about one of
    /// them says which one.
    fn metrics(fan_in: u32, fan_out: u32, cyclomatic_complexity: u32, depth: u32) -> GraphMetrics {
        GraphMetrics {
            fan_in,
            fan_out,
            cyclomatic_complexity,
            depth,
        }
    }

    fn one(name: &str, m: GraphMetrics) -> BTreeMap<String, GraphMetrics> {
        BTreeMap::from([(name.to_string(), m)])
    }

    fn score_of(m: GraphMetrics, threshold: f32) -> Option<f32> {
        compute_hotspots(&one("e", m), threshold)
            .first()
            .map(|h| h.score)
    }

    // ── The score is a formula, and the formula is the product ──────────────

    #[test]
    fn the_score_is_the_weighted_sum_it_claims_to_be() {
        // 10*0.35 + 20*0.40 + 4*0.25 = 3.5 + 8.0 + 1.0 = 12.5.
        //
        // Written as one exact number rather than as ordering or emptiness:
        // this file decides which functions a compliance report flags as
        // risky, and every arithmetic operator in it could be swapped without
        // a single test noticing. A ranking computed from `*` where `+` was
        // meant is still a ranking — it is just a different one, produced with
        // no error anywhere.
        let got = score_of(metrics(0, 10, 20, 4), 0.0).expect("the entity was dropped");
        assert!(
            (got - 12.5).abs() < 1e-5,
            "score {got}, expected 12.5 = 10*{WEIGHT_FAN_OUT} + 20*{WEIGHT_CYCLOMATIC} + 4*{WEIGHT_DEPTH}"
        );
    }

    #[test]
    fn the_weights_form_one_whole() {
        // The three weights split a single unit of risk between them. If they
        // did not sum to 1, a "score" would not be comparable to a threshold
        // in any stable unit, and raising the number of metrics would silently
        // inflate every score.
        //
        // In hundredths, so the sum is exact rather than within an epsilon —
        // which is the same reason the gate itself counts in hundredths.
        let total = WEIGHT_FAN_OUT + WEIGHT_CYCLOMATIC + WEIGHT_DEPTH;
        assert_eq!(total, 100, "the weights sum to {total} hundredths, not 100");
    }

    /// The gate answers the same in every language that has integers.
    ///
    /// The weights sum to one and the metrics are counts, so a score lands
    /// exactly on the threshold for ordinary shapes: `fan_out 6, cyclomatic 1,
    /// depth 2` is 2.10 + 0.40 + 0.50 = 3.00. Computed in binary floating
    /// point that comparison keeps the entity at 32 bits and drops it at 64,
    /// so an auditor recomputing the list got a different list — on a report
    /// whose purpose is to be checked by somebody else. One entity of 12 218
    /// in a real tree sat on it.
    #[test]
    fn a_score_landing_exactly_on_the_threshold_is_a_hotspot() {
        let exactly_three = score_of(metrics(0, 6, 1, 2), 3.0)
            .expect("a score of exactly the threshold is not below it");
        assert!(
            (exactly_three - 3.0).abs() < 1e-6,
            "score {exactly_three}, expected exactly 3.0",
        );
        // And one hundredth under it is not.
        assert!(
            score_of(metrics(0, 6, 1, 2), 3.01).is_none(),
            "3.00 is below a threshold of 3.01",
        );
    }

    // The assertions are on constants on purpose: the constants ARE the
    // guarantee, and this exists so changing one has to be deliberate.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn complexity_weighs_more_than_the_other_two() {
        // A deliberate judgement, and the only thing recording it. Branching
        // is what makes code hard to verify; calling many things, or sitting
        // deep in a call chain, matters less. Flattening the weights would
        // change every ranking the product publishes.
        assert!(WEIGHT_CYCLOMATIC > WEIGHT_FAN_OUT);
        assert!(WEIGHT_FAN_OUT > WEIGHT_DEPTH);
    }

    #[test]
    fn each_scored_metric_moves_the_score_and_fan_in_does_not() {
        // Dropping a term from the sum leaves a score that still looks like a
        // score. And fan_in is deliberately NOT scored — being widely called
        // is not by itself a risk — so it must move nothing.
        let base = score_of(metrics(0, 1, 1, 1), 0.0).unwrap();

        for (label, more) in [
            ("fan_out", metrics(0, 2, 1, 1)),
            ("cyclomatic", metrics(0, 1, 2, 1)),
            ("depth", metrics(0, 1, 1, 2)),
        ] {
            let raised = score_of(more, 0.0).unwrap();
            assert!(
                raised > base,
                "raising {label} left the score at {raised}; it contributes nothing"
            );
        }

        let more_fan_in = score_of(metrics(99, 1, 1, 1), 0.0).unwrap();
        assert!(
            (more_fan_in - base).abs() < 1e-6,
            "fan_in changed the score from {base} to {more_fan_in}; it is an \
             advisory reason, not a scored metric"
        );
    }

    // ── The threshold gate ──────────────────────────────────────────────────

    #[test]
    fn an_entity_exactly_at_the_threshold_is_reported() {
        // The gate is `score < threshold -> drop`, so equality is INCLUDED.
        // Someone who sets --threshold 12.5 after reading a score of 12.5
        // expects to see that entity again; an off-by-one here makes the tool
        // disagree with the number it just printed.
        let exactly = || metrics(0, 10, 20, 4); // 12.5
        assert_eq!(
            compute_hotspots(&one("e", exactly()), 12.5).len(),
            1,
            "12.5 < 12.5 was treated as true"
        );
        assert_eq!(compute_hotspots(&one("e", exactly()), 12.5001).len(), 0);
    }

    #[test]
    fn a_threshold_of_zero_keeps_everything() {
        let mut all = BTreeMap::new();
        all.insert("a".to_string(), metrics(0, 0, 0, 0));
        all.insert("b".to_string(), metrics(0, 1, 1, 1));
        assert_eq!(compute_hotspots(&all, 0.0).len(), 2);
    }

    // ── The order is the answer ─────────────────────────────────────────────

    #[test]
    fn hotspots_come_back_worst_first() {
        // The caller reads the top of this list. Reversed, the report leads
        // with the safest code in the tree and calls it the risk.
        let mut all = BTreeMap::new();
        all.insert("mild".to_string(), metrics(0, 1, 2, 1));
        all.insert("worst".to_string(), metrics(0, 30, 40, 9));
        all.insert("middling".to_string(), metrics(0, 5, 8, 3));

        let ranked = compute_hotspots(&all, 0.0);
        let names: Vec<&str> = ranked.iter().map(|h| h.entity.as_str()).collect();
        assert_eq!(names, ["worst", "middling", "mild"], "{ranked:?}");
        assert!(
            ranked.windows(2).all(|w| w[0].score >= w[1].score),
            "the scores are not descending: {ranked:?}"
        );
    }

    // ── Reasons are advisory, and each names its own metric ─────────────────

    #[test]
    fn a_reason_fires_above_its_trigger_and_not_at_it() {
        // Every trigger is a strict `>`. At exactly the trigger value the
        // metric is not yet "high", and saying otherwise would flag the
        // ordinary case in every report.
        let at = metrics(0, REASON_FAN_OUT, REASON_CYCLOMATIC, REASON_DEPTH);
        let reasons = &compute_hotspots(&one("e", at), 0.0)[0].reasons;
        assert!(
            reasons.is_empty(),
            "metrics sitting exactly on their triggers raised {reasons:?}"
        );

        let above = metrics(
            0,
            REASON_FAN_OUT + 1,
            REASON_CYCLOMATIC + 1,
            REASON_DEPTH + 1,
        );
        assert_eq!(compute_hotspots(&one("e", above), 0.0)[0].reasons.len(), 3);
    }

    #[test]
    fn each_reason_names_the_metric_that_caused_it() {
        // Three near-identical blocks reading three different fields: a
        // copy-paste that leaves one of them reading its neighbour produces a
        // report that is wrong in a way only its author could spot.
        for (field, m, expect, value) in [
            (
                "fan-out",
                metrics(0, REASON_FAN_OUT + 7, 0, 0),
                "high fan-out",
                REASON_FAN_OUT + 7,
            ),
            (
                "cyclomatic",
                metrics(0, 0, REASON_CYCLOMATIC + 7, 0),
                "high cyclomatic complexity",
                REASON_CYCLOMATIC + 7,
            ),
            (
                "depth",
                metrics(0, 0, 0, REASON_DEPTH + 7),
                "deep call depth",
                REASON_DEPTH + 7,
            ),
        ] {
            let reasons = &compute_hotspots(&one("e", m), 0.0)[0].reasons;
            assert_eq!(reasons.len(), 1, "{field} alone raised {reasons:?}");
            assert!(reasons[0].starts_with(expect), "{field}: {reasons:?}");
            assert!(
                reasons[0].contains(&value.to_string()),
                "{field}: the reason does not carry the value that triggered it: {reasons:?}"
            );
        }
    }

    #[test]
    fn a_reason_names_only_a_term_of_the_score() {
        // Called from everywhere and simple itself: fan-in far past any
        // threshold, and no term of the score past its trigger. The entity is
        // listed for its score, and nothing in it says fan-in put it there.
        let m = metrics(500, REASON_FAN_OUT, REASON_CYCLOMATIC, REASON_DEPTH);
        let listed = compute_hotspots(&one("e", m), 0.0);
        assert!(listed[0].reasons.is_empty(), "{:?}", listed[0].reasons);
    }

    #[test]
    fn a_hotspot_with_no_reason_is_still_a_hotspot() {
        // The module says the reason triggers "do not affect the score or the
        // `threshold` gate". So an entity that clears the threshold on the
        // combination of three unremarkable metrics must still be reported —
        // which is exactly the case a reviewer would otherwise never see.
        let spread = metrics(0, REASON_FAN_OUT, REASON_CYCLOMATIC, REASON_DEPTH);
        let found = compute_hotspots(&one("e", spread), 1.0);
        assert_eq!(
            found.len(),
            1,
            "an entity above the threshold was dropped for lack of a reason"
        );
        assert!(found[0].reasons.is_empty());
        assert!(found[0].score > 1.0);
    }

    #[test]
    fn an_empty_graph_produces_no_hotspots() {
        assert!(compute_hotspots(&BTreeMap::new(), 0.0).is_empty());
    }

    #[test]
    fn test_no_hotspots_below_threshold() {
        let mut metrics = BTreeMap::new();
        metrics.insert(
            "small_func".to_string(),
            GraphMetrics {
                fan_in: 1,
                fan_out: 1,
                cyclomatic_complexity: 1,
                depth: 1,
            },
        );
        let hotspots = compute_hotspots(&metrics, 100.0);
        assert!(hotspots.is_empty());
    }

    #[test]
    fn test_hotspot_detected() {
        let mut metrics = BTreeMap::new();
        metrics.insert(
            "complex_func".to_string(),
            GraphMetrics {
                fan_in: 20,
                fan_out: 15,
                cyclomatic_complexity: 25,
                depth: 8,
            },
        );
        let hotspots = compute_hotspots(&metrics, 1.0);
        assert_eq!(hotspots.len(), 1);
        assert_eq!(hotspots[0].entity, "complex_func");
        assert!(!hotspots[0].reasons.is_empty());
    }
}
