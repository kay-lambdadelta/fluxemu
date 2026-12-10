use core::range::RangeInclusive;

use fluxemu_graphics::{
    api::GraphicsApi,
    texture::{Fixed, RefMutTexture},
};
use fluxemu_math::range::ContiguousRange;
use fluxemu_runtime::{
    RuntimeHandle,
    memory::{AddressSpace, ReadMode},
    scheduler::{Period, QuantaAllocator, SpeculationAborted, SpeculativeSpan},
};
use nalgebra::Point2;
use palette::Srgba;

use crate::{
    ppu::{
        ATTRIBUTE_BASE_ADDRESS, BACKGROUND_PALETTE_BASE_INDEX, NAMETABLE_BASE_ADDRESS, Ppu,
        SPRITE_PALETTE_BASE_INDEX, TOTAL_SCANLINE_LENGTH, VISIBLE_SCANLINE_LENGTH,
        color::PpuColorIndex,
        oam::{OamSprite, SECONDARY_OAM_SIZE, SpriteEvaluationState},
        palette_ram_index,
        state::{State, VramAddressPointerContents},
    },
    region::Region,
};

type ScanlineView<'a> =
    RefMutTexture<'a, Srgba<u8>, Fixed<{ VISIBLE_SCANLINE_LENGTH as usize }, 1>>;

const SECONDARY_OAM_MASK: u8 = (SECONDARY_OAM_SIZE - 1) as u8;

#[derive(Clone, Copy)]
struct ScanlineRenderCache {
    emphasis_index: usize,
    color_mask: u8,
    fine_x_scroll: u8,
    background_rendering_enabled: bool,
    background_show_leftmost: bool,
    oam_rendering_enabled: bool,
    oam_show_leftmost: bool,
    backdrop_color: PpuColorIndex,
}

#[inline(always)]
fn read_ppu_byte(
    address_space: &mut AddressSpace<'_>,
    mode: ReadMode<'_, '_>,
    address: usize,
) -> Result<u8, SpeculationAborted> {
    match mode {
        ReadMode::Direct(timestamp) => Ok(address_space
            .read_le_value::<u8, false>(address, timestamp)
            .unwrap_or_default()),
        ReadMode::Speculative(span) => Ok(address_space
            .read_le_value_speculative::<u8>(span, address)?
            .unwrap_or_default()),
    }
}

#[derive(Clone, Copy)]
enum Step {
    Dot,
    Scanline,
}

impl<R: Region, G: GraphicsApi> Ppu<R, G> {
    #[inline]
    pub(super) fn task(
        &mut self,
        runtime_handle: &RuntimeHandle,
        mut quanta_allocator: QuantaAllocator<'_, '_>,
    ) {
        let mut ppu_address_space = runtime_handle
            .address_space(self.ppu_address_space)
            .unwrap();
        let dot_period = quanta_allocator.period();
        let scanline_period = dot_period.wrapping_mul_int(u128::from(TOTAL_SCANLINE_LENGTH));

        quanta_allocator.run(
            self,
            #[inline]
            |_| (Step::Dot, dot_period),
            #[inline]
            |ppu| {
                let can_speculate_scanline = ppu.state.cycle_counter.x == 0
                    && ppu.state.cycle_counter.y != R::PRERENDER_SCANLINE;

                can_speculate_scanline.then_some((Step::Scanline, scanline_period))
            },
            #[inline(always)]
            |ppu, step, mut context| match step {
                Step::Scanline => {
                    let span = context.as_speculative().unwrap();

                    ppu.run_speculative_scanline(&mut ppu_address_space, span)
                }
                Step::Dot => {
                    core::hint::cold_path();

                    let timestamp = context.quantum().midpoint();

                    if ppu.state.cycle_counter.y < R::VISIBLE_SCANLINES {
                        ppu.process_visible_scanline(&mut ppu_address_space, timestamp);

                        ppu.advance_cycle_counter();
                    } else if ppu.state.cycle_counter.y == R::PRERENDER_SCANLINE {
                        ppu.process_prerender_scanline(&mut ppu_address_space, timestamp);

                        if R::SKIPS_DOT_ON_ODD_FRAME
                            && ppu.state.cycle_counter.x == 339
                            && ppu.state.odd_frame
                            && ppu.rendering_enabled()
                        {
                            ppu.state.cycle_counter = Point2::default();
                            ppu.state.skipped_dot_this_frame = true;
                        } else {
                            ppu.advance_cycle_counter();
                        }
                    } else {
                        ppu.advance_cycle_counter();
                    }

                    Ok(())
                }
            },
        );
    }

