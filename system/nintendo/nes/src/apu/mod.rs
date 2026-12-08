use alloc::boxed::Box;
use core::{marker::PhantomData, ops::RangeInclusive};

use fluxemu_definition_mos6502::{Mos6502, Mos6502Event, Pin, variant::Ricoh2A0x};
use fluxemu_math::range::ContiguousRange;
use fluxemu_platform::Platform;
use fluxemu_runtime::{
    RuntimeHandle,
    component::{Component, config::ComponentConfig},
    machine::builder::ComponentBuilder,
    memory::{Address, AddressSpaceId, MemoryError, MemoryMapCommand, Permissions},
    path::ComponentPath,
    persistence::PersistentComponentState,
    scheduler::{
        Period, QuantaAllocator,
        event::{Event, EventMode, downcast_event},
        task::{Mode, Periodic},
    },
};
use serde::{Deserialize, Serialize};

use crate::{apu::pulse::PulseChannel, region::Region};

mod pulse;

const PULSE_1: RangeInclusive<Address> = 0x4000..=0x4003;
const PULSE_2: RangeInclusive<Address> = 0x4004..=0x4007;
const TRIANGLE: RangeInclusive<Address> = 0x4008..=0x400b;
const NOISE: RangeInclusive<Address> = 0x400c..=0x400f;
const DMC: RangeInclusive<Address> = 0x4010..=0x4013;
const CONTROL: Address = 0x4015;
const STATUS: Address = 0x4015;
const FRAME_COUNTER: Address = 0x4017;

const FRAME_COUNTER_IRQ_LEAD_CYCLES: u16 = 2;
const FRAME_COUNTER_RESET_DELAY_PUT: u8 = 3;
const FRAME_COUNTER_RESET_DELAY_GET: u8 = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ApuEvent {
    SyncIrq,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    pub pulse_channels: [PulseChannel; 2],
    pub frame_counter: u16,
    pub mode_5_step: bool,
    pub irq_inhibit: bool,
    pub frame_irq: bool,
    pub irq_asserted: bool,
    pub pending_clear_frame_irq: bool,
    pub reset_delay: u8,
    pub pending_mode_5_step: bool,
    pub put_cycle: bool,
}

#[derive(Debug)]
pub struct Apu<R: Region> {
    pub state: State,
    processor_path: ComponentPath,
    path: ComponentPath,
    period: Period,
    _region: PhantomData<fn() -> R>,
}

impl<R: Region> PersistentComponentState<Apu<R>> for State {
    fn capture(component: &Apu<R>) -> impl Serialize {
        &component.state
    }

    fn apply(self, component: &mut Apu<R>) {
        component.state = self;
    }
}

impl<R: Region> Component for Apu<R> {
    type Event = ApuEvent;
    type Save = ();
    type Snapshot = State;

    fn memory_read(
        &mut self,
        address: Address,
        _address_space: AddressSpaceId,
        avoid_side_effects: bool,
        buffer: &mut [u8],
    ) -> Result<(), MemoryError> {
        for (address, byte) in
            RangeInclusive::from_start_and_length(address, buffer.len()).zip(buffer.iter_mut())
        {
            match address {
                STATUS => {
                    *byte = (*byte & 0b0010_0000) | ((self.state.frame_irq as u8) << 6);

                    if !avoid_side_effects {
                        RuntimeHandle::with_current(|runtime| {
                            self.update_irq_line(runtime);

                            if self.state.frame_irq {
                                self.state.pending_clear_frame_irq = true;

                                // Ensure the IRQ line drops on the next put->get transition
                                let cycles_until_get = 1 + u128::from(!self.state.put_cycle);

                                runtime.schedule_event_relative::<Self>(
                                    &self.path,
                                    EventMode::Once,
                                    self.period * cycles_until_get,
                                    ApuEvent::SyncIrq,
                                );
                            }
                        });
                    }
                }
                _ => {
                    unreachable!()
                }
            }
        }

        Ok(())
    }

    fn memory_write(
        &mut self,
        address: Address,
        _address_space: AddressSpaceId,
        buffer: &[u8],
    ) -> Result<(), MemoryError> {
        for (address, byte) in
            RangeInclusive::from_start_and_length(address, buffer.len()).zip(buffer.iter().copied())
        {
            if PULSE_1.contains(&address) {
                self.pulse_write(0, address - PULSE_1.start(), byte);
            }

            if PULSE_2.contains(&address) {
                self.pulse_write(1, address - PULSE_2.start(), byte);
            }

            if CONTROL == address {
                self.state.pulse_channels[1].enabled = (byte & 0b0000_0010) != 0;
                self.state.pulse_channels[0].enabled = (byte & 0b0000_0001) != 0;
            }

            if FRAME_COUNTER == address {
                self.state.pending_mode_5_step = (byte & 0b1000_0000) != 0;
                self.state.irq_inhibit = (byte & 0b0100_0000) != 0;

                if self.state.irq_inhibit {
                    self.state.frame_irq = false;
                    self.state.pending_clear_frame_irq = false;
                }

                let reset_delay = if self.state.put_cycle {
                    FRAME_COUNTER_RESET_DELAY_PUT
                } else {
                    FRAME_COUNTER_RESET_DELAY_GET
                };
                self.state.reset_delay = reset_delay;

                RuntimeHandle::with_current(|runtime| {
                    self.update_irq_line(runtime);

                    if !self.state.pending_mode_5_step && !self.state.irq_inhibit {
                        let cycles_until_irq =
                            u128::from(reset_delay) + u128::from(Self::frame_counter_irq_start());

                        runtime.schedule_event_relative::<Self>(
                            &self.path,
                            EventMode::Once,
                            self.period * cycles_until_irq - self.period / 2,
                            ApuEvent::SyncIrq,
                        );
                    }
                });
            }
        }

        Ok(())
    }

