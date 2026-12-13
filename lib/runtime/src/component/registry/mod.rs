use std::{
    any::Any,
    borrow::Cow,
    cell::UnsafeCell,
    collections::HashMap,
    fmt::Debug,
    ops::{Deref, DerefMut},
    sync::{Arc, Condvar, Mutex},
};

use rustc_hash::FxBuildHasher;

use crate::{
    DispatchGuard, RuntimeHandle,
    component::{
        Component, ComponentHandle, ComponentId,
        registry::handle::{ComponentSlot, MutableData},
    },
    path::{ComponentPath, ResourcePath},
    persistence::{ComponentCodec, ComponentRecord, SnapshotError, TaskRecord},
    scheduler::{Context, Period, acts_before, earliest_acting_stop_time, task::Mode},
};

mod handle;
pub(crate) use handle::{ComponentCheckpoint, TaskEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interaction<T, S = ()> {
    /// The interaction is complete and no settling to the end timestamp is required
    Complete(T),
    /// Settle the component to the end timestamp and invoke the completion callback
    Settle(S),
}

#[derive(Debug)]
struct GlobalComponentMetadata {
    id: ComponentId,
    codec: ComponentCodec,
}

#[derive(Debug, Default)]
struct GlobalState {
    global_component_store: HashMap<ComponentId, ComponentSlot, FxBuildHasher>,
    component_condvars: HashMap<ComponentId, Arc<Condvar>, FxBuildHasher>,
}

#[derive(Debug, Default)]
/// The store for components
pub(crate) struct ComponentRegistryData {
    state: Mutex<GlobalState>,
    metadata: HashMap<ComponentPath, GlobalComponentMetadata, FxBuildHasher>,
    next_component_id: u16,
}

impl ComponentRegistryData {
    pub(crate) fn required_local_store_size(&self) -> usize {
        self.next_component_id as usize
    }

    pub fn insert_component<C: Component>(
        &mut self,
        path: ComponentPath,
        component: C,
        tasks: impl IntoIterator<Item = (Cow<'static, str>, TaskEntry)>,
    ) -> ComponentId {
        assert!(
            !self.metadata.contains_key(&path),
            "Component with the path {path} already exists"
        );

        let id = ComponentId(self.next_component_id);
        self.next_component_id = self
            .next_component_id
            .checked_add(1)
            .expect("Too many components");

        self.state.get_mut().unwrap().global_component_store.insert(
            id,
            ComponentSlot {
                data: Some(MutableData {
                    component: Box::new(component),
                    tasks: tasks.into_iter().collect(),
                    checkpoint: None,
                }),
                path: path.clone(),
            },
        );

        self.metadata.insert(
            path,
            GlobalComponentMetadata {
                id,
                codec: ComponentCodec::new::<C>(),
            },
        );

        id
    }
}

/// A registry to interact with components participating in the machine it borrows from
///
/// It has ID and Path based lookup, and cross thread concurrency with automatic synchronization
#[derive(Debug, Clone, Copy)]
pub struct ComponentRegistry<'a> {
    runtime: &'a RuntimeHandle,
}

impl<'a> ComponentRegistry<'a> {
    #[inline]
    pub(crate) fn new(runtime: &'a RuntimeHandle) -> Self {
        Self { runtime }
    }

    #[inline]
    fn data(&self) -> &ComponentRegistryData {
        &self.runtime.machine().component_registry_data
    }

    #[inline]
    fn local_data(&self) -> &UnsafeCell<LocalComponentRegistryData> {
        &self.runtime.local_data().component_registry_data
    }

    /// The interaction is performed the exact same way as [`interact_dyn`](Self::interact_dyn), except it downcasts the component to `C` before calling the callback.
    ///
    /// Prefer this if you are a component author and you need to directly interact with another component
    #[inline]
    pub fn interact<'b, C: Component, T>(
        &'b self,
        id: impl Into<ComponentIdentifier<'b>>,
        target_timestamp: Period,
        callback: impl FnOnce(&mut C) -> T,
    ) -> Option<T> {
        self.interact_dyn(
            id,
            target_timestamp,
            #[inline]
            |component| {
                let component = (component as &mut dyn Any).downcast_mut::<C>().unwrap();

                callback(component)
            },
        )
    }

    #[inline]
    pub fn interact_handle<T: ?Sized, R>(
        &self,
        handle: &ComponentHandle<T>,
        target_timestamp: Period,
        callback: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        self.interact_dyn(
            handle,
            target_timestamp,
            #[inline]
            |component| callback(handle.cast(component)),
        )
    }

    /// # Safety
    ///
    /// The ID must be valid for the registry instance.
    #[inline]
    pub(crate) unsafe fn interact_dyn_id_unchecked<T>(
        &self,
        id: ComponentId,
        target_timestamp: Period,
        callback: impl FnOnce(&mut dyn Component) -> T,
    ) -> T {
        self.synchronize_component(id, target_timestamp);

        let mut data = self.take_component_data(id);
        self.commit_checkpoint(&mut data);
        let _guard = DispatchGuard::enter(id, target_timestamp);

        callback(data.component.as_mut())
    }

    #[inline]
    pub fn interact_window<'b, C: Component, S, T>(
        &'b self,
        id: impl Into<ComponentIdentifier<'b>>,
        start_timestamp: Period,
        end_timestamp: Period,
        start: impl FnOnce(&mut C) -> Interaction<T, S>,
        finish: impl FnOnce(&mut C, S) -> T,
    ) -> Option<T> {
        self.interact_window_dyn(
            id,
            start_timestamp,
            end_timestamp,
            #[inline]
            |component| {
                let component = (component as &mut dyn Any).downcast_mut::<C>().unwrap();

                start(component)
            },
            #[inline]
            |component, state| {
                let component = (component as &mut dyn Any).downcast_mut::<C>().unwrap();

                finish(component, state)
            },
        )
    }

    #[inline]
    pub fn interact_window_handle<C: ?Sized, S, T>(
        &self,
        handle: &ComponentHandle<C>,
        start_timestamp: Period,
        end_timestamp: Period,
        start: impl FnOnce(&mut C) -> Interaction<T, S>,
        finish: impl FnOnce(&mut C, S) -> T,
    ) -> Option<T> {
        self.interact_window_dyn(
            handle,
            start_timestamp,
            end_timestamp,
            #[inline]
            |component| start(handle.cast(component)),
            #[inline]
            |component, state| finish(handle.cast(component), state),
        )
    }

    #[inline]
    pub fn interact_window_dyn<'b, S, T>(
        &'b self,
        id: impl Into<ComponentIdentifier<'b>>,
        start_timestamp: Period,
        end_timestamp: Period,
        start: impl FnOnce(&mut dyn Component) -> Interaction<T, S>,
        finish: impl FnOnce(&mut dyn Component, S) -> T,
    ) -> Option<T> {
        let id = self.convert_identifier(id)?;

        self.synchronize_component(id, start_timestamp);

        let interaction = {
            let mut data = self.take_component_data(id);
            self.commit_checkpoint(&mut data);
            let _guard = DispatchGuard::enter(id, start_timestamp);

            start(data.component.as_mut())
        };

        let result = match interaction {
            Interaction::Complete(result) => result,
            Interaction::Settle(state) => {
                let finish_timestamp = if end_timestamp > start_timestamp {
                    self.settle_component(id, end_timestamp);
                    end_timestamp
                } else {
                    start_timestamp
                };

                let mut data = self.take_component_data(id);
                self.commit_checkpoint(&mut data);
                let _guard = DispatchGuard::enter(id, finish_timestamp);

                finish(data.component.as_mut(), state)
            }
        };

        Some(result)
    }

    pub(crate) fn ensure_task_queued(&self, path: &ResourcePath, consumed_deadline: Period) {
        let Some(id) = path
            .parent()
            .and_then(|parent| self.data().metadata.get(parent))
            .map(|metadata| metadata.id)
        else {
            return;
        };

        let mut data = self.take_component_data(id);

        if let Some(entry) = data.tasks.get_mut(path.name())
            && entry.last_requeued_deadline <= consumed_deadline
        {
            let next_deadline =
                earliest_acting_stop_time(entry.current_timestamp, entry.required_next_allocation);

            self.runtime
                .machine()
                .scheduler
                .queue
                .reschedule_task(path.clone(), next_deadline);

            entry.last_requeued_deadline = next_deadline;
        }
    }

    fn settle_component(&self, id: ComponentId, latch_timestamp: Period) {
        let path = {
            let store = unsafe { &mut *self.local_data().get() };

            self.fetch_or_acquire_component(id, store).path.clone()
        };
        let queue = &self.runtime.machine().scheduler.queue;

        loop {
            let next_event = queue
                .next_event_deadline_for(&path)
                .filter(|deadline| *deadline <= latch_timestamp);

            let stop_timestamp = next_event.unwrap_or(latch_timestamp);
            self.run_tasks_isolated(id, &path, stop_timestamp);

            if queue
                .next_event_deadline_for(&path)
                .is_some_and(|deadline| deadline < stop_timestamp)
            {
                continue;
            }

            let Some(deadline) = next_event else {
                break;
            };

            if let Some(event) = queue.take_event_for(&path, deadline) {
                let mut data = self.take_component_data(id);
                self.rollback_or_commit_checkpoint(&mut data, &path, deadline);
                let _guard = DispatchGuard::enter(id, deadline);

                data.component.handle_event(event);
            }
        }
    }

    fn run_tasks_isolated(&self, id: ComponentId, path: &ComponentPath, target_timestamp: Period) {
        let mut data = self.take_component_data(id);
        self.rollback_or_commit_checkpoint(&mut data, path, target_timestamp);
        let data_mut = &mut *data;

        for (name, entry) in &mut data_mut.tasks {
            if acts_before(
                entry.current_timestamp,
                entry.required_next_allocation,
                target_timestamp,
            ) {
                let guard = DispatchGuard::enter(id, entry.current_timestamp);

                let mut context = Context {
                    runtime: self.runtime,
                    task_name: name.clone(),
                    current_timestamp: &mut entry.current_timestamp,
                    target_timestamp,
                    required_next_allocation: &mut entry.required_next_allocation,
                    last_requeued_deadline: entry.last_requeued_deadline,
                    hazard_until: &mut entry.hazard_until,
                    checkpoint: &mut data_mut.checkpoint,
                    isolated: Some(path),
                };

                entry.task.run(data_mut.component.as_mut(), &mut context);
                drop(guard);

                assert_ne!(
                    entry.required_next_allocation,
                    Period::ZERO,
                    "Task attempted to allocate zero time"
                );
            }
        }
    }

    #[inline]
    fn commit_checkpoint(&self, data: &mut MutableData) {
        if let Some(checkpoint) = &mut data.checkpoint
            && checkpoint.active
        {
            checkpoint.release_speculators(self.runtime);
            checkpoint.active = false;
        }
    }

    fn rollback_or_commit_checkpoint(
        &self,
        data: &mut MutableData,
        path: &ComponentPath,
        target_timestamp: Period,
    ) {
        let Some(checkpoint) = &mut data.checkpoint else {
            return;
        };

        if !checkpoint.active {
            return;
        }

        if target_timestamp <= checkpoint.speculative_until {
            checkpoint.release_speculators(self.runtime);

            if let Some(codec) = self.codec(path) {
                (codec.restore_checkpoint)(data.component.as_mut(), &mut checkpoint.state);
                data.component.state_restored();
            }

            if let Some(entry) = data.tasks.get_mut(checkpoint.task_name.as_ref()) {
                entry.current_timestamp = checkpoint.timing.current_timestamp;
                entry.required_next_allocation = checkpoint.timing.required_next_allocation;
                entry.last_requeued_deadline = checkpoint.timing.last_requeued_deadline;
                entry.hazard_until = Some(target_timestamp);
            }

            checkpoint.active = false;
        } else {
            checkpoint.release_speculators(self.runtime);
            checkpoint.active = false;
        }
    }

    /// Advance a component to the timestamp, unless this thread is already running it further up the call stack
    pub(crate) fn synchronize_unless_running(&self, id: ComponentId, target_timestamp: Period) {
        let store = unsafe { &mut *self.local_data().get() };

        if store
            .get_slot(id)
            .as_ref()
            .is_some_and(|handle| handle.data.is_none())
        {
            return;
        }

        // SAFETY: Component IDs stored by the runtime are always valid for the registry
        unsafe { self.interact_dyn_id_unchecked(id, target_timestamp, |_| {}) };
    }

    /// Interact with a component by its ID or path via a closure, returning the output of that closure if the component could be found
    ///
    /// If the component has not yet reached the timestamp given, it will be caught up to it before the interaction occurs.
    /// Components are cached in a thread local store, meaning that repeated interactions with the same component are very cheap.
    ///
    /// # Concurrent interaction behavior
    ///
    /// This function will automatically block when another thread has the component in its per thread store, until it is released.
    ///
    /// Additionally, right before this function blocks, it is guaranteed to return the non-borrowed components in the local store to the global store.
    #[inline]
    pub fn interact_dyn<'b, T>(
        &'b self,
        id: impl Into<ComponentIdentifier<'b>>,
        target_timestamp: Period,
        callback: impl FnOnce(&mut dyn Component) -> T,
    ) -> Option<T> {
        let id = self.convert_identifier(id)?;

        // SAFETY: convert_identifier validates the ID, returning None if it isn't within the local store size
        Some(unsafe { self.interact_dyn_id_unchecked(id, target_timestamp, callback) })
    }

    #[inline]
    fn convert_identifier<'b>(
        &self,
        id: impl Into<ComponentIdentifier<'b>>,
    ) -> Option<ComponentId> {
        match id.into() {
            ComponentIdentifier::Id(id) => {
                if (id.0 as usize) < self.data().required_local_store_size() {
                    Some(id)
                } else {
                    None
                }
            }
            ComponentIdentifier::Path(path) => Some(self.data().metadata.get(path)?.id),
        }
    }

    fn synchronize_component(&self, id: ComponentId, target_timestamp: Period) {
        loop {
            let (data, path) = {
                let store = unsafe { &mut *self.local_data().get() };
                let handle = self.fetch_or_acquire_component(id, store);

                (
                    handle.data.take().expect("Reentrant task detected"),
                    handle.path.clone(),
                )
            };

            let mut data = ComponentDataGuard {
                registry: self,
                id,
                data: Some(data),
            };

            if data.tasks.is_empty() {
                return;
            }

            self.rollback_or_commit_checkpoint(&mut data, &path, target_timestamp);

            let mut earliest_hazard = Period::MAX;
            let mut any_incomplete = false;

            let data_mut = &mut *data;
            for (name, entry) in &mut data_mut.tasks {
                // Attempt to allocate time for the task
                if acts_before(
                    entry.current_timestamp,
                    entry.required_next_allocation,
                    target_timestamp,
                ) {
                    let guard = DispatchGuard::enter(id, entry.current_timestamp);

                    let mut context = Context {
                        runtime: self.runtime,
                        task_name: name.clone(),
                        current_timestamp: &mut entry.current_timestamp,
                        target_timestamp,
                        required_next_allocation: &mut entry.required_next_allocation,
                        last_requeued_deadline: entry.last_requeued_deadline,
                        hazard_until: &mut entry.hazard_until,
                        checkpoint: &mut data_mut.checkpoint,
                        isolated: None,
                    };

                    // Run task
                    entry.task.run(data_mut.component.as_mut(), &mut context);
                    drop(guard);

                    // Ensure the requested time allocation was not meaningless
                    assert_ne!(
                        entry.required_next_allocation,
                        Period::ZERO,
                        "Task attempted to allocate zero time"
                    );

                    // If the task could still have acted before the target, that means it yielded
                    //
                    // Check for any items in the queue
                    if acts_before(
                        entry.current_timestamp,
                        entry.required_next_allocation,
                        target_timestamp,
                    ) && let Some(blocking_deadline) =
                        self.runtime.machine().scheduler.queue.next_deadline()
                        && blocking_deadline <= target_timestamp
                    {
                        any_incomplete = true;

                        if !acts_before(
                            entry.current_timestamp,
                            entry.required_next_allocation,
                            blocking_deadline,
                        ) {
                            earliest_hazard = earliest_hazard.min(blocking_deadline);
                        }
                    }

                    // If it's an Always task, requeue it
                    if entry.mode == Mode::Always {
                        let next_deadline = earliest_acting_stop_time(
                            entry.current_timestamp,
                            entry.required_next_allocation,
                        );

                        if next_deadline > target_timestamp
                            && entry.last_requeued_deadline != next_deadline
                        {
                            let path = path.clone().into_resource(name.clone()).unwrap();

                            self.runtime
                                .machine()
                                .scheduler
                                .queue
                                .reschedule_task(path, next_deadline);

                            entry.last_requeued_deadline = next_deadline;
                        }
                    }
                }
            }

            drop(data);

            if !any_incomplete {
                break;
            }

            if earliest_hazard != Period::MAX {
                self.runtime
                    .machine()
                    .scheduler
                    .queue
                    .handle_deadlines_until(earliest_hazard, *self);
            }
        }
    }

    #[inline]
    fn take_component_data(&self, id: ComponentId) -> ComponentDataGuard<'a, '_> {
        let data = {
            let store = unsafe { &mut *self.local_data().get() };

            self.fetch_or_acquire_component(id, store)
                .data
                .take()
                .expect("Component is reentrant on itself")
        };

        ComponentDataGuard {
            registry: self,
            id,
            data: Some(data),
        }
    }

    #[inline]
    fn return_data(&self, id: ComponentId, data: MutableData) {
        let store = unsafe { &mut *self.local_data().get() };

        store.get_slot(id).as_mut().unwrap().data = Some(data);
    }

    #[inline]
    fn fetch_or_acquire_component<'b>(
        &self,
        id: ComponentId,
        local_data: &'b mut LocalComponentRegistryData,
    ) -> &'b mut ComponentSlot {
        if local_data.get_slot(id).is_some() {
            let component_handle = local_data.get_slot(id);

            component_handle.as_mut().unwrap()
        } else {
            self.acquire_component_from_global_store(id, local_data)
        }
    }

    #[cold]
    fn acquire_component_from_global_store<'b>(
        &self,
        id: ComponentId,
        local_data: &'b mut LocalComponentRegistryData,
    ) -> &'b mut ComponentSlot {
        let mut sync_state_guard = self.data().state.lock().unwrap();

        loop {
            let Some(handle) = sync_state_guard.global_component_store.remove(&id) else {
                // Give components back so others can potentially access them
                self.release_all_inner(&mut sync_state_guard, local_data);

                // SAFETY: Memory slices never outlive a single memory operation, which cannot contain a component acquisition
                unsafe { self.runtime.memory_registry().release_all() };

                // Get condvar
                let condvar = sync_state_guard
                    .component_condvars
                    .entry(id)
                    .or_default()
                    .clone();

                // Wait for someone to give up that component
                sync_state_guard = condvar.wait(sync_state_guard).unwrap();

                // Try again until we can acquire that component
                continue;
            };

            let slot = local_data.get_slot(id);
            *slot = Some(handle);

            return slot.as_mut().unwrap();
        }
    }

    pub(crate) unsafe fn release_all(&self) {
        let mut sync_state_guard = self.data().state.lock().unwrap();
        let local_data = unsafe { &mut *self.local_data().get() };

        self.release_all_inner(&mut sync_state_guard, local_data);
    }

    /// Release all components currently available for releasing
    fn release_all_inner(
        &self,
        sync_state: &mut GlobalState,
        local_data: &mut LocalComponentRegistryData,
    ) {
        for (id, slot) in local_data.iter_mut() {
            // Check if the slot is occupied and the handle isn't borrowed
            if let Some(handle) = slot
                && handle.data.is_some()
            {
                let handle = slot.take().unwrap();

                if sync_state
                    .global_component_store
                    .insert(id, handle)
                    .is_some()
                {
                    panic!("Component shadowed by another component");
                }

                let Some(condvar) = sync_state.component_condvars.get(&id) else {
                    continue;
                };

                // Notify one lucky thread!
                condvar.notify_one();
            }
        }
    }

    pub(crate) fn id_for_path(&self, path: &ComponentPath) -> Option<ComponentId> {
        Some(self.data().metadata.get(path)?.id)
    }

    pub(crate) fn sorted_paths(&self) -> Vec<&'a ComponentPath> {
        let mut paths: Vec<_> = self
            .runtime
            .machine()
            .component_registry_data
            .metadata
            .keys()
            .collect();
        paths.sort_unstable();

        paths
    }

    pub(crate) fn codec(&self, path: &ComponentPath) -> Option<&'a ComponentCodec> {
        self.runtime
            .machine()
            .component_registry_data
            .metadata
            .get(path)
            .map(|metadata| &metadata.codec)
    }

    pub fn store_component<'b>(
        &'b self,
        path: &'b ComponentPath,
        output: &mut Vec<u8>,
    ) -> Result<(), SnapshotError> {
        let (id, codec) = self.lookup(path)?;
        let data = self.take_component_data(id);

        let mut tasks: Vec<_> = data
            .tasks
            .iter()
            .map(|(name, entry)| {
                (
                    name.as_ref(),
                    TaskRecord {
                        current_timestamp: entry.current_timestamp,
                        required_next_allocation: entry.required_next_allocation,
                    },
                )
            })
            .collect();
        tasks.sort_unstable_by_key(|(name, _)| *name);

        rmp_serde::encode::write(output, &(codec.snapshot_version, tasks))?;

        (codec.store_snapshot)(data.component.as_ref(), output)
    }

    pub fn load_component<'b>(
        &'b self,
        path: &'b ComponentPath,
        record: &[u8],
    ) -> Result<(), SnapshotError> {
        self.validate_component(path, record)?;
        self.load_component_state(path, record)?;

        self.interact_dyn(path, Period::ZERO, |component| component.state_restored());

        Ok(())
    }

    pub(crate) fn has_save(&self, path: &ComponentPath) -> bool {
        self.codec(path).is_some_and(|codec| codec.has_save)
    }

    pub(crate) fn store_component_save(
        &self,
        path: &ComponentPath,
        output: &mut Vec<u8>,
    ) -> Result<(), SnapshotError> {
        let (id, codec) = self.lookup(path)?;
        let data = self.take_component_data(id);

        let tasks: [(&str, TaskRecord); 0] = [];
        rmp_serde::encode::write(output, &(codec.save_version, tasks))?;

        (codec.store_save)(data.component.as_ref(), output)
    }

    pub(crate) fn load_component_save(
        &self,
        path: &ComponentPath,
        record: &[u8],
    ) -> Result<(), SnapshotError> {
        let (id, codec) = self.lookup(path)?;
        let (record, section) = ComponentRecord::parse(record)?;
        let mut data = self.take_component_data(id);

        (codec.load_save)(data.component.as_mut(), record.section_version, section)
    }

    pub(crate) fn validate_component(
        &self,
        path: &ComponentPath,
        record: &[u8],
    ) -> Result<(), SnapshotError> {
        let (id, codec) = self.lookup(path)?;
        let (record, _) = ComponentRecord::parse(record)?;

        if record.section_version != codec.snapshot_version {
            return Err(SnapshotError::VersionMismatch {
                path: path.clone(),
                expected: codec.snapshot_version,
                found: record.section_version,
            });
        }

        let store = unsafe { &mut *self.local_data().get() };
        let data = self
            .fetch_or_acquire_component(id, store)
            .data
            .as_ref()
            .expect("Component is reentrant on itself");

        let tasks_match = record.tasks.len() == data.tasks.len()
            && record
                .tasks
                .iter()
                .all(|(name, _)| data.tasks.contains_key(name.as_str()));

        if !tasks_match {
            return Err(SnapshotError::TaskMismatch(path.clone()));
        }

        Ok(())
    }

    pub(crate) fn load_component_state(
        &self,
        path: &ComponentPath,
        record: &[u8],
    ) -> Result<(), SnapshotError> {
        let (id, codec) = self.lookup(path)?;
        let (record, section) = ComponentRecord::parse(record)?;
        let mut data = self.take_component_data(id);

        if let Some(checkpoint) = &mut data.checkpoint {
            checkpoint.release_speculators(self.runtime);
            checkpoint.active = false;
        }

        (codec.load_snapshot)(data.component.as_mut(), record.section_version, section)?;

        for (name, timing) in record.tasks {
            let entry = data.tasks.get_mut(name.as_str()).unwrap();

            entry.current_timestamp = timing.current_timestamp;
            entry.required_next_allocation = timing.required_next_allocation;
            entry.hazard_until = None;
        }

        Ok(())
    }

    pub(crate) fn restore_requeued_deadlines(&self, deadlines: &HashMap<ResourcePath, Period>) {
        for path in self.sorted_paths() {
            let Some(id) = self.id_for_path(path) else {
                continue;
            };

            let mut data = self.take_component_data(id);

            for (name, entry) in &mut data.tasks {
                let task_path = path.clone().into_resource(name.clone()).unwrap();

                entry.last_requeued_deadline =
                    deadlines.get(&task_path).copied().unwrap_or(Period::ZERO);
            }
        }
    }

    fn lookup(
        &self,
        path: &ComponentPath,
    ) -> Result<(ComponentId, &'a ComponentCodec), SnapshotError> {
        let metadata = self
            .runtime
            .machine()
            .component_registry_data
            .metadata
            .get(path)
            .ok_or_else(|| SnapshotError::UnknownComponent(path.clone()))?;

        Ok((metadata.id, &metadata.codec))
    }
}