    fn run_speculative_scanline(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        span: &mut SpeculativeSpan<'_>,
    ) -> Result<(), SpeculationAborted> {
        let y = self.state.cycle_counter.y;

        if y >= R::VISIBLE_SCANLINES {
            let next_y = y + 1;
            self.state.cycle_counter.y = if next_y >= R::TOTAL_SCANLINES {
                0
            } else {
                next_y
            };
            return Ok(());
        }

        if !self.rendering_enabled() {
            let emphasis_index = usize::from(self.state.emphasis_index & 0b111);
            let color_mask = if self.state.greyscale {
                0b0011_0000
            } else {
                0b0011_1111
            };
            let backdrop_color = usize::from(self.calculate_background_color(0, 0) & color_mask);
            let pixel = self.palette[emphasis_index][backdrop_color];

            let mut row = self
                .staging_buffer
                .view_mut::<Fixed<{ VISIBLE_SCANLINE_LENGTH as usize }, 1>>(
                    ..,
                    RangeInclusive::from_single(usize::from(y)),
                );
            row.fill(pixel);

            self.state.oam.sprite_units.drain_counters();
            self.state.cycle_counter.y = y + 1;
            return Ok(());
        }

        // Dot 0
        self.process_oam_corruption();
        self.latch_secondary_oam();

        // Dot 1 init
        self.state.oam.secondary_address = 0;
        self.state.oam.secondary_overflow = false;
        self.state.oam.sprite_zero_in_secondary = false;
        self.state.oam.sprite_evaluation_state = SpriteEvaluationState::Searching;

        // Dots 1..=256 (32 tiles of 8 dots)
        let cache = self.state.scanline_render_cache();
        let mut row: ScanlineView<'_> = self
            .staging_buffer
            .view_mut(.., RangeInclusive::from_single(usize::from(y)));

        if self.state.oam.sprite_units.has_opaque_pixels() {
            self.state.render_speculative_visible_dots::<true>(
                y,
                &self.palette,
                &cache,
                &mut row,
                address_space,
                span,
            )?;
        } else {
            self.state.render_speculative_visible_dots::<false>(
                y,
                &self.palette,
                &cache,
                &mut row,
                address_space,
                span,
            )?;
            self.state.oam.sprite_units.drain_counters();
        }

        self.state.oam.secondary_address = 0;
        self.state.oam.secondary_overflow = false;
        self.increment_fine_y();

        // Dots 257..=320 (8 sprites of 8 dots)
        self.copy_horizontal_scroll();
        for sprite_index in 0..8usize {
            self.step_sprite_fetch(sprite_index, address_space, span)?;
        }

        // Dots 321..=336 (2 tiles of 8 dots)
        for _ in 0..2 {
            self.step_prefetch_tile(address_space, span)?;
        }

        // Dots 337..=340
        for _ in 0..4 {
            self.latch_secondary_oam();
        }
        self.state.oam.secondary_overflow = false;
        self.arm_sprite_counters();

        self.state.cycle_counter.x = 0;
        self.state.cycle_counter.y = y + 1;

        Ok(())
    }

    #[inline]
    fn step_sprite_fetch(
        &mut self,
        sprite_index: usize,
        address_space: &mut AddressSpace<'_>,
        span: &mut SpeculativeSpan<'_>,
    ) -> Result<(), SpeculationAborted> {
        self.drive_sprite_phase::<0>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<1>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<2>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<3>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<4>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<5>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<6>(sprite_index, address_space, ReadMode::Speculative(span))?;
        self.drive_sprite_phase::<7>(sprite_index, address_space, ReadMode::Speculative(span))?;

        Ok(())
    }

    #[inline]
    fn step_prefetch_tile(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        span: &mut SpeculativeSpan<'_>,
    ) -> Result<(), SpeculationAborted> {
        for _ in 0..8 {
            self.latch_secondary_oam();
            self.state.shift_background_registers();
        }

        self.state.background.nametable_address_low = self.state.vram_address_pointer as u8;
        self.state
            .fetch_nametable(address_space, ReadMode::Speculative(span))?;
        self.state
            .fetch_attribute(address_space, ReadMode::Speculative(span))?;
        self.state
            .fetch_pattern_table_low(address_space, ReadMode::Speculative(span))?;
        self.state
            .fetch_pattern_table_high(address_space, ReadMode::Speculative(span))?;

        Ok(())
    }

    #[inline]
    fn advance_cycle_counter(&mut self) {
        self.state.cycle_counter.x += 1;

        if self.state.cycle_counter.x >= TOTAL_SCANLINE_LENGTH {
            self.state.cycle_counter.x = 0;
            self.state.cycle_counter.y += 1;

            if self.state.cycle_counter.y >= R::TOTAL_SCANLINES {
                self.state.cycle_counter.y = 0;
            }
        }
    }

