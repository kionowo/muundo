//! Fragility score computation — port of `StateVectorComputer._compute_fragility`.

use crate::models::{FragilityLevel, FragilityScore, RiskComponents, RiskIndex};

// Scoring coefficients and classification cutoffs. Named + documented so the
// fragility model is tunable in ONE place instead of via buried literals
// (doctrine: no un-named magic thresholds). Values mirror Python's
// `StateVectorComputer._compute_fragility` exactly — each one moves the score,
// so it lives here, not inline.

/// `avg_fan_out` is normalised by this divisor before contributing to the score.
const FAN_OUT_NORMALIZER: f32 = 20.0;
/// Relative weights of fan-out vs cycles within the dependency sub-score.
const FAN_OUT_WEIGHT: f32 = 0.7;
const CYCLE_WEIGHT: f32 = 0.3;
/// Relative weights of the dependency sub-score vs `(1 - doc_coverage)`.
const DEP_WEIGHT: f32 = 0.6;
const DOC_WEIGHT: f32 = 0.4;
/// Combined-score cutoffs for the fragility level bands.
const CRITICAL_CUTOFF: f32 = 0.75;
const HIGH_CUTOFF: f32 = 0.5;
const MEDIUM_CUTOFF: f32 = 0.25;
/// Risk-factor trigger thresholds (advisory strings only — do not affect score).
const RISK_HIGH_AVG_FAN_OUT: f32 = 10.0;
const RISK_LOW_DOC_COVERAGE: f32 = 0.3;
const RISK_GOD_OBJECT_FAN_OUT: u32 = 20;

/// Aggregated dependency metrics used for fragility computation.
#[derive(Debug, Clone)]
pub struct DependencyMetrics {
    /// Average fan-out per analysed source file.
    pub avg_fan_out: f32,
    /// Maximum fan-out in the codebase.
    pub max_fan_out: u32,
    /// Number of dependency cycles detected.
    pub cycle_count: u32,
    /// Number of analysed source files, including files with no dependency
    /// edges; third-party dependency nodes are excluded. The denominator of
    /// both ratios in the score (fan-out and cycles).
    pub file_count: u32,
}

/// Compute a fragility score from dependency metrics and documentation coverage.
///
/// Mirrors Python's `StateVectorComputer._compute_fragility`:
/// - `combined = dep_score * 0.6 + (1 - doc_coverage) * 0.4`
/// - Thresholds: `>= 0.75 -> Critical`, `>= 0.5 -> High`, `>= 0.25 -> Medium`, else `Low`
pub fn compute_fragility(
    dep_metrics: &DependencyMetrics,
    doc_coverage: f32,
    has_analyzable_content: bool,
) -> FragilityScore {
    // Nothing analyzable — no entities AND no file-level dependency edges — means
    // there is no structure to score. Return a FIXED neutral result instead of
    // letting the `(1 - doc_coverage)` term fabricate a score from an empty
    // denominator, which classified empty/all-empty (and now parsed-but-entity-
    // free) repos inconsistently (e.g. a phantom Medium when doc coverage
    // defaulted to 0). `file_count` (the fan-out denominator) counts files, not
    // content, so it cannot answer "is there anything to analyze?" — hence the explicit
    // flag: a repo of comment-only / empty files has files but no content.
    if !has_analyzable_content {
        return FragilityScore {
            score: 0.0,
            level: FragilityLevel::Low,
            risk_factors: Vec::new(),
        };
    }

    // Dependency score: normalized combination of fan-out and cycles
    let fan_out_score = if dep_metrics.file_count > 0 {
        (dep_metrics.avg_fan_out / FAN_OUT_NORMALIZER).min(1.0)
    } else {
        0.0
    };
    let fan_out_score = finite_or_zero(fan_out_score);

    // No `cycle_count > 0` guard: zero cycles divide to zero anyway, and a
    // branch that cannot change the result only makes a reader re-derive that.
    // The `.max(1)` floor is what actually matters here — it keeps a cycle
    // count from dividing by a zero file count.
    let cycle_score =
        (dep_metrics.cycle_count as f32 / dep_metrics.file_count.max(1) as f32).min(1.0);
    let cycle_score = finite_or_zero(cycle_score);

    let dep_score = fan_out_score * FAN_OUT_WEIGHT + cycle_score * CYCLE_WEIGHT;

    // Combined score
    let combined = dep_score * DEP_WEIGHT + (1.0 - doc_coverage.clamp(0.0, 1.0)) * DOC_WEIGHT;
    let combined = finite_or_zero(combined).clamp(0.0, 1.0);

    FragilityScore {
        score: combined,
        level: fragility_level(combined),
        risk_factors: fragility_risk_factors(dep_metrics, doc_coverage),
    }
}

