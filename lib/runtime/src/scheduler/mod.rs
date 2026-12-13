use std::{
    borrow::Cow,
    fmt::Debug,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
};

use fixed::{FixedU128, types::extra::U64};
use thiserror::Error;

use crate::{
    ComponentPath, DispatchGuard, RuntimeHandle,
    component::{Component, ComponentCheckpoint, ComponentRegistry},
    memory::{AddressSpaceId, ReadMode},
    persistence::{Section, TaskTiming},
    scheduler::queue::{Generation, PreemptionSignal, Queue},
};

pub mod event;
pub(crate) mod queue;
pub mod task;

#[derive(Debug, Default)]
pub struct Scheduler {
    pub queue: Queue,
    input_horizon: Mutex<Period>,
    safe_advance_timestamp: Mutex<Period>,
    start_time: Period,
}

impl Scheduler {
    pub fn safe_advance_timestamp(&self) -> Period {
        *self.safe_advance_timestamp.lock().unwrap()
    }

    pub(crate) fn set_safe_advance_timestamp(&self, timestamp: Period) {
        let mut input_horizon = self.input_horizon.lock().unwrap();

        *self.safe_advance_timestamp.lock().unwrap() = timestamp;
        *input_horizon = timestamp;
    }

    pub(crate) fn lock_input_horizon(&self) -> MutexGuard<'_, Period> {
        self.input_horizon.lock().unwrap()
    }

    pub fn start_time(&self) -> Period {
        self.start_time
    }

    pub fn run(&self, component_registry: ComponentRegistry<'_>, allocated_time: Period) {
        let target = {
            let mut input_horizon = self.input_horizon.lock().unwrap();
            let target = self.safe_advance_timestamp() + allocated_time;
            *input_horizon = target;

            target
        };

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
    pub(crate) task_name: Cow<'static, str>,
    pub(crate) target_timestamp: Period,
    pub(crate) current_timestamp: &'a mut Period,
    pub(crate) required_next_allocation: &'a mut Period,
    pub(crate) last_requeued_deadline: Period,
    pub(crate) hazard_until: &'a mut Option<Period>,
    pub(crate) checkpoint: &'a mut Option<ComponentCheckpoint>,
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
        let stop_time = compute_stop_time(self);
        let budget = quanta_acting_before(current_timestamp, period, stop_time);

        QuantaAllocator {
            period,
            half_period,
            current_midpoint: current_timestamp.wrapping_add(half_period),
            budget,
            stop_time,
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
    stop_time: Period,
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
pub(crate) fn earliest_acting_stop_time(current_timestamp: Period, period: Period) -> Period {
    current_timestamp + period / 2 + Period::DELTA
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
            let current_timestamp = self.current_timestamp();
            self.refresh_stop_time(current_timestamp);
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

/// Error returned when a speculative execution span must abort and fall back to a smaller step
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("Speculative execution aborted")]
pub struct SpeculationAborted;

/// Scoped token proving execution is inside a speculative [`QuantaAllocator::run`] span
pub struct SpeculativeSpan<'a> {
    period: Period,
    start: Period,
    aborted: bool,
    last_address_space: Option<AddressSpaceId>,
    touched_address_spaces: &'a mut Vec<AddressSpaceId>,
}

impl SpeculativeSpan<'_> {
    /// Duration of this speculative span
    #[inline]
    pub fn period(&self) -> Period {
        self.period
    }

    /// Start timestamp of this speculative span
    #[inline]
    pub fn start(&self) -> Period {
        self.start
    }

    /// Explicitly mark this speculative span as aborted so the runtime restores the checkpoint
    #[inline]
    pub fn abort(&mut self) {
        self.aborted = true;
        self.last_address_space = None;
    }

    #[inline]
    pub(crate) fn is_aborted(&self) -> bool {
        self.aborted
    }

    #[inline]
    pub(crate) fn register_address_space(
        &mut self,
        id: AddressSpaceId,
        active_speculators: &AtomicU32,
    ) -> Result<(), SpeculationAborted> {
        if self.last_address_space == Some(id) {
            return Ok(());
        }

        self.register_address_space_slow(id, active_speculators)
    }

    #[cold]
    fn register_address_space_slow(
        &mut self,
        id: AddressSpaceId,
        active_speculators: &std::sync::atomic::AtomicU32,
    ) -> Result<(), SpeculationAborted> {
        if self.aborted {
            return Err(SpeculationAborted);
        }

        if !self.touched_address_spaces.contains(&id) {
            active_speculators.fetch_add(1, Ordering::AcqRel);
            self.touched_address_spaces.push(id);
        }
        self.last_address_space = Some(id);
        Ok(())
    }
}

