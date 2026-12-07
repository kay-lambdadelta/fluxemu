use std::{any::Any, fmt::Debug, ops::RangeInclusive};

use fluxemu_math::range::ContiguousRange;
use nalgebra::SVector;
use ringbuffer::AllocRingBuffer;
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    memory::{Address, AddressSpaceId, MemoryError, MemoryErrorType},
    persistence::Section,
    scheduler::event::Event,
};

/// Component config (factory) related items
pub mod config;
mod handle;
mod registry;

pub use handle::ComponentHandle;
pub use registry::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPhase {
    /// Beginning of the bus read
    Assert,
    /// End of the bus read after settling
    Latch,
}

/// Basic supertrait for all components
///
/// NONE of these methods should be directly called by other components, they are for runtime use only.
/// They often have invariants only the runtime knows how to properly enforce
#[allow(unused)]
pub trait Component: Send + Sync + Debug + Any {
    /// Event type component accepts
    ///
    /// Use `()` if you don't care about events.
    /// You may still receive dummy events being used as a synchronization barrier however
    ///
    /// FIXME: When rust gets default associated types, this should be `()`
    type Event: Event + Serialize + DeserializeOwned
    where
        Self: Sized;

    type Save: Section<Self> + 'static
    where
        Self: Sized;

    type Snapshot: Section<Self>
    where
        Self: Sized;

    /// Read memory at the specified address given the address space id
    ///
    /// The avoid side effects flag should be respected, state changes should not occur as a result of the operation if it is true
    ///
    /// The default implementation of this simply denies
    fn memory_read(
        &mut self,
        address: Address,
        address_space: AddressSpaceId,
        avoid_side_effects: bool,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        Err(denied_range(address, buffer.len()))
    }

    /// Write memory to the specified address given the address space id
    ///
    /// The default implementation of this simply denies
    fn memory_write(
        &mut self,
        address: Address,
        address_space: AddressSpaceId,
        buffer: &[u8],
    ) -> Result<(), MemoryError> {
        Err(denied_range(address, buffer.len()))
    }

    /// Returns the audio channel with the given name, based upon what this component registered
    fn get_audio_channel(&mut self, name: &str) -> SampleSource<'_> {
        unreachable!()
    }

    /// Handle an event targeted towards this component
    fn handle_event(&mut self, event: Box<dyn Event>) {}

    fn memory_read_window(
        &mut self,
        address: Address,
        address_space: AddressSpaceId,
        avoid_side_effects: bool,
        phase: ReadPhase,
        buffer: &mut [u8],
    ) -> Result<Interaction<()>, MemoryError> {
        self.memory_read(address, address_space, avoid_side_effects, buffer)?;

        Ok(Interaction::Complete(()))
    }

    /// Called after a snapshot or save has been loaded
    ///
    /// Memory maps are not stored, so anything remapped at runtime must be reapplied here
    fn state_restored(&mut self) {}
}

/// A source of audio samples for the runtime
pub struct SampleSource<'a> {
    /// A ring buffer of audio samples
    pub audio_ring: &'a mut AllocRingBuffer<SVector<f32, 1>>,
    /// The sample rate in which to properly interpret `audio_ring`
    pub sample_rate: f32,
}

#[inline]
fn denied_range(address: Address, len: usize) -> MemoryError {
    MemoryError(
        std::iter::once((
            RangeInclusive::from_start_and_length(address, len),
            MemoryErrorType::Denied,
        ))
        .collect(),
    )
}

/// A non-stable ID that refers to a component
///
/// Prefer paths as they are stable, but IDs are faster
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComponentId(pub(crate) u16);
