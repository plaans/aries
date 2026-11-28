//! A number of utility functions for converting from `planx` to `aries-timelines`

pub mod constraints;
pub mod encoding;
pub mod required_values;
pub mod tags;

use aries_solver::{
    core::literals::ConjunctionBuilder,
    lang::{
        IntExpr,
        expr::{bool2int, eq},
    },
    prelude::*,
};
use itertools::Itertools;
use planx::{ExprId, Fun, Message, Model, Res, Sym, TimeInterval, TimeRef, Timestamp, Type, errors::*};
use smallvec::SmallVec;
use timelines::{
    Borrow, Effect, EffectOp, FluentParam, FluentsEncoding, IntExp, IntTerm, Sched, StateVar, SymAtom, TaskId, Time,
    TimeItv, boxes::Segment, constraints::HasValueAt, symbols::ObjectEncoding,
};

use crate::encode::{
    constraints::{ConditionConstraint, ConditionExpression},
    encoding::Encoding,
    required_values::RequiredValues,
};

/// Encode the types and objects in the model
pub fn types(model: &Model) -> ObjectEncoding {
    let t = &model.env.types;
    let o = &model.env.objects;
    ObjectEncoding::build(
        t.top_user_type().name.to_string(),
        |c| t.subtypes(Sym::from(c.as_str())).map(|st| st.to_string()).collect_vec(),
        |c| {
            o.of_type(c.as_str())
                .map(|o| o.name().to_string())
                .sorted() // sorting is unnecessary but may be useful to group together similar objects in the absence of typing
                .collect_vec()
        },
    )
}

pub fn fluents(model: &Model, objects: &ObjectEncoding) -> Res<FluentsEncoding> {
    let mut res = FluentsEncoding::empty();

    for f in model.env.fluents.iter() {
        let params = {
            let mut ps = SmallVec::<[FluentParam; 6]>::new();
            for p in f.parameters.iter() {
                ps.push(FluentParam {
                    range: type_range(p.tpe(), objects).when_processing(p.name())?,
                });
            }
            ps
        };
        let r#return = FluentParam {
            range: type_range(&f.return_type, objects)?,
        };

        res.add(f.name().to_string(), &params, r#return);
    }
    Ok(res)
}

fn type_range(param_type: &Type, objects: &ObjectEncoding) -> Res<Segment> {
    match param_type {
        Type::Bool => Ok(Segment::new(0, 1)),
        Type::Int(int_interval) => Ok(Segment::new(
            int_interval
                .0
                .map(|x| IntCst::try_from(x).unwrap())
                .unwrap_or(INT_CST_MIN),
            int_interval
                .1
                .map(|x| IntCst::try_from(x).unwrap())
                .unwrap_or(INT_CST_MAX),
        )),
        Type::Real => Ok(Segment::all()),
        Type::User(var_type) => {
            let Some(var_type) = var_type.to_single_type() else {
                return Err(Message::error("Unsupported parameter type (union type)"));
            };
            let range = objects
                .domain_of_type(var_type.name.as_str())
                .ok_or_else(|| var_type.name.invalid("Could not determine the domain of this type."))?;
            Ok(Segment::new(range.first, range.last))
        }
    }
}

/// Scope from convertion function can find the values binded in their environments, (action sart, end, presence, parameters, ...)
#[derive(Debug, Clone)]
pub struct Scope<'a> {
    pub start: Time,
    pub end: Time,
    pub presence: Lit,
    pub args: im::OrdMap<&'a Sym, SymAtom>,
    pub source: Option<TaskId>,
}
impl<'a> Scope<'a> {
    pub fn global(sched: &Sched) -> Scope<'a> {
        Self {
            start: sched.origin,
            end: sched.horizon,
            presence: Lit::TRUE,
            args: im::OrdMap::new(),
            source: None,
        }
    }

    pub fn sub_scope(&self, presence: Lit) -> Scope<'a> {
        let mut scope = self.clone();
        scope.presence = presence;
        scope
    }
}

