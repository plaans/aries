use crate::{
    lang::{BoolExpr, ModelView, expr::or},
    prelude::*,
};
use aries_env_param::EnvParam;

/// Groups with at most this many literals are encoded with pairwise clauses, larger ones with a linear encoding.
/// The quadratic pairwise encoding exhausts memory on groups of several hundreds of literals.
pub static PAIRWISE_MAX: EnvParam<usize> = EnvParam::new("ARIES_AMO_PAIRWISE_MAX", "16");

/// Requires that at most one of the literals is true, ignoring absent literals.
///
/// Scope: always defined (absent literals are ignored).
///
/// Small groups (at most [`PAIRWISE_MAX`] literals) are decomposed into a binary clause `(!a or !b)` for each pair
/// of literals. Larger groups use the sequential (ladder) encoding, which is linear in the number of literals
/// and on which unit propagation is as strong as on the pairwise one: with `s_i` meaning "one of the first `i`
/// literals is true", it posts `(!l_i or s_i)`, `(!s_{i-1} or s_i)` and `(!s_{i-1} or !l_i)`.
/// In addition, the literals are declared as an at-most-one group of the model (see [`crate::model::AmoGroup`]),
/// which the search may exploit (e.g. by branching on the group as a whole).
#[derive(Debug, Clone)]
pub struct AtMostOne {
    lits: Vec<Lit>,
    /// Largest group encoded with pairwise clauses.
    pairwise_max: usize,
}

impl AtMostOne {
    pub fn new(lits: impl IntoIterator<Item = Lit>) -> Self {
        Self {
            lits: lits.into_iter().collect(),
            pairwise_max: PAIRWISE_MAX.get(),
        }
    }

    /// Overrides the largest group size for which the pairwise encoding is used (default: [`PAIRWISE_MAX`]).
    pub fn with_pairwise_max(mut self, pairwise_max: usize) -> Self {
        self.pairwise_max = pairwise_max;
        self
    }
}

impl<Ctx: ModelView> BoolExpr<Ctx> for AtMostOne {
    fn enforce_if(&self, implicant: Lit, ctx: &mut Ctx) {
        if self.lits.len() <= self.pairwise_max {
            for (i, &a) in self.lits.iter().enumerate() {
                for &b in &self.lits[i + 1..] {
                    // if both `a` and `b` are present, they cannot be both true
                    or([!a, !b]).opt_enforce_if(implicant, ctx);
                }
            }
        } else {
            // sequential encoding, `prev` is true if one of the previous literals is true
            // (the auxiliary variables only exist when the constraint is active)
            let scope = ctx.presence(implicant);
            let mut prev: Option<Lit> = None;
            for (i, &l) in self.lits.iter().enumerate() {
                let last = i + 1 == self.lits.len();
                let cur = if last {
                    None
                } else {
                    Some(ctx.new_optional_bool_var(scope))
                };
                if let Some(cur) = cur {
                    or([!l, cur]).opt_enforce_if(implicant, ctx);
                }
                if let Some(prev) = prev {
                    or([!prev, !l]).opt_enforce_if(implicant, ctx);
                    if let Some(cur) = cur {
                        or([!prev, cur]).opt_enforce_if(implicant, ctx);
                    }
                }
                prev = cur;
            }
        }
        ctx.add_amo_group(implicant, self.lits.clone());
    }

    fn conj_scope(&self, _ctx: &Ctx) -> Conjunction {
        Conjunction::tautology()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;
    use crate::solver::{SearchLimit, Solver};

    #[test]
    fn at_most_one_solutions() {
        let mut m = Model::<&'static str>::new();
        let vars = (0..4).map(|_| m.new_bvar("x")).collect::<Vec<_>>();
        let lits = vars.iter().map(|v| v.true_lit()).collect::<Vec<_>>();
        m.enforce(AtMostOne::new(lits.clone()));
        assert_eq!(m.shape.amo_groups.len(), 1);
        assert_eq!(m.shape.amo_groups[0].members, lits);
        let mut solver = Solver::new(m);
        let vars = vars.iter().map(|v| v.true_lit().variable()).collect::<Vec<_>>();
        let solutions = solver.enumerate(&vars, SearchLimit::None).unwrap();
        // all false, or exactly one true
        assert_eq!(solutions.len(), 5);
        assert!(solutions.iter().all(|s| s.iter().sum::<IntCst>() <= 1));
    }

    #[test]
    fn at_most_one_optional() {
        // absent literals are ignored
        let mut m = Model::<&'static str>::new();
        let prez = m.new_bvar("prez").true_lit();
        let a = m.new_bvar("a");
        let b = m.new_optional_bvar(prez, "b");
        m.enforce(AtMostOne::new([a.true_lit(), b.true_lit()]));
        m.enforce(a.true_lit());
        let mut solver = Solver::new(m);
        let solutions = solver
            .enumerate(&[prez.variable(), b.true_lit().variable()], SearchLimit::None)
            .unwrap();
        // `b` is false when present, unconstrained (at its default value) when absent
        assert!(solutions.iter().all(|s| s[0] == 0 || s[1] == 0));
        assert!(solutions.iter().any(|s| s[0] == 1));
    }

    #[test]
    fn at_most_one_sequential_encoding() {
        for pairwise_max in [0, 100] {
            let mut m = Model::<&'static str>::new();
            let scope = m.new_bvar("scope").true_lit();
            let vars = (0..6).map(|_| m.new_bvar("x")).collect::<Vec<_>>();
            let lits = vars.iter().map(|v| v.true_lit()).collect::<Vec<_>>();
            AtMostOne::new(lits.clone())
                .with_pairwise_max(pairwise_max)
                .enforce_if(scope, &mut m);
            let mut vars = vars.iter().map(|v| v.true_lit().variable()).collect::<Vec<_>>();
            vars.push(scope.variable());
            let mut solver = Solver::new(m);
            let solutions = solver.enumerate(&vars, SearchLimit::None).unwrap();
            let active = solutions.iter().filter(|s| s[6] == 1).collect::<Vec<_>>();
            // when active: all false, or exactly one true
            assert_eq!(active.len(), 7, "pairwise_max: {pairwise_max}");
            assert!(active.iter().all(|s| s[..6].iter().sum::<IntCst>() <= 1));
            // inactive: unconstrained
            assert_eq!(solutions.len() - active.len(), 64, "pairwise_max: {pairwise_max}");
        }
    }
}
