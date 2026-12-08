use core::{f32::consts::TAU, ops::Range};

use fluxemu_definition_mos6502::Phi2DutyCycle;
use fluxemu_math::color::YUV_TO_RGB_SDTV_WITH_BT470;
use fluxemu_runtime::{graphics::Ratio, scheduler::Period};
use nalgebra::Rotation;
use palette::Srgb;

use super::Region;
use crate::ppu::composite::{CompositeParams, build_palette};

#[derive(Debug)]
pub struct Pal;

impl Region for Pal {
    const APU_FRAME_COUNTER_4_STEP_PERIOD: u16 = 33254;
    const APU_FRAME_COUNTER_5_STEP_PERIOD: u16 = 41566;
    const BYPASS_READ_BUFFER_FOR_PPUDATA_PALETTE_READS: bool = true;
    const CPU_CLOCK_DIVISOR: u8 = 16;
    const DISPLAYED_SCANLINES: Range<u16> = 0..240;
    const HAS_OAM_ROW_CORRUPTION: bool = false;
    const M2_DUTY_CYCLE: Phi2DutyCycle = Phi2DutyCycle::new(19, 32);
    const PPU_CLOCK_DIVISOR: u8 = 5;
    const SKIPS_DOT_ON_ODD_FRAME: bool = false;
    const VBLANK_LENGTH: u16 = 70;
    const VISIBLE_SCANLINES: u16 = 240;

    fn master_period() -> Period {
        // ~53.203425 MHZ / 2
        Period::from_num(2) / 53203425
    }

    fn pixel_aspect_ratio() -> Ratio<u32> {
        Ratio::new(2950000, 2128137)
    }

    fn generate_palette() -> [[Srgb<u8>; 64]; 8] {
        build_palette(CompositeParams {
            black_voltage: 0.220,
            luma_voltage_grey: [0.160, 0.220, 0.480, 0.870],
            luma_voltage_chroma: [0.350, 0.530, 0.840, 1.035],
            chroma_amplitude: [0.190, 0.310, 0.360, 0.165],
            hue0_phase: Rotation::<_, 2>::new((-15.0f32).to_radians()),
            hue_step: Rotation::<_, 2>::new(TAU / 12.0),
            burst_phase: Rotation::<_, 2>::new((135.0f32).to_radians()),
            chroma_to_rgb: YUV_TO_RGB_SDTV_WITH_BT470,
            emphasis_hues: [0x4, 0xc, 0x8],
        })
    }
}
