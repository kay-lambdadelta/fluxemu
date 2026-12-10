use std::{
    range::RangeInclusive,
    sync::{Arc, atomic::Ordering},
};

use fluxemu_math::range::{ContiguousRange, RangeIntersection};
use num::traits::{FromBytes, ToBytes, ops::bytes::NumBytes};
use thin_vec::ThinVec;

use super::AddressSpace;
use crate::{
    RuntimeHandle,
    component::{ComponentId, Interaction, ReadPhase},
    memory::{
        Address, AddressSpaceId, MemoryError, MemoryErrorType, MemoryId, PAGE_SIZE, PageTable,
        PageTableEntry, PageTableTarget,
    },
    scheduler::{Period, SpeculationAborted, SpeculativeSpan},
};

/// Selects whether a memory read runs directly at a timestamp or speculatively inside a [`SpeculativeSpan`]
pub enum ReadMode<'a, 'b> {
    Direct(Period),
    Speculative(&'a mut SpeculativeSpan<'b>),
}

impl AddressSpace<'_> {
    /// Read a buffer from an address
    ///
    /// If the target is a component, the component will be advanced to the timestamp before the operation
    ///
    /// # Error Behavior
    ///
    /// It is completely unspecified what the buffer will contain if an error occurs during an read operation
    #[inline]
    pub fn read<B: NumBytes + ?Sized, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        buffer: &mut B,
    ) -> Result<(), MemoryError> {
        self.read_latched::<B, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            current_timestamp,
            buffer,
        )
    }

    #[inline]
    pub fn read_latched<B: NumBytes + ?Sized, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        latch_timestamp: Period,
        buffer: &mut B,
    ) -> Result<(), MemoryError> {
        let page_table = self.data.get_read_table(&self.guard);
        let width_mask = self.data.width_mask;
        let buffer = buffer.as_mut();

        if let Some(target) =
            find_fast_read_target(address & width_mask, buffer.len(), width_mask, page_table)
        {
            match target {
                FastReadTarget::Immutable(bytes) => {
                    buffer.copy_from_slice(bytes);
                }
                FastReadTarget::Memory { destination, id } => {
                    // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
                    unsafe {
                        self.runtime.memory_registry().read(id, destination, buffer);
                    }
                }
            }

            return Ok(());
        }

        self.read_latched_slow::<AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            latch_timestamp,
            buffer,
        )
    }

    #[cold]
    fn read_latched_slow<const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        latch_timestamp: Period,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        let latch_timestamp = if AVOID_SIDE_EFFECTS {
            current_timestamp
        } else {
            latch_timestamp
        };
        let page_table = self.data.get_read_table(&self.guard);

        for Chunk {
            address,
            page_table_slice,
            buffer: chunk_buffer,
        } in ChunkIter::new(address, self.data.width_mask, buffer, page_table)
        {
            visit_page_entries(
                address,
                chunk_buffer,
                page_table_slice,
                #[inline]
                |target, offset, adjusted| {
                    match target {
                        PageTableTarget::ImmutableMemory(bytes) => {
                            let memory_range =
                                RangeInclusive::from_start_and_length(offset, adjusted.len());

                            // SAFETY: `commit` ensures memory byte entries are the same size as the range they are assigned to
                            let bytes = unsafe { bytes.get_unchecked(memory_range) };

                            adjusted.copy_from_slice(bytes);
                        }
                        PageTableTarget::Memory {
                            offset: destination_start,
                            id,
                        } => {
                            let destination = destination_start + offset;

                            // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
                            unsafe {
                                self.runtime
                                    .memory_registry()
                                    .read(*id, destination, adjusted);
                            }
                        }
                        PageTableTarget::Component {
                            offset: destination_start,
                            id,
                        } => {
                            let destination = destination_start + offset;

                            virtual_memory_read::<AVOID_SIDE_EFFECTS>(
                                *id,
                                current_timestamp,
                                latch_timestamp,
                                destination,
                                self.data.id,
                                self.runtime,
                                adjusted,
                            )?;
                        }
                    }
                    Ok(())
                },
            )?;
        }

        Ok(())
    }

    /// Convenience method for reading a little endian value from an address
    ///
    /// Has the same behavior as [`read`](Self::read)
    #[inline]
    pub fn read_le_value<
        T: Default + ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        address: Address,
        current_timestamp: Period,
    ) -> Result<T, MemoryError> {
        self.read_le_value_with_seed::<T, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            T::default(),
        )
    }

    /// Convenience method for reading a little endian value with an initial open-bus seed
    #[inline]
    pub fn read_le_value_with_seed<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        address: Address,
        current_timestamp: Period,
        seed: T,
    ) -> Result<T, MemoryError> {
        self.read_le_value_latched_with_seed::<T, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            current_timestamp,
            seed,
        )
    }

    /// Convenience method for reading a latched little endian value with an initial open-bus seed
    #[inline]
    pub fn read_le_value_latched_with_seed<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        address: Address,
        current_timestamp: Period,
        latch_timestamp: Period,
        seed: T,
    ) -> Result<T, MemoryError> {
        let mut buffer = seed.to_le_bytes();
        self.read_latched::<_, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            latch_timestamp,
            &mut buffer,
        )?;
        Ok(T::from_le_bytes(&buffer))
    }

    /// Convenience method for reading a big endian value from an address
    ///
    /// Has the same behavior as [`read`](Self::read)
    #[inline]
    pub fn read_be_value<
        T: Default + ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        address: Address,
        current_timestamp: Period,
    ) -> Result<T, MemoryError> {
        self.read_be_value_with_seed::<T, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            T::default(),
        )
    }

    /// Convenience method for reading a big endian value with an initial open-bus seed
    #[inline]
    pub fn read_be_value_with_seed<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        address: Address,
        current_timestamp: Period,
        seed: T,
    ) -> Result<T, MemoryError> {
        self.read_be_value_latched_with_seed::<T, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            current_timestamp,
            seed,
        )
    }

    /// Convenience method for reading a latched big endian value with an initial open-bus seed
    #[inline]
    pub fn read_be_value_latched_with_seed<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        address: Address,
        current_timestamp: Period,
        latch_timestamp: Period,
        seed: T,
    ) -> Result<T, MemoryError> {
        let mut buffer = seed.to_be_bytes();
        self.read_latched::<_, AVOID_SIDE_EFFECTS>(
            address,
            current_timestamp,
            latch_timestamp,
            &mut buffer,
        )?;
        Ok(T::from_be_bytes(&buffer))
    }

    /// Speculatively read a buffer from pure memory without touching any components
    #[inline]
    pub fn read_speculative<B: NumBytes + ?Sized>(
        &mut self,
        span: &mut SpeculativeSpan<'_>,
        address: Address,
        buffer: &mut B,
    ) -> Result<Result<(), MemoryError>, SpeculationAborted> {
        span.register_address_space(self.data.id, &self.data.active_speculators)?;

        let page_table = self.data.get_read_table(&self.guard);
        let width_mask = self.data.width_mask;
        let buffer = buffer.as_mut();

        if let Some(target) =
            find_fast_read_target(address & width_mask, buffer.len(), width_mask, page_table)
        {
            match target {
                FastReadTarget::Immutable(bytes) => {
                    buffer.copy_from_slice(bytes);
                }
                FastReadTarget::Memory { destination, id } => {
                    // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
                    unsafe {
                        self.runtime.memory_registry().read(id, destination, buffer);
                    }
                }
            }

            return Ok(Ok(()));
        }

        match self.read_speculative_slow(span, address, buffer) {
            Ok(()) => Ok(Ok(())),
            Err(_) if span.is_aborted() => Err(SpeculationAborted),
            Err(error) => Ok(Err(error)),
        }
    }

    #[cold]
    fn read_speculative_slow(
        &mut self,
        span: &mut SpeculativeSpan<'_>,
        address: Address,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        let page_table = self.data.get_read_table(&self.guard);

        for Chunk {
            address,
            page_table_slice,
            buffer: chunk_buffer,
        } in ChunkIter::new(address, self.data.width_mask, buffer, page_table)
        {
            visit_page_entries(
                address,
                chunk_buffer,
                page_table_slice,
                #[inline]
                |target, offset, adjusted| {
                    match target {
                        PageTableTarget::ImmutableMemory(bytes) => {
                            let memory_range =
                                RangeInclusive::from_start_and_length(offset, adjusted.len());

                            // SAFETY: `commit` ensures memory byte entries are the same size as the range they are assigned to
                            let bytes = unsafe { bytes.get_unchecked(memory_range) };

                            adjusted.copy_from_slice(bytes);
                        }
                        PageTableTarget::Memory {
                            offset: destination_start,
                            id,
                        } => {
                            let destination = destination_start + offset;

                            // SAFETY: `commit` only creates memory entries for registered regions that fit within them
                            unsafe {
                                self.runtime
                                    .memory_registry()
                                    .read(*id, destination, adjusted);
                            }
                        }
                        PageTableTarget::Component { .. } => {
                            span.abort();
                            return Err(MemoryError(ThinVec::new()));
                        }
                    }

                    Ok(())
                },
            )?;
        }

        Ok(())
    }

    /// Speculatively read a little endian value from pure memory without touching components
    #[inline]
    pub fn read_le_value_speculative<
        T: Default + ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
    >(
        &mut self,
        span: &mut SpeculativeSpan<'_>,
        address: Address,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        self.read_le_value_with_seed_speculative(span, address, T::default())
    }

    /// Speculatively read a little endian value with an initial open-bus seed without touching components
    #[inline]
    pub fn read_le_value_with_seed_speculative<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
    >(
        &mut self,
        span: &mut SpeculativeSpan<'_>,
        address: Address,
        seed: T,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        let mut buffer = seed.to_le_bytes();

        match self.read_speculative(span, address, &mut buffer)? {
            Ok(()) => Ok(Ok(T::from_le_bytes(&buffer))),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Speculatively read a big endian value from pure memory without touching components
    #[inline]
    pub fn read_be_value_speculative<
        T: Default + ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
    >(
        &mut self,
        span: &mut SpeculativeSpan<'_>,
        address: Address,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        self.read_be_value_with_seed_speculative(span, address, T::default())
    }

    /// Speculatively read a big endian value with an initial open-bus seed without touching components
    #[inline]
    pub fn read_be_value_with_seed_speculative<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
    >(
        &mut self,
        span: &mut SpeculativeSpan<'_>,
        address: Address,
        seed: T,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        let mut buffer = seed.to_be_bytes();
        match self.read_speculative(span, address, &mut buffer)? {
            Ok(()) => Ok(Ok(T::from_be_bytes(&buffer))),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Read a buffer using either a direct timestamp or a [`SpeculativeSpan`] with a single shared fast path
    #[inline]
    pub fn read_in_mode<B: NumBytes + ?Sized, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        mut mode: ReadMode<'_, '_>,
        address: Address,
        buffer: &mut B,
    ) -> Result<Result<(), MemoryError>, SpeculationAborted> {
        if let ReadMode::Speculative(ref mut span) = mode {
            span.register_address_space(self.data.id, &self.data.active_speculators)?;
        }

        let page_table = self.data.get_read_table(&self.guard);
        let width_mask = self.data.width_mask;
        let buffer = buffer.as_mut();

        if let Some(target) =
            find_fast_read_target(address & width_mask, buffer.len(), width_mask, page_table)
        {
            match target {
                FastReadTarget::Immutable(bytes) => {
                    buffer.copy_from_slice(bytes);
                }
                FastReadTarget::Memory { destination, id } => {
                    // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
                    unsafe {
                        self.runtime.memory_registry().read(id, destination, buffer);
                    }
                }
            }

            return Ok(Ok(()));
        }

        self.read_in_mode_slow::<AVOID_SIDE_EFFECTS>(mode, address, buffer)
    }

    #[cold]
    fn read_in_mode_slow<const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        mode: ReadMode<'_, '_>,
        address: Address,
        buffer: &mut [u8],
    ) -> Result<Result<(), MemoryError>, SpeculationAborted> {
        match mode {
            ReadMode::Direct(timestamp) => {
                Ok(self
                    .read_latched_slow::<AVOID_SIDE_EFFECTS>(address, timestamp, timestamp, buffer))
            }
            ReadMode::Speculative(span) => {
                match self.read_speculative_slow(span, address, buffer) {
                    Ok(()) => Ok(Ok(())),
                    Err(_) if span.is_aborted() => Err(SpeculationAborted),
                    Err(error) => Ok(Err(error)),
                }
            }
        }
    }

    /// Read a little endian value using either a direct timestamp or a [`SpeculativeSpan`]
    #[inline]
    pub fn read_le_value_in_mode<
        T: Default + ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        mode: ReadMode<'_, '_>,
        address: Address,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        self.read_le_value_with_seed_in_mode::<T, AVOID_SIDE_EFFECTS>(mode, address, T::default())
    }

    /// Read a little endian value with an initial open-bus seed using either a direct timestamp or a [`SpeculativeSpan`]
    #[inline]
    pub fn read_le_value_with_seed_in_mode<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        mode: ReadMode<'_, '_>,
        address: Address,
        seed: T,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        let mut buffer = seed.to_le_bytes();
        match self.read_in_mode::<_, AVOID_SIDE_EFFECTS>(mode, address, &mut buffer)? {
            Ok(()) => Ok(Ok(T::from_le_bytes(&buffer))),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Read a big endian value using either a direct timestamp or a [`SpeculativeSpan`]
    #[inline]
    pub fn read_be_value_in_mode<
        T: Default + ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        mode: ReadMode<'_, '_>,
        address: Address,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        self.read_be_value_with_seed_in_mode::<T, AVOID_SIDE_EFFECTS>(mode, address, T::default())
    }

    /// Read a big endian value with an initial open-bus seed using either a direct timestamp or a [`SpeculativeSpan`]
    #[inline]
    pub fn read_be_value_with_seed_in_mode<
        T: ToBytes + FromBytes<Bytes = <T as ToBytes>::Bytes>,
        const AVOID_SIDE_EFFECTS: bool,
    >(
        &mut self,
        mode: ReadMode<'_, '_>,
        address: Address,
        seed: T,
    ) -> Result<Result<T, MemoryError>, SpeculationAborted> {
        let mut buffer = seed.to_be_bytes();
        match self.read_in_mode::<_, AVOID_SIDE_EFFECTS>(mode, address, &mut buffer)? {
            Ok(()) => Ok(Ok(T::from_be_bytes(&buffer))),
            Err(error) => Ok(Err(error)),
        }
    }

    #[cold]
    fn notify_speculators(&self, timestamp: Period) {
        let component_registry = self.runtime.component_registry();
        for id in &self.data.bus_masters {
            component_registry.synchronize_unless_running(*id, timestamp);
        }
    }

    /// Write a buffer to an address
    ///
    /// If the target is a component, the component will be advanced to the timestamp before the operation
    ///
    /// It is completely unspecified what parts of the buffer will be written if an error occurs midway through the operation
    #[inline]
    pub fn write<B: NumBytes + ?Sized>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        buffer: &B,
    ) -> Result<(), MemoryError> {
        if self.data.active_speculators.load(Ordering::Acquire) != 0 {
            self.notify_speculators(current_timestamp);
        }

        let page_table = self.data.get_write_table(&self.guard);
        let width_mask = self.data.width_mask;
        let buffer = buffer.as_ref();

        if let Some((id, destination)) =
            find_fast_write_target(address & width_mask, buffer.len(), width_mask, page_table)
        {
            // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
            unsafe {
                self.runtime
                    .memory_registry()
                    .write(id, destination, buffer);
            }

            return Ok(());
        }

        self.write_slow(address, current_timestamp, buffer)
    }

    #[cold]
    fn write_slow(
        &mut self,
        address: Address,
        current_timestamp: Period,
        buffer: &[u8],
    ) -> Result<(), MemoryError> {
        let page_table = self.data.get_write_table(&self.guard);

        for Chunk {
            address,
            page_table_slice,
            buffer: chunk_buffer,
        } in ChunkIter::new(address, self.data.width_mask, buffer, page_table)
        {
            visit_page_entries(
                address,
                chunk_buffer,
                page_table_slice,
                #[inline]
                |target, offset, adjusted| {
                    match target {
                        PageTableTarget::Memory {
                            offset: destination_start,
                            id,
                        } => {
                            let destination = destination_start + offset;

                            // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
                            unsafe {
                                self.runtime
                                    .memory_registry()
                                    .write(*id, destination, adjusted);
                            }
                        }
                        PageTableTarget::Component {
                            offset: destination_start,
                            id,
                        } => {
                            let destination = destination_start + offset;

                            virtual_memory_write(
                                *id,
                                current_timestamp,
                                destination,
                                self.data.id,
                                self.runtime,
                                adjusted,
                            )?;
                        }
                        PageTableTarget::ImmutableMemory(_) => unreachable!(),
                    }

                    Ok(())
                },
            )?;
        }

        Ok(())
    }

    /// Convenience method for writing a little endian value to an address
    ///
    /// Has the same behavior as [`write`](Self::write)
    #[inline]
    pub fn write_le_value<T: ToBytes>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        value: T,
    ) -> Result<(), MemoryError> {
        self.write(address, current_timestamp, &value.to_le_bytes())
    }

    /// Convenience method for writing a big endian value to an address
    ///
    /// Has the same behavior as [`write`](Self::write)
    #[inline]
    pub fn write_be_value<T: ToBytes>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        value: T,
    ) -> Result<(), MemoryError> {
        self.write(address, current_timestamp, &value.to_be_bytes())
    }
}