    #[inline]
    fn process_visible_scanline(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        let position = self.state.cycle_counter;
        let x = position.x;
        let rendering_enabled = self.rendering_enabled();

        if let 1..=256 = x {
            if x == 1 && rendering_enabled {
                self.state.oam.secondary_address = 0;
                self.state.oam.secondary_overflow = false;
                self.state.oam.sprite_zero_in_secondary = false;
                self.state.oam.sprite_evaluation_state = SpriteEvaluationState::Searching;
            }

            self.render_pixel(position);

            if rendering_enabled {
                let _ = self.drive_background_pipeline(x, address_space, timestamp);

                if x <= 64 {
                    self.clear_secondary_oam(x);

                    if x == 64 {
                        self.state.oam.secondary_address = 0;
                        self.state.oam.secondary_overflow = false;
                    }
                } else {
                    self.evaluate_sprites(x);

                    if x == 256 {
                        self.state.oam.secondary_address = 0;
                        self.state.oam.secondary_overflow = false;
                        self.increment_fine_y();
                    }
                }
            }
        } else if rendering_enabled {
            self.process_visible_hblank(x, address_space, timestamp);
        }
    }

    fn process_visible_hblank(
        &mut self,
        x: u16,
        address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        match x {
            0 => {
                self.process_oam_corruption();
                self.latch_secondary_oam();
            }
            257..=320 => {
                if x == 257 {
                    self.copy_horizontal_scroll();
                }

                let _ = self.drive_sprite_pipeline(x, address_space, timestamp);
            }
            321..=336 => {
                self.latch_secondary_oam();
                let _ = self.drive_background_pipeline(x, address_space, timestamp);
            }
            337..=340 => {
                self.latch_secondary_oam();

                if x == 340 {
                    self.state.oam.secondary_overflow = false;
                    self.arm_sprite_counters();
                }
            }
            _ => {}
        }
    }

    #[cold]
    fn process_prerender_scanline(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        if !self.rendering_enabled() {
            return;
        }

        let x = self.state.cycle_counter.x;
        match x {
            0 => self.process_oam_corruption(),
            1..=64 => {
                if x == 1 {
                    self.state.oam.secondary_address = 0;
                    self.state.oam.secondary_overflow = false;
                }

                let _ = self.drive_background_pipeline(x, address_space, timestamp);

                if x.is_multiple_of(2) {
                    self.increment_secondary_oam_address();
                }

                if x == 64 {
                    self.state.oam.secondary_address = 0;
                    self.state.oam.secondary_overflow = false;
                }
            }
            65..=256 => {
                let _ = self.drive_background_pipeline(x, address_space, timestamp);

                if x == 256 {
                    self.state.oam.secondary_address = 0;
                    self.state.oam.secondary_overflow = false;
                    self.increment_fine_y();
                }
            }
            257..=320 => {
                if x == 257 {
                    self.copy_horizontal_scroll();
                } else if let 280..=304 = x {
                    self.copy_vertical_scroll();
                }

                let _ = self.drive_sprite_pipeline(x, address_space, timestamp);
            }
            321..=336 => {
                let _ = self.drive_background_pipeline(x, address_space, timestamp);
            }
            340 => {
                self.state.oam.secondary_overflow = false;
                self.arm_sprite_counters();
            }
            _ => {}
        }
    }

    #[inline]
    fn latch_secondary_oam(&mut self) {
        self.state.oam.bus_latch = self
            .state
            .oam
            .secondary_data
            .read_le_value(usize::from(self.state.oam.secondary_address));
    }

    #[inline]
    fn copy_horizontal_scroll(&mut self) {
        let t = VramAddressPointerContents::from(self.state.shadow_vram_address_pointer);
        let mut v = VramAddressPointerContents::from(self.state.vram_address_pointer);

        v.nametable.x = t.nametable.x;
        v.coarse.x = t.coarse.x;

        self.state.vram_address_pointer = u16::from(v);
    }

    #[inline]
    fn copy_vertical_scroll(&mut self) {
        let t = VramAddressPointerContents::from(self.state.shadow_vram_address_pointer);
        let mut v = VramAddressPointerContents::from(self.state.vram_address_pointer);

        v.nametable.y = t.nametable.y;
        v.coarse.y = t.coarse.y;
        v.fine_y = t.fine_y;

        self.state.vram_address_pointer = u16::from(v);
    }

    #[inline]
    fn render_pixel(&mut self, position: Point2<u16>) {
        let cache = self.state.scanline_render_cache();
        let rendering_enabled = self.rendering_enabled();
        let scanline_position_x = position.x - 1;
        let pixel = self.state.render_pixel_with_cache::<true, false>(
            &self.palette,
            scanline_position_x,
            &cache,
            rendering_enabled,
        );

        let pixel_index = usize::from(position.y) * 256 + usize::from(scanline_position_x);
        if let Some(slice) = self.staging_buffer.as_slice_mut() {
            slice[pixel_index] = pixel;
        }
    }

    #[inline]
    pub(super) fn rendering_enabled(&self) -> bool {
        self.state.background.rendering_enabled || self.state.oam.rendering_enabled
    }

    #[inline]
    pub(super) fn is_evaluating_sprites(&self) -> bool {
        self.rendering_enabled() && self.state.cycle_counter.y < R::VISIBLE_SCANLINES
    }

