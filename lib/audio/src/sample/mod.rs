use core::{
    fmt::Debug,
    ops::{Add, AddAssign, Mul, MulAssign, Sub, SubAssign},
};

use fixed::{
    FixedI8, FixedI16, FixedI32, FixedI64, FixedU8, FixedU16, FixedU32, FixedU64,
    types::extra::{U7, U8, U15, U16, U31, U32, U63, U64},
};
use num::Zero;

mod conversion;
mod iterator;

pub use conversion::*;
pub use iterator::SampleIterator;

/// Base trait for samples
pub trait SampleFormat:
    Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + AddAssign
    + SubAssign
    + MulAssign
    + Zero
    + PartialOrd
    + Debug
    + Copy
    + Send
    + Sync
    + 'static
{
    /// The minimum value of the sample
    fn min_sample() -> Self;

    /// The maximum value of the sample
    fn max_sample() -> Self;

    /// The midpoint of the sample range
    fn equilibrium() -> Self;

    /// Compute the arithmetic mean of a non-empty sequence of samples
    fn average(samples: impl ExactSizeIterator<Item = Self>) -> Self;

    /// Clamps the sample, should be done after every set of operations
    fn normalize(self) -> Self {
        num::clamp(self, Self::min_sample(), Self::max_sample())
    }
}

/// Automatic sample implementation macro
macro_rules! sample_impl {
    (float, $sample:ty) => {
        impl SampleFormat for $sample {
            #[inline]
            fn min_sample() -> Self {
                -1.0
            }

            #[inline]
            fn max_sample() -> Self {
                1.0
            }

            #[inline]
            fn equilibrium() -> Self {
                0.0
            }

            #[inline]
            fn average(samples: impl ExactSizeIterator<Item = Self>) -> Self {
                let count = samples.len();
                if count == 0 {
                    return Self::equilibrium();
                }

                samples.fold(0.0, |acc, s| acc + s) / count as Self
            }
        }
    };

    (unsigned_fixed, $sample:ty, $bits:ty) => {
        impl SampleFormat for $sample {
            #[inline]
            fn min_sample() -> Self {
                Self::MIN
            }

            #[inline]
            fn max_sample() -> Self {
                Self::MAX
            }

            #[inline]
            fn equilibrium() -> Self {
                Self::from_bits(1 << (<$bits>::BITS - 1))
            }

            #[inline]
            fn average(samples: impl ExactSizeIterator<Item = Self>) -> Self {
                let count = samples.len() as u128;
                if count == 0 {
                    return Self::equilibrium();
                }

                let sum: u128 = samples.fold(0, |acc, s| acc + u128::from(s.to_bits()));
                Self::from_bits((sum / count) as $bits)
            }
        }
    };

    (signed_fixed, $sample:ty, $bits:ty) => {
        impl SampleFormat for $sample {
            #[inline]
            fn min_sample() -> Self {
                Self::MIN
            }

            #[inline]
            fn max_sample() -> Self {
                Self::MAX
            }

            #[inline]
            fn equilibrium() -> Self {
                Self::ZERO
            }

            #[inline]
            fn average(samples: impl ExactSizeIterator<Item = Self>) -> Self {
                let count = samples.len() as i128;
                if count == 0 {
                    return Self::equilibrium();
                }

                let sum: i128 = samples.fold(0, |acc, s| acc + i128::from(s.to_bits()));
                Self::from_bits((sum / count) as $bits)
            }
        }
    };
}

sample_impl!(unsigned_fixed, FixedU8<U8>, u8);
sample_impl!(unsigned_fixed, FixedU16<U16>, u16);
sample_impl!(unsigned_fixed, FixedU32<U32>, u32);
sample_impl!(unsigned_fixed, FixedU64<U64>, u64);
sample_impl!(signed_fixed, FixedI8<U7>, i8);
sample_impl!(signed_fixed, FixedI16<U15>, i16);
sample_impl!(signed_fixed, FixedI32<U31>, i32);
sample_impl!(signed_fixed, FixedI64<U63>, i64);
sample_impl!(float, f32);
sample_impl!(float, f64);
