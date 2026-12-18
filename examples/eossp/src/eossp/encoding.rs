use crate::eossp::Instance;
use aries_solver::prelude::*;

use super::TaskVar;

pub struct Encoding {
    pub num_observations: Var,
    pub task_vars: Vec<TaskVar>,
}

impl Encoding {
    pub fn new(model: &mut Model, instance: &Instance, use_energy: bool) -> Encoding {
        let task_vars: Vec<TaskVar> = instance
            .tasks
            .iter()
            .map(|task| TaskVar::new(model, task, instance.energy_max))
            .collect();

        let num_observations = model.new_variable(0, instance.num_tasks().try_into().unwrap());
        let mut sum = LinSum::zero();
        for task_var in &task_vars {
            if task_var.presence == Lit::TRUE {
                sum += task_var.reward;
            } else {
                sum += task_var.reward * task_var.presence.variable();
            }
        }
        model.enforce(sum.geq(num_observations));

        for (i, task_var_i) in task_vars.iter().enumerate() {
            for task_var_j in &task_vars[i + 1..] {
                let j = task_var_j.id;

                // Get a new presence variable presence_ij <=> (presence_i && presence_j)
                // This variable will be true when both tasks are present
                let presence_ij = model.get_conjunctive_scope(&[task_var_i.presence, task_var_j.presence]);

                // Create a decision variable with scope presence_ij.
                // When presence_ij is true, a boolean value will need to be assigned to this one.
                // The value will decide which of task i or task j precedes the other.
                let before_ij = model.new_optional_bool_var(presence_ij);

                let before_ji = before_ij.not();

                let label_ij = instance.transitions.get(&(i, j)).unwrap();
                let label_ji = instance.transitions.get(&(j, i)).unwrap();

                match label_ij {
                    Some(label_ij) => {
                        // before_ij => end_i + duration_ij <= start_j
                        model.enforce_if(before_ij, leq(task_var_i.end() + label_ij.duration, task_var_j.start));

                        if use_energy {
                            label_ij.energy.enforce_if(
                                model,
                                before_ij,
                                task_var_i.energy_at_end,
                                task_var_j.energy_at_start,
                                instance.energy_max,
                            );
                        }
                    }
                    None => model.enforce(!before_ij),
                }

                // TODO: clean this copy-paste
                match label_ji {
                    Some(label_ji) => {
                        // before_ji => end_j + duration_ji <= start_i
                        model.enforce_if(before_ji, leq(task_var_j.end() + label_ji.duration, task_var_i.start));

                        if use_energy {
                            label_ji.energy.enforce_if(
                                model,
                                before_ji,
                                task_var_j.energy_at_end,
                                task_var_i.energy_at_start,
                                instance.energy_max,
                            );
                        }
                    }
                    None => model.enforce(!before_ji),
                }
            }
        }

        Encoding {
            num_observations,
            task_vars,
        }
    }
}
