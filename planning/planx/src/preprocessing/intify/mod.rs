//! Conversion of a model with real-valued numbers into an equivalent one where all values are integers.
//!
//! Each numeric fluent `x` is replaced by `s_x * x` where `s_x` is the smallest integer such that all values
//! that `x` may take are integers once scaled. Time is scaled similarly, and all expressions are rewritten accordingly.
//!
//! The scalings are determined by an analysis ([`NumericPrecision`]) that over-approximates the set of values each
//! expression may take as the integer multiples of some rational `unit`. If this analysis cannot conclude
//! (e.g. a division by a fluent whose values are unknown), the transformation fails rather than produce a model
//! with non-integer values.
//!
//! Rewritten expressions may contain divisions (e.g. `(3 * x) / 2`) that are *exact* in all reachable states.
//! This is notably the case for divisions in the original model, `n / d` being rewritten into `(a * n) / (b * d)`
//! where `a` and `b` make both operands integer.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use itertools::Itertools;
use smallvec::smallvec;

use crate::{
    precision::NumericPrecision,
    preprocessing::{
        Transformation,
        analysis::{children, expression_roots},
    },
    *,
};

type SvPrecisions = RequiredScaling;
type Scaling = u64;

type ReachableValues = NumericPrecision;

/// Maximum number of passes over the model when analysing the values of fluents.
/// Not reaching a fixed point after this number of passes typically indicates an infinite sequence of
/// precisions (e.g. `x := x / 2`).
const MAX_ANALYSIS_PASSES: usize = 32;

#[derive(Default, Clone, PartialEq)]
struct RequiredScaling {
    fluents: BTreeMap<FluentId, ReachableValues>,
    time: ReachableValues,
}
impl RequiredScaling {
    fn insert(&mut self, fluent: FluentId) {
        assert!(!self.fluents.contains_key(&fluent));
        self.fluents.insert(fluent, Default::default());
    }

    fn add_possible_assignment(&mut self, fluent: FluentId, value: impl Into<ReachableValues>) {
        self.fluents.get_mut(&fluent).unwrap().union(value.into());
    }
    fn add_possible_increase(&mut self, fluent: FluentId, value: impl Into<ReachableValues>) {
        self.fluents.get_mut(&fluent).unwrap().combine_additive(value.into());
    }
    fn add_possible_duration(&mut self, value: impl Into<ReachableValues>) {
        self.time.combine_additive(value.into());
    }

    /// Returns an error if any of the scalings is not representable.
    fn check_representable(&self, env: &Environment) -> Res<()> {
        for (fluent, prec) in &self.fluents {
            if prec.scaling().is_none() {
                let name = env.fluents.get(*fluent).name();
                return Message::error(format!("The scaling required for fluent `{name}` overflows.")).failed();
            }
        }
        if self.time.scaling().is_none() {
            return Message::error("The scaling required for time overflows.").failed();
        }
        Ok(())
    }

    fn fluent_precisions(&self) -> impl Iterator<Item = (FluentId, Scaling)> {
        self.fluents
            .iter()
            .map(|(f, s)| (*f, s.scaling().expect("checked representable")))
    }

    fn get(&self, fluent: FluentId) -> Option<ReachableValues> {
        self.fluents.get(&fluent).copied()
    }

    /// Scaling factor applied to the fluent (`None` if the fluent is not numeric).
    fn precision_of_fluent(&self, fluent: FluentId) -> Option<Scaling> {
        self.fluents
            .get(&fluent)
            .map(|s| s.scaling().expect("checked representable"))
    }

    /// Scaling factor applied to time.
    fn time_scaling(&self) -> Scaling {
        self.time.scaling().expect("checked representable")
    }

    /// True if no required scaling is required for fluents or time.
    /// Some expression may still need it though (e.g. a goal `x <= 1.7`)
    fn fix_point(&self) -> bool {
        self.fluent_precisions().all(|(_fluent, scaling)| scaling == 1) && self.time_scaling() == 1
    }
}

pub fn convert_reals_to_int(model: &Model) -> Res<Model> {
    // println!("==== Original Model ====");
    // println!("{model}");
    println!("Converting reals to int...");

    let mut model = model.clone();

    for iter in 0.. {
        // compute by how much fluents need to be scaled to be integer
        let scalings = compute_required_fluent_scalings(&model)?;

        if scalings.fix_point() && iter > 0 {
            // only break after a full path because reals may appear in e.g. goals and still need to be eliminated
            break;
        }
        for (fid, prec) in scalings.fluent_precisions() {
            if prec != 1 {
                println!("  {} *= {}", model.env.fluents.get(fid).name(), prec);
            }
        }
        println!("  time-scale *= {}", scalings.time_scaling());

        if iter > 3 {
            return Message::error("Could not remove all non-integer values in model.").failed();
        }

        // build a new model with everything scaled
        model = build_new_model(model, &scalings)?;
    }

    // all numeric values are now integers: reflect it in the types of the model
    for (_, fluent) in model.env.fluents.iter_mut() {
        if fluent.return_type == Type::REAL {
            fluent.return_type = Type::INT;
        }
    }
    model.env.set_discrete_time();
    let roots = expression_roots(&model).into_iter().map(|(e, _)| e).collect_vec();
    model.env.retype(roots)?;
    check_integer_model(&model).map_err(|err| err.title("Internal error: the converted model is not integer"))?;

    Ok(model)
}

