use aries_solver::prelude::*;
use serde::{Deserialize, Serialize};

use crate::eossp::Instance;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TriangleInfo {
    pub time: Vec<IntCst>,
    pub delta: Vec<IntCst>,
    pub delta_min: Vec<IntCst>,
    pub delta_max: Vec<IntCst>,
}

impl TriangleInfo {
    pub fn new(instance: &Instance) -> Self {
        let mut info: Self = Default::default();

        for i in 0..instance.num_tasks() {
            let task_i = &instance.tasks[i];
            let start_i = task_i.earliest_start_time();
            let end_i = start_i + task_i.duration();

            for j in 0..instance.num_tasks() {
                if j == i {
                    continue;
                }

                let transition_ij = instance.transitions.get(&(i, j));

                if transition_ij.is_none() || transition_ij.unwrap().is_none() {
                    continue;
                }

                let transition_ij = transition_ij.unwrap().as_ref().unwrap();

                let task_j = &instance.tasks[j];
                let start_j = IntCst::max(end_i + transition_ij.duration, task_j.earliest_start_time());
                let end_j = start_j + task_j.duration();

                if end_j > task_j.latest_end_time() {
                    continue;
                }

                for k in 0..instance.num_tasks() {
                    if k == i || k == j {
                        continue;
                    }

                    let transition_jk = instance.transitions.get(&(j, k));

                    if transition_jk.is_none() || transition_jk.unwrap().is_none() {
                        continue;
                    }

                    let transition_jk = transition_jk.unwrap().as_ref().unwrap();

                    let task_k = &instance.tasks[k];
                    let start_k = IntCst::max(end_j + transition_jk.duration, task_k.earliest_start_time());
                    let end_k = start_k + task_j.duration();

                    if end_k > task_k.latest_end_time() {
                        continue;
                    }

                    let transition_ik = instance
                        .transitions
                        .get(&(i, k))
                        .unwrap()
                        .as_ref()
                        .expect("i -> k should be allowed");

                    let time_ijk =
                        transition_ij.duration + task_j.duration() + transition_jk.duration - transition_ik.duration;

                    let delta_ijk = transition_ik.energy.delta - transition_ij.energy.delta
                        + task_j.energy().delta
                        + transition_jk.energy.delta;

                    let delta_min_ijk = transition_ij
                        .energy
                        .min
                        .max(task_j.energy().min - transition_ij.energy.delta)
                        .max(transition_jk.energy.min - task_j.energy().min - transition_ij.energy.delta)
                        - transition_ik.energy.min;

                    let delta_max_ijk = transition_jk
                        .energy
                        .max
                        .max(task_j.energy().max - transition_ik.energy.delta)
                        .max(transition_ij.energy.max - task_j.energy().min - transition_jk.energy.delta)
                        - transition_ik.energy.max;

                    info.time.push(time_ijk);
                    info.delta.push(delta_ijk);
                    info.delta_min.push(delta_min_ijk);
                    info.delta_max.push(delta_max_ijk);
                }
            }
        }
        info.time.sort();
        info.delta.sort();
        info.delta_min.sort();
        info.delta_max.sort();
        info
    }
}
