use fluxemu_graphics::api::GraphicsApi;
use fluxemu_runtime::{
    RuntimeHandle,
    memory::AddressSpace,
    scheduler::{Period, QuantaAllocator},
};
use nalgebra::Point2;

use crate::{
    ppu::{
        ATTRIBUTE_BASE_ADDRESS, BACKGROUND_PALETTE_BASE_INDEX, NAMETABLE_BASE_ADDRESS, Ppu,
        SPRITE_PALETTE_BASE_INDEX, TOTAL_SCANLINE_LENGTH,
        color::PpuColorIndex,
        oam::{OamSprite, SECONDARY_OAM_SIZE, SpriteEvaluationState},
        state::VramAddressPointerContents,
    },
    region::Region,
};

const SECONDARY_OAM_MASK: u8 = (SECONDARY_OAM_SIZE - 1) as u8;

impl<R: Region, G: GraphicsApi> Ppu<R, G> {
    #[inline]
    pub(super) fn task(
        &mut self,
        runtime_handle: &RuntimeHandle,
        quanta_allocator: QuantaAllocator<'_, '_>,
    ) {
        let mut ppu_address_space = runtime_handle
            .address_space(self.ppu_address_space)
            .unwrap();

        for quantum in quanta_allocator {
            let timestamp = quantum.midpoint();

            if self.state.cycle_counter.y < R::VISIBLE_SCANLINES {
                self.process_visible_scanline(&mut ppu_address_space, timestamp);
                self.advance_cycle_counter();
            } else if self.state.cycle_counter.y == R::PRERENDER_SCANLINE {
                self.process_prerender_scanline(&mut ppu_address_space, timestamp);

                if R::SKIPS_DOT_ON_ODD_FRAME
                    && self.state.cycle_counter.x == 339
                    && self.state.odd_frame
                    && self.rendering_enabled()
                {
                    self.state.cycle_counter = Point2::default();
                    self.state.skipped_dot_this_frame = true;
                } else {
                    self.advance_cycle_counter();
                }
            } else {
                self.advance_cycle_counter();
            }
        }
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
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        let x = self.state.cycle_counter.x;
        let rendering_enabled = self.rendering_enabled();

        if let 1..=256 = x {
            if x == 1 && rendering_enabled {
                self.state.oam.secondary_address = 0;
                self.state.oam.secondary_overflow = false;
                self.state.oam.sprite_zero_in_secondary = false;
                self.state.oam.sprite_evaluation_state = SpriteEvaluationState::Searching;
            }

            self.render_pixel();

            if rendering_enabled {
                self.drive_background_pipeline(ppu_address_space, timestamp);

                if x <= 64 {
                    self.clear_secondary_oam();

                    if x == 64 {
                        self.state.oam.secondary_address = 0;
                        self.state.oam.secondary_overflow = false;
                    }
                } else {
                    self.evaluate_sprites();

                    if x == 256 {
                        self.state.oam.secondary_address = 0;
                        self.state.oam.secondary_overflow = false;
                        self.increment_fine_y();
                    }
                }
            }
        } else if rendering_enabled {
            self.process_visible_hblank(ppu_address_space, timestamp);
        }
    }

