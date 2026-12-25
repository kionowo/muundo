//! Weighted-memory admission arithmetic, shared by every long-running surface.
//!
//! An analysis holds far more memory than the source it reads: tree-sitter's
//! parse trees and the extracted graphs amplify the input by a large factor
//! (measured ~150× on dense synthetic code — see `core/benches/peak_rss.rs`).
//! A gate that counts only how MANY analyses run at once therefore lets a
//! handful of maximum-size inputs exhaust host RAM, because it never weighs how
//! big each one is allowed to be.
//!
//! [`resolve_memory_admission`] turns a memory budget, the amplification
//! factor, a concurrency cap and a per-request source cap into three numbers a
//! caller admits requests with. It lives here, not in one binary, so the HTTP
//! server (`muundo-server`) and the MCP server (`muundo-mcp`) admit against the
//! SAME formula rather than two that drift apart.

/// One mebibyte, the unit memory permits are counted in. Counting in MiB rather
/// than bytes keeps a multi-GiB budget's permit total inside a `u32` semaphore.
pub const MIB: u64 = 1024 * 1024;

/// Default peak-RSS amplification factor: retained bytes per admitted SOURCE
/// byte (the `MUUNDO_RSS_AMPLIFICATION` env var overrides it). ~150× measured
/// on dense synthetic input (one call-heavy function per few lines), rounded UP
/// to 160 for headroom. Real corpora amplify less, so this is a safe upper
/// bound — an operator who has measured their own corpus lowers it to admit
/// more.
pub const DEFAULT_RSS_AMPLIFICATION: u64 = 160;

/// The smallest per-request source cap any surface will start with. Below this
/// the weighted-memory admission has squeezed `max_total_bytes` down to a value
/// that cannot analyse a codebase worth the name — under a MiB of source, a
/// handful of small files — so a server or MCP process configured into it must
/// **fail at start-up** rather than accept requests it can only answer with a
/// sliver of a tree. Shared so the HTTP server and the MCP server agree on what
/// "a meaningful workload" is.
pub const MIN_EFFECTIVE_TOTAL_BYTES: u64 = MIB;

