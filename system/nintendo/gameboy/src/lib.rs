use std::error::Error;

use fluxemu_platform::Platform;
use fluxemu_program::{NintendoSystem, SystemId};
use fluxemu_runtime::machine::builder::{MachineBuilder, SealedMachineBuilder};
use fluxemu_system::System;

mod boot;

#[derive(Debug, Default)]
pub struct Gameboy;

impl<P: Platform> System<P> for Gameboy {
    type Quirks = ();

    const ID: SystemId = SystemId::Nintendo(NintendoSystem::GameBoy);

    async fn build(
        &self,
        _quirks: Self::Quirks,
        _machine_builder: MachineBuilder<P>,
    ) -> Result<SealedMachineBuilder<P>, Box<dyn Error>> {
        Err("Game Boy is not implemented yet".into())
    }
}
