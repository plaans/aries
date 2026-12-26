use std::time::Instant;

use crate::{
    Bound, ComparisonOp, CsVec, Error, Variable,
    helpers::{resized_view, to_dense},
    lu::{LUFactors, ScratchSpace, lu_factorize},
    results::{InfeasibilityReason, NumericalErrors},
    sparse::{ScatteredVec, SparseMat, SparseVec},
};

use crate::prelude::*;
use crate::validation;

use sprs::CompressedStorage;

type CsMat = sprs::CsMatI<f64, usize>;

const EPS: f64 = 1e-8;

/// Number of consecutive non-improving dual pivots after which the anti-degeneracy
/// perturbations are refreshed with a new pattern. See [`Solver::restore_feasibility`].
const STALL_PIVOT_LIMIT: usize = 100;

/// Base magnitude of the anti-degeneracy perturbations. See [`Solver::perturb_obj_coeff`].
const PERTURBATION: f64 = 1e-6;

/// Number of dual pivots of a window of the adaptive perturbations. See [`Solver::adapt_perturbations`].
const ADAPT_WINDOW: u64 = 100;
/// Minimum number of degenerate dual pivots in a window for the adaptive perturbations to grow.
const ADAPT_MIN_DEGENERATE: u32 = 30;
/// Factor by which the adaptive perturbations grow.
const ADAPT_GROWTH: f64 = 10.0;
/// Factor of their base size up to which the adaptive perturbations grow.
const ADAPT_MAX_SCALE: f64 = 1000.0;

#[derive(Clone)]
pub(crate) struct Solver {
    pub(crate) num_vars: usize,

    pub(crate) orig_obj_coeffs: Vec<f64>,
    pub(crate) orig_var_mins: Vec<f64>,
    pub(crate) orig_var_maxs: Vec<f64>,
    pub(crate) orig_constraints: CsMat, // excluding rhs
    orig_constraints_csc: CsMat,
    pub(crate) orig_rhs: Vec<f64>,

    enable_primal_steepest_edge: bool,
    enable_dual_steepest_edge: bool,

    /// Whether the basic variables are known to satisfy their bounds.
    is_primal_feasible: bool,

    /// Whether the current basis is known to be dual feasible with the *exact* reduced costs
    /// of [`Self::orig_obj_coeffs`].
    ///
    /// Invariant: if this is `true`, then [`Self::nb_var_obj_coeffs`] are exactly the reduced
    /// costs of the original objective for the current basis — in particular they contain no
    /// perturbation or shift (see [`Self::perturb_obj_coeffs`] and [`Self::shift_obj_coeff`]).
    ///
    /// It is `false` in any of the following situations:
    /// - a non-basic variable's reduced cost pulls it outside the bound it sits at
    ///   (genuine dual infeasibility), or nothing is known about the reduced costs
    ///   (after a bound update or a structural addition left them stale);
    /// - the reduced costs are not the exact ones: an artificial objective is in use, or
    ///   anti-degeneracy perturbations or Harris shifts have been applied (tracked by
    ///   [`Self::obj_coeffs_inexact`]; only [`Self::recalc_obj_coeffs`] removes them).
    ///
    /// In all cases the reaction is the same: [`Self::optimize`] recomputes the reduced
    /// costs from the original objective and re-optimizes, restoring exact optimality.
    /// Feasibility checking ([`Self::solve_feasibility`]) is unaffected: it runs the dual
    /// simplex, which only requires the costs it is given to be dual feasible, exact or not.
    is_dual_feasible: bool,

    /// `true` if [`Self::nb_var_obj_coeffs`] may deviate from the exact reduced costs of
    /// [`Self::orig_obj_coeffs`] for the current basis.
    ///
    /// This is the case when an artificial objective is in use (see [`Solver::try_new`]),
    /// or when anti-degeneracy perturbations or Harris shifts have been applied (see
    /// [`Self::perturb_obj_coeffs`] and [`Self::shift_obj_coeff`]).
    ///
    /// Invariant: this flag is `false` if and only if the reduced costs are exact.
    /// [`Self::recalc_obj_coeffs`] is the only place where it is cleared. Consumers that
    /// need the exact reduced costs — [`Self::optimize`] — recompute them when this flag
    /// is set, so they remain correct regardless of the context in which they are called.
    obj_coeffs_inexact: bool,

    /// `true` if anti-degeneracy perturbations have been applied to the reduced costs
    /// and not removed since.
    ///
    /// Invariant: cleared together with [`Self::obj_coeffs_inexact`] by
    /// [`Self::recalc_obj_coeffs`]. It guards [`Self::perturb_obj_coeffs`] against
    /// accumulating perturbations on top of each other.
    obj_coeffs_perturbed: bool,

    /// Number of consecutive dual pivots that did not significantly improve the objective
    /// (see [`Self::restore_feasibility`]), and index of the current perturbation pattern.
    ///
    /// These persist across calls to [`Self::restore_feasibility`] so that stalls are
    /// detected even when the restoration is spread over many calls with a tight pivot
    /// budget — the LP reasoner typically allows only a handful of pivots per call, and
    /// a cycle that spans calls must still be broken by refreshing the perturbations.
    stalled_pivots: usize,
    perturb_round: u32,

    /// After how many dual pivots of a feasibility check its perturbations may grow
    /// (see [`SimplexOptions::adaptive_perturbations_after`]), and their current factor: 1, then multiplied by
    /// [`ADAPT_GROWTH`] (up to [`ADAPT_MAX_SCALE`]) after each window of such pivots with enough degenerate ones
    /// (see [`Self::adapt_perturbations`]). It only grows, across checks.
    adaptive_perturbations_after: Option<u64>,
    perturbation_scale: f64,
    /// With adaptive perturbations: the dual pivots of the current feasibility check (which may span several calls
    /// to [`Self::restore_feasibility`]), and how many of those of its current window of [`ADAPT_WINDOW`] pivots were
    /// degenerate.
    check_pivots: u64,
    adapt_window_degenerate: u32,

    // Updated on each pivot
    /// For each var: whether it is basic/non-basic and the corresponding index.
    var_states: Vec<VarState>,
    /// For each var: its non-basic index, or `u32::MAX` if it is basic.
    /// A compact copy of `var_states`, faster to read when computing a row of coefficients.
    nb_index: Vec<u32>,
    basis_solver: BasisSolver,

    /// First constraint row not yet processed by the basis solver, if any.
    ///
    /// Invariant: `pending.is_none()` if and only if the basis solver is in sync with
    /// `basic_vars` and `orig_constraints_csc`.
    ///
    /// Structural additions (`add_variable`, `add_constraint`) break the invariant by setting
    /// this to the index of the first new row (or `num_constraints()` for a variable, which
    /// adds no row). [`Solver::solve_feasibility`] and [`Solver::initial_solve`] restore it,
    /// with a single refactorization regardless of the number of additions, before any use of
    /// the basis solver.
    pending: Option<usize>,

    /// For each constraint the corresponding basic var.
    basic_vars: Vec<usize>,
    basic_var_vals: Vec<f64>,
    basic_var_mins: Vec<f64>,
    basic_var_maxs: Vec<f64>,
    dual_edge_sq_norms: Vec<f64>,

    /// Remaining variables. (idx -> var), 'nb' means 'non-basic'
    nb_vars: Vec<usize>,
    nb_var_obj_coeffs: Vec<f64>,
    nb_var_vals: Vec<f64>,
    nb_var_states: Vec<NonBasicVarState>,
    nb_var_is_fixed: Vec<bool>,
    primal_edge_sq_norms: Vec<f64>,

    pub(crate) cur_obj_val: f64,

    // Scratch buffers, recomputed on each pivot. Because they are scratch state, methods
    // that read them (`pivot`) must be able to tell *what* they currently hold: the
    // `*_of` fields track the provenance of each buffer and are asserted by the consumers
    // (see [`Solver::calc_col_coeffs`] and [`Solver::calc_row_coeffs`], which set them).
    col_coeffs: SparseVec,
    /// The index in `nb_var_*` arrays of the var whose coefficients `col_coeffs` holds.
    col_coeffs_of: Option<usize>,
    sq_norms_update_helper: Vec<f64>,
    inv_basis_row_coeffs: SparseVec,
    row_coeffs: ScatteredVec,
    /// The constraint row whose coefficients `row_coeffs` and `inv_basis_row_coeffs` hold.
    row_coeffs_of: Option<usize>,

    /// Scratch space for the bound flipping ratio test: the original columns of the flipped
    /// variables, weighted by their change of value. See
    /// [`Solver::choose_entering_col_dual`].
    flipped_cols_sum: ScatteredVec,

    /// Statistics of the solver
    stats: Stats,
}

#[derive(Clone, Debug)]
pub struct Stats {
    /// Total number of pivots [`Solver::pivot`] done since the solver was created.
    pub num_pivots: usize,
    /// Number of entries processed by the triangular solves with the LU factors since the solver was created
    /// (see [`Self::work`]).
    pub lu_work: u64,
    /// Number of entries of the column and the row that each pivot updated, and of basic variables scanned for a
    /// leaving variable by the dual simplex, since the solver was created (see [`Self::work`]).
    pub pivot_work: u64,
}

impl Stats {
    /// The default statistics given to the solver when creating it.
    ///
    /// We need this const to be able to hand-out statistics even if no solver was created.
    pub(crate) const DEFAULT: Stats = Stats {
        num_pivots: 0,
        lu_work: 0,
        pivot_work: 0,
    };

    /// Total work done since the solver was created, as a deterministic measure of its running time:
    /// the sum of [`Self::lu_work`] and [`Self::pivot_work`].
    ///
    /// The rest of the work (the eta file, the factorizations, the computations of rows and the ratio tests) mostly
    /// grows with these counts. The measure was chosen on feasibility checks (dual simplex).
    pub fn work(&self) -> u64 {
        self.lu_work + self.pivot_work
    }
}

impl Default for Stats {
    fn default() -> Self {
        Stats::DEFAULT
    }
}

#[derive(Clone, Debug)]
enum VarState {
    Basic(usize),
    NonBasic(usize),
}

#[derive(Clone, Debug)]
struct NonBasicVarState {
    at_min: bool,
    at_max: bool,
}

impl std::fmt::Debug for Solver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Solver")?;
        writeln!(
            f,
            "num_vars: {}, num_constraints: {}, is_primal_feasible: {}, is_dual_feasible: {}",
            self.num_vars,
            self.num_constraints(),
            self.is_primal_feasible,
            self.is_dual_feasible,
        )?;
        write!(f, "orig_obj_coeffs:\n{:?}\n", self.orig_obj_coeffs)?;
        write!(f, "orig_var_mins:\n{:?}\n", self.orig_var_mins)?;
        write!(f, "orig_var_maxs:\n{:?}\n", self.orig_var_maxs)?;
        writeln!(f, "orig_constraints:")?;
        for row in self.orig_constraints.outer_iterator() {
            writeln!(f, "{:?}", to_dense(&row))?;
        }
        write!(f, "orig_rhs:\n{:?}\n", self.orig_rhs)?;
        write!(f, "basic_vars:\n{:?}\n", self.basic_vars)?;
        write!(f, "basic_var_vals:\n{:?}\n", self.basic_var_vals)?;
        write!(f, "dual_edge_sq_norms:\n{:?}\n", self.dual_edge_sq_norms)?;
        write!(f, "nb_vars:\n{:?}\n", self.nb_vars)?;
        write!(f, "nb_var_vals:\n{:?}\n", self.nb_var_vals)?;
        write!(f, "nb_var_obj_coeffs:\n{:?}\n", self.nb_var_obj_coeffs)?;
        write!(f, "primal_edge_sq_norms:\n{:?}\n", self.primal_edge_sq_norms)?;
        writeln!(f, "cur_obj_val: {:?}", self.cur_obj_val)?;
        Ok(())
    }
}

impl Solver {
    /// Creates a solver with the default options (see [`Self::try_new`]).
    #[cfg(test)]
    pub(crate) fn try_new_default(
        obj_coeffs: &[f64],
        var_mins: &[f64],
        var_maxs: &[f64],
        constraints: &[(CsVec, ComparisonOp, f64)],
    ) -> Result<Self, InfeasibilityReason> {
        Self::try_new(obj_coeffs, var_mins, var_maxs, constraints, SimplexOptions::default())
    }

