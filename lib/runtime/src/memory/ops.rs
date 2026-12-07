use std::{range::RangeInclusive, sync::Arc};

use fluxemu_math::range::{ContiguousRange, RangeIntersection};
use num::traits::{FromBytes, ToBytes, ops::bytes::NumBytes};

use super::AddressSpace;
use crate::{
    RuntimeHandle,
    component::{ComponentId, Interaction, ReadPhase},
    memory::{
        Address, AddressSpaceId, MemoryError, MemoryErrorType, PAGE_SIZE, PageTable,
        PageTableEntry, PageTableTarget,
    },
    scheduler::Period,
};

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
        } in ChunkIter::new(address, self.data.width_mask, buffer.as_mut(), page_table)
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
    pub fn read_le_value<T: FromBytes, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
    ) -> Result<T, MemoryError>
    where
        T::Bytes: Default,
    {
        let buffer =
            self.read_value_bytes::<T::Bytes, AVOID_SIDE_EFFECTS>(address, current_timestamp)?;
        Ok(T::from_le_bytes(&buffer))
    }

    /// Convenience method for reading a big endian value from an address
    ///
    /// Has the same behavior as [`read`](Self::read)
    #[inline]
    pub fn read_be_value<T: FromBytes, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
    ) -> Result<T, MemoryError>
    where
        T::Bytes: Default,
    {
        let buffer =
            self.read_value_bytes::<T::Bytes, AVOID_SIDE_EFFECTS>(address, current_timestamp)?;
        Ok(T::from_be_bytes(&buffer))
    }

    #[inline]
    fn read_value_bytes<BYTES: NumBytes + Default, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
    ) -> Result<BYTES, MemoryError> {
        let page_table = self.data.get_read_table(&self.guard);
        let width_mask = self.data.width_mask;
        let mut buffer = BYTES::default();

        if let Some((target, offset)) = find_covering_entry(
            address & width_mask,
            buffer.as_ref().len(),
            width_mask,
            page_table,
        ) {
            match target {
                PageTableTarget::ImmutableMemory(bytes) => {
                    let memory_range =
                        RangeInclusive::from_start_and_length(offset, buffer.as_ref().len());

                    // SAFETY: `commit` ensures memory byte entries are the same size as the range they are assigned to
                    buffer
                        .as_mut()
                        .copy_from_slice(unsafe { bytes.get_unchecked(memory_range) });

                    return Ok(buffer);
                }
                PageTableTarget::Memory {
                    offset: destination_start,
                    id,
                } => {
                    // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
                    unsafe {
                        self.runtime.memory_registry().read(
                            *id,
                            destination_start + offset,
                            buffer.as_mut(),
                        );
                    }

                    return Ok(buffer);
                }
                PageTableTarget::Component { .. } => {}
            }
        }

        self.read_value_bytes_slow::<BYTES, AVOID_SIDE_EFFECTS>(address, current_timestamp)
    }

    #[cold]
    #[inline]
    fn read_value_bytes_slow<BYTES: NumBytes + Default, const AVOID_SIDE_EFFECTS: bool>(
        &mut self,
        address: Address,
        current_timestamp: Period,
    ) -> Result<BYTES, MemoryError> {
        let mut buffer = BYTES::default();
        self.read::<_, AVOID_SIDE_EFFECTS>(address, current_timestamp, &mut buffer)?;
        Ok(buffer)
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
        let page_table = self.data.get_write_table(&self.guard);

        for Chunk {
            address,
            page_table_slice,
            buffer: chunk_buffer,
        } in ChunkIter::new(address, self.data.width_mask, buffer.as_ref(), page_table)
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
        self.write_value_bytes(address, current_timestamp, &value.to_le_bytes())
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
        self.write_value_bytes(address, current_timestamp, &value.to_be_bytes())
    }

    #[inline]
    fn write_value_bytes<B: NumBytes + ?Sized>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        buffer: &B,
    ) -> Result<(), MemoryError> {
        let page_table = self.data.get_write_table(&self.guard);
        let width_mask = self.data.width_mask;

        if let Some((
            PageTableTarget::Memory {
                offset: destination_start,
                id,
            },
            offset,
        )) = find_covering_entry(
            address & width_mask,
            buffer.as_ref().len(),
            width_mask,
            page_table,
        ) {
            // SAFETY: `commit` only creates memory entries for registered regions that fit within them, and the access lies within this entry
            unsafe {
                self.runtime.memory_registry().write(
                    *id,
                    destination_start + offset,
                    buffer.as_ref(),
                );
            }

            return Ok(());
        }

        self.write_value_bytes_slow(address, current_timestamp, buffer)
    }

    #[cold]
    #[inline]
    fn write_value_bytes_slow<B: NumBytes + ?Sized>(
        &mut self,
        address: Address,
        current_timestamp: Period,
        buffer: &B,
    ) -> Result<(), MemoryError> {
        self.write(address, current_timestamp, buffer)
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

#[inline]
fn find_covering_entry(
    address: Address,
    length: usize,
    width_mask: Address,
    page_table: &PageTable,
) -> Option<(&PageTableTarget, Address)> {
    let last = address.checked_add(length.checked_sub(1)?)?;

    if last > width_mask || address / PAGE_SIZE != last / PAGE_SIZE {
        return None;
    }

    // SAFETY: The page is bounded by the width mask, it falls into the table constructed by `commit`
    let page = unsafe { page_table.0.get_unchecked(address / PAGE_SIZE) };
    let entry = page.iter().find(|entry| entry.range.last >= address)?;

    (entry.range.start <= address && entry.range.last >= last)
        .then(|| (&entry.target, address - entry.range.start))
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
