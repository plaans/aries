use aries_solver::prelude::*;

use crate::eossp::Task;

pub struct TaskVar {
    pub id: usize,
    pub duration: IntCst,
    pub reward: IntCst,
    pub presence: Lit,
    pub start: Var,
    pub energy_at_start: Var,
    pub energy_at_end: Var,
}

impl TaskVar {
    pub fn new(model: &mut Model, task: &Task, energy_max: IntCst) -> Self {
        let presence = if task.optional {
            model.new_bvar(format!("presence_{}", task.id)).true_lit()
        } else {
            Lit::TRUE
        };

        let start = model.new_optional_ivar(
            task.earliest_start_time(),
            task.latest_start_time(),
            presence,
            format!("start_{}", task.id),
        );

        let energy_at_start = model.new_optional_ivar(0, energy_max, presence, format!("energy_at_start_{}", task.id));
        let energy_at_end = model.new_optional_ivar(0, energy_max, presence, format!("energy_at_end_{}", task.id));

        task.energy()
            .enforce_scoped(model, [presence], energy_at_start, energy_at_end, energy_max);

        Self {
            id: task.id,
            duration: task.duration(),
            reward: task.reward,
            presence,
            start,
            energy_at_start,
            energy_at_end,
        }
    }

    pub fn end(&self) -> VarCst {
        self.start + self.duration
    }
}
