use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    time::Instant,
};

use aries_plan_engine::encode::{
    self,
    constraints::{ConditionConstraint, ReificationConstraint},
    encoding::{ActionInstance, Encoding, ObjectVar},
    tags::{ActionCondition, OperatorId, Tag, format_culprit_set},
    *,
};
use aries_solver::{
    core::{state::Evaluable, views::Boundable},
    lang::ModelView,
    prelude::*,
};
use derive_more::derive::Display;
use itertools::Itertools;

use aries_env_param::EnvParam;
use planx::preprocessing::analysis::{ActionTiming, NumericBounds};
use planx::{ActionRef, Duration, Goal, Model, Res, SimpleGoal, SolutionPlan, Sym, Type, errors::*};
use std::path::Path;
use timelines::{ConstraintID, IntExp, Sched, SymAtom, Task, Time, TimeItv, explain::ExplainableSolver};

pub type RelaxableConstraint = Tag;

/// If true (default), the borrows of actions (see [`planx::Transition`]) are encoded as a condition that excludes
/// the other conditions on the state variable, instead of a condition and an assignment effect.
static ENCODE_BORROWS: EnvParam<bool> = EnvParam::new("ARIES_APE_BORROWS", "true");

/// The borrows of the action that are encoded as such, as `(condition index, effect index)`.
///
/// All annotated borrows are encoded (unless disabled by `ARIES_APE_BORROWS=false`).
///
/// # Errors
/// If an annotated borrow does not satisfy the requirements of the encoding (see [`planx::Transition::borrow_requirements`]),
/// which denotes an invalid annotation of the model.
fn encoded_borrows(action: &planx::Action, model: &Model, bounds: &NumericBounds) -> Res<Vec<(usize, usize)>> {
    if !ENCODE_BORROWS.get() {
        return Ok(Vec::new());
    }
    let timing = ActionTiming::new(action, bounds);
    fn index<T>(elems: &[T], elem: &T) -> usize {
        elems.iter().position(|e| std::ptr::eq(e, elem)).unwrap()
    }
    (action.transitions(&model.env))
        .filter(|t| t.borrow)
        .map(|t| {
            t.borrow_requirements(action, &timing, &model.env)
                .map_err(|reason| encode::invalid_borrow(&t, model, reason))?;
            Ok((index(&action.conditions, t.condition), index(&action.effects, t.effect)))
        })
        .collect()
}

#[derive(clap::Args, Debug, Clone)]
pub struct Options {
    /// Relaxations allowed on the plan.
    #[arg(short, long, num_args(1..))]
    pub relaxation: Vec<Relaxation>,

    /// Overrides the metrics of the problem. If more than one is specified, the solver will do a lexicographic optimization.
    #[arg(short, long, num_args(0..))]
    pub objectives: Vec<Objective>,

    /// If the plan has times that cannot be written exactly as decimal numbers (e.g. 1/3), write them
    /// rounded to this number of decimals.
    ///
    /// Otherwise, they are written as exact fractions (e.g. `1/3`), which ape can read but which is not valid PDDL.
    #[arg(long = "approximate-plan", value_name = "DECIMALS")]
    pub approximate_plan: Option<u32>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, Display, PartialEq, PartialOrd, Eq, Ord)]
pub enum Relaxation {
    /// Allows actions to be removed from the plan (necessary for plan-length optimization)
    ActionPresence,
    /// Relax the start time of actions, allowing them to be reordered (necessary for makespan optimization).
    StartTime,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, Display, PartialEq, Eq, PartialOrd, Ord)]
pub enum Objective {
    /// Objectives stated in the model (useful to combine with an other metric)
    Original,
    /// Number of actions in the plan
    PlanLength,
    /// End time of the latest action
    Makespan,
}

