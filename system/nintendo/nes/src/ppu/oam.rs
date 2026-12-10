use fluxemu_runtime::memory::PrivateRam;
use nalgebra::{Point2, Vector2};
use serde::{Deserialize, Serialize};

pub const SECONDARY_OAM_SIZE: usize = 32;

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy)]
pub struct OamSprite {
    pub position: Point2<u8>,
    pub tile_index: u8,
    pub palette_index: u8,
    pub behind_background: bool,
    pub flip: Vector2<bool>,
}

impl OamSprite {
    pub fn from_bytes(bytes: [u8; 4]) -> Self {
        let position = Point2::new(bytes[3], bytes[0]);

        let tile_index = bytes[1];
        let attributes = bytes[2];

        let palette_index = attributes & 0b0000_0011;
        let priority = attributes & 0b0010_0000 != 0;

        let flip = Vector2::new(attributes & 0b0100_0000 != 0, attributes & 0b1000_0000 != 0);

        OamSprite {
            position,
            tile_index,
            palette_index,
            behind_background: priority,
            flip,
        }
    }

    #[allow(unused)]
    pub fn to_bytes(self) -> [u8; 4] {
        let mut bytes = [0; 4];
        bytes[0] = self.position.y;
        bytes[1] = self.tile_index;
        bytes[3] = self.position.x;
        bytes[2] = (self.palette_index & 0b0000_0011)
            | (self.behind_background as u8) << 5
            | (self.flip.x as u8) << 6
            | (self.flip.y as u8) << 7;
        bytes
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SpritePixel {
    pub palette_index: u8,
    pub color_index: u8,
    pub behind_background: bool,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy)]
pub struct SpriteUnits {
    pub x_counters: [u8; 8],
    pub active_mask: [u8; 8],
    pub pattern_low: [u8; 8],
    pub pattern_high: [u8; 8],
    pub palette_index: [u8; 8],
    pub behind_background: [bool; 8],
    pub sprite_zero: bool,
}

impl SpriteUnits {
    #[inline]
    pub fn arm_counters(&mut self) {
        for index in 0..8 {
            self.active_mask[index] = if self.x_counters[index] == 0 { 0xff } else { 0 };
        }
    }

    #[inline]
    pub fn clock(&mut self, rendering_enabled: bool) {
        if rendering_enabled {
            for index in 0..8 {
                let active_mask = self.active_mask[index];

                self.pattern_low[index] =
                    self.pattern_low[index].wrapping_add(self.pattern_low[index] & active_mask);
                self.pattern_high[index] =
                    self.pattern_high[index].wrapping_add(self.pattern_high[index] & active_mask);
            }
        }

        for index in 0..8 {
            let became_zero = if self.x_counters[index] == 1 { 0xff } else { 0 };

            self.x_counters[index] = self.x_counters[index].saturating_sub(1);
            self.active_mask[index] |= became_zero;
        }
    }

    /// Advance the sprite X counters by a full 256-pixel scanline with rendering disabled
    #[inline]
    pub fn drain_counters(&mut self) {
        for index in 0..8 {
            if self.x_counters[index] != 0 {
                self.x_counters[index] = 0;
                self.active_mask[index] = 0xff;
            }
        }
    }

    #[inline]
    pub fn load(
        &mut self,
        index: usize,
        sprite: &OamSprite,
        pattern_low: u8,
        pattern_high: u8,
        is_sprite_zero: bool,
    ) {
        self.x_counters[index] = sprite.position.x;
        self.pattern_low[index] = pattern_low;
        self.pattern_high[index] = pattern_high;
        self.palette_index[index] = sprite.palette_index;
        self.behind_background[index] = sprite.behind_background;

        if index == 0 {
            self.sprite_zero = is_sprite_zero;
        }
    }

    #[inline]
    pub fn sprite_zero_opaque(&self) -> bool {
        self.sprite_zero
            && (self.active_mask[0] & (self.pattern_low[0] | self.pattern_high[0]) & 0x80) != 0
    }

    /// Returns whether any of the 8 loaded sprites have non-zero pattern bits remaining
    #[inline]
    pub fn has_opaque_pixels(&self) -> bool {
        (u64::from_le_bytes(self.pattern_low) | u64::from_le_bytes(self.pattern_high)) != 0
    }

    #[inline]
    pub fn active_pixel(&self) -> Option<SpritePixel> {
        let opaque_mask = u64::from_le_bytes(self.active_mask)
            & (u64::from_le_bytes(self.pattern_low) | u64::from_le_bytes(self.pattern_high))
            & 0x8080_8080_8080_8080;

        if opaque_mask == 0 {
            return None;
        }

        let index = (opaque_mask.trailing_zeros() >> 3) as usize;
        let low = self.pattern_low[index] >> 7;
        let high = self.pattern_high[index] >> 7;

        Some(SpritePixel {
            palette_index: self.palette_index[index],
            color_index: (high << 1) | low,
            behind_background: self.behind_background[index],
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum SpriteEvaluationState {
    Searching,
    Copying { remaining: u8, wrapped: bool },
    CheckingOverflow,
    CopyingOverflowed { remaining: u8 },
    Finished,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct OamState {
    /// Sprite data buffer 4 byte sprites and 64 of them
    pub data: PrivateRam<256>,
    /// Secondary data buffer that is filled with sprite evaluation
    pub secondary_data: PrivateRam<SECONDARY_OAM_SIZE>,
    pub secondary_address: u8,
    pub secondary_overflow: bool,
    pub sprite_fetch_latch: [u8; 4],
    pub bus_latch: u8,
    pub sprite_zero_in_secondary: bool,
    /// Active sprite shift registers and X counters for the current scanline
    pub sprite_units: SpriteUnits,
    pub oam_addr: u8,
    pub sprite_evaluation_state: SpriteEvaluationState,
    pub show_leftmost_pixels: bool,
    pub sprite_8x8_pattern_table_index: u8,
    pub rendering_enabled: bool,
    pub fetched_pattern_table_low: u8,
    pub sprite_zero_hit: bool,
    pub sprite_8x16_mode: bool,
    pub overflow: bool,
    pub pending_oam_corruption_row: Option<u8>,
}

impl OamState {
    #[inline]
    pub fn write(&mut self, address: u8, value: u8) {
        let value = if address & 0b11 == 2 {
            value & 0b1110_0011
        } else {
            value
        };

        self.data.write_le_value(usize::from(address), value);
    }

    #[inline]
    pub fn calculate_sprite_pattern_address(
        &self,
        sprite: &OamSprite,
        scanline_y: u16,
        high_byte: bool,
    ) -> u16 {
        let byte_offset = if high_byte { 8 } else { 0 };

        if self.sprite_8x16_mode {
            let mut row = scanline_y.saturating_sub(u16::from(sprite.position.y)) % 16;
            if sprite.flip.y {
                row = 15 - row;
            }

            let pattern_table_base = u16::from(sprite.tile_index & 0b0000_0001) * 0x1000;
            let base_tile = u16::from(sprite.tile_index & 0b1111_1110);

            let (tile_offset, row_within_tile) = if row < 8 { (0, row) } else { (1, row - 8) };

            pattern_table_base + (base_tile + tile_offset) * 16 + row_within_tile + byte_offset
        } else {
            let mut row = scanline_y.saturating_sub(u16::from(sprite.position.y)) % 8;
            if sprite.flip.y {
                row = 7 - row;
            }

            u16::from(self.sprite_8x8_pattern_table_index) * 0x1000
                + u16::from(sprite.tile_index) * 16
                + row
                + byte_offset
        }
    }
}
