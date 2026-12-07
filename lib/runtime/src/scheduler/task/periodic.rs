use std::{fmt::Debug, marker::PhantomData};

use crate::{
    RuntimeHandle,
    component::Component,
    scheduler::{Context, Period, QuantaAllocator, task::Task},
};

/// Task that wraps a closure to conveniently provide periodic ticking with less boilerplate
pub struct Periodic<C, MC> {
    period: Period,
    callback: MC,
    _phantom: PhantomData<fn() -> C>,
}

impl<C, MC> Debug for Periodic<C, MC> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Periodic")
            .field("period", &self.period)
            .finish_non_exhaustive()
    }
}

impl<
    C: Component,
    MC: FnMut(&mut C, &RuntimeHandle, QuantaAllocator<'_, '_>) + Send + Sync + 'static,
> Periodic<C, MC>
{
    /// Create a new [`Periodic`] task with the given period and callback.
    pub fn new(period: Period, callback: MC) -> Self {
        assert_ne!(period, Period::ZERO, "Period must not be zero");

        Self {
            period,
            callback,
            _phantom: PhantomData,
        }
    }
}

impl<
    C: Component,
    MC: FnMut(&mut C, &RuntimeHandle, QuantaAllocator<'_, '_>) + Send + Sync + 'static,
> Task for Periodic<C, MC>
{
    type Component = C;

    #[inline]
    fn run(&mut self, component: &mut Self::Component, context: &mut Context) {
        let runtime_handle = context.runtime();
        let quanta_allocator = context.quanta_allocator(self.period);

        (self.callback)(component, runtime_handle, quanta_allocator);
    }
}
