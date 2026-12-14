use alloc::{borrow::Cow, boxed::Box, vec, vec::Vec};
use core::{
    convert::identity,
    ops::{Bound, Deref, DerefMut, Index, IndexMut, RangeBounds, RangeInclusive},
};

use bytemuck::{AnyBitPattern, NoUninit};
use fluxemu_math::{range::ContiguousRange, rectangle::Rectangle};
use nalgebra::{Point2, Vector2};
use rayon::{
    iter::{IndexedParallelIterator, ParallelIterator},
    slice::{ParallelSlice, ParallelSliceMut},
};
use serde::{Deserialize, Serialize};

pub mod layout;

pub use layout::{Dynamic, Fixed, Layout};

pub type OwnedTexture<T, LAYOUT = Dynamic> = Texture<Box<[T]>, LAYOUT>;
pub type RefTexture<'a, T, LAYOUT = Dynamic> = Texture<&'a [T], LAYOUT>;
pub type RefMutTexture<'a, T, LAYOUT = Dynamic> = Texture<&'a mut [T], LAYOUT>;
pub type CowTexture<'a, T, LAYOUT = Dynamic> = Texture<Cow<'a, [T]>, LAYOUT>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "RawTexture<STORAGE, LAYOUT>",
    bound(
        serialize = "STORAGE: Serialize, LAYOUT: Serialize",
        deserialize = "STORAGE: Deserialize<'de>, LAYOUT: Deserialize<'de>"
    )
)]
pub struct Texture<STORAGE: Storage, LAYOUT: Layout = Dynamic> {
    layout: LAYOUT,
    // The storage backing this texture
    storage: STORAGE,
}

#[derive(Deserialize)]
#[serde(rename = "Texture")]
struct RawTexture<STORAGE, LAYOUT> {
    layout: LAYOUT,
    storage: STORAGE,
}

impl<STORAGE: Storage, LAYOUT: Layout> TryFrom<RawTexture<STORAGE, LAYOUT>>
    for Texture<STORAGE, LAYOUT>
{
    type Error = &'static str;

    fn try_from(raw: RawTexture<STORAGE, LAYOUT>) -> Result<Self, Self::Error> {
        raw.layout.validate(raw.storage.len())?;

        Ok(Self {
            layout: raw.layout,
            storage: raw.storage,
        })
    }
}

impl<STORAGE: Storage> Texture<STORAGE, Dynamic> {
    /// Create a new [`Texture`] with the given dimensions and the default pixel value
    #[inline]
    pub fn new(width: usize, height: usize) -> Self
    where
        STORAGE: FromIterator<STORAGE::Pixel>,
        STORAGE::Pixel: Default,
    {
        Self::new_with_layout(Dynamic::full(width, height))
    }

    /// Create a new [`Texture`] with the given dimensions and a given pixel value
    #[inline]
    pub fn from_value(width: usize, height: usize, data: STORAGE::Pixel) -> Self
    where
        STORAGE: FromIterator<STORAGE::Pixel>,
        STORAGE::Pixel: Clone,
    {
        Self::from_value_with_layout(Dynamic::full(width, height), data)
    }

    /// Create a new [`Texture`] with the given dimensions and contents produced by the function
    #[inline]
    pub fn from_fn(
        width: usize,
        height: usize,
        producer: impl FnMut(Point2<usize>) -> STORAGE::Pixel,
    ) -> Self
    where
        STORAGE: FromIterator<STORAGE::Pixel>,
    {
        Self::from_fn_with_layout(Dynamic::full(width, height), producer)
    }

    /// Create a new [`Texture`] by wrapping existing storage
    #[inline]
    pub fn from_storage(width: usize, height: usize, storage: STORAGE) -> Self {
        Self::from_storage_with_layout(Dynamic::full(width, height), storage)
    }