    fn process_visible_hblank(
        &mut self,
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        match self.state.cycle_counter.x {
            0 => {
                self.process_oam_corruption();
                self.latch_secondary_oam();
            }
            257..=320 => {
                if self.state.cycle_counter.x == 257 {
                    self.copy_horizontal_scroll();
                }

                self.drive_sprite_pipeline(ppu_address_space, timestamp);
            }
            321..=336 => {
                self.latch_secondary_oam();
                self.drive_background_pipeline(ppu_address_space, timestamp);
            }
            337..=340 => {
                self.latch_secondary_oam();

                if self.state.cycle_counter.x == 340 {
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
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        if !self.rendering_enabled() {
            return;
        }

        match self.state.cycle_counter.x {
            0 => self.process_oam_corruption(),
            1..=64 => {
                if self.state.cycle_counter.x == 1 {
                    self.state.oam.secondary_address = 0;
                    self.state.oam.secondary_overflow = false;
                }

                self.drive_background_pipeline(ppu_address_space, timestamp);

                if self.state.cycle_counter.x.is_multiple_of(2) {
                    self.increment_secondary_oam_address();
                }

                if self.state.cycle_counter.x == 64 {
                    self.state.oam.secondary_address = 0;
                    self.state.oam.secondary_overflow = false;
                }
            }
            65..=256 => {
                self.drive_background_pipeline(ppu_address_space, timestamp);

                if self.state.cycle_counter.x == 256 {
                    self.state.oam.secondary_address = 0;
                    self.state.oam.secondary_overflow = false;
                    self.increment_fine_y();
                }
            }
            257..=320 => {
                if self.state.cycle_counter.x == 257 {
                    self.copy_horizontal_scroll();
                } else if let 280..=304 = self.state.cycle_counter.x {
                    self.copy_vertical_scroll();
                }

                self.drive_sprite_pipeline(ppu_address_space, timestamp);
            }
            321..=336 => self.drive_background_pipeline(ppu_address_space, timestamp),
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
    fn render_pixel(&mut self) {
        let scanline_position_x = self.state.cycle_counter.x - 1;

        let color_relevant_sprite = self.state.oam.sprite_units.active_pixel();
        let sprite_behind_background = color_relevant_sprite
            .map(|sprite| sprite.behind_background)
            .unwrap_or(false);
        let sprite_color_index = color_relevant_sprite
            .map(|sprite| self.calculate_sprite_color(sprite.palette_index, sprite.color_index));

        let bit_position = 15 - self.state.background.fine_x_scroll;

        let high = (self.state.background.pattern_high_shift >> bit_position) & 1;
        let low = (self.state.background.pattern_low_shift >> bit_position) & 1;

        let attribute = (self.state.background.attribute_shift
            >> (30 - self.state.background.fine_x_scroll * 2))
            & 0b11;

        let background_color_bits = (high << 1) | low;
        let is_background_visible = self.state.background.rendering_enabled
            && (self.state.background.show_leftmost_pixels || scanline_position_x >= 8);
        let is_background_opaque = is_background_visible && background_color_bits != 0;

        let background_color_index = if is_background_opaque {
            self.calculate_background_color(attribute as u8, background_color_bits as u8)
        } else {
            // Backdrop color
            self.calculate_background_color(0, 0)
        };

        let is_sprite_visible = self.state.oam.rendering_enabled
            && (self.state.oam.show_leftmost_pixels || scanline_position_x >= 8);
        let is_sprite_opaque = is_sprite_visible && sprite_color_index.is_some();

        let color_index =
            if is_sprite_opaque && (!sprite_behind_background || !is_background_opaque) {
                sprite_color_index.unwrap()
            } else {
                background_color_index
            };

        let color_index = if self.state.greyscale {
            color_index & 0b0011_0000
        } else {
            color_index
        };
        let palette = &self.palette[usize::from(self.state.emphasis_index & 0b111)];
        let clamped_index = usize::from(color_index & 0b0011_1111);

        self.staging_buffer[Point2::new(scanline_position_x, self.state.cycle_counter.y).cast()] =
            palette[clamped_index];

        self.sprite_zero_check(scanline_position_x, is_background_opaque);
        self.clock_sprite_units();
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
            self.increment_coarse_x();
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
    fn increment_coarse_x(&mut self) {
        let mut vram_address_pointer_contents =
            VramAddressPointerContents::from(self.state.vram_address_pointer);

        if vram_address_pointer_contents.coarse.x == 31 {
            vram_address_pointer_contents.coarse.x = 0;
            vram_address_pointer_contents.nametable.x = !vram_address_pointer_contents.nametable.x;
        } else {
            vram_address_pointer_contents.coarse.x += 1;
        }

        self.state.vram_address_pointer = vram_address_pointer_contents.into();
    }

    #[inline]
    fn increment_secondary_oam_address(&mut self) {
        const SECONDARY_OAM_MASK: u8 = (SECONDARY_OAM_SIZE - 1) as u8;

        if !self.state.oam.secondary_overflow {
            self.state.oam.secondary_address =
                (self.state.oam.secondary_address + 1) & SECONDARY_OAM_MASK;

            if self.state.oam.secondary_address == 0 {
                self.state.oam.secondary_overflow = true;
            }
        }
    }

    #[inline]
    fn clear_secondary_oam(&mut self) {
        self.state.oam.bus_latch = 0xff;

        if self.state.cycle_counter.x.is_multiple_of(2) {
            self.store_secondary_oam(0xff);
            self.increment_secondary_oam_address();
        }
    }

    #[inline]
    fn sprite_in_range(&self, sprite_y: u8) -> bool {
        let sprite_height = if self.state.oam.sprite_8x16_mode {
            16
        } else {
            8
        };

        let scanline_y = self.state.cycle_counter.y & 0xff;
        scanline_y.wrapping_sub(u16::from(sprite_y)) < sprite_height
    }

    #[inline]
    fn advance_oam_address(&mut self, amount: u8) -> bool {
        let (oam_addr, wrapped) = self.state.oam.oam_addr.overflowing_add(amount);
        self.state.oam.oam_addr = oam_addr;

        wrapped
    }

    #[inline]
    fn store_secondary_oam(&mut self, value: u8) {
        if !self.state.oam.secondary_overflow {
            let address = usize::from(self.state.oam.secondary_address);
            self.state.oam.secondary_data.write_le_value(address, value);
        }
    }

    fn evaluate_sprites(&mut self) {
        if !self.state.cycle_counter.x.is_multiple_of(2) {
            self.state.oam.bus_latch = self
                .state
                .oam
                .data
                .read_le_value(usize::from(self.state.oam.oam_addr));
            return;
        }

        let value = self.state.oam.bus_latch;

        match self.state.oam.sprite_evaluation_state {
            SpriteEvaluationState::Searching => {
                self.store_secondary_oam(value);

                if self.sprite_in_range(value) {
                    if self.state.cycle_counter.x == 66 {
                        self.state.oam.sprite_zero_in_secondary = true;
                    }

                    self.increment_secondary_oam_address();
                    let wrapped = self.advance_oam_address(1);
                    self.state.oam.sprite_evaluation_state = SpriteEvaluationState::Copying {
                        remaining: 3,
                        wrapped,
                    };
                } else {
                    let wrapped = self.advance_oam_address(4);
                    self.state.oam.oam_addr &= !0b11;

                    if wrapped {
                        self.state.oam.sprite_evaluation_state = SpriteEvaluationState::Finished;
                    }
                }
            }
            SpriteEvaluationState::Copying { remaining, wrapped } => {
                self.store_secondary_oam(value);
                self.increment_secondary_oam_address();
                let wrapped = wrapped || self.advance_oam_address(1);

                if remaining == 1 && !self.sprite_in_range(value) {
                    self.state.oam.oam_addr &= !0b11;
                }

                self.state.oam.sprite_evaluation_state = if remaining > 1 {
                    SpriteEvaluationState::Copying {
                        remaining: remaining - 1,
                        wrapped,
                    }
                } else if wrapped {
                    SpriteEvaluationState::Finished
                } else if self.state.oam.secondary_overflow {
                    SpriteEvaluationState::CheckingOverflow
                } else {
                    SpriteEvaluationState::Searching
                };
            }
            SpriteEvaluationState::CheckingOverflow => {
                self.state.oam.bus_latch = self
                    .state
                    .oam
                    .secondary_data
                    .read_le_value(usize::from(self.state.oam.secondary_address));

                if self.sprite_in_range(value) {
                    self.state.oam.overflow = true;
                    self.advance_oam_address(1);
                    self.state.oam.sprite_evaluation_state =
                        SpriteEvaluationState::CopyingOverflowed { remaining: 3 };
                } else {
                    let next_sprite = (self.state.oam.oam_addr >> 2) + 1;
                    let next_byte = self.state.oam.oam_addr.wrapping_add(1) & 0b11;
                    self.state.oam.oam_addr = (next_sprite << 2) | next_byte;

                    if next_sprite == 64 {
                        self.state.oam.sprite_evaluation_state = SpriteEvaluationState::Finished;
                    }
                }
            }
            SpriteEvaluationState::CopyingOverflowed { remaining } => {
                self.state.oam.bus_latch = self
                    .state
                    .oam
                    .secondary_data
                    .read_le_value(usize::from(self.state.oam.secondary_address));
                self.advance_oam_address(1);

                self.state.oam.sprite_evaluation_state = if remaining > 1 {
                    SpriteEvaluationState::CopyingOverflowed {
                        remaining: remaining - 1,
                    }
                } else {
                    self.state.oam.oam_addr &= !0b11;
                    SpriteEvaluationState::Finished
                };
            }
            SpriteEvaluationState::Finished => {
                self.state.oam.bus_latch = self
                    .state
                    .oam
                    .secondary_data
                    .read_le_value(usize::from(self.state.oam.secondary_address));
                self.advance_oam_address(4);
            }
        }
    }

    #[inline]
    fn arm_sprite_counters(&mut self) {
        self.state.oam.sprite_units.arm_counters();
    }

    #[inline]
    fn clock_sprite_units(&mut self) {
        self.state.oam.sprite_units.clock(self.rendering_enabled());
    }

    #[inline]
    fn sprite_zero_check(&mut self, scanline_position_x: u16, is_background_opaque: bool) {
        if is_background_opaque
            && self.state.oam.sprite_units.sprite_zero_opaque()
            && scanline_position_x != 255
            && self.state.oam.rendering_enabled
            && (self.state.oam.show_leftmost_pixels || scanline_position_x >= 8)
        {
            self.state.oam.sprite_zero_hit = true;
        }
    }

    #[inline]
    fn fetch_sprite_pattern(
        &self,
        sprite: &OamSprite,
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
        high: bool,
    ) -> u8 {
        let scanline_y = self.state.cycle_counter.y & 0xff;
        let address = self
            .state
            .oam
            .calculate_sprite_pattern_address(sprite, scanline_y, high);

        let pattern: u8 = ppu_address_space
            .read_le_value::<_, false>(address as usize, timestamp)
            .unwrap_or_default();

        if !self.sprite_in_range(sprite.position.y) {
            0
        } else if sprite.flip.x {
            pattern.reverse_bits()
        } else {
            pattern
        }
    }

    #[inline]
    fn drive_sprite_pipeline(
        &mut self,
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        self.state.oam.oam_addr = 0;

        let position = self.state.cycle_counter.x - 257;
        let sprite_index = usize::from(position / 8);
        let phase = usize::from(position % 8);

        let byte: u8 = self
            .state
            .oam
            .secondary_data
            .read_le_value(usize::from(self.state.oam.secondary_address));
        self.state.oam.bus_latch = byte;

        match phase {
            0..=3 => {
                self.state.oam.sprite_fetch_latch[phase] = byte;

                if phase < 3 {
                    self.increment_secondary_oam_address();
                }
            }
            5 => {
                let sprite = OamSprite::from_bytes(self.state.oam.sprite_fetch_latch);

                self.state.oam.fetched_pattern_table_low =
                    self.fetch_sprite_pattern(&sprite, ppu_address_space, timestamp, false);
            }
            7 => {
                let sprite = OamSprite::from_bytes(self.state.oam.sprite_fetch_latch);
                let pattern_high =
                    self.fetch_sprite_pattern(&sprite, ppu_address_space, timestamp, true);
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
    }

    #[inline]
    fn drive_background_pipeline(
        &mut self,
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        self.state.background.pattern_low_shift <<= 1;
        self.state.background.pattern_high_shift =
            (self.state.background.pattern_high_shift << 1) | 1;
        self.state.background.attribute_shift <<= 2;

        match self.state.cycle_counter.x % 8 {
            1 => {
                self.state.background.nametable_address_low = self.state.vram_address_pointer as u8;
            }
            2 => self.fetch_nametable(ppu_address_space, timestamp),
            4 => self.fetch_attribute(ppu_address_space, timestamp),
            6 => self.fetch_pattern_table_low(ppu_address_space, timestamp),
            0 => self.fetch_pattern_table_high(ppu_address_space, timestamp),
            _ => {}
        }
    }

    #[inline(never)]
    fn fetch_nametable(&mut self, ppu_address_space: &mut AddressSpace<'_>, timestamp: Period) {
        let vram_address_pointer_contents =
            VramAddressPointerContents::from(self.state.vram_address_pointer);

        let nametable_index = (vram_address_pointer_contents.nametable.y as usize) * 2
            + (vram_address_pointer_contents.nametable.x as usize);

        let nametable_base = NAMETABLE_BASE_ADDRESS + (nametable_index * 0x400);

        let address = nametable_base
            + (usize::from(vram_address_pointer_contents.coarse.y) * 32)
            + usize::from(vram_address_pointer_contents.coarse.x);
        let address = (address & !0xff) | usize::from(self.state.background.nametable_address_low);

        self.state.background.fetched_nametable = ppu_address_space
            .read_le_value::<_, false>(address, timestamp)
            .unwrap_or_default();
    }

    #[inline(never)]
    fn fetch_attribute(&mut self, ppu_address_space: &mut AddressSpace<'_>, timestamp: Period) {
        let vram_address_pointer_contents =
            VramAddressPointerContents::from(self.state.vram_address_pointer);

        let coarse = vram_address_pointer_contents.coarse.cast::<usize>();
        let nametable_index = (vram_address_pointer_contents.nametable.y as usize) * 2
            + (vram_address_pointer_contents.nametable.x as usize);

        // Attribute table is every 4x4 tiles
        let address = ATTRIBUTE_BASE_ADDRESS
            + (nametable_index * 0x400)
            + (coarse.y / 4) * 8
            + (coarse.x / 4);

        let attribute: u8 = ppu_address_space
            .read_le_value::<_, false>(address, timestamp)
            .unwrap_or_default();

        let attribute_quadrant = Point2::new(coarse.x % 4, coarse.y % 4) / 2;
        let shift = (attribute_quadrant.y * 2 + attribute_quadrant.x) * 2;

        self.state.background.fetched_attribute = (attribute >> shift) & 0b11;
    }

    #[inline(never)]
    fn fetch_pattern_table_low(
        &mut self,
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        let address = self.background_pattern_address();

        self.state.background.fetched_pattern_table_low = ppu_address_space
            .read_le_value::<_, false>(address as usize, timestamp)
            .unwrap_or_default();
    }

    #[inline(never)]
    fn fetch_pattern_table_high(
        &mut self,
        ppu_address_space: &mut AddressSpace<'_>,
        timestamp: Period,
    ) {
        let address = self.background_pattern_address() + 8;

        let pattern_table_high: u8 = ppu_address_space
            .read_le_value::<_, false>(address as usize, timestamp)
            .unwrap_or_default();

        self.state.background.pattern_low_shift = (self.state.background.pattern_low_shift
            & 0xff00)
            | u16::from(self.state.background.fetched_pattern_table_low);
        self.state.background.pattern_high_shift =
            (self.state.background.pattern_high_shift & 0xff00) | u16::from(pattern_table_high);
        self.state.background.attribute_shift = (self.state.background.attribute_shift
            & 0xffff_0000)
            | (u32::from(self.state.background.fetched_attribute) * 0x5555);

        self.increment_coarse_x();
    }

    #[inline]
    fn background_pattern_address(&self) -> u16 {
        let vram_address_pointer_contents =
            VramAddressPointerContents::from(self.state.vram_address_pointer);

        let pattern_table_base = u16::from(self.state.background.pattern_table_index) * 0x1000;

        pattern_table_base
            + (u16::from(self.state.background.fetched_nametable) * 16)
            + u16::from(vram_address_pointer_contents.fine_y)
    }

    #[inline]
    pub fn calculate_background_color(&self, attribute: u8, color: u8) -> PpuColorIndex {
        let color_bits = color & 0b11;

        // Combine into a 4-bit palette index
        let palette_index = color_bits | (attribute << 2);

        self.read_palette_ram(BACKGROUND_PALETTE_BASE_INDEX + palette_index)
    }

    #[inline]
    pub fn calculate_sprite_color(&self, palette_index: u8, color: u8) -> PpuColorIndex {
        let color_bits = color & 0b11;

        self.read_palette_ram(SPRITE_PALETTE_BASE_INDEX + (palette_index * 4) + color_bits)
    }
}