    #[inline]
    pub(super) fn is_on_rendering_scanline(&self) -> bool {
        self.state.cycle_counter.y < R::VISIBLE_SCANLINES
            || self.state.cycle_counter.y == R::PRERENDER_SCANLINE
    }

    pub(super) fn seed_oam_corruption(&mut self) {
        if !R::HAS_OAM_ROW_CORRUPTION || !self.is_on_rendering_scanline() {
            return;
        }

        let secondary_address = self.state.oam.secondary_address;

        let row = if self.state.cycle_counter.y < R::VISIBLE_SCANLINES
            && let 65..=256 = self.state.cycle_counter.x
        {
            secondary_address.next_multiple_of(4) & SECONDARY_OAM_MASK
        } else {
            secondary_address
        };

        self.state.oam.pending_oam_corruption_row = Some(row);
    }

    pub(super) fn process_oam_corruption(&mut self) {
        let Some(row) = self.state.oam.pending_oam_corruption_row.take() else {
            return;
        };

        let mut row_0 = [0; 8];
        self.state.oam.data.read(0, &mut row_0);
        self.state
            .oam
            .data
            .write(usize::from(row) * row_0.len(), &row_0);

        let secondary_0: u8 = self.state.oam.secondary_data.read_le_value(0);
        self.state
            .oam
            .secondary_data
            .write_le_value(usize::from(row), secondary_0);
    }

    #[inline]
    pub(super) fn oam_bus_value(&self) -> u8 {
        self.state.oam.bus_latch
    }

    pub(super) fn increment_vram_address_pointer(&mut self) {
        if self.rendering_enabled() && self.is_on_rendering_scanline() {
            self.state.increment_coarse_x();
            self.increment_fine_y();
        } else {
            self.state.vram_address_pointer = self
                .state
                .vram_address_pointer
                .wrapping_add(u16::from(self.state.vram_address_pointer_increment_amount))
                & 0b0111_1111_1111_1111;
        }
    }

    #[inline]
    fn increment_fine_y(&mut self) {
        let mut vram_address_pointer_contents =
            VramAddressPointerContents::from(self.state.vram_address_pointer);

        if vram_address_pointer_contents.fine_y == 7 {
            vram_address_pointer_contents.fine_y = 0;

            if vram_address_pointer_contents.coarse.y == 29 {
                vram_address_pointer_contents.coarse.y = 0;

                vram_address_pointer_contents.nametable.y =
                    !vram_address_pointer_contents.nametable.y;
            } else if vram_address_pointer_contents.coarse.y == 31 {
                vram_address_pointer_contents.coarse.y = 0;
            } else {
                vram_address_pointer_contents.coarse.y += 1;
            }
        } else {
            vram_address_pointer_contents.fine_y += 1;
        }

        self.state.vram_address_pointer = u16::from(vram_address_pointer_contents);
    }

    #[inline]
    fn increment_secondary_oam_address(&mut self) {
        self.state.increment_secondary_oam_address();
    }

    #[inline]
    fn clear_secondary_oam(&mut self, x: u16) {
        if x.is_multiple_of(2) {
            self.state.clear_secondary_oam_phase::<2>();
        } else {
            self.state.clear_secondary_oam_phase::<1>();
        }
    }

    #[inline]
    fn evaluate_sprites(&mut self, x: u16) {
        if x.is_multiple_of(2) {
            self.state.evaluate_sprites_phase::<2>(x);
        } else {
            self.state.evaluate_sprites_phase::<1>(x);
        }
    }

    #[inline]
    fn arm_sprite_counters(&mut self) {
        self.state.oam.sprite_units.arm_counters();
    }

    #[inline(always)]
    fn fetch_sprite_pattern(
        &self,
        sprite: &OamSprite,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
        high: bool,
    ) -> Result<u8, SpeculationAborted> {
        let scanline_y = self.state.cycle_counter.y & 0xff;
        let address = self
            .state
            .oam
            .calculate_sprite_pattern_address(sprite, scanline_y, high);

        let pattern = read_ppu_byte(address_space, mode, address as usize)?;

        Ok(if !self.state.sprite_in_range(sprite.position.y) {
            0
        } else if sprite.flip.x {
            pattern.reverse_bits()
        } else {
            pattern
        })
    }

    #[inline]
    fn drive_sprite_pipeline(
        &mut self,
        x: u16,
        address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) -> Result<(), SpeculationAborted> {
        let position = x - 257;
        let sprite_index = usize::from(position / 8);

        match position % 8 {
            0 => self.drive_sprite_phase::<0>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            1 => self.drive_sprite_phase::<1>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            2 => self.drive_sprite_phase::<2>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            3 => self.drive_sprite_phase::<3>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            4 => self.drive_sprite_phase::<4>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            5 => self.drive_sprite_phase::<5>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            6 => self.drive_sprite_phase::<6>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            7 => self.drive_sprite_phase::<7>(
                sprite_index,
                address_space,
                ReadMode::Direct(timestamp),
            ),
            _ => unreachable!(),
        }
    }