    /// Produce a same sized or smaller view taking this texture's storage
    #[inline]
    pub fn view_owned(self, x: impl RangeBounds<usize>, y: impl RangeBounds<usize>) -> Self {
        let (x0, x1) = resolve_range(x, self.width());
        let (y0, y1) = resolve_range(y, self.height());

        let view = self.layout.view();
        let start = Point2::new(view.min.x + x0, view.min.y + y0);
        let end = Point2::new(view.min.x + x1, view.min.y + y1);

        Texture {
            storage: self.storage,
            layout: Dynamic {
                view: Rectangle::from_min_and_max(start, end),
                storage_size: self.layout.storage_size(),
            },
        }
    }
}

impl<STORAGE: Storage, LAYOUT: Layout> Texture<STORAGE, LAYOUT> {
    /// Create a new [`Texture`] with the given layout and the default pixel value
    #[inline]
    pub fn new_with_layout(layout: LAYOUT) -> Self
    where
        STORAGE: FromIterator<STORAGE::Pixel>,
        STORAGE::Pixel: Default,
    {
        Self::from_fn_with_layout(layout, |_| <STORAGE as Storage>::Pixel::default())
    }

    /// Create a new [`Texture`] with the given layout and a given pixel value
    #[inline]
    pub fn from_value_with_layout(layout: LAYOUT, data: STORAGE::Pixel) -> Self
    where
        STORAGE: FromIterator<STORAGE::Pixel>,
        STORAGE::Pixel: Clone,
    {
        Self::from_fn_with_layout(layout, |_| data.clone())
    }

    /// Create a new [`Texture`] with the given layout and contents produced by the function
    #[inline]
    pub fn from_fn_with_layout(
        layout: LAYOUT,
        mut producer: impl FnMut(Point2<usize>) -> STORAGE::Pixel,
    ) -> Self
    where
        STORAGE: FromIterator<STORAGE::Pixel>,
    {
        let storage_size = layout.storage_size();
        let len = storage_size
            .x
            .checked_mul(storage_size.y)
            .expect("Texture dimensions overflow");

        let storage = (0..len)
            .map(|i| producer(Point2::new(i % storage_size.x, i / storage_size.x)))
            .collect();

        Self::from_storage_with_layout(layout, storage)
    }

    /// Create a new [`Texture`] by wrapping existing storage with the given layout
    #[inline]
    pub fn from_storage_with_layout(layout: LAYOUT, storage: STORAGE) -> Self {
        layout
            .validate(storage.len())
            .expect("Length of passed in storage does not agree with layout");

        Self { layout, storage }
    }

    /// Index the texture without bounds checking
    ///
    /// # Safety
    ///
    /// Access must not be out of bounds
    #[inline]
    pub unsafe fn get_unchecked(&self, point: impl Into<Point2<usize>>) -> &STORAGE::Pixel {
        let point = point.into();

        debug_assert!(point.x < self.width());
        debug_assert!(point.y < self.height());

        let index = self.layout.linear_index(point);

        debug_assert!(index < self.storage.len());

        unsafe { self.storage.get_unchecked(index) }
    }

    /// Index the texture mutably without bounds checking
    ///
    /// # Safety
    ///
    /// Access must not be out of bounds
    #[inline]
    pub unsafe fn get_unchecked_mut(
        &mut self,
        point: impl Into<Point2<usize>>,
    ) -> &mut STORAGE::Pixel
    where
        STORAGE: StorageMut,
    {
        let point = point.into();

        debug_assert!(point.x < self.width());
        debug_assert!(point.y < self.height());

        let index = self.layout.linear_index(point);

        debug_assert!(index < self.storage.len());

        unsafe { self.storage.get_unchecked_mut(index) }
    }

    /// Get the width of the texture (or the view, if applicable)
    #[inline]
    pub fn width(&self) -> usize {
        self.layout.width()
    }

    /// Get the height of the texture (or the view, if applicable)
    #[inline]
    pub fn height(&self) -> usize {
        self.layout.height()
    }

    /// Get the size of the texture (or the view, if applicable)
    #[inline]
    pub fn size(&self) -> Vector2<usize> {
        Vector2::new(self.width(), self.height())
    }

    /// Produce a same sized or smaller view borrowing from this textures storage
    #[inline]
    pub fn view<ViewLayout: Layout>(
        &self,
        x: impl RangeBounds<usize>,
        y: impl RangeBounds<usize>,
    ) -> RefTexture<'_, STORAGE::Pixel, ViewLayout> {
        let (x0, x1) = resolve_range(x, self.width());
        let (y0, y1) = resolve_range(y, self.height());