    pub(crate) fn try_new(
        obj_coeffs: &[f64],
        var_mins: &[f64],
        var_maxs: &[f64],
        constraints: &[(CsVec, ComparisonOp, f64)],
        options: SimplexOptions,
    ) -> Result<Self, InfeasibilityReason> {
        let enable_steepest_edge = true; // TODO: make user-settable.

        let num_vars = obj_coeffs.len();

        assert_eq!(num_vars, var_mins.len());
        assert_eq!(num_vars, var_maxs.len());
        let mut orig_var_mins = var_mins.to_vec();
        let mut orig_var_maxs = var_maxs.to_vec();

        let mut var_states = vec![];

        let mut nb_vars = vec![];
        let mut nb_var_vals = vec![];
        let mut nb_var_states = vec![];

        let mut obj_val = 0.0;

        let mut is_dual_feasible = true;

        for v in 0..num_vars {
            // choose initial variable values

            let min = orig_var_mins[v];
            let max = orig_var_maxs[v];
            if min > max {
                return Err(InfeasibilityReason::IncompatibleBounds(Variable(v)));
            }

            // initially all user-created variables are non-basic
            var_states.push(VarState::NonBasic(nb_vars.len()));
            nb_vars.push(v);

            // Try to choose values to achieve dual feasibility.
            let init_val = if min == max {
                // Fixed variable, the obj. coeff doesn't matter.
                min
            } else if min.is_infinite() && max.is_infinite() {
                // Free variable, if we are lucky and obj. coeff is zero, then dual-feasible.
                if obj_coeffs[v] != 0.0 {
                    is_dual_feasible = false;
                }
                0.0
            } else if obj_coeffs[v] > 0.0 {
                // We need a finite value and prefer min for dual feasibility.
                if min.is_finite() {
                    min
                } else {
                    is_dual_feasible = false;
                    max
                }
            } else if obj_coeffs[v] < 0.0 {
                // We need a finite value and prefer max for dual feasibility.
                if max.is_finite() {
                    max
                } else {
                    is_dual_feasible = false;
                    min
                }
            } else if min.is_finite() {
                // Obj. coeff is zero, just take any finite value,
                // dual feasibility will be satisfied.
                min
            } else {
                max
            };

            nb_var_vals.push(init_val);
            obj_val += init_val * obj_coeffs[v];

            nb_var_states.push(NonBasicVarState {
                at_min: init_val == min,
                at_max: init_val == max,
            });
        }

        let mut constraint_coeffs = vec![];
        let mut orig_rhs = vec![];

        // Initially, all slack vars are basic.
        let mut basic_vars = vec![];
        let mut basic_var_vals = vec![];
        let mut basic_var_mins = vec![];
        let mut basic_var_maxs = vec![];

        for (coeffs, cmp_op, rhs) in constraints {
            let rhs = *rhs;

            // NOTE: a possible optimization would be to treat specially constraints with no variables by:
            // 1) ignoring tautological ones
            // 2) returning an error on the seconds
            //
            // We do not do this
            // 1) means skipping rows, which might have implications on the certificate (that identifies constraints by their row number)
            // 2) requires computing a certificate for explanation and handling it in constructors of the solver, complicating things for little gain.

            constraint_coeffs.push(coeffs.clone());
            orig_rhs.push(rhs);

            let (slack_var_min, slack_var_max) = match cmp_op {
                ComparisonOp::Le => (0.0, f64::INFINITY),
                ComparisonOp::Ge => (f64::NEG_INFINITY, 0.0),
                ComparisonOp::Eq => (0.0, 0.0),
            };

            orig_var_mins.push(slack_var_min);
            orig_var_maxs.push(slack_var_max);

            basic_var_mins.push(slack_var_min);
            basic_var_maxs.push(slack_var_max);

            let cur_slack_var = var_states.len();
            var_states.push(VarState::Basic(basic_vars.len()));
            basic_vars.push(cur_slack_var);

            let mut lhs_val = 0.0;
            for (var, &coeff) in coeffs.iter() {
                lhs_val += coeff * nb_var_vals[var];
            }
            basic_var_vals.push(rhs - lhs_val);
        }

        // "Crash basis" (building the initial basis with a heuristic instead of keeping the basis of all slacks),
        // with `options.crash_basis`:
        //
        // In each row, a zero-cost variable that appears in no other row is made basic instead of the row's slack,
        // whenever the slack can then sit at one of its bounds. The variable takes the value that the slack compensated,
        // so a row is infeasible only if this variable ends up outside its bounds.
        // E.g. for a row `sum - s = 0` reifying a sum, `s` starts basic and equal to `sum` (not at a bound, with a violated row).
        //
        // The rows whose slack was swapped this way, each with the coefficient of the variable made basic instead,
        // have their dual steepest edge norm set to `1 / coeff^2` rather than 1 (see `dual_edge_sq_norms` below).
        let mut crashed_rows = vec![];
        if options.crash_basis {
            let mut col_counts = vec![0u32; num_vars];
            for (coeffs, _, _) in constraints {
                for (var, _) in coeffs.iter() {
                    col_counts[var] += 1;
                }
            }
            for (r, (coeffs, _, _)) in constraints.iter().enumerate() {
                let slack_val = basic_var_vals[r];
                let (slack_min, slack_max) = (basic_var_mins[r], basic_var_maxs[r]);
                let slack_new_val = if slack_val < slack_min - EPS {
                    slack_min
                } else if slack_val > slack_max + EPS {
                    slack_max
                } else if slack_val == slack_min || slack_val == slack_max {
                    slack_val
                } else {
                    continue;
                };
                let Some((var, &coeff)) = coeffs.iter().find(|&(v, _)| col_counts[v] == 1 && obj_coeffs[v] == 0.0)
                else {
                    continue;
                };
                let VarState::NonBasic(col) = var_states[var] else {
                    unreachable!("a variable of a single row is only made basic for this row")
                };
                let slack_var = num_vars + r;
                var_states[var] = VarState::Basic(r);
                basic_vars[r] = var;
                basic_var_vals[r] = nb_var_vals[col] + (slack_val - slack_new_val) / coeff;
                basic_var_mins[r] = orig_var_mins[var];
                basic_var_maxs[r] = orig_var_maxs[var];
                var_states[slack_var] = VarState::NonBasic(col);
                nb_vars[col] = slack_var;
                nb_var_vals[col] = slack_new_val;
                nb_var_states[col] = NonBasicVarState {
                    at_min: slack_new_val == slack_min,
                    at_max: slack_new_val == slack_max,
                };
                crashed_rows.push((r, coeff));
            }
        }

        let num_constraints = constraint_coeffs.len();
        let num_total_vars = num_vars + num_constraints;

        let mut orig_obj_coeffs = obj_coeffs.to_vec();
        orig_obj_coeffs.resize(num_total_vars, 0.0);

        let mut orig_constraints = CsMat::empty(CompressedStorage::CSR, num_total_vars);
        for (cur_slack_var, coeffs) in constraint_coeffs.into_iter().enumerate() {
            let mut coeffs = into_resized(coeffs, num_total_vars);
            coeffs.append(num_vars + cur_slack_var, 1.0);
            orig_constraints = orig_constraints.append_outer_csvec(coeffs.view());
        }
        let orig_constraints_csc = orig_constraints.to_csc();

        let is_primal_feasible = basic_var_vals
            .iter()
            .zip(&basic_var_mins)
            .zip(&basic_var_maxs)
            .all(|((&val, &min), &max)| val >= min && val <= max);

        let need_artificial_obj = !is_primal_feasible && !is_dual_feasible;

        let enable_dual_steepest_edge = enable_steepest_edge;
        let dual_edge_sq_norms = if enable_dual_steepest_edge {
            // the row of the basis inverse is a unit vector, scaled by the inverse of the coefficient of a crashed variable
            let mut sq_norms = vec![1.0; basic_vars.len()];
            for &(r, coeff) in &crashed_rows {
                sq_norms[r] = 1.0 / (coeff * coeff);
            }
            sq_norms
        } else {
            vec![]
        };

        // If is dual feasible at start, we don't need lengthy primal phase2.
        // Thus we can skip expensive calculations for primal sq. norms.
        let enable_primal_steepest_edge = enable_steepest_edge && !is_dual_feasible;
        let sq_norms_update_helper = if enable_primal_steepest_edge {
            vec![0.0; num_total_vars - num_constraints]
        } else {
            vec![]
        };

        let mut nb_var_obj_coeffs = vec![];
        let mut primal_edge_sq_norms = vec![];
        for (&var, state) in nb_vars.iter().zip(&nb_var_states) {
            let col = orig_constraints_csc.outer_view(var).unwrap();

            if need_artificial_obj {
                let coeff = if state.at_min && !state.at_max {
                    1.0
                } else if state.at_max && !state.at_min {
                    -1.0
                } else {
                    0.0
                };
                nb_var_obj_coeffs.push(coeff);
            } else {
                nb_var_obj_coeffs.push(orig_obj_coeffs[var]);
            }

            if enable_primal_steepest_edge {
                primal_edge_sq_norms.push(col.squared_l2_norm() + 1.0);
            }
        }

        let cur_obj_val = if need_artificial_obj { 0.0 } else { obj_val };

        let mut scratch = ScratchSpace::with_capacity(num_constraints);
        let lu_factors = lu_factorize(
            basic_vars.len(),
            |c| {
                orig_constraints_csc
                    .outer_view(basic_vars[c])
                    .unwrap()
                    .into_raw_storage()
            },
            0.1,
            &mut scratch,
        )
        .unwrap();
        let lu_factors_transp = lu_factors.transpose();

        let nb_var_is_fixed = vec![false; nb_vars.len()];

        let res = Self {
            num_vars,
            orig_obj_coeffs,
            orig_var_mins,
            orig_var_maxs,
            orig_constraints,
            orig_constraints_csc,
            orig_rhs,
            enable_primal_steepest_edge,
            enable_dual_steepest_edge,
            is_primal_feasible,
            is_dual_feasible,
            // The artificial objective (if any) is not the exact reduced costs of the
            // original objective.
            obj_coeffs_inexact: need_artificial_obj,
            obj_coeffs_perturbed: false,
            stalled_pivots: 0,
            perturb_round: 0,
            adaptive_perturbations_after: options.adaptive_perturbations_after,
            perturbation_scale: 1.0,
            check_pivots: 0,
            adapt_window_degenerate: 0,
            nb_index: (var_states.iter())
                .map(|state| match state {
                    VarState::Basic(_) => u32::MAX,
                    VarState::NonBasic(idx) => *idx as u32,
                })
                .collect(),
            var_states,
            basis_solver: BasisSolver {
                lu_factors,
                lu_factors_transp,
                scratch,
                eta_matrices: EtaMatrices::new(num_constraints),
                rhs: ScatteredVec::empty(num_constraints),
            },
            pending: None,
            basic_vars,
            basic_var_vals,
            basic_var_mins,
            basic_var_maxs,
            dual_edge_sq_norms,
            nb_vars,
            nb_var_obj_coeffs,
            nb_var_vals,
            nb_var_states,
            nb_var_is_fixed,
            primal_edge_sq_norms,
            cur_obj_val,
            col_coeffs: SparseVec::new(),
            col_coeffs_of: None,
            sq_norms_update_helper,
            inv_basis_row_coeffs: SparseVec::new(),
            row_coeffs: ScatteredVec::empty(num_total_vars - num_constraints),
            row_coeffs_of: None,
            flipped_cols_sum: ScatteredVec::empty(num_constraints),
            stats: Default::default(),
        };

        log::debug!(
            "initialized solver: vars: {}, constraints: {}, primal feasible: {}, dual feasible: {}, nnz: {}",
            res.num_vars,
            res.orig_constraints.rows(),
            res.is_primal_feasible,
            res.is_dual_feasible,
            res.orig_constraints.nnz(),
        );

        Ok(res)
    }

    pub(crate) fn get_value(&self, var: usize) -> &f64 {
        match self.var_states[var] {
            VarState::Basic(idx) => &self.basic_var_vals[idx],
            VarState::NonBasic(idx) => &self.nb_var_vals[idx],
        }
    }

    /// Set a new upper bound for a var, optimality an feasability aren't restored automatically:
    /// A call to solve_feasibility or initial_solve is necessary
    ///
    /// # Errors
    ///
    /// Will return an error if the new bound is trivially infeasible (ub < lb)
    pub(crate) fn set_ub_var(&mut self, var: usize, val: f64) -> Result<f64, InfeasibilityReason> {
        if val < self.orig_var_mins[var] {
            return Err(InfeasibilityReason::IncompatibleBounds(Variable(var)));
        }

        let old_val = self.orig_var_maxs[var];
        self.orig_var_maxs[var] = val;

        match self.var_states[var] {
            VarState::Basic(row) => {
                self.basic_var_maxs[row] = val;
                if self.basic_var_vals[row] > val {
                    // restricts the previous bound, so the LP might become infeasible
                    self.is_primal_feasible = false;
                } else if self.basic_var_vals[row] < val {
                    // relaxes the previous bound, so the LP remains feasible but might not be optimal anymore
                    // (if it previously was)
                    self.is_dual_feasible = false;
                }
            }
            VarState::NonBasic(col) => {
                let cur_val = self.nb_var_vals[col];
                if cur_val > val {
                    // The variable currently sits above its new upper bound: clamp it
                    // down to `val` and propagate the change to the basic variables,
                    // exactly like `fix_var` does when moving a non-basic variable.
                    self.calc_col_coeffs(col);
                    let diff = val - cur_val;
                    for (r, coeff) in self.col_coeffs.iter() {
                        self.basic_var_vals[r] -= diff * coeff;
                    }
                    self.cur_obj_val += diff * self.nb_var_obj_coeffs[col];
                    self.nb_var_vals[col] = val;
                    // Moving it can push some basic variables out of their own bounds;
                    // let restore_feasibility() sort that out.
                    self.is_primal_feasible = false;
                } else if cur_val < val {
                    self.is_dual_feasible = false;
                }
                self.nb_var_states[col].at_max = self.nb_var_vals[col] == val;
            }
        }

        Ok(old_val)
    }