trait SplitableBuffer: Sized {
    fn empty() -> Self;
    fn split(self, mid: usize) -> (Self, Self);
    fn len(&self) -> usize;
}

impl SplitableBuffer for &[u8] {
    #[inline]
    fn empty() -> Self {
        &[]
    }

    #[inline]
    fn split(self, mid: usize) -> (Self, Self) {
        self.split_at(mid)
    }

    #[inline]
    fn len(&self) -> usize {
        <[_]>::len(self)
    }
}

impl SplitableBuffer for &mut [u8] {
    #[inline]
    fn empty() -> Self {
        &mut []
    }

    #[inline]
    fn split(self, mid: usize) -> (Self, Self) {
        self.split_at_mut(mid)
    }

    #[inline]
    fn len(&self) -> usize {
        <[_]>::len(self)
    }
}

struct Chunk<'a, BUFFER> {
    address: Address,
    buffer: BUFFER,
    page_table_slice: &'a [Arc<[PageTableEntry]>],
}

struct ChunkIter<'a, BUFFER> {
    address: Address,
    width_mask: usize,
    buffer: BUFFER,
    page_table: &'a PageTable,
}

impl<'a, BUFFER: SplitableBuffer> ChunkIter<'a, BUFFER> {
    #[inline]
    fn new(address: Address, width_mask: usize, buffer: BUFFER, page_table: &'a PageTable) -> Self {
        Self {
            address: address & width_mask,
            width_mask,
            buffer,
            page_table,
        }
    }
}

