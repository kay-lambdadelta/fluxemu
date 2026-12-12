use alloc::boxed::Box;
use core::{marker::PhantomData, ops::RangeInclusive};

use fluxemu_definition_mos6502::{Mos6502, Mos6502Event, Pin, variant::Ricoh2A0x};
use fluxemu_graphics::{
    api::GraphicsApi,
    texture::{AsViewTexture, Fixed, OwnedTexture, Texture},
};
use fluxemu_math::{range::ContiguousRange, rectangle::Rectangle};
use fluxemu_platform::Platform;
use fluxemu_runtime::{
    ResourcePath, RuntimeHandle,
    component::{
        Component, Interaction, ReadPhase,
        config::{ComponentConfig, LateContext},
    },
    graphics::{DisplayBackend, DisplayGeometry},
    machine::builder::ComponentBuilder,
    memory::{Address, AddressSpaceId, MemoryError, MemoryMapCommand, Permissions, PrivateRam},
    path::ComponentPath,
    persistence::{
        InMemoryState, PersistentComponentState, capture_in_memory_clone, restore_in_memory_take,
    },
    scheduler::{
        Period,
        event::{Event, EventMode, downcast_event},
        task::{Mode, Periodic},
    },
};
use nalgebra::Point2;
use palette::{Srgba, named::BLACK};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use strum::FromRepr;

use crate::{
    ppu::{
        background::BackgroundState,
        oam::{OamState, SECONDARY_OAM_SIZE, SpriteEvaluationState, SpriteUnits},
        state::{State, VramAddressPointerContents},
    },
    region::Region,
};

pub mod backend;
mod background;
mod color;
pub(crate) mod composite;
mod oam;
mod pipeline;
mod state;

#[derive(Clone, Copy, Debug, FromRepr)]
#[repr(u16)]
pub enum CpuAccessibleRegister {
    PpuCtrl = 0x2000,
    PpuMask = 0x2001,
    PpuStatus = 0x2002,
    OamAddr = 0x2003,
    OamData = 0x2004,
    PpuScroll = 0x2005,
    PpuAddr = 0x2006,
    PpuData = 0x2007,
    OamDma = 0x4014,
}

pub const NAMETABLE_ADDRESSES: [RangeInclusive<Address>; 4] = [
    0x2000..=0x23ff,
    0x2400..=0x27ff,
    0x2800..=0x2bff,
    0x2c00..=0x2fff,
];
pub const NAMETABLE_BASE_ADDRESS: Address = *NAMETABLE_ADDRESSES[0].start();
pub const PALETTE_ADDRESSES: RangeInclusive<u16> = 0x3f00..=0x3fff;
const PALETTE_RAM_SIZE: usize = 0x20;
const BACKGROUND_PALETTE_BASE_INDEX: u8 = 0x00;
const SPRITE_PALETTE_BASE_INDEX: u8 = 0x10;
pub const ATTRIBUTE_BASE_ADDRESS: Address = NAMETABLE_BASE_ADDRESS + 0x3c0;
pub(crate) const DUMMY_SCANLINE_COUNT: u16 = 2;
const VISIBLE_SCANLINE_LENGTH: u16 = 256;
const HBLANK_LENGTH: u16 = 85;
const TOTAL_SCANLINE_LENGTH: u16 = VISIBLE_SCANLINE_LENGTH + HBLANK_LENGTH;
const NMI_ARM_DELAY: u128 = 2;
const VRAM_ADDRESS_WRITE_DELAY: u128 = 3;
const RENDERING_ENABLE_DELAY: u128 = 3;
const NMI_ENABLE_CUTOFF: u128 = 1;
const OAM_DMA_STALL_CYCLES: u128 = 513;
const OAM_DMA_PUT_CYCLE_PARITY: u128 = 0;
const IO_LATCH_DECAY_FRAMES: u32 = 36;

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub struct ColorEmphasis {
    /// This actually means green on pal/dendy
    pub red: bool,
    /// This actually means red on pal/dendy
    pub green: bool,
    pub blue: bool,
}