/// Execution context passed to the [`QuantaAllocator::run`] closure
pub struct StepContext<'a, 'b> {
    quantum: Quantum,
    span: Option<&'a mut SpeculativeSpan<'b>>,
}

impl<'b> StepContext<'_, 'b> {
    /// Timing quantum allocated for this step
    #[inline]
    pub fn quantum(&self) -> Quantum {
        self.quantum
    }

    /// Returns `true` if this step is executing speculatively
    #[inline]
    pub fn is_speculative(&self) -> bool {
        self.span.is_some()
    }

    /// Returns a [`ReadMode`] for memory reads in this step
    #[inline]
    pub fn read_mode(&mut self) -> ReadMode<'_, 'b> {
        match &mut self.span {
            Some(span) => ReadMode::Speculative(span),
            None => ReadMode::Direct(self.quantum.midpoint()),
        }
    }

    /// Returns the active [`SpeculativeSpan`] if this step is speculative
    #[inline]
    pub fn as_speculative(&mut self) -> Option<&mut SpeculativeSpan<'b>> {
        self.span.as_deref_mut()
    }
}

impl QuantaAllocator<'_, '_> {
    /// Base period configured for this allocator
    #[inline]
    pub fn period(&self) -> Period {
        self.period
    }

    pub fn run<C: Component, S, I: IntoIterator<Item = (S, Period), IntoIter: Clone>>(
        &mut self,
        component: &mut C,
        mut non_speculative: impl FnMut(&C) -> (S, Period),
        mut speculative_variants: impl FnMut(&C) -> I,
        mut body: impl FnMut(&mut C, S, StepContext<'_, '_>) -> Result<(), SpeculationAborted>,
    ) {
        if core::mem::take(&mut self.quantum_in_progress) {
            self.current_midpoint = self.current_midpoint.wrapping_add(self.period);
            let current_timestamp = self.current_timestamp();
            self.write_back(current_timestamp);
            DispatchGuard::advance(current_timestamp);
        }

        let mut current_timestamp = self.current_timestamp();
        let mut advanced = false;
        let mut task_name_synced = false;

        'steps: loop {
            let current_generation = self.preemption_signal.generation();
            if current_generation != self.last_seen_generation {
                self.last_seen_generation = current_generation;
                self.refresh_stop_time(current_timestamp);
            }

            let delta = self.stop_time.saturating_sub(current_timestamp);

            let (base_specifier, base_period) = non_speculative(component);
            if base_period == Period::ZERO {
                break;
            }
            let base_half_period = base_period / 2;
            let base_upper_half = base_period - base_half_period;

            if base_half_period >= delta {
                break;
            }

            let mut last_aborted_end: Option<_> = None;

            let in_hazard = if let Some(until) = *self.context.hazard_until {
                if current_timestamp < until {
                    true
                } else {
                    *self.context.hazard_until = None;
                    false
                }
            } else {
                false
            };

            if !in_hazard {
                let step_variants = speculative_variants(component).into_iter();
                let mut max_allowed_period: Option<_> = None;

                loop {
                    let Some((specifier, variant_period)) = step_variants
                        .clone()
                        .filter(|(_, period)| {
                            assert!(
                                base_period < *period,
                                "Non-speculative step period ({base_period}) must be smaller than \
                                 speculative step period ({period})"
                            );
                            max_allowed_period.is_none_or(|max| *period <= max)
                                && period.saturating_sub(base_upper_half) < delta
                        })
                        .max_by_key(|(_, period)| *period)
                    else {
                        break;
                    };

                    let runtime = self.context.runtime;
                    let checkpoint = self
                        .context
                        .checkpoint
                        .get_or_insert_with(ComponentCheckpoint::new);

                    if !<C::Snapshot as Section<C>>::capture_in_memory(
                        component,
                        &mut checkpoint.state,
                    ) {
                        break;
                    }

                    checkpoint.active = false;

                    let half_variant = variant_period / 2;
                    let end_timestamp = current_timestamp.wrapping_add(variant_period);
                    let quantum = Quantum {
                        midpoint: current_timestamp.wrapping_add(half_variant),
                        period: variant_period,
                        half_period: half_variant,
                    };

                    let last_address_space = checkpoint.touched_address_spaces.first().copied();
                    let mut span = SpeculativeSpan {
                        period: variant_period,
                        start: current_timestamp,
                        aborted: false,
                        last_address_space,
                        touched_address_spaces: &mut checkpoint.touched_address_spaces,
                    };

                    let result = body(
                        component,
                        specifier,
                        StepContext {
                            quantum,
                            span: Some(&mut span),
                        },
                    );
                    let aborted = span.aborted || result.is_err();

                    if aborted {
                        abort_speculative_step(component, checkpoint, runtime);
                        last_aborted_end = Some(end_timestamp);
                        max_allowed_period = Some(variant_period.saturating_sub(Period::DELTA));
                        continue;
                    }

                    if !task_name_synced {
                        if checkpoint.task_name != self.context.task_name {
                            checkpoint.task_name = self.context.task_name.clone();
                        }
                        task_name_synced = true;
                    }
                    checkpoint.timing = TaskTiming {
                        current_timestamp,
                        required_next_allocation: self.period,
                        last_requeued_deadline: self.context.last_requeued_deadline,
                    };
                    checkpoint.speculative_until = end_timestamp.wrapping_sub(base_upper_half);
                    checkpoint.active = true;

                    current_timestamp = end_timestamp;
                    advanced = true;
                    continue 'steps;
                }
            }

            if let Some(aborted_end) = last_aborted_end {
                *self.context.hazard_until = Some(aborted_end);
            }

            if let Some(checkpoint) = self.context.checkpoint.as_mut()
                && checkpoint.active
            {
                checkpoint.release_speculators(self.context.runtime);
                checkpoint.active = false;
            }

            let end_timestamp = current_timestamp.wrapping_add(base_period);
            let quantum = Quantum {
                midpoint: current_timestamp.wrapping_add(base_half_period),
                period: base_period,
                half_period: base_half_period,
            };

            DispatchGuard::advance(quantum.midpoint);
            let result = body(
                component,
                base_specifier,
                StepContext {
                    quantum,
                    span: None,
                },
            );
            debug_assert!(
                result.is_ok(),
                "Non-speculative base step returned SpeculationAborted"
            );

            current_timestamp = end_timestamp;
            advanced = true;
        }

        self.current_midpoint = current_timestamp.wrapping_add(self.half_period);
        self.budget = quanta_acting_before(current_timestamp, self.period, self.stop_time);
        self.write_back(current_timestamp);
        if advanced {
            DispatchGuard::advance(current_timestamp);
        }
    }

    #[cold]
    fn refresh_stop_time(&mut self, current_timestamp: Period) {
        self.stop_time = self.stop_time.min(compute_stop_time(self.context));
        let new_budget = quanta_acting_before(current_timestamp, self.period, self.stop_time);
        self.budget = self.budget.min(new_budget);
    }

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
fn abort_speculative_step<C: Component>(
    component: &mut C,
    checkpoint: &mut ComponentCheckpoint,
    runtime: &RuntimeHandle,
) {
    checkpoint.release_speculators(runtime);
    <C::Snapshot as Section<C>>::restore_in_memory(component, &mut checkpoint.state);
    component.state_restored();
    checkpoint.active = false;
}

#[cold]
fn compute_stop_time(context: &Context<'_>) -> Period {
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

    stop_time
}
