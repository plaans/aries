/*!
This reasoner relies on the crate [`mod@aries_lp`] and the following paper: [A Fast Linear-Arithmetic Solver for DPLL(T)][ref-doc].

The LP solver is used to check feasibility, as it works on a continuous relaxation
of the integer problem. In parallel, an exact integer version of the problem is maintained in `Solver`
to allow the exact validation of unsat certificates (`Solver::check_certificate()`), thereby guaranteeing soundness whenever
infeasibility is detected.

Its entry point is the function [`Lp::add_linear_leq_constraint()`], which is used to post
[`crate::lang::CoreExpr::LinearLeq`] constraints to the reasoner.
It is the responsibility of the caller to linearize other types of constraints before posting
them to the LP.

The reasoner uses an underlying LP solver, with a revised dual simplex algorithm.
In many problems, the LP relaxation can detect early that entire subtrees are infeasible.
However, solving the LP (even just for feasibility) is typically much slower than a typical propagation,
and may slow down the solver a lot (sometimes for no benefit).
To limit the downsides (while keeping the upsides), the LP reasoner operates on a computational budget,
expressed as a number of pivot operations per decision of the solver.
Each time a decision is made (as witnessed by a save_state call), the LP is given an additional allowance of pivots.
When this allowance is small, the LP checker might not be able to provide a conclusion on the feasibility of the LP.
When that is the case, the LP will not be updated when the solver takes a new decision and the next propagate will
keep trying to determine feasibility at the previous level.
It is only when the simplex establishes feasibility of a given decision level that the LP will proceed to the next, in its next propagation.
The LP only propagates at quiescence, once the other reasoners infer nothing, and makes a single check in each propagation.
Optionally (see [`LpOptions::conflict_window`]), it only checks a node below the root once the solver has made enough
conflicts under it, and then only while the solver is deeper than usual below it.

As a consequence, the LP solver has a budget that is proportional to the number of decisions.
Hence the LP is typically lagging behind the CP solver, and may detect unsatisfiability of a subtree that
the CP solver has already spent many decisions/conflicts in.
This, however, is generally a good trade-off: if the subtree that could be cut is very large, the LP
will eventually get enough budget to prune it (just with some delay), while if the tree is small,
the CP solver will close with limited time lost on the LP solver.

Optionally (see [`LpOptions::learned_rows`]), the reasoner learns from each validated certificate of infeasibility:
the certificate's multipliers combine the LP constraints into an equation that holds in every state,
whose side that the infeasibility violated is kept as a learned constraint (see the `learned` module).
The learned constraints are checked at every propagation, in the current state of the CP solver and without the simplex:
a violated one gives a contradiction,
and the bound constraints that would violate one are deactivated (the last unset literal of their trigger is set false).

> **Important:** This reasoner is **disabled by default**.
> To enable it, set the environment variable **`ARIES_LP_ENABLE=true`** or overwrite the EnvParam [`LP_ENABLE`] using [`EnvParam::set()`].

[ref-doc]: https://doi.org/10.1007/11817963_11
*/

mod explanation_utils;
mod learned;
mod solver;
mod store;
mod sum;

pub use sum::LpSum;

use std::collections::HashMap;

use aries_env_param::EnvParam;
#[allow(unused_imports)]
use itertools::Itertools;
use learned::LearnedConstraints;
use solver::{BoundJustification, Solver};
use store::BoundConstraintsStore;

use crate::prelude::*;
use aries_lp::prelude::*;

use crate::{
    backtrack::{Backtrack, DecLvl, DecisionLevelTracker, ObsTrailCursor, Trail},
    core::{
        IntCst, Lit, LongCst, Var, cst_int_to_long,
        state::{Domains, DomainsSnapshot, Event, Explanation, InferenceCause},
    },
    lang::linear::LinSum,
    prelude::Conjunction,
    reasoners::{Contradiction, ReasonerId, Theory},
};

/// Contains all the options available for the Lp reasoner
///
/// They are passed when creating the reasoner; [`Lp::enable`] and [`Lp::disable`] change `enabled` afterwards.
#[derive(Debug, Clone, Copy)]
pub struct LpOptions {
    /// Used to enable/disable the reasoner (constraints registration and propagation)
    ///
    /// Can be controlled through the environment variable `ARIES_LP_ENABLE`
    /// or after the creation with [`Lp::enable`] and [`Lp::disable`]
    pub enabled: bool,
    /// If true, explanations are refined: minimized as in [`crate::reasoners::cp::linear`]
    pub is_explanation_refined: bool,
    /// Number of pivots allowed for each decision.
    ///
    /// The default value is controlled by [`LP_PIVOTS_PER_DECISION`].
    /// The best value is very problem-dependent and the default is typically very small (~0.1).
    pub pivots_per_decision: f64,
    /// If set, the anti-degeneracy perturbations of the simplex adapt during long feasibility checks:
    /// once a check has made that many dual pivots, they grow when its pivots are often degenerate
    /// (see [`aries_lp::SimplexOptions::adaptive_perturbations_after`]).
    /// The idea is to speed up the long checks of large LPs, whose dual pivots are often degenerate (e.g. at the root level).
    ///
    /// The default value is controlled by [`LP_ADAPTIVE_PERTURB_AFTER`].
    pub adaptive_perturbations_after: Option<u64>,
    /// If positive, the simplex is limited by a work credit instead of the pivots: the credit grows by this much
    /// work (see [`aries_lp::Deadline::Work`]) for each bound update in the solver, and the checks spend it.
    /// Unused credit is kept for later checks, but each propagation spends at most [`Self::max_work_per_propagation`].
    ///
    /// The default value is controlled by [`LP_WORK_CREDIT_PER_UPDATE`].
    pub work_credit_per_update: f64,
    /// Maximum work of the simplex in a single propagation, when it is limited by a work credit
    /// (see [`Self::work_credit_per_update`]). A check that needs more goes on in the next propagations.
    /// The idea is that a long check does not stall the CP solver, even when the LP has saved much credit.
    ///
    /// The default value is controlled by [`LP_MAX_WORK_PER_PROPAGATION`].
    pub max_work_per_propagation: u64,
    /// If true, a constraint is learned from each validated certificate of infeasibility (see the module doc).
    ///
    /// The default value is controlled by [`LP_LEARNED_ROWS`].
    pub learned_rows: bool,
    /// Would-be learned constraints from certificates involving more terms aren't learned (but their contradictions are still reported).
    /// The idea is to avoid the constraints that are too costly to check and to explain (both scan all their terms).
    ///
    /// The default value is controlled by [`LP_LEARNED_MAX_TERMS`].
    pub learned_max_terms: usize,
    /// If positive, the LP checks a node of the CP solver below the root only once the solver has made this many
    /// conflicts under it (the node's conflict window), and then only while the solver is at least as deep as the mean
    /// level of these conflicts. Until then, the LP's next check stays at its own level, and an unfinished check pauses.
    /// The idea is to check a node only once the search has shown that its subtree is large,
    /// and only while the search works deeper below it than it usually did:
    /// the nodes it works just below are mostly left by its own backjumps soon after.
    ///
    /// The default value is controlled by [`LP_CONFLICT_WINDOW`] (0: no window).
    pub conflict_window: u64,
}

impl Default for LpOptions {
    fn default() -> Self {
        Self {
            enabled: LP_ENABLE.get(),
            is_explanation_refined: true,
            pivots_per_decision: LP_PIVOTS_PER_DECISION.get(),
            adaptive_perturbations_after: u64::try_from(LP_ADAPTIVE_PERTURB_AFTER.get()).ok(),
            work_credit_per_update: LP_WORK_CREDIT_PER_UPDATE.get(),
            max_work_per_propagation: LP_MAX_WORK_PER_PROPAGATION.get(),
            learned_rows: LP_LEARNED_ROWS.get(),
            learned_max_terms: LP_LEARNED_MAX_TERMS.get(),
            conflict_window: LP_CONFLICT_WINDOW.get(),
        }
    }
}

/// Used to enable/disable the LP reasoner
///
/// Can be set either from the env variable **`ARIES_LP_ENABLE`**
/// or within the code with: `LP_ENABLE.set(true/false)`
pub static LP_ENABLE: EnvParam<bool> = EnvParam::new("ARIES_LP_ENABLE", "false");

/// Default number of pivots per decision.
pub static LP_PIVOTS_PER_DECISION: EnvParam<f64> = EnvParam::new("ARIES_LP_PIVOTS_PER_DECISION", "0.1");

