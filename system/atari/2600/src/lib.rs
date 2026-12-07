use std::{error::Error, marker::PhantomData};

use fluxemu_definition_mos6502::variant::Mos6507;
use fluxemu_definition_mos6532::Mos6532RiotConfig;
use fluxemu_platform::Platform;
use fluxemu_program::{AtariSystem, SystemId};
use fluxemu_runtime::{
    machine::builder::{MachineBuilder, MachineError, RomRequirement, SealedMachineBuilder},
    memory::{Address, AddressSpaceId, MemoryMapCommand, Permissions},
};
use fluxemu_system::System;
use gamepad::joystick::JoystickConfig;
use strum::Display;
use tia::{
    config::TiaConfig,
    region::{Region, ntsc::Ntsc, pal::Pal, secam::Secam},
};

use crate::cartridge::{CartType, banked::BankedCartConfig, nonbanked::NonbankedCartConfig};

mod cartridge;
mod gamepad;
mod tia;

const RIOT_REGISTERS_ADDRESS: Address = 0x280;

#[derive(Debug, Clone, Copy, Display, PartialEq, Eq, PartialOrd, Ord)]
enum RegionSelection {
    Ntsc,
    Pal,
    Secam,
}

#[derive(Debug, Default)]
pub struct Atari2600;

impl<P: Platform> System<P> for Atari2600 {
    type Quirks = ();

    const ID: SystemId = SystemId::Atari(AtariSystem::_2600);

    async fn build(
        &self,
        _quirks: Self::Quirks,
        machine_builder: MachineBuilder<P>,
    ) -> Result<SealedMachineBuilder<P>, Box<dyn Error>> {
        let (machine_builder, cpu_address_space) = machine_builder.address_space(13);
        // For now, assume all games are ntsc
        let region = RegionSelection::Ntsc;

        let program_specification = machine_builder
            .program_specification()
            .ok_or("Atari 2600 requires a program to boot")?;
        let files = program_specification.variant.files();

        if files.len() != 1 {
            return Err("Atari 2600 programs only contain a single ROM".into());
        }

        let rom_path = files.keys().next().cloned().unwrap();

        let rom = machine_builder
            .open_program_file(&rom_path, RomRequirement::Required)
            .await?
            .unwrap()
            .rom;

        let cart_type = CartType::detect(&rom);

        tracing::info!("Cart type {:?}", cart_type);

        let (machine_builder, _) = match cart_type {
            CartType::Raw2k | CartType::Raw4k => machine_builder
                .component(
                    "cartridge",
                    NonbankedCartConfig {
                        rom,
                        cpu_address_space,
                        cart_type,
                    },
                )
                .map(|(machine_builder, _)| (machine_builder, ()))?,
            CartType::F6 | CartType::F8 => machine_builder
                .component(
                    "cartridge",
                    BankedCartConfig {
                        rom,
                        cpu_address_space,
                        cart_type,
                    },
                )
                .map(|(machine_builder, _)| (machine_builder, ()))?,
        };

        let machine_builder = machine_builder.map_memory(
            cpu_address_space,
            MemoryMapCommand::with_mirrors_to_destination(
                0x0000..=0x003f,
                tia_register_mirror_ranges().map(|range| (range, Permissions::ALL)),
            ),
        );
        let machine_builder = machine_builder.map_memory(
            cpu_address_space,
            MemoryMapCommand::with_mirrors_to_destination(
                0x280..=0x29f,
                riot_register_mirror_ranges().map(|range| (range, Permissions::ALL)),
            ),
        );
        let machine = machine_builder.map_memory(
            cpu_address_space,
            MemoryMapCommand::with_mirrors_to_destination(
                0x80..=0xff,
                riot_ram_mirror_ranges().map(|range| (range, Permissions::ALL)),
            ),
        );

        Ok(match region {
            RegionSelection::Ntsc => common::<Ntsc, _>(cpu_address_space, machine)?,
            RegionSelection::Pal => common::<Pal, _>(cpu_address_space, machine)?,
            RegionSelection::Secam => common::<Secam, _>(cpu_address_space, machine)?,
        }
        .seal())
    }
}

fn common<R: Region, P: Platform>(
    cpu_address_space: AddressSpaceId,
    machine_builder: MachineBuilder<P>,
) -> Result<MachineBuilder<P>, MachineError> {
    let (machine_builder, joystick) = machine_builder.component(
        "joystick",
        JoystickConfig {
            riot_registers_address: RIOT_REGISTERS_ADDRESS,
        },
    )?;

    let (machine_builder, cpu) = machine_builder.component(
        "mos6502",
        fluxemu_definition_mos6502::Config::<Mos6507>::new(
            R::color_clock_period() * 3,
            cpu_address_space,
        ),
    )?;

    let (machine_builder, _) = machine_builder.component(
        "mos6532_riot",
        Mos6532RiotConfig {
            swcha: Some(joystick.path().clone()),
            swchb: Some(joystick.path().clone()),
            period: R::color_clock_period() * 3,
            registers_assigned_address: RIOT_REGISTERS_ADDRESS,
            ram_assigned_address: 0x80,
            assigned_address_space: cpu_address_space,
        },
    )?;

    let (machine, _) = machine_builder.component(
        "tia",
        TiaConfig::<R> {
            cpu: cpu.path().clone(),
            cpu_address_space,
            joystick,
            _phantom: PhantomData,
        },
    )?;

    Ok(machine)
}

// These three functions hardcode mirror addresses instead of trying to mechanically replicate partial address decoding
// Which would be difficult, painful, and require inefficient changes to the memory translation table

fn tia_register_mirror_ranges() -> impl Iterator<Item = Address> {
    [
        0x0000, 0x0040, 0x0100, 0x0140, 0x0200, 0x0240, 0x0300, 0x0340, 0x0400, 0x0440, 0x0500,
        0x0540, 0x0600, 0x0640, 0x0700, 0x0740, 0x0800, 0x0840, 0x0900, 0x0940, 0x0a00, 0x0a40,
        0x0b00, 0x0b40, 0x0c00, 0x0c40, 0x0d00, 0x0d40, 0x0e00, 0x0e40, 0x0f00, 0x0f40,
    ]
    .into_iter()
    .skip(1)
}

// 0x280..=0x29f
fn riot_register_mirror_ranges() -> impl Iterator<Item = Address> {
    [
        0x280, 0x2a0, 0x2c0, 0x2e0, 0x380, 0x3a0, 0x3c0, 0x3e0, 0x680, 0x6a0, 0x6c0, 0x6e0, 0x780,
        0x7a0, 0x7c0, 0x7e0, 0xa80, 0xaa0, 0xac0, 0xae0, 0xb80, 0xba0, 0xbc0, 0xbe0, 0xe80, 0xea0,
        0xec0, 0xee0, 0xf80, 0xfa0, 0xfc0, 0xfe0,
    ]
    .into_iter()
    .skip(1)
}

// 0x80..=0xff
fn riot_ram_mirror_ranges() -> impl Iterator<Item = Address> {
    [
        0x080, 0x0180, 0x0480, 0x0580, 0x0880, 0x0980, 0x0c80, 0x0d80,
    ]
    .into_iter()
    .skip(1)
}