    pub(crate) fn set_bound(&mut self, var: Variable, bound: Bound, val: f64) -> Result<f64, InfeasibilityReason> {
        match bound {
            Bound::Lower => self.set_lb_var(var.idx(), val),
            Bound::Upper => self.set_ub_var(var.idx(), val),
        }
    }

    /// Set a new lower bound for a var, optimality an feasability aren't restored automatically:
    /// A call to solve_feasibility or initial_solve is necessary
    ///
    /// # Errors
    ///
    /// Will return an error if the new bound is trivially infeasible (lb > ub)
    pub(crate) fn set_lb_var(&mut self, var: usize, val: f64) -> Result<f64, InfeasibilityReason> {
        if val > self.orig_var_maxs[var] {
            return Err(InfeasibilityReason::IncompatibleBounds(Variable(var)));
        }

        let old_val = self.orig_var_mins[var];
        self.orig_var_mins[var] = val;

        match self.var_states[var] {
            VarState::Basic(row) => {
                self.basic_var_mins[row] = val;
                if self.basic_var_vals[row] < val {
                    // restricts the previous bound, so the LP might become infeasible
                    self.is_primal_feasible = false;
                } else {
                    // relaxes the previous bound so the LP might become non-optimal
                    self.is_dual_feasible = false;
                }
            }
            VarState::NonBasic(col) => {
                let cur_val = self.nb_var_vals[col];
                if cur_val < val {
                    // The variable currently sits below its new lower bound: clamp it
                    // up to `val` and propagate the change to the basic variables,
                    // exactly like `fix_var` does when moving a non-basic variable.
                    self.calc_col_coeffs(col);
                    let diff = val - cur_val;
                    for (r, coeff) in self.col_coeffs.iter() {
                        self.basic_var_vals[r] -= diff * coeff;
                    }
                    self.cur_obj_val += diff * self.nb_var_obj_coeffs[col];
                    self.nb_var_vals[col] = val;
                    // Moving it can push some basic variables out of their own bounds;
                    // let restore_feasibility() sort that out.
                    self.is_primal_feasible = false;
                } else {
                    self.is_dual_feasible = false;
                }
                self.nb_var_states[col].at_min = self.nb_var_vals[col] == val;
            }
        }

        Ok(old_val)
    }

    pub(crate) fn num_constraints(&self) -> usize {
        self.orig_constraints.rows()
    }

    pub(crate) fn num_total_vars(&self) -> usize {
        self.num_vars + self.num_constraints()
    }

    pub(crate) fn solve_feasibility(&mut self, deadline: Deadline) -> Result<(), Error> {
        self.process_pending_basis_updates()?;

        if !self.is_primal_feasible {
            self.restore_feasibility(deadline)?;
        }

        Ok(())
    }

    /// Solves the problem to optimality and verifies the result.
    ///
    /// On success, returns the dual multipliers of the optimal basis — an optimality
    /// certificate — with the certified solution readable from the solver.
    ///
    /// The result is verified before being reported (see [`crate::validation`]): the
    /// solution and the certificate are checked against the problem, and a result that
    /// does not check out is reported as a numerical failure ([`Error::Unstable`]) instead
    /// of a wrong answer.
    pub(crate) fn initial_solve(&mut self, deadline: Deadline) -> Result<Vec<f64>, Error> {
        self.process_pending_basis_updates()?;

        self.optimize(deadline)?;

        if !validation::solution_is_valid(self) {
            log::warn!("solver produced a solution that violates the model");
            return Err(Error::Unstable);
        }

        let duals = self.dual_multipliers();
        if !validation::optimality_certificate_is_valid(self, &duals, self.cur_obj_val) {
            log::warn!("solver produced an optimality certificate that failed validation");
            return Err(Error::Unstable);
        }

        // Disable updates of primal sq. norms, because lengthy primal simplex runs
        // are unlikely after the initial solve.
        self.enable_primal_steepest_edge = false;

        Ok(duals)
    }

    /// Optimizes the current basis to optimality of the *original* objective with the
    /// primal simplex.
    ///
    /// This method is valid regardless of the state it is called in; it restores its own
    /// preconditions first:
    /// - if the basis is not primal feasible, [`Self::restore_feasibility`] fixes it
    ///   with the dual simplex;
    /// - if the reduced costs are not the exact ones (artificial objective, perturbations
    ///   or shifts, see [`Self::obj_coeffs_inexact`]), [`Self::recalc_obj_coeffs`]
    ///   recomputes them from the original objective.
    fn optimize(&mut self, deadline: Deadline) -> Result<(), Error> {
        debug_assert!(self.pending.is_none());

        if !self.is_primal_feasible {
            self.restore_feasibility(deadline)?;
        }

        if self.obj_coeffs_inexact {
            self.recalc_obj_coeffs()?;
        }

        for iter in 0.. {
            if self.time_elapsed(deadline) {
                return Err(Error::Timeout);
            }

            // (the scan of all variables only serves the log)
            if iter % 1000 == 0 && log::log_enabled!(log::Level::Debug) {
                let (num_vars, infeasibility) = self.calc_dual_infeasibility();
                log::debug!(
                    "optimize iter {}: obj.: {}, non-optimal coeffs: {} ({})",
                    iter,
                    self.cur_obj_val,
                    num_vars,
                    infeasibility,
                );
            }

            if let Some(pivot_info) = self.choose_pivot()? {
                self.pivot(&pivot_info)?;
            } else {
                log::debug!("found optimum in {} iterations, obj.: {}", iter + 1, self.cur_obj_val,);
                break;
            }
        }

        self.is_dual_feasible = true;
        Ok(())
    }

    /// Restores primal feasibility of the basic variables with the dual simplex.
    ///
    /// Anti-cycling and anti-stalling measures (see the respective docs for details):
    /// 1. [`Self::perturb_obj_coeffs`], applied before the first dual ratio test — with
    ///    many zero reduced costs (always the case in feasibility-only mode, where the
    ///    objective is ignored), every dual step would be zero and the dual simplex would
    ///    have no progress measure at all;
    /// 2. the bound flipping ratio test in [`Self::choose_entering_col_dual`];
    /// 3. stall detection below, which refreshes the perturbations if pivots stop
    ///    improving the objective.
    fn restore_feasibility(&mut self, deadline: Deadline) -> Result<(), Error> {
        let res = self.restore_feasibility_pivots(deadline);
        // The check ends, unless it is out of time and goes on at the next call: the adaptive perturbations count
        // its pivots from 0 again (their size is kept).
        if !matches!(res, Err(Error::Timeout)) {
            self.check_pivots = 0;
            self.adapt_window_degenerate = 0;
        }
        res
    }

    /// The dual simplex pivots of [`Self::restore_feasibility`].
    fn restore_feasibility_pivots(&mut self, deadline: Deadline) -> Result<(), Error> {
        debug_assert!(self.pending.is_none());
        let obj_str = if self.is_dual_feasible {
            "obj."
        } else {
            "artificial obj."
        };

        // Stall detection state. Each dual pivot improves the objective by
        // (dual step) x (infeasibility of the leaving variable), which is strictly
        // positive unless the pivot is degenerate. A long-enough sequence of degenerate
        // pivots means the solver is not making progress — the classic setup for
        // cycling among a fixed set of bases. Refreshing the perturbations with a new
        // pattern changes all pivot choices and breaks such cycles.
        //
        // The improvement test needs a tolerance: improvements below it are counted as
        // zero. This can only err towards an extra refresh of the perturbations, which
        // is always safe (see [`Self::perturb_obj_coeff`]).
        let mut last_obj_val = self.cur_obj_val;

        for iter in 0.. {
            if self.time_elapsed(deadline) {
                return Err(Error::Timeout);
            }

            // (the scan of all basic variables only serves the log)
            if iter % 1000 == 0 && log::log_enabled!(log::Level::Debug) {
                let (num_vars, infeasibility) = self.calc_primal_infeasibility();
                log::debug!(
                    "restore feasibility iter {}: {}: {}, infeas. vars: {} ({})",
                    iter,
                    obj_str,
                    self.cur_obj_val,
                    num_vars,
                    infeasibility,
                );
            }

            if let Some((row, leaving_new_val)) = self.choose_pivot_row_dual() {
                // The dual ratio test is about to run: make sure tie-breaking
                // perturbations are in place (no-op if already perturbed).
                if !self.obj_coeffs_perturbed {
                    self.perturb_obj_coeffs(self.perturb_round);
                }
                let pivot_info = self.choose_entering_col_dual(row, leaving_new_val)?;
                self.calc_col_coeffs(pivot_info.col);
                self.pivot(&pivot_info)?;

                let improved = self.cur_obj_val > last_obj_val + EPS * (1.0 + last_obj_val.abs());
                self.adapt_perturbations(!improved);
                if improved {
                    self.stalled_pivots = 0;
                } else {
                    self.stalled_pivots += 1;
                    if self.stalled_pivots >= STALL_PIVOT_LIMIT {
                        self.stalled_pivots = 0;
                        self.perturb_round += 1;
                        self.perturb_obj_coeffs(self.perturb_round);
                    }
                }
                last_obj_val = self.cur_obj_val;
            } else {
                log::debug!(
                    "restored feasibility in {} iterations, {}: {}",
                    iter + 1,
                    obj_str,
                    self.cur_obj_val,
                );
                break;
            }
        }

        self.is_primal_feasible = true;
        Ok(())
    }

    /// Counts a dual pivot of the current check for the adaptive perturbations, if they are on (see
    /// [`SimplexOptions::adaptive_perturbations_after`]). Past the first pivots of the check, after each window of
    /// [`ADAPT_WINDOW`] pivots of which [`ADAPT_MIN_DEGENERATE`] or more were degenerate, the perturbations grow by a
    /// factor [`ADAPT_GROWTH`] (until [`ADAPT_MAX_SCALE`] times their base size): a new, larger round is added on top
    /// of the current one.
    fn adapt_perturbations(&mut self, degenerate: bool) {
        let Some(after) = self.adaptive_perturbations_after else {
            return;
        };
        self.check_pivots += 1;
        if self.check_pivots <= after {
            return;
        }
        self.adapt_window_degenerate += degenerate as u32;
        if (self.check_pivots - after).is_multiple_of(ADAPT_WINDOW) {
            if self.adapt_window_degenerate >= ADAPT_MIN_DEGENERATE && self.perturbation_scale < ADAPT_MAX_SCALE {
                self.perturbation_scale *= ADAPT_GROWTH;
                self.perturb_round += 1;
                self.perturb_obj_coeffs(self.perturb_round);
            }
            self.adapt_window_degenerate = 0;
        }
    }

