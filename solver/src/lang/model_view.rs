use std::fmt::Debug;

use crate::lang::CoreExpr;
use crate::model::Model;
use crate::{
    backtrack::DecLvl,
    core::{state::Evaluable, views::Dom},
    model::Label,
    prelude::*,
    reasoners::cp::UserPropagator,
};

/// Trait that abstracts the core capabilities of a mutable [`Model`] and used as backend for posting constraints
/// to the model.
pub trait ModelView: Dom {
    fn new_bool_var(&mut self) -> Lit;
    fn new_optional_bool_var(&mut self, presence: Lit) -> Lit;
    fn new_optional_var(&mut self, lb: IntCst, ub: IntCst, presence: Lit) -> Var;
    fn get_implicant(&mut self, e: CoreExpr) -> Lit;
    fn reify(&mut self, e: CoreExpr) -> Lit;
    fn add_implies(&mut self, l: Lit, e: CoreExpr);

    /// Given a set of scope literals, return a (possibly new) scope literal that
    /// exactly represents the intersection of thoses scope.
    ///
    /// One can retrieve the intersected scope with [`Self::decompose_scope`].
    fn conjunctive_scope(&mut self, lits: &[Lit]) -> Lit;

    /// Returns a literal that is always true and with scope `scope`.
    ///
    /// The purpose of this method is to avoid creating several tautological literals per scope.
    fn tautology_of_scope(&mut self, scope: Lit) -> Lit;

    /// Given a scope literal, returns an equivalent conjunction of scope literals.
    ///
    /// This method is the inverse of [`Self::conjunctive_scope`] and allows breaking an intersection scope into its intersected components.
    /// If the scope is not an intersection scope, it will return the intersection with a single element.
    fn decompose_scope(&self, scope: Lit) -> Conjunction;

    /// Returns the list of literals that are known to be always implied by `l`.
    ///
    /// The method may not find all possible implications.
    ///
    /// Currently, it will only detect that for implication explicitly declared with [`Domains::add_implication`] (which is only intended for scope literals).
    fn statically_implied_by(&self, l: Lit) -> impl Iterator<Item = Lit>;

    /// Returns `true` if the literal is tautological in this model (entailed at the root level).
    fn statically_entailed(&self, l: Lit) -> bool;

    /// Adds a user-provided propagator to the CP engine, treated as a black-box by the engine.
    fn enforce_user_propagator(&mut self, propagator: impl UserPropagator + 'static);

    /// Declares that at most one of the `members` is true when `scope` holds (see [`crate::model::AmoGroup`]).
    /// This is a structural annotation for the search: the property must be enforced by constraints of the model.
    fn add_amo_group(&mut self, scope: Lit, members: Vec<Lit>);

    /// Half-reifies a boolean expression into a literal `l` such that `l -> bool_expr`
    /// and returns `l`.
    ///
    /// The returned literal will have the same scope as the boolean expression (and notably will be optional if
    /// the bool expression is not always defined).
    ///
    /// Reference for half-reification: "Half Reification and Flattening" (Feydy et al)
    fn half_reify(&mut self, bool_expr: impl BoolExpr<Self>) -> Lit
    where
        Self: Sized,
    {
        bool_expr.implicant(self)
    }

    /// Enforces the boolean expression to be always true *when in scope*.
    ///
    /// This method is provided for convenience for models without optional variables (where constraints are always in scope).
    /// When having models with optional variables, it should always be preferred to use [`Self::enforce_scoped`] that allows
    /// specifying the scope of a constraint explicitly.
    fn enforce(&mut self, bool_expr: impl BoolExpr<Self>)
    where
        Self: Sized,
    {
        bool_expr.enforce(self);
    }

    /// Enforces the boolean expression to be always, when we are in the provided scope.
    ///
    /// The scope may be *smaller* than the one of the boolean expression: it must only hold that
    /// when `scope` is entailed, the boolean expression is defined.
    fn enforce_scoped(&mut self, bool_expr: impl BoolExpr<Self>, scope: impl Into<Conjunction>)
    where
        Self: Sized,
    {
        let scope = scope.into();
        let scope = self.conjunctive_scope(&scope);
        // retrieve or create an optional variable that is always true in the scope
        let tauto = self.tautology_of_scope(scope);

        bool_expr.enforce_if(tauto, self);
    }

    /// Enforces that if `condition` is *present* and *entailed*, then the boolean expression must be satisfied (and thus defined).
    ///
    /// IMPORTANT: it MUST be the case that, whenever `condition` is present, then the boolean expression must be defined.
    /// See [`Self::opt_enforce_if`] for a variant that relaxes this requirements (with different semantics.)
    fn enforce_if(&mut self, condition: Lit, bool_expr: impl BoolExpr<Self>)
    where
        Self: Sized,
    {
        bool_expr.enforce_if(condition, self);
    }

    /// Enforces that when `condition` is present and entailed, the boolean expression is satisfied or undefined (out of scope).
    fn opt_enforce_if(&mut self, condition: Lit, bool_expr: impl BoolExpr<Self>)
    where
        Self: Sized,
    {
        bool_expr.opt_enforce_if(condition, self);
    }

    /// Adds a debug assertion on solutions, i.e., an expression that is assumed to always evaluate to true.
    ///
    /// IMPORTANT: the assertion has NO effect on the solving process and only checked on solutions when debug assertions are enabled (not in release mode)
    #[track_caller]
    fn add_assertion<Expr: Evaluable<Value = bool> + Debug + Send + Sync + 'static>(&mut self, condition: Expr) {
        // The assertion is costly to create and evaluate so it is only active when debug assertions are activated
        if cfg!(debug_assertions) {
            // a specifying `UserPropagator` that never propagates but provides a method to check that it is satified
            struct SolutionAssertion {
                cond: std::sync::Arc<dyn Evaluable<Value = bool> + Send + Sync>,
                debug: String,
                source: String,
            }
            impl Debug for SolutionAssertion {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.debug_struct("SolutionAssertion")
                        .field("expression", &self.debug)
                        .field("source", &self.source)
                        .finish()
                }
            }

            impl UserPropagator for SolutionAssertion {
                fn get_propagators(&self) -> Vec<crate::reasoners::cp::DynPropagator> {
                    // no propagators to record, so nothing will happen for this constraint
                    vec![]
                }

                fn satisfied(&self, sol: &Solution) -> bool {
                    // the extract solution step is unnecessarily costly (copying the domains of each assertion to validate)
                    self.cond.as_ref().evaluate(sol) != Some(false)
                }
            }
            let debug = format!("{condition:?}");
            let caller = std::panic::Location::caller();
            let source = format!("{}:{}", caller.file(), caller.line());
            let checker = SolutionAssertion {
                cond: std::sync::Arc::new(condition),
                debug,
                source,
            };
            self.enforce_user_propagator(checker);
        }
    }
}

