//! Propagator for integer division.
//!
//! The constraint is `quotient = dividend / divisor` where `/` is the *truncated* integer division
//! (rounding towards zero), i.e., the semantics of the `/` operator in Rust/C/Java and of `int_div` in MiniZinc.
//! The constraint additionally requires that `divisor != 0`.
//!
//! # Propagation
//!
//! The propagator reasons on the bounds of the three variables. The divisor domain is split into its strictly
//! positive and strictly negative parts. Each part is handled by [`restrict_positive_divisor`] (the negative part
//! being reduced to the positive one by symmetry, as `a / b = (-a) / (-b) = -(a / -b)`).
//! The new bounds of each variable are the union (convex hull) of the bounds obtained in each part.
//!
//! In each part (`divisor > 0`), we use the fact that `dividend / divisor` is monotone in each of its arguments:
//!  - non-decreasing in `dividend`
//!  - non-increasing in `divisor` if `dividend >= 0` and non-decreasing if `dividend <= 0`.
//!
//! # Explanations
//!
//! Each inference is explained by the bounds of all variables (and the activity of the constraint) at the time
//! of the inference. This is correct (but not minimal), because all inferences are made solely from those bounds.

use crate::core::{
    INT_CST_MAX, INT_CST_MIN, Lit, LongCst, Var, cst_int_to_long, cst_long_to_int_clamped,
    state::{Cause, Domains, DomainsSnapshot, Explanation},
};
use crate::prelude::*;
use crate::reasoners::{
    Contradiction,
    cp::{DynPropagator, Propagator, PropagatorId, UserPropagator, Watches},
};

/// A propagator for the integer division `active => (quotient = dividend / divisor)`, where the division
/// is truncated (rounds towards zero) and the divisor must be different from zero.
///
/// It must be the case that `valid` is the presence of `active` and that `valid` implies the presence of
/// all three variables.
///
/// Propagation is performed only when the constraint is known to be active.
/// When the constraint is not yet known to be active, the propagator may deactivate it if it detects that
/// the constraint cannot be satisfied with the current bounds.
///
/// The variables are not required to be distinct (e.g. `x = x / y` is supported), in which case
/// the propagation remains correct but is weaker.
#[derive(Clone, Debug)]
pub(crate) struct DivPropagator {
    pub quotient: Var,
    pub dividend: Var,
    pub divisor: Var,
    pub active: Lit,
    pub valid: Lit,
}

/// Lower and upper bounds of a variable.
type Bounds = (LongCst, LongCst);

impl Propagator for DivPropagator {
    fn setup(&self, id: PropagatorId, context: &mut Watches) {
        context.add_watch(self.quotient, id);
        context.add_watch(self.dividend, id);
        context.add_watch(self.divisor, id);
        context.add_lit_watch(self.active, id);
        context.add_lit_watch(self.valid, id);
    }

    fn propagate(&mut self, domains: &mut Domains, cause: Cause) -> Result<(), Contradiction> {
        if domains.entails(!self.valid) || domains.entails(!self.active) {
            // constraint is necessarily inactive, no propagations can be made
            return Ok(());
        }
        let active = domains.entails(self.active) && domains.entails(self.valid);

        // Iterate until a fixed point is reached (one pass is not necessarily idempotent,
        // because the variables are not processed simultaneously, and some may be aliased).
        loop {
            let Some((dividend, divisor, quotient)) = restrict(
                bounds(domains, self.dividend),
                bounds(domains, self.divisor),
                bounds(domains, self.quotient),
            ) else {
                // No solution in the current bounds, the constraint must be inactive.
                // If it is known to be active, this will result in a contradiction.
                domains.set(!self.active, cause)?;
                return Ok(());
            };
            if !active {
                // the constraint may be inactive, we cannot propagate to the variables
                return Ok(());
            }
            let mut changed = set_bounds(domains, self.dividend, dividend, cause)?;
            changed |= set_bounds(domains, self.divisor, divisor, cause)?;
            changed |= set_bounds(domains, self.quotient, quotient, cause)?;
            if !changed {
                return Ok(());
            }
        }
    }

