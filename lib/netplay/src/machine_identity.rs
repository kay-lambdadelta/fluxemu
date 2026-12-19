use std::collections::BTreeMap;

use fluxemu_program::{RomId, SystemId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProgramDescriptor {
    pub system: SystemId,
    pub roms: BTreeMap<String, RomId>,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MachineIdentity {
    pub system: SystemId,
    pub roms: BTreeMap<String, RomId>,
}