/// `value`, or `0.0` when it is NaN or infinite, so a degenerate input scores
/// zero rather than poisoning the score.
fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

/// The band a combined score falls in. A score sitting exactly on a cutoff
/// belongs to the upper band. Shared by fragility and the risk index, which
/// use one vocabulary.
fn fragility_level(score: f32) -> FragilityLevel {
    if score >= CRITICAL_CUTOFF {
        FragilityLevel::Critical
    } else if score >= HIGH_CUTOFF {
        FragilityLevel::High
    } else if score >= MEDIUM_CUTOFF {
        FragilityLevel::Medium
    } else {
        FragilityLevel::Low
    }
}

/// The advisory sentences beside a fragility score. Each one names the input
/// past its trigger; none of them changes the score.
fn fragility_risk_factors(dep_metrics: &DependencyMetrics, doc_coverage: f32) -> Vec<String> {
    let mut risk_factors = Vec::new();
    if dep_metrics.avg_fan_out > RISK_HIGH_AVG_FAN_OUT {
        risk_factors.push(format!(
            "High average fan-out ({:.1})",
            dep_metrics.avg_fan_out
        ));
    }
    if dep_metrics.cycle_count > 0 {
        risk_factors.push(format!(
            "{} dependency cycle(s) detected",
            dep_metrics.cycle_count
        ));
    }
    if doc_coverage < RISK_LOW_DOC_COVERAGE {
        risk_factors.push(format!(
            "Low documentation coverage ({:.0}%)",
            doc_coverage * 100.0
        ));
    }
    if dep_metrics.max_fan_out > RISK_GOD_OBJECT_FAN_OUT {
        risk_factors.push(format!(
            "Entity with fan-out of {} (potential god object)",
            dep_metrics.max_fan_out
        ));
    }
    risk_factors
}

// ---------------------------------------------------------------------------
// The combined risk index
// ---------------------------------------------------------------------------
// `fragility` above stays exactly as it is: it is a published field and other
// things read it. What follows is a SECOND index, because measuring the first
// one against eleven of our own crates showed three things wrong with it as a
// summary of maintenance risk.
//
//  1. It is 88–100 % documentation. The doc term is 40 % of the score by
//     weight, and the structural terms contribute 0.007–0.06 in practice, so
//     the number moves when prose is written and barely moves when the code
//     changes.
//  2. `FAN_OUT_NORMALIZER` is 20, and the file-level fan-out it divides ranges
//     from 0.00 to 3.00 across those crates. The term is capped at a seventh of
//     what it can express, and `RISK_GOD_OBJECT_FAN_OUT` (20) never fires
//     either — the largest fan-out measured anywhere was 11.
//  3. Cyclomatic complexity is not in it at all. Six functions were taken from
//     36, 35, 28, 28, 26 and 26 down to 11–19 and the score moved by 0.005.
//
// Every input below is derivable from the published report — `metrics_by_entity`
// for complexity, `dependencies` + `file_hashes` for coupling,
// `dependency_cycles` for cycles, `doc_coverage` for documentation — which is
// what `core/tests/suite/report_arithmetic.rs` holds this to.

/// `avg_fan_out` divisor for the coupling term. Measured file-to-file fan-out
/// across eleven crates spans 0.00–3.00, so 4.0 puts the observed worst case
/// near the top of the range instead of at a fifteenth of it.
const COUPLING_NORMALIZER: f32 = 4.0;
/// Cycles at which the cycle term saturates. A count, not a ratio to file
/// count: one import cycle in a 100-file crate is one architectural defect, and
/// dividing it by 100 says it is nothing.
const CYCLE_SATURATION: f32 = 3.0;
/// A function above this cyclomatic complexity counts toward the spread term.
/// Ten is the conventional line between "read it once" and "read it twice".
const COMPLEXITY_HOT_THRESHOLD: u32 = 10;
/// Divisor for the single worst function. 40 is just above the highest measured
/// anywhere in the workspace (36), so the term reaches 1.0 only for something
/// worse than anything we have shipped.
const COMPLEXITY_PEAK_NORMALIZER: f32 = 40.0;
/// Divisor for the SHARE of functions above the threshold. 5 % saturates:
/// measured shares run from 0 % to 3.3 %.
const COMPLEXITY_SPREAD_NORMALIZER: f32 = 0.05;
/// The peak and the spread weigh the same. One monstrous function and a hundred
/// merely-difficult ones are different problems and neither subsumes the other.
const COMPLEXITY_PEAK_WEIGHT: f32 = 0.5;
const COMPLEXITY_SPREAD_WEIGHT: f32 = 0.5;

