//! What a caller outside this crate can do with the byte budget.
//!
//! `ByteBudget` holds four quantities that only make sense together: the
//! capacity claimed, the bytes a read actually delivered, the bytes committed,
//! and how many reservations hold observed bytes. The last two decide whether a
//! waiter may conclude the workload is over budget, so a caller that can move
//! one without the others can leave a holder nothing will ever retire — a
//! phantom that permanently disables the deadlock proof. `grow_observed(0)` did
//! exactly that until it became a no-op.
//!
//! So the rule is: **claiming bytes goes through `BudgetReservation`, which owns
//! the whole lifecycle and gives everything back on `commit` or on `Drop`.**
//! This file is that rule, checked from OUTSIDE the crate — the only place the
//! distinction between `pub` and `pub(crate)` is visible at all. Inside
//! `parser::tests` every method is reachable regardless of its visibility, which
//! is why a unit test cannot guard this.
//!
//! The behaviour these boundaries protect is pinned by
//! `a_zero_byte_claim_leaves_no_phantom_holder` and
//! `two_grown_readers_do_not_wait_for_each_other_forever` in the parser.

use muundo_core::parser::{BudgetReservation, ByteBudget};

/// The owned path works: claim, read back the diagnostics, give it all back.
#[test]
fn a_caller_outside_the_crate_can_use_a_reservation() {
    let budget = ByteBudget::new(1_000);

    {
        let mut reservation = BudgetReservation::new(Some(&budget));
        reservation
            .grow_observed(400)
            .expect("400 fits inside 1000");
        assert_eq!(budget.observed(), 400, "the bytes are counted");
        assert_eq!(budget.in_flight(), 400, "and so is the capacity");
        assert!(budget.available() <= 600);
    }

    // Dropped: everything it held came back.
    assert_eq!(budget.observed(), 0, "observed bytes were not returned");
    assert_eq!(budget.in_flight(), 0, "capacity was not returned");
    assert_eq!(budget.committed(), 0);
}

/// A zero-byte claim is a no-op through the public path too.
///
/// The unit test asserts the counter; this asserts that the shape reaching an
/// outside caller is the same one.
#[test]
fn claiming_nothing_through_the_public_path_leaves_nothing_behind() {
    let budget = ByteBudget::new(100);
    {
        let mut reservation = BudgetReservation::new(Some(&budget));
        reservation
            .grow_observed(0)
            .expect("claiming nothing succeeds");
    }
    assert_eq!(budget.observed(), 0);
    assert_eq!(budget.in_flight(), 0);

    // And the budget still works afterwards — a phantom holder would show up
    // here as a claim that can never be proven over budget.
    let mut reservation = BudgetReservation::new(Some(&budget));
    reservation.grow_observed(60).expect("60 fits");
    let second = reservation.grow_observed(60);
    assert!(
        second.is_err(),
        "120 bytes against a 100-byte cap must be refused, and would not be if \
         the zero claim had left a holder behind",
    );
}

// The compile-fail proofs live in `core/src/lib.rs`, on the `parser` module.
//
// They were written here first and ran nowhere: `cargo test --doc` only builds
// doc tests for the LIBRARY target, so a ```compile_fail block in `tests/` is
// read by nobody. Checked by running `--doc` and counting zero tests.