/// Checks that all numeric values of the model are integers, as witnessed by the types of its fluents and expressions.
/// This is typically the case after applying [`convert_reals_to_int`].
pub fn check_integer_model(model: &Model) -> Res<()> {
    let hint = "Only integer values are supported (consider applying the `intify` transformation).";
    for fluent in model.env.fluents.iter() {
        if fluent.return_type == Type::REAL {
            return Err(fluent
                .name()
                .invalid(format!("This fluent may take non-integer values. {hint}")));
        }
    }
    let mut visited = HashSet::new();
    let mut stack = expression_roots(model).into_iter().map(|(e, _)| e).collect_vec();
    while let Some(e) = stack.pop() {
        if visited.insert(e) {
            let node = model.env.node(e);
            if node.tpe() == &Type::REAL {
                return Err(node.invalid(format!("This expression may take non-integer values. {hint}")));
            }
            stack.extend(children(e, &model.env));
        }
    }
    for delay in time_delays(model) {
        if !delay.is_integer() {
            return Message::error(format!("Non-integer delay ({delay}). {hint}")).failed();
        }
    }
    Ok(())
}

/// Precision required to represent all timestamps of the model, as computed by the first round of
/// [`convert_reals_to_int`]: the time unit of the integer model divides `1 / precision.scaling()`.
///
/// Returns `None` if the precision cannot be determined.
pub(crate) fn temporal_precision(model: &Model) -> Option<NumericPrecision> {
    compute_required_fluent_scalings(model)
        .ok()
        .map(|scalings| scalings.time)
}

/// Looks at all values assigned/added to each numeric fluent to find out what values it can get.
///
/// As the values of a fluent may depend on the values of other fluents, this is iterated until a fixed point is reached.
fn compute_required_fluent_scalings(model: &Model) -> Res<SvPrecisions> {
    // initialize scaling to default value
    let mut scalings: SvPrecisions = Default::default();
    scalings.time.union(model.required_temporal_precision);
    for delay in time_delays(model) {
        scalings.add_possible_duration(delay);
    }
    for (fid, f) in model.env.fluents.iter_with_id() {
        match f.return_type {
            Type::Real | Type::Int(_) => {
                scalings.insert(fid);
            }
            _ => continue,
        }
    }

    for _ in 0..MAX_ANALYSIS_PASSES {
        let previous = scalings.clone();
        // characterize the range of values that can be reached by fluents
        // Since a value only change through an effect (initial or in action) we only need
        // to characterize those
        for eff in &model.init {
            update_precision_required_by_effect(eff, model, &mut scalings)?;
        }
        for act in model.actions.iter() {
            for eff in &act.effects {
                update_precision_required_by_effect(eff, model, &mut scalings)?;
            }
            let durations: &[ExprId] = match act.duration {
                Duration::Fixed(dur) => &[dur],
                Duration::Bounded(lb, ub) => &[lb, ub],
                Duration::Instantaneous | Duration::Subtasks => &[],
            };
            for &dur in durations {
                let prec = precision_of_expression(dur, &model.env, &scalings)?;
                scalings.add_possible_duration(prec);
            }
        }
        if scalings == previous {
            scalings.check_representable(&model.env)?;
            return Ok(scalings);
        }
    }
    Message::error(
        "Could not determine the precision of numeric fluents (the values of a fluent may become infinitely precise, e.g., if it is repeatedly divided).",
    )
    .failed()
}

fn build_new_model(mut model: Model, scaling_factors: &SvPrecisions) -> Res<Model> {
    let time_scaling = scaling_factors.time_scaling();

    // the bounds of integer fluents must be scaled with their values
    for (fid, fluent) in model.env.fluents.iter_mut() {
        if let (Type::Int(bounds), Some(scaling)) = (&mut fluent.return_type, scaling_factors.precision_of_fluent(fid))
        {
            let scale = |bound: &mut Option<IntValue>| -> Res<()> {
                if let Some(b) = bound {
                    *b = i64::try_from(scaling)
                        .ok()
                        .and_then(|s| b.checked_mul(s))
                        .ok_or_else(|| fluent.name.invalid("Overflow when scaling the bounds of this fluent"))?;
                }
                Ok(())
            };
            scale(&mut bounds.0)?;
            scale(&mut bounds.1)?;
        }
    }
    // Numeric expressions that have been scaled. A numeric expression may not be scaled twice as the scaling is done in place.
    let mut scaled = HashSet::new();

    for eff in &mut model.init {
        apply_scaling_to_effect(eff, &mut model.env, scaling_factors, &mut scaled)?;
    }
    for act in model.actions.iter_mut() {
        for eff in &mut act.effects {
            apply_scaling_to_effect(eff, &mut model.env, scaling_factors, &mut scaled)?;
        }
        for cond in act.conditions.iter_mut() {
            scale_interval(&mut cond.interval, scaling_factors);
        }
        for pref in act.preferences.iter_mut() {
            scale_interval(&mut pref.goal.interval, scaling_factors);
        }

        let durs: &[ExprId] = match act.duration {
            Duration::Instantaneous | Duration::Subtasks => &[],
            Duration::Fixed(dur) => &[dur],
            Duration::Bounded(lb, ub) => &[lb, ub],
        };
        for &dur in durs {
            scale_root(dur, time_scaling, &mut model.env, scaling_factors, &mut scaled)?;
        }
    }

    // normalize all boolean expressions of the model (conditions, goals, constraints, preferences, ...).
    // Note that the same boolean expression may appear in several places (e.g. the condition of a conditional effect
    // with several sub-effects) but must be normalized only once.
    let mut normalized = HashSet::new();
    for (e, _) in expression_roots(&model) {
        if !model.env.node(e).tpe().is_numeric() && normalized.insert(e) {
            normalize(e, &mut model.env, scaling_factors)?;
        }
    }
    // iterator over all goal expressions (from normal goals or in preferences)
    let goals_expressions = model
        .goals
        .iter_mut()
        .map(|g| &mut g.goal_expression)
        .chain(model.preferences.iter_mut().map(|p| &mut p.goal.goal_expression));
    for g in goals_expressions {
        match g {
            SimpleGoal::HoldsDuring(time_interval, ..)
            | SimpleGoal::SometimeDuring(time_interval, ..)
            | SimpleGoal::AtMostOnceDuring(time_interval, ..) => scale_interval(time_interval, scaling_factors),
            SimpleGoal::SometimeBefore { .. } | SimpleGoal::SometimeAfter { .. } => {}
            SimpleGoal::AlwaysWithin { delay, .. } => *delay *= time_scaling as i64,
        }
    }

    let mut objective_scalings = Vec::with_capacity(model.metrics.len());
    for metric in &model.metrics {
        let expr = match metric {
            Metric::Maximize(e) => *e,
            Metric::Minimize(e) => *e,
        };
        let prec = scaling_of_expression(expr, &model.env, scaling_factors)?;
        scale_root(expr, prec, &mut model.env, scaling_factors, &mut scaled)?;
        objective_scalings.push(prec);
    }
    model.required_temporal_precision = NumericPrecision::INTEGER; // TODO: sanity check
    model.transformations.push(Arc::new(IntifyTransformation {
        objective_scalings,
        time_scaling,
    }));

    Ok(model)
}

