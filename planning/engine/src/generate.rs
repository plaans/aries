use std::{
    collections::BTreeMap,
    fmt::Display,
    path::PathBuf,
    time::{Duration, Instant},
};

use aries_bench_data::{IntermediateResult, SolveStatus};
use aries_plan_engine::encode::{encoding::Encoding, tags::Tag};
use aries_solver::{
    core::{state::Evaluable, views::Boundable},
    prelude::*,
    solver::stats::Stats,
};
use itertools::Itertools;
use planx::{Message, Model, Res, SolutionPlan};
use timelines::{
    Sched,
    explain::{ExplainableSolver, OptimizeResult},
};

use crate::{
    export::{self},
    optimize_plan::{self, Objective},
};

pub type RelaxableConstraint = Tag;

#[derive(clap::Args, Debug, Clone)]
pub struct SolveOptions {
    /// Defines the maximum number of instances per action template.
    ///
    /// For example, if set to 3, the resulting plan may have *at most* three instances
    /// of a `pick` action and at most 3 instances of a `drop` action.
    #[arg(short, long)]
    pub max_depth: Option<u32>,

    /// First depth of deepening search
    #[arg(long)]
    pub min_depth: Option<u32>,

    /// Maximum allowed runtime, in seconds.
    #[arg(short = 't', long = "timeout")]
    pub timeout_s: Option<f64>,

    /// Defines the objective to be minimized (overriding the ones in the problem)
    #[arg(short, long, num_args(0..))]
    pub objectives: Vec<Objective>,

    /// If set, the planner will keep searching for better plans (with respect to the problem's metric)
    /// after the first one, until the timeout or the maximum depth is reached (indefinitely if neither is set).
    ///
    /// Once a plan is found, each subsequent depth is solved to optimality, only accepting plans that
    /// are strictly better than the best one so far.
    /// The returned plan is only proved optimal among the plans with at most `max-depth` instances of each action.
    /// Requires a single (minimization) metric.
    #[arg(long)]
    pub optimize: bool,

    /// If provided, the final plan will be written to this file.
    #[arg(short = 'w', long = "write-plan")]
    pub plan_file: Option<PathBuf>,

    /// If the plan has times that cannot be written exactly as decimal numbers (e.g. 1/3), write them
    /// rounded to this number of decimals.
    ///
    /// Otherwise, they are written as exact fractions (e.g. `1/3`), which ape can read but which is not valid PDDL.
    #[arg(long = "approximate-plan", value_name = "DECIMALS")]
    pub approximate_plan: Option<u32>,

    /// If provided, the benchmark report will be written to a file in this directory.
    #[arg(short = 'r', long = "write-report")]
    pub report_dir: Option<PathBuf>,
}
#[derive(clap::Args, Debug, Clone)]
pub struct SolveFiniteOptions {
    /// Defines the maximum number of instances per action template.
    ///
    /// For instance, if set to 3, the resulting plan may have *at most* three instances
    /// of a `pick` action and at most 3 instances of a `drop` action.
    #[arg(short, long)]
    pub max_instances: u32,

    /// Maximum allowed runtime, in seconds.
    #[arg(short = 't', long = "timeout")]
    pub timeout_s: Option<f64>,

    /// Defines the objective to be minimized
    #[arg(short, long, num_args(0..))]
    pub objectives: Vec<Objective>,

    /// If set, the planner will try to find the optimal solution
    #[arg(long)]
    pub optimize: bool,

    /// If provided, the final plan will be written to this file.
    #[arg(short = 'w', long = "write-plan")]
    pub plan_file: Option<PathBuf>,

    /// If the plan has times that cannot be written exactly as decimal numbers (e.g. 1/3), write them
    /// rounded to this number of decimals.
    ///
    /// Otherwise, they are written as exact fractions (e.g. `1/3`), which ape can read but which is not valid PDDL.
    #[arg(long = "approximate-plan", value_name = "DECIMALS")]
    pub approximate_plan: Option<u32>,

