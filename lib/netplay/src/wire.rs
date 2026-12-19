use std::{
    collections::BTreeSet,
    fmt::{self, Display},
};

use fluxemu_runtime::{ResourcePath, scheduler::Period};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{machine_identity::MachineIdentity, session::InputChange};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl Display for ProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

pub(crate) const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion {
    major: match u16::from_str_radix(env!("CARGO_PKG_VERSION_MAJOR"), 10) {
        Ok(major) => major,
        Err(_) => unreachable!(),
    },
    minor: match u16::from_str_radix(env!("CARGO_PKG_VERSION_MINOR"), 10) {
        Ok(minor) => minor,
        Err(_) => unreachable!(),
    },
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Message {
    Hello {
        identity: MachineIdentity,
        controlled_devices: BTreeSet<ResourcePath>,
    },
    ControlledDevices(BTreeSet<ResourcePath>),
    Input(InputChange),
    InputConfirmation {
        until: Period,
        lead: f32,
    },
    Checksum {
        at: Period,
        hash: [u8; 32],
    },
}

#[derive(Debug, Error)]
#[error(transparent)]
pub(crate) struct WireError(#[from] rmp_serde::decode::Error);

pub(crate) fn encode(message: &Message) -> Vec<u8> {
    rmp_serde::to_vec(message).expect("Messages always encode")
}

pub(crate) fn decode(frame: &[u8]) -> Result<Message, WireError> {
    Ok(rmp_serde::from_slice(frame)?)
}
