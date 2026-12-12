use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SimulationSettings {
    pub fast_forward_speed: f32,
}

impl Default for SimulationSettings {
    fn default() -> Self {
        Self {
            fast_forward_speed: 4.0,
        }
    }
}