pub fn optimize_plan(
    model: &Model,
    plan: &SolutionPlan,
    options: &Options,
    output_plan: Option<&Path>,
) -> Res<Option<SolutionPlan>> {
    let start = Instant::now();
    // Encode the planning problem into a constraint satisfaction problem
    let (mut solver, encoding, _sched) =
        encode_plan_optimization_problem(model, plan, Default::default(), options, false)?;
    let _encoding_time = start.elapsed().as_millis();

    // Pinning literals from previous phases; grows as objectives are solved
    let mut phase_assumptions: Vec<Lit> = vec![];
    let mut last_solution = None;

    let print_plan = |sol: &Solution| {
        println!(
            "==== Plan (objectives: {:?}) =====\n\n{}",
            encoding
                .objectives
                .iter()
                .map(move |o| o.evaluate(sol).unwrap())
                .format(" / "),
            encoding.plan(sol).export(model).unwrap()
        );
    };
    // Solve objectives lexicographically: each phase fixes the previous optimal values
    for objective in encoding.objectives.iter().copied() {
        // Minimize objective under normal constraints + previous pinnings
        let Some(sol) = solver.find_optimal(objective, &print_plan, phase_assumptions.as_slice()) else {
            println!("No solution !!!!");
            for mus in solver.muses() {
                let msg = format_culprit_set(Message::error("Invalid in all relaxation"), &mus, model, plan);
                println!("\n{msg}\n");
            }
            return Ok(None);
        };

        // Pin objective == opt_val for subsequent phases (upper + lower bound)
        let opt_val = sol.eval(objective).unwrap();
        phase_assumptions.push(objective.leq(opt_val)); // objective ≤ opt_val
        phase_assumptions.push(objective.geq(opt_val)); // objective ≥ opt_val
        last_solution = Some(sol);
    }

    if let Some(solution) = last_solution {
        println!("> Found optimal solution\n");
        print_plan(&solution);
        let plan = encoding.plan(&solution).export(model)?;
        crate::export::write_plan(&plan, output_plan, options.approximate_plan)?;

        Ok(Some(plan))
    } else {
        Ok(None)
    }
}

