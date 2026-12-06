use std::{error::Error, ops::RangeInclusive};

use bytes::Bytes;
use fluxemu_macros::rom_id;
use fluxemu_math::range::ContiguousRange;
use fluxemu_platform::Platform;
use fluxemu_program::RomId;
use fluxemu_runtime::{
    RuntimeHandle,
    component::{Component, config::ComponentConfig},
    machine::builder::{ComponentBuilder, MachineBuilder, MachineError, RomRequirement},
    memory::{
        Address, AddressSpaceId, Layer, MapTarget, MemoryError, MemoryMapCommand, Permissions,
    },
    persistence::PersistentComponentState,
};
use serde::{Deserialize, Serialize};

const INITIAL_MAPPING: RangeInclusive<Address> = 0x0000..=0x00ff;
const REGISTER: Address = 0xff50;
const LAYER: Layer = Layer::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootRomVariant {
    Dmg,
}

impl BootRomVariant {
    pub fn id(self) -> RomId {
        match self {
            // "[BIOS] Nintendo Game Boy Boot ROM (World) (Rev 1)"
            Self::Dmg => {
                rom_id!("0c6585fbb2bc301b108f7e50c12bfaf0b0087c5faa2517c56dccd0a83ccca1d6")
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct State {
    active: bool,
}

impl Default for State {
    fn default() -> Self {
        Self { active: true }
    }
}

#[derive(Debug)]
pub struct BootRom {
    config: BootRomConfig,
    state: State,
}

impl PersistentComponentState<BootRom> for State {
    fn capture(component: &BootRom) -> impl Serialize {
        &component.state
    }

    fn apply(self, component: &mut BootRom) {
        component.state = self;
    }
}

impl BootRom {
    fn unmap(&self, runtime: &RuntimeHandle) {
        runtime
            .address_space(self.config.cpu_address_space)
            .unwrap()
            .remap(
                runtime.current_timestamp(),
                [MemoryMapCommand::Unmap {
                    range: INITIAL_MAPPING,
                    permissions: Permissions::READ,
                    layer: LAYER,
                }],
            );
    }
}

impl Component for BootRom {
    type Event = ();
    type Save = ();
    type Snapshot = State;

    fn state_restored(&mut self) {
        if !self.state.active {
            RuntimeHandle::with_current(|runtime| self.unmap(runtime));
        }
    }

    fn memory_read(
        &mut self,
        _address: Address,
        _address_space: AddressSpaceId,
        _avoid_side_effects: bool,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        buffer[0] = 0b1111_1110 | u8::from(!self.state.active);

        Ok(())
    }

    fn memory_write(
        &mut self,
        _address: Address,
        _address_space: AddressSpaceId,
        buffer: &[u8],
    ) -> Result<(), MemoryError> {
        if self.state.active && buffer[0] & 0b0000_0001 != 0 {
            self.state.active = false;

            RuntimeHandle::with_current(|runtime| self.unmap(runtime));
        }

        Ok(())
    }
}

#[derive(Debug)]
pub struct BootRomConfig {
    rom: Bytes,
    cpu_address_space: AddressSpaceId,
}

impl BootRomConfig {
    pub async fn new<P: Platform>(
        machine_builder: &MachineBuilder<P>,
        variant: BootRomVariant,
        cpu_address_space: AddressSpaceId,
    ) -> Result<Self, MachineError> {
        let rom = machine_builder
            .open_rom(variant.id(), RomRequirement::Required)
            .await?
            .unwrap();

        Ok(Self {
            rom,
            cpu_address_space,
        })
    }
}

impl<P: Platform> ComponentConfig<P> for BootRomConfig {
    type Component = BootRom;

    fn build_component(
        self,
        component_builder: ComponentBuilder<P, Self::Component>,
    ) -> Result<Self::Component, Box<dyn Error>> {
        let path = component_builder.path().clone();

        component_builder.map_memory(
            self.cpu_address_space,
            [
                MemoryMapCommand::immutable_memory(*INITIAL_MAPPING.start(), self.rom.clone())
                    .on_layer(LAYER),
                MemoryMapCommand::Map {
                    range: RangeInclusive::from_single(REGISTER),
                    permissions: Permissions::ALL,
                    layer: Layer::BASE,
                    target: MapTarget::Component(path),
                },
            ],
        );

        Ok(BootRom {
            config: self,
            state: State::default(),
        })
    }
}