impl<'a, BUFFER: SplitableBuffer> Iterator for ChunkIter<'a, BUFFER> {
    type Item = Chunk<'a, BUFFER>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.buffer.len() == 0 {
            return None;
        }

        let max_to_width_boundary = self.width_mask - self.address;
        let chunk_len = if self.buffer.len() - 1 <= max_to_width_boundary {
            self.buffer.len()
        } else {
            max_to_width_boundary + 1
        };

        let buffer = std::mem::replace(&mut self.buffer, SplitableBuffer::empty());
        let (chunk_buffer, next_buffer) = buffer.split(chunk_len);
        self.buffer = next_buffer;

        let access_range = RangeInclusive::from_start_and_length(self.address, chunk_len);
        let page_range = (access_range.start / PAGE_SIZE)..=(access_range.last / PAGE_SIZE);

        let chunk = Chunk {
            address: self.address,
            // SAFETY: The start and end pages are bounded by the width mask, they fall into the table constructed by `commit`
            page_table_slice: unsafe { self.page_table.0.get_unchecked(page_range) },
            buffer: chunk_buffer,
        };

        self.address = (self.address + chunk_len) & self.width_mask;

        Some(chunk)
    }
}

enum FastReadTarget<'a> {
    Immutable(&'a [u8]),
    Memory { destination: Address, id: MemoryId },
}

