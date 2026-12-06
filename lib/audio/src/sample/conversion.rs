use fixed::{
    FixedI8, FixedI16, FixedI32, FixedI64, FixedI128, FixedU8, FixedU16, FixedU32, FixedU64,
    types::extra::{U7, U8, U15, U16, U31, U32, U63, U64},
};

use super::SampleFormat;

/// Conversion trait to get from one sample format to another
pub trait FromSample<T: SampleFormat>: SampleFormat {
    /// Converts from the target sample to our sample
    fn from_sample(sample: T) -> Self;
}

impl<T: SampleFormat> FromSample<T> for T {
    #[inline]
    fn from_sample(sample: T) -> Self {
        sample
    }
}

/// Reflexive version of [FromSample]
pub trait IntoSample<T: SampleFormat>: SampleFormat {
    /// Converts from our sample to the target sample
    fn into_sample(self) -> T;
}

impl<F: SampleFormat, I: FromSample<F>> IntoSample<I> for F {
    #[inline]
    fn into_sample(self) -> I {
        I::from_sample(self)
    }
}

macro_rules! fixed_same_sign_impl {
    ($from:ty, $to:ty) => {
        impl FromSample<$from> for $to {
            #[inline]
            fn from_sample(sample: $from) -> Self {
                Self::from_num(sample)
            }
        }
    };
}

macro_rules! unsigned_to_signed_impl {
    ($from:ty, $to:ty, $space:ty) => {
        impl FromSample<$from> for $to {
            #[inline]
            fn from_sample(sample: $from) -> Self {
                let shifted = (<$space>::from_num(sample) << 1) - <$space>::ONE;
                Self::from_num(shifted)
            }
        }
    };
}

macro_rules! signed_to_unsigned_impl {
    ($from:ty, $to:ty, $space:ty) => {
        impl FromSample<$from> for $to {
            #[inline]
            fn from_sample(sample: $from) -> Self {
                let shifted = (<$space>::from_num(sample) + <$space>::ONE) >> 1;
                Self::from_num(shifted)
            }
        }
    };
}

macro_rules! signed_fixed_float_impl {
    ($fixed:ty, $float:ty) => {
        impl FromSample<$fixed> for $float {
            #[inline]
            fn from_sample(sample: $fixed) -> Self {
                sample.to_num()
            }
        }

        impl FromSample<$float> for $fixed {
            #[inline]
            fn from_sample(sample: $float) -> Self {
                Self::saturating_from_num(sample)
            }
        }
    };
}

macro_rules! unsigned_fixed_float_impl {
    ($fixed:ty, $float:ty) => {
        impl FromSample<$fixed> for $float {
            #[inline]
            fn from_sample(sample: $fixed) -> Self {
                sample.to_num::<$float>() * 2.0 - 1.0
            }
        }

        impl FromSample<$float> for $fixed {
            #[inline]
            fn from_sample(sample: $float) -> Self {
                Self::saturating_from_num((sample + 1.0) * 0.5)
            }
        }
    };
}

// unsigned fixed to unsigned fixed
fixed_same_sign_impl!(FixedU8<U8>, FixedU16<U16>);
fixed_same_sign_impl!(FixedU8<U8>, FixedU32<U32>);
fixed_same_sign_impl!(FixedU8<U8>, FixedU64<U64>);
fixed_same_sign_impl!(FixedU16<U16>, FixedU8<U8>);
fixed_same_sign_impl!(FixedU16<U16>, FixedU32<U32>);
fixed_same_sign_impl!(FixedU16<U16>, FixedU64<U64>);
fixed_same_sign_impl!(FixedU32<U32>, FixedU8<U8>);
fixed_same_sign_impl!(FixedU32<U32>, FixedU16<U16>);
fixed_same_sign_impl!(FixedU32<U32>, FixedU64<U64>);
fixed_same_sign_impl!(FixedU64<U64>, FixedU8<U8>);
fixed_same_sign_impl!(FixedU64<U64>, FixedU16<U16>);
fixed_same_sign_impl!(FixedU64<U64>, FixedU32<U32>);

// signed fixed to signed fixed
fixed_same_sign_impl!(FixedI8<U7>, FixedI16<U15>);
fixed_same_sign_impl!(FixedI8<U7>, FixedI32<U31>);
fixed_same_sign_impl!(FixedI8<U7>, FixedI64<U63>);
fixed_same_sign_impl!(FixedI16<U15>, FixedI8<U7>);
fixed_same_sign_impl!(FixedI16<U15>, FixedI32<U31>);
fixed_same_sign_impl!(FixedI16<U15>, FixedI64<U63>);
fixed_same_sign_impl!(FixedI32<U31>, FixedI8<U7>);
fixed_same_sign_impl!(FixedI32<U31>, FixedI16<U15>);
fixed_same_sign_impl!(FixedI32<U31>, FixedI64<U63>);
fixed_same_sign_impl!(FixedI64<U63>, FixedI8<U7>);
fixed_same_sign_impl!(FixedI64<U63>, FixedI16<U15>);
fixed_same_sign_impl!(FixedI64<U63>, FixedI32<U31>);