/// Weights of the four components. They sum to 1.0 — asserted by
/// `the_risk_weights_are_a_whole`, because a set of weights that does not is a
/// score with a ceiling nobody chose.
const RISK_COMPLEXITY_WEIGHT: f32 = 0.35;
const RISK_COUPLING_WEIGHT: f32 = 0.25;
const RISK_DOC_WEIGHT: f32 = 0.25;
const RISK_CYCLE_WEIGHT: f32 = 0.15;

/// A component at or above this is named in `risk_factors`.
const RISK_COMPONENT_NOTABLE: f32 = 0.5;

/// Cyclomatic complexity across the analysed functions, aggregated.
#[derive(Debug, Clone, Default)]
pub struct ComplexityMetrics {
    /// Functions that carry a cyclomatic measurement.
    pub function_count: u32,
    /// How many of them exceed `COMPLEXITY_HOT_THRESHOLD`.
    pub over_threshold: u32,
    /// The single highest complexity measured.
    pub max_complexity: u32,
}

impl ComplexityMetrics {
    /// Aggregate, where `counted` says whether an entity is one of the
    /// functions someone wrote.
    ///
    /// An ANONYMOUS one is not: the 963 closures PHP-Parser's parsers fill a
    /// table with would lower its share of complex functions by their number
    /// alone. Its complexity is still the code's — a `lambda r: …` of eleven
    /// conditions is one complex function, which pruning took out of its
    /// parent — so it counts toward the worst and the difficult ones, and
    /// not toward how many there are.
    pub fn from_entity_metrics_counting<'a, I>(metrics: I) -> Self
    where
        I: IntoIterator<Item = (&'a crate::models::GraphMetrics, bool)>,
    {
        let mut out = Self::default();
        for (m, counted) in metrics {
            if counted {
                out.function_count += 1;
            }
            if m.cyclomatic_complexity > COMPLEXITY_HOT_THRESHOLD {
                out.over_threshold += 1;
            }
            out.max_complexity = out.max_complexity.max(m.cyclomatic_complexity);
        }
        out
    }

    /// Aggregate from the per-entity metrics the report publishes.
    pub fn from_entity_metrics<'a, I>(metrics: I) -> Self
    where
        I: IntoIterator<Item = &'a crate::models::GraphMetrics>,
    {
        let mut out = Self::default();
        for m in metrics {
            out.function_count += 1;
            if m.cyclomatic_complexity > COMPLEXITY_HOT_THRESHOLD {
                out.over_threshold += 1;
            }
            out.max_complexity = out.max_complexity.max(m.cyclomatic_complexity);
        }
        out
    }
}

/// Compute the combined risk index from the same dependency metrics
/// [`compute_fragility`] uses, plus complexity and documentation.
///
/// Higher is worse, `0.0`–`1.0`, and the level bands are the same four as
/// fragility's so a reader learns one vocabulary rather than two.
pub fn compute_risk_index(
    dep_metrics: &DependencyMetrics,
    complexity_metrics: &ComplexityMetrics,
    doc_coverage: f32,
) -> RiskIndex {
    let coupling = (dep_metrics.avg_fan_out / COUPLING_NORMALIZER).clamp(0.0, 1.0);
    let cycles = (dep_metrics.cycle_count as f32 / CYCLE_SATURATION).clamp(0.0, 1.0);

    let peak =
        (complexity_metrics.max_complexity as f32 / COMPLEXITY_PEAK_NORMALIZER).clamp(0.0, 1.0);
    let spread = if complexity_metrics.function_count > 0 {
        let share =
            complexity_metrics.over_threshold as f32 / complexity_metrics.function_count as f32;
        (share / COMPLEXITY_SPREAD_NORMALIZER).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let complexity = peak * COMPLEXITY_PEAK_WEIGHT + spread * COMPLEXITY_SPREAD_WEIGHT;

    let documentation = 1.0 - doc_coverage.clamp(0.0, 1.0);

    let components = RiskComponents {
        complexity,
        coupling,
        cycles,
        documentation,
    };

    let score = (complexity * RISK_COMPLEXITY_WEIGHT
        + coupling * RISK_COUPLING_WEIGHT
        + cycles * RISK_CYCLE_WEIGHT
        + documentation * RISK_DOC_WEIGHT)
        .clamp(0.0, 1.0);
    let score = finite_or_zero(score);
    let level = fragility_level(score);

    // Name the components that actually drove the number. A score with no
    // reason beside it sends a reader back to guessing which term moved.
    let mut risk_factors = Vec::new();
    for (value, label) in [
        (complexity, "complexity"),
        (coupling, "coupling"),
        (cycles, "cycles"),
        (documentation, "documentation"),
    ] {
        if value >= RISK_COMPONENT_NOTABLE {
            risk_factors.push(format!("{label} at {:.2} of 1.00", value));
        }
    }

    RiskIndex {
        score,
        level,
        components,
        risk_factors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_risk_weights_are_a_whole() {
        // Weights that do not sum to 1.0 give the score a ceiling nobody chose:
        // every codebase would then be reported safer (or worse) than the
        // components say, by a constant no reader can see.
        let total =
            RISK_COMPLEXITY_WEIGHT + RISK_COUPLING_WEIGHT + RISK_DOC_WEIGHT + RISK_CYCLE_WEIGHT;
        assert!(
            (total - 1.0).abs() < 1e-6,
            "the four risk weights sum to {total}, not 1.0"
        );
        let complexity_total = COMPLEXITY_PEAK_WEIGHT + COMPLEXITY_SPREAD_WEIGHT;
        assert!(
            (complexity_total - 1.0).abs() < 1e-6,
            "peak and spread sum to {complexity_total}, not 1.0"
        );
    }

    #[test]
    fn the_worst_codebase_scores_one_and_the_best_scores_zero() {
        // Both ends have to be reachable, or the index cannot say what it
        // claims to say. `fragility` fails this: its fan-out term divides by 20
        // a number that never exceeds 3, so 1.0 is unreachable in practice.
        let worst = compute_risk_index(
            &DependencyMetrics {
                avg_fan_out: 40.0,
                max_fan_out: 40,
                cycle_count: 9,
                file_count: 10,
            },
            &ComplexityMetrics {
                function_count: 10,
                over_threshold: 10,
                max_complexity: 200,
            },
            0.0,
        );
        assert!(
            (worst.score - 1.0).abs() < 1e-6,
            "the worst case scores {}",
            worst.score
        );
        assert_eq!(worst.level, FragilityLevel::Critical);

        let best = compute_risk_index(
            &DependencyMetrics {
                avg_fan_out: 0.0,
                max_fan_out: 0,
                cycle_count: 0,
                file_count: 10,
            },
            &ComplexityMetrics {
                function_count: 10,
                over_threshold: 0,
                max_complexity: 0,
            },
            1.0,
        );
        assert_eq!(best.score, 0.0);
        assert_eq!(best.level, FragilityLevel::Low);
        assert!(best.risk_factors.is_empty());
    }

    #[test]
    fn documentation_no_longer_decides_the_whole_number() {
        // The defect this index exists for: on our own crates `fragility` was
        // 88–100 % documentation. Here a fully undocumented but otherwise clean
        // codebase must land well below a documented one that is a mess.
        let clean_but_undocumented = compute_risk_index(
            &DependencyMetrics {
                avg_fan_out: 0.3,
                max_fan_out: 2,
                cycle_count: 0,
                file_count: 20,
            },
            &ComplexityMetrics {
                function_count: 100,
                over_threshold: 0,
                max_complexity: 6,
            },
            0.0,
        );
        let documented_mess = compute_risk_index(
            &DependencyMetrics {
                avg_fan_out: 3.0,
                max_fan_out: 11,
                cycle_count: 3,
                file_count: 20,
            },
            &ComplexityMetrics {
                function_count: 100,
                over_threshold: 5,
                max_complexity: 36,
            },
            1.0,
        );
        assert!(
            documented_mess.score > clean_but_undocumented.score,
            "a documented mess scores {} and clean undocumented code {} — \
             documentation is still deciding",
            documented_mess.score,
            clean_but_undocumented.score
        );
    }

    #[test]
    fn a_component_that_drove_the_score_is_named() {
        let r = compute_risk_index(
            &DependencyMetrics {
                avg_fan_out: 0.0,
                max_fan_out: 0,
                cycle_count: 0,
                file_count: 10,
            },
            &ComplexityMetrics {
                function_count: 10,
                over_threshold: 0,
                max_complexity: 0,
            },
            0.1,
        );
        assert!(
            r.risk_factors
                .iter()
                .any(|f| f.starts_with("documentation")),
            "documentation at 0.90 must be named: {:?}",
            r.risk_factors
        );
        assert!(
            !r.risk_factors.iter().any(|f| f.starts_with("coupling")),
            "coupling at 0.00 must not be named: {:?}",
            r.risk_factors
        );
    }

    fn deps(
        avg_fan_out: f32,
        max_fan_out: u32,
        cycle_count: u32,
        file_count: u32,
    ) -> DependencyMetrics {
        DependencyMetrics {
            avg_fan_out,
            max_fan_out,
            cycle_count,
            file_count,
        }
    }

    /// A codebase with no dependency signal at all, so `combined` is driven
    /// entirely by `(1 - doc_coverage) * DOC_WEIGHT` — the only way to land on
    /// a band cutoff exactly.
    fn doc_only(doc_coverage: f32) -> FragilityScore {
        compute_fragility(&deps(0.0, 0, 0, 5), doc_coverage, true)
    }

    // ── The formula, as a number ────────────────────────────────────────────

    #[test]
    fn the_combined_score_is_the_formula_the_doc_comment_states() {
        // avg_fan_out 10 over 10 entities, 2 cycles, half documented:
        //   fan_out_score = 10/20            = 0.5
        //   cycle_score   = 2/10             = 0.2
        //   dep_score     = 0.5*0.7 + 0.2*0.3 = 0.41
        //   combined      = 0.41*0.6 + 0.5*0.4 = 0.446
        //
        // One exact number, in the middle of the range. The six tests that were
        // here all sat at Low or Critical, where any arithmetic gives the same
        // verdict — which is why every operator in this function could be
        // swapped without one of them failing.
        let got = compute_fragility(&deps(10.0, 5, 2, 10), 0.5, true).score;
        assert!(
            (got - 0.446).abs() < 1e-5,
            "score {got}, expected 0.446 from the documented formula"
        );
    }

    // The assertions are on constants on purpose: the constants ARE the
    // guarantee, and this exists so changing one has to be deliberate.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn each_pair_of_weights_forms_one_whole() {
        // Fan-out against cycles, then dependencies against documentation.
        // Each pair splits one unit; if a pair did not, `combined` would drift
        // out of [0,1] and the band cutoffs would stop meaning what they say.
        assert!((FAN_OUT_WEIGHT + CYCLE_WEIGHT - 1.0).abs() < 1e-6);
        assert!((DEP_WEIGHT + DOC_WEIGHT - 1.0).abs() < 1e-6);
    }

    // The assertions are on constants on purpose: the constants ARE the
    // guarantee, and this exists so changing one has to be deliberate.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn fan_out_counts_for_more_than_cycles_and_dependencies_for_more_than_docs() {
        // Both are deliberate judgements and nothing else records them.
        assert!(FAN_OUT_WEIGHT > CYCLE_WEIGHT);
        assert!(DEP_WEIGHT > DOC_WEIGHT);
    }

    #[test]
    fn every_input_moves_the_score_in_the_direction_it_should() {
        let base = compute_fragility(&deps(4.0, 5, 1, 10), 0.5, true).score;

        let more_fan_out = compute_fragility(&deps(8.0, 5, 1, 10), 0.5, true).score;
        assert!(more_fan_out > base, "more fan-out did not raise fragility");

        let more_cycles = compute_fragility(&deps(4.0, 5, 3, 10), 0.5, true).score;
        assert!(more_cycles > base, "more cycles did not raise fragility");

        let better_docs = compute_fragility(&deps(4.0, 5, 1, 10), 0.9, true).score;
        assert!(
            better_docs < base,
            "better documentation did not lower fragility"
        );

        // max_fan_out is advisory only — it names a god object, it does not score one.
        let bigger_god = compute_fragility(&deps(4.0, 999, 1, 10), 0.5, true).score;
        assert!(
            (bigger_god - base).abs() < 1e-6,
            "max_fan_out changed the score; it is a risk factor, not a term"
        );
    }

    // ── The sub-scores are capped, and the caps matter ──────────────────────

    #[test]
    fn a_runaway_fan_out_saturates_instead_of_dominating() {
        // Without `.min(1.0)` a single pathological average would push the
        // dependency sub-score past 1 and drown the documentation term, so
        // every such repo would report the same maximal fragility whatever
        // else were true of it.
        let at_cap = compute_fragility(&deps(FAN_OUT_NORMALIZER, 0, 0, 10), 1.0, true).score;
        let far_past =
            compute_fragility(&deps(FAN_OUT_NORMALIZER * 50.0, 0, 0, 10), 1.0, true).score;
        assert!((at_cap - far_past).abs() < 1e-6, "{at_cap} vs {far_past}");
        assert!((at_cap - FAN_OUT_WEIGHT * DEP_WEIGHT).abs() < 1e-5);
    }

    #[test]
    fn more_cycles_than_entities_saturates_too() {
        let many = compute_fragility(&deps(0.0, 0, 500, 3), 1.0, true).score;
        assert!(
            (many - CYCLE_WEIGHT * DEP_WEIGHT).abs() < 1e-5,
            "cycle score was not capped: {many}"
        );
    }

    #[test]
    fn an_average_over_no_entities_contributes_nothing() {
        // `avg_fan_out` is a mean, and a mean over zero entities is not a
        // number the score may use. The `file_count > 0` guard is what stops
        // a stale or fabricated average from scoring a codebase that has no
        // entities to average over.
        let none = compute_fragility(&deps(20.0, 0, 0, 0), 1.0, true);
        assert_eq!(
            none.score, 0.0,
            "an average over zero entities was scored anyway"
        );

        let some = compute_fragility(&deps(20.0, 0, 0, 1), 1.0, true);
        assert!(
            some.score > 0.0,
            "the same average over one entity must score"
        );
    }

    #[test]
    fn cycles_without_entities_do_not_divide_by_zero() {
        // `file_count.max(1)` is the floor. Without it this is 5/0 = inf,
        // and the `is_finite` guard would zero the whole cycle term — turning
        // the worst case into no signal at all.
        let r = compute_fragility(&deps(0.0, 0, 5, 0), 1.0, true);
        assert!(r.score.is_finite());
        assert!(
            (r.score - CYCLE_WEIGHT * DEP_WEIGHT).abs() < 1e-5,
            "{}",
            r.score
        );
    }

    #[test]
    fn documentation_coverage_outside_zero_to_one_is_clamped() {
        // Callers compute this ratio; a 1.2 from a rounding slip must not
        // produce a negative fragility, and a negative must not inflate one.
        assert_eq!(doc_only(2.0).score, doc_only(1.0).score);
        assert_eq!(doc_only(-1.0).score, doc_only(0.0).score);
        assert!(doc_only(2.0).score >= 0.0);
    }

    #[test]
    fn a_non_finite_input_scores_zero_rather_than_nan() {
        // A NaN average fan-out reaching a report would compare false against
        // every cutoff and land in Low — the safest-looking band, from the
        // least trustworthy input. The guards force it to an explicit zero.
        for bad in [f32::NAN, f32::INFINITY] {
            let r = compute_fragility(&deps(bad, 0, 0, 10), 1.0, true);
            assert!(r.score.is_finite(), "a {bad} fan-out produced {}", r.score);
        }
    }

    // ── The bands ───────────────────────────────────────────────────────────

    #[test]
    fn a_score_sitting_exactly_on_a_cutoff_belongs_to_the_upper_band() {
        // Every cutoff is `>=`. A repo scoring exactly 0.25 is Medium, not Low.
        // The difference is what a reader acts on, and a `>` here would put the
        // boundary case in the safer band every time.
        let doc_for = |target: f32| 1.0 - target / DOC_WEIGHT;

        let at_medium = doc_only(doc_for(MEDIUM_CUTOFF));
        assert_eq!(
            at_medium.level,
            FragilityLevel::Medium,
            "score {}",
            at_medium.score
        );

        let just_below = doc_only(doc_for(MEDIUM_CUTOFF) + 1e-3);
        assert_eq!(
            just_below.level,
            FragilityLevel::Low,
            "score {}",
            just_below.score
        );
    }

    // The assertions are on constants on purpose: the constants ARE the
    // guarantee, and this exists so changing one has to be deliberate.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn the_bands_are_ordered_and_each_one_is_reachable() {
        // A step function: as the score rises it may only move up the scale.
        // Cutoffs written out of order would make a band unreachable, and
        // nothing else in the file would notice.
        assert!(CRITICAL_CUTOFF > HIGH_CUTOFF);
        assert!(HIGH_CUTOFF > MEDIUM_CUTOFF);
        assert!(MEDIUM_CUTOFF > 0.0);

        let level_at =
            |avg, cycles, doc| compute_fragility(&deps(avg, 0, cycles, 10), doc, true).level;
        assert_eq!(level_at(0.0, 0, 1.0), FragilityLevel::Low);
        assert_eq!(level_at(0.0, 0, 0.2), FragilityLevel::Medium);
        // 1.0*0.7 * 0.6 + 0.6*0.4 = 0.42 + 0.24 = 0.66
        assert_eq!(level_at(20.0, 0, 0.4), FragilityLevel::High);
        assert_eq!(level_at(20.0, 10, 0.0), FragilityLevel::Critical);
    }

