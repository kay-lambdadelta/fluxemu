use std::collections::BTreeSet;

use fluxemu_identity::PlayerId;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct NetplaySettings {
    pub allowlist_enabled: bool,
    pub allowlist: BTreeSet<PlayerId>,
}
