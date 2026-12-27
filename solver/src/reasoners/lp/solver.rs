use std::{collections::BinaryHeap, fmt};

use crate::prelude::*;
use aries_lp::prelude::*;

use crate::{
    backtrack::{DecLvl, Trail},
    collections::ref_store::RefMap,
    core::{
        LongCst, cst_int_to_long,
        state::{DomainsSnapshot, Explanation},
    },
    reasoners::lp::{
        BoundConstraintId, BoundConstraintsStore, BoundRestriction, LpEvent, LpSum, Stats,
        explanation_utils::{LbBoundEvent, SumElem},
    },
};

/// How the current value of a bound was established, i.e. what justifies it in an explanation.
///
/// It is stored with the bound in [`IntBounds`] whenever the bound is updated, and restored with it on backtrack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundJustification {
    /// The bound holds unconditionally: initial bound of the variable,
    /// or bound of a trigger whose condition is entailed at the root of the CP solver.
    Unconditional,
    /// The bound was pushed by the synchronization with the CP solver, which entails it:
    /// `lit` is the literal of the CP solver's event that justified it.
    /// Only variables mapped to a CP variable receive such bounds.
    CpModel(Lit),
    /// The bound was pushed by a bound-update trigger (see `Lp::add_bound_update_trigger`):
    /// the CP solver does not entail it, only the trigger justifies it.
    Trigger(BoundConstraintId),
}

impl BoundJustification {
    /// Pushes to `explanation` the literals that justify a bound with this justification.
    ///
    /// An unconditional bound contributes no literal: it holds at the root.
    pub fn push_to(self, explanation: &mut Explanation, bc_store: &BoundConstraintsStore) {
        match self {
            BoundJustification::Unconditional => {}
            BoundJustification::CpModel(lit) => explanation.push(lit),
            BoundJustification::Trigger(bc) => explanation.extend(&bc_store[bc].0),
        }
    }
}
/// The current bounds of an LP variable, each with its justification (for explanations).
#[derive(Clone, PartialEq)]
pub(super) struct IntBounds {
    pub(super) lower: LongCst,
    pub(super) lower_justification: BoundJustification,
    pub(super) upper: LongCst,
    pub(super) upper_justification: BoundJustification,
}

impl fmt::Debug for IntBounds {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "[{},{}]", self.lower, self.upper)
    }
}

/// A constraint of the LP with integer coefficients, to validate the certificates exactly.
///
/// All the constraints are equalities between a reification variable and a linear sum (`sum = 0`), so neither a bound nor an operator is stored.
pub type IntegerConstraint = super::LpSum;

/// The aries-lp solver, with an exact integer copy of its constraints and bounds, to validate and explain its certificates.
#[derive(Clone)]
pub struct Solver {
    pub(super) lp: Lp,
    /// The initial bounds with which each variable was added (by [`Variable::idx`]).
    pub init_bounds: Vec<(LongCst, LongCst)>,
    /// The bounds that hold unconditionally (at the root): the initial ones,
    /// or tighter ones from bound constraints whose trigger holds at the root (by [`Variable::idx`]).
    pub(super) unconditional_bounds: Vec<(LongCst, LongCst)>,
    /// The current bounds of the variables, with their justifications (by [`Variable::idx`]).
    pub(super) bounds: Vec<IntBounds>,
    /// The constraints of the LP, with integer coefficients.
    pub(super) constraints: Vec<IntegerConstraint>,

    /// If true, explanations are refined (see [`Solver::explain_leq`]) using a minimization based on [`crate::reasoners::cp::linear`].
    pub(super) is_explanation_refined: bool,

    /// Maps the LP variables to the CP variables they mirror (auxiliary and reification variables have none).
    ///
    /// Keyed by [`Variable::idx()`], as [`Variable`] can't be used directly as a key.
    pub(super) lp_to_cp: RefMap<usize, Var>,
    /// Maps the CP variables to the LP variables that mirror them (for those in posted constraints).
    pub(super) cp_to_lp: RefMap<Var, Variable>,
}

impl PartialEq for Solver {
    fn eq(&self, other: &Self) -> bool {
        self.bounds == other.bounds && self.constraints == other.constraints && self.lp == other.lp
    }
}

