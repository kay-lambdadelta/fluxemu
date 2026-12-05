use std::ops::RangeInclusive;

use fluxemu_math::range::ContiguousRange;
use fluxemu_platform::Platform;
use fluxemu_runtime::{
    ResourcePath, RuntimeHandle,
    component::{Component, config::ComponentConfig},
    machine::builder::ComponentBuilder,
    memory::{
        Address, AddressSpaceId, Layer, MapTarget, MemoryError, MemoryMapCommand, Permissions,
    },
    path::ComponentPath,
    persistence::PersistentComponentState,
};
use serde::{Deserialize, Serialize};

use crate::{
    MAPCTL_ADDRESS, MIKEY_ADDRESSES, RESERVED_MEMORY_ADDRESS, SUZY_ADDRESSES, VECTOR_ADDRESSES,
};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    status: MapctlStatus,
    written: bool,
}

#[derive(Debug)]
pub struct Mapctl {
    config: MapctlConfig,
    state: State,
    path: ComponentPath,
}

impl PersistentComponentState<Mapctl> for State {
    fn capture(component: &Mapctl) -> impl Serialize {
        &component.state
    }

    fn apply(self, component: &mut Mapctl) {
        component.state = self;
    }
}

impl Mapctl {
    fn update_mapping(&self, runtime: &RuntimeHandle) {
        let timestamp = runtime.current_timestamp();

        let mut remapping_commands = Vec::default();

        remapping_commands.push(MemoryMapCommand::Map {
            layer: Layer::BASE,
            range: 0x0000..=0xffff,
            target: MapTarget::Memory {
                path: self.config.ram.clone(),
                subrange: None,
            },
            permissions: Permissions::ALL,
        });

        if self.state.status.suzy {
            remapping_commands.push(MemoryMapCommand::Map {
                layer: Layer::BASE,
                range: SUZY_ADDRESSES,
                target: MapTarget::Component(self.config.suzy.clone()),
                permissions: Permissions::ALL,
            });
        }

        if self.state.status.mikey {
            remapping_commands.push(MemoryMapCommand::Map {
                layer: Layer::BASE,
                range: MIKEY_ADDRESSES,
                target: MapTarget::Component(self.config.mikey.clone()),
                permissions: Permissions::ALL,
            });
        }

        remapping_commands.push(MemoryMapCommand::Unmap {
            layer: Layer::BASE,
            range: RESERVED_MEMORY_ADDRESS..=RESERVED_MEMORY_ADDRESS,
            permissions: Permissions::ALL,
        });

        if self.state.status.vector {
            remapping_commands.push(MemoryMapCommand::Map {
                layer: Layer::BASE,
                range: VECTOR_ADDRESSES,
                target: MapTarget::Component(self.config.vector.clone()),
                permissions: Permissions::ALL,
            });
        }

        remapping_commands.push(MemoryMapCommand::Map {
            layer: Layer::BASE,
            range: MAPCTL_ADDRESS..=MAPCTL_ADDRESS,
            target: MapTarget::Component(self.path.clone()),
            permissions: Permissions::ALL,
        });

        runtime
            .address_space(self.config.cpu_address_space)
            .unwrap()
            .remap(timestamp, remapping_commands);
    }
}

impl Component for Mapctl {
    type Event = ();
    type Save = ();
    type Snapshot = State;

    fn state_restored(&mut self) {
        if self.state.written {
            RuntimeHandle::with_current(|runtime| self.update_mapping(runtime));
        }
    }

    fn memory_read(
        &mut self,
        _address: Address,
        _address_space: AddressSpaceId,
        _avoid_side_effects: bool,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        buffer[0] = self.state.status.to_byte();

        Ok(())
    }

    fn memory_write(
        &mut self,
        _address: Address,
        _address_space: AddressSpaceId,
        buffer: &[u8],
    ) -> Result<(), MemoryError> {
        self.state.status = MapctlStatus::from_byte(buffer[0]);
        self.state.written = true;

        RuntimeHandle::with_current(|runtime| self.update_mapping(runtime));

        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct MapctlConfig {
    pub ram: ResourcePath,
    pub suzy: ComponentPath,
    pub mikey: ComponentPath,
    pub vector: ComponentPath,
    pub cpu_address_space: AddressSpaceId,
}

impl<P: Platform> ComponentConfig<P> for MapctlConfig {
    type Component = Mapctl;

    fn build_component(
        self,
        component_builder: ComponentBuilder<P, Self::Component>,
    ) -> Result<Self::Component, Box<dyn std::error::Error>> {
        let my_path = component_builder.path().clone();

        component_builder.map_memory(
            self.cpu_address_space,
            [MemoryMapCommand::Map {
                layer: Layer::BASE,
                range: RangeInclusive::from_single(0xfff9),
                permissions: Permissions::ALL,
                target: MapTarget::Component(my_path.clone()),
            }],
        );

        Ok(Mapctl {
            config: self,
            state: State::default(),
            path: my_path,
        })
    }
}

#[derive(Copy, Clone, PartialEq, Debug, Serialize, Deserialize, Default)]
pub struct MapctlStatus {
    pub suzy: bool,
    pub mikey: bool,
    pub rom: bool,
    pub vector: bool,
    pub reserved: u8, // 3 bits used
    pub sequential_disable: bool,
}

impl MapctlStatus {
    pub fn from_byte(byte: u8) -> Self {
        Self {
            suzy: byte & 0b0000_0001 != 0,
            mikey: byte & 0b0000_0010 != 0,
            rom: byte & 0b0000_0100 != 0,
            vector: byte & 0b0000_1000 != 0,
            reserved: (byte & 0b0111_0000) >> 4,
            sequential_disable: byte & 0b1000_0000 != 0,
        }
    }

    pub fn to_byte(self) -> u8 {
        (self.suzy as u8)
            | (self.mikey as u8) << 1
            | (self.rom as u8) << 2
            | (self.vector as u8) << 3
            | (self.reserved & 0b0000_0111) << 4
            | (self.sequential_disable as u8) << 7
    }
}