    #[inline(always)]
    fn drive_sprite_phase<const PHASE: u16>(
        &mut self,
        sprite_index: usize,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
    ) -> Result<(), SpeculationAborted> {
        self.state.oam.oam_addr = 0;

        let byte: u8 = self
            .state
            .oam
            .secondary_data
            .read_le_value(usize::from(self.state.oam.secondary_address));
        self.state.oam.bus_latch = byte;

        match PHASE {
            0..=3 => {
                self.state.oam.sprite_fetch_latch[usize::from(PHASE)] = byte;

                if PHASE < 3 {
                    self.increment_secondary_oam_address();
                }
            }
            5 => {
                let sprite = OamSprite::from_bytes(self.state.oam.sprite_fetch_latch);

                self.state.oam.fetched_pattern_table_low =
                    self.fetch_sprite_pattern(&sprite, address_space, mode, false)?;
            }
            7 => {
                let sprite = OamSprite::from_bytes(self.state.oam.sprite_fetch_latch);
                let pattern_high = self.fetch_sprite_pattern(&sprite, address_space, mode, true)?;
                let pattern_low = self.state.oam.fetched_pattern_table_low;
                let is_sprite_zero = sprite_index == 0 && self.state.oam.sprite_zero_in_secondary;

                self.state.oam.sprite_units.load(
                    sprite_index,
                    &sprite,
                    pattern_low,
                    pattern_high,
                    is_sprite_zero,
                );

                self.increment_secondary_oam_address();
            }
            _ => {}
        }

        Ok(())
    }

    #[inline]
    fn drive_background_pipeline(
        &mut self,
        x: u16,
        address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) -> Result<(), SpeculationAborted> {
        match x % 8 {
            1 => self
                .state
                .drive_background_phase::<1>(address_space, ReadMode::Direct(timestamp)),
            2 => self
                .state
                .drive_background_phase::<2>(address_space, ReadMode::Direct(timestamp)),
            4 => self
                .state
                .drive_background_phase::<4>(address_space, ReadMode::Direct(timestamp)),
            6 => self
                .state
                .drive_background_phase::<6>(address_space, ReadMode::Direct(timestamp)),
            0 => self
                .state
                .drive_background_phase::<8>(address_space, ReadMode::Direct(timestamp)),
            _ => self
                .state
                .drive_background_phase::<3>(address_space, ReadMode::Direct(timestamp)),
        }
    }

    #[inline]
    pub fn calculate_background_color(&self, attribute: u8, color: u8) -> PpuColorIndex {
        self.state.calculate_background_color(attribute, color)
    }
}

impl State {
    #[inline]
    fn scanline_render_cache(&self) -> ScanlineRenderCache {
        ScanlineRenderCache {
            emphasis_index: usize::from(self.emphasis_index & 0b111),
            color_mask: if self.greyscale {
                0b0011_0000
            } else {
                0b0011_1111
            },
            fine_x_scroll: self.background.fine_x_scroll,
            background_rendering_enabled: self.background.rendering_enabled,
            background_show_leftmost: self.background.show_leftmost_pixels,
            oam_rendering_enabled: self.oam.rendering_enabled,
            oam_show_leftmost: self.oam.show_leftmost_pixels,
            backdrop_color: self.calculate_background_color(0, 0),
        }
    }

    #[inline]
    fn render_speculative_visible_dots<const HAS_SPRITES: bool>(
        &mut self,
        y: u16,
        palette: &[[Srgba<u8>; 64]; 8],
        cache: &ScanlineRenderCache,
        row: &mut ScanlineView<'_>,
        address_space: &mut AddressSpace<'_>,
        span: &mut SpeculativeSpan<'_>,
    ) -> Result<(), SpeculationAborted> {
        for tile in 0..8u16 {
            self.step_visible_tile::<false, HAS_SPRITES>(
                Point2::new(tile * 8, y),
                palette,
                cache,
                row,
                address_space,
                span,
            )?;
        }

        self.oam.secondary_address = 0;
        self.oam.secondary_overflow = false;

        for tile in 8..32u16 {
            self.step_visible_tile::<true, HAS_SPRITES>(
                Point2::new(tile * 8, y),
                palette,
                cache,
                row,
                address_space,
                span,
            )?;
        }

        Ok(())
    }