    /// If provided, the benchmark report will be written to a file in this directory.
    #[arg(short = 'r', long = "write-report")]
    pub report_dir: Option<PathBuf>,
}

pub struct SolveFiniteArgs {
    pub optimize: bool,
    pub max_instances: u32,
    pub plan_file: Option<PathBuf>,
    pub deadline: Option<Instant>,
    /// Number of decimals to round the non-decimal times of the written plan to (see [`export::write_plan`]).
    pub approximate_plan: Option<u32>,
    /// If set, only plans whose objective value (in the integer units of the encoding) is
    /// at most this value are accepted.
    pub objective_upper_bound: Option<IntCst>,
}

pub struct SolveArgs {
    pub optimize: bool,
    pub min_depth: u32,
    pub max_depth: u32,
    pub plan_file: Option<PathBuf>,
    pub deadline: Option<Instant>,
    /// Number of decimals to round the non-decimal times of the written plan to (see [`export::write_plan`]).
    pub approximate_plan: Option<u32>,
}

pub struct PlanGenerationResult {
    pub solution: Option<SolutionPlan>,
    /// Objective value of the solution, in the integer units of the encoding
    /// (which may be scaled with respect to the metric value of the plan).
    pub encoded_objective: Option<IntCst>,
    pub status: export::SolveStatus,
    pub runtime: std::time::Duration,
    pub solver_stats: Stats,
    /// Metric value of all plans found, by order of discovery.
    /// Timestamps are relative to the start of the solving process.
    pub objective_history: Vec<IntermediateResult>,
}

impl PlanGenerationResult {
    pub fn trivial_unsat() -> Self {
        Self {
            solution: None,
            encoded_objective: None,
            status: export::SolveStatus::SolvedUnsat,
            runtime: Duration::ZERO,
            solver_stats: Stats::new(),
            objective_history: vec![],
        }
    }
    pub fn trivial_timeout() -> Self {
        Self {
            status: export::SolveStatus::Timeout,
            ..Self::trivial_unsat()
        }
    }

    /// Merge two results over two subproblems, where `next` was solved after `self`.
    ///
    /// The solution of `next` (if any) is assumed to be better than the one of `self`,
    /// which holds if `next` was solved with an upper bound on the objective (see [`solve_planning_problem`]).
    pub fn merge_split_solve(&mut self, next: PlanGenerationResult) {
        if next.solution.is_some() {
            self.solution = next.solution;
            self.encoded_objective = next.encoded_objective;
        }
        // timestamps of `next` are relative to its own start, which is when `self` stopped
        self.objective_history
            .extend(next.objective_history.into_iter().map(|mut res| {
                res.timestamp += self.runtime;
                res
            }));
        use aries_bench_data::SolveStatus::*;
        self.status = match (self.status, next.status) {
            (Timeout, SolvedUnsat) => Timeout,
            (SolvedUnsat, other) | (other, SolvedUnsat) => other,
            (SolvedSat, _) | (_, SolvedSat) => SolvedSat, // we have a solution but loose any optimality guarantee
            (Timeout, SolvedOpt) | (SolvedOpt, Timeout) => SolvedSat,
            (SolvedOpt, SolvedOpt) => SolvedOpt,
            (Timeout, Timeout) => Timeout,
        };
        self.runtime += next.runtime;
        self.solver_stats += next.solver_stats;
    }
}

impl Display for PlanGenerationResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "; status: {:?}", self.status)?;
        writeln!(f, "; runtime: {:.3}s", self.runtime.as_secs_f64())?;
        writeln!(f, "; num-conflicts: {}", self.solver_stats.num_conflicts)?;
        writeln!(f, "; num-decisions: {}", self.solver_stats.num_decisions)?;
        if let Some(plan) = self.solution.as_ref() {
            write!(f, "{plan}")?;
        }
        Ok(())
    }
}

