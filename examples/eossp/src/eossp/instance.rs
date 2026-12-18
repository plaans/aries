use std::{collections::HashMap, path::PathBuf};

use aries_solver::prelude::*;

use crate::eossp::{InstanceJson, Label, Task};

#[derive(Debug)]
pub struct Instance {
    pub tasks: Vec<Task>,
    pub transitions: HashMap<(usize, usize), Option<Label>>,
    pub energy_max: IntCst,
}

impl Instance {
    pub fn read(file: &PathBuf) -> Self {
        InstanceJson::read(file).into()
    }

    pub fn num_tasks(&self) -> usize {
        self.tasks.len()
    }
}

impl From<InstanceJson> for Instance {
    fn from(instance_json: InstanceJson) -> Self {
        let mut tasks: Vec<Task> = instance_json.tasks.into_iter().map(Into::into).collect();
        for (i, task) in tasks.iter_mut().enumerate() {
            task.id = i;
        }

        Self {
            tasks,
            transitions: instance_json
                .transitions
                .into_iter()
                .map(|t| ((t.source, t.destination), t.label))
                .collect(),
            energy_max: instance_json.energy_max,
        }
    }
}