#[derive(Debug)]
pub struct PpuConfig<R: Region> {
    pub cpu_address_space: AddressSpaceId,
    pub ppu_address_space: AddressSpaceId,
    pub processor: ComponentPath,
    pub _phantom: PhantomData<R>,
}

#[derive(Debug)]
pub struct Ppu<R: Region, G: GraphicsApi> {
    state: State,
    backend: Option<DisplayBackend<G>>,
    _region: PhantomData<fn() -> R>,
    cpu_address_space: AddressSpaceId,
    ppu_address_space: AddressSpaceId,
    processor_path: ComponentPath,
    staging_buffer: OwnedTexture<Srgba<u8>, Fixed<{ VISIBLE_SCANLINE_LENGTH as usize }, 240>>,
    palette: [[Srgba<u8>; 64]; 8],
    path: ComponentPath,
    framebuffer_path: ResourcePath,
    period: Period,
}

impl<R: Region, P: Platform> ComponentConfig<P> for PpuConfig<R> {
    type Component = Ppu<R, P::GraphicsApi>;

    fn late_initialize(component: &mut Self::Component, data: &LateContext<P>) {
        let backend = backend::display_backend::<R, P::GraphicsApi>(
            data.graphics_submitter.clone(),
            &component.path,
        );
        component.backend = Some(backend);
    }

    fn build_component(
        self,
        component_builder: ComponentBuilder<P, Self::Component>,
    ) -> Result<Self::Component, Box<dyn core::error::Error>> {
        let period = R::ppu_period();
        let mut random_generator = component_builder.random_generator();

        let (component_builder, framebuffer_path) = component_builder
            .bus_master(self.cpu_address_space)
            .bus_master(self.ppu_address_space)
            .task(
                "synchronization",
                Mode::OnDemand,
                Periodic::new(period, Self::Component::task),
            )
            .framebuffer(
                "framebuffer",
                DisplayGeometry {
                    pixel_aspect_ratio: R::pixel_aspect_ratio(),
                    display_rectangle: Some(Rectangle::from_min_and_max(
                        Point2::new(0, R::DISPLAYED_SCANLINES.start as usize),
                        Point2::new(
                            VISIBLE_SCANLINE_LENGTH as usize,
                            R::DISPLAYED_SCANLINES.end as usize,
                        ),
                    )),
                },
                |component, path| {
                    component
                        .backend
                        .as_mut()
                        .unwrap()
                        .produce_initial_framebuffer(path)
                },
            );

        let my_path = component_builder.path().clone();

        let register_mappings = MemoryMapCommand::with_component(
            my_path.clone(),
            [
                (
                    CpuAccessibleRegister::PpuCtrl as usize
                        ..=CpuAccessibleRegister::PpuData as usize,
                    Permissions::ALL,
                ),
                (
                    RangeInclusive::from_single(CpuAccessibleRegister::OamDma as usize),
                    Permissions::WRITE,
                ),
            ],
        );

        let time = TOTAL_SCANLINE_LENGTH as u32 * (R::VISIBLE_SCANLINES as u32 + 2);
        let component_builder = component_builder
            .map_memory(self.cpu_address_space, register_mappings)
            .schedule_event::<Self::Component>(
                // x: 1, y: 241
                &my_path,
                period * u128::from(time),
                EventMode::Once,
                PpuEvent::VblankStart,
            );

        let staging_buffer = Texture::from_value_with_layout(Fixed, BLACK.into());

        Ok(Ppu {
            state: State {
                vblank_nmi_enabled: false,
                greyscale: false,
                entered_vblank: false,
                vram_address_pointer_write_phase: false,
                vram_address_pointer_increment_amount: 1,
                vram_read_buffer: 0,
                color_emphasis: ColorEmphasis {
                    red: false,
                    green: false,
                    blue: false,
                },
                cycle_counter: Point2::new(1, R::PRERENDER_SCANLINE),
                oam: OamState {
                    data: PrivateRam::new(core::array::from_fn(|index| {
                        let value: u8 = random_generator.random();

                        if index % 4 == 2 {
                            value & 0b1110_0011
                        } else {
                            value
                        }
                    })),
                    oam_addr: 0x00,
                    sprite_evaluation_state: SpriteEvaluationState::Searching,
                    secondary_data: PrivateRam::new([0xff; SECONDARY_OAM_SIZE]),
                    secondary_address: 0,
                    secondary_overflow: false,
                    sprite_fetch_latch: [0xff; 4],
                    bus_latch: 0xff,
                    sprite_zero_in_secondary: false,
                    sprite_units: SpriteUnits::default(),
                    show_leftmost_pixels: true,
                    sprite_8x8_pattern_table_index: 0x0000,
                    rendering_enabled: false,
                    fetched_pattern_table_low: 0,
                    sprite_zero_hit: false,
                    sprite_8x16_mode: false,
                    overflow: false,
                    pending_oam_corruption_row: None,
                },
                background: BackgroundState {
                    pattern_table_index: 0x0000,
                    pattern_low_shift: 0,
                    pattern_high_shift: 0,
                    attribute_shift: 0,
                    fine_x_scroll: 0,
                    rendering_enabled: false,
                    show_leftmost_pixels: true,
                    nametable_address_low: 0,
                    fetched_nametable: 0,
                    fetched_attribute: 0,
                    fetched_pattern_table_low: 0,
                },
                vram_address_pointer: 0,
                shadow_vram_address_pointer: 0,
                palette_ram: PrivateRam::default(),
                odd_frame: false,
                skipped_dot_this_frame: false,
                emphasis_index: 0,
                frame_count: 0,
                io_latch: 0,
                io_latch_refresh_frames: [0; 8],
                nmi_armed: false,
                nmi_line_low: false,
                suppress_vblank: false,
                next_vblank_timestamp: period * u128::from(time),
                vblank_end_timestamp: Period::ZERO,
            },
            backend: None,
            _region: PhantomData,
            staging_buffer,
            cpu_address_space: self.cpu_address_space,
            processor_path: self.processor.clone(),
            ppu_address_space: self.ppu_address_space,
            palette: R::generate_palette().map(|emphasis| emphasis.map(Srgba::from)),
            path: component_builder.path().clone(),
            period,
            framebuffer_path,
        })
    }
}