    #[test]
    fn the_score_never_leaves_zero_to_one() {
        // The cutoffs are absolute numbers, so a score outside [0,1] would make
        // "Critical" mean something different from one report to the next.
        for (avg, max, cycles, entities, doc) in [
            (0.0, 0, 0, 1, 1.0),
            (1e9, 9_999, 9_999, 1, 0.0),
            (f32::MAX, 0, 0, 1, 0.0),
        ] {
            let s = compute_fragility(&deps(avg, max, cycles, entities), doc, true).score;
            assert!((0.0..=1.0).contains(&s), "score {s} is outside [0,1]");
        }
    }

    // ── Risk factors are advisory, and each names its own cause ─────────────

    #[test]
    fn a_risk_factor_fires_past_its_trigger_and_not_at_it() {
        // `avg_fan_out > 10`, `doc_coverage < 0.3`, `max_fan_out > 20`: at the
        // trigger value itself the condition is not yet met, and saying
        // otherwise flags the ordinary case in every report.
        let at = compute_fragility(
            &deps(RISK_HIGH_AVG_FAN_OUT, RISK_GOD_OBJECT_FAN_OUT, 0, 10),
            RISK_LOW_DOC_COVERAGE,
            true,
        );
        assert!(
            at.risk_factors.is_empty(),
            "sitting on the triggers raised {:?}",
            at.risk_factors
        );

        let past = compute_fragility(
            &deps(
                RISK_HIGH_AVG_FAN_OUT + 0.1,
                RISK_GOD_OBJECT_FAN_OUT + 1,
                1,
                10,
            ),
            RISK_LOW_DOC_COVERAGE - 0.01,
            true,
        );
        assert_eq!(past.risk_factors.len(), 4, "{:?}", past.risk_factors);
    }