/// Number of initially allowed pivots, before any decision is taken.
pub static LP_INITIALLY_ALLOWED_PIVOTS: EnvParam<f64> = EnvParam::new("ARIES_LP_INITIALLY_ALLOWED_PIVOTS", "0");

/// After how many dual pivots of a check the simplex's perturbations adapt
/// (see [`LpOptions::adaptive_perturbations_after`]); a negative value disables it.
pub static LP_ADAPTIVE_PERTURB_AFTER: EnvParam<i64> = EnvParam::new("ARIES_LP_ADAPTIVE_PERTURB_AFTER", "-1");

/// Work credit of the simplex per bound update in the solver (see [`LpOptions::work_credit_per_update`]); 0 disables it.
pub static LP_WORK_CREDIT_PER_UPDATE: EnvParam<f64> = EnvParam::new("ARIES_LP_WORK_CREDIT_PER_UPDATE", "0");

/// Maximum work of the simplex in a single propagation (see [`LpOptions::max_work_per_propagation`]).
pub static LP_MAX_WORK_PER_PROPAGATION: EnvParam<u64> = EnvParam::new("ARIES_LP_MAX_WORK_PER_PROPAGATION", "10000000");

/// Whether constraints are learned from the certificates of infeasibility (see [`LpOptions::learned_rows`]).
pub static LP_LEARNED_ROWS: EnvParam<bool> = EnvParam::new("ARIES_LP_LEARNED_ROWS", "false");

/// Maximum number of terms in certificates used to learn constraints (see [`LpOptions::learned_max_terms`]).
pub static LP_LEARNED_MAX_TERMS: EnvParam<usize> = EnvParam::new("ARIES_LP_LEARNED_MAX_TERMS", "2000");

/// Number of conflicts in the conflict window of each node (see [`LpOptions::conflict_window`]); 0 disables it.
pub static LP_CONFLICT_WINDOW: EnvParam<u64> = EnvParam::new("ARIES_LP_CONFLICT_WINDOW", "0");

/// An upper or lower bound constraint on a single LP variable.
#[derive(Debug, Clone, Copy)]
pub struct BoundRestriction {
    var: Variable,
    bound: Bound,
    val: LongCst,
}

impl BoundRestriction {
    /// Represents an upper bound on an LP variable.
    pub fn leq(var: Variable, ub: LongCst) -> Self {
        Self {
            var,
            bound: Bound::Upper,
            val: ub,
        }
    }
    /// Represents a lower bound on an LP variable.
    pub fn geq(var: Variable, lb: LongCst) -> Self {
        Self {
            var,
            bound: Bound::Lower,
            val: lb,
        }
    }
}

/// Identifies a bound constraint in the reasoner.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct BoundConstraintId(usize);

impl From<usize> for BoundConstraintId {
    fn from(value: usize) -> Self {
        BoundConstraintId(value)
    }
}
impl From<BoundConstraintId> for usize {
    fn from(value: BoundConstraintId) -> Self {
        value.0
    }
}

/// A change of a bound of an LP variable, with what is needed to undo it on backtrack
/// (notably the old value and justification, which then overwrite the current ones).
#[derive(Clone)]
struct LpEvent {
    /// The variable whose bound changed
    var: Variable,
    /// The bound that changed
    bound: Bound,
    /// The old value of the bound, restored on backtrack
    old_val: LongCst,
    /// The old justification of the bound, restored on backtrack
    old_justification: BoundJustification,
}

#[derive(Clone)]
struct Stats {
    /// Number of propagations where the solver returned `Feasible`
    num_feasible: usize,
    /// Number of propagations
    num_propagate: usize,
    /// Number of constraints within the LP relaxation
    num_constraints: usize,
    /// Number of variables within the LP relaxation
    num_variables: usize,
    /// Number of certificates generated
    num_certif: usize,
    /// Number of valid certificates generated
    num_val_certif: usize,
    /// Number of overflows detected during the certificate verification
    num_overflow: usize,
    /// Number of contradictions (proven infeasibilities)
    num_contradictions: usize,
    /// Number of checks that ran out of pivots (or work)
    num_check_timeouts: usize,
    /// Number of times the LP reported a numerical instability error.
    num_unstable: usize,
    /// Number of propagations without a check, as the CP solver wasn't deeper than usual under the node to check
    /// (see [`LpOptions::conflict_window`]).
    num_window_skips: usize,
}

impl Stats {
    fn new() -> Self {
        Self {
            num_feasible: 0,
            num_propagate: 0,

            num_constraints: 0,
            num_variables: 0,

            num_certif: 0,
            num_val_certif: 0,
            num_overflow: 0,
            num_contradictions: 0,
            num_check_timeouts: 0,
            num_unstable: 0,
            num_window_skips: 0,
        }
    }
}

/// The conflict window of a node of the CP solver: its first conflicts (see [`LpOptions::conflict_window`]).
#[derive(Clone, Copy, Default)]
struct ConflictWindow {
    /// The number of conflicts of the solver when the node was created.
    start: u64,
    /// The sum of the levels of the conflicts in the window.
    level_sum: u64,
    /// The number of conflicts in the window.
    num_conflicts: u64,
}

/// A variable of the LP solver.
pub type LpVar = aries_lp::Variable;

/// Applies a sign to a type.
enum Signed<T> {
    /// + T
    Plus(T),
    /// - T
    Minus(T),
}

/// Struct that implements the [`Theory`] trait (reasoner).
///
/// It encapsulates all the necessary information to run the LP solver on the posted constraints.
///
/// The reasoner can be dynamically enabled / disabled through the following methods: [`Lp::enable()`] and [`Lp::disable()`].
/// This can be useful to avoid an overhead of the LP reasoner over the others if it's not relevant.
#[derive(Clone)]
pub struct Lp {
    /// Encapsulates the aries-lp solver, with an exact integer copy of its constraints and bounds (to validate its certificates)
    solver: Solver,
    /// The bound constraints, with the watches on their triggers.
    bound_constrs: BoundConstraintsStore,
    /// The constraints learned from the infeasibility certificates, for theory propagation at the CP solver's level
    /// (when [`LpOptions::learned_rows`] is set).
    /// Without them, a certificate only gives the clause of its contradiction as an explanation,
    /// which covers just one, weak combination of literals to forbid.
    /// This can lead the search to re-enter the same infeasible region repeatedly,
    /// through other combinations of literals, which will be repeatedly refuted.
    /// "Learning" the constraints from infeasibility certificates allows us to catch this early:
    /// the learned constraints detect every state of the region (one of them is violated there),
    /// and set (propagate) as false the literals that would lead into the region.
    learned: LearnedConstraints,
    /// Associates linear sums with their reification variable in the LP.
    /// The sums are normalized: their terms are sorted, and those sharing a variable are merged.
    ///
    /// Used to avoid duplicate variables for the same sum (or its opposite).
    reifications: HashMap<LpSum, Variable>,
    /// The events of the CP solver not read yet.
    cp_events: ObsTrailCursor<Event>,
    /// History of changes made to the LP with all information necessary to undo them.
    ///
    /// It may have fewer saved levels than the CP solver, as the LP typically lags behind it due to its bounded computational effort.
    trail: Trail<LpEvent>,
    /// Mirrors the decision level of the CP solver. Incremented/decremented each time a save/restore is invoked.
    ///
    /// It differs from the logical decision level ([`Self::lp_level`]) of this reasoner (`self.trail.current_decision_level`) because we only go to the next decision level
    /// once we have determined that the LP relaxation is feasible.
    cp_decision_level: DecisionLevelTracker,
    /// Running statistics of the solver (number of propagations, conflicts, ...)
    stats: Stats,
    /// Contains all the customizable options for the reasoner
    options: LpOptions,
    /// Total number of pivots allowed for this reasoner (since its start).
    /// This is used to bound the effort of the simplex solver.
    ///
    /// It is incremented by [`LpOptions::pivots_per_decision`] on each decision (we assume 1 decision per save_state call)
    ///
    /// Setting this `INFINITY` will remove any limit on the pivots (useful for testing).
    /// Setting it `-INFINITY` will disallow any pivot operation.
    total_allowed_pivots: f64,
    /// Total work credit of the simplex since its start, spent or not
    /// (see [`LpOptions::work_credit_per_update`]).
    total_work_credit: f64,
    /// Number of events pushed on the solver's trail when the work credit last grew.
    num_credited_updates: u64,
    /// Whether the last check ended without a conclusion (out of pivots or work, or numerically unstable).
    /// Such a check goes on at the same level in the next propagation, while after a finished check,
    /// the next one may be one level deeper (see [`Self::level_to_check`]).
    unfinished_check: bool,
    /// The number of conflicts of the solver so far (see [`Theory::on_conflict`]).
    num_conflicts: u64,
    /// For each level of the CP solver, the conflict window of its current node (see [`LpOptions::conflict_window`]).
    windows: Vec<ConflictWindow>,
}