impl<R: Region, G: GraphicsApi> PersistentComponentState<Ppu<R, G>> for State {
    fn capture(component: &Ppu<R, G>) -> impl Serialize {
        &component.state
    }

    fn apply(self, component: &mut Ppu<R, G>) {
        component.state = self;
    }

    fn capture_in_memory(component: &Ppu<R, G>, slot: &mut Option<Box<dyn InMemoryState>>) -> bool {
        capture_in_memory_clone(&component.state, slot)
    }

    fn restore_in_memory(component: &mut Ppu<R, G>, slot: &mut Option<Box<dyn InMemoryState>>) {
        restore_in_memory_take::<_, Self>(component, slot);
    }
}

impl<R: Region, G: GraphicsApi> Component for Ppu<R, G> {
    type Event = PpuEvent;
    type Save = ();
    type Snapshot = State;

    // VBlank is latched when M2 rises, while sprite flags and OAM data are sampled when M2 falls
    fn memory_read_window(
        &mut self,
        address: Address,
        address_space: AddressSpaceId,
        avoid_side_effects: bool,
        phase: ReadPhase,
        buffer: &mut [u8],
    ) -> Result<Interaction<()>, MemoryError> {
        match phase {
            ReadPhase::Assert => {
                self.memory_read(address, address_space, avoid_side_effects, buffer)?;

                let needs_settle = !avoid_side_effects
                    && RangeInclusive::from_start_and_length(address, buffer.len()).any(
                        |address| {
                            matches!(
                                CpuAccessibleRegister::from_repr(address as u16),
                                Some(
                                    CpuAccessibleRegister::PpuStatus
                                        | CpuAccessibleRegister::OamData
                                )
                            )
                        },
                    );

                if needs_settle {
                    Ok(Interaction::Settle(()))
                } else {
                    Ok(Interaction::Complete(()))
                }
            }
            ReadPhase::Latch => {
                for (address, buffer) in
                    RangeInclusive::from_start_and_length(address, buffer.len())
                        .zip(buffer.iter_mut())
                {
                    match CpuAccessibleRegister::from_repr(address as u16).unwrap() {
                        CpuAccessibleRegister::PpuStatus => {
                            *buffer = (*buffer & 0b1001_1111) | self.sprite_flag_bits();

                            self.refresh_io_latch(*buffer, 0b0110_0000);
                        }
                        CpuAccessibleRegister::OamData => {
                            *buffer = self.oam_data_value();

                            self.refresh_io_latch(*buffer, 0b1111_1111);
                        }
                        _ => {}
                    }
                }

                Ok(Interaction::Complete(()))
            }
        }
    }