#[inline]
fn find_fast_read_target(
    address: Address,
    length: usize,
    width_mask: Address,
    page_table: &PageTable,
) -> Option<FastReadTarget<'_>> {
    let last = address.checked_add(length.checked_sub(1)?)?;

    if last > width_mask || address / PAGE_SIZE != last / PAGE_SIZE {
        return None;
    }

    // SAFETY: The page is bounded by the width mask, it falls into the table constructed by `commit`
    let page = unsafe { page_table.0.get_unchecked(address / PAGE_SIZE) };
    let entry = page.iter().find(|entry| entry.range.last >= address)?;

    if entry.range.start <= address && entry.range.last >= last {
        let offset = address - entry.range.start;

        match &entry.target {
            PageTableTarget::ImmutableMemory(bytes) => {
                // SAFETY: `commit` ensures memory byte entries are the same size as the range they are assigned to
                Some(FastReadTarget::Immutable(unsafe {
                    bytes.get_unchecked(offset..offset + length)
                }))
            }
            PageTableTarget::Memory {
                offset: destination_start,
                id,
            } => Some(FastReadTarget::Memory {
                destination: destination_start + offset,
                id: *id,
            }),
            PageTableTarget::Component { .. } => None,
        }
    } else {
        None
    }
}

#[inline]
fn find_fast_write_target(
    address: Address,
    length: usize,
    width_mask: Address,
    page_table: &PageTable,
) -> Option<(MemoryId, Address)> {
    let last = address.checked_add(length.checked_sub(1)?)?;

    if last > width_mask || address / PAGE_SIZE != last / PAGE_SIZE {
        return None;
    }

    // SAFETY: The page is bounded by the width mask, it falls into the table constructed by `commit`
    let page = unsafe { page_table.0.get_unchecked(address / PAGE_SIZE) };
    let entry = page.iter().find(|entry| entry.range.last >= address)?;

    if entry.range.start <= address
        && entry.range.last >= last
        && let PageTableTarget::Memory {
            offset: destination_start,
            id,
        } = &entry.target
    {
        Some((*id, destination_start + (address - entry.range.start)))
    } else {
        None
    }
}