impl Solver {
    pub fn new(is_explanation_refined: bool, simplex_options: SimplexOptions) -> Self {
        let mut lp = Lp::new(OptimizationDirection::Maximize);
        lp.set_simplex_options(simplex_options);
        Solver {
            lp,
            init_bounds: Vec::new(),
            unconditional_bounds: Vec::new(),
            bounds: Vec::new(),
            constraints: Vec::new(),
            is_explanation_refined,
            lp_to_cp: RefMap::default(),
            cp_to_lp: RefMap::default(),
        }
    }

    /// Creates an LP variable, both in the LP and in its exact integer copy.
    pub fn create_variable(&mut self, lb: LongCst, ub: LongCst, stats: &mut Stats) -> Variable {
        let var = self.lp.add_var(0.0, (lb as f64, ub as f64));

        const THRESHOLD_WARNING: i128 = 1_i128 << 40; // Experimentally computed

        if (lb as i128) > THRESHOLD_WARNING
            || (lb as i128) < -THRESHOLD_WARNING
            || (ub as i128) > THRESHOLD_WARNING
            || (ub as i128) < -THRESHOLD_WARNING
        {
            tracing::warn!(
                "Variable {} in the LP has important bounds, may compromise LP stability",
                var.idx()
            );
        }

        stats.num_variables += 1;

        debug_assert_eq!(var.idx(), self.bounds.len());

        self.init_bounds.push((lb, ub));
        self.unconditional_bounds.push((lb, ub));
        self.bounds.push(IntBounds {
            lower: lb,
            upper: ub,
            // the initial bounds of a variable hold unconditionally
            lower_justification: BoundJustification::Unconditional,
            upper_justification: BoundJustification::Unconditional,
        });
        var
    }

    /// The range of the term `factor * var` over the initial bounds of `var` (which always hold)
    pub fn get_init_bounds(&self, factor: IntCst, var: Variable) -> (LongCst, LongCst) {
        let factor = cst_int_to_long(factor);
        let (lb, ub) = self.init_bounds[var.idx()];
        if factor >= 0 {
            (factor * lb, factor * ub)
        } else {
            (factor * ub, factor * lb)
        }
    }

    /// Sets a new upper or lower bound of the given variable.
    ///
    /// `justification` tells how the new bound was established (and it will be used to build the explanations involving it).
    ///
    /// # Errors
    ///
    /// Will return an error if the problem is immediately detected as infeasible.
    pub fn set_bound(
        &mut self,
        var: Variable,
        bound: Bound,
        val: LongCst,
        justification: BoundJustification,
    ) -> Result<(), InfeasibilityReason> {
        debug_assert!(var.idx() < self.bounds.len());

        match bound {
            Bound::Lower => {
                self.bounds[var.idx()].lower = val;
                self.bounds[var.idx()].lower_justification = justification;
            }
            Bound::Upper => {
                self.bounds[var.idx()].upper = val;
                self.bounds[var.idx()].upper_justification = justification;
            }
        }

        self.lp.set_bound(var, bound, val as f64)
    }

    /// Same as [`Solver::set_bound_restrict`], but the change is *not* trailed:
    /// the bound will never be undone by a backtrack.
    ///
    /// Only valid for a `justification` that holds at the root, i.e. always / unconditionally.
    ///
    /// # Errors
    ///
    /// Will return an error if the problem is immediately detected as infeasible.
    pub fn set_bound_restrict_permanent(&mut self, c: &BoundRestriction) -> Result<bool, InfeasibilityReason> {
        let restricts = match c.bound {
            Bound::Lower => c.val > self.bounds[c.var.idx()].lower,
            Bound::Upper => c.val < self.bounds[c.var.idx()].upper,
        };
        if restricts {
            let unconditional = &mut self.unconditional_bounds[c.var.idx()];
            match c.bound {
                Bound::Lower => unconditional.0 = unconditional.0.max(c.val),
                Bound::Upper => unconditional.1 = unconditional.1.min(c.val),
            }
            self.set_bound(c.var, c.bound, c.val, BoundJustification::Unconditional)?;
        }
        Ok(restricts)
    }

