use std::collections::BTreeSet;

use fluxemu_identity::PlayerId;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct NetplaySettings {
    #[serde(default)]
    pub allowlist_enabled: bool,
    #[serde(default)]
    pub allowlist: BTreeSet<PlayerId>,
    #[serde(default)]
    pub bind_addresses: Vec<Url>,
}
