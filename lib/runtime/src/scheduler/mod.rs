use std::{fmt::Debug, sync::Mutex};

use fixed::{FixedU128, types::extra::U64};

use crate::{
    ComponentPath, DispatchGuard, RuntimeHandle,
    component::ComponentRegistry,
    scheduler::queue::{Generation, PreemptionSignal, Queue},
};

pub mod event;
pub(crate) mod queue;
pub mod task;

#[derive(Debug, Default)]
pub struct Scheduler {
    pub queue: Queue,
    safe_advance_timestamp: Mutex<Period>,
    start_time: Period,
}

impl Scheduler {
    pub fn safe_advance_timestamp(&self) -> Period {
        *self.safe_advance_timestamp.lock().unwrap()
    }

    pub(crate) fn set_safe_advance_timestamp(&self, timestamp: Period) {
        *self.safe_advance_timestamp.lock().unwrap() = timestamp;
    }

    pub fn start_time(&self) -> Period {
        self.start_time
    }

    pub fn run(&self, component_registry: ComponentRegistry<'_>, allocated_time: Period) {
        let target = self.safe_advance_timestamp() + allocated_time;

        self.queue
            .handle_deadlines_until(target, component_registry);

        let mut safe_advance_timestamp = self.safe_advance_timestamp.lock().unwrap();
        *safe_advance_timestamp = (*safe_advance_timestamp).max(target);
    }
}

/// Type representing a period, or an inverse frequency, as a [Q64.64](https://en.wikipedia.org/wiki/Q_(number_format))
pub type Period = FixedU128<U64>;

/// Context to begin the synchronization process
#[derive(Debug)]
pub struct Context<'a> {
    pub(crate) runtime: &'a RuntimeHandle,
    pub(crate) target_timestamp: Period,
    pub(crate) current_timestamp: &'a mut Period,
    pub(crate) required_next_allocation: &'a mut Period,
    pub(crate) isolated: Option<&'a ComponentPath>,
}

impl<'a> Context<'a> {
    #[inline]
    pub fn runtime(&self) -> &'a RuntimeHandle {
        self.runtime
    }

    /// Create an iterator that continuously allocates an amount of time represented by period until either the target timestamp is reached
    /// or the runtime preempts the task
    #[inline]
    pub fn quanta_allocator<'b>(&'b mut self, period: Period) -> QuantaAllocator<'b, 'a> {
        let preemption_signal = self.runtime.machine().scheduler.queue.preemption_signal();
        let last_seen_generation = preemption_signal.generation();
        let current_timestamp = *self.current_timestamp;
        let half_period = period / 2;
        let budget = rebudget(self, u32::MAX, current_timestamp, period);

        QuantaAllocator {
            period,
            half_period,
            current_midpoint: current_timestamp.wrapping_add(half_period),
            budget,
            last_seen_generation,
            quantum_in_progress: false,
            preemption_signal,
            context: self,
        }
    }
}

/// Helper iterator to continuously allocate a period until the time budget is exhausted
#[must_use = "The cooperative scheduler needs your task to allocate time to advance"]
pub struct QuantaAllocator<'b, 'a> {
    period: Period,
    half_period: Period,
    current_midpoint: Period,
    budget: u32,
    last_seen_generation: Generation,
    quantum_in_progress: bool,
    preemption_signal: &'a PreemptionSignal,
    context: &'b mut Context<'a>,
}

#[inline]
pub(crate) fn acts_before(current_timestamp: Period, period: Period, stop_time: Period) -> bool {
    current_timestamp + period / 2 < stop_time
}

#[inline]
fn quanta_acting_before(current_timestamp: Period, period: Period, stop_time: Period) -> u32 {
    let half_period = period / 2;
    let delta = stop_time.saturating_sub(current_timestamp);

    if delta <= half_period {
        return 0;
    }

    let rem = delta - half_period - Period::DELTA;
    if rem < period {
        return 1;
    }

    (rem.to_bits() / period.to_bits())
        .saturating_add(1)
        .min(u128::from(u32::MAX)) as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quantum {
    midpoint: Period,
    period: Period,
    half_period: Period,
}

impl Quantum {
    #[inline]
    pub fn start(&self) -> Period {
        self.midpoint.wrapping_sub(self.half_period)
    }

    #[inline]
    pub fn end(&self) -> Period {
        self.start() + self.period
    }

    #[inline]
    pub fn period(&self) -> Period {
        self.period
    }

    #[inline]
    pub fn midpoint(&self) -> Period {
        self.midpoint
    }
}

impl Iterator for QuantaAllocator<'_, '_> {
    type Item = Quantum;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let finished_quantum = core::mem::take(&mut self.quantum_in_progress);
        if finished_quantum {
            self.current_midpoint = self.current_midpoint.wrapping_add(self.period);
        }

        let current_generation = self.preemption_signal.generation();
        if current_generation != self.last_seen_generation {
            self.last_seen_generation = current_generation;
            self.budget = rebudget(
                self.context,
                self.budget,
                self.current_timestamp(),
                self.period,
            );
        }

        if self.budget != 0 {
            self.budget -= 1;
        } else {
            std::hint::cold_path();

            let current_timestamp = self.current_timestamp();
            self.write_back(current_timestamp);
            if finished_quantum {
                DispatchGuard::advance(current_timestamp);
            }

            return None;
        }

        self.quantum_in_progress = true;
        let midpoint = self.current_midpoint;
        DispatchGuard::advance(midpoint);

        Some(Quantum {
            midpoint,
            period: self.period,
            half_period: self.half_period,
        })
    }
}

impl Drop for QuantaAllocator<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        if core::mem::take(&mut self.quantum_in_progress) {
            self.current_midpoint = self.current_midpoint.wrapping_add(self.period);
            let current_timestamp = self.current_timestamp();
            self.write_back(current_timestamp);
            DispatchGuard::advance(current_timestamp);
        }
    }
}

impl QuantaAllocator<'_, '_> {
    #[inline]
    fn current_timestamp(&self) -> Period {
        self.current_midpoint.wrapping_sub(self.half_period)
    }

    #[inline]
    fn write_back(&mut self, current_timestamp: Period) {
        *self.context.current_timestamp = current_timestamp;
        *self.context.required_next_allocation = self.period;
    }
}

#[cold]
#[inline(never)]
fn rebudget(context: &Context<'_>, budget: u32, current_timestamp: Period, period: Period) -> u32 {
    let mut stop_time = context.target_timestamp;

    let queue = &context.runtime.machine().scheduler.queue;

    // If an event exists, allow it to cut our budget short
    let next_event = match context.isolated {
        Some(path) => queue.next_event_deadline_for(path),
        None => queue.next_deadline(),
    };

    if let Some(next_event) = next_event {
        stop_time = stop_time.min(next_event);
    }

    // Recalculate budget
    let new_budget = quanta_acting_before(current_timestamp, period, stop_time);

    budget.min(new_budget)
}