    fn handle_event(&mut self, event: Box<dyn Event>) {
        let event = downcast_event::<Self>(event);

        RuntimeHandle::with_current(|runtime| match event {
            ApuEvent::SyncIrq => {
                self.update_irq_line(runtime);

                if !self.state.mode_5_step
                    && !self.state.irq_inhibit
                    && self.state.reset_delay == 0
                    && self.state.frame_counter >= Self::frame_counter_irq_start()
                {
                    let cycles_until_next_irq = u128::from(R::APU_FRAME_COUNTER_4_STEP_PERIOD)
                        - u128::from(self.state.frame_counter)
                        + u128::from(Self::frame_counter_irq_start());

                    runtime.schedule_event_relative::<Self>(
                        &self.path,
                        EventMode::Once,
                        self.period * cycles_until_next_irq,
                        ApuEvent::SyncIrq,
                    );
                }
            }
        });
    }
}

impl<R: Region> Apu<R> {
    #[inline]
    const fn frame_counter_irq_start() -> u16 {
        R::APU_FRAME_COUNTER_4_STEP_PERIOD - FRAME_COUNTER_IRQ_LEAD_CYCLES
    }

    fn task(&mut self, _runtime_handle: &RuntimeHandle, quanta_allocator: QuantaAllocator<'_, '_>) {
        for _quantum in quanta_allocator {
            let is_put_cycle = self.state.put_cycle;
            self.state.put_cycle = !is_put_cycle;

            // Bit 6 (0x4015) clear takes effect on the put->get transition
            if is_put_cycle && self.state.pending_clear_frame_irq {
                self.state.frame_irq = false;
                self.state.pending_clear_frame_irq = false;
            }

            if self.state.reset_delay > 0 {
                self.state.reset_delay -= 1;

                if self.state.reset_delay == 0 {
                    self.state.frame_counter = 0;
                    self.state.mode_5_step = self.state.pending_mode_5_step;
                }
            } else {
                let period = if self.state.mode_5_step {
                    R::APU_FRAME_COUNTER_5_STEP_PERIOD
                } else {
                    R::APU_FRAME_COUNTER_4_STEP_PERIOD
                };

                self.state.frame_counter += 1;

                if !self.state.mode_5_step
                    && self.state.frame_counter >= Self::frame_counter_irq_start()
                {
                    if self.state.frame_counter < period {
                        self.state.frame_irq = true;
                    } else {
                        self.state.frame_irq = !self.state.irq_inhibit;
                    }
                }

                if self.state.frame_counter >= period {
                    self.state.frame_counter = 0;
                }
            }
        }
    }

    fn update_irq_line(&mut self, runtime: &RuntimeHandle) {
        let irq_asserted = self.state.frame_irq && !self.state.irq_inhibit;

        if irq_asserted != self.state.irq_asserted {
            self.state.irq_asserted = irq_asserted;

            runtime.schedule_event_now::<Mos6502<Ricoh2A0x>>(
                &self.processor_path,
                EventMode::Once,
                Mos6502Event::FlagChange {
                    pin: Pin::Irq,
                    value: irq_asserted,
                },
            );
        }
    }
}

#[derive(Debug)]
pub struct ApuConfig<R: Region> {
    pub cpu_address_space: AddressSpaceId,
    pub processor: ComponentPath,
    pub _phantom: PhantomData<R>,
}

impl<R: Region, P: Platform> ComponentConfig<P> for ApuConfig<R> {
    type Component = Apu<R>;

    fn build_component(
        self,
        component_builder: ComponentBuilder<P, Self::Component>,
    ) -> Result<Self::Component, Box<dyn core::error::Error>> {
        let period = R::processor_period();
        let my_path = component_builder.path().clone();

        component_builder
            .task(
                "synchronization",
                Mode::OnDemand,
                Periodic::new(period, Self::Component::task),
            )
            .map_memory(
                self.cpu_address_space,
                MemoryMapCommand::with_component(
                    my_path.clone(),
                    [
                        (PULSE_1, Permissions::WRITE),
                        (PULSE_2, Permissions::WRITE),
                        (TRIANGLE, Permissions::WRITE),
                        (NOISE, Permissions::WRITE),
                        (DMC, Permissions::WRITE),
                        (RangeInclusive::from_single(CONTROL), Permissions::WRITE),
                        (RangeInclusive::from_single(STATUS), Permissions::READ),
                        (
                            RangeInclusive::from_single(FRAME_COUNTER),
                            Permissions::WRITE,
                        ),
                    ],
                ),
            );

        Ok(Apu {
            state: State::default(),
            processor_path: self.processor,
            path: my_path,
            period,
            _region: PhantomData,
        })
    }
}
