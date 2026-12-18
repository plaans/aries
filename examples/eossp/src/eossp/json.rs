use std::{fs, path::PathBuf};

use aries_solver::prelude::*;
use serde::{Deserialize, Serialize};

use crate::eossp::{Label, Transition, Window};

#[derive(Serialize, Deserialize, Debug)]
pub struct TaskJson {
    pub window: Window,
    pub label: Label,
    pub optional: bool,
    pub reward: IntCst,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct InstanceJson {
    pub tasks: Vec<TaskJson>,
    pub transitions: Vec<Transition>,
    pub energy_max: IntCst,
}

impl InstanceJson {
    pub fn read(file: &PathBuf) -> Self {
        let content = fs::read_to_string(file).expect("error while reading file");
        serde_json::from_str(content.as_str()).expect("error while parsing json")
    }
}