/// Converts the condition `[tp] expr` to a constraint.
///
/// IMPORTANT: the expression may requires some values that should be identified with [`ConditionConstraint::add_required_values`] method.
/// Failure to do so means that some effects may incorrectly be optimized away because they are deemed useless.
pub fn condition_to_constraint(
    tp: TimeInterval,
    expr: ExprId,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<ConditionConstraint> {
    let expr = model.env.node(expr);
    let timepoint = reify_interval(tp, model, sched, bindings)?;
    let constraint = match expr.expr() {
        planx::Expr::Bool(b) => if *b {
            ConditionExpression::LeqZero(LinSum::zero())
        } else {
            ConditionExpression::LeqZero(LinSum::cst(1))
        }
        .scoped(bindings.presence),
        planx::Expr::StateVariable(fluent_id, args) => {
            let fluent = model.env.fluents.get(*fluent_id);
            let mut reif_args = Vec::with_capacity(args.len());
            for a in args {
                let a = reify_sym(*a, model, sched, bindings, encoding)?;
                reif_args.push(a);
            }
            let state_var = StateVar {
                fluent: fluent.name().to_string(),
                args: reif_args,
            };
            let c = HasValueAt {
                state_var,
                value: IntTerm::TRUE,
                period: timepoint,
                prez: bindings.presence,
                source: bindings.source,
                borrow: None,
            };
            ConditionExpression::HasValue(c).scoped(bindings.presence)
        }
        planx::Expr::App(planx::Fun::Not, exprs) if exprs.len() == 1 => {
            // call recursively to obtain a an expression to negate,
            // we do not track the required value there because we will post the negation (and that is the one we want to follow)
            let c = condition_to_constraint(tp, exprs[0], model, sched, bindings, encoding)?;
            !c
        }
        planx::Expr::App(planx::Fun::Eq, exprs) if exprs.len() == 2 => {
            condition_to_constraint_eq(timepoint, exprs[0], exprs[1], model, sched, bindings, encoding)?
        }
        planx::Expr::App(planx::Fun::Leq, exprs) if exprs.len() == 2 => {
            let lhs = reify_expression(exprs[0], Some(timepoint), model, sched, bindings, encoding)?;
            let rhs = reify_expression(exprs[1], Some(timepoint), model, sched, bindings, encoding)?;
            ConditionExpression::LeqZero(lhs - rhs).scoped(bindings.presence)
        }
        planx::Expr::App(planx::Fun::Lt, exprs) if exprs.len() == 2 => {
            let lhs = reify_expression(exprs[0], Some(timepoint), model, sched, bindings, encoding)?;
            let rhs = reify_expression(exprs[1], Some(timepoint), model, sched, bindings, encoding)?;
            ConditionExpression::LeqZero(lhs - rhs + 1).scoped(bindings.presence)
        }
        planx::Expr::App(planx::Fun::Geq, exprs) if exprs.len() == 2 => {
            let lhs = reify_expression(exprs[0], Some(timepoint), model, sched, bindings, encoding)?;
            let rhs = reify_expression(exprs[1], Some(timepoint), model, sched, bindings, encoding)?;
            ConditionExpression::LeqZero(rhs - lhs).scoped(bindings.presence)
        }
        planx::Expr::App(planx::Fun::Gt, exprs) if exprs.len() == 2 => {
            let lhs = reify_expression(exprs[0], Some(timepoint), model, sched, bindings, encoding)?;
            let rhs = reify_expression(exprs[1], Some(timepoint), model, sched, bindings, encoding)?;
            ConditionExpression::LeqZero(rhs - lhs + 1).scoped(bindings.presence)
        }
        planx::Expr::App(planx::Fun::Or, exprs) => {
            let mut disjuncts = Vec::with_capacity(exprs.len());
            for &expr in exprs {
                // we create a local scope for each disjunct which is necessary because
                // the constraint must hold even if a disjunct cannot be evaluated (e.g. no value on the state variable it refers to)
                let local_scope = sched.model.new_presence_variable(bindings.presence, "").true_lit();
                let local_bindings = bindings.sub_scope(local_scope);
                let c = condition_to_constraint(tp, expr, model, sched, &local_bindings, encoding)?;
                disjuncts.push(c);
            }
            ConditionExpression::Or(disjuncts).scoped(bindings.presence)
        }
        planx::Expr::App(planx::Fun::And, exprs) => {
            let mut conjuncts = Vec::with_capacity(exprs.len());
            for &expr in exprs {
                // like for disjunction there is a local scope for each conjunct.
                // This is needed be cause the expression can be negated (and become a disjunction) for which idenpendent scopes are necessary
                let local_scope = sched.model.new_presence_variable(bindings.presence, "").true_lit();
                let local_bindings = bindings.sub_scope(local_scope);
                let c = condition_to_constraint(tp, expr, model, sched, &local_bindings, encoding)?;
                conjuncts.push(c);
            }
            ConditionExpression::And(conjuncts).scoped(bindings.presence)
        }
        _ => return Err(expr.todo("not supported")),
    };

    // update the required values if requested by caller
    Ok(constraint)
}

pub fn condition_to_constraint_eq(
    timepoint: TimeItv,
    lhs: ExprId,
    rhs: ExprId,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<ConditionConstraint> {
    let mut try_into_has_value_at_expr =
        |fluent: planx::FluentId, args: &[ExprId], expr: ExprId| -> Res<Option<ConditionConstraint>> {
            let fluent = model.env.fluents.get(fluent);

            // Only for non-numeric return types
            if matches!(fluent.return_type, Type::Bool | Type::User(_)) {
                let mut reif_args = Vec::with_capacity(args.len());
                for a in args {
                    let a = reify_sym(*a, model, sched, bindings, encoding)?;
                    reif_args.push(a);
                }
                let state_var = StateVar {
                    fluent: fluent.name().to_string(),
                    args: reif_args,
                };
                let c = HasValueAt {
                    state_var,
                    value: reify_expression(expr, Some(timepoint), model, sched, bindings, encoding)
                        .map(|arg_expr| flatten_expression(arg_expr, sched, bindings))?,
                    period: timepoint,
                    prez: bindings.presence,
                    source: bindings.source,
                    borrow: None,
                };
                Ok(Some(ConditionExpression::HasValue(c).scoped(bindings.presence)))
            } else {
                Ok(None)
            }
        };

    use planx::Expr::*;

    let has_value_at_expr = match (model.env.node(lhs).expr(), model.env.node(rhs).expr()) {
        (StateVariable(fluent_id, args), _) => try_into_has_value_at_expr(*fluent_id, args, rhs)?,
        (_, StateVariable(fluent_id, args)) => try_into_has_value_at_expr(*fluent_id, args, lhs)?,
        _ => None,
    };

    if let Some(has_value_at_expr) = has_value_at_expr {
        Ok(has_value_at_expr)
    } else {
        let e1 = reify_expression(lhs, Some(timepoint), model, sched, bindings, encoding)?;
        let e2 = reify_expression(rhs, Some(timepoint), model, sched, bindings, encoding)?;
        Ok(ConditionExpression::EqZero(e1 - e2).scoped(bindings.presence))
    }
}

/// Encodes a borrow (a condition immediately followed by an assignment of the required value, see [`planx::Transition`])
/// as a condition that must hold until the end of the effect's transition (excluded), and a [`timelines::Borrow`]
/// preventing any other condition from reading the state variable during the transition.
///
/// The effect of the borrow must *not* be encoded. See [`planx::Action::encodable_borrows`] for the requirements.
pub fn borrow_to_constraint(
    borrow: &planx::Transition,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<ConditionConstraint> {
    let eff = &borrow.effect.effect_expression;
    if !borrow.borrow {
        return invalid_borrow(borrow, model, "not a borrow").failed();
    }
    if !borrow.effect.universal_quantification.is_empty() || eff.condition.is_some() {
        return invalid_borrow(borrow, model, "the effect of the borrow is quantified or conditional").failed();
    }
    // the condition must be supported until the value is (in the original model) re-established by the effect
    let interval = TimeInterval {
        start: borrow.condition.interval.start,
        end: eff.transition_end - planx::Dt,
    };
    let mut constraint = condition_to_constraint(interval, borrow.condition.cond, model, sched, bindings, encoding)?;
    let ConditionExpression::HasValue(condition) = &mut constraint.constraint else {
        return invalid_borrow(
            borrow,
            model,
            "the condition of the borrow is not encoded as the value of a state variable",
        )
        .failed();
    };
    // the borrow (and its exclusion) is present iff the condition is
    if constraint.scope != bindings.presence || condition.prez != bindings.presence {
        return invalid_borrow(
            borrow,
            model,
            "the condition of the borrow is not scoped by the presence of the action",
        )
        .failed();
    }
    let start = reify_timing(eff.transition_start, model, sched, bindings)?;
    let end = reify_timing(eff.transition_end - planx::Dt, model, sched, bindings)?;
    let id = sched.add_borrow(Borrow {
        state_var: condition.state_var.clone(),
        start,
        end,
        prez: bindings.presence,
        source: bindings.source,
    });
    condition.borrow = Some(id);
    Ok(constraint)
}

/// Error for a borrow annotation that cannot be exploited by the encoding, pointing to its condition and effect.
///
/// This denotes an invalid annotation of the model, i.e., a bug in the preprocessing.
pub fn invalid_borrow(borrow: &planx::Transition, model: &Model, reason: impl std::fmt::Display) -> Message {
    model
        .env
        .node(borrow.condition.cond)
        .invalid(format!("invalid borrow annotation ({reason})"))
        .snippet(model.env.node(borrow.effect).info("effect of the borrow"))
        .title(format!(
            "Invalid borrow annotation (bug in the preprocessing): {}",
            &model.env / *borrow
        ))
}

/// Converts a [`planx::Effect`] into a [`timelines::Effect`]
///
/// The effect will have a transition time of [`Sched::epsilon`], with the `transition_time_after`
/// parameter controlling whether the transition time is before or after the timepoint indicated in the original effect.
/// Affect at action start/end should hage the transition after (to be available at action.end + epsilon),
/// while initial effects should have their transition time before (to be available at t=0).
pub fn convert_effect(
    effect: &planx::Effect,
    model: &Model,
    sched: &mut Sched,
    bindings: &Scope,
    encoding: &mut Encoding,
) -> Res<timelines::Effect> {
    if !effect.universal_quantification.is_empty() || effect.effect_expression.condition.is_some() {
        return model.env.node(effect).todo("Unsupported").failed();
    }
    let x = &effect.effect_expression;
    let args: Vec<SymAtom> = x
        .state_variable
        .arguments
        .iter()
        .map(|&arg| reify_sym(arg, model, sched, bindings, encoding))
        .try_collect()?;
    let sv = timelines::StateVar {
        fluent: model.env.fluents.get(x.state_variable.fluent).name().to_string(),
        args,
    };
    let transition_start = reify_timing(x.transition_start, model, sched, bindings)?;
    let transition_end = reify_timing(x.transition_end, model, sched, bindings)?;
    let i = TimeItv::at(transition_start);
    let (op, mutex_end) = match x.operation {
        planx::EffectOp::Assign(v) => (
            EffectOp::Assign(reify_expression_to_term(v, Some(i), model, sched, bindings, encoding)?),
            sched.new_opt_timepoint(bindings.presence),
        ),
        planx::EffectOp::Increase(v) => (
            EffectOp::Step(reify_expression_to_term(v, Some(i), model, sched, bindings, encoding)?),
            sched.new_opt_timepoint(bindings.presence),
        ),
        planx::EffectOp::Decrease(v) => (
            EffectOp::Step(-reify_expression_to_term(v, Some(i), model, sched, bindings, encoding)?),
            sched.new_opt_timepoint(bindings.presence),
        ),
        planx::EffectOp::Erase => (EffectOp::Erase, transition_end),
    };
    let eff = timelines::Effect {
        transition_start,
        transition_end,
        mutex_end,
        state_var: sv,
        operation: op,
        prez: bindings.presence,
        source: bindings.source,
    };
    Ok(eff)
}

/// Add all required default negative values as effects just before the origin.
pub fn add_closed_world_negative_effects(reqs: &RequiredValues, model: &Model, sched: &mut Sched) {
    // time at which the negative values are established. This is -1 so that it can be overrided by an initial effect (at 0).
    // The transition is on `[-2, -1]` because effects cannot be instantaneous
    let t = Time::from(-1);

    // all state variables that may require a `0` value, which encodes `false` for predicates
    // we will only place a negative effect for those state variables.
    let req_state_vars = reqs.state_variables(|v| v == 0);

    for sv in req_state_vars {
        if model.env.fluents.get(sv.fluent).return_type != planx::Type::Bool {
            continue; // this is not a boolean fluent and thus not eligible for the closed world assumption
        }
        let args: Vec<SymAtom> = sv.params.0.into_iter().map(SymAtom::from).collect_vec();
        let sv = timelines::StateVar {
            fluent: model.env.fluents.get(sv.fluent).name().to_string(),
            args,
        };
        // we manually create the mutex-end since it may have a negative value if canceledd by an initial positive effect
        let mutex_end: Time = sched.model.new_ivar(-1, INT_CST_MAX, "_").into();
        let eff = timelines::Effect {
            transition_start: t - sched.epsilon,
            transition_end: t,
            mutex_end,
            state_var: sv,
            operation: EffectOp::FALSE_ASSIGNMENT,
            prez: Lit::TRUE,
            // no action source as it is part of the problem definition
            source: None,
        };
        sched.add_effect(eff);
    }
}

/// Converts a set of effects *from the same action* into an equivalent set compatible with PDDL set semantics.
///
/// In classical planning and PDDL, action effects are split into a *set* of positive (add) effects and a *set* of negative (delete) effects.
/// The formula to compute the new state is `S \ del_effs U add_effs`.
///
/// This has a few consequences that make it differ from our own semantics of effects, namely:
///  - it is allowed to have the same add/del effect multiple times (they would be unified in the set)
///  - if there is both an add and a delete effect of the same fact, the delete effect is cancelleted on (add-after-delete)
///
/// This methods modifies the set of effects passed to adhere to this semantic. In particular, it will weaken the presence of some of the effects
/// to make it absent if there is another effect overriding it.
pub fn convert_to_pddl_set_semantics(effs: Vec<Effect>, sched: &mut Sched) -> Vec<Effect> {
    let mut with_set_semantics = Vec::with_capacity(effs.len());
    for (eid, e) in effs.iter().enumerate() {
        // helper function to check whether `e` can be overriden by another effect `o` (with index `oid` in the effect list)
        let possible_overriden_by = |oid: usize, o: &Effect| -> bool {
            let cancellable = match (&e.operation, &o.operation) {
                // the delete can be overriden by the add (add-after-delete semantics)
                (&EffectOp::FALSE_ASSIGNMENT, &EffectOp::TRUE_ASSIGNMENT) => true,
                // the two effects are of the same kind, the currend (eid) can be overriden by one appearing earlier in the effect list
                (&EffectOp::TRUE_ASSIGNMENT, &EffectOp::TRUE_ASSIGNMENT) => eid > oid,
                (&EffectOp::FALSE_ASSIGNMENT, &EffectOp::FALSE_ASSIGNMENT) => eid > oid,
                // an add cannot be overriden by a delete
                (&EffectOp::TRUE_ASSIGNMENT, &EffectOp::FALSE_ASSIGNMENT) => false,
                // an erase behaves as a delete: it is overriden by an add, and by an (equally strong) delete
                (&EffectOp::Erase, &EffectOp::TRUE_ASSIGNMENT) => true,
                (&EffectOp::Erase, &EffectOp::FALSE_ASSIGNMENT) => true,
                (&EffectOp::Erase, &EffectOp::Erase) => eid > oid,
                // but neither an add nor a delete can be overriden by an erase
                (&EffectOp::TRUE_ASSIGNMENT | &EffectOp::FALSE_ASSIGNMENT, &EffectOp::Erase) => false,
                (_, _) => todo!("Not a boolean state variable or non-constant assignment"), // TODO: make it truly unreachable
            };

            cancellable
                // they are on the same fluent
                && e.state_var.fluent == o.state_var.fluent
                // they can be placed at the same timepoit
                && sched
                    .model
                    .var_domain(e.transition_end)
                    .overlaps(&sched.model.var_domain(o.transition_end))
                // they arguments are compatible
                && e.state_var
                    .args
                    .iter()
                    .map(|a1| sched.model.var_domain(*a1))
                    .zip_eq(o.state_var.args.iter().map(|a2| sched.model.var_domain(*a2)))
                    .all(|(d1, d2)| d1.overlaps(&d2))
        };

        // Required condition for the current effect to be active
        // initially containing only its presence, but we will had a literal for each other effect that may override it
        let mut active = ConjunctionBuilder::new();
        active.push(e.prez);

        // build a set of effects that *may* override this one (this is supposed to be reasonably fast and avoid modifying the model)
        let possible_overriders = effs
            .iter()
            .enumerate()
            .filter(|(oid, o)| possible_overriden_by(*oid, o))
            .map(|(_, o)| o)
            .collect_vec();

        for overrider in possible_overriders {
            // conjunction of literals that, when all true, means the effect is overriden
            // not that we only iterate on effects that are one the same fluent already
            let mut override_conditions = ConjunctionBuilder::new();

            // overrider must be present
            override_conditions.push(overrider.prez);
            // overrider must be placed at the same time
            override_conditions.push(sched.model.reify(eq(e.transition_start, overrider.transition_start)));
            // overrider must have the same state variable arguments
            for (a1, a2) in e.state_var.args.iter().zip_eq(overrider.state_var.args.iter()) {
                override_conditions.push(eq(*a1, *a2).reified(&mut sched.model));
            }
            let conjunction = override_conditions.build();
            let cancelled_by = sched.model.reify(conjunction);

            // record the overriden possibility into the conditions for the effect activity
            active.push(!cancelled_by);
        }
        let active = active.build();
        let active = sched.model.reify(active);
        debug_assert_eq!(sched.model.presence(active), Lit::TRUE);

        if !active.absurd() {
            let mut eff = e.clone();
            eff.prez = active;
            with_set_semantics.push(eff);
            // record that the `active` is a subscope of `e.prez`
            // this is useful to allow finer reasoning on the scope of expressions
            // Its absence may also cause our pedantic checks to fail (because they are overly careful)
            sched.model.state.add_implication(active, e.prez);
        }
    }
    with_set_semantics
}

pub fn reify_timing(t: Timestamp, model: &Model, sched: &mut Sched, binding: &Scope) -> Res<Time> {
    let tp = reify_timeref(t.reference, model, sched, binding)?;
    let Some(delay) = t.delay.as_integer() else {
        return Message::error("Non integer delay. Consider using the 'intify' transformation.").failed();
    };
    Ok(tp + delay + t.num_dt)
}
pub fn reify_timeref(t: TimeRef, _model: &Model, sched: &Sched, binding: &Scope) -> Res<Time> {
    match t {
        TimeRef::Origin => Ok(sched.origin),
        TimeRef::Horizon => Ok(sched.horizon),
        TimeRef::ActionStart => Ok(binding.start),
        TimeRef::ActionEnd => Ok(binding.end),
        _ => Message::todo(format!("unsupported timeref {t:?}")).failed(),
    }
}
pub fn reify_interval(t: TimeInterval, model: &Model, sched: &mut Sched, binding: &Scope) -> Res<TimeItv> {
    Ok(TimeItv {
        start: reify_timing(t.start, model, sched, binding)?,
        end: reify_timing(t.end, model, sched, binding)?,
    })
}

pub fn reify_sym(
    eid: ExprId,
    model: &Model,
    sched: &mut Sched,
    binding: &Scope,
    encoding: &mut Encoding,
) -> Res<SymAtom> {
    reify_expression_impl(eid, None, model, sched, binding, encoding).map(|e| flatten_expression(e, sched, binding))
}

pub fn reify_constant(
    e: ExprId,
    model: &Model,
    sched: &mut Sched,
    scope: &Scope,
    encoding: &mut Encoding,
) -> Res<IntCst> {
    let reif = reify_expression_impl(e, None, model, sched, scope, encoding)?;
    let reif = flatten_expression(reif, sched, scope);
    let cst = IntCst::try_from(reif).map_err(|_| model.env.node(e).todo("non constant term unsupported"))?;
    Ok(cst)
}

pub fn reify_expression_to_term(
    e: ExprId,
    time: Option<TimeItv>,
    model: &Model,
    sched: &mut Sched,
    scope: &Scope,
    encoding: &mut Encoding,
) -> Res<IntTerm> {
    let reif = reify_expression(e, time, model, sched, scope, encoding)?;
    Ok(flatten_expression(reif, sched, scope))
}

pub fn reify_expression<T: Into<TimeItv>>(
    e: ExprId,
    time: Option<T>,
    model: &Model,
    sched: &mut Sched,
    binding: &Scope,
    encoding: &mut Encoding,
) -> Res<IntExp> {
    reify_expression_impl(e, time.map(|t| t.into()), model, sched, binding, encoding)
}
pub fn reify_expression_impl(
    e: ExprId,
    time: Option<TimeItv>,
    model: &Model,
    sched: &mut Sched,
    binding: &Scope,
    encoding: &mut Encoding,
) -> Res<IntExp> {
    let e = model.env.node(e);
    use planx::Expr::*;
    match e.expr() {
        Bool(true) => Ok(1.into()),
        Bool(false) => Ok(0.into()),
        Real(r) if r.denom() == 1 => {
            if let Ok(i) = IntCst::try_from(r.numer()) {
                Ok(i.into())
            } else {
                e.todo(format!(
                    "Cannot be converted to an {}",
                    aries_solver::core::INT_TYPE_NAME
                ))
                .failed()
            }
        }
        planx::Expr::Object(object) => {
            let id = sched
                .objects
                .object_id(object.name().as_str())
                .ok_or_else(|| e.invalid("Object has no associated value"))?;
            Ok(id.into())
        }
        planx::Expr::Param(param) => binding
            .args
            .get(param.name())
            .copied()
            // .inspect(|id| println!("{:?}-{:?}", id.lower_bound(&sched.model), id.upper_bound(&sched.model)))
            .map(|id| id.into())
            .ok_or_else(|| param.name().invalid("unknown parameter")),
        StateVariable(fluent, args) => {
            let Some(time) = time else {
                return e
                    .invalid("this is a state variable and cannot be interpreted without a temporal context")
                    .failed();
            };
            let fluent = model.env.fluents.get(*fluent);
            let reified_var = sched
                .model
                .new_optional_ivar(INT_CST_MIN, INT_CST_MAX, binding.presence, "");
            let reified_args = args
                .iter()
                .map(|&arg| {
                    reify_expression(arg, Some(time), model, sched, binding, encoding)
                        .map(|arg_expr| flatten_expression(arg_expr, sched, binding))
                })
                .collect::<Res<Vec<IntTerm>>>()?;
            let state_var = StateVar {
                fluent: fluent.name().to_string(),
                args: reified_args,
            };
            let reif = HasValueAt {
                state_var,
                value: reified_var.into(),
                period: time,
                prez: binding.presence,
                source: binding.source,
                borrow: None,
            };
            let reif = ConditionExpression::HasValue(reif).scoped(binding.presence);
            reif.constraint
                .add_required_values(&mut encoding.required_values, model, &sched);
            sched.add_constraint(reif);
            Ok(reified_var.into())
        }
        planx::Expr::App(Fun::Plus, args) => {
            let mut sum = IntExp::zero();
            for arg in args {
                sum += reify_expression(*arg, time, model, sched, binding, encoding)?;
            }
            Ok(sum)
        }
        planx::Expr::App(Fun::Minus, args) if args.len() == 1 => {
            // unary minus: negation of the argument
            let mut sum = IntExp::zero();
            sum -= reify_expression(args[0], time, model, sched, binding, encoding)?;
            Ok(sum)
        }
        planx::Expr::App(Fun::Minus, args) if args.len() == 2 => {
            let mut sum = IntExp::zero();
            sum += reify_expression(args[0], time, model, sched, binding, encoding)?;
            sum -= reify_expression(args[1], time, model, sched, binding, encoding)?;
            Ok(sum)
        }
        planx::Expr::App(Fun::Mul, args) if args.len() == 2 => {
            // arg1 * arg2
            let arg1 = reify_expression(args[0], time, model, sched, binding, encoding)?;
            let arg2 = reify_expression(args[1], time, model, sched, binding, encoding)?;
            // first lets check if one of the terms is a constant, in which case we can just multipy the current sum expression
            let expr = if let Ok(cst) = IntCst::try_from(arg1.clone()) {
                arg2 * cst
            } else if let Ok(cst) = IntCst::try_from(arg2.clone()) {
                arg1 * cst
            } else {
                // We have two terms with variables, meaning this is not a linear expression and we will need the multiplication constraint.
                //
                // At this point, the two arguments are arbitrary linear sums, each potentially containing several variables
                // Lets transform them into linear terms (with a single variable) and split them into their constituing parts.
                // arg1 -> (a1 * x1 + b1)
                let arg1 = flatten_expression(arg1, sched, binding);
                let a1 = arg1.scaled_var.factor;
                let x1 = arg1.scaled_var.var;
                let b1 = arg1.constant;
                // same for arg2
                let arg2 = flatten_expression(arg2, sched, binding);
                let a2 = arg2.scaled_var.factor;
                let x2 = arg2.scaled_var.var;
                let b2 = arg2.constant;
                // the mul (arg1 * arg2) is now equivalent to:
                // (a1 * x1 + b1) * (a2 * x2 + b2)
                // We will expand it to the following linear sum:
                // (a1 * a2 * x1 * x2) + (a1 * x1 * b2) + (a2 * x2 * b1) + (b1 * b2)
                //
                // For this to be a valid linear sum we need a new variable x1x2 enforced to be equal to (x1 * x2)
                let x1x2 = sched
                    .model
                    .new_optional_variable(INT_CST_MIN, INT_CST_MAX, binding.presence);
                sched.model.enforce_scoped(eq_mul(x1x2, x1, x2), [binding.presence]);
                // now lets add all components of our sum:
                let mut sum = LinSum::zero();
                sum += x1x2 * a1 * a2;
                sum += x1 * a1 * b2;
                sum += x2 * a2 * b1;
                sum += b1 * b2;
                sum
            };
            Ok(expr)
        }
        planx::Expr::App(Fun::ExactDiv, args) if args.len() == 2 => {
            // numer / denom
            let numer = reify_expression(args[0], time, model, sched, binding, encoding)?;
            let denom = reify_expression(args[1], time, model, sched, binding, encoding)?;
            if let Ok(cst_denom) = IntCst::try_from(denom.clone())
                && cst_denom != 0
                && let Some(expr) = numer.clone().try_divide(cst_denom)
            {
                // denom is a constant and numer is a linear expression that can be divided exactly
                // while keeping everything integer.
                Ok(expr)
            } else {
                // General case: the result is placed in a new integer variable `quotient`.
                // The division has a real semantics, but it is known to be exact (which is guaranteed by the
                // `intify` preprocessing that introduces it): `numer = quotient * denom`.
                // Enforcing it explicitly guarantees that we never accept a non-integer result (which would deviate
                // from the real semantics) if this guarantee was violated.
                // We additionally post the integer division constraint (`quotient = numer / denom`), which is
                // redundant with the exactness constraint except for imposing `denom != 0`, but propagates better.
                let numer = reify_to_var(numer, sched, binding);
                let denom = reify_to_var(denom, sched, binding);
                let quotient = sched
                    .model
                    .new_optional_variable(INT_CST_MIN, INT_CST_MAX, binding.presence);
                sched
                    .model
                    .enforce_scoped(eq_div(quotient, numer, denom), [binding.presence]);
                sched
                    .model
                    .enforce_scoped(eq_mul(numer, quotient, denom), [binding.presence]);
                Ok(quotient.into())
            }
        }

        planx::Expr::ViolationCount(x) => {
            let sum = if let Some(values) = encoding.preferences.get(x.as_str()) {
                values
                    .iter()
                    .fold(LinSum::zero(), |acc, v| acc + bool2int(!v, &mut sched.model))
            } else {
                LinSum::zero()
            };
            Ok(sum)
        }
        planx::Expr::PlanLength => Ok(sched.num_actions.into()),
        planx::Expr::Makespan => Ok(sched.makespan.into()),
        _ => e.todo(format!("not supported [{e}]")).failed(),
    }
}

/// Returns a variable that is equal to the expression in the scope of the binding.
///
/// The expression's variable is reused if the expression is a single variable, otherwise a new variable is introduced.
fn reify_to_var(e: IntExp, sched: &mut Sched, binding: &Scope) -> Var {
    let single_var = IntTerm::try_from(e.clone())
        .and_then(VarCst::try_from)
        .and_then(Var::try_from);
    match single_var {
        Ok(var) => var,
        Err(_) => {
            let var = sched
                .model
                .new_optional_variable(INT_CST_MIN, INT_CST_MAX, binding.presence);
            sched.model.enforce_scoped(eq(var, e), [binding.presence]);
            var
        }
    }
}

pub fn flatten_expression(e: IntExp, sched: &mut Sched, binding: &Scope) -> IntTerm {
    if let Ok(term) = IntTerm::try_from(e.clone()) {
        term
    } else {
        e.reify(binding.presence, &mut sched.model)
    }
}