#[inline]
fn visit_page_entries<BUFFER: SplitableBuffer>(
    address: Address,
    buffer: BUFFER,
    page_table_slice: &[Arc<[PageTableEntry]>],
    mut callback: impl FnMut(&PageTableTarget, usize, BUFFER) -> Result<(), MemoryError>,
) -> Result<(), MemoryError> {
    let access_range = RangeInclusive::from_start_and_length(address, buffer.len());
    let mut remaining = buffer;

    'outer: for page in page_table_slice {
        for PageTableEntry {
            range: entry_assigned_range,
            target,
        } in page.iter()
        {
            let consumed = access_range.len() - remaining.len();
            let next_address = access_range.start + consumed;

            if entry_assigned_range.last < next_address {
                continue;
            }

            if entry_assigned_range.start > access_range.last {
                break;
            }

            let entry_access_range = entry_assigned_range.intersection(&access_range);
            let buffer_range = (entry_access_range.start - access_range.start)
                ..=(entry_access_range.last - access_range.start);

            let gap = buffer_range.start() - consumed;
            if gap > 0 {
                return Err(form_error(RangeInclusive::from_start_and_length(
                    next_address,
                    gap,
                )));
            }

            let offset = entry_access_range.start - entry_assigned_range.start;

            let (adjusted_buffer, rest) = remaining.split(buffer_range.len());
            remaining = rest;

            callback(target, offset, adjusted_buffer)?;

            if entry_access_range.last == access_range.last {
                break 'outer;
            }
        }
    }

    if remaining.len() > 0 {
        let consumed = access_range.len() - remaining.len();

        return Err(form_error(RangeInclusive::from_start_and_length(
            access_range.start + consumed,
            remaining.len(),
        )));
    }

    Ok(())
}

