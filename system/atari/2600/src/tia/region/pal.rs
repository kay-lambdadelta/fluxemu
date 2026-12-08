use std::ops::Range;

use fluxemu_graphics::texture::Fixed;
use fluxemu_runtime::{graphics::Ratio, scheduler::Period};

use super::Region;
use crate::tia::{VISIBLE_SCANLINE_LENGTH, color::TiaColor};

#[derive(Debug)]
pub struct Pal;

impl Region for Pal {
    type FramebufferLayout = Fixed<{ VISIBLE_SCANLINE_LENGTH as usize }, 312>;

    const DISPLAYED_SCANLINES: Range<u16> = 25..299;
    const TOTAL_SCANLINES: u16 = 312;

    fn color_clock_period() -> Period {
        Period::from_num(4) / 17734475
    }

    fn pixel_aspect_ratio() -> Ratio<u32> {
        Ratio::new(1475000, 709379)
    }

    fn color_to_srgb(_color: TiaColor) -> palette::Srgb<u8> {
        todo!()
    }
}
