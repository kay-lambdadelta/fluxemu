use alloc::{vec, vec::Vec};
use core::ops::Range;

use rayon::{
    iter::{IndexedParallelIterator, ParallelIterator},
    slice::ParallelSliceMut,
};

use crate::{
    Pixel,
    texture::{Layout, RefTexture, StorageMut, Texture},
};

pub(super) trait SeparableKernel {
    const SUPPORT: f32;

    fn sample(distance: f32) -> f32;
}

struct TapSpan {
    start: usize,
    weights: Range<usize>,
}

struct FilterTable {
    spans: Vec<TapSpan>,
    weights: Vec<f32>,
}

impl FilterTable {
    fn new<K: SeparableKernel>(source_length: usize, destination_length: usize) -> Self {
        let ratio = source_length as f32 / destination_length as f32;
        let filter_scale = ratio.max(1.0);
        let inverse_scale = 1.0 / filter_scale;
        let support = K::SUPPORT * filter_scale;
        let max_source_index = (source_length - 1) as f32;

        let mut spans = Vec::with_capacity(destination_length);
        let mut weights = Vec::new();

        for destination_index in 0..destination_length {
            let center = (destination_index as f32 + 0.5) * ratio - 0.5;
            let left = (center - support).floor().max(0.0) as usize;
            let right = (center + support).ceil().min(max_source_index) as usize;

            let weight_start = weights.len();
            let mut weight_sum = 0.0;

            for source_index in left..=right {
                let weight = K::sample((source_index as f32 - center) * inverse_scale);
                weights.push(weight);
                weight_sum += weight;
            }

            if weight_sum > 0.0 {
                let inverse_weight_sum = 1.0 / weight_sum;
                for weight in &mut weights[weight_start..] {
                    *weight *= inverse_weight_sum;
                }
            } else {
                let nearest = center.clamp(0.0, max_source_index).round() as usize;
                weights.truncate(weight_start);
                weights.push(1.0);
                spans.push(TapSpan {
                    start: nearest,
                    weights: weight_start..weights.len(),
                });
                continue;
            }

            spans.push(TapSpan {
                start: left,
                weights: weight_start..weights.len(),
            });
        }

        Self { spans, weights }
    }

    #[inline]
    fn taps(&self, destination_index: usize) -> (usize, &[f32]) {
        let span = &self.spans[destination_index];
        (span.start, &self.weights[span.weights.clone()])
    }
}

#[inline]
pub(super) fn resample_separable<
    K: SeparableKernel,
    SourcePixel: Clone + Send + Sync,
    DestinationPixel: Pixel,
    S: StorageMut<Pixel = DestinationPixel>,
    L: Layout,
>(
    destination: &mut Texture<S, L>,
    source: RefTexture<'_, SourcePixel>,
    map: impl Fn(SourcePixel) -> DestinationPixel + Sync,
) {
    let destination_width = destination.width();
    let destination_height = destination.height();
    let source_width = source.width();
    let source_height = source.height();

    let horizontal = FilterTable::new::<K>(source_width, destination_width);
    let vertical = FilterTable::new::<K>(source_height, destination_height);

    // Horizontal pass
    //
    // Resample each source row to destination width
    let mut intermediate =
        vec![DestinationPixel::Sample::default(); source_height * destination_width];

    source
        .par_rows()
        .zip(intermediate.par_chunks_exact_mut(destination_width))
        .for_each(|(source_row, destination_row)| {
            for (destination_x, destination_pixel) in destination_row.iter_mut().enumerate() {
                let (start, weights) = horizontal.taps(destination_x);
                let (&first_weight, remaining_weights) = weights.split_first().unwrap();
                let mut accumulated = map(source_row[start].clone()).to_sample() * first_weight;

                for (offset, &weight) in remaining_weights.iter().enumerate() {
                    accumulated += map(source_row[start + offset + 1].clone()).to_sample() * weight;
                }

                *destination_pixel = accumulated;
            }
        });

    // Vertical pass
    //
    // Resample intermediate columns to destination height
    destination
        .par_rows_mut()
        .enumerate()
        .for_each(|(destination_y, destination_row)| {
            let (start, weights) = vertical.taps(destination_y);
            let (&first_weight, remaining_weights) = weights.split_first().unwrap();

            for (destination_x, destination_pixel) in destination_row.iter_mut().enumerate() {
                let mut accumulated =
                    intermediate[start * destination_width + destination_x].clone() * first_weight;

                for (offset, &weight) in remaining_weights.iter().enumerate() {
                    accumulated += intermediate
                        [(start + offset + 1) * destination_width + destination_x]
                        .clone()
                        * weight;
                }

                *destination_pixel = DestinationPixel::from_sample(accumulated);
            }
        });
}