impl Default for Lp {
    fn default() -> Self {
        Self::new(LpOptions::default())
    }
}

impl Lp {
    pub fn new(options: LpOptions) -> Self {
        Self {
            // (the crash basis suits the LP's rows, most of which reify a sum with a variable of their own)
            solver: Solver::new(
                options.is_explanation_refined,
                SimplexOptions {
                    crash_basis: true,
                    adaptive_perturbations_after: options.adaptive_perturbations_after,
                },
            ),

            bound_constrs: Default::default(),
            learned: LearnedConstraints::new(options.learned_max_terms),

            reifications: HashMap::new(),

            cp_events: ObsTrailCursor::new(),
            trail: Default::default(),
            cp_decision_level: DecisionLevelTracker::new(),

            stats: Stats::new(),

            options,
            total_allowed_pivots: LP_INITIALLY_ALLOWED_PIVOTS.get(),
            total_work_credit: 0.0,
            num_credited_updates: 0,
            unfinished_check: false,
            num_conflicts: 0,
            windows: Vec::new(),
        }
    }
    /// Enables propagation and constraints registration of the LP
    ///
    /// All constraints registered before the LP is enabled will be ignored
    pub fn enable(&mut self) {
        self.options.enabled = true;
    }

    /// Disables propagation and constraints registration of the LP
    pub fn disable(&mut self) {
        self.options.enabled = false;
    }

    /// Creates a new variable in the LP that directly mirrors the given CP variable.
    ///
    /// Any bound change to the CP variable will be reflected in the LP.
    /// If the CP variable is already bound to an LP variable, this one is returned (no new LP variable is created in this case).
    pub fn bind_cp_var(&mut self, cp_var: Var, doms: &Domains) -> LpVar {
        if let Some(lp_var) = self.solver.cp_to_lp.get(cp_var) {
            *lp_var
        } else {
            // the initial bounds of the LP variable must hold unconditionally
            assert_eq!(
                doms.current_decision_level(),
                DecLvl::ROOT,
                "the variable bounds may have evolved since root"
            );
            let lp_var = self.solver.create_variable(
                cst_int_to_long(doms.lb(cp_var)),
                cst_int_to_long(doms.ub(cp_var)),
                &mut self.stats,
            );
            self.solver.cp_to_lp.insert(cp_var, lp_var);
            self.solver.lp_to_cp.insert(lp_var.idx(), cp_var);
            lp_var
        }
    }

    /// Creates a variable in the LP that is independent of any variable in the CP solver.
    pub fn create_auxiliary_variable(&mut self, lb: IntCst, ub: IntCst) -> LpVar {
        self.solver
            .create_variable(cst_int_to_long(lb), cst_int_to_long(ub), &mut self.stats)
    }

    /// Returns a single variable `s` that is constrained to always be equal to the given linear `sum`.
    ///
    /// In the general case, this means creating a new LP variable `s` and imposing a constraint `sum = s` in the LP.
    ///
    /// It returns `+s` or `-s`: the sign lets a sum and its opposite share the same reification variable.
    fn reify_sum(&mut self, sum: LpSum) -> Signed<LpVar> {
        // if the sum is exactly one variable, with factor +/-1, no need for a new variable to reify.
        if let Some((var, 1)) = sum.as_single_term() {
            return Signed::Plus(var);
        }
        if let Some((var, -1)) = sum.as_single_term() {
            return Signed::Minus(var);
        }

        // if we already have this sum in our cache, just reuse the reification variable.
        if let Some(reif) = self.reifications.get(&sum) {
            return Signed::Plus(*reif);
        }
        let minus_sum: LpSum = sum.iter().map(|(var, factor)| (var, -factor)).into();
        if let Some(reif) = self.reifications.get(&minus_sum) {
            return Signed::Minus(*reif);
        }

        let mut lb: LongCst = 0;
        let mut ub: LongCst = 0;

        for (var, factor) in sum.iter() {
            let (elem_lb, elem_ub) = self.solver.get_init_bounds(factor, var);
            ub = ub.saturating_add(elem_ub);
            lb = lb.saturating_add(elem_lb);
        }

        // Create a variable `s` that we will constrain to be equal to `sum`.
        // Its bounds correspond to the min/max values that the sum can take.
        let s = self.solver.create_variable(lb, ub, &mut self.stats);

        // create a constraint such that `sum = s`
        let mut constraint = sum.clone();
        constraint.push(s, -1);

        // We force s to be equal to our linear sum
        self.solver.add_constraint(constraint);
        self.stats.num_constraints += 1;

        self.reifications.insert(sum, s);

        Signed::Plus(s)
    }

    /// Adds a half-reified LinearLeq constraint of the form `active => sum <= 0`, where `sum` is a linear sum
    /// on CP variables and a constant term.
    ///
    /// `active` is the activation [`Lit`], the constraint is only active when it is evaluated to `true` and present.
    ///
    /// This method is a convenience wrapper around [`Self::add_linear_leq_constraint`] which operates on CP variables.
    /// It will first bind any CP variable in the constraint with [`Self::bind_cp_var`] to an LP variable (creating one if necessary).
    pub fn add_cp_linear_leq_constraint(&mut self, sum: &LinSum, active: Lit, doms: &Domains) {
        let sum_cst = sum.constant();
        let sum_terms = LpSum::new(
            sum.terms_slice()
                .iter()
                .map(|&svar| (self.bind_cp_var(svar.var, doms), svar.factor)),
        );
        self.add_linear_leq_constraint(sum_terms, sum_cst, active, doms)
    }

    /// Adds an `active => sum_terms + sum_cst <= 0` constraint, where `sum_terms` consists only of LP variables.
    ///
    /// LP variables can be introduced either with [`Self::bind_cp_var`] (direct mapping from CP variables) or with
    /// [`Self::create_auxiliary_variable`] (independent variable).
    pub fn add_linear_leq_constraint(
        &mut self,
        sum_terms: impl Into<LpSum>,
        sum_cst: IntCst,
        active: Lit,
        doms: &Domains,
    ) {
        let sum_terms = sum_terms.into();
        if !self.options.enabled {
            return;
        }

        let bound_val = cst_int_to_long(-sum_cst);

        // create a bound constraint (i.e. on a single variable) that is equivalent to this constraint.
        // We do this by reifying the sum into a single variable and determining the appropriate bound on this one.
        let bound_constr = match self.reify_sum(sum_terms) {
            Signed::Plus(reif) => {
                // sum_terms = reif
                // reif <= bound_val
                BoundRestriction::leq(reif, bound_val)
            }
            Signed::Minus(reif) => {
                // sum_terms = -reif
                // sum_terms  <= bound_val
                // -reif <= bound_val
                // reif >= -bound_val
                BoundRestriction::geq(reif, -bound_val)
            }
        };

        // this constraint should be activated when `active` is entailed and present
        let trigger = Conjunction::from([active, doms.presence(active)]);
        self.add_bound_update_trigger(trigger, bound_constr, doms);
    }

    /// Adds a new bound constraint of the form `l1 & ... & ln => var {<=,>=} bound`, where each `li` is a CP literal (the trigger),
    /// `var` is an LP variable, and `bound` is an integer value: a new upper/lower bound of `var`.
    ///
    /// This provides an additional mechanism for synchronizing the bounds of the LP variables to the domains in the CP solver.
    pub fn add_bound_update_trigger(
        &mut self,
        trigger: Conjunction,
        bound_update: BoundRestriction,
        domains: &Domains,
    ) {
        // use domains that mirror the state at the LP level.
        let domains = DomainsSnapshot::up_to(domains, self.lp_level());
        let at_root = self.cp_level() == DecLvl::ROOT;
        self.bound_constrs.add(trigger, bound_update, &domains, at_root);

        // A new bound constraint can tighten a bound in the learned constraints (when its trigger already holds)
        // or become a threat to them, with no event to make them pending.
        // Thus they're all marked pending so that they are all checked on the next propagation.
        self.learned.mark_pending_all();
    }