/// Solves the planning problem by iterative deepening on the maximal number of instances of each action template.
///
/// Without optimization, stops at the first plan found.
/// With optimization, each depth is solved to optimality (or until the deadline), only accepting plans
/// strictly better than the best one found at previous depths. Since a depth allows all plans of the
/// previous ones, the final status is `SolvedOpt` only if the maximal depth was solved to optimality,
/// meaning that the plan is optimal among all plans with at most `max_depth` instances of each action.
pub fn solve_planning_problem(model: &Model, args: &SolveArgs) -> Res<PlanGenerationResult> {
    if args.optimize {
        // Note: without a deadline or a maximal depth, the search keeps deepening forever.
        ensure_single_metric(model)?;
    }
    let mut result = PlanGenerationResult::trivial_unsat();

    for depth in args.min_depth..=args.max_depth {
        if args.deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            result.merge_split_solve(PlanGenerationResult::trivial_timeout());
            println!("Deadline passed...");
            break;
        }
        println!("\n ------- Depth: {depth} -------\n");
        let subproblem_result = solve_finite_planning_problem(
            model,
            &SolveFiniteArgs {
                optimize: args.optimize,
                max_instances: depth,
                plan_file: args.plan_file.clone(),
                deadline: args.deadline,
                approximate_plan: args.approximate_plan,
                // only accept strictly better plans (the objective is integer in the encoding)
                objective_upper_bound: result.encoded_objective.map(|best| best - 1),
            },
        )?;
        result.merge_split_solve(subproblem_result);
        if result.solution.is_some() && !args.optimize {
            break; // not optimizing, stop immediately
        }
    }
    Ok(result)
}

/// Fails if the model does not have exactly one metric.
fn ensure_single_metric(model: &Model) -> Res<()> {
    if model.metrics.len() != 1 {
        return Message::error(format!(
            "Optimization requires exactly one metric but the problem has {}",
            model.metrics.len()
        ))
        .failed();
    }
    Ok(())
}

pub fn solve_finite_planning_problem(model: &Model, options: &SolveFiniteArgs) -> Res<PlanGenerationResult> {
    if options.optimize {
        ensure_single_metric(model)?;
    }
    // create a dummy plan with the appropriate number of actions
    // this is temporary a workaround to reuse the existing `optimize_plan` facilities
    let plan = SolutionPlan::empty();

    let start = Instant::now();
    let (mut solver, encoding, _sched) = encode_finite_planning_problem(model, &plan, options)?;

    let _encoding_time = start.elapsed().as_millis();

    let objective = encoding
        .objectives
        .first()
        .copied()
        .expect("no objective specified (no default)");

    // set the objective to a constant if we are not optimizing
    let solver_objective = if options.optimize { objective } else { 0.into() };

    let assumptions = match options.objective_upper_bound {
        None => vec![],
        Some(ub) => vec![objective.leq(ub)],
    };

    let mut objective_history = Vec::new();
    let mut export_error = None;
    let mut on_solution = |sol: &Solution| match encoding.plan(sol).export(model) {
        Ok(plan) => {
            println!("\n==== Plan (objective: {}) =====", plan.metrics.iter().format(" -- "));
            println!("{plan}\n");
            if let Some(value) = plan.metrics.first() {
                objective_history.push(IntermediateResult {
                    timestamp: start.elapsed(),
                    objective: value.to_f64().expect("objective value not representable as a float"),
                });
            }
        }
        Err(err) => {
            export_error.get_or_insert(err);
        }
    };

    let deadline = options.deadline.map(SearchLimit::Deadline).unwrap_or(SearchLimit::None);
    let result = solver.optimize(solver_objective, &mut on_solution, assumptions, deadline);
    if let Some(err) = export_error {
        return Err(err);
    }

    let (plan, encoded_objective) = if let Some(solution) = result.solution() {
        println!(
            "\n> Found {}solution:",
            if result.has_optimal() && options.optimize {
                "optimal "
            } else {
                ""
            }
        );
        let plan = encoding.plan(solution).export(model)?;
        println!("{plan}\n");
        export::write_plan(&plan, options.plan_file.as_deref(), options.approximate_plan)?;
        (Some(plan), objective.evaluate(solution))
    } else {
        println!("No solution !!!!");
        (None, None)
    };

    let res = PlanGenerationResult {
        runtime: start.elapsed(),
        status: match result {
            OptimizeResult::Opt(_sol) if options.optimize => SolveStatus::SolvedOpt,
            OptimizeResult::Opt(_sol) => SolveStatus::SolvedSat,
            OptimizeResult::Unsat => SolveStatus::SolvedUnsat,
            OptimizeResult::Timeout(Some(_)) => SolveStatus::SolvedSat,
            OptimizeResult::Timeout(None) => SolveStatus::Timeout,
        },
        solution: plan,
        encoded_objective,
        solver_stats: solver.get().stats.clone(),
        objective_history,
    };

    Ok(res)
}

