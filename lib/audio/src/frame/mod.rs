use nalgebra::SVector;
use num::Float;

use crate::{FromSample, Interpolator, SampleFormat, sample::IntoSample};

/// Helper iterator for operating on frames of samples
pub trait FrameIterator<S: SampleFormat, const CHANNELS: usize>:
    Iterator<Item = SVector<S, CHANNELS>>
{
    /// Convert the samples in the iterator to another sample type
    fn rescale<S2: SampleFormat + FromSample<S>>(self) -> impl FrameIterator<S2, CHANNELS>;

    /// Use the specified [Interpolator] to resample the iterator
    fn resample<F: Float + SampleFormat>(
        self,
        interpolater: &mut impl Interpolator<S, CHANNELS, F>,
    ) -> impl FrameIterator<S, CHANNELS>;

    /// Mix the channels of the iterator into a different number of channels
    fn remix<const CHANNELS2: usize>(self) -> impl FrameIterator<S, CHANNELS2>;

    /// Normalize the samples in the iterator
    fn normalize(self) -> impl FrameIterator<S, CHANNELS>;

    /// Repeat the final frame of the source forever
    fn pad(self) -> impl FrameIterator<S, CHANNELS>;

    /// Repeat the final frame of the source forever
    fn pad_with(self, value: SVector<S, CHANNELS>) -> impl FrameIterator<S, CHANNELS>;

    /// Amplify by a factor
    fn amplify(self, factor: S) -> impl FrameIterator<S, CHANNELS>;

    /// Gain by a factor
    fn gain(self, db: f32) -> impl FrameIterator<S, CHANNELS>
    where
        S: FromSample<f32>;
}

impl<S: SampleFormat, const CHANNELS: usize, SourceIterator: Iterator<Item = SVector<S, CHANNELS>>>
    FrameIterator<S, CHANNELS> for SourceIterator
{
    fn rescale<S2: SampleFormat + FromSample<S>>(self) -> impl FrameIterator<S2, CHANNELS> {
        self.map(|s| s.map(|s| s.into_sample()))
    }

    fn resample<F: Float + SampleFormat>(
        self,
        interpolater: &mut impl Interpolator<S, CHANNELS, F>,
    ) -> impl FrameIterator<S, CHANNELS> {
        interpolater.interpolate(self)
    }

    fn remix<const CHANNELS2: usize>(self) -> impl FrameIterator<S, CHANNELS2> {
        self.map(|frame| {
            SVector::<S, CHANNELS2>::from_fn(|index, _| {
                let start = (index * CHANNELS) / CHANNELS2;
                let end = (((index + 1) * CHANNELS) / CHANNELS2).max(start + 1);

                S::average(frame.as_slice()[start..end].iter().copied())
            })
        })
    }

    fn normalize(self) -> impl FrameIterator<S, CHANNELS> {
        self.map(|s| s.map(|s| s.normalize()))
    }

    fn pad(self) -> impl FrameIterator<S, CHANNELS> {
        struct Pad<I: Iterator<Item = SVector<S, CHANNELS>>, S: SampleFormat, const CHANNELS: usize> {
            source: I,
            last_frame: SVector<S, CHANNELS>,
            exhausted: bool,
        }

        impl<I: Iterator<Item = SVector<S, CHANNELS>>, S: SampleFormat, const CHANNELS: usize>
            Iterator for Pad<I, S, CHANNELS>
        {
            type Item = SVector<S, CHANNELS>;

            fn next(&mut self) -> Option<Self::Item> {
                if self.exhausted {
                    Some(self.last_frame)
                } else {
                    match self.source.next() {
                        Some(frame) => {
                            self.last_frame = frame;
                            Some(frame)
                        }
                        None => {
                            self.exhausted = true;
                            Some(self.last_frame)
                        }
                    }
                }
            }
        }

        Pad {
            source: self,
            last_frame: SVector::from_element(S::equilibrium()),
            exhausted: false,
        }
    }

    fn pad_with(self, value: SVector<S, CHANNELS>) -> impl FrameIterator<S, CHANNELS>
    where
        Self: Sized,
    {
        self.chain(core::iter::repeat(value))
    }

    fn amplify(self, factor: S) -> impl FrameIterator<S, CHANNELS> {
        self.map(move |frame| frame.map(|s| s * factor))
    }

    fn gain(self, db: f32) -> impl FrameIterator<S, CHANNELS>
    where
        S: FromSample<f32>,
    {
        let factor = 10.0f32.powf(db / 20.0);

        self.amplify(S::from_sample(factor))
    }
}