    /// Applies the bound constraints whose cause was already entailed when they were registered.
    fn apply_pending_bound_constrs(&mut self, domains: &DomainsSnapshot) -> Result<(), Contradiction> {
        while let Some(index) = self.bound_constrs.pop_pending() {
            let (cause, bound_constr) = &self.bound_constrs[index];

            let entailed = cause.iter().all(|l| domains.entails(l));

            if !entailed {
                // No longer entailed (we backtracked since the registration).
                // The watches will trigger the constraint again if its cause becomes entailed anew.
                continue;
            }

            let res = if cause.iter().all(|l| domains.entailing_level(l) == DecLvl::ROOT) {
                // A cause entailed at the root can never be undone,
                // so the bound is set permanently instead of being trailed and lost on the first backtrack below the current level.
                self.solver.set_bound_restrict_permanent(bound_constr)
            } else {
                self.solver
                    .set_bound_restrict(bound_constr, BoundJustification::Trigger(index), &mut self.trail)
            };
            // (a permanent bound is recorded too: a backtrack can overwrite it, when it restores an older value of the bound)
            self.bound_constrs.record_applied_pending(index, self.lp_level());

            if let Err(infeasible) = res {
                self.explain_infeasibility(&infeasible, domains)?;
            }
        }
        Ok(())
    }

    /// Applies the bound constraints whose trigger was completed by the newly inferred `lit`.
    fn apply_triggered_bound_constrs(&mut self, lit: Lit, lp_doms: &DomainsSnapshot) -> Result<(), Contradiction> {
        let res = self.bound_constrs.triggered_by(lit, lp_doms).try_for_each(|id| {
            let bound_constr = &self.bound_constrs[id].1;
            self.solver
                .set_bound_restrict(bound_constr, BoundJustification::Trigger(id), &mut self.trail)
                .map(|_| ())
        });
        // (the loop stops at the first infeasibility, which is always a contradiction: a bound can only be incompatible with the opposite one)
        if let Err(infeasible) = res {
            self.explain_infeasibility(&infeasible, lp_doms)?;
        }
        Ok(())
    }

    /// Applies the bound set by an event of the CP solver to the LP variable that mirrors its variable (if there is one).
    fn apply_mirrored_var_bound(&mut self, event: &Event, lp_doms: &DomainsSnapshot) -> Result<(), Contradiction> {
        let Some(&lp_var) = self.solver.cp_to_lp.get(event.affected_bound.variable()) else {
            return Ok(());
        };
        // the bound holds because this very literal was inferred in the CP solver
        let justification = BoundJustification::CpModel(event.new_literal());
        // if we have is_plus, the constraint is of the form x <= b therefore it's an upper bound
        let bound = if event.affected_bound.is_plus() {
            BoundRestriction::leq(lp_var, cst_int_to_long(event.new_upper_bound))
        } else {
            BoundRestriction::geq(lp_var, cst_int_to_long(-event.new_upper_bound))
        };
        if let Err(infeasible) = self.solver.set_bound_restrict(&bound, justification, &mut self.trail) {
            self.explain_infeasibility(&infeasible, lp_doms)?;
        }
        Ok(())
    }

    /// Attempts to derive a contradiction from a LP infeasibility and returns it as an error (to facilitate the propagation of the contradiction).
    ///
    /// In theory, any LP infeasibility leads to a contradiction in the solver because the LP is a relaxation of the CP model.
    /// However, the LP's simplex uses floating point arithmetic, and it might hand out an incorrect result.
    ///
    /// To isolate such errors from the solver, we validate the infeasibility justification from the LP with exact integer arithmetic.
    /// This may fail when 1) the LP's output was erroneous or 2) our conversion into integers lost some precision and invalidated the certificate.
    ///
    /// In both cases (which should be exceptional), we ignore the infeasibility and report that there is nothing to see.
    ///
    /// A validated certificate is also learned, if [`LpOptions::learned_rows`] is set (see [`LearnedConstraints`]).
    fn explain_infeasibility(
        &mut self,
        cause: &InfeasibilityReason,
        domains: &DomainsSnapshot,
    ) -> Result<(), Contradiction> {
        let explanation = match cause {
            InfeasibilityReason::Certified(cert) => {
                self.stats.num_certif += 1;
                // The certificate was already verified by the LP solver itself (with floating point arithmetic);
                // it is cross-checked here with exact integer arithmetic over the CP model.
                match self.solver.check_certificate(
                    cert.as_multipliers(),
                    domains,
                    &mut self.stats,
                    &self.bound_constrs,
                ) {
                    Some((violated, explanation)) => {
                        self.stats.num_val_certif += 1;
                        if self.options.learned_rows {
                            self.learned.learn(&violated, &self.solver);
                        }
                        explanation
                    }
                    None => {
                        // We could not validate this certificate, so we ignore this LP infeasibility
                        // as we are lacking a proof that it is a real UNSAT and not an internal error due to, e.g.,
                        // floating point errors.
                        self.stats.num_unstable += 1;
                        return Ok(());
                    }
                }
            }
            InfeasibilityReason::IncompatibleBounds(var) => {
                self.solver.explain_infeasible_var(*var, &self.bound_constrs)
            }
        };
        self.stats.num_contradictions += 1;
        Err(Contradiction::Explanation(explanation))
    }

    /// The decision level that the LP mirrors. It cannot be greater than the CP solver's level.
    fn lp_level(&self) -> DecLvl {
        self.trail.current_decision_level()
    }

    /// Current decision level of the CP solver.
    fn cp_level(&self) -> DecLvl {
        self.cp_decision_level.current_decision_level()
    }

    /// The level of the LP's check in this propagation, if any.
    /// An unfinished check goes on at the LP's level. Otherwise, the check is one level deeper than the LP's
    /// if the CP solver is deeper and has made enough conflicts under its node there, and at the LP's level if not.
    /// With a conflict window, there is no check while the CP solver is shallower than the mean level
    /// of the conflicts in the window of the check's node (see [`LpOptions::conflict_window`]).
    fn level_to_check(&self) -> Option<DecLvl> {
        let mut level = self.lp_level();
        if !self.unfinished_check && self.cp_level() > level {
            let start = self.windows[(level + 1).to_int() as usize].start;
            if self.num_conflicts - start >= self.options.conflict_window {
                level += 1;
            }
        }
        let cp_level = self.cp_level().to_int() as u64;
        let window = self.windows.get(level.to_int() as usize);
        let deep_enough = window.is_none_or(|w| cp_level * w.num_conflicts >= w.level_sum);
        deep_enough.then_some(level)
    }

    /// The deadline by which an LP solver call must finish.
    ///
    /// Note that the deadline is expressed in a maximum number of pivots (or amount of work) over the entire lifetime of the reasoner.
    fn lp_deadline(&self) -> aries_lp::Deadline {
        if self.options.work_credit_per_update > 0.0 {
            let work = self.solver.lp.solver_stats().work();
            let max_work = work.saturating_add(self.options.max_work_per_propagation);
            return aries_lp::Deadline::Work((self.total_work_credit as u64).min(max_work));
        }
        let max_pivots = if self.total_allowed_pivots == f64::INFINITY {
            usize::MAX
        } else if self.total_allowed_pivots <= 0.0 {
            0
        } else {
            self.total_allowed_pivots.floor() as usize
        };
        aries_lp::Deadline::NumPivots(max_pivots)
    }

    /// Grows the work credit by [`LpOptions::work_credit_per_update`] for each bound update since the last call.
    fn grow_work_credit(&mut self, domains: &Domains) {
        let num_updates = domains.trail().num_total_events();
        self.total_work_credit +=
            self.options.work_credit_per_update * (num_updates - self.num_credited_updates) as f64;
        self.num_credited_updates = num_updates;
    }
}

impl Theory for Lp {
    fn identity(&self) -> ReasonerId {
        ReasonerId::Lp
    }