        let view = self.layout.view();
        let start = Point2::new(view.min.x + x0, view.min.y + y0);
        let end = Point2::new(view.min.x + x1, view.min.y + y1);
        let (layout, range) = ViewLayout::from_subview(
            Rectangle::from_min_and_max(start, end),
            self.layout.storage_size(),
        );

        Texture {
            storage: &self.storage[range],
            layout,
        }
    }

    /// Produce a same sized or smaller view mutably borrowing from this textures storage
    #[inline]
    pub fn view_mut<ViewLayout: Layout>(
        &mut self,
        x: impl RangeBounds<usize>,
        y: impl RangeBounds<usize>,
    ) -> RefMutTexture<'_, STORAGE::Pixel, ViewLayout>
    where
        STORAGE: StorageMut,
    {
        let (x0, x1) = resolve_range(x, self.width());
        let (y0, y1) = resolve_range(y, self.height());

        let view = self.layout.view();
        let start = Point2::new(view.min.x + x0, view.min.y + y0);
        let end = Point2::new(view.min.x + x1, view.min.y + y1);
        let (layout, range) = ViewLayout::from_subview(
            Rectangle::from_min_and_max(start, end),
            self.layout.storage_size(),
        );

        Texture {
            storage: &mut self.storage[range],
            layout,
        }
    }

    /// Copy a region from another texture into this texture
    #[inline]
    pub fn copy_from(&mut self, other: impl AsViewTexture<STORAGE::Pixel>, mode: CopyMode)
    where
        STORAGE: StorageMut,
        STORAGE::Pixel: Clone,
    {
        self.map_from(other, mode, identity);
    }

    /// Copy a region from another texture into this texture, with a custom mapping function
    #[inline]
    pub fn map_from<T2: Clone>(
        &mut self,
        other: impl AsViewTexture<T2>,
        mode: CopyMode,
        mut map: impl FnMut(T2) -> STORAGE::Pixel,
    ) where
        STORAGE: StorageMut,
    {
        let other = other.as_view();

        if self.size() == other.size() {
            if self.layout.storage_size() == other.layout.storage_size() {
                for (index, pixel) in other.storage.iter().enumerate() {
                    self.storage[index] = map(pixel.clone());
                }
            } else {
                for y in 0..self.height() {
                    for x in 0..self.width() {
                        let index = Point2::new(x, y);

                        self[index] = map(other[index].clone());
                    }
                }
            }

            return;
        }

        match mode {
            CopyMode::Nearest => {
                let ratio = Vector2::new(
                    other.width() as f32 / self.width() as f32,
                    other.height() as f32 / self.height() as f32,
                );

                for y in 0..self.height() {
                    for x in 0..self.width() {
                        let source_position = Point2::new(
                            ((x as f32 + 0.5) * ratio.x) as usize,
                            ((y as f32 + 0.5) * ratio.y) as usize,
                        );

                        self[Point2::new(x, y)] = map(other[source_position].clone());
                    }
                }
            }
        }
    }

    /// Flip this texture on its x-axis
    #[inline]
    pub fn flip_x(&mut self)
    where
        STORAGE: StorageMut,
        STORAGE::Pixel: Clone + 'static,
    {
        let width = self.width();
        let height = self.height();

        for y in 0..height {
            for x in 0..width / 2 {
                let first_coord = Point2::new(x, y);
                let second_coord = Point2::new(width - x - 1, y);

                let a = self[first_coord].clone();
                let b = self[second_coord].clone();

                self[first_coord] = b;
                self[second_coord] = a;
            }
        }
    }

    /// Flip this texture on its y-axis
    #[inline]
    pub fn flip_y(&mut self)
    where
        STORAGE: StorageMut,
        STORAGE::Pixel: Clone + 'static,
    {
        let width = self.width();
        let height = self.height();

        for y in 0..height / 2 {
            for x in 0..width {
                let first_coord = Point2::new(x, y);
                let second_coord = Point2::new(x, height - y - 1);

                let a = self[first_coord].clone();
                let b = self[second_coord].clone();

                self[first_coord] = b;
                self[second_coord] = a;
            }
        }
    }

    /// Fill the entire texture with a single value
    #[inline]
    pub fn fill(&mut self, value: STORAGE::Pixel)
    where
        STORAGE: StorageMut,
        STORAGE::Pixel: Clone,
    {
        let view = self.layout.view();
        let storage_size = self.layout.storage_size();

        // Each branch is a less efficient way of filling the texture
        if view.min == Point2::new(0, 0) && storage_size == view.size() {
            // The view on the storage is wholly overlapping the storage
            self.storage.fill(value);
        } else if view.width() == storage_size.x {
            // This is a single contiguous memory block
            let range = RangeInclusive::from_start_and_length(
                view.min.y * storage_size.x,
                view.width() * view.height(),
            );

            self.storage[range].fill(value)
        } else {
            // Fall back onto filling the texture row by row
            for row in self.rows_mut() {
                row.fill(value.clone());
            }
        }
    }

    #[inline]
    pub fn rows(&self) -> impl Iterator<Item = &[STORAGE::Pixel]> {
        let view = self.layout.view();

        self.storage
            .chunks_exact(self.layout.storage_size().x)
            .skip(view.min.y)
            .take(view.height())
            .map(move |row| &row[view.min.x..view.min.x + view.width()])
    }

    #[inline]
    pub fn rows_mut(&mut self) -> impl Iterator<Item = &mut [STORAGE::Pixel]>
    where
        STORAGE: StorageMut,
    {
        let view = self.layout.view();

        self.storage
            .chunks_exact_mut(self.layout.storage_size().x)
            .skip(view.min.y)
            .take(view.height())
            .map(move |row| &mut row[view.min.x..view.min.x + view.width()])
    }

    /// Iterate over the rows of this texture in parallel
    #[inline]
    pub fn par_rows(&self) -> impl IndexedParallelIterator<Item = &[STORAGE::Pixel]>
    where
        STORAGE::Pixel: Send + Sync,
    {
        let view = self.layout.view();

        self.storage
            .par_chunks_exact(self.layout.storage_size().x)
            .skip(view.min.y)
            .take(view.height())
            .map(move |row| &row[view.min.x..view.min.x + view.width()])
    }

    /// Mutably iterate over the rows of this texture in parallel
    #[inline]
    pub fn par_rows_mut(&mut self) -> impl IndexedParallelIterator<Item = &mut [STORAGE::Pixel]>
    where
        STORAGE: StorageMut,
        STORAGE::Pixel: Send + Sync,
    {
        let view = self.layout.view();

        self.storage
            .par_chunks_exact_mut(self.layout.storage_size().x)
            .skip(view.min.y)
            .take(view.height())
            .map(move |row| &mut row[view.min.x..view.min.x + view.width()])
    }

    /// Iterate over the pixels in this texture
    #[inline]
    pub fn iter_pixels(&self) -> impl Iterator<Item = &STORAGE::Pixel> {
        self.rows().flatten()
    }

    /// Iterate over the pixels in this texture with their x,y coordinates
    #[inline]
    pub fn iter_pixels_indexed(&self) -> impl Iterator<Item = (Point2<usize>, &STORAGE::Pixel)> {
        self.rows().enumerate().flat_map(move |(y, row)| {
            row.iter()
                .enumerate()
                .map(move |(x, pixel)| (Point2::new(x, y), pixel))
        })
    }

    /// Mutably iterate over the pixels in this texture
    #[inline]
    pub fn iter_pixels_mut(&mut self) -> impl Iterator<Item = &mut STORAGE::Pixel>
    where
        STORAGE: StorageMut,
    {
        self.rows_mut().flatten()
    }

    /// Mutably iterate over the pixels in this texture with their x,y coordinates
    #[inline]
    pub fn iter_pixels_indexed_mut(
        &mut self,
    ) -> impl Iterator<Item = (Point2<usize>, &mut STORAGE::Pixel)>
    where
        STORAGE: StorageMut,
    {
        self.rows_mut().enumerate().flat_map(move |(y, row)| {
            row.iter_mut()
                .enumerate()
                .map(move |(x, pixel)| (Point2::new(x, y), pixel))
        })
    }

    /// Try to produce a slice of the storage backing this texture.
    ///
    /// Returns `None` if the texture is not contiguous in memory.
    #[inline]
    pub fn as_slice(&self) -> Option<&[STORAGE::Pixel]> {
        let view = self.layout.view();
        let storage_size = self.layout.storage_size();

        if storage_size.x == view.width() {
            let slice = &self.storage[RangeInclusive::from_start_and_length(
                view.min.y * storage_size.x,
                view.width() * view.height(),
            )];

            Some(slice)
        } else {
            None
        }
    }

    /// Try to produce a mutable slice of the storage backing this texture.
    ///
    /// Returns `None` if the texture is not contiguous in memory.
    #[inline]
    pub fn as_slice_mut(&mut self) -> Option<&mut [STORAGE::Pixel]>
    where
        STORAGE: StorageMut,
    {
        let view = self.layout.view();
        let storage_size = self.layout.storage_size();

        if storage_size.x == view.width() {
            let slice = &mut self.storage[RangeInclusive::from_start_and_length(
                view.min.y * storage_size.x,
                view.width() * view.height(),
            )];

            Some(slice)
        } else {
            None
        }
    }

    #[inline]
    pub fn storage(&self) -> &STORAGE {
        &self.storage
    }

    #[inline]
    pub fn storage_mut(&mut self) -> &mut STORAGE
    where
        STORAGE: StorageMut,
    {
        &mut self.storage
    }

    /// Form a view of this texture with a different pixel type of compatible layout
    #[inline]
    pub fn cast<T2: NoUninit + AnyBitPattern>(&self) -> Texture<&[T2], LAYOUT>
    where
        STORAGE::Pixel: NoUninit + AnyBitPattern,
    {
        assert_eq!(size_of::<STORAGE::Pixel>(), size_of::<T2>());

        Texture {
            layout: self.layout,
            storage: bytemuck::cast_slice(&self.storage),
        }
    }

    /// Form a mutable view of this texture with a different pixel type of compatible layout
    #[inline]
    pub fn cast_mut<T2: NoUninit + AnyBitPattern>(&mut self) -> Texture<&mut [T2], LAYOUT>
    where
        STORAGE: StorageMut,
        STORAGE::Pixel: NoUninit + AnyBitPattern,
    {
        assert_eq!(size_of::<STORAGE::Pixel>(), size_of::<T2>());

        Texture {
            layout: self.layout,
            storage: bytemuck::cast_slice_mut(&mut self.storage),
        }
    }

    // Returns the view rectangle of this texture in absolute coordinates
    #[inline]
    pub fn view_rect(&self) -> Rectangle<usize> {
        self.layout.view()
    }

    #[inline]
    pub fn into_layout<NewLayout: Layout>(self) -> Option<Texture<STORAGE, NewLayout>> {
        let (layout, range) =
            NewLayout::from_subview(self.layout.view(), self.layout.storage_size());

        if range != (0..self.storage.len()) {
            return None;
        }

        Some(Texture {
            layout,
            storage: self.storage,
        })
    }
}