    fn memory_read(
        &mut self,
        address: Address,
        _address_space: AddressSpaceId,
        avoid_side_effects: bool,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        for (address, buffer) in
            RangeInclusive::from_start_and_length(address, buffer.len()).zip(buffer.iter_mut())
        {
            let register = CpuAccessibleRegister::from_repr(address as u16).unwrap();
            tracing::trace!("Reading from PPU register: {:?}", register);

            match register {
                CpuAccessibleRegister::PpuStatus => {
                    let value = (self.state.io_latch & 0b0001_1111)
                        | ((self.state.entered_vblank as u8) << 7)
                        | self.sprite_flag_bits();

                    *buffer = value;

                    if !avoid_side_effects {
                        self.state.vram_address_pointer_write_phase = false;
                        self.state.entered_vblank = false;
                        self.refresh_io_latch(value, 0b1110_0000);

                        RuntimeHandle::with_current(|runtime| {
                            let timestamp = runtime.current_timestamp();
                            let vblank_timestamp = self.state.next_vblank_timestamp;

                            if timestamp <= vblank_timestamp
                                && vblank_timestamp - timestamp <= self.period
                            {
                                self.state.suppress_vblank = true;
                            }

                            self.update_nmi_line(runtime);
                        });
                    }
                }
                CpuAccessibleRegister::OamData => {
                    let value = self.oam_data_value();

                    *buffer = value;

                    if !avoid_side_effects {
                        self.refresh_io_latch(value, 0b1111_1111);
                    }
                }
                CpuAccessibleRegister::PpuData => {
                    RuntimeHandle::with_current(|runtime| {
                        let timestamp = runtime.current_timestamp();

                        let mut ppu_address_space =
                            runtime.address_space(self.ppu_address_space).unwrap();

                        let vram_address_pointer = self.state.vram_address_pointer & 0x3fff;
                        let palette_data = PALETTE_ADDRESSES
                            .contains(&vram_address_pointer)
                            .then(|| self.read_palette_ram(vram_address_pointer as u8));

                        if avoid_side_effects {
                            *buffer = match palette_data {
                                Some(data) => data,
                                None => ppu_address_space
                                    .read_le_value::<_, true>(
                                        vram_address_pointer as usize,
                                        timestamp,
                                    )
                                    .unwrap_or_default(),
                            };
                        } else {
                            let bus_data: u8 = ppu_address_space
                                .read_le_value::<_, false>(vram_address_pointer as usize, timestamp)
                                .unwrap_or_default();

                            match palette_data {
                                // RGB models do not have this quirk
                                Some(data) if R::BYPASS_READ_BUFFER_FOR_PPUDATA_PALETTE_READS => {
                                    let color_mask = if self.state.greyscale {
                                        0b0011_0000
                                    } else {
                                        0b0011_1111
                                    };

                                    *buffer =
                                        (self.state.io_latch & 0b1100_0000) | (data & color_mask);
                                    self.refresh_io_latch(*buffer, 0b0011_1111);
                                    self.state.vram_read_buffer = bus_data;
                                }
                                _ => {
                                    let data = palette_data.unwrap_or(bus_data);

                                    // Delay the read through the buffer
                                    *buffer =
                                        core::mem::replace(&mut self.state.vram_read_buffer, data);
                                    self.refresh_io_latch(*buffer, 0b1111_1111);
                                }
                            }

                            self.increment_vram_address_pointer();
                        }
                    });
                }
                CpuAccessibleRegister::PpuCtrl
                | CpuAccessibleRegister::PpuMask
                | CpuAccessibleRegister::OamAddr
                | CpuAccessibleRegister::PpuScroll
                | CpuAccessibleRegister::PpuAddr => {
                    *buffer = self.state.io_latch;
                }
                CpuAccessibleRegister::OamDma => {
                    unreachable!("{:?}", register);
                }
            }
        }

        Ok(())
    }