    fn propagate(&mut self, cp_doms: &mut Domains) -> Result<(), Contradiction> {
        if !self.options.enabled {
            return Ok(());
        }

        // theory propagation:
        // propagate the constraints learned from the past certificates, at the CP solver's level and before the LP
        if self
            .learned
            .propagate(cp_doms, self.identity(), &self.solver, &self.bound_constrs)?
        {
            // Not required, but cheaper:
            // the solver will propagate the literals set and call us again on the propagation loop's next iteration,
            // so we avoid synchronizing the LP on a state that is about to change anyway.
            return Ok(());
        }

        if self.options.work_credit_per_update > 0.0 {
            self.grow_work_credit(cp_doms);
        }

        // `cp_doms` are the domains of the CP solver, at its current level.
        // The LP is not allowed to operate on them but must instead
        // operate on the domains as they were at the LP level (`lp_doms` below).

        // the conflict window may hold back the check
        let Some(check_level) = self.level_to_check() else {
            self.stats.num_window_skips += 1;
            return Ok(());
        };
        self.stats.num_propagate += 1;

        // run a loop over the levels added to the LP up to the check's level, which ends with a single check there.
        loop {
            // mirror the domains of the LP level.
            let lp_doms = DomainsSnapshot::up_to(cp_doms, self.lp_level());

            // Constraints registered with an already entailed cause are not triggered by any watch
            self.apply_pending_bound_constrs(&lp_doms)?;

            // We process all the newly inferred literals since last propagation and
            // up to the current decision level.
            while let Some(&event) = self
                .cp_events
                .pop_up_to(self.trail.current_decision_level(), cp_doms.trail())
            {
                let lit = event.new_literal();
                debug_assert!(cp_doms.entailing_level(lit) <= self.lp_level());

                // We first set the bounds of the constraints whose trigger was completed by the newly inferred lit,
                // then the bound of the corresponding variable of the lit in the LP (if there is one)
                self.apply_triggered_bound_constrs(lit, &lp_doms)?;
                self.apply_mirrored_var_bound(&event, &lp_doms)?;
            }

            if self.lp_level() < check_level {
                self.trail.save_state(); // bump LP level
                continue;
            }

            // check feasibility with a maximum number of pivot operations.
            let feas_result = self.solver.check_feasibility(self.lp_deadline());

            match feas_result {
                Ok(FeasibilityStatus::Feasible) => {
                    // we proved feasibility \o/
                    // the next propagation is allowed to go to the next level
                    self.unfinished_check = false;
                    self.stats.num_feasible += 1;
                }
                Ok(FeasibilityStatus::Infeasible(cause)) => {
                    // infeasibility in the LP, compute a contradiction and short-circuit
                    self.explain_infeasibility(&cause, &lp_doms)?;
                    // if we are here, it means we could not validate the infeasibility T_T
                    // TODO: right now we do nothing but we may want to take some measure
                    // to improve numerical stability or decrease the computational effort
                    // (the LP moves on to the next level, where a later check may give a valid certificate)
                    self.unfinished_check = false;
                }
                Err(SolverFailure::Timeout) => {
                    // not enough time allocated to the LP, we will continue later at the same level
                    self.stats.num_check_timeouts += 1;
                    self.unfinished_check = true;
                }
                Err(SolverFailure::Unstable) => {
                    // solver had numerical problems and could not reach a conclusion
                    // TODO: see above, we may want to take measures to improve results or reduce cost
                    self.stats.num_unstable += 1;
                    self.unfinished_check = true;
                }
            }
            return Ok(());
        }
    }

    // The LP reasoner (its learned constraints included) is only propagated at quiescence,
    // i.e. once the other reasoners have inferred all they could in a round of propagation of the solver.
    // Otherwise, the LP's contradictions would mostly preempt the ones that the other, cheaper reasoners find at the same node.
    fn propagate_at_quiescence_only(&self) -> bool {
        true
    }

    // The conflict's level is added to the windows that are still open, among those of the nodes above it
    // (see `LpOptions::conflict_window`).
    fn on_conflict(&mut self) {
        self.num_conflicts += 1;
        if self.options.conflict_window == 0 {
            return;
        }
        let level = self.cp_level().to_int() as u64;
        // (the root has no window)
        for w in self.windows.iter_mut().take(level as usize + 1).skip(1) {
            if self.num_conflicts - w.start <= self.options.conflict_window {
                w.level_sum += level;
                w.num_conflicts += 1;
            }
        }
    }

    // Only the literals set by the learned constraints are explained: the LP itself only gives contradictions
    fn explain(
        &mut self,
        literal: Lit,
        context: InferenceCause,
        state: &DomainsSnapshot,
        out_explanation: &mut Explanation,
    ) {
        self.learned.explain_deactivation(
            literal,
            context.payload,
            state,
            out_explanation,
            &self.solver,
            &self.bound_constrs,
        );
    }

    fn print_stats(&self) {
        if self.options.enabled {
            println!("# propagations: {}", self.stats.num_propagate);
            println!("# contradictions: {}", self.stats.num_contradictions);
            println!("# constraints: {}", self.stats.num_constraints);
            println!("# variables: {}", self.stats.num_variables);
            println!(
                "# certificates: {}, valid: {}, overflow: {}",
                self.stats.num_certif, self.stats.num_val_certif, self.stats.num_overflow
            );
            println!("# pivots: {}", self.solver.lp.solver_stats().num_pivots);
            println!("# timeouts: {}", self.stats.num_check_timeouts);
            println!("# unstable: {}", self.stats.num_unstable);
            if self.options.learned_rows {
                self.learned.print_stats();
            }
            if self.options.conflict_window > 0 {
                println!("# skipped checks (conflict window): {}", self.stats.num_window_skips);
            }
        } else {
            println!("DISABLED");
        }
    }

    fn clone_box(&self) -> Box<dyn Theory> {
        Box::new(self.clone())
    }
}

impl Backtrack for Lp {
    fn save_state(&mut self) -> DecLvl {
        // bump number of allowed pivots
        self.total_allowed_pivots += self.options.pivots_per_decision;

        // track solver level
        let level = self.cp_decision_level.save_state();

        // the CP solver's new node starts with an empty conflict window (see `LpOptions::conflict_window`)
        let index = level.to_int() as usize;
        if self.windows.len() <= index {
            self.windows.resize(index + 1, ConflictWindow::default());
        }
        self.windows[index] = ConflictWindow {
            start: self.num_conflicts,
            ..Default::default()
        };
        level
    }

    fn num_saved(&self) -> u32 {
        // use the CP level as this is what should be externally visible.
        self.cp_decision_level.num_saved()
    }