fn scale_interval(itv: &mut TimeInterval, scalings: &SvPrecisions) {
    scale_time(&mut itv.start, scalings);
    scale_time(&mut itv.end, scalings);
}
fn scale_time(t: &mut Timestamp, scalings: &SvPrecisions) {
    t.delay *= scalings.time_scaling() as i64
}

/// Denotes the intification transformation (converting all reals to ints) that was applied.
struct IntifyTransformation {
    objective_scalings: Vec<u64>,
    time_scaling: u64,
}
impl Transformation for IntifyTransformation {
    fn describe(&self) -> String {
        format!(
            "Scaling reals into integers. Time: scaled by: {}, objectives scaled by: {}",
            self.time_scaling,
            self.objective_scalings.iter().format(" -- ")
        )
    }

    fn revert(&self, mut plan: SolutionPlan) -> Res<SolutionPlan> {
        if plan.metrics.len() != self.objective_scalings.len() {
            return Message::error(format!(
                "The plan has {} metrics but we expected {}",
                plan.metrics.len(),
                self.objective_scalings.len()
            ))
            .failed();
        }
        // reestablish the objectives to the values they had before the scaling was applied.
        for (metric, scaling) in plan.metrics.iter_mut().zip_eq(self.objective_scalings.iter()) {
            *metric /= *scaling as i64
        }
        for op in &mut plan.operations {
            op.start /= self.time_scaling as i64;
            op.duration /= self.time_scaling as i64;
        }
        Ok(plan)
    }

    fn apply(&self, mut plan: SolutionPlan) -> Res<SolutionPlan> {
        for (i, metric) in plan.metrics.iter_mut().enumerate() {
            let Some(scaling) = self.objective_scalings.get(i) else {
                return Message::error(format!("No scaling for the {i}-th metric.")).failed();
            };
            *metric *= *scaling as i64;
        }
        for op in &mut plan.operations {
            op.start *= self.time_scaling as i64;
            op.duration *= self.time_scaling as i64;
        }
        Ok(plan)
    }
}

/// Given an effect, updates the possible values of its fluent (and of time).
fn update_precision_required_by_effect(eff: &Effect, model: &Model, scalings: &mut SvPrecisions) -> Res<()> {
    // quantification is irrelevant for precision analysis, so just ignore it
    let eff = &eff.effect_expression;
    let fluent = eff.state_variable.fluent;
    if model.env.fluents.get(fluent).return_type.is_numeric() {
        match &eff.operation {
            EffectOp::Assign(expr_id) => {
                let prec = precision_of_expression(*expr_id, &model.env, scalings)?;
                scalings.add_possible_assignment(fluent, prec);
            }
            EffectOp::Increase(expr_id) | EffectOp::Decrease(expr_id) => {
                let prec = precision_of_expression(*expr_id, &model.env, scalings)?;
                scalings.add_possible_increase(fluent, prec);
            }
            EffectOp::Erase => {
                // effect does not update the fluent's value and thus does not impose any requirement on precision
            }
        }
    }
    Ok(())
}

/// All delays appearing in the timestamps of the model (conditions, effects, goals, expressions, ...).
/// They must all be integers once time is scaled.
fn time_delays(model: &Model) -> Vec<RealValue> {
    let mut delays = Vec::new();
    let interval = |itv: &TimeInterval| [itv.start.delay, itv.end.delay];
    for eff in model
        .init
        .iter()
        .chain(model.actions.iter().flat_map(|a| a.effects.iter()))
    {
        let eff = &eff.effect_expression;
        delays.extend([eff.transition_start.delay, eff.transition_end.delay]);
    }
    for act in model.actions.iter() {
        for cond in act.conditions.iter().chain(act.preferences.iter().map(|p| &p.goal)) {
            delays.extend(interval(&cond.interval));
        }
    }
    let goals = (model.goals.iter().map(|g| &g.goal_expression))
        .chain(model.preferences.iter().map(|p| &p.goal.goal_expression));
    for goal in goals {
        match goal {
            SimpleGoal::HoldsDuring(itv, _)
            | SimpleGoal::SometimeDuring(itv, _)
            | SimpleGoal::AtMostOnceDuring(itv, _) => delays.extend(interval(itv)),
            SimpleGoal::AlwaysWithin { delay, .. } => delays.push(*delay),
            SimpleGoal::SometimeBefore { .. } | SimpleGoal::SometimeAfter { .. } => {}
        }
    }
    // timestamps appearing in expressions (e.g. in the constraints of task networks)
    let mut visited = HashSet::new();
    let mut stack = expression_roots(model).into_iter().map(|(e, _)| e).collect_vec();
    while let Some(e) = stack.pop() {
        if visited.insert(e) {
            if let Expr::Instant(t) = model.env.node(e).expr() {
                delays.push(t.delay);
            }
            stack.extend(children(e, &model.env));
        }
    }
    delays
}