    fn explain(&self, literal: Lit, state: &DomainsSnapshot, out_explanation: &mut Explanation) {
        // All inferences (including the deactivation of the constraint) are derived exclusively from the bounds of the variables.
        // The derivation of `!active` holds regardless of the activity of the constraint.
        // All other inferences are only made when the constraint is active.
        if literal != !self.active && self.active != Lit::TRUE {
            out_explanation.push(self.active);
            out_explanation.push(self.valid);
        }
        let vars = [self.quotient, self.dividend, self.divisor];
        for (i, &var) in vars.iter().enumerate() {
            if vars[..i].contains(&var) {
                continue; // aliased variable, already in the explanation
            }
            out_explanation.push(var.geq(state.lb(var)));
            out_explanation.push(var.leq(state.ub(var)));
        }
    }

    fn clone_box(&self) -> Box<dyn Propagator> {
        Box::new(self.clone())
    }
}

impl UserPropagator for DivPropagator {
    fn get_propagators(&self) -> Vec<DynPropagator> {
        vec![self.clone().into()]
    }

    fn satisfied(&self, sol: &Solution) -> bool {
        if !sol.entails(self.active) || !sol.entails(self.valid) {
            return true; // out of scope or inactive => always holds
        }
        match (sol.eval(self.quotient), sol.eval(self.dividend), sol.eval(self.divisor)) {
            // note: `checked_div` returns `None` on a division by zero
            (Some(q), Some(n), Some(d)) => n.checked_div(d) == Some(q),
            _ => panic!("Constraint is within validity scope but has absent elements in solution."),
        }
    }
}

fn bounds(domains: &Domains, var: Var) -> Bounds {
    let (lb, ub) = domains.bounds(var);
    (cst_int_to_long(lb), cst_int_to_long(ub))
}

/// Sets the bounds of the variable, returning true if any of them changed.
fn set_bounds(domains: &mut Domains, var: Var, (lb, ub): Bounds, cause: Cause) -> Result<bool, Contradiction> {
    // values are within the original bounds of the variable, so the clamping has no effect
    debug_assert!(INT_CST_MIN as LongCst <= lb && ub <= INT_CST_MAX as LongCst);
    let changed_lb = domains.set_lb(var, cst_long_to_int_clamped(lb), cause)?;
    let changed_ub = domains.set_ub(var, cst_long_to_int_clamped(ub), cause)?;
    Ok(changed_lb || changed_ub)
}

/// Given bounds of the `dividend`, `divisor` and `quotient`, returns new (tighter or equal) bounds
/// for these, in the same order.
/// Returns `None` if there is no solution to `quotient = dividend / divisor` within the given bounds.
fn restrict(dividend: Bounds, divisor: Bounds, quotient: Bounds) -> Option<(Bounds, Bounds, Bounds)> {
    // part of the solution space where the divisor is strictly positive
    let positive = if divisor.1 >= 1 {
        restrict_positive_divisor(dividend, (divisor.0.max(1), divisor.1), quotient)
    } else {
        None
    };
    // part of the solution space where the divisor is strictly negative
    // We reduce it to the positive case by noting that  `q = n / d   <=>   -q = n / -d`
    let negative = if divisor.0 <= -1 {
        restrict_positive_divisor(dividend, neg((divisor.0, divisor.1.min(-1))), neg(quotient))
            .map(|(n, d, q)| (n, neg(d), neg(q)))
    } else {
        None
    };
    match (positive, negative) {
        (None, None) => None,
        (Some(x), None) | (None, Some(x)) => Some(x),
        (Some((n1, d1, q1)), Some((n2, d2, q2))) => Some((hull(n1, n2), hull(d1, d2), hull(q1, q2))),
    }
}

