//! The bound constraints of the LP reasoner, with the watches on their triggers and the ones waiting to be applied.

use crate::backtrack::DecLvl;
use crate::collections::ref_store::RefVec;
use crate::core::Lit;
use crate::core::literals::{Conjunction, Watches};
use crate::core::views::Dom;

use super::{BoundConstraintId, BoundRestriction};

/// The bound constraints: each one has a trigger (a conjunction of CP literals) and a bound restriction,
/// which is applied to the LP as soon as all the literals of the trigger are entailed.
#[derive(Clone, Default)]
pub(super) struct BoundConstraintsStore {
    /// The bound constraints, by identifier.
    constrs: RefVec<BoundConstraintId, (Conjunction, BoundRestriction)>,
    /// The watches on the literals of the triggers.
    watches: Watches<BoundConstraintId>,
    /// The constraints whose trigger was already entailed when they were added,
    /// and that are thus waiting to be applied at the next propagation (no watch can trigger them).
    pending: Vec<BoundConstraintId>,
    /// The pending constraints applied at an LP level deeper than the root, with that level.
    /// They are sorted by level: the LP level only decreases in a backtrack, which removes the deeper ones.
    applied_pending: Vec<(DecLvl, BoundConstraintId)>,
}

impl BoundConstraintsStore {
    /// Adds the bound constraint `trigger => bound_update`, given the domains at the LP level,
    /// and whether the CP solver is at the root.
    pub(super) fn add(
        &mut self,
        trigger: Conjunction,
        bound_update: BoundRestriction,
        domains: &impl Dom,
        at_root: bool,
    ) {
        let id = self.constrs.next_key();

        // if the trigger is already entailed, enqueue the constraint for the next propagation:
        // the watches only trigger on future events.
        let entailed = trigger.iter().all(|l| domains.entails(l));
        if entailed {
            self.pending.push(id);
        }
        if !entailed || !at_root {
            // unless we are at ROOT AND the trigger is entailed, we place watches to check the trigger whenever one of its literals becomes true
            //
            // Note: if this becomes performance critical, we could use a single watch, always placed on an undecided literal
            // but this would complicate the implementation and is unlikely to be useful in practice,
            // as the vast majority of cases should involve only one/two literals in the conjunction.
            for l in &trigger {
                self.watches.add_watch(id, l);
            }
        }
        let actual_id = self.constrs.push((trigger, bound_update));
        debug_assert!(id == actual_id);
    }

    /// The constraints watching `lit` whose trigger is entailed in `domains`.
    pub(super) fn triggered_by(&self, lit: Lit, domains: &impl Dom) -> impl Iterator<Item = BoundConstraintId> {
        self.watches
            .watches_on(lit)
            .filter(|&id| self.constrs[id].0.iter().all(|l| domains.entails(l)))
    }

    /// Takes out one of the pending constraints.
    pub(super) fn pop_pending(&mut self) -> Option<BoundConstraintId> {
        self.pending.pop()
    }

    /// Records that a pending constraint was applied at the LP level `lvl`.
    pub(super) fn record_applied_pending(&mut self, id: BoundConstraintId, lvl: DecLvl) {
        if lvl > DecLvl::ROOT {
            self.applied_pending.push((lvl, id));
        }
    }

    /// After a backtrack of the LP to `lvl`, makes the pending constraints applied deeper than it pending again:
    /// their bound was undone (or overwritten by an undone older bound), while their trigger may still be entailed.
    pub(super) fn backtrack_to(&mut self, lvl: DecLvl) {
        while let Some(&(applied_at, id)) = self.applied_pending.last() {
            if applied_at <= lvl {
                break;
            }
            self.applied_pending.pop();
            self.pending.push(id);
        }
    }
}

impl std::ops::Index<BoundConstraintId> for BoundConstraintsStore {
    type Output = (Conjunction, BoundRestriction);

    fn index(&self, id: BoundConstraintId) -> &Self::Output {
        &self.constrs[id]
    }
}
