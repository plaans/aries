use aries_solver::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct EnergyDelta {
    pub delta: IntCst,
    pub min: IntCst,
    pub max: IntCst,
}

impl EnergyDelta {
    pub fn enforce_if(
        &self,
        model: &mut Model,
        enabler: Lit,
        energy_at_start: Var,
        energy_at_end: Var,
        energy_max: IntCst,
    ) {
        // If delta is bigger than energy max there is no constraint
        // Otherwise: enabler -> energy_at_start + delta >= energy_at_start_j
        if self.delta < energy_max {
            model.enforce_if(enabler, geq(energy_at_start + self.delta, energy_at_end));
        }

        // Delta min constraint is implied by delta constraint if delta_min <= -delta
        // Otherwise: enabler -> energy_at_start >= delta_min
        if self.min > 0 && self.min > -self.delta {
            model.enforce_if(enabler, geq(energy_at_start, self.min));
        }

        // Delta max constraint is implied by delta constraint if delta_max <= -delta
        // Otherwise: enabler -> energy_at_start <= delta_max
        if self.max > 0 && self.max > -self.delta {
            model.enforce_if(enabler, leq(energy_at_end, energy_max - self.max));
        }
    }

    pub fn enforce_scoped(
        &self,
        model: &mut Model,
        scope: impl IntoIterator<Item = Lit> + Clone,
        energy_at_start: Var,
        energy_at_end: Var,
        energy_max: IntCst,
    ) {
        // If delta is bigger than energy max there is no constraint
        // Otherwise: scope -> energy_at_start + delta >= energy_at_start_j
        if self.delta < energy_max {
            model.enforce_scoped(geq(energy_at_start + self.delta, energy_at_end), scope.clone());
        }

        // Delta min constraint is implied by delta constraint if delta_min <= -delta
        // Otherwise: scope -> energy_at_start >= delta_min
        if self.min > 0 && self.min > -self.delta {
            model.enforce_scoped(geq(energy_at_start, self.min), scope.clone());
        }

        // Delta max constraint is implied by delta constraint if delta_max <= -delta
        // Otherwise: scope -> energy_at_start <= delta_max
        if self.max > 0 && self.max > -self.delta {
            model.enforce_scoped(leq(energy_at_end, energy_max - self.max), scope);
        }
    }
}