fn encode_finite_planning_problem(
    model: &Model,
    plan: &SolutionPlan,
    options: &SolveFiniteArgs,
) -> Res<(ExplainableSolver<RelaxableConstraint>, Encoding, Sched)> {
    // TODO: make specific function.
    // - ability to specify explanations vocabulary via RelaxableConstraint (Tag), including removing (pre)conditions (like in domain repair).

    let num_free_instances_per_action =
        BTreeMap::from_iter(model.actions.iter().map(|a| (a.name.clone(), options.max_instances)));

    optimize_plan::encode_plan_optimization_problem(
        model,
        plan,
        num_free_instances_per_action,
        &optimize_plan::Options {
            relaxation: vec![
                optimize_plan::Relaxation::ActionPresence,
                optimize_plan::Relaxation::StartTime,
            ],
            objectives: vec![],     // unused, TODO: remove from parameters
            approximate_plan: None, // unused: no plan is written
        },
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use planx::pddl::{self, input::Input};

    const NEG_DOMAIN: &str = "(define (domain neg)
        (:requirements :strips :negative-preconditions)
        (:predicates (p) (q))
        (:action a :parameters () :precondition (not (p)) :effect (q)))";

    /// Status of solving the problem with at most 2 instances of each action.
    fn solve_status(domain: &str, problem: &str) -> SolveStatus {
        let domain = pddl::parse_pddl_domain(Input::from_string(domain)).unwrap();
        let problem = pddl::parse_pddl_problem(Input::from_string(problem)).unwrap();
        let mut model = pddl::build_model(&domain, &problem).unwrap();
        crate::set_metric(&mut model, &[Objective::PlanLength]).unwrap();
        let model =
            crate::preprocessing::preprocess_model(model, crate::preprocessing::DEFAULT_MODEL_TRANSFORMATIONS).unwrap();
        let args = SolveFiniteArgs {
            optimize: true,
            max_instances: 2,
            plan_file: None,
            deadline: None,
            approximate_plan: None,
            objective_upper_bound: None,
        };
        solve_finite_planning_problem(&model, &args).unwrap().status
    }

    /// The initial facts hold at the origin: they cannot be overridden by the closed world assumption at that time.
    #[test]
    fn initial_facts_hold_at_origin() {
        // `a` requires `(not (p))` but `p` is initially true and never deleted
        let pb = "(define (problem neg1) (:domain neg) (:init (p)) (:goal (q)))";
        assert_eq!(solve_status(NEG_DOMAIN, pb), SolveStatus::SolvedUnsat);

        // the goal `(not p)` does not hold initially and no action deletes `p`
        let pb = "(define (problem neg2) (:domain neg) (:init (p)) (:goal (not (p))))";
        assert_eq!(solve_status(NEG_DOMAIN, pb), SolveStatus::SolvedUnsat);

        // sanity checks: closed world assumption on facts absent from the initial state
        let pb = "(define (problem neg3) (:domain neg) (:init) (:goal (q)))";
        assert_eq!(solve_status(NEG_DOMAIN, pb), SolveStatus::SolvedOpt);
        let pb = "(define (problem neg4) (:domain neg) (:init (p)) (:goal (p)))";
        assert_eq!(solve_status(NEG_DOMAIN, pb), SolveStatus::SolvedOpt);
    }
}
