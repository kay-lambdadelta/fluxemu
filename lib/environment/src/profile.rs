use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ProfileSettings {
    pub name: String,
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self {
            name: "Player".to_owned(),
        }
    }
}
