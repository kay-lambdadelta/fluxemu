use core::ops::Range;

use fluxemu_definition_mos6502::Phi2DutyCycle;
use fluxemu_runtime::{graphics::Ratio, scheduler::Period};
use palette::Srgb;

use super::Region;

#[derive(Debug)]
pub struct Dendy;

impl Region for Dendy {
    const APU_FRAME_COUNTER_4_STEP_PERIOD: u16 = 29830;
    const APU_FRAME_COUNTER_5_STEP_PERIOD: u16 = 37282;
    const BYPASS_READ_BUFFER_FOR_PPUDATA_PALETTE_READS: bool = true;
    const CPU_CLOCK_DIVISOR: u8 = todo!();
    const DISPLAYED_SCANLINES: Range<u16> = todo!();
    const HAS_OAM_ROW_CORRUPTION: bool = false;
    const M2_DUTY_CYCLE: Phi2DutyCycle = todo!();
    const PPU_CLOCK_DIVISOR: u8 = todo!();
    const SKIPS_DOT_ON_ODD_FRAME: bool = true;
    const VBLANK_LENGTH: u16 = 0;
    const VISIBLE_SCANLINES: u16 = 0;

    fn master_period() -> Period {
        todo!()
    }

    fn pixel_aspect_ratio() -> Ratio<u32> {
        todo!()
    }

    fn generate_palette() -> [[Srgb<u8>; 64]; 8] {
        todo!()
    }
}