/// Resolve the weighted-memory admission parameters from the configured budget,
/// amplification factor, concurrency cap and per-request source cap.
///
/// Returns `(effective_max_total_bytes, budget_units, request_weight)`:
/// - `effective_max_total_bytes` is the per-request source cap REDUCED so that
///   `max_concurrent` worst-case analyses fit `server_mem_budget` at the given
///   amplification — never larger than what was configured.
/// - `budget_units` is the semaphore's total permits, in MiB.
/// - `request_weight` is the MiB a request reserves.
///
/// # The rounding invariant
///
/// Permits are whole MiB, so both the total and each reservation round. The
/// **budget rounds DOWN** to whole units (`budget_units`), so the source cap is
/// derived from the whole units available PER CONCURRENT REQUEST
/// (`budget_units / max_concurrent`), not from bytes that are later rounded UP
/// into units in the opposite direction. That is what makes
/// `max_concurrent × request_weight ≤ budget_units` hold for EVERY budget whose
/// `budget_units ≥ max_concurrent` — not only MiB-aligned ones — so a caller
/// that sized `budget_units` for its concurrency can always admit that many
/// requests at once, and none waits forever on a permit the budget cannot give.
/// A budget too small to give each concurrent request a whole unit
/// (`budget_units < max_concurrent`) yields a source cap of zero, which the
/// caller rejects at start-up rather than admitting.
///
/// `request_weight` is always clamped to `budget_units`, so a single
/// `acquire_many(request_weight)` is always eventually satisfiable regardless.
///
/// Pure arithmetic (no env, no I/O), so the invariant is unit-tested directly.
pub fn resolve_memory_admission(
    server_mem_budget: u64,
    rss_amplification: u64,
    max_concurrent: usize,
    configured_total: u64,
) -> (u64, u64, u32) {
    let amp = rss_amplification.max(1);
    let concurrency = max_concurrent.max(1) as u64;
    let budget_units = (server_mem_budget / MIB).max(1);
    // Whole permits each concurrent request may hold. Flooring the DIVISION here
    // (rather than converting a byte cap back into units with a ceiling) is what
    // keeps `concurrency × request_weight ≤ budget_units`: the source cap below
    // is bounded by these whole units, so the weight re-derived from it can
    // never round back up past its share.
    let units_per_request = budget_units / concurrency;
    let safe_total_bytes = units_per_request.saturating_mul(MIB) / amp;
    let max_total_bytes = configured_total.min(safe_total_bytes);
    let request_weight = max_total_bytes
        .saturating_mul(amp)
        .div_ceil(MIB)
        .clamp(1, budget_units) as u32;
    (max_total_bytes, budget_units, request_weight)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_worst_case_fits_the_budget() {
        // 4 GiB, 160×, 4-way: the source cap is reduced so 4 worst-case
        // analyses fit, and the configured ceiling is honoured (reduced, never
        // raised).
        let budget = 4 * 1024 * MIB;
        let (max_total, budget_units, weight) =
            resolve_memory_admission(budget, 160, 4, crate::DEFAULT_MAX_TOTAL_BYTES);
        assert!(
            max_total < crate::DEFAULT_MAX_TOTAL_BYTES,
            "512 MiB must be reduced under 4 GiB/160×/4-way, got {max_total}",
        );
        assert!(
            (weight as u64) <= budget_units,
            "one weight {weight} must fit budget_units {budget_units}, or acquire hangs",
        );
        assert!(
            weight as u64 * 4 <= budget_units,
            "4 concurrent weights ({weight}×4) must fit budget_units {budget_units}",
        );
    }

    #[test]
    fn a_generous_budget_keeps_the_configured_cap() {
        let budget = 512u64 * 1024 * MIB; // 512 GiB
        let configured = 16 * MIB; // 16 MiB source cap
        let (max_total, budget_units, weight) =
            resolve_memory_admission(budget, 160, 4, configured);
        assert_eq!(max_total, configured, "a generous budget keeps the cap");
        assert!(weight as u64 <= budget_units);
        assert!(weight >= 1, "the weight is at least one unit");
    }

    #[test]
    fn the_weight_never_exceeds_the_budget_even_when_tiny() {
        // A budget below one MiB still yields a satisfiable (weight ≤ units)
        // pair rather than a weight that can never be acquired.
        let (_max_total, budget_units, weight) = resolve_memory_admission(1024, 160, 2, u64::MAX);
        assert!((weight as u64) <= budget_units);
    }

    /// Table of budgets chosen to break MiB rounding: values a fraction of a MiB
    /// ABOVE a unit boundary (so the byte cap would round its weight up) at a
    /// range of amplifications and concurrencies. For each, `budget_units ≥
    /// concurrency` must imply `concurrency × weight ≤ budget_units` — the
    /// guarantee the old bytes-then-ceil derivation broke.
    #[test]
    fn no_configuration_lets_the_weights_exceed_the_permits() {
        let amps = [1u64, 2, 37, 160, 999, 4096];
        let concurrencies = [1usize, 2, 3, 4, 7, 16];
        // Budgets that are deliberately NOT whole MiB: one unit plus a sliver,
        // just under a unit, a prime-ish number of bytes, and large aligned ones.
        let budgets = [
            MIB + 1,
            MIB - 1,
            4 * MIB + (MIB / 3),
            4097 * MIB - 1,
            160 * MIB + 12345,
            4 * 1024 * MIB,
            77 * MIB + 7,
            1,
        ];
        for &budget in &budgets {
            for &amp in &amps {
                for &conc in &concurrencies {
                    let (max_total, units, weight) =
                        resolve_memory_admission(budget, amp, conc, u64::MAX);
                    // A single reservation is always satisfiable.
                    assert!(
                        (weight as u64) <= units,
                        "weight {weight} > units {units} (budget={budget} amp={amp} conc={conc})",
                    );
                    // When the budget can give each concurrent request a whole
                    // unit, all of them fit at once.
                    if units >= conc as u64 {
                        assert!(
                            weight as u64 * conc as u64 <= units,
                            "{conc}×{weight} > units {units} (budget={budget} amp={amp})",
                        );
                    }
                    // The reservation covers the worst-case retained RAM for the
                    // source cap it admits: source × amp ≤ weight × MiB.
                    assert!(
                        max_total.saturating_mul(amp) <= weight as u64 * MIB,
                        "reservation {weight}×MiB under-covers {max_total}×{amp} \
                         (budget={budget} conc={conc})",
                    );
                }
            }
        }
    }

    /// Property-style: a cheap deterministic generator (an LCG, no dev-dep)
    /// sweeps many budgets/amps/concurrencies and asserts the same invariants —
    /// so a regression that only bites at an odd budget is still caught.
    #[test]
    fn the_admission_invariants_hold_across_generated_inputs() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 11
        };
        for _ in 0..20_000 {
            // Budgets up to ~64 GiB, amplification 1..=1024, concurrency 1..=32.
            let budget = (next() % (64 * 1024 * MIB)) + 1;
            let amp = (next() % 1024) + 1;
            let conc = (next() % 32) as usize + 1;
            let configured = if next() % 2 == 0 {
                u64::MAX
            } else {
                next() % (MIB * 1024)
            };
            let (max_total, units, weight) =
                resolve_memory_admission(budget, amp, conc, configured);
            assert!((weight as u64) <= units, "weight exceeds units");
            assert!(max_total <= configured, "cap was raised above configured");
            if units >= conc as u64 {
                assert!(
                    weight as u64 * conc as u64 <= units,
                    "concurrency×weight exceeded units (budget={budget} amp={amp} conc={conc})",
                );
            }
            assert!(
                max_total.saturating_mul(amp) <= weight as u64 * MIB,
                "reservation under-covers worst-case RAM (budget={budget} amp={amp} conc={conc})",
            );
        }
    }
}