    fn memory_write(
        &mut self,
        address: Address,
        _address_space: AddressSpaceId,
        buffer: &[u8],
    ) -> Result<(), MemoryError> {
        for (address, buffer) in
            RangeInclusive::from_start_and_length(address, buffer.len()).zip(buffer.iter())
        {
            let register = CpuAccessibleRegister::from_repr(address as u16).unwrap();
            tracing::trace!("Writing to PPU register: {:?}", register);

            if !matches!(register, CpuAccessibleRegister::OamDma) {
                self.refresh_io_latch(*buffer, 0b1111_1111);
            }

            match register {
                CpuAccessibleRegister::PpuStatus => {}
                CpuAccessibleRegister::PpuCtrl => {
                    let mut shadow_vram_address_pointer =
                        VramAddressPointerContents::from(self.state.shadow_vram_address_pointer);

                    shadow_vram_address_pointer.nametable.x = *buffer & 0b0000_0001 != 0;
                    shadow_vram_address_pointer.nametable.y = *buffer & 0b0000_0010 != 0;

                    self.state.vram_address_pointer_increment_amount =
                        if *buffer & 0b0000_0100 != 0 { 32 } else { 1 };
                    self.state.oam.sprite_8x8_pattern_table_index =
                        (*buffer & 0b0000_1000 != 0) as u8;
                    self.state.background.pattern_table_index = (*buffer & 0b0001_0000 != 0) as u8;
                    self.state.oam.sprite_8x16_mode = *buffer & 0b0010_0000 != 0;

                    self.state.vblank_nmi_enabled = *buffer & 0b1000_0000 != 0;
                    self.state.shadow_vram_address_pointer = shadow_vram_address_pointer.into();

                    RuntimeHandle::with_current(|runtime| {
                        let timestamp = runtime.current_timestamp();
                        let vblank_end_timestamp = self.state.vblank_end_timestamp;

                        if !self.state.nmi_line_low
                            && timestamp < vblank_end_timestamp
                            && vblank_end_timestamp - timestamp <= self.period * NMI_ENABLE_CUTOFF
                        {
                            self.state.nmi_armed = false;
                        }

                        self.update_nmi_line(runtime);
                    });
                }
                CpuAccessibleRegister::PpuMask => {
                    self.state.greyscale = *buffer & 0b0000_0001 != 0;
                    self.state.background.show_leftmost_pixels = *buffer & 0b0000_0010 != 0;
                    self.state.oam.show_leftmost_pixels = *buffer & 0b0000_0100 != 0;
                    self.state.color_emphasis.red = *buffer & 0b0010_0000 != 0;
                    self.state.color_emphasis.green = *buffer & 0b0100_0000 != 0;
                    self.state.color_emphasis.blue = *buffer & 0b1000_0000 != 0;
                    self.state.emphasis_index = *buffer >> 5;

                    RuntimeHandle::with_current(|runtime| {
                        runtime.schedule_event_relative::<Self>(
                            &self.path,
                            EventMode::Once,
                            self.period * RENDERING_ENABLE_DELAY,
                            PpuEvent::ApplyRenderingEnable {
                                background: *buffer & 0b0000_1000 != 0,
                                sprites: *buffer & 0b0001_0000 != 0,
                            },
                        );
                    });
                }
                CpuAccessibleRegister::OamAddr => {
                    self.state.oam.oam_addr = *buffer;
                }
                CpuAccessibleRegister::OamData => {
                    if self.rendering_enabled() && self.is_on_rendering_scanline() {
                        self.state.oam.oam_addr =
                            self.state.oam.oam_addr.wrapping_add(4) & 0b1111_1100;
                    } else {
                        self.state.oam.write(self.state.oam.oam_addr, *buffer);
                        self.state.oam.oam_addr = self.state.oam.oam_addr.wrapping_add(1);
                    }
                }
                CpuAccessibleRegister::PpuScroll => {
                    let mut shadow_vram_address_pointer =
                        VramAddressPointerContents::from(self.state.shadow_vram_address_pointer);

                    if self.state.vram_address_pointer_write_phase {
                        // fine scroll y
                        shadow_vram_address_pointer.fine_y = *buffer & 0b0000_0111;
                        // coarse scroll y
                        shadow_vram_address_pointer.coarse.y = (*buffer & 0b1111_1000) >> 3;
                    } else {
                        // fine scroll x
                        self.state.background.fine_x_scroll = *buffer & 0b0000_0111;
                        // coarse scroll x
                        shadow_vram_address_pointer.coarse.x = (*buffer & 0b1111_1000) >> 3;
                    }

                    self.state.vram_address_pointer_write_phase =
                        !self.state.vram_address_pointer_write_phase;
                    self.state.shadow_vram_address_pointer = shadow_vram_address_pointer.into();
                }
                CpuAccessibleRegister::PpuAddr => {
                    let mut unpacked_address = self.state.shadow_vram_address_pointer.to_be_bytes();

                    if self.state.vram_address_pointer_write_phase {
                        unpacked_address[1] = *buffer;
                    } else {
                        unpacked_address[0] = *buffer & 0b0011_1111;
                    }

                    self.state.shadow_vram_address_pointer =
                        u16::from_be_bytes(unpacked_address) & 0b0111_1111_1111_1111;

                    // Write the completed address
                    if self.state.vram_address_pointer_write_phase {
                        RuntimeHandle::with_current(|runtime| {
                            runtime.schedule_event_relative::<Self>(
                                &self.path,
                                EventMode::Once,
                                self.period * VRAM_ADDRESS_WRITE_DELAY,
                                PpuEvent::ApplyVramAddress,
                            );
                        });
                    }

                    self.state.vram_address_pointer_write_phase =
                        !self.state.vram_address_pointer_write_phase;
                }
                CpuAccessibleRegister::PpuData => {
                    RuntimeHandle::with_current(|runtime| {
                        let timestamp = runtime.current_timestamp();

                        let mut ppu_address_space =
                            runtime.address_space(self.ppu_address_space).unwrap();

                        let vram_address_pointer = self.state.vram_address_pointer & 0x3fff;

                        if PALETTE_ADDRESSES.contains(&vram_address_pointer) {
                            self.write_palette_ram(vram_address_pointer as u8, *buffer);
                        } else {
                            // Redirect into the ppu address space
                            let _ = ppu_address_space.write_le_value(
                                vram_address_pointer as usize,
                                timestamp,
                                *buffer,
                            );
                        }

                        self.increment_vram_address_pointer();
                    });
                }
                CpuAccessibleRegister::OamDma => {
                    RuntimeHandle::with_current(|runtime| {
                        let timestamp = runtime.current_timestamp();

                        let mut cpu_address_space =
                            runtime.address_space(self.cpu_address_space).unwrap();

                        let page = u16::from(*buffer) << 8;

                        runtime.schedule_event_now::<Mos6502<Ricoh2A0x>>(
                            &self.processor_path,
                            EventMode::Once,
                            Mos6502Event::FlagChange {
                                pin: Pin::Rdy,
                                value: false,
                            },
                        );

                        let processor_period = R::processor_period();
                        let write_cycle = (timestamp / processor_period).to_num::<u128>();
                        let halt_cycle = write_cycle + 1;
                        let stall_cycles = OAM_DMA_STALL_CYCLES
                            + u128::from(halt_cycle % 2 == OAM_DMA_PUT_CYCLE_PARITY);

                        // Make sure the cpu wakes up
                        runtime.schedule_event_at::<Mos6502<Ricoh2A0x>>(
                            &self.processor_path,
                            EventMode::Once,
                            processor_period * (halt_cycle + stall_cycles),
                            Mos6502Event::FlagChange {
                                pin: Pin::Rdy,
                                value: true,
                            },
                        );

                        // Read off OAM data immediately, this is done for performance and should not
                        // have any side effects
                        let mut data = [0; 256];

                        if (0x2000..0x4000).contains(&page) {
                            drop(cpu_address_space);

                            for (offset, value) in data.iter_mut().enumerate() {
                                let register = 0x2000 | (offset & 0b111);

                                let _ = self.memory_read(
                                    register,
                                    self.cpu_address_space,
                                    false,
                                    core::slice::from_mut(value),
                                );
                            }
                        } else if cpu_address_space
                            .read::<_, false>(page as usize, timestamp, &mut data)
                            .is_err()
                        {
                            for (offset, value) in data.iter_mut().enumerate() {
                                *value = cpu_address_space
                                    .read_le_value::<_, false>(
                                        usize::from(page) + offset,
                                        timestamp,
                                    )
                                    .unwrap_or_default();
                            }
                        }

                        for (offset, value) in data.into_iter().enumerate() {
                            let address = self.state.oam.oam_addr.wrapping_add(offset as u8);

                            self.state.oam.write(address, value);
                        }
                    });
                }
            }
        }

        Ok(())
    }