    #[test]
    fn each_risk_factor_names_the_thing_that_caused_it() {
        // Four blocks reading four different fields. One reading its
        // neighbour's produces a report that is wrong in a way only its author
        // could spot.
        let cases: [(&str, DependencyMetrics, f32, &str); 4] = [
            (
                "fan-out",
                deps(15.0, 0, 0, 10),
                1.0,
                "High average fan-out (15.0)",
            ),
            (
                "cycles",
                deps(0.0, 0, 3, 10),
                1.0,
                "3 dependency cycle(s) detected",
            ),
            (
                "docs",
                deps(0.0, 0, 0, 10),
                0.1,
                "Low documentation coverage (10%)",
            ),
            (
                "god object",
                deps(0.0, 30, 0, 10),
                1.0,
                "Entity with fan-out of 30 (potential god object)",
            ),
        ];
        for (label, m, doc, expected) in cases {
            let r = compute_fragility(&m, doc, true);
            assert_eq!(
                r.risk_factors.len(),
                1,
                "{label} alone raised {:?}",
                r.risk_factors
            );
            assert_eq!(r.risk_factors[0], expected, "{label}");
        }
    }

    #[test]
    fn risk_factors_do_not_change_the_score() {
        // The module says they are "advisory strings only". A god object is
        // named, never scored — so two repos identical but for max_fan_out must
        // land on the same number and the same band.
        let quiet = compute_fragility(&deps(5.0, 1, 0, 10), 0.5, true);
        let loud = compute_fragility(&deps(5.0, 500, 0, 10), 0.5, true);
        assert_eq!(quiet.score, loud.score);
        assert_eq!(quiet.level, loud.level);
        assert!(quiet.risk_factors.is_empty() && !loud.risk_factors.is_empty());
    }

