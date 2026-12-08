use core::{fmt::Debug, ops::Range};

use fluxemu_definition_mos6502::Phi2DutyCycle;
use fluxemu_runtime::{graphics::Ratio, scheduler::Period};
use palette::Srgb;

use crate::ppu::DUMMY_SCANLINE_COUNT;

pub mod dendy;
pub mod ntsc;
pub mod pal;

pub trait Region: Send + Sync + Debug + 'static {
    const VISIBLE_SCANLINES: u16;
    const VBLANK_LENGTH: u16;
    const TOTAL_SCANLINES: u16 =
        Self::VISIBLE_SCANLINES + Self::VBLANK_LENGTH + DUMMY_SCANLINE_COUNT;
    const BYPASS_READ_BUFFER_FOR_PPUDATA_PALETTE_READS: bool;
    const PRERENDER_SCANLINE: u16 = Self::TOTAL_SCANLINES - 1;
    const SKIPS_DOT_ON_ODD_FRAME: bool;
    const HAS_OAM_ROW_CORRUPTION: bool;
    const PPU_CLOCK_DIVISOR: u8;
    const CPU_CLOCK_DIVISOR: u8;
    const M2_DUTY_CYCLE: Phi2DutyCycle;
    const APU_FRAME_COUNTER_4_STEP_PERIOD: u16;
    const APU_FRAME_COUNTER_5_STEP_PERIOD: u16;
    const DISPLAYED_SCANLINES: Range<u16>;

    fn master_period() -> Period;

    fn processor_period() -> Period {
        Self::master_period() * u128::from(Self::CPU_CLOCK_DIVISOR)
    }

    fn ppu_period() -> Period {
        Self::master_period() * u128::from(Self::PPU_CLOCK_DIVISOR)
    }

    fn pixel_aspect_ratio() -> Ratio<u32>;
    fn generate_palette() -> [[Srgb<u8>; 64]; 8];
}