    fn handle_event(&mut self, event: Box<dyn Event>) {
        let event = downcast_event::<Self>(event);

        RuntimeHandle::with_current(|runtime| match event {
            PpuEvent::VblankStart => {
                if !core::mem::take(&mut self.state.suppress_vblank) {
                    self.state.entered_vblank = true;

                    runtime.schedule_event_relative::<Self>(
                        &self.path,
                        EventMode::Once,
                        self.period * NMI_ARM_DELAY,
                        PpuEvent::ArmNmi,
                    );
                }

                let vblank_len =
                    Period::from_num(TOTAL_SCANLINE_LENGTH as u128 * R::VBLANK_LENGTH as u128);

                let delay = self.period * vblank_len;
                self.state.vblank_end_timestamp = runtime.current_timestamp() + delay;

                runtime.schedule_event_relative::<Self>(
                    &self.path,
                    EventMode::Once,
                    delay,
                    PpuEvent::VblankEnd,
                );
            }
            PpuEvent::ApplyVramAddress => {
                self.state.vram_address_pointer = self.state.shadow_vram_address_pointer;
            }
            PpuEvent::ApplyRenderingEnable {
                background,
                sprites,
            } => {
                let was_rendering = self.rendering_enabled();

                self.state.background.rendering_enabled = background;
                self.state.oam.rendering_enabled = sprites;

                let is_rendering = self.rendering_enabled();

                if was_rendering && !is_rendering {
                    self.seed_oam_corruption();
                } else if !was_rendering && is_rendering && self.is_on_rendering_scanline() {
                    self.process_oam_corruption();
                }
            }
            PpuEvent::ArmNmi => {
                self.state.nmi_armed = true;
                self.update_nmi_line(runtime);
            }
            PpuEvent::VblankEnd => {
                self.state.entered_vblank = false;
                self.state.oam.sprite_zero_hit = false;
                self.state.oam.overflow = false;
                self.state.nmi_armed = false;
                self.state.odd_frame = !self.state.odd_frame;
                self.update_nmi_line(runtime);
                self.decay_io_latch();

                runtime.write_framebuffer::<G, _>(&self.framebuffer_path, |framebuffer, _| {
                    self.backend.as_mut().unwrap().commit_staging_buffer(
                        self.staging_buffer.as_view().into_layout().unwrap(),
                        framebuffer,
                    );
                });

                runtime.schedule_event_relative::<Self>(
                    &self.path,
                    EventMode::Once,
                    self.period * TOTAL_SCANLINE_LENGTH as u128,
                    PpuEvent::FrameLengthDecided,
                );
            }
            PpuEvent::FrameLengthDecided => {
                let lines_until_next_vblank = R::TOTAL_SCANLINES - R::VBLANK_LENGTH - 1;
                let mut cycles_until_next_vblank =
                    TOTAL_SCANLINE_LENGTH as u128 * lines_until_next_vblank as u128;

                if core::mem::take(&mut self.state.skipped_dot_this_frame) {
                    cycles_until_next_vblank -= 1;
                }

                let delay = self.period * cycles_until_next_vblank;
                self.state.next_vblank_timestamp = runtime.current_timestamp() + delay;

                runtime.schedule_event_relative::<Self>(
                    &self.path,
                    EventMode::Once,
                    delay,
                    PpuEvent::VblankStart,
                );
            }
        });
    }
}