/// Same as [`restrict`] but requires the divisor to be strictly positive (`divisor.0 >= 1`).
///
/// The returned bounds are such that:
///  - the bounds of the divisor are exact: each value of the divisor in the bounds has a support (a value
///    of dividend and quotient in their bounds that satisfies the constraint)
///  - the bounds of the dividend are exact (w.r.t. the restricted divisor and the quotient)
///  - the bounds of the quotient are the hull of `dividend / divisor` over the restricted bounds of the dividend and
///    divisor (intersected with the original quotient bounds)
fn restrict_positive_divisor(
    (n_lb, n_ub): Bounds,
    (d_lb, d_ub): Bounds,
    (q_lb, q_ub): Bounds,
) -> Option<(Bounds, Bounds, Bounds)> {
    debug_assert!(d_lb >= 1);
    // For a fixed divisor d > 0, the function `n -> n / d` is non-decreasing. Hence, the set of dividends n
    // such that  `q_lb <= n / d <= q_ub` is the interval `[min_dividend(q_lb, d), max_dividend(q_ub, d)]`
    // (which is never empty when q_lb <= q_ub)

    // Divisor: d is supported iff  [min_dividend(q_lb, d), max_dividend(q_ub, d)] intersects [n_lb, n_ub],
    // i.e., iff `min_dividend(q_lb, d) <= n_ub` and `max_dividend(q_ub, d) >= n_lb`.
    // Each of the two conditions is monotone in d and translates into a bound on d.
    let (mut d_lb, mut d_ub) = (d_lb, d_ub);
    if q_lb > 0 {
        //    q_lb * d <= n_ub
        d_ub = d_ub.min(div_floor(n_ub, q_lb));
    } else {
        //    (q_lb - 1) * d + 1 <= n_ub
        //    (1 - q_lb) * d >= 1 - n_ub
        d_lb = d_lb.max(div_ceil(1 - n_ub, 1 - q_lb));
    }
    if q_ub < 0 {
        //    q_ub * d >= n_lb
        //    (-q_ub) * d <= -n_lb
        d_ub = d_ub.min(div_floor(-n_lb, -q_ub));
    } else {
        //    (q_ub + 1) * d - 1 >= n_lb
        d_lb = d_lb.max(div_ceil(n_lb + 1, q_ub + 1));
    }
    if d_lb > d_ub {
        return None;
    }

    // Dividend: union of the intervals [min_dividend(q_lb, d), max_dividend(q_ub, d)] for all d in the divisor's bounds.
    // As both functions are linear in d, the extrema are reached on the bounds of d.
    let n_lb = n_lb.max(min_dividend(q_lb, d_lb).min(min_dividend(q_lb, d_ub)));
    let n_ub = n_ub.min(max_dividend(q_ub, d_lb).max(max_dividend(q_ub, d_ub)));
    if n_lb > n_ub {
        return None; // not expected to happen as all divisors in the bounds have a support
    }

    // Quotient: by monotony of the division in each argument, the extrema are reached on the corners
    let corners = [n_lb / d_lb, n_lb / d_ub, n_ub / d_lb, n_ub / d_ub];
    let q_lb = q_lb.max(*corners.iter().min().unwrap());
    let q_ub = q_ub.min(*corners.iter().max().unwrap());
    if q_lb > q_ub {
        return None; // not expected to happen as all dividends in the bounds have a support
    }

    Some(((n_lb, n_ub), (d_lb, d_ub), (q_lb, q_ub)))
}

/// Smallest dividend `n` such that `n / d >= q`, assuming `d > 0`.
fn min_dividend(q: LongCst, d: LongCst) -> LongCst {
    debug_assert!(d > 0);
    if q > 0 {
        q.saturating_mul(d)
    } else {
        // n / d > q - 1   (because the division rounds towards 0 and `q-1 < 0`)
        (q - 1).saturating_mul(d).saturating_add(1)
    }
}

/// Largest dividend `n` such that `n / d <= q`, assuming `d > 0`.
fn max_dividend(q: LongCst, d: LongCst) -> LongCst {
    // by symmetry: `n / d <= q   <=>  -n / d >= -q`
    -min_dividend(-q, d)
}

/// Division rounding towards negative infinity, assuming `y > 0`.
fn div_floor(x: LongCst, y: LongCst) -> LongCst {
    debug_assert!(y > 0);
    x.div_euclid(y)
}

/// Division rounding towards positive infinity, assuming `y > 0`.
fn div_ceil(x: LongCst, y: LongCst) -> LongCst {
    -div_floor(-x, y)
}

/// Bounds of the negation of a variable
fn neg((lb, ub): Bounds) -> Bounds {
    (-ub, -lb)
}