    /// Statistics of the solver.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    fn time_elapsed(&self, deadline: Deadline) -> bool {
        match deadline {
            Deadline::NumPivots(max_pivots) => self.stats().num_pivots >= max_pivots,
            Deadline::Work(max_work) => self.stats().work() >= max_work,
            Deadline::Date(deadline) => Instant::now() >= deadline,
            Deadline::None => false,
        }
    }

    /// Restores the validity of the basis solver after structural model additions
    /// (see [`Self::pending`]).
    ///
    /// A single refactorization is performed regardless of the number of variables and
    /// constraints added since the last call, then the steepest edge norms are updated for
    /// each of the rows added in the meantime.
    fn process_pending_basis_updates(&mut self) -> Result<(), NumericalErrors> {
        let Some(first_new_row) = self.pending.take() else {
            return Ok(());
        };

        self.basis_solver.reset(&self.orig_constraints_csc, &self.basic_vars)?;

        // The scratch buffers were computed against the old basis: mark them invalid.
        // (Structural additions also shift variable indices, so their contents cannot be
        // trusted either.)
        self.col_coeffs_of = None;
        self.row_coeffs_of = None;

        if self.enable_primal_steepest_edge || self.enable_dual_steepest_edge {
            for r in first_new_row..self.num_constraints() {
                // Existing tableau rows didn't change, so we only need to compute the new ones
                // and add their contribution to the sq. norms.
                self.calc_row_coeffs(r);

                if self.enable_primal_steepest_edge {
                    for (c, &coeff) in self.row_coeffs.iter() {
                        self.primal_edge_sq_norms[c] += coeff * coeff;
                    }
                }

                if self.enable_dual_steepest_edge {
                    self.dual_edge_sq_norms.push(self.inv_basis_row_coeffs.sq_norm());
                }
            }
        }

        Ok(())
    }

    /// Add a new variable to the solver. This is typically used together with `add_constraint`
    /// to add them on the fly to an already-solved problem.
    ///
    /// The variable starts non-basic, at one of its bounds (or at 0 if both are infinite).
    /// The basis solver is not updated: see [`Self::pending`].
    ///
    /// # Panics
    ///
    /// Panics if the given bounds are inconsistent (`min > max`).
    pub(crate) fn add_variable(&mut self, obj_coeff: f64, min: f64, max: f64) -> Variable {
        assert!(min <= max && !max.is_nan() && !min.is_nan() && !obj_coeff.is_nan());

        let new_var_idx = self.num_vars;
        self.num_vars += 1;

        self.orig_obj_coeffs.insert(new_var_idx, obj_coeff);
        self.orig_var_mins.insert(new_var_idx, min);
        self.orig_var_maxs.insert(new_var_idx, max);

        // Slack variables have a bigger index than num_vars, therefore, we need to shift their index
        for v in &mut self.basic_vars {
            if *v >= new_var_idx {
                *v += 1;
            }
        }
        for v in &mut self.nb_vars {
            if *v >= new_var_idx {
                *v += 1;
            }
        }

        // We add our new var as non basic as it doesn't appear in any constraint, therefore it needs to be equal to one of its bound
        // (or 0.0 if they are not finite)
        let init_val = if min.is_finite() {
            min
        } else if max.is_finite() {
            max
        } else {
            0.0
        };

        self.cur_obj_val += init_val * obj_coeff;

        let nb_idx = self.nb_vars.len();
        self.var_states.insert(new_var_idx, VarState::NonBasic(nb_idx));
        self.nb_index.insert(new_var_idx, nb_idx as u32);

        self.nb_vars.push(new_var_idx);
        self.nb_var_vals.push(init_val);
        self.nb_var_obj_coeffs.push(obj_coeff);
        self.nb_var_is_fixed.push(false);
        self.nb_var_states.push(NonBasicVarState {
            at_min: init_val == min,
            at_max: init_val == max,
        });

        let new_total_vars = self.num_total_vars();
        let mut new_orig_constraints = CsMat::empty(CompressedStorage::CSR, new_total_vars);

        // We also need to shift the index of slack variables in the constraints
        for row in self.orig_constraints.outer_iterator() {
            let new_indices: Vec<usize> = row
                .indices()
                .iter()
                .map(|&c| if c >= new_var_idx { c + 1 } else { c })
                .collect();
            let new_data = row.data().to_vec();
            let new_row = CsVec::new(new_total_vars, new_indices, new_data);
            new_orig_constraints = new_orig_constraints.append_outer_csvec(new_row.view());
        }
        self.orig_constraints = new_orig_constraints;
        self.orig_constraints_csc = self.orig_constraints.to_csc();

        // A new variable does not add a constraint row, but the basis solver must still be
        // refreshed before its next use (its variable indices shifted).
        self.pending.get_or_insert(self.num_constraints());

        if self.enable_primal_steepest_edge {
            self.primal_edge_sq_norms.push(1.0);
            self.sq_norms_update_helper.push(0.0);
        }

        self.is_dual_feasible = false;

        Variable(new_var_idx)
    }

    /// Add a linear constraint to the solver, which starts satisfied by the current values of
    /// the variables (its slack is basic at value `rhs - lhs`).
    ///
    /// The basis solver is not updated: see [`Self::pending`].
    pub(crate) fn add_constraint(&mut self, constraint: &Constraint) {
        let (mut coeffs, cmp_op, rhs) = crate::expr::decompose(constraint, self.num_vars);

        let slack_var = self.num_total_vars();
        let (slack_var_min, slack_var_max) = match cmp_op {
            ComparisonOp::Le => (0.0, f64::INFINITY),
            ComparisonOp::Ge => (f64::NEG_INFINITY, 0.0),
            ComparisonOp::Eq => (0.0, 0.0),
        };

        let new_row = self.basic_vars.len();

        self.orig_obj_coeffs.push(0.0);
        self.orig_var_mins.push(slack_var_min);
        self.orig_var_maxs.push(slack_var_max);
        self.var_states.push(VarState::Basic(new_row));
        self.nb_index.push(u32::MAX);
        self.basic_vars.push(slack_var);
        self.basic_var_mins.push(slack_var_min);
        self.basic_var_maxs.push(slack_var_max);

        let mut lhs_val = 0.0;
        for (var, &coeff) in coeffs.iter() {
            let val = match self.var_states[var] {
                VarState::Basic(idx) => self.basic_var_vals[idx],
                VarState::NonBasic(idx) => self.nb_var_vals[idx],
            };
            lhs_val += val * coeff;
        }
        self.basic_var_vals.push(rhs - lhs_val);

        let new_num_total_vars = self.num_total_vars() + 1;
        let mut new_orig_constraints = CsMat::empty(CompressedStorage::CSR, new_num_total_vars);
        for row in self.orig_constraints.outer_iterator() {
            new_orig_constraints = new_orig_constraints.append_outer_csvec(resized_view(&row, new_num_total_vars));
        }
        coeffs = into_resized(coeffs, new_num_total_vars);
        coeffs.append(slack_var, 1.0);
        new_orig_constraints = new_orig_constraints.append_outer_csvec(coeffs.view());

        self.orig_rhs.push(rhs);

        self.orig_constraints = new_orig_constraints;
        self.orig_constraints_csc = self.orig_constraints.to_csc();

        // The basis solver is only refreshed at the next solve: see [`Self::pending`].
        self.pending.get_or_insert(new_row);

        self.is_primal_feasible = false;
    }

    /// Number of infeasible basic vars and sum of their infeasibilities.
    fn calc_primal_infeasibility(&self) -> (usize, f64) {
        let mut num_vars = 0;
        let mut infeasibility = 0.0;
        for ((&val, &min), &max) in self
            .basic_var_vals
            .iter()
            .zip(&self.basic_var_mins)
            .zip(&self.basic_var_maxs)
        {
            if val < min - EPS {
                num_vars += 1;
                infeasibility += min - val;
            } else if val > max + EPS {
                num_vars += 1;
                infeasibility += val - max;
            }
        }
        (num_vars, infeasibility)
    }

    /// Number of infeasible obj. coeffs and sum of their infeasibilities.
    fn calc_dual_infeasibility(&self) -> (usize, f64) {
        let mut num_vars = 0;
        let mut infeasibility = 0.0;
        for (&obj_coeff, var_state) in self.nb_var_obj_coeffs.iter().zip(&self.nb_var_states) {
            if !(var_state.at_min && obj_coeff > -EPS || var_state.at_max && obj_coeff < EPS) {
                num_vars += 1;
                infeasibility += obj_coeff.abs();
            }
        }
        (num_vars, infeasibility)
    }

    /// Computes current coeffs column for a single non-basic variable (writtein to [`Self::col_coeffs`]).
    ///
    /// Also records the provenance of the buffer in [`Self::col_coeffs_of`], which
    /// [`Solver::pivot`] asserts before using it.
    fn calc_col_coeffs(&mut self, c_var: usize) {
        debug_assert!(self.pending.is_none());
        self.col_coeffs_of = Some(c_var);
        let var = self.nb_vars[c_var];
        let orig_col = self.orig_constraints_csc.outer_view(var).unwrap();
        self.basis_solver
            .solve(orig_col.iter(), &mut self.stats.lu_work)
            .to_sparse_vec(&mut self.col_coeffs);
    }

    /// Calculate current coeffs row for a single constraint (permuted according to nb_vars).
    ///
    /// Also records the provenance of the buffers in [`Self::row_coeffs_of`], which
    /// [`Solver::pivot`] asserts before using them.
    fn calc_row_coeffs(&mut self, r_constr: usize) {
        debug_assert!(self.pending.is_none());
        self.row_coeffs_of = Some(r_constr);
        self.basis_solver
            .solve_transp(std::iter::once((r_constr, &1.0)), &mut self.stats.lu_work)
            .to_sparse_vec(&mut self.inv_basis_row_coeffs);

        self.row_coeffs.clear_and_resize(self.nb_vars.len());
        for (r, &coeff) in self.inv_basis_row_coeffs.iter() {
            for (v, &val) in self.orig_constraints.outer_view(r).unwrap().iter() {
                let idx = self.nb_index[v];
                if idx != u32::MAX {
                    *self.row_coeffs.get_mut(idx as usize) += val * coeff;
                }
            }
        }
    }

    fn choose_pivot(&mut self) -> Result<Option<PivotInfo>, Error> {
        let entering_c = {
            let filtered_obj_coeffs = self
                .nb_var_obj_coeffs
                .iter()
                .zip(&self.nb_var_states)
                .enumerate()
                .filter_map(|(col, (&obj_coeff, var_state))| {
                    debug_assert!(!obj_coeff.is_nan());
                    // Choose only among non-basic vars that can be changed with objective decreasing.
                    if obj_coeff.abs() < EPS {
                        // var has a zero reduced cost and no change can improve the objective
                        // Note that this check also considers variables that are not at their bounds which can occur
                        // when updating the bounds of variables
                        None
                    } else if var_state.at_min && obj_coeff > 0.0 {
                        // var should decrease to improve objective but already at minimum
                        None
                    } else if var_state.at_max && obj_coeff < 0.0 {
                        // var should increase to improve objective but already at maximum
                        None
                    } else {
                        Some((col, obj_coeff))
                    }
                });

            let mut best_col = None;
            let mut best_score = f64::NEG_INFINITY;
            if self.enable_primal_steepest_edge {
                for (col, obj_coeff) in filtered_obj_coeffs {
                    let score = obj_coeff * obj_coeff / self.primal_edge_sq_norms[col];
                    if score > best_score {
                        best_col = Some(col);
                        best_score = score;
                    }
                }
            } else {
                for (col, obj_coeff) in filtered_obj_coeffs {
                    let score = obj_coeff.abs();
                    if score > best_score {
                        best_col = Some(col);
                        best_score = score;
                    }
                }
            }

            if let Some(col) = best_col {
                col
            } else {
                return Ok(None);
            }
        };

        let entering_cur_val = self.nb_var_vals[entering_c];
        // If true, entering variable will increase (because the objective function must decrease).
        let entering_diff_sign = self.nb_var_obj_coeffs[entering_c] < 0.0;
        let entering_other_val = if entering_diff_sign {
            self.orig_var_maxs[self.nb_vars[entering_c]]
        } else {
            self.orig_var_mins[self.nb_vars[entering_c]]
        };

        self.calc_col_coeffs(entering_c);

        let get_leaving_var_step = |r: usize, coeff: f64| -> f64 {
            let val = self.basic_var_vals[r];
            // leaving_diff = -entering_diff * coeff. From this we can determine
            // in which direction this basic var will change and select appropriate bound.
            if (entering_diff_sign && coeff < 0.0) || (!entering_diff_sign && coeff > 0.0) {
                let max = self.basic_var_maxs[r];
                if val < max { max - val } else { 0.0 }
            } else {
                let min = self.basic_var_mins[r];
                if val > min { val - min } else { 0.0 }
            }
        };

        // Harris rule. See e.g.
        // Gill, P. E., Murray, W., Saunders, M. A., & Wright, M. H. (1989).
        // A practical anti-cycling procedure for linearly constrained optimization.
        // Mathematical Programming, 45(1-3), 437-474.
        //
        // https://link.springer.com/content/pdf/10.1007/BF01589114.pdf

        // First, we determine the max change in entering variable so that basic variables
        // remain feasible using relaxed bounds.
        let mut max_step = (entering_other_val - entering_cur_val).abs();
        for (r, &coeff) in self.col_coeffs.iter() {
            let coeff_abs = coeff.abs();
            if coeff_abs < EPS {
                continue;
            }

            // By which amount can we change the entering variable so that the limit on this
            // basic var is not violated. The var with the minimum such amount becomes leaving.
            let cur_step = (get_leaving_var_step(r, coeff) + EPS) / coeff_abs;
            if cur_step < max_step {
                max_step = cur_step;
            }
        }
        debug_assert!(entering_cur_val.is_finite());
        if max_step.is_infinite() {
            return Err(Error::Unbounded);
        }
        debug_assert!(max_step.is_finite()); // not infinite nor NaN

        // Second, we choose among variables with steps less than max_step a variable with the biggest
        // abs. coefficient as the leaving variable. This means that we get numerically more stable
        // basis at the price of slight infeasibility of some basic variables.
        let mut leaving_r = None;
        let mut leaving_new_val = 0.0;
        let mut pivot_coeff_abs = f64::NEG_INFINITY;
        let mut pivot_coeff = 0.0;
        for (r, &coeff) in self.col_coeffs.iter() {
            let coeff_abs = coeff.abs();
            if coeff_abs < EPS {
                continue;
            }

            let cur_step = get_leaving_var_step(r, coeff) / coeff_abs;
            if cur_step <= max_step && coeff_abs > pivot_coeff_abs {
                // cur step cannot be infinite because we would otherwise need max_step infinite and this is caught earlier
                debug_assert!(cur_step.is_finite());
                leaving_r = Some(r);
                leaving_new_val = if (entering_diff_sign && coeff < 0.0) || (!entering_diff_sign && coeff > 0.0) {
                    self.basic_var_maxs[r]
                } else {
                    self.basic_var_mins[r]
                };
                pivot_coeff = coeff;
                pivot_coeff_abs = coeff_abs;
            }
        }

        if let Some(row) = leaving_r {
            // we have a leaving row to perform the pivot. The leaving row is the origin of the
            // blocking value for the step size
            self.calc_row_coeffs(row);

            let entering_diff = (self.basic_var_vals[row] - leaving_new_val) / pivot_coeff;
            let entering_new_val = entering_cur_val + entering_diff;

            Ok(Some(PivotInfo {
                col: entering_c,
                entering_new_val,
                entering_diff,
                elem: Some(PivotElem {
                    row,
                    coeff: pivot_coeff,
                    leaving_new_val,
                }),
            }))
        } else {
            // we have no blocking row, hence we will do a bound-flip, placing the entering val
            // at its bound that maximizes the objective

            // `entering_other_val` will be the new value. If it was infinite, this would imply that the LP
            // is unbounded. However this cannot occur because we have an early termination test based on max_step being infinite.
            debug_assert!(entering_other_val.is_finite());

            Ok(Some(PivotInfo {
                col: entering_c,
                entering_new_val: entering_other_val,
                entering_diff: entering_other_val - entering_cur_val,
                elem: None,
            }))
        }
    }

    fn choose_pivot_row_dual(&mut self) -> Option<(usize, f64)> {
        self.stats.pivot_work += self.basic_var_vals.len() as u64;
        let infeasibilities = self
            .basic_var_vals
            .iter()
            .zip(&self.basic_var_mins)
            .zip(&self.basic_var_maxs)
            .enumerate()
            .filter_map(|(r, ((&val, &min), &max))| {
                if val < min - EPS {
                    Some((r, min - val))
                } else if val > max + EPS {
                    Some((r, val - max))
                } else {
                    None
                }
            });

        let mut leaving_r = None;
        let mut max_score = f64::NEG_INFINITY;
        if self.enable_dual_steepest_edge {
            for (r, infeasibility) in infeasibilities {
                let sq_norm = self.dual_edge_sq_norms[r];
                let score = infeasibility * infeasibility / sq_norm;
                if score > max_score {
                    leaving_r = Some(r);
                    max_score = score;
                }
            }
        } else {
            for (r, infeasibility) in infeasibilities {
                if infeasibility > max_score {
                    leaving_r = Some(r);
                    max_score = infeasibility;
                }
            }
        }

        leaving_r.map(|r| {
            let val = self.basic_var_vals[r];
            let min = self.basic_var_mins[r];
            let max = self.basic_var_maxs[r];

            // If we choose this var as leaving, its new val will be at the boundary
            // which is violated.
            // Why is that? We must maintain primal optimality (a.k.a. dual feasibility) for
            // the leaving variable, thus new_obj_coeff must be >= 0 if new_val is min, and <= 0
            // if new_val is max. Sign of the leaving var obj coeff:
            // sign(new_obj_coeff) = -sign(old_obj_coeff) * sign(pivot_coeff).
            // Another constraint is that we must not decrease primal objective.
            // As sign(obj_val_diff) = -sign(old_obj_coeff) * sign(leaving_diff) * sign(pivot_coeff)
            // must be >= 0, we conclude that sign(new_obj_coeff) = sign(leaving_diff).
            // From this we see that if old val was < min, dual feasibility is maintained if the
            // new var is min (analogously for max).
            let new_val = if val < min {
                min
            } else if val > max {
                max
            } else {
                unreachable!();
            };
            (r, new_val)
        })
    }

    /// Chooses the entering column for a dual pivot on `row`, whose basic variable must
    /// move to `leaving_new_val` (the bound of its domain that it currently violates).
    ///
    /// This method is self-contained: it computes the pivot row's coefficients itself.
    ///
    /// This is the *bound flipping ratio test* (BFRT, a.k.a. long-step dual ratio test).
    ///
    /// # How it works
    ///
    /// During a dual pivot, all reduced costs change at rates given by [`Self::row_coeffs`]
    /// (the row of the basis inverse). Each eligible non-basic variable has a
    /// *breakpoint*: the dual step at which its own reduced cost reaches zero; past that
    /// point it can only remain dual-feasible by moving to its other bound. Moving to the
    /// other bound also reduces the infeasibility of the leaving variable, so as long as
    /// some infeasibility remains, breakpoints can be *passed*: their variables are
    /// *flipped* from one bound to the other without changing the basis.
    ///
    /// The first breakpoint whose flip would absorb the remaining infeasibility blocks the
    /// step: its variable enters the basis. Compared to the plain ratio test, which stops
    /// at the first breakpoint unconditionally, this has two important consequences:
    /// - the entering variable's new value provably stays within its own bounds (up to the
    ///   `EPS` tolerance), whereas the plain test can push it arbitrarily far beyond the
    ///   bound it crosses — which snowballs into a numerically unstable basis; and
    /// - a single dual iteration absorbs the infeasibility of several variables, which
    ///   reduces the pivot count.
    ///
    /// If no breakpoint blocks the step, no combination of in-bounds moves of the
    /// non-basic variables can fix the leaving variable: the problem is infeasible and a
    /// certificate is produced from the row of the basis inverse.
    ///
    /// Note that flips are not pivots: they do not change the basis and do not count in
    /// [`Self::stats`], so a flip-heavy iteration stays within a [`Deadline::NumPivots`]
    /// budget that counts pivots only.
    ///
    /// # Invariant
    ///
    /// On success, every non-basic variable is within its bounds and every flipped
    /// variable sits exactly at one of its bounds.
    fn choose_entering_col_dual(&mut self, row: usize, leaving_new_val: f64) -> Result<PivotInfo, Error> {
        // Coefficients of the pivot row (and the row of B^-1 for the certificate).
        self.calc_row_coeffs(row);

        // True if the leaving variable must increase (decrease) to reach `leaving_new_val`,
        // i.e. if its new reduced cost must be non-negative (non-positive) for the basis to
        // remain dual-feasible.
        let leaving_diff_sign = leaving_new_val > self.basic_var_vals[row];

        // Reduced cost of a non-basic var, clamped to the boundary of dual feasibility
        // given the bound it sits at.
        fn clamp_obj_coeff(mut obj_coeff: f64, var_state: &NonBasicVarState) -> f64 {
            if var_state.at_min && obj_coeff < 0.0 {
                obj_coeff = 0.0;
            }
            if var_state.at_max && obj_coeff > 0.0 {
                obj_coeff = 0.0;
            }
            obj_coeff
        }

        // True if the var must increase (decrease) to reduce the infeasibility of the
        // leaving variable.
        let entering_diff_sign = |coeff: f64| (coeff > 0.0) != leaving_diff_sign;

        let is_eligible_var = |coeff: f64, var_state: &NonBasicVarState| -> bool {
            if coeff.abs() < EPS {
                return false;
            }
            if entering_diff_sign(coeff) {
                !var_state.at_max
            } else {
                !var_state.at_min
            }
        };

        // A candidate for the dual step: a non-basic var whose movement can reduce the
        // infeasibility of the leaving variable, either by entering the basis or by
        // flipping to its other bound.
        struct Breakpoint {
            /// Index in the `nb_var_*` arrays of the var.
            col: usize,
            /// Coefficient of the var in the pivot row.
            coeff: f64,
            /// Dual step at which the var's reduced cost reaches zero.
            step: f64,
            /// Value of the var once its breakpoint is passed: its other bound
            /// (infinite if it has none in that direction).
            flipped_val: f64,
            /// Decrease of the leaving var's infeasibility if the var flips to
            /// `flipped_val`. Infinite if it cannot flip.
            slope: f64,
        }

        let mut breakpoints = vec![];
        for (c, &coeff) in self.row_coeffs.iter() {
            let var_state = &self.nb_var_states[c];
            if !is_eligible_var(coeff, var_state) {
                continue;
            }
            let var = self.nb_vars[c];
            let flipped_val = if entering_diff_sign(coeff) {
                self.orig_var_maxs[var]
            } else {
                self.orig_var_mins[var]
            };
            breakpoints.push(Breakpoint {
                col: c,
                coeff,
                step: clamp_obj_coeff(self.nb_var_obj_coeffs[c], var_state).abs() / coeff.abs(),
                flipped_val,
                slope: coeff.abs() * (flipped_val - self.nb_var_vals[c]).abs(),
            });
        }
        // Amount by which the leaving variable must still change to reach its bound.
        let mut infeasibility = (self.basic_var_vals[row] - leaving_new_val).abs();
        // Number of breakpoints passed so far, moved to the front of `breakpoints`: their vars will be flipped.
        let mut num_flips = 0;

        // The breakpoints are passed by groups of ties: the remaining ones whose step is within
        // the tolerance of the smallest one (Harris-style). A group is passed if flipping all its
        // vars leaves some infeasibility (beyond the tolerance for the last group: a remaining
        // infeasibility within EPS is noise and must not lead to a certificate of infeasibility).
        // Otherwise the group is blocking, and the entering var is the one of the group with the
        // biggest pivot coefficient, which gives the most numerically stable basis.
        //
        // See e.g. Gill, P. E., Murray, W., Saunders, M. A., & Wright, M. H. (1989).
        // A practical anti-cycling procedure for linearly constrained optimization.
        // Mathematical Programming, 45(1-3), 437-474.
        let entering = loop {
            let rest = &mut breakpoints[num_flips..];
            if rest.is_empty() {
                break None;
            }
            let max_step = rest
                .iter()
                .map(|bp| bp.step + EPS / bp.coeff.abs())
                .fold(f64::INFINITY, f64::min);
            let in_group = |bp: &Breakpoint| bp.step <= max_step;

            let (group_len, group_slope) = rest
                .iter()
                .filter(|bp| in_group(bp))
                .fold((0, 0.0), |(len, sum), bp| (len + 1, sum + bp.slope));
            let threshold = if group_len == rest.len() { EPS } else { 0.0 };
            if infeasibility - group_slope > threshold {
                infeasibility -= group_slope;
                let mut passed = 0;
                for i in 0..rest.len() {
                    if in_group(&rest[i]) {
                        rest.swap(passed, i);
                        passed += 1;
                    }
                }
                num_flips += passed;
                continue;
            }

            break rest
                .iter()
                .filter(|bp| in_group(bp))
                .reduce(|best, bp| if bp.coeff.abs() > best.coeff.abs() { bp } else { best })
                .map(|bp| (bp.col, bp.coeff));
        };

        let Some((col, pivot_coeff)) = entering else {
            // All breakpoints can be passed and the leaving variable is still infeasible
            // beyond the tolerance: no assignment of the non-basic vars within their
            // bounds satisfies the pivot row.
            const TRESHOLD_ZERO: f64 = 1e-12;

            let mut certificate = vec![0.0; self.num_constraints()];
            for (r, &coeff) in self.inv_basis_row_coeffs.iter() {
                if r < self.num_constraints() {
                    certificate[r] = if coeff.abs() < TRESHOLD_ZERO { 0.0 } else { coeff };
                }
            }

            // The certificate is verified before being handed out: an invalid one would
            // be an unsound verdict (claiming the infeasibility of a possibly
            // satisfiable problem), and is reported as a numerical failure instead.
            return if validation::infeasibility_certificate_is_valid(self, &certificate) {
                Err(Error::InfeasibleWithCertificate(certificate))
            } else {
                log::warn!("solver produced an infeasibility certificate that failed validation");
                Err(Error::Unstable)
            };
        };

        // The Harris tolerance can select an entering var whose reduced cost is slightly
        // on the wrong side of zero; using it as-is would make the dual step go
        // backwards, pushing the other reduced costs further into dual infeasibility.
        // Instead the cost is shifted to exactly the boundary of dual feasibility
        // (zero at a bound), stopping the step there. Like the perturbations, this
        // temporary cost modification is undone by `recalc_obj_coeffs`.
        let clamped = clamp_obj_coeff(self.nb_var_obj_coeffs[col], &self.nb_var_states[col]);
        self.shift_obj_coeff(col, clamped);

        // Apply the flips: each flipped var moves from one bound to the other, and the
        // change propagates to the basic variables through the basis.
        if num_flips > 0 {
            self.flipped_cols_sum.clear_and_resize(self.num_constraints());
            for bp in &breakpoints[..num_flips] {
                let var = self.nb_vars[bp.col];
                let diff = bp.flipped_val - self.nb_var_vals[bp.col];
                self.nb_var_vals[bp.col] = bp.flipped_val;
                self.nb_var_states[bp.col] = NonBasicVarState {
                    at_min: bp.flipped_val == self.orig_var_mins[var],
                    at_max: bp.flipped_val == self.orig_var_maxs[var],
                };
                self.cur_obj_val += self.nb_var_obj_coeffs[bp.col] * diff;
                for (r, &coeff) in self.orig_constraints_csc.outer_view(var).unwrap().iter() {
                    *self.flipped_cols_sum.get_mut(r) += diff * coeff;
                }
            }
            let basic_vals_diff = self
                .basis_solver
                .solve(self.flipped_cols_sum.iter(), &mut self.stats.lu_work);
            for (r, &diff) in basic_vals_diff.iter() {
                self.basic_var_vals[r] -= diff;
            }
        }

        // The entering var takes care of the infeasibility left after the flips.
        // If its own bound range doesn't cover it (only the whole blocking group's does),
        // its new value passes its opposite bound: it becomes an infeasible basic var, for the next pivots to fix.
        let entering_diff = (self.basic_var_vals[row] - leaving_new_val) / pivot_coeff;
        let entering_new_val = self.nb_var_vals[col] + entering_diff;

        Ok(PivotInfo {
            col,
            entering_new_val,
            entering_diff,
            elem: Some(PivotElem {
                row,
                leaving_new_val,
                coeff: pivot_coeff,
            }),
        })
    }

    fn pivot(&mut self, pivot_info: &PivotInfo) -> Result<(), NumericalErrors> {
        self.stats.num_pivots += 1;
        self.stats.pivot_work += self.col_coeffs.len() as u64;
        if pivot_info.elem.is_some() {
            self.stats.pivot_work += self.row_coeffs.indices().len() as u64;
        }
        debug_assert!(self.pending.is_none());
        // The scratch buffers must hold the coefficients of this pivot's entering column
        // (and of its pivot row, for an actual basis change): they are recomputed on each
        // pivot, and using stale contents would silently produce a wrong basis.
        // See `col_coeffs_of` / `row_coeffs_of`.
        debug_assert_eq!(
            self.col_coeffs_of,
            Some(pivot_info.col),
            "col_coeffs does not hold the entering var's coefficients"
        );
        if let Some(elem) = &pivot_info.elem {
            debug_assert_eq!(
                self.row_coeffs_of,
                Some(elem.row),
                "row_coeffs does not hold the pivot row's coefficients"
            );
        }
        // TODO: periodically (say, every 1000 pivots) recalc basic vars and object coeffs
        // from scratch for numerical stability. (from minilp)

        self.cur_obj_val += self.nb_var_obj_coeffs[pivot_info.col] * pivot_info.entering_diff;

        let entering_var = self.nb_vars[pivot_info.col];

        if pivot_info.elem.is_none() {
            // "entering" var is still non-basic, it just changes value from one limit
            // to the other.
            self.nb_var_vals[pivot_info.col] = pivot_info.entering_new_val;
            for (r, coeff) in self.col_coeffs.iter() {
                self.basic_var_vals[r] -= pivot_info.entering_diff * coeff;
            }
            let var_state = &mut self.nb_var_states[pivot_info.col];
            var_state.at_min = pivot_info.entering_new_val == self.orig_var_mins[entering_var];
            var_state.at_max = pivot_info.entering_new_val == self.orig_var_maxs[entering_var];
            return Ok(());
        }

        let pivot_elem = pivot_info.elem.as_ref().unwrap();
        let pivot_coeff = pivot_elem.coeff;

        // Update basic vars stuff

        for (r, coeff) in self.col_coeffs.iter() {
            if r == pivot_elem.row {
                self.basic_var_vals[r] = pivot_info.entering_new_val;
            } else {
                self.basic_var_vals[r] -= pivot_info.entering_diff * coeff;
            }
        }

        self.basic_var_mins[pivot_elem.row] = self.orig_var_mins[entering_var];
        self.basic_var_maxs[pivot_elem.row] = self.orig_var_maxs[entering_var];

        if self.enable_dual_steepest_edge {
            self.update_dual_sq_norms(pivot_elem.row, pivot_coeff);
        }

        // Update non-basic vars stuff

        let leaving_var = self.basic_vars[pivot_elem.row];

        self.nb_var_vals[pivot_info.col] = pivot_elem.leaving_new_val;
        let leaving_var_state = &mut self.nb_var_states[pivot_info.col];
        leaving_var_state.at_min = pivot_elem.leaving_new_val == self.orig_var_mins[leaving_var];
        leaving_var_state.at_max = pivot_elem.leaving_new_val == self.orig_var_maxs[leaving_var];

        let pivot_obj = self.nb_var_obj_coeffs[pivot_info.col] / pivot_coeff;
        for (c, &coeff) in self.row_coeffs.iter() {
            if c == pivot_info.col {
                self.nb_var_obj_coeffs[c] = -pivot_obj;
            } else {
                self.nb_var_obj_coeffs[c] -= pivot_obj * coeff;
            }
        }

        if self.enable_primal_steepest_edge {
            self.update_primal_sq_norms(pivot_info.col, pivot_coeff);
        }

        // Update basis itself

        self.basic_vars[pivot_elem.row] = entering_var;
        self.var_states[entering_var] = VarState::Basic(pivot_elem.row);
        self.nb_vars[pivot_info.col] = leaving_var;
        self.var_states[leaving_var] = VarState::NonBasic(pivot_info.col);
        self.nb_index[entering_var] = u32::MAX;
        self.nb_index[leaving_var] = pivot_info.col as u32;

        // A simple heuristic to choose when to recompute LU factorization.
        // Note: a possible failure mode is that the LU factorization accidentally
        // generates a lot of fill-in and doesn't get recomputed for a long time.
        let eta_matrices_nnz = self.basis_solver.eta_matrices.coeff_cols.nnz();
        if eta_matrices_nnz < self.basis_solver.lu_factors.nnz() {
            self.basis_solver
                .push_eta_matrix(&self.col_coeffs, pivot_elem.row, pivot_coeff);
        } else {
            // self.basis_solver.reset(&self.orig_constraints_csc, &self.basic_vars)?;

            // Recalculating the basic var exactly costs more but helps for stability
            self.recalc_basic_var_vals()?;
        }

        Ok(())
    }

    fn update_primal_sq_norms(&mut self, entering_col: usize, pivot_coeff: f64) {
        // Computations for the steepest edge pivoting rule. See
        // Forrest, J. J., & Goldfarb, D. (1992).
        // Steepest-edge simplex algorithms for linear programming.
        // Mathematical programming, 57(1-3), 341-374.
        //
        // https://link.springer.com/content/pdf/10.1007/BF01581089.pdf

        let tmp = self
            .basis_solver
            .solve_transp(self.col_coeffs.iter(), &mut self.stats.lu_work);
        // now tmp contains the v vector from the article.

        for &r in tmp.indices() {
            for &v in self.orig_constraints.outer_view(r).unwrap().indices() {
                if let VarState::NonBasic(idx) = self.var_states[v] {
                    self.sq_norms_update_helper[idx] = 0.0;
                }
            }
        }
        // now significant positions in sq_norms_update_helper are cleared.

        for (r, &coeff) in tmp.iter() {
            for (v, &val) in self.orig_constraints.outer_view(r).unwrap().iter() {
                if let VarState::NonBasic(idx) = self.var_states[v] {
                    self.sq_norms_update_helper[idx] += val * coeff;
                }
            }
        }
        // now sq_norms_update_helper contains transp(N) * v vector.

        // Calculate pivot_sq_norm directly to avoid loss of precision.
        let pivot_sq_norm = self.col_coeffs.sq_norm() + 1.0;
        // assert!((self.primal_edge_sq_norms[entering_col] - pivot_sq_norm).abs() < 0.1);

        let pivot_coeff_sq = pivot_coeff * pivot_coeff;
        for (c, &r_coeff) in self.row_coeffs.iter() {
            if c == entering_col {
                self.primal_edge_sq_norms[c] = pivot_sq_norm / pivot_coeff_sq;
            } else {
                self.primal_edge_sq_norms[c] += -2.0 * r_coeff * self.sq_norms_update_helper[c] / pivot_coeff
                    + pivot_sq_norm * r_coeff * r_coeff / pivot_coeff_sq;
            }

            assert!(self.primal_edge_sq_norms[c].is_finite());
        }
    }

    fn update_dual_sq_norms(&mut self, leaving_row: usize, pivot_coeff: f64) {
        // Computations for the dual steepest edge pivoting rule.
        // See the same reference (Forrest, Goldfarb).

        let tau = self
            .basis_solver
            .solve(self.inv_basis_row_coeffs.iter(), &mut self.stats.lu_work);

        // Calculate pivot_sq_norm directly to avoid loss of precision.
        let pivot_sq_norm = self.inv_basis_row_coeffs.sq_norm();
        // assert!((self.dual_edge_sq_norms[leaving_row] - pivot_sq_norm).abs() < 0.1);

        let pivot_coeff_sq = pivot_coeff * pivot_coeff;
        for (r, &col_coeff) in self.col_coeffs.iter() {
            if r == leaving_row {
                self.dual_edge_sq_norms[r] = pivot_sq_norm / pivot_coeff_sq;
            } else {
                self.dual_edge_sq_norms[r] += -2.0 * col_coeff * tau.get(r) / pivot_coeff
                    + pivot_sq_norm * col_coeff * col_coeff / pivot_coeff_sq;
            }

            assert!(self.dual_edge_sq_norms[r].is_finite());
        }
    }

    #[allow(dead_code)]
    fn recalc_basic_var_vals(&mut self) -> Result<(), NumericalErrors> {
        debug_assert!(self.pending.is_none());
        let mut cur_vals = self.orig_rhs.clone();
        for (i, var) in self.nb_vars.iter().enumerate() {
            let val = self.nb_var_vals[i];
            if val != 0.0 {
                for (r, &coeff) in self.orig_constraints_csc.outer_view(*var).unwrap().iter() {
                    cur_vals[r] -= val * coeff;
                }
            }
        }

        if self.basis_solver.eta_matrices.len() > 0 {
            self.basis_solver.reset(&self.orig_constraints_csc, &self.basic_vars)?;
        }

        self.stats.lu_work += self
            .basis_solver
            .lu_factors
            .solve_dense(&mut cur_vals, &mut self.basis_solver.scratch);
        self.basic_var_vals = cur_vals;

        Ok(())
    }

    /// Applies anti-degeneracy perturbations to the reduced costs of all non-basic vars.
    ///
    /// With many reduced costs at zero — always the case when checking feasibility, where
    /// the objective is ignored — every step of the dual ratio test is zero: the dual
    /// simplex has no progress measure and can wander indefinitely among degenerate bases
    /// (cycling). Perturbing the costs, each by a small distinct amount, breaks those ties:
    /// dual steps become strictly positive and each dual pivot strictly improves the
    /// (perturbed) objective. See [`Self::perturb_obj_coeff`] for why this is safe.
    ///
    /// `seed` selects the perturbation pattern; re-perturbing with a new seed is the
    /// stall-breaking mechanism of [`Self::restore_feasibility`].
    fn perturb_obj_coeffs(&mut self, seed: u32) {
        self.obj_coeffs_perturbed = true;
        for col in 0..self.nb_vars.len() {
            self.perturb_obj_coeff(self.nb_vars[col], seed);
        }
    }

    /// Nudges the reduced cost of `var` — if it is non-basic and sits at a bound — by a
    /// small amount further into its *dual-feasible side*.
    ///
    /// Safety properties, which together make perturbations applicable at any time:
    /// 1. pushing a cost further into dual feasibility can never break dual feasibility;
    /// 2. costs only guide pivot choices — primal values, the feasibility status and
    ///    infeasibility certificates do not depend on them;
    /// 3. the original objective [`Self::orig_obj_coeffs`] is untouched, so exact
    ///    optimality survives: [`Self::recalc_obj_coeffs`] drops the perturbations, and
    ///    [`Self::optimize`] always calls it when the costs may be inexact (see the
    ///    invariant on [`Self::obj_coeffs_inexact`]).
    ///
    /// Vars that are basic, fixed, or between their bounds are left untouched: the sign of
    /// their reduced cost is unconstrained, so they cannot create dual degeneracy.
    fn perturb_obj_coeff(&mut self, var: usize, seed: u32) {
        let VarState::NonBasic(col) = self.var_states[var] else {
            return;
        };
        // Fibonacci hashing of (var, seed): a deterministic pattern that spreads
        // consecutive values apart; a new seed yields a completely different pattern.
        let x = ((var as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ ((seed as u64) << 32);
        let x = x >> 11;
        // A perturbation in [PERTURBATION, 2 * PERTURBATION), scaled by the magnitude of
        // the true cost so it stays significant next to large costs, while remaining far
        // above EPS (below which it would be rounded away by tolerance checks).
        // (It is also scaled by the factor of the adaptive perturbations, 1 without them.)
        let perturbation = PERTURBATION
            * self.perturbation_scale
            * (1.0 + x as f64 / (1u64 << 53) as f64)
            * (1.0 + self.orig_obj_coeffs[var].abs());
        let perturbation = match self.nb_var_states[col] {
            NonBasicVarState {
                at_min: true,
                at_max: false,
            } => perturbation,
            NonBasicVarState {
                at_min: false,
                at_max: true,
            } => -perturbation,
            // fixed, or between its bounds
            _ => return,
        };
        self.shift_obj_coeff(col, self.nb_var_obj_coeffs[col] + perturbation);
    }

    /// Sets the reduced cost of the non-basic var at `col` to `obj_coeff`.
    ///
    /// If this changes the cost, the reduced costs stop being the exact ones of the
    /// original objective: [`Self::obj_coeffs_inexact`] is set (see its invariant), which
    /// makes [`Self::optimize`] recompute the exact costs before optimizing.
    fn shift_obj_coeff(&mut self, col: usize, obj_coeff: f64) {
        let shift = obj_coeff - self.nb_var_obj_coeffs[col];
        if shift != 0.0 {
            self.nb_var_obj_coeffs[col] = obj_coeff;
            self.cur_obj_val += shift * self.nb_var_vals[col];
            self.is_dual_feasible = false;
            self.obj_coeffs_inexact = true;
        }
    }

    fn recalc_obj_coeffs(&mut self) -> Result<(), NumericalErrors> {
        debug_assert!(self.pending.is_none());
        if self.basis_solver.eta_matrices.len() > 0 {
            self.basis_solver.reset(&self.orig_constraints_csc, &self.basic_vars)?;
        }

        let multipliers = {
            let mut rhs = vec![0.0; self.num_constraints()];
            for (c, &var) in self.basic_vars.iter().enumerate() {
                rhs[c] = self.orig_obj_coeffs[var];
            }
            self.stats.lu_work += self
                .basis_solver
                .lu_factors_transp
                .solve_dense(&mut rhs, &mut self.basis_solver.scratch);
            rhs
        };

        self.nb_var_obj_coeffs.clear();
        for &var in &self.nb_vars {
            let col = self.orig_constraints_csc.outer_view(var).unwrap();
            let dot_prod: f64 = col.iter().map(|(r, val)| val * multipliers[r]).sum();
            self.nb_var_obj_coeffs.push(self.orig_obj_coeffs[var] - dot_prod);
        }

        self.cur_obj_val = 0.0;
        for (r, &var) in self.basic_vars.iter().enumerate() {
            self.cur_obj_val += self.orig_obj_coeffs[var] * self.basic_var_vals[r];
        }
        for (c, &var) in self.nb_vars.iter().enumerate() {
            self.cur_obj_val += self.orig_obj_coeffs[var] * self.nb_var_vals[c];
        }

        // The reduced costs are exact again (see the invariants on `obj_coeffs_inexact`
        // and `obj_coeffs_perturbed`).
        self.obj_coeffs_inexact = false;
        self.obj_coeffs_perturbed = false;

        Ok(())
    }

    /// Computes the dual multipliers of the current basis: `y = B^-T c_B`, where `c_B`
    /// are the (original) costs of the basic variables.
    ///
    /// At an optimal basis, the multipliers form an optimality certificate (see
    /// [`Problem::is_optimality_certificate_valid`]): the reduced costs they induce are
    /// dual feasible, and the dual bound they prove matches the optimal objective value.
    ///
    /// Requires an optimal basis: primal feasible, dual feasible, with the exact reduced
    /// costs of the original objective (see the invariants on [`Self::is_primal_feasible`],
    /// [`Self::is_dual_feasible`] and [`Self::obj_coeffs_inexact`]).
    pub(crate) fn dual_multipliers(&mut self) -> Vec<f64> {
        debug_assert!(self.pending.is_none());
        debug_assert!(
            self.is_primal_feasible,
            "dual multipliers require a primal feasible basis"
        );
        debug_assert!(self.is_dual_feasible, "dual multipliers require a dual feasible basis");
        debug_assert!(
            !self.obj_coeffs_inexact,
            "dual multipliers require the exact reduced costs"
        );

        // Right-hand side: the costs of the basic variables, one per row.
        let basic_costs: Vec<(usize, f64)> = self
            .basic_vars
            .iter()
            .enumerate()
            .filter_map(|(row, var)| {
                let cost = self.orig_obj_coeffs[*var];
                (cost != 0.0).then_some((row, cost))
            })
            .collect();
        let num_constraints = self.num_constraints();
        let multipliers = self
            .basis_solver
            .solve_transp(basic_costs.iter().map(|(r, c)| (*r, c)), &mut self.stats.lu_work);

        let mut y = vec![0.0; num_constraints];
        for (r, &val) in multipliers.iter() {
            if r < y.len() {
                y[r] = val;
            }
        }
        y
    }

    #[allow(dead_code)]
    fn recalc_primal_sq_norms(&mut self) {
        self.primal_edge_sq_norms.clear();
        for &var in &self.nb_vars {
            let col = self.orig_constraints_csc.outer_view(var).unwrap();
            let sq_norm = self.basis_solver.solve(col.iter(), &mut self.stats.lu_work).sq_norm() + 1.0;
            self.primal_edge_sq_norms.push(sq_norm);
        }
    }
}

#[derive(Debug)]
struct PivotInfo {
    col: usize,
    entering_new_val: f64,
    entering_diff: f64,

    /// Contains info about the intersection between pivot row and column.
    /// If it is None, objective can be decreased without changing the basis
    /// (simply by changing the value of non-basic variable chosen as entering)
    elem: Option<PivotElem>,
}

#[derive(Debug)]
struct PivotElem {
    row: usize,
    coeff: f64,
    leaving_new_val: f64,
}

/// Stuff related to inversion of the basis matrix
#[derive(Clone)]
struct BasisSolver {
    lu_factors: LUFactors,
    lu_factors_transp: LUFactors,
    scratch: ScratchSpace,
    eta_matrices: EtaMatrices,
    rhs: ScatteredVec,
}

impl BasisSolver {
    fn push_eta_matrix(&mut self, col_coeffs: &SparseVec, r_leaving: usize, pivot_coeff: f64) {
        let coeffs = col_coeffs.iter().map(|(r, &coeff)| {
            let val = if r == r_leaving {
                1.0 - 1.0 / pivot_coeff
            } else {
                coeff / pivot_coeff
            };
            (r, val)
        });
        self.eta_matrices.push(r_leaving, coeffs);
    }

    /// Recompute the LU factorization of the basis matrix from scratch, based only on the original constraint and the idenitification
    /// of the basic vars..
    ///
    /// This method is expensive (LU factorization from scratch) but gets rid of any accumulated numerical approximation during the pivot phases.
    ///
    /// The factorization may fail when B is nearly singular which is a marker of numerical instability
    /// (mathematically, the simplex maintains the invariant the basis matrix is invertible)
    fn reset(&mut self, orig_constraints_csc: &CsMat, basic_vars: &[usize]) -> Result<(), NumericalErrors> {
        self.scratch.clear_sparse(basic_vars.len());
        self.eta_matrices.clear_and_resize(basic_vars.len());
        self.rhs.clear_and_resize(basic_vars.len());
        self.lu_factors = lu_factorize(
            basic_vars.len(),
            |c| {
                orig_constraints_csc
                    .outer_view(basic_vars[c])
                    .unwrap()
                    .into_raw_storage()
            },
            0.1,
            &mut self.scratch,
        )?;
        self.lu_factors_transp = self.lu_factors.transpose();

        Ok(())
    }

    /// Adds the work of the triangular solves to `lu_work` (see [`Stats::lu_work`]).
    fn solve<'a>(&mut self, rhs: impl Iterator<Item = (usize, &'a f64)>, lu_work: &mut u64) -> &ScatteredVec {
        self.rhs.set(rhs);
        *lu_work += self.lu_factors.solve(&mut self.rhs, &mut self.scratch);

        // apply eta matrices (Vanderbei p.139)
        for idx in 0..self.eta_matrices.len() {
            let r_leaving = self.eta_matrices.leaving_rows[idx];
            let coeff = *self.rhs.get(r_leaving);
            for (r, &val) in self.eta_matrices.coeff_cols.col_iter(idx) {
                *self.rhs.get_mut(r) -= coeff * val;
            }
        }

        &mut self.rhs
    }

    /// Pass right-hand side via self.rhs
    ///
    /// Adds the work of the triangular solves to `lu_work` (see [`Stats::lu_work`]).
    fn solve_transp<'a>(&mut self, rhs: impl Iterator<Item = (usize, &'a f64)>, lu_work: &mut u64) -> &ScatteredVec {
        self.rhs.set(rhs);
        // apply eta matrices in reverse (Vanderbei p.139)
        for idx in (0..self.eta_matrices.len()).rev() {
            let mut coeff = 0.0;
            // eta col `dot` rhs_transp
            for (i, &val) in self.eta_matrices.coeff_cols.col_iter(idx) {
                coeff += val * self.rhs.get(i);
            }
            let r_leaving = self.eta_matrices.leaving_rows[idx];
            *self.rhs.get_mut(r_leaving) -= coeff;
        }

        *lu_work += self.lu_factors_transp.solve(&mut self.rhs, &mut self.scratch);
        &mut self.rhs
    }
}