    #[inline(always)]
    fn step_visible_tile_dot<
        const PHASE: u16,
        const EVALUATE_SPRITES: bool,
        const HAS_SPRITES: bool,
    >(
        &mut self,
        tile_origin: Point2<u16>,
        palette: &[[Srgba<u8>; 64]; 8],
        cache: &ScanlineRenderCache,
        row: &mut ScanlineView<'_>,
        address_space: &mut AddressSpace<'_>,
        span: &mut SpeculativeSpan<'_>,
    ) -> Result<(), SpeculationAborted> {
        let x = tile_origin.x + PHASE;
        let scanline_position_x = x - 1;

        row[Point2::new(usize::from(scanline_position_x as u8), 0)] = self
            .render_pixel_with_cache::<HAS_SPRITES, EVALUATE_SPRITES>(
                palette,
                scanline_position_x,
                cache,
                true,
            );
        self.drive_background_phase::<PHASE>(address_space, ReadMode::Speculative(span))?;

        if EVALUATE_SPRITES {
            self.evaluate_sprites_phase::<PHASE>(x);
        } else {
            self.clear_secondary_oam_phase::<PHASE>();
        }

        Ok(())
    }

    #[inline]
    fn step_visible_tile<const EVALUATE_SPRITES: bool, const HAS_SPRITES: bool>(
        &mut self,
        tile_origin: Point2<u16>,
        palette: &[[Srgba<u8>; 64]; 8],
        cache: &ScanlineRenderCache,
        row: &mut ScanlineView<'_>,
        address_space: &mut AddressSpace<'_>,
        span: &mut SpeculativeSpan<'_>,
    ) -> Result<(), SpeculationAborted> {
        self.step_visible_tile_dot::<1, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<2, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<3, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<4, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<5, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<6, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<7, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;
        self.step_visible_tile_dot::<8, EVALUATE_SPRITES, HAS_SPRITES>(
            tile_origin,
            palette,
            cache,
            row,
            address_space,
            span,
        )?;

        Ok(())
    }

    #[inline(always)]
    fn render_pixel_with_cache<const HAS_SPRITES: bool, const PAST_LEFTMOST: bool>(
        &mut self,
        palette: &[[Srgba<u8>; 64]; 8],
        scanline_position_x: u16,
        cache: &ScanlineRenderCache,
        rendering_enabled: bool,
    ) -> Srgba<u8> {
        let bit_position = 15 - cache.fine_x_scroll;

        let high = (self.background.pattern_high_shift >> bit_position) & 1;
        let low = (self.background.pattern_low_shift >> bit_position) & 1;

        let attribute = (self.background.attribute_shift >> (30 - cache.fine_x_scroll * 2)) & 0b11;

        let background_color_bits = (high << 1) | low;
        let is_background_visible = cache.background_rendering_enabled
            && (PAST_LEFTMOST || cache.background_show_leftmost || scanline_position_x >= 8);
        let is_background_opaque = is_background_visible && background_color_bits != 0;

        let background_color_index = if is_background_opaque {
            self.calculate_background_color(attribute as u8, background_color_bits as u8)
        } else {
            cache.backdrop_color
        };

        let color_index = if HAS_SPRITES {
            let color_relevant_sprite = self.oam.sprite_units.active_pixel();
            let sprite_behind_background = color_relevant_sprite
                .map(|sprite| sprite.behind_background)
                .unwrap_or(false);
            let sprite_color_index = color_relevant_sprite.map(|sprite| {
                self.calculate_sprite_color(sprite.palette_index, sprite.color_index)
            });

            let is_sprite_visible = cache.oam_rendering_enabled
                && (PAST_LEFTMOST || cache.oam_show_leftmost || scanline_position_x >= 8);
            let is_sprite_opaque = is_sprite_visible && sprite_color_index.is_some();

            self.sprite_zero_check(scanline_position_x, is_background_opaque);
            self.oam.sprite_units.clock(rendering_enabled);

            if is_sprite_opaque && (!sprite_behind_background || !is_background_opaque) {
                sprite_color_index.unwrap()
            } else {
                background_color_index
            }
        } else {
            background_color_index
        };

        let clamped_index = usize::from(color_index & cache.color_mask);

        palette[cache.emphasis_index][clamped_index]
    }

    #[inline]
    fn shift_background_registers(&mut self) {
        self.background.pattern_low_shift <<= 1;
        self.background.pattern_high_shift = (self.background.pattern_high_shift << 1) | 1;
        self.background.attribute_shift <<= 2;
    }

    #[inline]
    fn increment_coarse_x(&mut self) {
        let mut vram_address_pointer_contents =
            VramAddressPointerContents::from(self.vram_address_pointer);

        if vram_address_pointer_contents.coarse.x == 31 {
            vram_address_pointer_contents.coarse.x = 0;
            vram_address_pointer_contents.nametable.x = !vram_address_pointer_contents.nametable.x;
        } else {
            vram_address_pointer_contents.coarse.x += 1;
        }

        self.vram_address_pointer = vram_address_pointer_contents.into();
    }

    #[inline]
    fn increment_secondary_oam_address(&mut self) {
        if !self.oam.secondary_overflow {
            self.oam.secondary_address = (self.oam.secondary_address + 1) & SECONDARY_OAM_MASK;

            if self.oam.secondary_address == 0 {
                self.oam.secondary_overflow = true;
            }
        }
    }