#[cold]
#[inline]
fn virtual_memory_read<const AVOID_SIDE_EFFECTS: bool>(
    id: ComponentId,
    timestamp: Period,
    latch_timestamp: Period,
    destination: usize,
    address_space_id: AddressSpaceId,
    runtime: &RuntimeHandle,
    buffer: &mut [u8],
) -> Result<(), MemoryError> {
    let can_settle = latch_timestamp > timestamp;

    runtime
        .component_registry()
        .interact_window_dyn(
            id,
            timestamp,
            latch_timestamp,
            #[inline]
            |component| match component.memory_read_window(
                destination,
                address_space_id,
                AVOID_SIDE_EFFECTS,
                ReadPhase::Assert,
                buffer,
            ) {
                Ok(Interaction::Settle(())) if can_settle => Interaction::Settle(buffer),
                Ok(_) => Interaction::Complete(Ok(())),
                Err(err) => Interaction::Complete(Err(err)),
            },
            #[inline]
            |component, buffer| {
                component
                    .memory_read_window(
                        destination,
                        address_space_id,
                        AVOID_SIDE_EFFECTS,
                        ReadPhase::Latch,
                        buffer,
                    )
                    .map(
                        #[inline]
                        |_| (),
                    )
            },
        )
        .unwrap()
}

#[cold]
#[inline]
fn virtual_memory_write(
    id: ComponentId,
    timestamp: Period,
    destination: usize,
    address_space_id: AddressSpaceId,
    runtime: &RuntimeHandle,
    buffer: &[u8],
) -> Result<(), MemoryError> {
    runtime
        .component_registry()
        .interact_dyn(
            id,
            timestamp,
            #[inline]
            |component| component.memory_write(destination, address_space_id, buffer),
        )
        .unwrap()
}

#[cold]
#[inline]
fn form_error(access_range: RangeInclusive<usize>) -> MemoryError {
    MemoryError(std::iter::once((access_range.into(), MemoryErrorType::OutOfBus)).collect())
}
