use crate::{
    core::{Lit, Var},
    lang::{BoolExpr, ModelView},
    prelude::{Conjunction, Dom, implies},
    reasoners::cp::div::DivPropagator,
};
use std::fmt::{Debug, Formatter};

/// Represents the constraint `lhs = dividend / divisor`.
///
/// The division is the truncated integer division (rounding towards zero), as for the `/` operator in Rust.
/// E.g. `7 / 2 = 3`, `-7 / 2 = -3`, `7 / -2 = -3` and `-7 / -2 = 3`.
///
/// The constraint can only be satisfied if `divisor != 0`.
#[derive(Eq, PartialEq, Hash, Clone)]
pub struct EqDiv {
    lhs: Var,
    dividend: Var,
    divisor: Var,
}

impl EqDiv {
    pub fn new(lhs: impl Into<Var>, dividend: impl Into<Var>, divisor: impl Into<Var>) -> Self {
        Self {
            lhs: lhs.into(),
            dividend: dividend.into(),
            divisor: divisor.into(),
        }
    }
}

impl<Ctx: ModelView> BoolExpr<Ctx> for EqDiv {
    fn enforce_if(&self, implicant: Lit, ctx: &mut Ctx) {
        let valid = ctx.presence(implicant);

        for var in [self.lhs, self.dividend, self.divisor] {
            ctx.add_assertion(implies(valid, ctx.presence(var)));
        }

        let propagator = DivPropagator {
            quotient: self.lhs,
            dividend: self.dividend,
            divisor: self.divisor,
            active: implicant,
            valid,
        };
        ctx.enforce_user_propagator(propagator);
    }

    fn conj_scope(&self, ctx: &Ctx) -> Conjunction {
        Conjunction::from([
            ctx.presence(self.lhs),
            ctx.presence(self.dividend),
            ctx.presence(self.divisor),
        ])
    }
}

impl Debug for EqDiv {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} = {:?} / {:?}", self.lhs, self.dividend, self.divisor)
    }
}

#[cfg(test)]
mod test {
    use crate::core::IntCst;
    use crate::model::Model;
    use crate::prelude::*;
    use itertools::Itertools;

    /// All `[dividend, divisor, quotient]` tuples in the given bounds that satisfy the constraint.
    fn expected_solutions(n: (IntCst, IntCst), d: (IntCst, IntCst), q: (IntCst, IntCst)) -> Vec<Vec<IntCst>> {
        let mut sols = Vec::new();
        for n in n.0..=n.1 {
            for d in d.0..=d.1 {
                if d != 0 && q.0 <= n / d && n / d <= q.1 {
                    sols.push(vec![n, d, n / d]);
                }
            }
        }
        sols.sort();
        sols
    }

    #[test]
    fn test_enumerate_solutions() {
        let bounds = [
            [(-7, 7), (-3, 3), (-7, 7)],
            [(-20, 20), (-5, 5), (-2, 2)],
            [(0, 20), (-5, 5), (-3, 3)],
            [(-20, 20), (0, 0), (-20, 20)],
            [(-20, -10), (-20, 20), (1, 1)],
        ];
        for [n, d, q] in bounds {
            let mut model: Model<String> = Model::new();
            let dividend = model.new_ivar(n.0, n.1, "n");
            let divisor = model.new_ivar(d.0, d.1, "d");
            let quotient = model.new_ivar(q.0, q.1, "q");
            model.enforce(eq_div(quotient, dividend, divisor));
            let mut solver = Solver::new(model);
            let sols = solver
                .enumerate(&[dividend, divisor, quotient], SearchLimit::None)
                .unwrap_or_default()
                .into_iter()
                .sorted()
                .collect_vec();
            assert_eq!(sols, expected_solutions(n, d, q), "{q:?} = {n:?} / {d:?}");
        }
    }

    #[test]
    fn test_enumerate_solutions_conditional() {
        let (n, d, q) = ((-7, 7), (-3, 3), (-3, 3));
        let mut model: Model<String> = Model::new();
        let active = model.new_bvar("active").true_lit();
        let dividend = model.new_ivar(n.0, n.1, "n");
        let divisor = model.new_ivar(d.0, d.1, "d");
        let quotient = model.new_ivar(q.0, q.1, "q");
        eq_div(quotient, dividend, divisor).enforce_if(active, &mut model);
        let mut solver = Solver::new(model);
        let sols = solver
            .enumerate(&[active.variable(), dividend, divisor, quotient], SearchLimit::None)
            .unwrap()
            .into_iter()
            .sorted()
            .collect_vec();

        let mut expected = Vec::new();
        // when inactive, all values are allowed
        for n in n.0..=n.1 {
            for d in d.0..=d.1 {
                for q in q.0..=q.1 {
                    expected.push(vec![0, n, d, q]);
                }
            }
        }
        // when active, only the solutions of the division
        for sol in expected_solutions(n, d, q) {
            expected.push([vec![1], sol].concat());
        }
        expected.sort();
        assert_eq!(sols, expected);
    }

    #[test]
    fn test_enumerate_solutions_optional() {
        // all variables are optional and the constraint is only enforced when they are present
        let (n, d, q) = ((-7, 7), (-3, 3), (-3, 3));
        let mut model: Model<String> = Model::new();
        let prez = model.new_bvar("prez").true_lit();
        let dividend = model.new_optional_ivar(n.0, n.1, prez, "n");
        let divisor = model.new_optional_ivar(d.0, d.1, prez, "d");
        let quotient = model.new_optional_ivar(q.0, q.1, prez, "q");
        model.enforce(eq_div(quotient, dividend, divisor));
        // when present, the problem is unsatisfiable (0 is not allowed as divisor)
        let divisor_zero = model.new_optional_ivar(0, 0, prez, "zero");
        model.enforce(eq_div(quotient, dividend, divisor_zero));
        let mut solver = Solver::new(model);
        let sols = solver
            .enumerate(&[prez.variable()], SearchLimit::None)
            .unwrap()
            .into_iter()
            .collect_vec();
        // only solution is when variables are absent
        assert_eq!(sols, vec![vec![0]]);
    }
}