impl<'a, T> RefTexture<'a, T> {
    #[inline]
    pub fn split_rows(self, row: usize) -> (Texture<&'a [T]>, Texture<&'a [T]>) {
        assert!(row <= self.height());

        let view = self.layout.view();
        let storage_size = self.layout.storage_size();
        let global_split_row = view.min.y + row;
        let split_index = global_split_row * storage_size.x;

        let (top_storage, bottom_storage) = self.storage.split_at(split_index);

        let top = Texture {
            storage: top_storage,
            layout: Dynamic {
                storage_size: Vector2::new(storage_size.x, global_split_row),
                view: Rectangle::from_min_and_max(
                    view.min,
                    Point2::new(view.max.x, global_split_row),
                ),
            },
        };

        let bottom = Texture {
            storage: bottom_storage,
            layout: Dynamic {
                storage_size: Vector2::new(storage_size.x, storage_size.y - global_split_row),
                view: Rectangle::from_min_and_max(
                    Point2::new(view.min.x, 0),
                    Point2::new(view.max.x, view.max.y - global_split_row),
                ),
            },
        };

        (top, bottom)
    }

    #[inline]
    pub fn split_into_bands(self, bands: usize) -> Vec<Texture<&'a [T]>> {
        if bands <= 1 || self.height() == 0 {
            return vec![self];
        }

