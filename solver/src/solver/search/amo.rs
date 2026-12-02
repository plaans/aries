//! Support for the at-most-one groups declared in the model (see [`crate::model::AmoGroup`]) in the search.

use std::collections::HashMap;

use crate::collections::ref_store::RefMap;
use crate::model::Model;
use crate::prelude::*;

/// Index of the groups of each variable, for the variables with a literal in an at-most-one group.
#[derive(Clone, Default)]
pub struct GroupMembership {
    /// Number of groups of the model already processed.
    num_processed: usize,
    /// For each variable, the groups in which one of its literals is a member.
    groups: RefMap<Var, Vec<u32>>,
    /// Scope and members of each group.
    members: Vec<(Lit, Vec<Lit>)>,
}

impl GroupMembership {
    /// Processes the groups declared in the model since the last call.
    pub fn import<Lbl>(&mut self, model: &Model<Lbl>) {
        let groups = &model.shape.amo_groups;
        for (id, group) in groups.iter().enumerate().skip(self.num_processed) {
            self.members.push((group.scope, group.members.clone()));
            for &member in &group.members {
                if member.variable() == Var::ZERO {
                    continue; // constant literal
                }
                (self.groups.get_mut_or_insert(member.variable(), Vec::new)).push(id as u32);
            }
        }
        self.num_processed = groups.len();
    }

    /// True if no group was declared.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// All groups of which a literal of the variable is a member.
    fn groups_of(&self, var: Var) -> impl Iterator<Item = u32> + '_ {
        self.groups.get(var).into_iter().flatten().copied()
    }

    /// The variables of the members of all groups of which a literal of `var` is a member
    /// (with repetitions, and including `var` itself).
    pub fn mates(&self, var: Var) -> impl Iterator<Item = Var> + '_ {
        (self.groups_of(var)).flat_map(|g| self.members[g as usize].1.iter().map(|m| m.variable()))
    }

    /// The member to set to true instead of deciding on `var`, if `var` belongs to a group whose scope holds
    /// and none of whose members is true.
    ///
    /// Among the undecided members, the one with the highest `hint` is chosen (see [`ValueHints`]), ties being
    /// broken by the highest `score` (e.g. activity), then by the first in the order of the members.
    pub fn grouped_decision<Lbl>(
        &self,
        var: Var,
        model: &Model<Lbl>,
        hint: impl Fn(Lit) -> Option<f32>,
        score: impl Fn(Var) -> f32,
    ) -> Option<Lit> {
        let undecided =
            |m: Lit| !model.entails(m) && !model.entails(!m) && model.state.present(m.variable()) == Some(true);
        for g in self.groups_of(var) {
            let (scope, members) = &self.members[g as usize];
            if !model.entails(*scope) || members.iter().any(|&m| model.entails(m)) {
                continue;
            }
            let key = |m: Lit| (hint(m).unwrap_or(0.0), score(m.variable()));
            let choice = (members.iter().copied().filter(|&m| undecided(m)))
                // `max_by` returns the last maximum: reverse to get the first one
                .rev()
                .max_by(|a, b| {
                    let (ka, kb) = (key(*a), key(*b));
                    ka.0.total_cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
                });
            if choice.is_some() {
                return choice;
            }
        }
        None
    }
}

/// Preferences on the value of literals, in `[0, 1]`: the higher, the more the literal is expected to be true.
///
/// They define the order in which the members of an at-most-one group are tried by a grouped decision.
/// Typical sources are the last solution (1 for the true members, 0 for the others) and the values of the
/// variables in an LP relaxation (e.g. `0.6, 0.3, 0.1` for three members, which is then the preference order).
#[derive(Clone, Default)]
pub struct ValueHints {
    values: HashMap<Lit, f32>,
}

impl ValueHints {
    /// Sets the hint of the literal (and `1 - value` for its negation).
    pub fn set(&mut self, lit: Lit, value: f32) {
        assert!((0.0..=1.0).contains(&value), "value hint out of [0, 1]: {value}");
        self.values.insert(lit, value);
        self.values.insert(!lit, 1.0 - value);
    }

    pub fn get(&self, lit: Lit) -> Option<f32> {
        self.values.get(&lit).copied()
    }

    pub fn clear(&mut self) {
        self.values.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::constraints::AtMostOne;

    #[test]
    fn grouped_decision_follows_value_hints() {
        let mut m = Model::<&'static str>::new();
        let lits = (0..3).map(|_| m.new_bvar("x").true_lit()).collect::<Vec<_>>();
        m.enforce(AtMostOne::new(lits.clone()));
        let mut groups = GroupMembership::default();
        groups.import(&m);
        let decide = |hints: &ValueHints, activity: [f32; 3]| {
            let score = |v: Var| activity[lits.iter().position(|l| l.variable() == v).unwrap()];
            groups.grouped_decision(lits[2].variable(), &m, |l| hints.get(l), score)
        };
        // no hint: highest activity, then first member
        let mut hints = ValueHints::default();
        assert_eq!(decide(&hints, [0.0, 2.0, 1.0]), Some(lits[1]));
        assert_eq!(decide(&hints, [1.0, 1.0, 1.0]), Some(lits[0]));
        // e.g. values of an LP relaxation: the highest value first, regardless of the activity
        hints.set(lits[0], 0.6);
        hints.set(lits[1], 0.3);
        hints.set(lits[2], 0.1);
        assert_eq!(decide(&hints, [0.0, 2.0, 1.0]), Some(lits[0]));
        // ties on hints are broken by activity
        hints.set(lits[2], 0.6);
        assert_eq!(decide(&hints, [0.0, 2.0, 1.0]), Some(lits[2]));
        // the negation of a hinted literal has the complementary hint
        assert_eq!(hints.get(!lits[1]), Some(0.7));
    }
}