/// Convenience trait for anything that wraps a [`Model`]. Implementing [`ModelWrapper`] will automatically derive
/// [`ModelView`].
pub trait ModelWrapper {
    type Lbl: Label;
    fn get_model(&self) -> &Model<Self::Lbl>;
    fn get_model_mut(&mut self) -> &mut Model<Self::Lbl>;
}
impl<L: Label> ModelWrapper for Model<L> {
    type Lbl = L;

    fn get_model(&self) -> &Model<Self::Lbl> {
        self
    }

    fn get_model_mut(&mut self) -> &mut Model<Self::Lbl> {
        self
    }
}

impl<T> ModelView for T
where
    T: ModelWrapper + Dom,
{
    fn new_bool_var(&mut self) -> Lit {
        self.get_model_mut().new_variable(0, 1).geq(1)
    }
    fn new_optional_bool_var(&mut self, presence: Lit) -> Lit {
        self.get_model_mut().new_optional_variable(0, 1, presence).geq(1)
    }
    fn new_optional_var(&mut self, lb: IntCst, ub: IntCst, presence: Lit) -> Var {
        self.get_model_mut().new_optional_variable(lb, ub, presence)
    }
    fn get_implicant(&mut self, e: CoreExpr) -> Lit {
        self.get_model_mut().half_reify(e.clone())
    }
    fn reify(&mut self, e: CoreExpr) -> Lit {
        self.get_model_mut().reify_core(e, false)
    }

    fn add_implies(&mut self, l: Lit, e: CoreExpr) {
        self.get_model_mut().enforce_if(l, e);
    }

    fn conjunctive_scope(&mut self, presence_variables: &[Lit]) -> Lit {
        self.get_model_mut().get_conjunctive_scope(presence_variables)
    }
    fn tautology_of_scope(&mut self, scope: Lit) -> Lit {
        self.get_model_mut().get_tautology_of_scope(scope)
    }

    fn enforce_user_propagator(&mut self, propagator: impl UserPropagator + 'static) {
        self.get_model_mut().enforce_user_propagator(propagator);
    }

    fn add_amo_group(&mut self, scope: Lit, members: Vec<Lit>) {
        self.get_model_mut().add_amo_group(scope, members);
    }

    fn decompose_scope(&self, scope: Lit) -> Conjunction {
        self.get_model()
            .shape
            .conjunctive_scopes
            .conjuncts(scope)
            .map(Conjunction::from_iter)
            .unwrap_or(Conjunction::from(scope))
    }

    fn statically_implied_by(&self, l: Lit) -> impl Iterator<Item = Lit> {
        self.get_model().state.implied_by(l)
    }

    fn statically_entailed(&self, l: Lit) -> bool {
        let m = &self.get_model().state;
        m.entails(l) && m.entailing_level(l) == DecLvl::ROOT
    }
}