    /// Sets a new upper or lower bound of the given variable, if it is tighter than the current one (trailed: undone on backtrack).
    /// Returns whether the bound was modified.
    ///
    /// # Errors
    ///
    /// Will return an error if the problem is immediately detected as infeasible.
    pub fn set_bound_restrict(
        &mut self,
        c: &BoundRestriction,
        justification: BoundJustification,
        trail: &mut Trail<LpEvent>,
    ) -> Result<bool, InfeasibilityReason> {
        let b = &self.bounds[c.var.idx()];
        let (old_val, old_justification, restricts) = match c.bound {
            Bound::Lower => (b.lower, b.lower_justification, c.val > b.lower),
            Bound::Upper => (b.upper, b.upper_justification, c.val < b.upper),
        };
        if !restricts {
            return Ok(false);
        }
        trail.push(LpEvent {
            var: c.var,
            bound: c.bound,
            old_val,
            old_justification,
        });
        self.set_bound(c.var, c.bound, c.val, justification)?;
        Ok(true)
    }

    /// Checks whether the current LP is feasible, within the given budget.
    pub fn check_feasibility(
        &mut self,
        deadline: Deadline,
    ) -> Result<aries_lp::results::FeasibilityStatus, aries_lp::results::SolverFailure> {
        self.lp.check_feasibility_with_deadline(deadline)
    }

    /// Adds a constraint `lin_sum = 0`, both to the LP and to its exact integer copy.
    pub fn add_constraint(&mut self, lin_sum: LpSum) {
        let float_lin_sum: Vec<(Variable, f64)> = lin_sum.iter().map(|(var, coef)| (var, coef as f64)).collect();

        self.lp.add_constraint(&float_lin_sum, aries_lp::ComparisonOp::Eq, 0.0);

        self.constraints.push(lin_sum);
    }

    /// The maximum of a linear sum (one coefficient per variable) over the current bounds, None on overflow.
    fn max_lin_sum(&self, lin_sum: &[i128]) -> Option<i128> {
        lin_sum.iter().enumerate().try_fold(0i128, |acc, (i, &coeff)| {
            if coeff == 0 {
                Some(acc)
            } else {
                let bound = if coeff < 0 {
                    self.bounds[i].lower as i128
                } else {
                    self.bounds[i].upper as i128
                };

                let prod = bound.checked_mul(coeff)?;

                acc.checked_add(prod)
            }
        })
    }

    /// The minimum of a linear sum (one coefficient per variable) over the current bounds, None on overflow.
    fn min_lin_sum(&self, lin_sum: &[i128]) -> Option<i128> {
        lin_sum.iter().enumerate().try_fold(0i128, |acc, (i, &coeff)| {
            if coeff == 0 {
                Some(acc)
            } else {
                let bound = if coeff > 0 {
                    self.bounds[i].lower as i128
                } else {
                    self.bounds[i].upper as i128
                };

                let prod = bound.checked_mul(coeff)?;

                acc.checked_add(prod)
            }
        })
    }

    /// Converts a certificate's f64 multipliers into i128 ones (scaled by 2^52, then truncated).
    fn convert_certificate_i128(cert: &[f64]) -> Vec<i128> {
        let coef = 2.0_f64.powi(52); // 52

        cert.iter().map(|x| (x * coef).trunc() as i128).collect()
    }

    /// Combines the constraints (all of the form `sum = 0`) with the given multipliers (one per constraint).
    /// Returns the coefficients of the resulting sum (one per variable), with its minimum and maximum over the current bounds,
    /// or None on overflow.
    fn combine_constraints(&self, multipliers: &[i128]) -> Option<(Vec<i128>, i128, i128)> {
        let mut lin_sum: Vec<i128> = vec![0; self.bounds.len()];
        for (constraint, &mult) in self.constraints.iter().zip(multipliers) {
            if mult == 0 {
                continue;
            }
            for (var, coef) in constraint.iter() {
                let prod = mult.checked_mul(coef as i128)?;
                lin_sum[var.idx()] = lin_sum[var.idx()].checked_add(prod)?;
            }
        }
        let min = self.min_lin_sum(&lin_sum)?;
        let max = self.max_lin_sum(&lin_sum)?;
        Some((lin_sum, min, max))
    }