// unsigned fixed to signed fixed
unsigned_to_signed_impl!(FixedU8<U8>, FixedI8<U7>, FixedI16<U8>);
unsigned_to_signed_impl!(FixedU8<U8>, FixedI16<U15>, FixedI16<U8>);
unsigned_to_signed_impl!(FixedU8<U8>, FixedI32<U31>, FixedI16<U8>);
unsigned_to_signed_impl!(FixedU8<U8>, FixedI64<U63>, FixedI16<U8>);
unsigned_to_signed_impl!(FixedU16<U16>, FixedI8<U7>, FixedI32<U16>);
unsigned_to_signed_impl!(FixedU16<U16>, FixedI16<U15>, FixedI32<U16>);
unsigned_to_signed_impl!(FixedU16<U16>, FixedI32<U31>, FixedI32<U16>);
unsigned_to_signed_impl!(FixedU16<U16>, FixedI64<U63>, FixedI32<U16>);
unsigned_to_signed_impl!(FixedU32<U32>, FixedI8<U7>, FixedI64<U32>);
unsigned_to_signed_impl!(FixedU32<U32>, FixedI16<U15>, FixedI64<U32>);
unsigned_to_signed_impl!(FixedU32<U32>, FixedI32<U31>, FixedI64<U32>);
unsigned_to_signed_impl!(FixedU32<U32>, FixedI64<U63>, FixedI64<U32>);
unsigned_to_signed_impl!(FixedU64<U64>, FixedI8<U7>, FixedI128<U64>);
unsigned_to_signed_impl!(FixedU64<U64>, FixedI16<U15>, FixedI128<U64>);
unsigned_to_signed_impl!(FixedU64<U64>, FixedI32<U31>, FixedI128<U64>);
unsigned_to_signed_impl!(FixedU64<U64>, FixedI64<U63>, FixedI128<U64>);

// signed fixed to unsigned fixed
signed_to_unsigned_impl!(FixedI8<U7>, FixedU8<U8>, FixedI16<U8>);
signed_to_unsigned_impl!(FixedI8<U7>, FixedU16<U16>, FixedI16<U8>);
signed_to_unsigned_impl!(FixedI8<U7>, FixedU32<U32>, FixedI16<U8>);
signed_to_unsigned_impl!(FixedI8<U7>, FixedU64<U64>, FixedI16<U8>);
signed_to_unsigned_impl!(FixedI16<U15>, FixedU8<U8>, FixedI32<U16>);
signed_to_unsigned_impl!(FixedI16<U15>, FixedU16<U16>, FixedI32<U16>);
signed_to_unsigned_impl!(FixedI16<U15>, FixedU32<U32>, FixedI32<U16>);
signed_to_unsigned_impl!(FixedI16<U15>, FixedU64<U64>, FixedI32<U16>);
signed_to_unsigned_impl!(FixedI32<U31>, FixedU8<U8>, FixedI64<U32>);
signed_to_unsigned_impl!(FixedI32<U31>, FixedU16<U16>, FixedI64<U32>);
signed_to_unsigned_impl!(FixedI32<U31>, FixedU32<U32>, FixedI64<U32>);
signed_to_unsigned_impl!(FixedI32<U31>, FixedU64<U64>, FixedI64<U32>);
signed_to_unsigned_impl!(FixedI64<U63>, FixedU8<U8>, FixedI128<U64>);
signed_to_unsigned_impl!(FixedI64<U63>, FixedU16<U16>, FixedI128<U64>);
signed_to_unsigned_impl!(FixedI64<U63>, FixedU32<U32>, FixedI128<U64>);
signed_to_unsigned_impl!(FixedI64<U63>, FixedU64<U64>, FixedI128<U64>);

// signed fixed <-> float
signed_fixed_float_impl!(FixedI8<U7>, f32);
signed_fixed_float_impl!(FixedI8<U7>, f64);
signed_fixed_float_impl!(FixedI16<U15>, f32);
signed_fixed_float_impl!(FixedI16<U15>, f64);
signed_fixed_float_impl!(FixedI32<U31>, f32);
signed_fixed_float_impl!(FixedI32<U31>, f64);
signed_fixed_float_impl!(FixedI64<U63>, f32);
signed_fixed_float_impl!(FixedI64<U63>, f64);

// unsigned fixed <-> float
unsigned_fixed_float_impl!(FixedU8<U8>, f32);
unsigned_fixed_float_impl!(FixedU8<U8>, f64);
unsigned_fixed_float_impl!(FixedU16<U16>, f32);
unsigned_fixed_float_impl!(FixedU16<U16>, f64);
unsigned_fixed_float_impl!(FixedU32<U32>, f32);
unsigned_fixed_float_impl!(FixedU32<U32>, f64);
unsigned_fixed_float_impl!(FixedU64<U64>, f32);
unsigned_fixed_float_impl!(FixedU64<U64>, f64);

// float <-> float
impl FromSample<f32> for f64 {
    #[inline]
    fn from_sample(sample: f32) -> Self {
        f64::from(sample)
    }
}

impl FromSample<f64> for f32 {
    #[inline]
    fn from_sample(sample: f64) -> Self {
        sample as f32
    }
}