    #[inline(always)]
    fn clear_secondary_oam_phase<const PHASE: u16>(&mut self) {
        self.oam.bus_latch = 0xff;

        if PHASE.is_multiple_of(2) {
            self.store_secondary_oam(0xff);
            self.increment_secondary_oam_address();
        }
    }

    #[inline]
    fn sprite_in_range(&self, sprite_y: u8) -> bool {
        let sprite_height = if self.oam.sprite_8x16_mode { 16 } else { 8 };

        let scanline_y = self.cycle_counter.y & 0xff;
        scanline_y.wrapping_sub(u16::from(sprite_y)) < sprite_height
    }

    #[inline]
    fn advance_oam_address(&mut self, amount: u8) -> bool {
        let (oam_addr, wrapped) = self.oam.oam_addr.overflowing_add(amount);
        self.oam.oam_addr = oam_addr;

        wrapped
    }

    #[inline]
    fn store_secondary_oam(&mut self, value: u8) {
        if !self.oam.secondary_overflow {
            let address = usize::from(self.oam.secondary_address);
            self.oam.secondary_data.write_le_value(address, value);
        }
    }

    #[inline(always)]
    fn evaluate_sprites_phase<const PHASE: u16>(&mut self, x: u16) {
        if !PHASE.is_multiple_of(2) {
            self.oam.bus_latch = self.oam.data.read_le_value(usize::from(self.oam.oam_addr));
            return;
        }

        let value = self.oam.bus_latch;

        match self.oam.sprite_evaluation_state {
            SpriteEvaluationState::Searching => {
                self.store_secondary_oam(value);

                if self.sprite_in_range(value) {
                    if x == 66 {
                        self.oam.sprite_zero_in_secondary = true;
                    }

                    self.increment_secondary_oam_address();
                    let wrapped = self.advance_oam_address(1);
                    self.oam.sprite_evaluation_state = SpriteEvaluationState::Copying {
                        remaining: 3,
                        wrapped,
                    };
                } else {
                    let wrapped = self.advance_oam_address(4);
                    self.oam.oam_addr &= !0b11;

                    if wrapped {
                        self.oam.sprite_evaluation_state = SpriteEvaluationState::Finished;
                    }
                }
            }
            SpriteEvaluationState::Copying { remaining, wrapped } => {
                self.store_secondary_oam(value);
                self.increment_secondary_oam_address();
                let wrapped = wrapped || self.advance_oam_address(1);

                if remaining == 1 && !self.sprite_in_range(value) {
                    self.oam.oam_addr &= !0b11;
                }

                self.oam.sprite_evaluation_state = if remaining > 1 {
                    SpriteEvaluationState::Copying {
                        remaining: remaining - 1,
                        wrapped,
                    }
                } else if wrapped {
                    SpriteEvaluationState::Finished
                } else if self.oam.secondary_overflow {
                    SpriteEvaluationState::CheckingOverflow
                } else {
                    SpriteEvaluationState::Searching
                };
            }
            SpriteEvaluationState::CheckingOverflow => {
                self.oam.bus_latch = self
                    .oam
                    .secondary_data
                    .read_le_value(usize::from(self.oam.secondary_address));

                if self.sprite_in_range(value) {
                    self.oam.overflow = true;
                    self.advance_oam_address(1);
                    self.oam.sprite_evaluation_state =
                        SpriteEvaluationState::CopyingOverflowed { remaining: 3 };
                } else {
                    let next_sprite = (self.oam.oam_addr >> 2) + 1;
                    let next_byte = self.oam.oam_addr.wrapping_add(1) & 0b11;
                    self.oam.oam_addr = (next_sprite << 2) | next_byte;

                    if next_sprite == 64 {
                        self.oam.sprite_evaluation_state = SpriteEvaluationState::Finished;
                    }
                }
            }
            SpriteEvaluationState::CopyingOverflowed { remaining } => {
                self.oam.bus_latch = self
                    .oam
                    .secondary_data
                    .read_le_value(usize::from(self.oam.secondary_address));
                self.advance_oam_address(1);

                self.oam.sprite_evaluation_state = if remaining > 1 {
                    SpriteEvaluationState::CopyingOverflowed {
                        remaining: remaining - 1,
                    }
                } else {
                    self.oam.oam_addr &= !0b11;
                    SpriteEvaluationState::Finished
                };
            }
            SpriteEvaluationState::Finished => {
                self.oam.bus_latch = self
                    .oam
                    .secondary_data
                    .read_le_value(usize::from(self.oam.secondary_address));
                self.advance_oam_address(4);
            }
        }
    }

    #[inline]
    fn sprite_zero_check(&mut self, scanline_position_x: u16, is_background_opaque: bool) {
        if is_background_opaque
            && self.oam.sprite_units.sprite_zero_opaque()
            && scanline_position_x != 255
            && self.oam.rendering_enabled
            && (self.oam.show_leftmost_pixels || scanline_position_x >= 8)
        {
            self.oam.sprite_zero_hit = true;
        }
    }