    #[test]
    fn test_low_fragility() {
        let metrics = DependencyMetrics {
            avg_fan_out: 2.0,
            max_fan_out: 5,
            cycle_count: 0,
            file_count: 10,
        };
        let result = compute_fragility(&metrics, 0.8, true);
        assert_eq!(result.level, FragilityLevel::Low);
        assert!(result.score < 0.25);
    }

    #[test]
    fn empty_repo_is_neutral_regardless_of_doc_coverage() {
        // No analyzable files → fixed neutral result. Must NOT vary with the
        // doc-coverage term (which used to fabricate a phantom score for empty
        // repos and classify them inconsistently).
        let empty = DependencyMetrics {
            avg_fan_out: 0.0,
            max_fan_out: 0,
            cycle_count: 0,
            file_count: 0,
        };
        for doc in [0.0, 0.5, 1.0] {
            let r = compute_fragility(&empty, doc, false);
            assert_eq!(r.level, FragilityLevel::Low, "empty repo must be neutral");
            assert_eq!(r.score, 0.0);
            assert!(r.risk_factors.is_empty());
        }
    }

    #[test]
    fn parsed_but_entity_free_repo_is_neutral() {
        // Files exist (file_count > 0) but they carry NO analyzable
        // entities and NO file→file edges — comment-only / empty supported files.
        // `has_analyzable_content=false` must yield the SAME neutral result as a
        // truly empty repo, not a phantom Medium from the doc-coverage term.
        let files_no_content = DependencyMetrics {
            avg_fan_out: 0.0,
            max_fan_out: 0,
            cycle_count: 0,
            file_count: 3, // three parsed files, none with an entity
        };
        for doc in [0.0, 0.5, 1.0] {
            let r = compute_fragility(&files_no_content, doc, false);
            assert_eq!(
                r.level,
                FragilityLevel::Low,
                "entity-free repo must be neutral"
            );
            assert_eq!(r.score, 0.0);
        }
    }

