use std::{fmt::Debug, ops::Range};

use fluxemu_graphics::texture::Layout;
use fluxemu_runtime::{graphics::Ratio, scheduler::Period};
use palette::Srgb;

use super::color::TiaColor;

pub mod ntsc;
pub mod pal;
pub mod secam;

pub trait Region: Send + Sync + Debug + 'static {
    type FramebufferLayout: Layout + Default + Debug + Send + Sync;

    const TOTAL_SCANLINES: u16;
    const DISPLAYED_SCANLINES: Range<u16>;

    fn color_clock_period() -> Period;

    fn pixel_aspect_ratio() -> Ratio<u32>;

    fn color_to_srgb(color: TiaColor) -> Srgb<u8>;
}