/// Given an arbitrary numeric expression, characterizes the values it may take.
fn precision_of_expression(expr_id: ExprId, env: &Environment, scalings: &SvPrecisions) -> Res<ReachableValues> {
    use Fun::*;
    let expr = env.node(expr_id);
    match expr.expr() {
        Expr::Real(ratio) => Ok(ReachableValues::from_constant(*ratio)),
        Expr::StateVariable(fluent_id, _) => scalings.get(*fluent_id).ok_or(expr.invalid("Not numeric?")),
        Expr::ViolationCount(_) | Expr::PlanLength => Ok(ReachableValues::INTEGER),
        Expr::App(Mul, args) => {
            let mut acc = ReachableValues::from_constant(RealValue::ONE);
            for &arg in args {
                acc.combine_mul(precision_of_expression(arg, env, scalings)?);
            }
            Ok(acc)
        }
        // identity or negation: same values (up to the sign)
        Expr::App(Plus | Minus, args) if args.len() == 1 => precision_of_expression(args[0], env, scalings),
        Expr::App(Plus | Minus, args) => {
            let mut acc = ReachableValues::EMPTY;
            for &arg in args {
                acc.combine_additive(precision_of_expression(arg, env, scalings)?);
            }
            Ok(acc)
        }
        Expr::App(Div | ExactDiv, args) => {
            let &[numer, denom] = args.as_slice() else {
                return Err(expr.invalid("Expected two arguments"));
            };
            let numer = precision_of_expression(numer, env, scalings)?;
            let denom = precision_of_expression(denom, env, scalings)?;
            numer.divide(&denom).ok_or_else(|| {
                expr.invalid(
                    "Unsupported division: the possible values of the denominator are unknown \
                    (e.g. because it is modified by an increase or decrease effect)",
                )
            })
        }
        Expr::App(And | Or | Not | Implies | Eq | Leq | Geq | Lt | Gt, _)
        | Expr::Bool(_)
        | Expr::Object(_)
        | Expr::Param(_)
        | Expr::Exists(_, _)
        | Expr::Forall(_, _) => Err(expr.invalid("Non numeric expression when computing precision")),
        Expr::Instant(_) | Expr::Duration | Expr::Makespan => Ok(scalings.time),
    }
}

/// Smallest factor by which the expression should be scaled for all its values to be integers.
fn scaling_of_expression(expr_id: ExprId, env: &Environment, scalings: &SvPrecisions) -> Res<Scaling> {
    precision_of_expression(expr_id, env, scalings)?
        .scaling()
        .ok_or_else(|| {
            env.node(expr_id)
                .invalid("The scaling required for this expression overflows.")
        })
}

fn apply_scaling_to_effect(
    eff: &mut Effect,
    env: &mut Environment,
    scalings: &SvPrecisions,
    scaled: &mut HashSet<ExprId>,
) -> Res<()> {
    let eff = &mut eff.effect_expression;
    let fluent = eff.state_variable.fluent;
    if let Some(scaling_factor) = scalings.precision_of_fluent(fluent) {
        match &eff.operation {
            EffectOp::Assign(expr_id) | EffectOp::Increase(expr_id) | EffectOp::Decrease(expr_id) => {
                scale_root(*expr_id, scaling_factor, env, scalings, scaled)?;
            }
            EffectOp::Erase => {
                // effect does not update the fluent's value and thus does not impose any requirement on precision
            }
        }
    }
    eff.transition_start.delay *= scalings.time_scaling() as i64;
    eff.transition_end.delay *= scalings.time_scaling() as i64;
    Ok(())
}

/// Applies the scaling to a root numeric expression of the model, failing if it was already scaled.
fn scale_root(
    expr_id: ExprId,
    scaling_factor: Scaling,
    env: &mut Environment,
    scalings: &SvPrecisions,
    scaled: &mut HashSet<ExprId>,
) -> Res<()> {
    if !scaled.insert(expr_id) {
        return Err(env
            .node(expr_id)
            .invalid("Cannot scale an expression that appears in several places of the model."));
    }
    apply_scaling(expr_id, scaling_factor, env, scalings)
}

