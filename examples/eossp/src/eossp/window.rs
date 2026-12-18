use aries_solver::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Window {
    pub start: IntCst,
    pub end: IntCst,
}

impl Window {
    pub fn duration(&self) -> IntCst {
        self.end - self.start
    }

    pub fn is_before(&self, other: &Window) -> bool {
        self.end <= other.start
    }

    pub fn is_after(&self, other: &Window) -> bool {
        self.start >= other.end
    }

    pub fn is_ordered(&self, other: &Window) -> bool {
        self.is_before(other) || self.is_after(other)
    }
}