        let height = self.height();
        let band_height = height.div_ceil(bands);

        let (first, rest) = self.split_rows(band_height.min(height));
        let mut result = vec![first];

        if rest.height() > 0 {
            result.extend(rest.split_into_bands(bands - 1));
        }

        result
    }
}

impl<'a, T> RefMutTexture<'a, T> {
    #[inline]
    pub fn split_rows_mut(self, row: usize) -> (RefMutTexture<'a, T>, RefMutTexture<'a, T>) {
        assert!(row <= self.height());

        let view = self.layout.view();
        let storage_size = self.layout.storage_size();
        let global_split_row = view.min.y + row;
        let split_index = global_split_row * storage_size.x;

        let (top_storage, bottom_storage) = self.storage.split_at_mut(split_index);

        let top = Texture {
            storage: top_storage,
            layout: Dynamic {
                storage_size: Vector2::new(storage_size.x, global_split_row),
                view: Rectangle::from_min_and_max(
                    view.min,
                    Point2::new(view.max.x, global_split_row),
                ),
            },
        };

        let bottom = Texture {
            storage: bottom_storage,
            layout: Dynamic {
                storage_size: Vector2::new(storage_size.x, storage_size.y - global_split_row),
                view: Rectangle::from_min_and_max(
                    Point2::new(view.min.x, 0),
                    Point2::new(view.max.x, view.max.y - global_split_row),
                ),
            },
        };

        (top, bottom)
    }