    /// Validates a certificate of infeasibility, with exact integer arithmetic.
    ///
    /// Returns None if the certificate isn't valid, otherwise the explanation of the infeasibility,
    /// with the side of the certificate's equation that the bounds violate: the coefficients of a sum `<= 0` whose minimum is above 0.
    pub fn check_certificate(
        &self,
        cert: &[f64],
        domains: &DomainsSnapshot,
        stats: &mut Stats,
        bc_store: &BoundConstraintsStore,
    ) -> Option<(Vec<i128>, Explanation)> {
        debug_assert_eq!(cert.len(), self.constraints.len());
        let cert_i128 = Solver::convert_certificate_i128(cert);

        // The constraints combined by the certificate: as they are all equalities, the resulting sum must equal 0.
        let Some((lin_sum, min_lin_sum, max_lin_sum)) = self.combine_constraints(&cert_i128) else {
            stats.num_overflow += 1;
            return None;
        };

        // The certificate proves the infeasibility if 0 is out of the range [min, max] of the sum.
        let violated = if max_lin_sum < 0 {
            lin_sum.iter().map(|&coef| -coef).collect::<Vec<_>>()
        } else if min_lin_sum > 0 {
            lin_sum
        } else {
            return None;
        };
        let explanation = self.explain_leq(&violated, domains, bc_store);
        Some((violated, explanation))
    }

    /// Explains why the current bounds of the LP violate `sum_j lin_sum[j] * x_j <= 0`,
    /// with one coefficient per LP variable in `lin_sum` (0 for the variables not actually in the sum).
    ///
    /// The sum's minimum is above 0: each term `lin_sum[j] * x_j` takes the bound of `x_j` that minimizes it
    /// (its lower bound for a positive coefficient, its upper bound for a negative one).
    ///
    /// The explanation is made of the literals that justify these bounds (see [`BoundJustification`]):
    /// - A bound from the CP solver is justified by a literal of the CP solver.
    ///   When refined, this literal is weakened as long as the minimum stays above 0, as in [`crate::reasoners::cp::linear`]:
    ///   e.g. `x <= 8` rather than the current `x <= 5`, if `x <= 8` already suffices.
    ///   This takes a bit more time, but results in a more general clause.
    /// - A bound from a bound constraint is justified by the literals of its trigger.
    ///   This is how the LP variables without a CP variable (auxiliary and reification variables) contribute to the explanation.
    ///   When refined, a trigger is left out if the minimum stays above 0 with its variable at its unconditional bound,
    ///   the triggers that raise the minimum least being left out first.
    ///
    /// Unconditional bounds (initial, or from a trigger that holds at the root) do not need to participate in the explanation.
    fn explain_leq(
        &self,
        lin_sum: &[i128],
        domains: &DomainsSnapshot,
        bc_store: &BoundConstraintsStore,
    ) -> Explanation {
        // The terms of the sum, each with the bound of its variable that minimizes it, and the justification of that bound.
        let terms = lin_sum
            .iter()
            .enumerate()
            .filter(|&(_, &coef)| coef != 0)
            .map(|(idx, &coef)| {
                let b = &self.bounds[idx];
                let (bound, justification) = if coef > 0 {
                    (b.lower, b.lower_justification)
                } else {
                    (b.upper, b.upper_justification)
                };
                (idx, coef, bound, justification)
            });
        self.explain_violation(terms, 0, domains, bc_store)
    }