impl<R: Region, G: GraphicsApi> Ppu<R, G> {
    fn sprite_flag_bits(&self) -> u8 {
        ((self.state.oam.sprite_zero_hit as u8) << 6) | ((self.state.oam.overflow as u8) << 5)
    }

    fn oam_data_value(&self) -> u8 {
        if self.is_evaluating_sprites() {
            self.oam_bus_value()
        } else {
            self.state
                .oam
                .data
                .read_le_value(usize::from(self.state.oam.oam_addr))
        }
    }

    fn update_nmi_line(&mut self, runtime: &RuntimeHandle) {
        let line_low =
            self.state.nmi_armed && self.state.entered_vblank && self.state.vblank_nmi_enabled;

        if line_low != self.state.nmi_line_low {
            self.state.nmi_line_low = line_low;

            runtime.schedule_event_now::<Mos6502<Ricoh2A0x>>(
                &self.processor_path,
                EventMode::Once,
                Mos6502Event::FlagChange {
                    pin: Pin::Nmi,
                    value: !line_low,
                },
            );
        }
    }

    #[inline]
    fn read_palette_ram(&self, address: u8) -> u8 {
        self.state
            .palette_ram
            .read_le_value(palette_ram_index(address))
    }

    fn write_palette_ram(&mut self, address: u8, value: u8) {
        self.state
            .palette_ram
            .write_le_value(palette_ram_index(address), value & 0b0011_1111);
    }

    fn refresh_io_latch(&mut self, value: u8, mask: u8) {
        self.state.io_latch = (self.state.io_latch & !mask) | (value & mask);

        for (bit, refresh_frame) in self.state.io_latch_refresh_frames.iter_mut().enumerate() {
            if mask & (1 << bit) != 0 {
                *refresh_frame = self.state.frame_count;
            }
        }
    }

    fn decay_io_latch(&mut self) {
        self.state.frame_count = self.state.frame_count.wrapping_add(1);

        for (bit, refresh_frame) in self.state.io_latch_refresh_frames.iter().enumerate() {
            if self.state.frame_count.wrapping_sub(*refresh_frame) > IO_LATCH_DECAY_FRAMES {
                self.state.io_latch &= !(1 << bit);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PpuEvent {
    VblankStart,
    ArmNmi,
    VblankEnd,
    FrameLengthDecided,
    ApplyVramAddress,
    ApplyRenderingEnable { background: bool, sprites: bool },
}

#[inline]
fn palette_ram_index(address: u8) -> Address {
    let index = Address::from(address) % PALETTE_RAM_SIZE;

    if index & 0b1_0011 == 0b1_0000 {
        index & !0b1_0000
    } else {
        index
    }
}