/// Smallest interval containing both intervals.
fn hull((lb1, ub1): Bounds, (lb2, ub2): Bounds) -> Bounds {
    (lb1.min(lb2), ub1.max(ub2))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::reasoners::cp::testing::test_explanations;
    use rand::{Rng, SeedableRng, rngs::SmallRng};

    /// Builds a domain and a propagator for `q = n / d` with the given bounds
    fn problem(n: (IntCst, IntCst), d: (IntCst, IntCst), q: (IntCst, IntCst)) -> (Domains, DivPropagator) {
        let mut doms = Domains::new();
        let dividend = doms.new_var(n.0, n.1);
        let divisor = doms.new_var(d.0, d.1);
        let quotient = doms.new_var(q.0, q.1);
        let prop = DivPropagator {
            quotient,
            dividend,
            divisor,
            active: Lit::TRUE,
            valid: Lit::TRUE,
        };
        (doms, prop)
    }

    /// Propagates `q = n / d` on the given bounds and checks that the result is the expected one
    /// (`None` indicating that a contradiction is expected).
    #[allow(clippy::type_complexity)]
    fn check(
        n: (IntCst, IntCst),
        d: (IntCst, IntCst),
        q: (IntCst, IntCst),
        expected: Option<((IntCst, IntCst), (IntCst, IntCst), (IntCst, IntCst))>,
    ) {
        let (mut doms, mut prop) = problem(n, d, q);
        let res = prop.propagate(&mut doms, Cause::Decision);
        let res = res.ok().map(|_| {
            (
                doms.bounds(prop.dividend),
                doms.bounds(prop.divisor),
                doms.bounds(prop.quotient),
            )
        });
        assert_eq!(res, expected, "Propagating {q:?} = {n:?} / {d:?}");
    }

    #[test]
    fn test_helpers() {
        for x in -20..=20 {
            for y in 1..=20 {
                let expected_floor = (x as f64 / y as f64).floor() as LongCst;
                let expected_ceil = (x as f64 / y as f64).ceil() as LongCst;
                assert_eq!(div_floor(x, y), expected_floor);
                assert_eq!(div_ceil(x, y), expected_ceil);
                // brute force computation of min/max dividend
                let q = x;
                let d = y;
                let min = (-1000..=1000).find(|n| n / d >= q).unwrap();
                let max = (-1000..=1000).rev().find(|n| n / d <= q).unwrap();
                assert_eq!(min_dividend(q, d), min, "min_dividend({q}, {d})");
                assert_eq!(max_dividend(q, d), max, "max_dividend({q}, {d})");
            }
        }
    }

    #[rustfmt::skip]
    #[test]
    fn test_propagations() {
        // fully assigned
        check((7, 7), (2, 2), (-10, 10), Some(((7, 7), (2, 2), (3, 3))));
        check((-7, -7), (2, 2), (-10, 10), Some(((-7, -7), (2, 2), (-3, -3))));
        check((7, 7), (-2, -2), (-10, 10), Some(((7, 7), (-2, -2), (-3, -3))));
        check((-7, -7), (-2, -2), (-10, 10), Some(((-7, -7), (-2, -2), (3, 3))));
        check((7, 7), (2, 2), (4, 10), None);
        // division by zero
        check((7, 7), (0, 0), (-10, 10), None);
        check((0, 0), (0, 0), (0, 0), None);
        // zero excluded from the divisor
        check((7, 7), (0, 2), (-10, 10), Some(((7, 7), (1, 2), (3, 7))));
        check((7, 7), (-2, 0), (-10, 10), Some(((7, 7), (-2, -1), (-7, -3))));
        // dividend from quotient and divisor
        check((-100, 100), (3, 3), (2, 2), Some(((6, 8), (3, 3), (2, 2))));
        check((-100, 100), (3, 3), (-2, -2), Some(((-8, -6), (3, 3), (-2, -2))));
        check((-100, 100), (3, 3), (0, 0), Some(((-2, 2), (3, 3), (0, 0))));
        check((-100, 100), (-3, 3), (2, 2), Some(((-8, 8), (-3, 3), (2, 2))));
        check((-100, 100), (2, 3), (2, 2), Some(((4, 8), (2, 3), (2, 2))));
        // divisor from dividend and quotient
        check((10, 10), (-100, 100), (3, 3), Some(((10, 10), (3, 3), (3, 3))));
        check((10, 10), (-100, 100), (-3, -3), Some(((10, 10), (-3, -3), (-3, -3))));
        check((10, 10), (-100, 100), (2, 3), Some(((10, 10), (3, 5), (2, 3))));
        check((10, 10), (-100, 100), (0, 0), Some(((10, 10), (-100, 100), (0, 0))));
        check((10, 20), (-100, 100), (0, 0), Some(((10, 20), (-100, 100), (0, 0))));
        check((10, 20), (-5, 5), (0, 0), None);
        check((10, 10), (-100, 100), (4, 4), None); // 10/2 = 5, 10/3 = 3
        // quotient from dividend and divisor
        check((10, 20), (2, 3), (-100, 100), Some(((10, 20), (2, 3), (3, 10))));
        check((-20, 10), (2, 3), (-100, 100), Some(((-20, 10), (2, 3), (-10, 5))));
        check((-20, 10), (-3, 2), (-100, 100), Some(((-20, 10), (-3, 2), (-20, 20))));
        // signs
        check((-100, 100), (-100, 100), (1, 100), Some(((-100, 100), (-100, 100), (1, 100))));
        check((1, 100), (-100, 100), (1, 100), Some(((1, 100), (1, 100), (1, 100))));
        check((1, 100), (-100, 100), (-100, -1), Some(((1, 100), (-100, -1), (-100, -1))));
        // extreme values
        check((INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX),
              Some(((INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX))));
        check((INT_CST_MIN, INT_CST_MIN), (-1, -1), (INT_CST_MIN, INT_CST_MAX),
              Some(((INT_CST_MIN, INT_CST_MIN), (-1, -1), (INT_CST_MAX, INT_CST_MAX))));
        check((INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX), (INT_CST_MAX, INT_CST_MAX),
              Some(((INT_CST_MIN, INT_CST_MAX), (-1, 1), (INT_CST_MAX, INT_CST_MAX))));
        check((INT_CST_MIN, INT_CST_MAX), (2, INT_CST_MAX), (INT_CST_MAX, INT_CST_MAX), None);
        check((INT_CST_MAX, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX),
              Some(((INT_CST_MAX, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX), (INT_CST_MIN, INT_CST_MAX))));
    }

    /// Pairs of variable indices in `[dividend, divisor, quotient]` that refer to the same variable
    type Aliasing = &'static [(usize, usize)];
    /// All possible ways for some of the variables to be aliased
    /// (dividend = divisor, dividend = quotient, divisor = quotient, and all three)
    const ALIASINGS: [Aliasing; 5] = [&[], &[(0, 1)], &[(0, 2)], &[(1, 2)], &[(0, 1), (0, 2)]];

    /// Builds a propagator for `q = n / d` where all variables are taken from the `vars`, with the given aliasing
    fn aliased_prop(vars: [Var; 3], aliasing: Aliasing, active: Lit) -> DivPropagator {
        let mut vars = vars;
        for &(i, j) in aliasing {
            vars[j] = vars[i];
        }
        DivPropagator {
            dividend: vars[0],
            divisor: vars[1],
            quotient: vars[2],
            active,
            valid: Lit::TRUE,
        }
    }

    /// Enumerates all solutions of the propagator in the current domains
    fn solutions(doms: &Domains, prop: &DivPropagator) -> Vec<[IntCst; 3]> {
        let mut sols = Vec::new();
        let vars = [prop.dividend, prop.divisor, prop.quotient];
        let (n_lb, n_ub) = doms.bounds(prop.dividend);
        let (d_lb, d_ub) = doms.bounds(prop.divisor);
        let (q_lb, q_ub) = doms.bounds(prop.quotient);
        for n in n_lb..=n_ub {
            for d in (d_lb..=d_ub).filter(|&d| d != 0) {
                let q = n / d;
                let sol = [n, d, q];
                // reject non-coherent values for aliased variables
                let coherent = (0..3).all(|i| (0..3).all(|j| vars[i] != vars[j] || sol[i] == sol[j]));
                if q_lb <= q && q <= q_ub && coherent {
                    sols.push(sol);
                }
            }
        }
        sols
    }

    /// Checks the propagator against a brute force enumeration of the solutions in the given bounds:
    ///  - (soundness) no solution is removed
    ///  - (completeness) a contradiction is detected if there is no solution, and either the variables are distinct
    ///    or they are all bound
    ///  - (bounds consistency) when the variables are distinct, each bound of each variable has a support
    fn check_against_brute_force(bounds: [(IntCst, IntCst); 3], aliasing: Aliasing) {
        let mut doms = Domains::new();
        let vars = bounds.map(|(lb, ub)| doms.new_var(lb, ub));
        let mut prop = aliased_prop(vars, aliasing, Lit::TRUE);
        let sols = solutions(&doms, &prop);
        let res = prop.propagate(&mut doms, Cause::Decision);
        if sols.is_empty() {
            if aliasing.is_empty() || bounds.iter().all(|(lb, ub)| lb == ub) {
                assert!(
                    res.is_err(),
                    "No solution but no contradiction: {bounds:?} {aliasing:?}"
                );
            }
            return;
        }
        assert!(
            res.is_ok(),
            "Unexpected contradiction: {bounds:?} {aliasing:?} ({sols:?})"
        );
        let prop_vars = [prop.dividend, prop.divisor, prop.quotient];
        for (i, &var) in prop_vars.iter().enumerate() {
            let (lb, ub) = doms.bounds(var);
            let min = sols.iter().map(|sol| sol[i]).min().unwrap();
            let max = sols.iter().map(|sol| sol[i]).max().unwrap();
            // soundness
            assert!(lb <= min && max <= ub, "Solution removed: {bounds:?} {aliasing:?}");
            // bounds consistency
            if aliasing.is_empty() {
                assert_eq!((lb, ub), (min, max), "Not bounds consistent: {bounds:?} (var: {i})");
            }
        }
    }

    /// Exhaustively test all bounds in a small range
    #[test]
    fn test_propagation_exhaustive() {
        let range = 4;
        let intervals: Vec<(IntCst, IntCst)> = (-range..=range)
            .flat_map(|lb| (lb..=range).map(move |ub| (lb, ub)))
            .collect();
        for aliasing in ALIASINGS {
            for &n in &intervals {
                for &d in &intervals {
                    for &q in &intervals {
                        check_against_brute_force([n, d, q], aliasing);
                    }
                }
            }
        }
    }

    fn random_bounds(rng: &mut SmallRng, max: IntCst) -> (IntCst, IntCst) {
        let a = rng.random_range(-max..=max);
        let b = rng.random_range(-max..=max);
        (a.min(b), a.max(b))
    }

    /// Test random bounds in a larger range
    #[test]
    fn test_propagation_random() {
        let mut rng = SmallRng::seed_from_u64(0);
        for aliasing in ALIASINGS {
            for _ in 0..2000 {
                let n = random_bounds(&mut rng, 60);
                let d = random_bounds(&mut rng, 15);
                let q = random_bounds(&mut rng, 30);
                check_against_brute_force([n, d, q], aliasing);
            }
        }
    }

    #[test]
    fn test_explanations_random() {
        let mut rng = SmallRng::seed_from_u64(0);
        for aliasing in ALIASINGS {
            for _ in 0..300 {
                let mut doms = Domains::new();
                let n = random_bounds(&mut rng, 30);
                let d = random_bounds(&mut rng, 10);
                let q = random_bounds(&mut rng, 20);
                let vars = [n, d, q].map(|(lb, ub)| doms.new_var(lb, ub));
                let active = doms.new_var(0, 1).geq(1);
                let mut prop = aliased_prop(vars, aliasing, active);
                test_explanations(&doms, &mut prop, false);
            }
        }
    }

    #[test]
    fn test_deactivation() {
        let mut doms = Domains::new();
        let n = doms.new_var(7, 7);
        let d = doms.new_var(2, 2);
        let q = doms.new_var(4, 10);
        let active = doms.new_var(0, 1).geq(1);
        let mut prop = aliased_prop([n, d, q], &[], active);
        prop.propagate(&mut doms, Cause::Decision).unwrap();
        // the constraint cannot hold and must be inactive. The variables should not be modified.
        assert!(doms.entails(!active));
        assert_eq!(doms.bounds(q), (4, 10));

        // when the activity is unknown, no propagation should be made on the variables
        let mut doms = Domains::new();
        let n = doms.new_var(7, 7);
        let d = doms.new_var(2, 2);
        let q = doms.new_var(0, 10);
        let active = doms.new_var(0, 1).geq(1);
        let mut prop = aliased_prop([n, d, q], &[], active);
        prop.propagate(&mut doms, Cause::Decision).unwrap();
        assert!(!doms.entails(active) && !doms.entails(!active));
        assert_eq!(doms.bounds(q), (0, 10));
        // after activation, the quotient should be fixed
        doms.set(active, Cause::Decision).unwrap();
        prop.propagate(&mut doms, Cause::Decision).unwrap();
        assert_eq!(doms.bounds(q), (3, 3));
    }
}