fn build_objective(
    objective: &planx::Metric,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<LinTerm> {
    Ok(match *objective {
        planx::Metric::Minimize(expr_id) => {
            let lin_obj = reify_expression(expr_id, Some(sched.horizon), model, sched, bindings, encoding)?;
            flatten_expression(lin_obj, sched, bindings)
        }
        planx::Metric::Maximize(_) => {
            return Message::error(
                "unsupported maximization metric: it should have been turned into a minimization one by the \
                 `OnlyMinimizeMetrics` transformation (`planx::preprocessing::only_minimize_metrics`)",
            )
            .failed();
        }
    })
}

/// Creates a variable for a parameter with a given type and scope.
fn create_param_variable(var_name: &Sym, var_type: &Type, scope: Lit, sched: &mut Sched) -> Res<SymAtom> {
    let Type::User(var_type) = var_type else {
        return var_name.todo("Unsupported parameter type").failed();
    };
    let Some(var_type) = var_type.to_single_type() else {
        return var_name.todo("Unsupported parameter type (union type)").failed();
    };
    let type_bounds = sched
        .objects
        .domain_of_type(var_type.name.as_str())
        .ok_or_else(|| var_type.name.invalid("Could not determine the domain of this type."))?;
    let var: SymAtom = sched
        .model
        .new_optional_ivar(type_bounds.first, type_bounds.last, scope, var_name)
        .into();
    Ok::<_, Message>(var)
}

/// Encodes a plan optimization problem into a solver that can be used for producing solutions.
///
/// - `lifted_plan`: a plan, specifying actions that must appear in the solution. `options.relaxation` allows setting what is allowed to changed
///   (reordering, changing parameters, removing actions, ...)
/// - `free_actions`specifies, of each action template, how many instances is the solver allowed to insert (in addition to the ones in the plan)
/// - `support_relaxation`: ensures that the encoding support explanation, e.g., identifying that the problem is unsatisfiable due to the presence
///   of a particular condition. This typically needed for plan validation to explain why a plan is invalid. Enable this option may increase the size
///   of the problem substantially.
pub fn encode_plan_optimization_problem(
    model: &Model,
    plan: &SolutionPlan,
    free_actions: BTreeMap<ActionRef, u32>,
    options: &Options,
    support_explanation: bool,
) -> Res<(ExplainableSolver<RelaxableConstraint>, Encoding, Sched)> {
    // the solver only supports integers
    planx::preprocessing::check_integer_model(model)?;

    let mut encoding = Encoding::new();

    // build encoding of all objects: associates each object to a int value and each type to a range of values
    let objs = types(model);
    let fluents = fluents(model, &objs)?;
    let object_decoder = objs.decoder();
    let mut sched = timelines::Sched::new(1, objs, fluents);

    let global_scope = Scope::global(&sched);

    // associates each operation of the plan to its scope (binding of parameters, start/end, ...)
    let mut operations_scopes = Vec::with_capacity(plan.operations.len());

    // initial processing of all operations in the plan
    // we create its scope (binding of timepoints, params, ...) and process its conditions
    // Effects are deferred to a later point
    for (op_id, op) in plan.operations.iter().enumerate() {
        // corresponding action in the model
        let a = model
            .actions
            .get_action(&op.action_ref)
            .ok_or_else(|| op.action_ref.invalid("cannot find corresponding action"))?;

        // building a scope object so that downstream methods can find the value to replace the actions params/start/end/prez with
        let mut args = im::OrdMap::new();
        for (param, object) in a.parameters.iter().zip(op.arguments.iter()) {
            // ground parameter, get the corresponding object constant
            let arg = sched
                .objects
                .object_atom(object.name().as_str())
                .ok_or_else(|| object.name().invalid("unknown object"))?;

            // add argument to the bindings
            args.insert(param.name(), arg);
        }
        let presence = if options.relaxation.contains(&Relaxation::ActionPresence) {
            sched.model.new_optional_bool_var(Lit::TRUE)
        } else {
            Lit::TRUE
        };
        let start = if options.relaxation.contains(&Relaxation::StartTime) {
            sched.new_opt_timepoint(presence)
        } else if let Some(start) = op.start.as_integer() {
            Time::from(start)
        } else {
            return op
                .invalid("Non-integer start time. Consider using 'intify' preprocessing step.")
                .failed();
        };
        let Some(duration) = op.duration.as_integer() else {
            return op
                .invalid("Non-integer duration. Consider using 'intify' preprocessing step.")
                .failed();
        };
        let end = start + duration;

        // record a task in `Sched` which
        //  - gives a task id (use by the condition enforcement constraints to enforce mutex conditions)
        //  - make the scheduler aware of the tasks when computing the makespan.
        let task_id = sched.add_task(Task {
            name: op.action_ref.to_string(),
            start,
            end,
            args: args.iter().map(|(_, &term)| term).collect(),
            presence,
        });
        let bindings = Scope {
            start,
            end,
            presence,
            args,
            source: Some(task_id),
        };
        // add the action to the encoding so we can retrieve it later
        encoding.add_action(ActionInstance {
            action_ref: a.name.clone(),
            prez: bindings.presence,
            start: bindings.start,
            end: bindings.end,
            arguments: a
                .parameters
                .iter()
                .map(|param| ObjectVar::new(bindings.args[param.name()], &object_decoder))
                .collect(),
        });

        // store the scopes, we will need them when processing the effects
        operations_scopes.push((a, bindings, OperatorId::FromPlan(op_id)));
    }

    // create all free actions. These will be pushed to `operation_scopes` and after this step will be indistinguishable from actions in the plan.
    for (action_name, n) in free_actions {
        for instance in 0..n {
            let a = model
                .actions
                .get_action(&action_name)
                .ok_or_else(|| action_name.invalid("cannot find corresponding action"))?;

            // free actions are optional
            let presence = sched.model.new_optional_bool_var(Lit::TRUE);

            // building a scope object so that downstream methods can find the value to replace the actions params/start/end/prez with

            // Create all arguments, that shared the same scope `presence` as the action
            let mut args = im::OrdMap::new();
            for param in a.parameters.iter() {
                let arg = create_param_variable(param.name(), param.tpe(), presence, &mut sched)?;
                args.insert(param.name(), arg);
            }
            let start = sched.new_opt_timepoint(presence);
            let task_id = sched.tasks.next_task_id();
            let duration_evaluation_scope = Scope {
                start,
                end: start,
                presence,
                args: args.clone(),
                source: Some(task_id),
            };
            let duration: IntExp = match a.duration {
                Duration::Instantaneous => 0.into(),
                Duration::Fixed(dur) => encode::reify_expression(
                    dur,
                    Some(TimeItv::at(start)),
                    model,
                    &mut sched,
                    &duration_evaluation_scope,
                    &mut encoding,
                )?,
                _ => {
                    return a.name.todo("Unsupported non-fixed-duration action").failed();
                }
            };
            let end = if let Ok(cst_dur) = IntCst::try_from(duration.clone()) {
                start + cst_dur
            } else {
                let end = sched.new_opt_timepoint(presence);
                sched.add_constraint(eq(duration + start, end).scoped(presence));
                end
            };

            // record a task in `Sched` which
            //  - gives a task id (use by the condition enforcement constraints to enforce mutex conditions)
            //  - make the scheduler aware of the tasks when computing the makespan.
            let task_id2 = sched.add_task(Task {
                name: a.name.to_string(),
                start,
                end,
                args: args.iter().map(|(_, &term)| term).collect(),
                presence,
            });
            debug_assert_eq!(task_id, task_id2);
            let bindings = Scope {
                start,
                end,
                presence,
                args,
                source: Some(task_id),
            };
            // add the action to the encoding so we can retrieve it later
            encoding.add_action(ActionInstance {
                action_ref: a.name.clone(),
                prez: bindings.presence,
                start: bindings.start,
                end: bindings.end,
                arguments: a
                    .parameters
                    .iter()
                    .map(|param| ObjectVar::new(bindings.args[param.name()], &object_decoder))
                    .collect(),
            });

            // store the scopes, we will need them when processing the effects
            operations_scopes.push((
                a,
                bindings,
                OperatorId::FreeInsertion {
                    action_name: a.name.clone(),
                    instance,
                },
            ));
        }
    }

    // borrows of each action template, as (condition index, effect index)
    let bounds = NumericBounds::new(model);
    let borrows: BTreeMap<&Sym, Vec<(usize, usize)>> = (model.actions.iter())
        .map(|a| Ok((&a.name, encoded_borrows(a, model, &bounds)?)))
        .collect::<Res<_>>()?;

    for (a, bindings, op_id) in &operations_scopes {
        let action_borrows = &borrows[&a.name];
        // for each condition, create a constraint stating it should hold. The constraint is tagged so we can later deactivate it
        for (cond_id, c) in a.conditions.iter().enumerate() {
            let constraint = match action_borrows.iter().find(|(ci, _)| *ci == cond_id) {
                Some(&(_, eff_id)) => {
                    let borrow = a.transition_of_effect(&a.effects[eff_id], &model.env).unwrap();
                    borrow_to_constraint(&borrow, model, &mut sched, bindings, &mut encoding)?
                }
                None => condition_to_constraint(c.interval, c.cond, model, &mut sched, bindings, &mut encoding)?,
            };
            // update the required values if requested by caller
            constraint.add_required_values(&mut encoding.required_values, model, &sched);

            let cid = sched.add_constraint(constraint);
            encoding.constraints_tags.insert(
                cid,
                Tag::Support {
                    operator_id: op_id.clone(),
                    cond: ActionCondition {
                        action: a.name.clone(),
                        condition_id: cond_id,
                    },
                },
            );
        }
    }

    // for each goal, add a constraint stating it must hold (the constraint is tagged but not relaxed for domain repair)
    for (gid, x) in model.goals.iter().enumerate() {
        let constraint = parse_goal(x, model, &mut sched, &global_scope, &mut encoding)?;
        constraint.add_required_values(&mut encoding.required_values, model, &sched);
        let cid = sched.add_constraint(constraint);
        encoding.constraints_tags.insert(cid, Tag::EnforceGoal(gid));
    }

    for pref in model.preferences.iter() {
        assert!(pref.universal_quantification.is_empty());
        // parse the goal into an equivalent expression
        let pref_satisfied = parse_goal(&pref.goal, model, &mut sched, &global_scope, &mut encoding)?;

        // reify the expression into a literal that is true iff the preference is satisfied
        let reification = sched.model.new_bvar(&pref.name).true_lit();
        let constraint = ReificationConstraint {
            reification,
            constraint: pref_satisfied,
        };

        constraint.add_required_values(&mut encoding.required_values, model, &sched);
        sched.add_constraint(constraint);

        // record the association of the preference with the literal
        encoding
            .preferences
            .entry(pref.name.to_string())
            .or_default()
            .push(reification);
    }

    // enforce all elements of the initial state as effects
    for x in &model.init {
        let eff = convert_effect(x, model, &mut sched, &global_scope, &mut encoding)
            .with_info(|| model.env.node(x).info("when processing"))?;
        sched.add_effect(eff);
    }

    for (a, bindings, _op_id) in &operations_scopes {
        // vec to accumulate all effects of the action.
        // these will then be post-processed to match the set-based semantics of PDDL (add-after-delete, ...)
        let mut action_effects = Vec::with_capacity(16);
        // store the effects on predicates independently at first because they will need post-processing
        let mut predicate_action_effects = Vec::with_capacity(16);

        // add an effect to the scheduling problem for each effect in the action template
        // the presence of the effect is controlled by the global enabler of the effect in the template
        for (eff_id, x) in a.effects.iter().enumerate() {
            if borrows[&a.name].iter().any(|(_, e)| *e == eff_id) {
                // the effect of a borrow is encoded with its condition
                continue;
            }
            let eff = convert_effect(x, model, &mut sched, bindings, &mut encoding)?;
            // store the effect either in the global pool or in the predicate specific one
            let is_predicate = model
                .env
                .fluents
                .get(x.effect_expression.state_variable.fluent)
                .return_type
                == planx::Type::Bool;
            if is_predicate {
                predicate_action_effects.push(eff);
            } else {
                action_effects.push(eff);
            }
        }

        // post process the effects on predicates to align them with PDDL semantics
        let predicate_action_effects = convert_to_pddl_set_semantics(predicate_action_effects, &mut sched);

        // merge the post-processed effects on predicate in the global effect set
        action_effects.extend(predicate_action_effects);
        for eff in action_effects {
            sched.add_effect(eff);
        }
    }

    // Build all objectives
    for obj in &model.metrics {
        let obj = build_objective(obj, model, &mut sched, &global_scope, &mut encoding)?;
        encoding.add_objective(obj);
    }

    // set all default negative value
    // The function attempts to only put those that may be useful, based on the required values
    // Important: this MUST be done last so we have already identified all values that may be required (inside conditions, effect values, goals...)
    add_closed_world_negative_effects(&encoding.required_values, model, &mut sched);

    // gather all free actions, grouped by action template
    let equiv = operations_scopes
        .iter()
        .filter_map(|(_, scope, id)| match id {
            OperatorId::FromPlan(_) => None,
            OperatorId::FreeInsertion { action_name, .. } => {
                scope.source.map(move |task_id| (action_name.clone(), task_id))
            }
        })
        .into_group_map();
    // For each action template, take the IDs of its free instances. Those are interchangeable (nothing differentiates them beside variable names)
    let equiv = equiv
        .values()
        .map(|class| BTreeSet::from_iter(class.iter().copied()))
        .sorted() // to make outcome deterministic
        .collect_vec();
    // Add symmetry breaking constraint over the equivalent actions
    sched.add_constraint(timelines::constraints::symmetry::SymmetryBreaking::new(
        timelines::constraints::symmetry::SymmetryBreakingKind::default(),
        equiv,
    ));
    sched.add_constraint(timelines::constraints::grounding::TasksUnifyWithGrounding::new());

    // to support explanation, we need to provide the solver the mapping from constraint id to composite
    // constraints (represented by a `Tag` stating for instance that this corresponds to the i^th goal enforcement).
    let tags = encoding.constraints_tags.clone();
    let relaxations = |cid: ConstraintID| {
        if support_explanation {
            tags.get(&cid).cloned()
        } else {
            // no need for explanation, setting everything to None will
            // make the constraint compulsory and enforced at the root of the solver
            None
        }
    };
    Ok((sched.explainable_solver(relaxations), encoding, sched))
}

/// Parses a goal (possibly quantified) into an equivalent expression
pub fn parse_goal(
    goal: &Goal,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<ConditionConstraint> {
    if !goal.universal_quantification.is_empty() {
        return model
            .env
            .node(goal)
            .todo("Unsupported universal quantification")
            .failed();
    }
    parse_simple_goal(&goal.goal_expression, model, sched, bindings, encoding).when_processing(model.env.node(goal))
}

/// Parses a quantifier-free goal into an equivalent expression
pub fn parse_simple_goal(
    goal: &SimpleGoal,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<ConditionConstraint> {
    match goal {
        planx::SimpleGoal::HoldsDuring(time_interval, expr_id) => {
            condition_to_constraint(*time_interval, *expr_id, model, sched, bindings, encoding)
        }
        _ => Message::error("Unsupported complex goal").failed(),
    }
}
