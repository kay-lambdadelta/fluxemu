use sealed::sealed;

use super::separable::{SeparableKernel, resample_separable};
use crate::{
    Pixel,
    texture::{Layout, RefTexture, StorageMut, Texture},
};

/// Bilinear resampling filter
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bilinear;

impl SeparableKernel for Bilinear {
    const SUPPORT: f32 = 1.0;

    #[inline]
    fn sample(distance: f32) -> f32 {
        (1.0 - distance.abs()).max(0.0)
    }
}

#[sealed]
impl<SourcePixel: Clone + Send + Sync, DestinationPixel: Pixel>
    super::CopyMode<SourcePixel, DestinationPixel> for Bilinear
{
    fn map_copy<S: StorageMut<Pixel = DestinationPixel>, L: Layout>(
        destination: &mut Texture<S, L>,
        source: RefTexture<'_, SourcePixel>,
        map: impl Fn(SourcePixel) -> DestinationPixel + Sync,
    ) {
        resample_separable::<Self, _, _, _, _>(destination, source, map);
    }
}
