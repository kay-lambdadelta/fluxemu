use core::{f32::consts::TAU, ops::Range};

use fluxemu_definition_mos6502::Phi2DutyCycle;
use fluxemu_math::color::YIQ_TO_RGB_NTSC_1953;
use fluxemu_runtime::{graphics::Ratio, scheduler::Period};
use nalgebra::{Rotation, SMatrix};
use palette::Srgb;

use super::Region;
use crate::ppu::composite::{CompositeParams, build_palette};

#[derive(Debug)]
pub struct Ntsc;

impl Region for Ntsc {
    const APU_FRAME_COUNTER_4_STEP_PERIOD: u16 = 29830;
    const APU_FRAME_COUNTER_5_STEP_PERIOD: u16 = 37282;
    const BYPASS_READ_BUFFER_FOR_PPUDATA_PALETTE_READS: bool = true;
    const CPU_CLOCK_DIVISOR: u8 = 12;
    const DISPLAYED_SCANLINES: Range<u16> = 8..232;
    /// NTSC does not do automatic DRAM refreshing like PAL does
    const HAS_OAM_ROW_CORRUPTION: bool = true;
    const M2_DUTY_CYCLE: Phi2DutyCycle = Phi2DutyCycle::new(15, 24);
    const PPU_CLOCK_DIVISOR: u8 = 4;
    const SKIPS_DOT_ON_ODD_FRAME: bool = true;
    const VBLANK_LENGTH: u16 = 20;
    const VISIBLE_SCANLINES: u16 = 240;

    #[inline]
    fn master_period() -> Period {
        // 236.25 MHz / 11
        Period::from_num(11) / 236250000
    }

    #[inline]
    fn pixel_aspect_ratio() -> Ratio<u32> {
        Ratio::new(8, 7)
    }

    #[inline]
    fn generate_palette() -> [[Srgb<u8>; 64]; 8] {
        // If something looks wrong, please consult and check against https://www.nesdev.org/wiki/NTSC_video
        //
        // Especially if you have a better understanding of math or televisions than I do.

        build_palette(CompositeParams {
            black_voltage: 0.312,
            luma_voltage_grey: [0.228, 0.312, 0.552, 0.880],
            luma_voltage_chroma: [0.422, 0.576, 0.826, 0.990],
            chroma_amplitude: [0.194, 0.264, 0.274, 0.110],
            hue0_phase: Rotation::<_, 2>::new(0.0),
            hue_step: Rotation::<_, 2>::new(TAU / 12.0),
            burst_phase: Rotation::<_, 2>::new((180.0f32).to_radians()),
            // Flip it so it works with the same math that works with pal
            chroma_to_rgb: SMatrix::from_fn(|row, col| YIQ_TO_RGB_NTSC_1953[(row, 1 - col)]),
            emphasis_hues: [0xc, 0x4, 0x8],
        })
    }
}
