use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use aries_bench_data::IntermediateResult;
use aries_eossp::eossp::*;
use aries_solver::{prelude::*, solver::Exit};
use clap::{Parser, Subcommand};

/// Analyze an EOSSP instance.
#[derive(Parser, Debug)]
pub struct AnalyzeArgs {
    /// EOSSP instance.
    #[arg(value_name = "FILE")]
    pub instance: PathBuf,
}

/// Solve an EOSSP instance.
#[derive(Parser, Debug)]
pub struct SolveArgs {
    /// EOSSP instance.
    #[arg(value_name = "FILE")]
    pub instance: PathBuf,

    /// Maximum runtime in seconds.
    #[arg(short, long)]
    pub timeout: Option<u32>,

    /// Disable energy constraints.
    #[arg(short, long)]
    pub no_energy: bool,

    /// Save run results in the given directory.
    #[arg(short, long)]
    report: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Analyze(AnalyzeArgs),
    Solve(SolveArgs),
}

/// EOSSP solver using Aries.
#[derive(Parser, Debug)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

pub fn make_sequence(solution: &Solution, task_vars: &Vec<TaskVar>) -> Vec<usize> {
    let mut sequence = Vec::new();
    for task_var in task_vars {
        if solution.entails(task_var.presence) {
            sequence.push(task_var.id);
        }
    }
    sequence.sort_by_key(|i| solution.lb(task_vars[*i].start));
    sequence
}

pub fn solve(args: &SolveArgs) -> anyhow::Result<()> {
    let deadline = args
        .timeout
        .map(|duration| SearchLimit::Deadline(Instant::now() + Duration::from_secs(duration as u64)))
        .unwrap_or(SearchLimit::None);

    let start_time = std::time::Instant::now();

    let instance = Instance::read(&args.instance);

    // let lower_bound = (args.lower_bound.unwrap_or(0)).max(pb.makespan_lower_bound() as u32);
    // println!("Initial lower bound: {lower_bound}");

    let mut model = Model::new();

    let encoding = Encoding::new(&mut model, &instance, !args.no_energy);

    let mut solver = Solver::new(model);
    // let mut solver = search::get_solver(solver, &args.search, &encoding);
    let mut history: Vec<IntermediateResult> = Default::default();

    let mut best = Option::None;
    let result = solver.maximize_with_callback(
        encoding.num_observations,
        |obj, sol| {
            println!("New solution with objective: {}", obj);
            history.push(IntermediateResult {
                timestamp: start_time.elapsed(),
                objective: obj as i64,
                solution: make_sequence(sol, &encoding.task_vars),
            });
            best = Some(sol.clone());
        },
        deadline,
    );
    solver.print_stats();
    println!();

    let status = match result {
        Ok(Some((obj, solution))) => {
            let optimum = solution.value_of(encoding.num_observations).unwrap();
            assert_eq!(obj, optimum); // sanity check
            println!("> OPTIMAL (cost: {optimum})");

            // if let Some(expected) = args.expected_makespan {
            //     assert_eq!(
            //         optimum as u32, expected,
            //         "The makespan found ({optimum}) is not the expected one ({expected})"
            //     );
            // };
            println!(
                "XX\t{}\t{}\t{}",
                args.instance.to_str().unwrap(),
                optimum,
                start_time.elapsed().as_secs_f64()
            );
            aries_bench_data::SolveStatus::SolvedOpt
        }
        Ok(None) => {
            println!("> UNSATISFIABLE");
            // assert!(args.expected_makespan.is_none(), "Expected a valid solution");
            aries_bench_data::SolveStatus::SolvedUnsat
        }
        Err(Exit::Interrupted) => match best.as_ref() {
            Some(sol) => {
                let best_cost = sol.value_of(encoding.num_observations).unwrap();
                println!("> TIMEOUT (best solution cost {best_cost})");
                aries_bench_data::SolveStatus::Timeout
            }
            None => {
                println!("> TIMEOUT (no solution found)");
                aries_bench_data::SolveStatus::Timeout
            }
        },
    };

    // if let Some(solution) = best.as_ref() {
    //     // export the solution to file if specified
    //     export(solution, &pb, &encoding, args.output.as_ref());
    // }

    if let Some(report_dir) = args.report.as_ref() {
        let problem = aries_bench_data::Problem {
            name: args.instance.to_str().unwrap().into(),
            timeout: args
                .timeout
                .map(|t| Duration::from_secs(t as u64))
                .unwrap_or(Duration::MAX),
            flags: Default::default(),
        };

        let model_type = if args.no_energy { "none" } else { "before" };

        let problem = problem.with_flag("model", model_type);

        // if let Some(lb) = args.lower_bound {
        //     problem.flags.insert("lb".to_string(), lb.to_string());
        // }

        // if let Some(ub) = args.upper_bound {
        //     problem.flags.insert("ub".to_string(), ub.to_string());
        // }

        let result = aries_bench_data::SolveResult {
            problem,
            status,
            runtime: start_time.elapsed(),
            objective_value: best.map(|sol| sol.value_of(encoding.num_observations).unwrap() as i64),
            metrics: Default::default(),
            history,
        }
        .with_metric(
            aries_bench_data::SolverMetric::NumConflicts,
            solver.stats.num_conflicts as f64,
        )
        .with_metric(
            aries_bench_data::SolverMetric::NumDecisions,
            solver.stats.num_decisions as f64,
        )
        .with_metric(
            aries_bench_data::SolverMetric::NumDomUpdates,
            solver.stats.num_dom_updates as f64,
        );

        result.save_to_dir(report_dir.to_str().unwrap())?;
    }

    println!("TOTAL RUNTIME: {:.6}", start_time.elapsed().as_secs_f64());
    Ok(())
}

pub fn analyze(args: &AnalyzeArgs) -> anyhow::Result<()> {
    let instance = Instance::read(&args.instance);

    let triangle_info = TriangleInfo::new(&instance);

    let json = serde_json::to_string(&triangle_info).unwrap();
    println!("{json}");

    Ok(())
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).init();

    let args = Args::parse();

    match args.command {
        Command::Solve(solve_args) => solve(&solve_args),
        Command::Analyze(analyze_args) => analyze(&analyze_args),
    }

    // let instance = Instance::read(&args.instance);

    // // println!("{:?}", instance);
    // // println!("----------");

    // let mut model = Model::new();
    // let encoding = Encoding::new(&mut model, &instance);

    // println!("----------");

    // let mut solver = Solver::new(model);
    // let result = solver.maximize(encoding.num_observations, SearchLimit::None);

    // let (objective, solution) = result.expect("error while solving").expect("unsat");

    // for task_var in &encoding.task_vars {
    //     let present = solution.entails(task_var.presence);
    //     if present {
    //         let start = solution.lb(task_var.start);
    //         let end = start + task_var.duration;

    //         // Solution already set all variables to lower bound
    //         // TODO: find a way to use upper bound
    //         let energy_at_start = solution.ub(task_var.energy_at_start);
    //         let energy_at_end = solution.ub(task_var.energy_at_end);

    //         println!(
    //             "T{} [{} - {}] ({} - {})",
    //             task_var.id, start, end, energy_at_start, energy_at_end
    //         );
    //     } else {
    //         println!("T{} *", task_var.id);
    //     }
    // }

    // println!("----------");
    // println!("Objective: {objective}");
    // println!("Duration: {}", solver.stats.solve_time.as_secs_f64());

    // Ok(())
}
