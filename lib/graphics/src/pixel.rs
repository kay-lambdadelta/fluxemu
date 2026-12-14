use core::ops::{AddAssign, Mul};

use palette::{
    Alpha, Srgb, Srgba,
    blend::{PreAlpha, Premultiply},
    cast::{ComponentOrder, Packed},
    num::{One, Zero},
    rgb::{Rgb, RgbStandard},
    stimulus::IntoStimulus,
};
use sealed::sealed;

/// Single-channel alpha mask
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct AlphaMask<T = u8>(pub T);

#[sealed]
pub trait Pixel<C = f32>: Clone + Send + Sync {
    type Sample: Clone + Default + Send + Sync + AddAssign + Mul<C, Output = Self::Sample>;

    fn to_sample(self) -> Self::Sample;
    fn from_sample(sample: Self::Sample) -> Self;
}

#[sealed]
impl<C, S, T> Pixel<C> for Alpha<Rgb<S, T>, T>
where
    C: Clone + Send + Sync + Zero + One + palette::num::Clamp + IntoStimulus<T>,
    S: RgbStandard + Send + Sync,
    T: Clone + Send + Sync + IntoStimulus<C>,
    Rgb<S, C>: Premultiply<Scalar = C>,
    PreAlpha<Rgb<S, C>>:
        Clone + Default + Send + Sync + AddAssign + Mul<C, Output = PreAlpha<Rgb<S, C>>>,
    Alpha<Rgb<S, C>, C>: palette::Clamp,
{
    type Sample = PreAlpha<Rgb<S, C>>;

    #[inline]
    fn to_sample(self) -> Self::Sample {
        self.into_format().premultiply()
    }

    #[inline]
    fn from_sample(mut sample: Self::Sample) -> Self {
        sample.alpha = palette::num::Clamp::clamp(sample.alpha, C::zero(), C::one());
        palette::Clamp::clamp(sample.unpremultiply()).into_format()
    }
}

#[sealed]
impl<C, S, T> Pixel<C> for Rgb<S, T>
where
    C: Clone + Send + Sync + IntoStimulus<T>,
    S: RgbStandard + Send + Sync,
    T: Clone + Send + Sync + IntoStimulus<C>,
    Rgb<S, C>:
        Clone + Default + Send + Sync + AddAssign + Mul<C, Output = Rgb<S, C>> + palette::Clamp,
{
    type Sample = Rgb<S, C>;

    #[inline]
    fn to_sample(self) -> Self::Sample {
        self.into_format()
    }

    #[inline]
    fn from_sample(sample: Self::Sample) -> Self {
        palette::Clamp::clamp(sample).into_format()
    }
}

#[sealed]
impl<C, S> Pixel<C> for PreAlpha<Rgb<S, C>>
where
    C: Clone + Send + Sync,
    S: RgbStandard + Send + Sync,
    Rgb<S, C>: Premultiply<Scalar = C>,
    PreAlpha<Rgb<S, C>>:
        Clone + Default + Send + Sync + AddAssign + Mul<C, Output = PreAlpha<Rgb<S, C>>>,
{
    type Sample = Self;

    #[inline]
    fn to_sample(self) -> Self::Sample {
        self
    }

    #[inline]
    fn from_sample(sample: Self::Sample) -> Self {
        sample
    }
}

#[sealed]
impl<C, O, P> Pixel<C> for Packed<O, P>
where
    O: Send + Sync + ComponentOrder<Srgba<u8>, P>,
    P: Clone + Send + Sync,
    Srgba<u8>: Pixel<C>,
{
    type Sample = <Srgba<u8> as Pixel<C>>::Sample;

    #[inline]
    fn to_sample(self) -> Self::Sample {
        self.unpack::<Srgba<u8>>().to_sample()
    }

    #[inline]
    fn from_sample(sample: Self::Sample) -> Self {
        Self::pack(Srgba::<u8>::from_sample(sample))
    }
}

#[sealed]
impl<C, T> Pixel<C> for AlphaMask<T>
where
    C: Clone + Send + Sync + Zero + One + palette::num::Clamp + IntoStimulus<T>,
    T: Clone + Send + Sync + IntoStimulus<C>,
    Srgb<C>: Premultiply<Scalar = C>,
    PreAlpha<Srgb<C>>:
        Clone + Default + Send + Sync + AddAssign + Mul<C, Output = PreAlpha<Srgb<C>>>,
{
    type Sample = PreAlpha<Srgb<C>>;

    #[inline]
    fn to_sample(self) -> Self::Sample {
        let alpha: C = self.0.into_stimulus();
        PreAlpha {
            color: Srgb::new(alpha.clone(), alpha.clone(), alpha.clone()),
            alpha,
        }
    }

    #[inline]
    fn from_sample(sample: Self::Sample) -> Self {
        Self(palette::num::Clamp::clamp(sample.alpha, C::zero(), C::one()).into_stimulus())
    }
}