/// An identifier for a component, either by its ID or path.
pub enum ComponentIdentifier<'a> {
    /// ID
    Id(ComponentId),
    /// Path
    Path(&'a ComponentPath),
}

impl<'a> From<&'a ComponentPath> for ComponentIdentifier<'a> {
    fn from(path: &'a ComponentPath) -> Self {
        ComponentIdentifier::Path(path)
    }
}

impl From<ComponentId> for ComponentIdentifier<'_> {
    fn from(id: ComponentId) -> Self {
        ComponentIdentifier::Id(id)
    }
}

#[derive(Debug)]
pub(crate) struct LocalComponentRegistryData(Vec<Option<ComponentSlot>>);

impl LocalComponentRegistryData {
    pub fn new(registry_data: &ComponentRegistryData) -> Self {
        LocalComponentRegistryData(Vec::from_iter(
            std::iter::repeat_with(|| None).take(registry_data.required_local_store_size()),
        ))
    }

    #[inline]
    fn get_slot(&mut self, id: ComponentId) -> &mut Option<ComponentSlot> {
        debug_assert!(id.0 < self.0.len() as u16);

        // SAFETY:
        //  All ids are validated against required_local_store_size in convert_identifier before this function
        //  Component store has a static size
        unsafe { self.0.get_unchecked_mut(id.0 as usize) }
    }

    #[inline]
    fn iter_mut(&mut self) -> impl Iterator<Item = (ComponentId, &mut Option<ComponentSlot>)> {
        self.0
            .iter_mut()
            .enumerate()
            .map(|(id, component_handle)| (ComponentId(id as u16), component_handle))
    }
}

struct ComponentDataGuard<'a, 'b> {
    registry: &'b ComponentRegistry<'a>,
    id: ComponentId,
    data: Option<MutableData>,
}

impl Deref for ComponentDataGuard<'_, '_> {
    type Target = MutableData;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.data.as_ref().unwrap()
    }
}

impl DerefMut for ComponentDataGuard<'_, '_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.data.as_mut().unwrap()
    }
}

impl Drop for ComponentDataGuard<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        if let Some(data) = self.data.take() {
            self.registry.return_data(self.id, data);
        }
    }
}