    fn restore_last(&mut self) {
        // track solver state
        self.cp_decision_level.restore_last();

        self.learned.backtrack_to(self.cp_level());

        // if the solver backtracked past the current LP level, we need to backtrack on it too.
        if self.cp_level() < self.lp_level() {
            self.trail.restore_last_with(|lp_event| {
                let _ = self.solver.set_bound(
                    lp_event.var,
                    lp_event.bound,
                    lp_event.old_val,
                    lp_event.old_justification,
                );
            });

            self.bound_constrs.backtrack_to(self.lp_level());
            debug_assert_eq!(self.cp_level(), self.lp_level());
            // an unfinished check at the undone level is dropped
            self.unfinished_check = false;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::f64;

    use rand::{
        Rng, SeedableRng,
        rngs::SmallRng,
        seq::{IteratorRandom, SliceRandom},
    };

    use crate::{
        core::{IntCst, state::Cause},
        lang::linear::ScaledVar,
        reasoners::cp::testing::pick_decisions,
    };

    use super::*;

    fn get_nb_x(sparse_proportion: f32, rng: &mut SmallRng, nb_var: usize) -> usize {
        let k = 1.0 / sparse_proportion - 1.0;

        let nb_x_float = (nb_var - 1) as f32 * rng.random::<f32>().powf(k); // we have a f32 in the range [0.0, nb_var - 1)

        1 + nb_x_float as usize
    }

    fn gen_filled_lp_domain(
        nb_var: usize,
        nb_const: usize,
        min: IntCst,
        max: IntCst,
        sparse_proportion: f32,
        seed: u64,
    ) -> (Lp, Domains) {
        let mut lp_reasoner = Lp::default();
        lp_reasoner.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        lp_reasoner.enable();

        let mut d = Domains::new();

        let mut rng = SmallRng::seed_from_u64(seed);

        let var_vec: Vec<Var> = (0..nb_var).map(|_| d.new_var(min, max)).collect();

        for _ in 0..nb_const {
            let nb_x = get_nb_x(sparse_proportion, &mut rng, nb_var);

            let x_vec: Vec<&Var> = var_vec.iter().choose_multiple(&mut rng, nb_x);

            let vars: Vec<ScaledVar> = x_vec
                .iter()
                .map(|&&v| ScaledVar {
                    var: v,
                    factor: rng.random_range(min..=max),
                })
                .collect();

            // println!("constraint: {:?}", linear_sum);

            let bound_val = rng.random_range(min..=max);

            let sum = LinSum::new(bound_val, vars);

            let active = d.new_var(-1, 1).geq(0); // Inspired from mul.rs, might need to be changed

            // println!("active var: {:?}, constraint: {:?}", active, sum);

            lp_reasoner.add_cp_linear_leq_constraint(&sum, active, &d);
        }

        (lp_reasoner, d)
    }

    /// Adapted from testing.rs in cp reasoner
    ///
    /// Test that triggers propagation of random decisions and checks the explanations are correct
    ///
    /// IMPORTANT: These tests rely on the `propagate` implementation and are not meaningful if this one is buggy
    /// (but they may show that it is in fact incoherent when called in different contexts)
    fn test_explanations(d: &Domains, lp: &mut Lp) {
        let mut decisions_rng = SmallRng::seed_from_u64(0);
        // function that returns a given number of decisions to be applied later
        // it uses the RNG above to drive its random choices
        // new rng for local use
        let mut rng = SmallRng::seed_from_u64(0);

        // println!("\nBounds 1: {:?}", lp.solver.bounds);

        let mut nb_explanation = 0;

        // repeat a large number of random tests
        for _ in 0..100 {
            let mut lp = lp.clone();
            let mut lp_bis = lp.clone();

            if d.variables().all(|v| d.is_bound(v)) {
                println!("Warning: all variables are bound, no tests run");
                return;
            }

            // pick a random set of decisions
            let decisions = pick_decisions(d, 1, 30, &mut decisions_rng);
            // println!("decisions: {decisions:?}");

            // get a copy of the domain on which to apply all decisions
            let mut d = d.clone();
            d.save_state();
            lp.save_state();

            // apply all decisions (note: some may be ignored because they are no-op or contradictions)
            // println!("Decisions: ");
            for dec in decisions {
                let res = d.set(dec, Cause::Decision);
                if res == Ok(true) {
                    // println!("  {dec:?}");
                }
            }
            // propagate
            match lp.propagate(&mut d) {
                Ok(()) => {} // no contradiction: nothing to check, as these tests only check the explanations of contradictions
                Err(contradiction) => {
                    // propagation failure, check that the contradiction is a valid one
                    let explanation = match contradiction {
                        Contradiction::Explanation(expl) => expl,
                        Contradiction::InvalidUpdate(_) => unreachable!(), // Unreachable branch as only learned rows (off here) set literals
                    };

                    nb_explanation += 1;

                    let mut d = d.clone();
                    d.reset();
                    // get the conjunction and shuffle it
                    // note that we do not check minimality here
                    let mut conjuncts = explanation.lits;
                    conjuncts.shuffle(&mut rng);
                    for &conjunct in &conjuncts {
                        d.set(conjunct, Cause::Decision).unwrap();
                    }

                    assert!(
                        lp_bis.propagate(&mut d).is_err(),
                        "explanation: {conjuncts:?} did not trigger an inconsistency\n"
                    );
                }
            }
        }
        println!("{nb_explanation}");
    }

    #[test]
    fn test_propagate_random() {
        let n = 100;
        for seed in 0..n {
            println!("seed: {seed}");
            let (mut lp, d) = gen_filled_lp_domain(30, 30, -100, 100, 0.1, seed);
            test_explanations(&d, &mut lp);
        }
    }

    #[test]
    fn test_propagate_random_unrefined() {
        let n = 100;
        for seed in 0..n {
            println!("seed: {seed}");
            let (mut lp, d) = gen_filled_lp_domain(30, 30, -100, 100, 0.1, seed);
            lp.solver.is_explanation_refined = false;
            test_explanations(&d, &mut lp);
        }
    }

    fn backtracking_single(d: &mut Domains, lp: &mut Lp) {
        let mut decisions_rng = SmallRng::seed_from_u64(0);
        // function that returns a given number of decisions to be applied later
        // it uses the RNG above to drive its random choices
        // new rng for local use
        let mut rng = SmallRng::seed_from_u64(0);

        let init_solver = lp.solver.clone();

        // repeat a large number of random tests
        for _ in 0..100 {
            lp.save_state();

            if d.variables().all(|v| d.is_bound(v)) {
                println!("Warning: all variables are bound, no tests run");
                return;
            }

            // pick a random set of decisions
            let decisions = pick_decisions(d, 1, 30, &mut decisions_rng);
            // println!("decisions: {decisions:?}");

            d.save_state();

            // apply all decisions (note: some may be ignored because they are no-op or contradictions)
            // println!("Decisions: ");
            for dec in decisions {
                let res = d.set(dec, Cause::Decision);
                if res == Ok(true) {
                    // println!("  {dec:?}");
                }
            }
            // propagate
            match lp.propagate(d) {
                Ok(()) => {} // no contradiction: nothing to check, as these tests only check the explanations of contradictions
                Err(contradiction) => {
                    // propagation failure, check that the contradiction is a valid one
                    let explanation = match contradiction {
                        Contradiction::Explanation(expl) => expl,
                        Contradiction::InvalidUpdate(_) => unreachable!(), // Unreachable branch as only learned rows (off here) set literals
                    };
                    lp.restore_last();
                    lp.save_state();

                    d.restore_last();
                    d.save_state();

                    // get the conjunction and shuffle it
                    // note that we do not check minimality here
                    let mut conjuncts = explanation.lits;
                    conjuncts.shuffle(&mut rng);
                    for &conjunct in &conjuncts {
                        d.set(conjunct, Cause::Decision).unwrap();
                    }

                    assert!(
                        lp.propagate(d).is_err(),
                        "explanation: {conjuncts:?} did not trigger an inconsistency\n"
                    );
                }
            }

            d.restore_last();
            lp.restore_last();

            assert!(init_solver == lp.solver);
        }
    }

    #[test]
    fn test_backtracking() {
        let n = 100;
        for seed in 0..n {
            println!("seed: {seed}");
            let (mut lp, mut d) = gen_filled_lp_domain(30, 30, -100, 100, 0.1, seed);
            lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
            backtracking_single(&mut d, &mut lp);
        }
    }

    /// A conflict that a bound constraint took part in must be explained by the literals of its trigger.
    ///
    /// Reporting an empty explanation instead would read as "infeasible whatever was decided", and
    /// the solver would conclude that the whole problem is unsatisfiable.
    #[test]
    fn test_aux_binding_explains_conflict() {
        let mut d = Domains::new();
        let p = d.new_var(0, 1);
        let q = d.new_var(0, 1);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        let aux_a: LpVar = lp.create_auxiliary_variable(0, 1);
        let aux_b: LpVar = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `-a - b + 1 <= 0`
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 1, Lit::TRUE, &d);

        lp.add_bound_update_trigger(p.leq(0).into(), BoundRestriction::leq(aux_a, 0), &d);
        lp.add_bound_update_trigger(q.leq(0).into(), BoundRestriction::leq(aux_b, 0), &d);

        d.save_state();
        lp.save_state();
        d.set(p.leq(0), Cause::Decision).unwrap();
        d.set(q.leq(0), Cause::Decision).unwrap();

        let Err(Contradiction::Explanation(expl)) = lp.propagate(&mut d) else {
            panic!("both columns are bound to 0, which `aux_a + aux_b >= 1` forbids");
        };
        assert!(expl.literals().contains(&p.leq(0)), "{:?}", expl.literals());
        assert!(expl.literals().contains(&q.leq(0)), "{:?}", expl.literals());
    }

    /// A bound-update trigger can restrict an LP variable that is mapped to a CP variable
    /// (here through the -1 shortcut of `reify_sum`), without any counterpart event in the CP solver.
    /// A conflict such a bound takes part in must be explained by the trigger's literals:
    /// the CP solver alone does not entail the bound.
    #[test]
    fn test_mapped_var_bound_trigger_explains_conflict() {
        let mut d = Domains::new();
        let x = d.new_var(-100, 100);
        let a = d.new_var(-1, 1).geq(0);
        let c = d.new_var(-1, 1).geq(0);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        lp.enable();

        let lp_x = lp.bind_cp_var(x, &d);
        // s = 97 * x, with s <= 87 when `a`
        lp.add_linear_leq_constraint(vec![(lp_x, 97)], -87, a, &d);
        // -1 shortcut: the bound x >= 34 lands on the mapped variable itself, when `c`
        lp.add_linear_leq_constraint(vec![(lp_x, -1)], 34, c, &d);

        d.save_state();
        lp.save_state();
        d.set(a, Cause::Decision).unwrap();
        d.set(c, Cause::Decision).unwrap();

        let Err(Contradiction::Explanation(expl)) = lp.propagate(&mut d) else {
            panic!("x >= 34 implies 97*x >= 3298, which contradicts 97*x <= 87");
        };
        assert!(expl.literals().contains(&a), "{:?}", expl.literals());
        assert!(expl.literals().contains(&c), "{:?}", expl.literals());
    }

    /// A trigger whose bound the conflict does not need is left out of the explanation:
    /// with `b` at its unconditional bound 3 instead of 2, `a + b >= 5` still fails since `a <= 0`.
    #[test]
    fn test_trigger_covered_by_slack_is_left_out() {
        let mut d = Domains::new();
        let p = d.new_var(0, 1);
        let q = d.new_var(0, 1);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        let aux_a: LpVar = lp.create_auxiliary_variable(0, 10);
        let aux_b: LpVar = lp.create_auxiliary_variable(0, 3);
        lp.enable();
        // `-a - b + 5 <= 0`
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 5, Lit::TRUE, &d);

        lp.add_bound_update_trigger(p.leq(0).into(), BoundRestriction::leq(aux_a, 0), &d);
        lp.add_bound_update_trigger(q.leq(0).into(), BoundRestriction::leq(aux_b, 2), &d);

        d.save_state();
        lp.save_state();
        d.set(p.leq(0), Cause::Decision).unwrap();
        d.set(q.leq(0), Cause::Decision).unwrap();

        let Err(Contradiction::Explanation(expl)) = lp.propagate(&mut d) else {
            panic!("`a <= 0` and `b <= 2` contradict `a + b >= 5`");
        };
        assert!(expl.literals().contains(&p.leq(0)), "{:?}", expl.literals());
        assert!(!expl.literals().contains(&q.leq(0)), "{:?}", expl.literals());
    }

