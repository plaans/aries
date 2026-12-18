use aries_solver::prelude::*;

use crate::eossp::{EnergyDelta, Label, TaskJson, Window};

#[derive(Debug)]
pub struct Task {
    pub id: usize,
    pub window: Window,
    pub label: Label,
    pub optional: bool,
    pub reward: IntCst,
}

impl Task {
    pub fn duration(&self) -> IntCst {
        self.label.duration
    }

    pub fn energy(&self) -> &EnergyDelta {
        &self.label.energy
    }

    pub fn earliest_start_time(&self) -> IntCst {
        self.window.start
    }

    pub fn latest_end_time(&self) -> IntCst {
        self.window.end
    }

    pub fn earliest_end_time(&self) -> IntCst {
        self.earliest_start_time() + self.duration()
    }

    pub fn latest_start_time(&self) -> IntCst {
        self.latest_end_time() - self.duration()
    }
}

impl From<TaskJson> for Task {
    fn from(task_json: TaskJson) -> Self {
        Self {
            id: 0,
            window: task_json.window,
            label: task_json.label,
            optional: task_json.optional,
            reward: task_json.reward,
        }
    }
}
