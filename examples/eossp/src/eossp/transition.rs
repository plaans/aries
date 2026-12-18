use serde::{Deserialize, Serialize};

use crate::eossp::Label;

#[derive(Serialize, Deserialize, Debug)]
pub struct Transition {
    pub source: usize,
    pub destination: usize,
    pub label: Option<Label>,
}
