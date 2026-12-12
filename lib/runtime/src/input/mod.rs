use std::{collections::HashMap, fmt::Debug, hash::Hash};

use fluxemu_input::{DirectionPart, InputId, InputShape, InputState};
use nalgebra::Vector2;
use ron::value::RawValue;
use rustc_hash::FxBuildHasher;
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

use crate::{DispatchGuard, path::ResourcePath, persistence::SnapshotError, scheduler::Period};

#[cfg(test)]
mod tests;

pub trait GuestInput:
    Copy + Debug + Eq + Hash + Serialize + DeserializeOwned + Send + Sync + 'static
{
    fn all() -> impl Iterator<Item = Self>;

    fn shape(&self) -> InputShape {
        InputShape::Button
    }

    fn split(self) -> (Self, DirectionPart) {
        (self, DirectionPart::All)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("Input at {timestamp} is before the input horizon {horizon}")]
pub struct LateInput {
    pub timestamp: Period,
    pub horizon: Period,
}

#[derive(Debug, Clone)]
struct InputTimeline {
    settled: InputState,
    changes: Vec<(Period, InputState)>,
}

impl InputTimeline {
    fn new(state: InputState) -> Self {
        Self {
            settled: state,
            changes: Vec::new(),
        }
    }

    fn at(&self, timestamp: Period) -> InputState {
        self.changes
            .iter()
            .rev()
            .find(|(change_timestamp, _)| *change_timestamp <= timestamp)
            .map_or(self.settled, |(_, state)| *state)
    }

    fn settle(&mut self, settled_until: Period) {
        let settled_count = self
            .changes
            .partition_point(|(change_timestamp, _)| *change_timestamp <= settled_until);

        if let Some((_, state)) = self.changes.drain(..settled_count).next_back() {
            self.settled = state;
        }
    }

    fn insert(&mut self, timestamp: Period, state: InputState) {
        let index = self
            .changes
            .partition_point(|(change_timestamp, _)| *change_timestamp < timestamp);

        match self.changes.get_mut(index) {
            Some(change) if change.0 == timestamp => change.1 = state,
            _ => self.changes.insert(index, (timestamp, state)),
        }
    }

    fn reset(&mut self, state: InputState) {
        self.settled = state;
        self.changes.clear();
    }
}

#[derive(Debug, Clone)]
pub struct GuestInputDescriptor {
    pub serialized: Box<RawValue>,
    pub shape: InputShape,
}

#[derive(Debug, Clone)]
pub struct ResolvedGuestInput {
    pub whole: Box<RawValue>,
    pub part: DirectionPart,
    pub shape: InputShape,
}

/// Metadata for a guest input device
#[derive(Debug)]
pub struct GuestInputDeviceMetadata {
    /// A stable path for this device
    pub path: ResourcePath,
    pub inputs: Box<[GuestInputDescriptor]>,
    /// Some "good" default mappings the frontends and shells can use for intuitive gameplay for players who don't rebind anything
    pub default_mappings: HashMap<InputId, Box<RawValue>, FxBuildHasher>,
}

pub trait ErasedGuestInputDevice: Debug + Send + Sync {
    /// Returns a reference to the device's metadata that the component registered it with
    fn metadata(&self) -> &GuestInputDeviceMetadata;

    fn resolve(&self, input: &RawValue) -> Option<ResolvedGuestInput>;

    /// Sets the state of a whole input on this device from the timestamp onward, returning false if the device has no such input or the value has the wrong shape
    fn insert_state(
        &self,
        input: &RawValue,
        timestamp: Period,
        value: InputState,
        settled_until: Period,
    ) -> bool;

    fn store_state(&self, timestamp: Period, output: &mut Vec<u8>) -> Result<(), SnapshotError>;
    fn load_state(&self, bytes: &[u8]) -> Result<(), SnapshotError>;
}

/// Input state for a components registered input device
#[derive(Debug)]
pub struct GuestInputDevice<T: GuestInput> {
    timelines: scc::HashMap<T, InputTimeline>,
    metadata: GuestInputDeviceMetadata,
}

impl<T: GuestInput> GuestInputDevice<T> {
    pub(crate) fn new(
        path: ResourcePath,
        default_mappings: impl IntoIterator<Item = (InputId, T)>,
    ) -> Self {
        let timelines = scc::HashMap::default();

        let inputs = T::all()
            .map(|input| {
                assert_eq!(
                    input.split(),
                    (input, DirectionPart::All),
                    "Input {input:?} on {path} is not a whole input"
                );

                let shape = input.shape();

                assert!(
                    timelines
                        .insert_sync(input, InputTimeline::new(shape.neutral()))
                        .is_ok(),
                    "Duplicate input {input:?} on {path}"
                );

                GuestInputDescriptor {
                    serialized: RawValue::from_rust(&input).unwrap(),
                    shape,
                }
            })
            .collect();

        Self {
            timelines,
            metadata: GuestInputDeviceMetadata {
                path,
                inputs,
                default_mappings: default_mappings
                    .into_iter()
                    .map(|(host, guest)| (host, RawValue::from_rust(&guest).unwrap()))
                    .collect(),
            },
        }
    }

    #[inline]
    pub fn get(&self, input: T) -> InputState {
        let (whole, part) = input.split();
        let timestamp = DispatchGuard::current_timestamp()
            .expect("Guest inputs can only be read within an interact call");

        self.timelines
            .read_sync(&whole, |_, timeline| timeline.at(timestamp))
            .and_then(|value| value.part(part))
            .unwrap_or_else(|| panic!("Input {input:?} not found on {}", self.metadata.path))
    }

    #[inline]
    pub fn is_held(&self, input: T) -> bool {
        self.get(input).is_held()
    }

    #[inline]
    pub fn direction(&self, input: T) -> Vector2<f32> {
        self.get(input).as_direction().unwrap_or_else(|| {
            panic!(
                "Input {input:?} on {} is not a direction",
                self.metadata.path
            )
        })
    }
}

impl<T: GuestInput> GuestInputDevice<T> {
    fn decode_states(&self, bytes: &[u8]) -> Result<Vec<(T, InputState)>, SnapshotError> {
        let states: Vec<(T, InputState)> = rmp_serde::from_slice(bytes)?;

        let matches_device = states.len() == self.timelines.len()
            && states.iter().all(|(input, state)| {
                input.split().1 == DirectionPart::All
                    && input.shape() == state.shape()
                    && self.timelines.contains_sync(input)
            })
            && T::all().all(|input| states.iter().any(|(stored, _)| *stored == input));

        if !matches_device {
            return Err(SnapshotError::InputMismatch(self.metadata.path.clone()));
        }

        Ok(states)
    }
}

impl<T: GuestInput> ErasedGuestInputDevice for GuestInputDevice<T> {
    fn metadata(&self) -> &GuestInputDeviceMetadata {
        &self.metadata
    }

    fn resolve(&self, input: &RawValue) -> Option<ResolvedGuestInput> {
        let (whole, part) = input.into_rust::<T>().ok()?.split();

        Some(ResolvedGuestInput {
            whole: RawValue::from_rust(&whole).unwrap(),
            part,
            shape: whole.shape(),
        })
    }

    fn insert_state(
        &self,
        input: &RawValue,
        timestamp: Period,
        value: InputState,
        settled_until: Period,
    ) -> bool {
        let Ok(input) = input.into_rust::<T>() else {
            return false;
        };

        if input.split().1 != DirectionPart::All || input.shape() != value.shape() {
            return false;
        }

        self.timelines
            .update_sync(&input, |_, timeline| {
                timeline.settle(settled_until);
                timeline.insert(timestamp, value);
            })
            .is_some()
    }

    fn store_state(&self, timestamp: Period, output: &mut Vec<u8>) -> Result<(), SnapshotError> {
        let states: Vec<_> = T::all()
            .map(|input| {
                let state = self
                    .timelines
                    .read_sync(&input, |_, timeline| timeline.at(timestamp))
                    .unwrap();

                (input, state)
            })
            .collect();

        rmp_serde::encode::write(output, &states)?;

        Ok(())
    }

    fn load_state(&self, bytes: &[u8]) -> Result<(), SnapshotError> {
        for (input, state) in self.decode_states(bytes)? {
            self.timelines
                .update_sync(&input, |_, timeline| timeline.reset(state));
        }

        Ok(())
    }
}
