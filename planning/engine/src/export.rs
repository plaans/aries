use std::path::Path;

use planx::SolutionPlan;

use planx::Res;

use crate::generate::PlanGenerationResult;

pub type SolveStatus = aries_bench_data::SolveStatus;
pub type ReportMetadata = aries_bench_data::Problem;
pub type Report = aries_bench_data::SolveResult;

impl PlanGenerationResult {
    /// Generates a report in the format of `aries-bench`
    pub fn generate_report(&self, metadata: ReportMetadata) -> Report {
        Report {
            problem: metadata,
            status: self.status,
            runtime: self.runtime,
            objective_value: self
                .solution
                .as_ref()
                .and_then(|sol| sol.metrics.first())
                .map(|obj| obj.to_f64().unwrap()),
            metrics: Default::default(),
            objective_history: self.objective_history.clone(),
        }
        .with_metric(
            aries_bench_data::SolverMetric::NumConflicts,
            self.solver_stats.num_conflicts as f64,
        )
        .with_metric(
            aries_bench_data::SolverMetric::NumDecisions,
            self.solver_stats.num_decisions as f64,
        )
        .with_metric(
            aries_bench_data::SolverMetric::NumDomUpdates,
            self.solver_stats.num_dom_updates as f64,
        )
    }
}

/// Writes the plan to `file` (if any).
///
/// The PDDL plan format only allows decimal numbers. If some times of the plan cannot be written exactly as
/// decimals, they are rounded to `approximate_decimals` decimals if given (see [`SolutionPlan::with_decimal_times`]),
/// or written as exact fractions otherwise.
pub(crate) fn write_plan(plan: &SolutionPlan, file: Option<&Path>, approximate_decimals: Option<u32>) -> Res<()> {
    let Some(file) = file else {
        return Ok(());
    };
    if plan.has_decimal_times() {
        return plan.write_to_file(Some(file));
    }
    match approximate_decimals {
        Some(decimals) => {
            println!(
                "The plan has times that are not decimal numbers: they are rounded to {decimals} decimals in {}",
                file.display()
            );
            plan.with_decimal_times(decimals)?.write_to_file(Some(file))
        }
        None => {
            println!(
                "WARNING: the plan has times that are not decimal numbers: they are written as fractions in {}, which is not valid PDDL (see --approximate-plan)",
                file.display()
            );
            plan.write_to_file(Some(file))
        }
    }
}

pub(crate) fn export_report_to_dir(report_dir: &Path, report: Report) -> Res<()> {
    report
        .save_to_dir(&report_dir.to_string_lossy())
        .map_err(|e| planx::Message::error(format!("{e}")))
}
