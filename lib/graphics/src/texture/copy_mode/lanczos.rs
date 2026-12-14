use core::f32::consts::PI;

use sealed::sealed;

use super::separable::{SeparableKernel, resample_separable};
use crate::{
    Pixel,
    texture::{Layout, RefTexture, StorageMut, Texture},
};

/// Lanczos resampling filter with `LOBES` lobes
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Lanczos<const LOBES: u8>;

impl<const LOBES: u8> SeparableKernel for Lanczos<LOBES> {
    const SUPPORT: f32 = {
        assert!(
            LOBES > 0,
            "Lanczos lobe parameter must be greater than zero"
        );
        LOBES as f32
    };

    #[inline]
    fn sample(distance: f32) -> f32 {
        let distance = distance.abs();
        let lobes = f32::from(LOBES);

        if distance < f32::EPSILON {
            1.0
        } else if distance < lobes {
            sinc(distance) * sinc(distance / lobes)
        } else {
            0.0
        }
    }
}

#[sealed]
impl<const LOBES: u8, SourcePixel: Clone + Send + Sync, DestinationPixel: Pixel>
    super::CopyMode<SourcePixel, DestinationPixel> for Lanczos<LOBES>
{
    fn map_copy<S: StorageMut<Pixel = DestinationPixel>, L: Layout>(
        destination: &mut Texture<S, L>,
        source: RefTexture<'_, SourcePixel>,
        map: impl Fn(SourcePixel) -> DestinationPixel + Sync,
    ) {
        resample_separable::<Self, _, _, _, _>(destination, source, map);
    }
}

#[inline]
fn sinc(value: f32) -> f32 {
    let scaled = PI * value;
    scaled.sin() / scaled
}
