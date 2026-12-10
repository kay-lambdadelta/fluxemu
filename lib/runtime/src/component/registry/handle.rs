use std::{borrow::Cow, collections::HashMap, sync::atomic::Ordering};

use crate::{
    ComponentPath, RuntimeHandle,
    component::Component,
    memory::AddressSpaceId,
    persistence::{InMemoryState, TaskTiming},
    scheduler::{
        Period,
        task::{DynTask, Mode, Task},
    },
};

#[derive(Debug)]
pub struct ComponentSlot {
    pub data: Option<MutableData>,
    pub path: ComponentPath,
}

#[derive(Debug)]
pub(crate) struct ComponentCheckpoint {
    pub state: Option<Box<dyn InMemoryState>>,
    pub active: bool,
    pub task_name: Cow<'static, str>,
    pub timing: TaskTiming,
    pub speculative_until: Period,
    pub touched_address_spaces: Vec<AddressSpaceId>,
}

impl ComponentCheckpoint {
    pub(crate) fn new() -> Self {
        Self {
            state: None,
            active: false,
            task_name: Cow::Borrowed(""),
            timing: TaskTiming {
                current_timestamp: Period::ZERO,
                required_next_allocation: Period::ZERO,
                last_requeued_deadline: Period::ZERO,
            },
            speculative_until: Period::ZERO,
            touched_address_spaces: Vec::new(),
        }
    }

    pub(crate) fn release_speculators(&mut self, runtime: &RuntimeHandle) {
        let address_spaces = &runtime.machine().address_spaces;
        for id in self.touched_address_spaces.drain(..) {
            if let Some(space) = address_spaces.get(&id) {
                space.active_speculators.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

#[derive(Debug)]
pub struct MutableData {
    pub component: Box<dyn Component>,
    pub tasks: HashMap<Cow<'static, str>, TaskEntry>,
    pub(crate) checkpoint: Option<ComponentCheckpoint>,
}

#[derive(Debug)]
pub struct TaskEntry {
    /// The timestamp the task is currently at
    pub(crate) current_timestamp: Period,
    /// The timestamp the task requires to be allocated next in order to continue
    pub(crate) required_next_allocation: Period,
    /// For checks if requeuing needs to occur
    pub(crate) last_requeued_deadline: Period,
    /// Keeps the task in single-cycle mode until this timestamp after a rollback or abort
    pub(crate) hazard_until: Option<Period>,
    pub(super) mode: Mode,
    pub(super) task: Box<dyn DynTask>,
}

impl TaskEntry {
    pub fn new(mode: Mode, task: impl Task) -> Self {
        Self {
            current_timestamp: Period::ZERO,
            required_next_allocation: Period::ZERO,
            last_requeued_deadline: Period::ZERO,
            hazard_until: None,
            mode,
            task: Box::new(task),
        }
    }
}