    /// Several bound updates may target the same LP variable, from triggers and from the CP solver's
    /// synchronization alike. Each restricting update is trailed with the previous value and
    /// justification of the bound, so backtracking must restore the exact prior state.
    #[test]
    fn test_multiple_bound_updates_are_trailed() {
        let mut d = Domains::new();
        let x = d.new_var(-10, 10);
        let a = d.new_var(-1, 1).geq(0);
        let b = d.new_var(-1, 1).geq(0);

        let mut lp = Lp::default();
        lp.enable();
        let lp_x = lp.bind_cp_var(x, &d);

        // two triggers restricting the same upper bound
        lp.add_bound_update_trigger(a.into(), BoundRestriction::leq(lp_x, 5), &d);
        lp.add_bound_update_trigger(b.into(), BoundRestriction::leq(lp_x, 2), &d);

        let init_solver = lp.solver.clone();

        // both triggers apply, the second one restricting the bound further
        d.save_state();
        lp.save_state();
        d.set(a, Cause::Decision).unwrap();
        d.set(b, Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_ok());
        assert_eq!(lp.solver.bounds[lp_x.idx()].upper, 2);

        // backtracking restores the initial bound together with its justification
        lp.restore_last();
        d.restore_last();
        assert!(lp.solver == init_solver);

        // each trigger can now be applied on its own
        d.save_state();
        lp.save_state();
        d.set(a, Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_ok());
        assert_eq!(lp.solver.bounds[lp_x.idx()].upper, 5);
        lp.restore_last();
        d.restore_last();
        assert!(lp.solver == init_solver);

        // a trigger interleaved with a synchronization from the CP solver
        d.save_state();
        lp.save_state();
        d.set(a, Cause::Decision).unwrap();
        d.set(x.leq(3), Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_ok());
        assert_eq!(lp.solver.bounds[lp_x.idx()].upper, 3);
        lp.restore_last();
        d.restore_last();
        assert!(lp.solver == init_solver);
    }

    /// A bound pushed by a bound constraint does not outlive the cause that justified it: backtracking past that cause releases the bound.
    /// The bound constraint itself of course stays registered, and pushes it again if its cause becomes entailed again.
    #[test]
    fn test_aux_var_bound_is_released_after_backtrack() {
        let mut d = Domains::new();
        let p = d.new_var(0, 1);
        let q = d.new_var(0, 1);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        let aux_a: LpVar = lp.create_auxiliary_variable(0, 1);
        let aux_b: LpVar = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `-a - b + 1 <= 0`
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 1, Lit::TRUE, &d);

        lp.add_bound_update_trigger(p.leq(0).into(), BoundRestriction::leq(aux_a, 0), &d);
        lp.add_bound_update_trigger(q.leq(0).into(), BoundRestriction::leq(aux_b, 0), &d);

        d.save_state();
        lp.save_state();
        d.set(p.leq(0), Cause::Decision).unwrap();
        d.set(q.leq(0), Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_err());

        lp.restore_last();
        d.restore_last();