    #[test]
    fn isolated_files_no_edges_are_low() {
        // Files exist but nothing couples them (isolated / external-only /
        // state-flow-only, all excluded from the file graph → zero fan-out).
        // With real doc coverage this is Low, not inflated.
        let isolated = DependencyMetrics {
            avg_fan_out: 0.0,
            max_fan_out: 0,
            cycle_count: 0,
            file_count: 5,
        };
        let r = compute_fragility(&isolated, 0.9, true);
        assert_eq!(r.level, FragilityLevel::Low);
        assert!(r.score < 0.25);
    }

    #[test]
    fn test_critical_fragility() {
        let metrics = DependencyMetrics {
            avg_fan_out: 25.0,
            max_fan_out: 40,
            cycle_count: 5,
            file_count: 10,
        };
        let result = compute_fragility(&metrics, 0.0, true);
        assert_eq!(result.level, FragilityLevel::Critical);
        assert!(result.score >= 0.75);
    }

    #[test]
    fn test_empty_codebase() {
        let metrics = DependencyMetrics {
            avg_fan_out: 0.0,
            max_fan_out: 0,
            cycle_count: 0,
            file_count: 0,
        };
        let result = compute_fragility(&metrics, 0.0, false);
        // An empty codebase is now NEUTRAL. Previously the `(1 - doc_coverage)`
        // term fabricated 0.4 → a phantom Medium for a repo with nothing to score
        // (and empty repos were classified inconsistently depending on the doc
        // default). With no analyzable files there is no fragility to report.
        assert_eq!(result.level, FragilityLevel::Low);
        assert_eq!(result.score, 0.0);
    }
}