    /// Explains why `sum_j a_j x_j + cst <= 0` is violated, i.e. why `sum_j a_j x_j` is above `-cst`.
    /// Each term is given as `(j, a_j, bound, justification)`, where `bound` is the bound of `x_j` that minimizes `a_j x_j`.
    ///
    /// The literals are chosen from the justifications as described for [`Self::explain_leq`].
    pub(super) fn explain_violation(
        &self,
        terms: impl IntoIterator<Item = (usize, i128, LongCst, BoundJustification)>,
        cst: i128,
        domains: &DomainsSnapshot,
        bc_store: &BoundConstraintsStore,
    ) -> Explanation {
        let mut explanation = Explanation::new();

        if !self.is_explanation_refined {
            for (_, _, _, justification) in terms {
                justification.push_to(&mut explanation, bc_store);
            }
            return explanation;
        }

        // We always explain a contradiction, i.e. lower bounds summing to *strictly* more than `-cst`,
        // so the budget is raised by one to match the non-strict comparisons used below.
        // Same trick as in [`crate::reasoners::cp::linear::explain`].
        let mut ub = 1 - cst;

        let mut culprits = BinaryHeap::new();
        // The terms whose bound was pushed by a trigger, with how much that bound raises the sum above the term's value
        // at its unconditional bound: their triggers are added once the slack is known (see below).
        let mut triggered = Vec::new();

        // The terms are treated depending on how their minimizing bound was established, as recorded in its justification.
        for (idx, coef, bound, justification) in terms {
            match justification {
                // The bound was pushed by the synchronization with the CP solver, which entails it:
                // the events of the CP solver's history justify it and can be minimized.
                // The synchronization only concerns variables that are mapped to a CP variable.
                BoundJustification::CpModel(_) => {
                    let &var = self
                        .lp_to_cp
                        .get(idx)
                        .expect("a bound entailed by the CP solver can only be set on a variable mapped to it");
                    let sum_elem = SumElem::new(coef, var);

                    if let Some(event) = LbBoundEvent::new(sum_elem, domains) {
                        // there is a lower bound event on this element, add it to the set of culprits for later processing
                        culprits.push(event)
                    } else {
                        // no event associated to the element, which means its value is entailed at the ROOT.
                        // Hence it does not need to be in the explanation, but its contribution cancels from the UB
                        let elem_var_lb = domains.lb(sum_elem.var);
                        debug_assert_eq!(
                            domains.entailing_level(Lit::geq(sum_elem.var, elem_var_lb as IntCst)),
                            DecLvl::ROOT
                        );
                        ub -= (elem_var_lb as i128).saturating_mul(sum_elem.factor);
                    }
                }
                // The bound was pushed by a bound-update trigger: the literals recorded with it are the only justification
                // of its value. Its contribution to the sum cancels from the UB.
                BoundJustification::Trigger(_) => {
                    ub -= (bound as i128).saturating_mul(coef);
                    let (lower, upper) = self.unconditional_bounds[idx];
                    let unconditional = if coef > 0 { lower } else { upper };
                    let raise = (bound as i128)
                        .saturating_sub(unconditional as i128)
                        .saturating_mul(coef);
                    triggered.push((raise, justification));
                }
                // The bound holds unconditionally (initial bound of the variable, or condition of a trigger entailed at
                // the root): it needs no literal, and its contribution to the sum cancels from the UB.
                BoundJustification::Unconditional => {
                    ub -= (bound as i128).saturating_mul(coef);
                }
            }
        }

        let sum_lb = |culps: &BinaryHeap<LbBoundEvent>| -> i128 { culps.iter().map(|e| e.lb()).sum() };

        // The slack over the budget first lets the triggers that raise the sum least be left out:
        // their term then takes its unconditional bound, which always holds.
        let mut slack = sum_lb(&culprits) - ub;
        triggered.sort_unstable_by_key(|&(raise, _)| raise);
        for (raise, justification) in triggered {
            if raise <= slack {
                slack -= raise;
                ub += raise;
            } else {
                justification.push_to(&mut explanation, bc_store);
            }
        }

        let mut culprits_lb = sum_lb(&culprits);
        while let Some(elem_event) = culprits.pop() {
            let event_idx = elem_event.event;
            let lb = elem_event.lb();
            let prev_lb = elem_event.previous_lb();
            culprits_lb -= lb; // update the new lb after removing the LbBoundEvent
            debug_assert_eq!(culprits_lb, sum_lb(&culprits));

            debug_assert!(ub <= culprits_lb + lb);
            if ub <= culprits_lb + prev_lb {
                // this event is not necessary and considering the previous one would be sufficient for the explanation
                if let Some(previous) = elem_event.into_previous() {
                    // add the previous lower bound for later processing
                    culprits.push(previous);
                    culprits_lb += prev_lb;
                } else {
                    // there was no previous event (i.e. the previous lower bound always holds)
                    debug_assert_eq!(
                        domains.entailing_level(domains.get_event(event_idx).previous_literal()),
                        DecLvl::ROOT
                    );
                    // no need to add to the explanation (tautology) but cancel its contribution
                    ub -= prev_lb;
                }
            } else {
                // this event is necessary, add it to the explanation
                explanation.push(elem_event.literal());
                ub -= lb;
            }
        }

        explanation
    }

    /// Explains the incompatible bounds of a variable (its lower bound above its upper bound): the justifications of both.
    pub fn explain_infeasible_var(&self, var: Variable, bc_store: &BoundConstraintsStore) -> Explanation {
        let mut explanation = Explanation::new();

        let int_bound = &self.bounds[var.idx()];

        for justification in [int_bound.upper_justification, int_bound.lower_justification] {
            justification.push_to(&mut explanation, bc_store);
        }

        explanation
    }
}