        assert!(
            lp.propagate(&mut d).is_ok(),
            "the bound constraints no longer hold, so the columns should be free again"
        );
    }

    /// A bound constraint registered when its cause is already entailed pushes its bound above the level of that cause.
    /// Backtracking to in-between releases the bound while the cause still holds, so it has to be pushed again, or there will be no watch to fire it.
    #[test]
    fn test_aux_var_bound_is_repushed_after_backtrack() {
        let mut d = Domains::new();
        let p = d.new_var(0, 1);
        let q = d.new_var(0, 1);
        let unrelated = d.new_var(0, 1);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        let aux_a: LpVar = lp.create_auxiliary_variable(0, 1);
        let aux_b: LpVar = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `-a - b + 1 <= 0`
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 1, Lit::TRUE, &d);

        // level 1: the causes of both bound constraints become entailed here
        d.save_state();
        lp.save_state();
        d.set(p.leq(0), Cause::Decision).unwrap();
        d.set(q.leq(0), Cause::Decision).unwrap();

        // level 2
        d.save_state();
        lp.save_state();
        d.set(unrelated.leq(0), Cause::Decision).unwrap();

        // level 3: the bound constraints are only registered now, long after their causes started holding
        d.save_state();
        lp.save_state();

        lp.add_bound_update_trigger(p.leq(0).into(), BoundRestriction::leq(aux_a, 0), &d);
        lp.add_bound_update_trigger(q.leq(0).into(), BoundRestriction::leq(aux_b, 0), &d);

        assert!(lp.propagate(&mut d).is_err());

        lp.restore_last();
        d.restore_last();

        assert!(
            lp.propagate(&mut d).is_err(),
            "`p <= 0` and `q <= 0` still hold at this level, so both columns are still bound to 0"
        );
    }

    /// Same as above, for a bound constraint registered after others were already applied from the pending list.
    #[test]
    fn test_late_pending_constraint_is_repushed_after_backtrack() {
        let mut d = Domains::new();
        let p = d.new_var(0, 1);
        let unrelated = d.new_var(0, 1);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        let aux_a: LpVar = lp.create_auxiliary_variable(0, 1);
        let aux_b: LpVar = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `-a - b + 1 <= 0`, applied from the pending list at the root
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 1, Lit::TRUE, &d);
        lp.add_bound_update_trigger(Lit::TRUE.into(), BoundRestriction::leq(aux_a, 0), &d);
        assert!(lp.propagate(&mut d).is_ok());

        // level 1: the cause of the second bound constraint becomes entailed here
        d.save_state();
        lp.save_state();
        d.set(p.leq(0), Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_ok());

        // level 2
        d.save_state();
        lp.save_state();
        d.set(unrelated.leq(0), Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_ok());

        // level 3: the second bound constraint is registered, and applied from the pending list at LP level 2
        d.save_state();
        lp.save_state();
        lp.add_bound_update_trigger(p.leq(0).into(), BoundRestriction::leq(aux_b, 0), &d);
        assert!(lp.propagate(&mut d).is_err());

        // back to level 1
        lp.restore_last();
        d.restore_last();
        lp.restore_last();
        d.restore_last();
        assert!(
            lp.propagate(&mut d).is_err(),
            "`p <= 0` still holds at this level, so the column of `b` is still bound to 0"
        );
    }

    /// A bound constraint does not apply while its scope is unknown, and applies once it becomes entailed —
    /// even though the event is then on the scope rather than on the trigger.
    #[test]
    fn test_aux_binding_scope() {
        let mut d = Domains::new();
        let p = d.new_var(0, 1);
        let q = d.new_var(0, 1);
        let scope = d.new_var(0, 1);

        let mut lp = Lp::default();
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation
        let aux_a: LpVar = lp.create_auxiliary_variable(0, 1);
        let aux_b: LpVar = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `-a - b + 1 <= 0`
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 1, Lit::TRUE, &d);

        lp.add_bound_update_trigger(p.leq(0).into(), BoundRestriction::leq(aux_a, 0), &d);
        lp.add_bound_update_trigger([scope.geq(1), q.leq(0)].into(), BoundRestriction::leq(aux_b, 0), &d);

        d.save_state();
        lp.save_state();
        d.set(p.leq(0), Cause::Decision).unwrap();
        d.set(q.leq(0), Cause::Decision).unwrap();
        assert!(
            lp.propagate(&mut d).is_ok(),
            "the second bound constraint is out of scope, so its column is still free"
        );

        d.save_state();
        lp.save_state();
        d.set(scope.geq(1), Cause::Decision).unwrap();
        assert!(
            lp.propagate(&mut d).is_err(),
            "entering the scope binds the second column too"
        );
    }

    /// A constraint whose cause holds at the root is applied even though no watch can ever fire for
    /// it, and it survives a backtrack below the level at which it was registered.
    #[test]
    fn test_root_cause_constraint_is_permanent() {
        let mut d = Domains::new();
        let mut lp = Lp::default();
        let aux_a = lp.create_auxiliary_variable(0, 1);
        lp.enable();

        d.save_state();
        lp.save_state();

        // `aux_a <= 0`, registered above the root but justified by `Lit::TRUE`, which can never stop holding.
        // No watch can fire for such a cause, so it is only ever applied by the pending list, without being trailed.
        lp.add_linear_leq_constraint(vec![(aux_a, 1)], 0, Lit::TRUE, &d);
        assert!(lp.propagate(&mut d).is_ok());

        lp.restore_last();
        d.restore_last();

        // `aux_a >= 1`, which only conflicts if the bound above was unaffected by the backtrack
        lp.add_linear_leq_constraint(vec![(aux_a, -1)], 1, Lit::TRUE, &d);
        assert!(
            lp.propagate(&mut d).is_err(),
            "a bound justified at the root must not be undone by a backtrack"
        );
    }

    /// The constraint learned from a certificate that `p <= -1 & q <= -1` is infeasible is kept after a backtrack.
    /// When `p <= -1` is set again, it sets `q >= 0`.
    /// When `p <= -1` and `q <= -1` are both set again, it gives the contradiction itself, before the simplex runs.
    #[test]
    fn test_past_certificate_reused() {
        let mut d = Domains::new();
        let p = d.new_var(-5, 5);
        let q = d.new_var(-5, 5);

        let mut lp = Lp::default();
        lp.options.learned_rows = true;
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation

        let aux_a = lp.create_auxiliary_variable(0, 1);
        let aux_b = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `-a - b + 1 <= 0`
        lp.add_linear_leq_constraint(vec![(aux_a, -1), (aux_b, -1)], 1, Lit::TRUE, &d);
        lp.add_bound_update_trigger(p.leq(-1).into(), BoundRestriction::leq(aux_a, 0), &d);
        lp.add_bound_update_trigger(q.leq(-1).into(), BoundRestriction::leq(aux_b, 0), &d);

        // the LP gives a certificate that `p <= -1 & q <= -1` is infeasible
        d.save_state();
        lp.save_state();
        d.set(p.leq(-1), Cause::Decision).unwrap();
        d.set(q.leq(-1), Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_err());
        assert_eq!(lp.learned.num_constrs(), 1);
        lp.restore_last();
        d.restore_last();

        d.save_state();
        lp.save_state();
        d.set(p.leq(-1), Cause::Decision).unwrap();
        assert!(lp.propagate(&mut d).is_ok());
        assert!(d.entails(q.geq(0)));

        // explained by `p <= -1`, as is any weaker literal (the solver may ask for one)
        let cause = d
            .get_event(d.implying_event(q.geq(0)).unwrap())
            .cause
            .as_external_inference()
            .unwrap();
        assert_eq!(cause.writer, ReasonerId::Lp);
        for l in [q.geq(0), q.geq(-3)] {
            let mut expl = Explanation::new();
            lp.explain(l, cause, &DomainsSnapshot::preceding(&d, q.geq(0)), &mut expl);
            assert_eq!(expl.literals(), &[p.leq(-1)]);
        }
        lp.restore_last();
        d.restore_last();

        // (the learned constraint is checked before the LP)
        d.save_state();
        lp.save_state();
        d.set(p.leq(-1), Cause::Decision).unwrap();
        d.set(q.leq(-1), Cause::Decision).unwrap();
        let Err(Contradiction::Explanation(expl)) = lp.propagate(&mut d) else {
            panic!("a constraint learned from the certificate is violated");
        };
        assert!(expl.literals().contains(&p.leq(-1)), "{:?}", expl.literals());
        assert!(expl.literals().contains(&q.leq(-1)), "{:?}", expl.literals());
        assert_eq!(lp.learned.num_contradictions, 1);
    }

    /// With a conflict window of 2, the LP checks the node at level 1 only once the solver has made 2 conflicts under it,
    /// and then only while the solver is at least as deep as their mean level (2 here).
    #[test]
    fn test_conflict_window() {
        let mut d = Domains::new();
        let mut lp = Lp::default();
        lp.options.conflict_window = 2;
        lp.total_allowed_pivots = f64::INFINITY; // unlimited propagation

        let a = lp.create_auxiliary_variable(0, 1);
        lp.enable();
        // `a - 1 <= 0`
        lp.add_linear_leq_constraint(vec![(a, 1)], -1, Lit::TRUE, &d);

        let save = |d: &mut Domains, lp: &mut Lp| {
            d.save_state();
            lp.save_state();
        };
        let restore = |d: &mut Domains, lp: &mut Lp| {
            lp.restore_last();
            d.restore_last();
        };

        // no conflict under the node at level 1 yet: the LP stays at the root
        save(&mut d, &mut lp);
        assert!(lp.propagate(&mut d).is_ok());
        assert_eq!(lp.lp_level(), DecLvl::ROOT);

        // two conflicts at level 2, under two nodes there
        for _ in 0..2 {
            save(&mut d, &mut lp);
            lp.on_conflict();
            restore(&mut d, &mut lp);
        }
        // back at level 1, the solver is shallower than usual under the node there
        assert!(lp.propagate(&mut d).is_ok());
        assert_eq!(lp.lp_level(), DecLvl::ROOT);
        assert_eq!(lp.stats.num_window_skips, 1);

        save(&mut d, &mut lp);
        assert!(lp.propagate(&mut d).is_ok());
        assert_eq!(lp.lp_level(), DecLvl::new(1));
    }

    /// With a work limit of 1 per propagation, a check that needs pivots doesn't conclude in its first propagation,
    /// even with an unlimited work credit, and goes on in the next ones until it concludes.
    #[test]
    fn test_max_work_per_propagation() {
        let mut d = Domains::new();
        let mut lp = Lp::default();
        lp.options.work_credit_per_update = 1.0;
        lp.options.max_work_per_propagation = 1;
        lp.total_work_credit = f64::INFINITY;

        let x = lp.create_auxiliary_variable(0, 2);
        let y = lp.create_auxiliary_variable(0, 2);
        lp.enable();
        // `x + y = 3`, which no bounds of `x` and `y` satisfy, so the simplex needs pivots
        lp.add_linear_leq_constraint(vec![(x, -1), (y, -1)], 3, Lit::TRUE, &d);
        lp.add_linear_leq_constraint(vec![(x, 1), (y, 1)], -3, Lit::TRUE, &d);

        assert!(lp.propagate(&mut d).is_ok());
        assert!(lp.unfinished_check);
        for _ in 0..10 {
            if !lp.unfinished_check {
                break;
            }
            assert!(lp.propagate(&mut d).is_ok());
        }
        assert_eq!(lp.stats.num_feasible, 1);
    }
}
