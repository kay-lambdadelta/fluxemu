use core::ops::Range;

use fluxemu_math::rectangle::Rectangle;
use nalgebra::{Point2, Vector2};
use sealed::sealed;
use serde::{Deserialize, Serialize};

#[sealed]
pub trait Layout: Copy {
    fn view(&self) -> Rectangle<usize>;
    fn storage_size(&self) -> Vector2<usize>;
    fn from_subview(view: Rectangle<usize>, storage_size: Vector2<usize>) -> (Self, Range<usize>);

    #[inline]
    fn width(&self) -> usize {
        self.view().width()
    }

    #[inline]
    fn height(&self) -> usize {
        self.view().height()
    }

    #[inline]
    fn linear_index(&self, point: Point2<usize>) -> usize {
        let view = self.view();

        (view.min.y + point.y) * self.storage_size().x + (view.min.x + point.x)
    }

    #[inline]
    fn validate(&self, storage_len: usize) -> Result<(), &'static str> {
        let storage_size = self.storage_size();
        let view = self.view();

        let expected_len = storage_size
            .x
            .checked_mul(storage_size.y)
            .ok_or("texture storage_size overflows usize")?;

        if storage_len != expected_len {
            return Err("texture storage length does not match storage_size");
        }

        if !view.is_valid() || view.max.x > storage_size.x || view.max.y > storage_size.y {
            return Err("texture view is out of bounds for storage_size");
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dynamic {
    // Subview within the storage's absolute coordinates this texture represents
    pub(super) view: Rectangle<usize>,
    // The size of texture the storage represents
    pub(super) storage_size: Vector2<usize>,
}

impl Dynamic {
    #[inline]
    pub fn full(width: usize, height: usize) -> Self {
        Self {
            storage_size: Vector2::new(width, height),
            view: Rectangle::from_size(Vector2::new(width, height)),
        }
    }
}

#[sealed]
impl Layout for Dynamic {
    #[inline]
    fn view(&self) -> Rectangle<usize> {
        self.view
    }

    #[inline]
    fn storage_size(&self) -> Vector2<usize> {
        self.storage_size
    }

    #[inline]
    fn from_subview(view: Rectangle<usize>, storage_size: Vector2<usize>) -> (Self, Range<usize>) {
        let len = storage_size.x * storage_size.y;

        (Self { view, storage_size }, 0..len)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fixed<const WIDTH: usize, const HEIGHT: usize>;

#[sealed]
impl<const WIDTH: usize, const HEIGHT: usize> Layout for Fixed<WIDTH, HEIGHT> {
    #[inline]
    fn view(&self) -> Rectangle<usize> {
        Rectangle::from_size(Vector2::new(WIDTH, HEIGHT))
    }

    #[inline]
    fn storage_size(&self) -> Vector2<usize> {
        Vector2::new(WIDTH, HEIGHT)
    }

    #[inline]
    fn from_subview(view: Rectangle<usize>, storage_size: Vector2<usize>) -> (Self, Range<usize>) {
        assert_eq!(
            view.width(),
            WIDTH,
            "fixed view width ({WIDTH}) must match requested width ({})",
            view.width()
        );
        assert_eq!(
            view.height(),
            HEIGHT,
            "fixed view height ({HEIGHT}) must match requested height ({})",
            view.height()
        );
        assert!(
            HEIGHT <= 1 || (view.min.x == 0 && WIDTH == storage_size.x),
            "fixed subview must be contiguous in parent storage"
        );

        let offset = view.min.y * storage_size.x + view.min.x;
        (Self, offset..offset + WIDTH * HEIGHT)
    }

    #[inline]
    fn width(&self) -> usize {
        WIDTH
    }

    #[inline]
    fn height(&self) -> usize {
        HEIGHT
    }

    #[inline]
    fn linear_index(&self, point: Point2<usize>) -> usize {
        point.y * WIDTH + point.x
    }
}