    #[inline]
    pub fn split_into_bands_mut(self, bands: usize) -> Vec<RefMutTexture<'a, T>> {
        if bands <= 1 || self.height() == 0 {
            return vec![self];
        }

        let height = self.height();
        let band_height = height.div_ceil(bands);

        let (first, rest) = self.split_rows_mut(band_height.min(height));
        let mut result = vec![first];

        if rest.height() > 0 {
            result.extend(rest.split_into_bands_mut(bands - 1));
        }

        result
    }
}

impl<T, LAYOUT: Layout> Texture<Box<[T]>, LAYOUT> {
    #[inline]
    pub fn cast_owned<T2: NoUninit + AnyBitPattern>(self) -> Texture<Box<[T2]>, LAYOUT>
    where
        T: NoUninit + AnyBitPattern,
    {
        const {
            assert!(
                size_of::<T>() == size_of::<T2>(),
                "Cannot cast OwnedTexture between pixel types of different sizes"
            );
        }

        Texture {
            layout: self.layout,
            storage: bytemuck::cast_slice_box(self.storage),
        }
    }
}

impl<STORAGE: Storage, LAYOUT: Layout, P: Into<Point2<usize>>> Index<P>
    for Texture<STORAGE, LAYOUT>
{
    type Output = STORAGE::Pixel;

    #[inline]
    fn index(&self, point: P) -> &Self::Output {
        let point = point.into();

        assert!(point.x < self.width());
        assert!(point.y < self.height());

        unsafe { self.get_unchecked(point) }
    }
}

impl<STORAGE: StorageMut, LAYOUT: Layout, P: Into<Point2<usize>>> IndexMut<P>
    for Texture<STORAGE, LAYOUT>
{
    #[inline]
    fn index_mut(&mut self, point: P) -> &mut Self::Output {
        let point = point.into();

        assert!(point.x < self.width());
        assert!(point.y < self.height());

        unsafe { self.get_unchecked_mut(point) }
    }
}

