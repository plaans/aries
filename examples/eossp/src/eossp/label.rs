use aries_solver::prelude::*;
use serde::{Deserialize, Serialize};

use crate::eossp::EnergyDelta;

#[derive(Serialize, Deserialize, Debug)]
pub struct Label {
    pub duration: IntCst,
    pub energy: EnergyDelta,
}