/// Applies the given scaling factor to the *numeric* expression:
/// the expression is replaced by an equivalent of `scaling_factor * expr` where all sub-expressions are integers.
///
/// The `scaling_factor` must be a multiple of the scaling of the expression (as given by [`scaling_of_expression`]).
/// The `scalings` parameter indicates the scaling already applied to each fluent.
///
/// Note that the rewriting is necessary even if the `scaling_factor` is `1`, as some sub-expressions may
/// have to be scaled (e.g. `2 * x` where `x` takes values in `{0.5, 1}`).
fn apply_scaling(expr_id: ExprId, scaling_factor: Scaling, env: &mut Environment, scalings: &SvPrecisions) -> Res<()> {
    use Fun::*;
    let error = |env: &Environment, msg: String| -> Res<()> { Err(env.node(expr_id).invalid(msg)) };
    // error to raise when the required scaling of a sub-expression is incompatible with the requested one
    let incompatible = |env: &Environment, required: Scaling| {
        error(
            env,
            format!("Internal error: cannot scale expression by {scaling_factor} (requires a multiple of {required})"),
        )
    };
    let overflow = |env: &Environment| env.node(expr_id).invalid("Scaling overflow");
    match env.node(expr_id).expr().clone() {
        Expr::Real(ratio) => {
            let scaled = i64::try_from(scaling_factor)
                .ok()
                .and_then(|s| ratio.checked_mul(RealValue::from_integer(s)));
            let Some(scaled) = scaled.filter(|r| r.is_integer()) else {
                return incompatible(env, ratio.denom().unsigned_abs());
            };
            env.replace(expr_id, Expr::Real(scaled), None)
        }
        Expr::StateVariable(fluent_id, _) => {
            let Some(fluent_factor) = scalings.precision_of_fluent(fluent_id) else {
                return error(env, "Not numeric?".to_string());
            };
            if !scaling_factor.is_multiple_of(fluent_factor) {
                return incompatible(env, fluent_factor);
            }
            // `expr` should be scaled by `scaling_factor`. Since it is already multiplied by
            // `fluent_factor`, we only have to multiply it by the remaining factor.
            multiply_in_place(expr_id, scaling_factor / fluent_factor, 1, env)
        }
        Expr::ViolationCount(_) | Expr::PlanLength => multiply_in_place(expr_id, scaling_factor, 1, env),
        Expr::Instant(_) | Expr::Duration | Expr::Makespan => {
            let time_scaling = scalings.time_scaling();
            if !scaling_factor.is_multiple_of(time_scaling) {
                return incompatible(env, time_scaling);
            }
            if let Expr::Instant(mut t) = env.node(expr_id).expr().clone() {
                // the delay is expressed in the original time unit
                scale_time(&mut t, scalings);
                let span = env.node(expr_id).span().cloned();
                env.replace(expr_id, Expr::Instant(t), span)?;
            }
            multiply_in_place(expr_id, scaling_factor / time_scaling, 1, env)
        }
        Expr::App(Mul, args) => {
            // scale each argument by its own required scaling, the product being scaled by the product of those.
            // The remaining (possibly fractional) factor is applied to the product.
            let mut product_scaling: Scaling = 1;
            for &arg in &args {
                let arg_scaling = scaling_of_expression(arg, env, scalings)?;
                apply_scaling(arg, arg_scaling, env, scalings)?;
                product_scaling = product_scaling.checked_mul(arg_scaling).ok_or_else(|| overflow(env))?;
            }
            let gcd = num_integer::gcd(scaling_factor, product_scaling);
            multiply_in_place(expr_id, scaling_factor / gcd, product_scaling / gcd, env)
        }
        Expr::App(Plus | Minus, args) => {
            // apply scaling uniformly to all arguments
            for arg in args {
                apply_scaling(arg, scaling_factor, env, scalings)?;
            }
            Ok(())
        }
        Expr::App(Div | ExactDiv, args) => {
            // We need `s * (n / d)` where `n` requires a scaling `s_n` and `d` a scaling `s_d`.
            // We rewrite it as `(a * n) / (b * d)` where `a / b = s` and both `a` and `b` are compatible with the scalings
            // of `n` and `d` respectively:
            //   b = s_d * k   and   a = s * s_d * k   where k is the smallest integer such that `s_n | a`
            let &[numer, denom] = args.as_slice() else {
                return error(env, "Expected two arguments".to_string());
            };
            let s_n = scaling_of_expression(numer, env, scalings)?;
            let s_d = scaling_of_expression(denom, env, scalings)?;
            let s_s_d = scaling_factor.checked_mul(s_d).ok_or_else(|| overflow(env))?;
            let k = s_n / num_integer::gcd(s_n, s_s_d);
            let a = s_s_d.checked_mul(k).ok_or_else(|| overflow(env))?;
            let b = s_d.checked_mul(k).ok_or_else(|| overflow(env))?;
            apply_scaling(numer, a, env, scalings)?;
            apply_scaling(denom, b, env, scalings)?;
            // both operands are now integers and the result is guaranteed to be an integer as well
            let span = env.node(expr_id).span().cloned();
            env.replace(expr_id, Expr::App(ExactDiv, smallvec![numer, denom]), span)
        }
        Expr::App(And | Or | Not | Implies | Eq | Leq | Geq | Lt | Gt, _)
        | Expr::Bool(_)
        | Expr::Object(_)
        | Expr::Param(_)
        | Expr::Exists(_, _)
        | Expr::Forall(_, _) => error(env, "Non numeric expression when applying scaling".to_string()),
    }
}

/// Replaces the expression `e` (in place) by `(numer * e) / denom`.
/// The caller must ensure that the result is always an integer if the division is not trivial.
fn multiply_in_place(expr_id: ExprId, numer: Scaling, denom: Scaling, env: &mut Environment) -> Res<()> {
    if numer == denom {
        return Ok(());
    }
    let cst = |env: &mut Environment, value: Scaling| -> Res<ExprId> {
        let value = i64::try_from(value).map_err(|_| env.node(expr_id).invalid("Scaling overflow"))?;
        env.intern(Expr::Real(RealValue::from_integer(value)), None)
    };
    // duplicate the node (we will place something else at its ID)
    let node = env.node(expr_id);
    let span = node.span().cloned();
    let dup = env.intern(node.expr().clone(), span)?;
    let scaled = if numer == 1 {
        dup
    } else {
        let factor = cst(env, numer)?;
        if denom == 1 {
            return env.replace(expr_id, Expr::App(Fun::Mul, smallvec![factor, dup]), None);
        }
        env.intern(Expr::App(Fun::Mul, smallvec![factor, dup]), None)?
    };
    let denom = cst(env, denom)?;
    env.replace(expr_id, Expr::App(Fun::ExactDiv, smallvec![scaled, denom]), None)
}