#[derive(Clone, Debug)]
struct EtaMatrices {
    leaving_rows: Vec<usize>,
    coeff_cols: SparseMat,
}

impl EtaMatrices {
    fn new(n_rows: usize) -> EtaMatrices {
        EtaMatrices {
            leaving_rows: vec![],
            coeff_cols: SparseMat::new(n_rows),
        }
    }

    fn len(&self) -> usize {
        self.leaving_rows.len()
    }

    fn clear_and_resize(&mut self, n_rows: usize) {
        self.leaving_rows.clear();
        self.coeff_cols.clear_and_resize(n_rows);
    }

    fn push(&mut self, leaving_row: usize, coeffs: impl Iterator<Item = (usize, f64)>) {
        self.leaving_rows.push(leaving_row);
        self.coeff_cols.append_col(coeffs);
    }
}

fn into_resized(vec: CsVec, len: usize) -> CsVec {
    let (mut indices, mut data) = vec.into_raw_storage();

    while let Some(&i) = indices.last() {
        if i < len {
            // TODO: binary search
            break;
        }

        indices.pop();
        data.pop();
    }

    CsVec::new(len, indices, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helpers::{assert_matrix_eq, to_sparse};

    #[test]
    fn initialize() {
        let sol = Solver::try_new_default(
            &[2.0, 1.0],
            &[f64::NEG_INFINITY, 5.0],
            &[0.0, f64::INFINITY],
            &[
                (to_sparse(&[1.0, 1.0]), ComparisonOp::Le, 6.0),
                (to_sparse(&[1.0, 2.0]), ComparisonOp::Le, 8.0),
                (to_sparse(&[1.0, 1.0]), ComparisonOp::Ge, 2.0),
                (to_sparse(&[0.0, 1.0]), ComparisonOp::Eq, 3.0),
            ],
        )
        .unwrap();

        assert_eq!(sol.num_vars, 2);
        assert!(!sol.is_primal_feasible);
        assert!(!sol.is_dual_feasible);

        assert_eq!(&sol.orig_obj_coeffs, &[2.0, 1.0, 0.0, 0.0, 0.0, 0.0]);

        assert_eq!(
            &sol.orig_var_mins,
            &[f64::NEG_INFINITY, 5.0, 0.0, 0.0, f64::NEG_INFINITY, 0.0,]
        );
        assert_eq!(
            &sol.orig_var_maxs,
            &[0.0, f64::INFINITY, f64::INFINITY, f64::INFINITY, 0.0, 0.0]
        );

        let orig_constraints_ref = vec![
            vec![1.0, 1.0, 1.0, 0.0, 0.0, 0.0],
            vec![1.0, 2.0, 0.0, 1.0, 0.0, 0.0],
            vec![1.0, 1.0, 0.0, 0.0, 1.0, 0.0],
            vec![0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        ];
        assert_matrix_eq(&sol.orig_constraints, &orig_constraints_ref);

        assert_eq!(&sol.orig_rhs, &[6.0, 8.0, 2.0, 3.0]);

        assert_eq!(&sol.basic_vars, &[2, 3, 4, 5]);
        assert_eq!(&sol.basic_var_vals, &[1.0, -2.0, -3.0, -2.0]);
        assert_eq!(&sol.dual_edge_sq_norms, &[1.0, 1.0, 1.0, 1.0]);

        assert_eq!(&sol.nb_vars, &[0, 1]);
        assert_eq!(&sol.nb_var_obj_coeffs, &[-1.0, 1.0]);
        assert_eq!(&sol.nb_var_vals, &[0.0, 5.0]);
        assert_eq!(&sol.primal_edge_sq_norms, &[4.0, 8.0]);

        assert_eq!(sol.cur_obj_val, 0.0);
    }

    #[test]
    fn initial_solve() {
        let mut sol = Solver::try_new_default(
            &[-3.0, -4.0],
            &[f64::NEG_INFINITY, 5.0],
            &[20.0, f64::INFINITY],
            &[
                (to_sparse(&[1.0, 1.0]), ComparisonOp::Le, 20.0),
                (to_sparse(&[-1.0, 4.0]), ComparisonOp::Le, 20.0),
            ],
        )
        .unwrap();
        sol.initial_solve(Deadline::None).unwrap();

        assert!(sol.is_primal_feasible);
        assert!(sol.is_dual_feasible);

        assert_eq!(&sol.basic_vars, &[0, 1]);
        assert_eq!(&sol.basic_var_vals, &[12.0, 8.0]);
        assert_eq!(&sol.nb_vars, &[2, 3]);
        assert_eq!(&sol.nb_var_vals, &[0.0, 0.0]);
        assert_eq!(&sol.nb_var_obj_coeffs, &[3.2, 0.2]);
        assert_eq!(sol.cur_obj_val, -68.0);

        let infeasible = Solver::try_new_default(
            &[1.0, 1.0],
            &[0.0, 0.0],
            &[f64::INFINITY, f64::INFINITY],
            &[
                (to_sparse(&[1.0, 1.0]), ComparisonOp::Ge, 10.0),
                (to_sparse(&[1.0, 1.0]), ComparisonOp::Le, 5.0),
            ],
        )
        .unwrap()
        .initial_solve(Deadline::None);
        assert_eq!(
            std::mem::discriminant(&infeasible.unwrap_err()),
            std::mem::discriminant(&Error::InfeasibleWithCertificate(vec![]))
        );
    }

    #[test]
    fn dual_ratio_test_flips_bounds() {
        // The row x0 + x1 + x2 >= 30 is only satisfiable at x0 = x1 = x2 = 10.
        // Restoring feasibility must flip the first two vars to their upper bound and
        // pivot the third one in, with every variable staying within its bounds.
        let mut sol = Solver::try_new_default(
            &[0.0, 0.0, 0.0],
            &[0.0, 0.0, 0.0],
            &[10.0, 10.0, 10.0],
            &[(to_sparse(&[1.0, 1.0, 1.0]), ComparisonOp::Ge, 30.0)],
        )
        .unwrap();
        assert!(!sol.is_primal_feasible);

        sol.solve_feasibility(Deadline::None).unwrap();

        assert!(sol.is_primal_feasible);
        for var in 0..3 {
            assert_eq!(*sol.get_value(var), 10.0, "var {var} out of bounds");
        }

        // Feasibility restoration perturbs the reduced costs, which invalidates the
        // exactness invariant tracked by `is_dual_feasible`/`obj_coeffs_perturbed`...
        assert!(!sol.is_dual_feasible);
        assert!(sol.obj_coeffs_perturbed);
        // ...and the full solve restores exact costs.
        sol.initial_solve(Deadline::None).unwrap();
        assert!(sol.is_dual_feasible);
        assert!(!sol.obj_coeffs_perturbed);
    }

    #[test]
    fn infeasibility_detected_after_bound_flips() {
        // x0 + x1 >= 3 with both vars in [0, 1]: after flipping both to their upper
        // bound the row is still infeasible, which proves the problem infeasible.
        let mut sol = Solver::try_new_default(
            &[0.0, 0.0],
            &[0.0, 0.0],
            &[1.0, 1.0],
            &[(to_sparse(&[1.0, 1.0]), ComparisonOp::Ge, 3.0)],
        )
        .unwrap();
        assert_eq!(
            sol.solve_feasibility(Deadline::None).unwrap_err(),
            Error::InfeasibleWithCertificate(vec![1.0])
        );
    }

    /// Builds the LP: minimize -x0 + 2*x1 subject to x0 + x1 >= 4 and x0 <= 5,
    /// with x0 in [0, inf) and x1 in [0, 3].
    ///
    /// Its optimum is -5, at x0 = 5, x1 = 0. At creation the solver is neither primal
    /// nor dual feasible: x0 sits at its lower bound with a negative cost (dual
    /// infeasible), and the first constraint is violated (primal infeasible), so an
    /// artificial objective is engaged.
    fn adversarial_lp() -> Solver {
        Solver::try_new_default(
            &[-1.0, 2.0],
            &[0.0, 0.0],
            &[f64::INFINITY, 3.0],
            &[
                (to_sparse(&[1.0, 1.0]), ComparisonOp::Ge, 4.0),
                (to_sparse(&[1.0, 0.0]), ComparisonOp::Le, 5.0),
            ],
        )
        .unwrap()
    }

    #[test]
    fn optimize_is_valid_on_an_artificial_objective() {
        let mut sol = adversarial_lp();
        // Creation context: primal and dual infeasible, artificial objective in use.
        assert!(!sol.is_primal_feasible);
        assert!(!sol.is_dual_feasible);
        assert!(sol.obj_coeffs_inexact);
        assert!(!sol.obj_coeffs_perturbed);

        // optimize() is called directly, without initial_solve(): it must restore its
        // own preconditions (feasibility, exact costs) and find the true optimum.
        sol.optimize(Deadline::None).unwrap();

        assert!(sol.is_primal_feasible);
        assert!(sol.is_dual_feasible);
        assert!(!sol.obj_coeffs_inexact);
        assert!(!sol.obj_coeffs_perturbed);
        assert!((sol.cur_obj_val - (-5.0)).abs() < 1e-9);
        assert!(*sol.get_value(0) <= 5.0 + 1e-9);
        assert!(*sol.get_value(0) + *sol.get_value(1) >= 4.0 - 1e-9);
    }

    #[test]
    fn optimize_is_valid_on_perturbed_costs() {
        let mut sol = adversarial_lp();

        // A feasibility check leaves perturbed (hence inexact) costs behind.
        sol.solve_feasibility(Deadline::None).unwrap();
        assert!(sol.is_primal_feasible);
        assert!(sol.obj_coeffs_perturbed);
        assert!(sol.obj_coeffs_inexact);

        // optimize() must drop them and report the optimum of the true objective.
        sol.optimize(Deadline::None).unwrap();
        assert!(sol.is_dual_feasible);
        assert!(!sol.obj_coeffs_inexact);
        assert!(!sol.obj_coeffs_perturbed);
        assert!((sol.cur_obj_val - (-5.0)).abs() < 1e-9);
    }

    #[test]
    fn feasibility_restoration_under_tight_pivot_budgets() {
        // Two independent violated rows: restoring feasibility needs exactly two dual
        // pivots. This is the rhythm of the LP reasoner, whose pivot budget starts at
        // zero and grows by a fraction of a pivot per decision: checks must be no-ops
        // when nothing is allowed, leave a resumable state when interrupted, and
        // conclude as soon as one spare pivot of budget is available.
        let mut sol = Solver::try_new_default(
            &[0.0, 0.0, 0.0],
            &[0.0, 0.0, 0.0],
            &[3.0, 3.0, 3.0],
            &[
                (to_sparse(&[1.0, 1.0, 0.0]), ComparisonOp::Ge, 4.0),
                (to_sparse(&[0.0, 0.0, 1.0]), ComparisonOp::Ge, 2.0),
            ],
        )
        .unwrap();
        assert!(!sol.is_primal_feasible);

        // No pivot allowed: the restoration must time out without touching any state,
        // in particular without applying the perturbations.
        assert_eq!(
            sol.solve_feasibility(Deadline::NumPivots(0)).unwrap_err(),
            Error::Timeout
        );
        assert!(!sol.is_primal_feasible);
        assert!(!sol.obj_coeffs_inexact);
        assert!(!sol.obj_coeffs_perturbed);
        assert_eq!(sol.stats().num_pivots, 0);

        // One pivot allowed: the first row is fixed, the perturbations are applied, then
        // the budget is exhausted mid-restoration.
        assert_eq!(
            sol.solve_feasibility(Deadline::NumPivots(1)).unwrap_err(),
            Error::Timeout
        );
        assert_eq!(sol.stats().num_pivots, 1);
        assert!(!sol.is_primal_feasible);
        assert!(sol.obj_coeffs_perturbed);
        assert!(sol.obj_coeffs_inexact);

        // Budget replenished: the restoration resumes — without re-applying the
        // perturbations — and completes the work with the last allowed pivot. Since the
        // budget is then exactly exhausted, the call still times out (the budget is
        // checked before each pivot iteration, and concluding requires one spare pivot)
        // and `is_primal_feasible` is left stale.
        assert_eq!(
            sol.solve_feasibility(Deadline::NumPivots(2)).unwrap_err(),
            Error::Timeout
        );
        assert_eq!(sol.stats().num_pivots, 2);
        assert!(!sol.is_primal_feasible);

        // Further calls without spare budget are no-ops (no pivot selection is run).
        assert_eq!(
            sol.solve_feasibility(Deadline::NumPivots(2)).unwrap_err(),
            Error::Timeout
        );
        assert_eq!(sol.stats().num_pivots, 2);

        // One spare pivot of budget: the work detection finds nothing left to do and
        // concludes, without performing any pivot.
        sol.solve_feasibility(Deadline::NumPivots(3)).unwrap();
        assert!(sol.is_primal_feasible);
        assert_eq!(sol.stats().num_pivots, 2);
        // The perturbations are only removed by optimization, not by feasibility checks.
        assert!(sol.obj_coeffs_perturbed);

        // The conclusion is valid: both rows are satisfied, all vars within bounds.
        assert!(*sol.get_value(0) + *sol.get_value(1) >= 4.0 - 1e-9);
        assert!(*sol.get_value(2) >= 2.0 - 1e-9);
        for var in 0..3 {
            let val = *sol.get_value(var);
            assert!((0.0..=3.0).contains(&val), "var {var} out of bounds: {val}");
        }
    }

    #[test]
    fn feasibility_restoration_under_work_budgets() {
        // The LP of the test above, whose restoration needs two dual pivots.
        let mut sol = Solver::try_new_default(
            &[0.0, 0.0, 0.0],
            &[0.0, 0.0, 0.0],
            &[3.0, 3.0, 3.0],
            &[
                (to_sparse(&[1.0, 1.0, 0.0]), ComparisonOp::Ge, 4.0),
                (to_sparse(&[0.0, 0.0, 1.0]), ComparisonOp::Ge, 2.0),
            ],
        )
        .unwrap();
        let start = sol.stats().work();

        // No work allowed: the restoration times out without doing any.
        assert_eq!(
            sol.solve_feasibility(Deadline::Work(start)).unwrap_err(),
            Error::Timeout
        );
        assert_eq!(sol.stats().work(), start);
        assert_eq!(sol.stats().num_pivots, 0);

        // One unit of work allowed: the first pivot iteration starts within the limit and is finished.
        assert_eq!(
            sol.solve_feasibility(Deadline::Work(start + 1)).unwrap_err(),
            Error::Timeout
        );
        assert_eq!(sol.stats().num_pivots, 1);
        let after_one = sol.stats().work();
        assert!(after_one > start + 1);

        // Enough work allowed: the restoration resumes and concludes.
        sol.solve_feasibility(Deadline::Work(u64::MAX)).unwrap();
        assert!(sol.is_primal_feasible);
        assert_eq!(sol.stats().num_pivots, 2);
        assert!(sol.stats().work() > after_one);
    }
}
