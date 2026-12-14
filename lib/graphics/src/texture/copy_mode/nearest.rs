use nalgebra::{Point2, Vector2};
use sealed::sealed;

use crate::texture::{Layout, RefTexture, StorageMut, Texture};

/// Nearest-neighbor sampling
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Nearest;

#[sealed]
impl<SourcePixel: Clone, DestinationPixel> super::CopyMode<SourcePixel, DestinationPixel>
    for Nearest
{
    #[inline]
    fn map_copy<S: StorageMut<Pixel = DestinationPixel>, L: Layout>(
        destination: &mut Texture<S, L>,
        source: RefTexture<'_, SourcePixel>,
        map: impl Fn(SourcePixel) -> DestinationPixel + Sync,
    ) {
        let ratio = Vector2::new(
            source.width() as f32 / destination.width() as f32,
            source.height() as f32 / destination.height() as f32,
        );

        for destination_y in 0..destination.height() {
            for destination_x in 0..destination.width() {
                let source_position = Point2::new(
                    ((destination_x as f32 + 0.5) * ratio.x) as usize,
                    ((destination_y as f32 + 0.5) * ratio.y) as usize,
                );

                destination[Point2::new(destination_x, destination_y)] =
                    map(source[source_position].clone());
            }
        }
    }
}