    #[inline(always)]
    fn drive_background_phase<const PHASE: u16>(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
    ) -> Result<(), SpeculationAborted> {
        self.shift_background_registers();

        match PHASE {
            1 => {
                self.background.nametable_address_low = self.vram_address_pointer as u8;
            }
            2 => self.fetch_nametable(address_space, mode)?,
            4 => self.fetch_attribute(address_space, mode)?,
            6 => self.fetch_pattern_table_low(address_space, mode)?,
            8 => self.fetch_pattern_table_high(address_space, mode)?,
            _ => {}
        }

        Ok(())
    }

    #[inline(always)]
    fn fetch_nametable(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
    ) -> Result<(), SpeculationAborted> {
        let vram_address_pointer_contents =
            VramAddressPointerContents::from(self.vram_address_pointer);

        let nametable_index = (vram_address_pointer_contents.nametable.y as usize) * 2
            + (vram_address_pointer_contents.nametable.x as usize);

        let nametable_base = NAMETABLE_BASE_ADDRESS + (nametable_index * 0x400);

        let address = nametable_base
            + (usize::from(vram_address_pointer_contents.coarse.y) * 32)
            + usize::from(vram_address_pointer_contents.coarse.x);
        let address = (address & !0xff) | usize::from(self.background.nametable_address_low);

        self.background.fetched_nametable = read_ppu_byte(address_space, mode, address)?;
        Ok(())
    }

    #[inline(always)]
    fn fetch_attribute(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
    ) -> Result<(), SpeculationAborted> {
        let vram_address_pointer_contents =
            VramAddressPointerContents::from(self.vram_address_pointer);

        let coarse = vram_address_pointer_contents.coarse.cast::<usize>();
        let nametable_index = (vram_address_pointer_contents.nametable.y as usize) * 2
            + (vram_address_pointer_contents.nametable.x as usize);

        // Attribute table is every 4x4 tiles
        let address = ATTRIBUTE_BASE_ADDRESS
            + (nametable_index * 0x400)
            + (coarse.y / 4) * 8
            + (coarse.x / 4);

        let attribute = read_ppu_byte(address_space, mode, address)?;

        let attribute_quadrant = Point2::new(coarse.x % 4, coarse.y % 4) / 2;
        let shift = (attribute_quadrant.y * 2 + attribute_quadrant.x) * 2;

        self.background.fetched_attribute = (attribute >> shift) & 0b11;
        Ok(())
    }

    #[inline(always)]
    fn fetch_pattern_table_low(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
    ) -> Result<(), SpeculationAborted> {
        let address = self.background_pattern_address();

        self.background.fetched_pattern_table_low =
            read_ppu_byte(address_space, mode, address as usize)?;
        Ok(())
    }

    #[inline(always)]
    fn fetch_pattern_table_high(
        &mut self,
        address_space: &mut AddressSpace<'_>,
        mode: ReadMode<'_, '_>,
    ) -> Result<(), SpeculationAborted> {
        let address = self.background_pattern_address() + 8;

        let pattern_table_high = read_ppu_byte(address_space, mode, address as usize)?;

        self.background.pattern_low_shift = (self.background.pattern_low_shift & 0xff00)
            | u16::from(self.background.fetched_pattern_table_low);
        self.background.pattern_high_shift =
            (self.background.pattern_high_shift & 0xff00) | u16::from(pattern_table_high);
        self.background.attribute_shift = (self.background.attribute_shift & 0xffff_0000)
            | (u32::from(self.background.fetched_attribute) * 0x5555);

        self.increment_coarse_x();
        Ok(())
    }

    #[inline]
    fn background_pattern_address(&self) -> u16 {
        let vram_address_pointer_contents =
            VramAddressPointerContents::from(self.vram_address_pointer);

        let pattern_table_base = u16::from(self.background.pattern_table_index) * 0x1000;

        pattern_table_base
            + (u16::from(self.background.fetched_nametable) * 16)
            + u16::from(vram_address_pointer_contents.fine_y)
    }

    #[inline]
    fn read_palette_ram(&self, address: u8) -> u8 {
        self.palette_ram.read_le_value(palette_ram_index(address))
    }

    #[inline]
    fn calculate_background_color(&self, attribute: u8, color: u8) -> PpuColorIndex {
        let color_bits = color & 0b11;

        // Combine into a 4-bit palette index
        let palette_index = color_bits | (attribute << 2);

        self.read_palette_ram(BACKGROUND_PALETTE_BASE_INDEX + palette_index)
    }

    #[inline]
    fn calculate_sprite_color(&self, palette_index: u8, color: u8) -> PpuColorIndex {
        let color_bits = color & 0b11;

        self.read_palette_ram(SPRITE_PALETTE_BASE_INDEX + (palette_index * 4) + color_bits)
    }
}
