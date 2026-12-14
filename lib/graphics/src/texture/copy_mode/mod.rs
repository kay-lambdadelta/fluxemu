use sealed::sealed;

use crate::texture::{Layout, RefTexture, StorageMut, Texture};

mod bilinear;
mod lanczos;
mod nearest;
mod separable;

pub use bilinear::Bilinear;
pub use lanczos::Lanczos;
pub use nearest::Nearest;

/// Pixel resampling mode used by [`Texture::copy_from`], [`Texture::map_from`], and [`Texture::resized`]
#[sealed]
pub trait CopyMode<SourcePixel, DestinationPixel> {
    fn map_copy<S: StorageMut<Pixel = DestinationPixel>, L: Layout>(
        destination: &mut Texture<S, L>,
        source: RefTexture<'_, SourcePixel>,
        map: impl Fn(SourcePixel) -> DestinationPixel + Sync,
    );
}