/// Normalizes a boolean expression by recursively applying scaling to all numeric sub-expressions
fn normalize(expr_id: ExprId, env: &mut Environment, scalings: &SvPrecisions) -> Res<()> {
    use Fun::*;
    let expr = env.node(expr_id);
    assert!(!expr.tpe().is_numeric());
    match expr.expr() {
        Expr::StateVariable(_, _) | Expr::Bool(_) | Expr::Object(_) | Expr::Param(_) => {
            // nothing to scale in these expressions
        }
        Expr::App(Lt | Gt | Geq | Leq | Eq, args) => {
            let &[lhs, rhs] = args.as_array().unwrap();
            if env.node(lhs).tpe().is_numeric() {
                // need to scale LHS and RHS by the same amount.
                // E.g. if lhs needs to be scale by 2 and and rhs by 3, we need to scale the both by 6
                // Determine the common scaling factor
                let precision_lhs = precision_of_expression(lhs, env, scalings)?;
                let precision_rhs = precision_of_expression(rhs, env, scalings)?;
                let mut combined_precision = precision_lhs;
                combined_precision.combine_additive(precision_rhs);

                // apply scaling to both term
                let required_scaling = combined_precision
                    .scaling()
                    .ok_or_else(|| expr.invalid("The scaling required for this expression overflows."))?;
                for arg in [lhs, rhs] {
                    apply_scaling(arg, required_scaling, env, scalings)?;
                }
            } else {
                // this is an equality between two symbolic parameters, apply normalization
                for arg in [lhs, rhs] {
                    normalize(arg, env, scalings)?;
                }
            }
        }
        Expr::App(Or | And | Not | Implies, args) => {
            for arg in args.clone() {
                normalize(arg, env, scalings)?;
            }
        }
        Expr::Exists(_, expr_id) | Expr::Forall(_, expr_id) => {
            normalize(*expr_id, env, scalings)?;
        }
        // numeric pattern on which this function should never be called
        Expr::Real(_) => unreachable!(),
        Expr::Instant(_) | Expr::Duration | Expr::Makespan => unreachable!(),
        Expr::App(Plus | Minus | Mul | Div | ExactDiv, _) => unreachable!(),
        Expr::ViolationCount(_) | Expr::PlanLength => unreachable!(),
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use itertools::Itertools;

    use super::*;
    use crate::pddl::{build_model, input::Input, parser};
    use crate::preprocessing::analysis::children;

    type Values = HashMap<FluentId, RealValue>;

    fn r(n: i64, d: i64) -> RealValue {
        RealValue::new(n, d)
    }

    fn model(functions: &str, actions: &str, init: &str) -> Model {
        let domain = format!(
            "(define (domain d) (:requirements :strips :numeric-fluents :conditional-effects)
               (:functions {functions})
               {actions})"
        );
        let problem = format!("(define (problem p) (:domain d) (:init {init}) (:goal (and)))");
        let domain = parser::parse_pddl_domain(Input::from_string(domain)).unwrap();
        let problem = parser::parse_pddl_problem(Input::from_string(problem)).unwrap();
        build_model(&domain, &problem).unwrap()
    }

    fn fluent(model: &Model, name: &str) -> FluentId {
        model
            .env
            .fluents
            .iter_with_id()
            .find(|(_, f)| f.name() == name)
            .unwrap()
            .0
    }

    /// Evaluates a numeric expression (with only 0-ary fluents). Returns `None` if undefined (division by zero).
    fn eval(e: ExprId, env: &Environment, values: &Values) -> Option<RealValue> {
        let args = children(e, env);
        let arg = |i: usize| eval(args[i], env, values);
        match env.node(e).expr() {
            Expr::Real(x) => Some(*x),
            Expr::StateVariable(f, _) => Some(values[f]),
            Expr::App(Fun::Plus, _) => (0..args.len()).try_fold(RealValue::ZERO, |acc, i| acc.checked_add(arg(i)?)),
            Expr::App(Fun::Minus, _) if args.len() == 1 => Some(-arg(0)?),
            Expr::App(Fun::Minus, _) => Some(arg(0)? - arg(1)?),
            Expr::App(Fun::Mul, _) => (0..args.len()).try_fold(RealValue::ONE, |acc, i| acc.checked_mul(arg(i)?)),
            Expr::App(Fun::Div | Fun::ExactDiv, _) => arg(0)?.checked_div(arg(1)?),
            e => panic!("unsupported: {e:?}"),
        }
    }

    /// Evaluates a boolean expression. Returns `None` if undefined (division by zero).
    fn eval_bool(e: ExprId, env: &Environment, values: &Values) -> Option<bool> {
        let args = children(e, env);
        let num = |i: usize| eval(args[i], env, values);
        let boolean = |i: usize| eval_bool(args[i], env, values);
        match env.node(e).expr() {
            Expr::Bool(b) => Some(*b),
            Expr::App(Fun::And, _) => (0..args.len()).try_fold(true, |acc, i| Some(acc && boolean(i)?)),
            Expr::App(Fun::Or, _) => (0..args.len()).try_fold(false, |acc, i| Some(acc || boolean(i)?)),
            Expr::App(Fun::Not, _) => Some(!boolean(0)?),
            Expr::App(Fun::Eq, _) => Some(num(0)? == num(1)?),
            Expr::App(Fun::Leq, _) => Some(num(0)? <= num(1)?),
            Expr::App(Fun::Geq, _) => Some(num(0)? >= num(1)?),
            Expr::App(Fun::Lt, _) => Some(num(0)? < num(1)?),
            Expr::App(Fun::Gt, _) => Some(num(0)? > num(1)?),
            e => panic!("unsupported: {e:?}"),
        }
    }

    /// Checks that all numeric sub-expressions evaluate to integers (when defined).
    fn check_integer(e: ExprId, env: &Environment, values: &Values) {
        if env.node(e).tpe().is_numeric()
            && let Some(v) = eval(e, env, values)
        {
            assert!(v.is_integer(), "non-integer value {v} for {}", env.node(e));
        }
        for child in children(e, env) {
            check_integer(child, env, values);
        }
    }

    /// Applies one round of scaling to the model and checks, for all combinations of the given values of the fluents
    /// (which must include all values they can take), that:
    ///  - all effects values are scaled by the scaling factor of their fluent
    ///  - all conditions have the same truth value
    ///  - all numeric sub-expressions of the scaled model are integers
    ///
    /// Returns the scaled model.
    fn check(original: &Model, possible_values: &[(&str, &[RealValue])]) -> Model {
        let scalings = compute_required_fluent_scalings(original).unwrap();
        let scaled = build_new_model(original.clone(), &scalings).unwrap();
        println!("{scaled}");
        let fluents = possible_values.iter().map(|(f, _)| fluent(original, f)).collect_vec();
        for vals in possible_values
            .iter()
            .map(|(_, vs)| vs.iter())
            .multi_cartesian_product()
        {
            let values: Values = fluents.iter().copied().zip(vals.into_iter().copied()).collect();
            let scaled_values: Values = values
                .iter()
                .map(|(&f, &v)| (f, v * scalings.precision_of_fluent(f).unwrap() as i64))
                .collect();
            for (act, scaled_act) in original.actions.iter().zip_eq(scaled.actions.iter()) {
                for (eff, scaled_eff) in act.effects.iter().zip_eq(&scaled_act.effects) {
                    let (eff, scaled_eff) = (&eff.effect_expression, &scaled_eff.effect_expression);
                    if let (EffectOp::Assign(e), EffectOp::Assign(se)) = (&eff.operation, &scaled_eff.operation) {
                        assert_eq!(e, se, "scaling is expected to be in place");
                        let factor = scalings.precision_of_fluent(eff.state_variable.fluent).unwrap();
                        let expected = eval(*e, &original.env, &values).map(|v| v * factor as i64);
                        assert_eq!(eval(*se, &scaled.env, &scaled_values), expected, "{values:?}");
                        check_integer(*se, &scaled.env, &scaled_values);
                    }
                    if let Some(c) = eff.condition {
                        let expected = eval_bool(c, &original.env, &values);
                        assert_eq!(eval_bool(c, &scaled.env, &scaled_values), expected, "{values:?}");
                        check_integer(c, &scaled.env, &scaled_values);
                    }
                }
                for cond in &act.conditions {
                    let expected = eval_bool(cond.cond, &original.env, &values);
                    assert_eq!(
                        eval_bool(cond.cond, &scaled.env, &scaled_values),
                        expected,
                        "{values:?}"
                    );
                    check_integer(cond.cond, &scaled.env, &scaled_values);
                }
            }
        }
        scaled
    }

    fn action(name: &str, condition: &str, effect: &str) -> String {
        format!("(:action {name} :parameters () :precondition (and {condition}) :effect (and {effect}))")
    }

    /// Checks that the full transformation succeeds (i.e. it reaches a fixed point)
    fn converges(model: &Model) {
        convert_reals_to_int(model).unwrap();
    }

    #[test]
    fn division_by_constant() {
        let m = model(
            "(x) (q)",
            &[
                action("inc", "", "(increase (x) 1)"),
                action("div", "", "(assign (q) (/ (x) 2))"),
            ]
            .join(" "),
            "(= (x) 0) (= (q) 0)",
        );
        // x is integer but unbounded
        let xs = (0..6).map(|i| r(i, 1)).collect_vec();
        let scaled = check(&m, &[("x", &xs), ("q", &[r(0, 1)])]);
        assert_eq!(
            compute_required_fluent_scalings(&m)
                .unwrap()
                .precision_of_fluent(fluent(&m, "q")),
            Some(2)
        );
        // after scaling, no further scaling is necessary
        assert!(compute_required_fluent_scalings(&scaled).unwrap().fix_point());
        converges(&m);
    }

    #[test]
    fn division_by_fluent() {
        let m = model(
            "(x) (y) (q)",
            &[
                action("set-y2", "", "(assign (y) 2)"),
                action("set-y3", "", "(assign (y) 3)"),
                // the division is processed before the assignments of y
                action("a-div", "(>= (/ (x) (y)) 2.5)", "(assign (q) (/ (x) (y)))"),
            ]
            .join(" "),
            "(= (x) 7) (= (y) 1) (= (q) 0)",
        );
        let scaled = check(
            &m,
            &[
                ("x", &[r(7, 1)]),
                ("y", &[r(1, 1), r(2, 1), r(3, 1)]),
                ("q", &[r(0, 1)]),
            ],
        );
        assert_eq!(
            compute_required_fluent_scalings(&m)
                .unwrap()
                .precision_of_fluent(fluent(&m, "q")),
            Some(6)
        );
        assert!(compute_required_fluent_scalings(&scaled).unwrap().fix_point());
        converges(&m);
    }

    #[test]
    fn real_valued_denominator() {
        let m = model(
            "(x) (y) (q)",
            &[
                action("set-y", "", "(assign (y) 1.5)"),
                action("set-x", "", "(assign (x) 1)"),
                action("div", "", "(assign (q) (/ (+ (x) 0.25) (y)))"),
            ]
            .join(" "),
            "(= (x) 0.5) (= (y) 0.5) (= (q) 0)",
        );
        let scaled = check(
            &m,
            &[
                ("x", &[r(1, 2), r(1, 1)]),
                ("y", &[r(1, 2), r(3, 2)]),
                ("q", &[r(0, 1)]),
            ],
        );
        assert!(compute_required_fluent_scalings(&scaled).unwrap().fix_point());
        converges(&m);
    }

    #[test]
    fn nested_divisions() {
        let m = model(
            "(x) (y) (q)",
            &[
                action("set-y", "", "(assign (y) 4)"),
                action("set-x", "", "(assign (x) 3)"),
                action("div", "", "(assign (q) (/ (x) (/ (y) 3)))"),
            ]
            .join(" "),
            "(= (x) 1) (= (y) 2) (= (q) 0)",
        );
        let scaled = check(
            &m,
            &[
                ("x", &[r(1, 1), r(3, 1)]),
                ("y", &[r(2, 1), r(4, 1)]),
                ("q", &[r(0, 1)]),
            ],
        );
        assert!(compute_required_fluent_scalings(&scaled).unwrap().fix_point());
        converges(&m);
    }

    #[test]
    fn product_with_scaled_fluent() {
        // `2 * y` is always integer even though `y` is not
        let m = model(
            "(y) (q)",
            &[
                action("set-y", "", "(assign (y) 1)"),
                action("mul", "", "(assign (q) (* 2 (y)))"),
            ]
            .join(" "),
            "(= (y) 0.5) (= (q) 0)",
        );
        let scaled = check(&m, &[("y", &[r(1, 2), r(1, 1)]), ("q", &[r(0, 1)])]);
        let scalings = compute_required_fluent_scalings(&m).unwrap();
        assert_eq!(scalings.precision_of_fluent(fluent(&m, "y")), Some(2));
        assert_eq!(scalings.precision_of_fluent(fluent(&m, "q")), Some(1));
        assert!(compute_required_fluent_scalings(&scaled).unwrap().fix_point());
    }

    #[test]
    fn shared_effect_condition() {
        // the condition of the conditional effect is shared by the two resulting effects and must only be normalized once
        let m = model(
            "(y) (a) (b)",
            &[
                action("set-y", "", "(assign (y) 1)"),
                action("cond", "", "(when (>= (y) 0.75) (and (assign (a) 1) (assign (b) 2)))"),
            ]
            .join(" "),
            "(= (y) 0.5) (= (a) 0) (= (b) 0)",
        );
        check(&m, &[("y", &[r(1, 2), r(1, 1)]), ("a", &[r(0, 1)]), ("b", &[r(0, 1)])]);
    }

    #[test]
    fn unsupported_divisions() {
        // the values of the denominator are unknown
        let m = model(
            "(y) (q)",
            &[
                action("inc", "", "(increase (y) 1)"),
                action("div", "", "(assign (q) (/ 7 (y)))"),
            ]
            .join(" "),
            "(= (y) 1) (= (q) 0)",
        );
        assert!(convert_reals_to_int(&m).is_err());
        // the values of the fluent are infinitely precise
        let m = model("(x)", &action("half", "", "(assign (x) (/ (x) 2))"), "(= (x) 1)");
        assert!(convert_reals_to_int(&m).is_err());
    }

    #[test]
    fn timestamps_are_scaled() {
        let domain = "(define (domain d) (:requirements :strips :durative-actions)
            (:predicates (p))
            (:durative-action a :parameters () :duration (= ?duration 1.5)
               :condition (at start (p)) :effect (at end (p))))";
        let problem = "(define (problem p) (:domain d) (:init (p)) (:goal (p)))";
        let domain = parser::parse_pddl_domain(Input::from_string(domain)).unwrap();
        let problem = parser::parse_pddl_problem(Input::from_string(problem)).unwrap();
        let mut m = build_model(&domain, &problem).unwrap();
        // condition that starts a quarter of time unit after the start of the action
        let act = m.actions.iter_mut().next().unwrap();
        act.conditions[0].interval.start.delay = r(1, 4);
        let m = convert_reals_to_int(&m).unwrap();
        let act = m.actions.iter().next().unwrap();
        // time is scaled by 4 to accommodate both the duration and the delay
        let Duration::Fixed(dur) = act.duration else { panic!() };
        assert!(matches!(m.env.node(dur).expr(), Expr::Real(d) if *d == r(6, 1)));
        assert_eq!(act.conditions[0].interval.start.delay, r(1, 1));
    }

    #[test]
    fn integer_types() {
        let mut m = model(
            "(x) (y) (q)",
            &[
                action("set-x", "", "(assign (x) 0.25)"),
                action("set-y", "", "(assign (y) 1.5)"),
                action("div", "(>= (/ (x) (y)) 0.5)", "(assign (q) (/ (x) (y)))"),
            ]
            .join(" "),
            "(= (x) 1) (= (y) 0.5) (= (q) 0)",
        );
        // pretend that `x` is declared as a bounded integer (which is inconsistent with its assignment to `0.25`)
        let x = fluent(&m, "x");
        let x_type = &mut m.env.fluents.iter_mut().find(|(f, _)| *f == x).unwrap().1.return_type;
        *x_type = Type::Int(IntInterval(Some(-1), Some(4)));
        assert!(check_integer_model(&m).is_err());

        let converted = convert_reals_to_int(&m).unwrap();
        check_integer_model(&converted).unwrap();
        for (_, f) in converted.env.fluents.iter_with_id() {
            assert!(f.return_type.is_subtype_of(&Type::INT), "{f}");
        }
        // the bounds of `x` are scaled with it
        let x_scaling = compute_required_fluent_scalings(&m)
            .unwrap()
            .precision_of_fluent(x)
            .unwrap();
        assert_eq!(x_scaling, 4);
        assert_eq!(
            converted.env.fluents.get(x).return_type,
            Type::Int(IntInterval(Some(-4), Some(16)))
        );
    }

    #[test]
    fn division_by_zero() {
        // the only value of the denominator is zero
        let m = model(
            "(y) (q)",
            &action("div", "", "(assign (q) (/ 7 (y)))"),
            "(= (y) 0) (= (q) 0)",
        );
        converges(&m);
    }
}