impl<'a, T: Clone, LAYOUT: Layout> From<RefTexture<'a, T, LAYOUT>> for CowTexture<'a, T, LAYOUT> {
    #[inline]
    fn from(texture: RefTexture<'a, T, LAYOUT>) -> Self {
        Texture {
            layout: texture.layout,
            storage: Cow::Borrowed(texture.storage),
        }
    }
}

impl<T: Clone, LAYOUT: Layout> From<OwnedTexture<T, LAYOUT>> for CowTexture<'_, T, LAYOUT> {
    #[inline]
    fn from(texture: OwnedTexture<T, LAYOUT>) -> Self {
        Texture {
            layout: texture.layout,
            storage: Cow::Owned(texture.storage.into()),
        }
    }
}

impl<T: Clone, LAYOUT: Layout> CowTexture<'_, T, LAYOUT> {
    pub fn into_owned(self) -> OwnedTexture<T, LAYOUT> {
        Texture {
            layout: self.layout,
            storage: self.storage.into_owned().into_boxed_slice(),
        }
    }
}

#[inline]
fn resolve_range(range: impl RangeBounds<usize>, max: usize) -> (usize, usize) {
    let start = match range.start_bound() {
        Bound::Included(&v) => v,
        Bound::Excluded(&v) => v + 1,
        Bound::Unbounded => 0,
    };

    let end = match range.end_bound() {
        Bound::Included(&v) => v + 1,
        Bound::Excluded(&v) => v,
        Bound::Unbounded => max,
    };

    assert!(
        start <= end,
        "start ({start}) must be less than or equal to end ({end})"
    );
    assert!(
        end <= max,
        "end ({end}) must be less than or equal to max ({max})"
    );

    (start, end)
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CopyMode {
    Nearest,
}

pub trait AsViewTexture<P, LAYOUT: Layout = Dynamic> {
    fn as_view(&self) -> RefTexture<'_, P, LAYOUT>;
}
impl<P, STORAGE: Storage<Pixel = P>, LAYOUT: Layout> AsViewTexture<P, LAYOUT>
    for Texture<STORAGE, LAYOUT>
{
    #[inline]
    fn as_view(&self) -> RefTexture<'_, P, LAYOUT> {
        self.view(.., ..)
    }
}

impl<P, STORAGE: Storage<Pixel = P>, LAYOUT: Layout> AsViewTexture<P, LAYOUT>
    for &Texture<STORAGE, LAYOUT>
{
    #[inline]
    fn as_view(&self) -> RefTexture<'_, P, LAYOUT> {
        self.view(.., ..)
    }
}
impl<P, STORAGE: Storage<Pixel = P>, LAYOUT: Layout> AsViewTexture<P, LAYOUT>
    for &mut Texture<STORAGE, LAYOUT>
{
    #[inline]
    fn as_view(&self) -> RefTexture<'_, P, LAYOUT> {
        self.view(.., ..)
    }
}

pub trait AsViewTextureMut<P, LAYOUT: Layout = Dynamic>: AsViewTexture<P, LAYOUT> {
    fn as_view_mut(&mut self) -> RefMutTexture<'_, P, LAYOUT>;
}
impl<P, STORAGE: StorageMut<Pixel = P>, LAYOUT: Layout> AsViewTextureMut<P, LAYOUT>
    for Texture<STORAGE, LAYOUT>
{
    #[inline]
    fn as_view_mut(&mut self) -> RefMutTexture<'_, P, LAYOUT> {
        self.view_mut(.., ..)
    }
}
impl<P, STORAGE: StorageMut<Pixel = P>, LAYOUT: Layout> AsViewTextureMut<P, LAYOUT>
    for &mut Texture<STORAGE, LAYOUT>
{
    #[inline]
    fn as_view_mut(&mut self) -> RefMutTexture<'_, P, LAYOUT> {
        self.view_mut(.., ..)
    }
}

pub trait Storage: Deref<Target = [Self::Pixel]> {
    type Pixel;
}
impl<T, STORAGE: Deref<Target = [T]>> Storage for STORAGE {
    type Pixel = T;
}

pub trait StorageMut: Storage + DerefMut {}
impl<T, STORAGE: DerefMut<Target = [T]>> StorageMut for STORAGE {}
