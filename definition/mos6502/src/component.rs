use alloc::boxed::Box;
use core::marker::PhantomData;

use fluxemu_platform::Platform;
use fluxemu_runtime::{
    RuntimeHandle,
    component::{Component, config::ComponentConfig},
    machine::builder::ComponentBuilder,
    memory::{Address, AddressSpaceId},
    persistence::PersistentComponentState,
    scheduler::{
        Period, QuantaAllocator,
        event::{Event, downcast_event},
        task::{Mode, Periodic},
    },
};
use serde::Serialize;

use crate::{
    Bus, FlagRegister, IRQ_VECTOR, Mos6502Event, NMI_VECTOR, NmiFlag, Pin, RESET_VECTOR,
    STACK_BASE_ADDRESS, State,
    cycle::{BusMode, Cycle, Flag, MoveDestination, MoveSource, Phi1Source, Phi2},
    instruction::Mos6502InstructionSet,
    variant::Variant,
};

#[derive(Debug)]
pub struct Mos6502<V: Variant> {
    pub(crate) state: State,
    pub(crate) config: Config<V>,
    pub(crate) phi2_offset: Period,
    pub(crate) decode_table: [Mos6502InstructionSet; 256],
    _variant: PhantomData<V>,
}

impl<V: Variant> PersistentComponentState<Mos6502<V>> for State {
    fn capture(component: &Mos6502<V>) -> impl Serialize {
        &component.state
    }

    fn apply(self, component: &mut Mos6502<V>) {
        component.state = self;
    }
}

impl<V: Variant> Component for Mos6502<V> {
    type Event = Mos6502Event;
    type Save = ();
    type Snapshot = State;

    fn handle_event(&mut self, event: Box<dyn Event>) {
        let event = downcast_event::<Self>(event);

        match event {
            Mos6502Event::FlagChange { pin: flag, value } => match flag {
                Pin::Nmi => self.state.nmi.store(value),
                Pin::Irq => self.state.irq = value,
                Pin::Rdy => self.state.rdy = value,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Phi2DutyCycle {
    high: u8,
    cycle: u8,
}

impl Phi2DutyCycle {
    pub const fn new(high: u8, cycle: u8) -> Self {
        assert!(cycle > 0 && high <= cycle, "Invalid phi2 duty cycle");

        Self { high, cycle }
    }

    pub const fn high(self) -> u8 {
        self.high
    }

    pub const fn cycle(self) -> u8 {
        self.cycle
    }
}

impl Default for Phi2DutyCycle {
    fn default() -> Self {
        Self::new(1, 2)
    }
}

#[derive(Debug)]
pub struct Config<V: Variant> {
    period: Period,
    phi2_duty_cycle: Phi2DutyCycle,
    assigned_address_space: AddressSpaceId,
    _phantom: PhantomData<V>,
}

impl<V: Variant> Config<V> {
    pub fn new(period: Period, assigned_address_space: AddressSpaceId) -> Self {
        Self {
            period,
            phi2_duty_cycle: Phi2DutyCycle::default(),
            assigned_address_space,
            _phantom: PhantomData,
        }
    }

    pub fn with_phi2_duty_cycle(mut self, phi2_duty_cycle: Phi2DutyCycle) -> Self {
        self.phi2_duty_cycle = phi2_duty_cycle;
        self
    }
}

impl<P: Platform, V: Variant> ComponentConfig<P> for Config<V> {
    type Component = Mos6502<V>;

    fn build_component(
        self,
        component_builder: ComponentBuilder<P, Self::Component>,
    ) -> Result<Self::Component, Box<dyn core::error::Error>> {
        component_builder
            .bus_master(self.assigned_address_space)
            .task(
                "synchronization",
                Mode::Always,
                Periodic::new(self.period, Self::Component::task),
            );

        let Phi2DutyCycle { high, cycle } = self.phi2_duty_cycle;
        let phi2_offset = self.period * u128::from(cycle - high) / u128::from(cycle);

        let mut component = Mos6502 {
            state: State {
                a: 0,
                x: 0,
                y: 0,
                flags: FlagRegister::default(),
                stack: 0xff,
                // Will be set later
                instruction_pointer: 0x0000,
                cycle_queue: heapless::Deque::default(),
                operand: 0,
                bus: Bus {
                    address: 0x0000,
                    data: 0x00,
                },
                rdy: true,
                irq: false,
                nmi: NmiFlag::default(),
                effective_address: heapless::Vec::default(),
                consume_effective_address: false,
                pending_irq: false,
                in_interrupt_sequence: false,
                interrupt_vector: IRQ_VECTOR,
            },
            config: self,
            phi2_offset,
            decode_table: core::array::from_fn(|opcode| Mos6502::<V>::decode_opcode(opcode as u8)),
            _variant: PhantomData::<V>,
        };

        // Put it in the reset state for startup
        component.reset();

        Ok(component)
    }
}

impl<V: Variant> Mos6502<V> {
    pub fn address_space(&self) -> AddressSpaceId {
        self.config.assigned_address_space
    }

    fn reset(&mut self) {
        self.state.cycle_queue.clear();
        self.state.cycle_queue.extend([
            // Two dummy cycles
            Cycle::new(BusMode::Read, None, []),
            Cycle::new(BusMode::Read, None, []),
            // Initialize the stack
            Cycle::new(
                BusMode::Read,
                None,
                [Phi2::Move {
                    source: MoveSource::Constant(0xfd),
                    destination: MoveDestination::Stack,
                }],
            ),
            // Sets flags
            Cycle::new(
                BusMode::Read,
                None,
                [Phi2::Move {
                    source: MoveSource::Constant(
                        FlagRegister {
                            negative: false,
                            overflow: false,
                            decimal: false,
                            interrupt_disable: true,
                            zero: false,
                            carry: false,
                        }
                        .to_byte(false),
                    ),
                    destination: MoveDestination::Flags,
                }],
            ),
            // Load the reset vector
            Cycle::new(
                BusMode::Read,
                Some(Phi1Source::Constant(RESET_VECTOR)),
                [Phi2::Move {
                    source: MoveSource::Data,
                    destination: MoveDestination::EffectiveAddress,
                }],
            ),
            Cycle::new(
                BusMode::Read,
                Some(Phi1Source::Constant(RESET_VECTOR + 1)),
                [
                    Phi2::Move {
                        source: MoveSource::Data,
                        destination: MoveDestination::EffectiveAddress,
                    },
                    Phi2::LoadInstructionPointerFromEffectiveAddress,
                ],
            ),
        ]);
    }

    fn poll_interrupts(&mut self) {
        self.state.pending_irq = self.state.irq && !self.state.flags.interrupt_disable;
    }

    fn handle_nmi(&mut self) {
        self.state.cycle_queue.extend([
            Cycle::new(BusMode::Read, Some(Phi1Source::InstructionPointer), []),
            Cycle::new(BusMode::Read, Some(Phi1Source::InstructionPointer), []),
            Cycle::new(
                BusMode::Write,
                Some(Phi1Source::Stack),
                [
                    Phi2::Move {
                        source: MoveSource::InstructionPointer { offset: 1 },
                        destination: MoveDestination::Data,
                    },
                    Phi2::IncrementStack { subtract: true },
                ],
            ),
            Cycle::new(
                BusMode::Write,
                Some(Phi1Source::Stack),
                [
                    Phi2::Move {
                        source: MoveSource::InstructionPointer { offset: 0 },
                        destination: MoveDestination::Data,
                    },
                    Phi2::IncrementStack { subtract: true },
                ],
            ),
            Cycle::new(
                BusMode::Write,
                Some(Phi1Source::Stack),
                [
                    Phi2::Move {
                        source: MoveSource::Flags { break_: false },
                        destination: MoveDestination::Data,
                    },
                    Phi2::IncrementStack { subtract: true },
                ],
            ),
            Cycle::new(
                BusMode::Read,
                Some(Phi1Source::Constant(NMI_VECTOR)),
                [Phi2::Move {
                    source: MoveSource::Data,
                    destination: MoveDestination::EffectiveAddress,
                }],
            ),
            Cycle::new(
                BusMode::Read,
                Some(Phi1Source::Constant(NMI_VECTOR + 1)),
                [
                    Phi2::Move {
                        source: MoveSource::Data,
                        destination: MoveDestination::EffectiveAddress,
                    },
                    Phi2::LoadInstructionPointerFromEffectiveAddress,
                    Phi2::SetFlag {
                        flag: Flag::InterruptDisable,
                        value: true,
                    },
                ],
            ),
        ]);
        self.state.in_interrupt_sequence = true;
    }

    fn handle_irq(&mut self) {
        self.state.cycle_queue.extend([
            Cycle::new(BusMode::Read, Some(Phi1Source::InstructionPointer), []),
            Cycle::new(BusMode::Read, Some(Phi1Source::InstructionPointer), []),
            Cycle::new(
                BusMode::Write,
                Some(Phi1Source::Stack),
                [
                    Phi2::Move {
                        source: MoveSource::InstructionPointer { offset: 1 },
                        destination: MoveDestination::Data,
                    },
                    Phi2::IncrementStack { subtract: true },
                ],
            ),
            Cycle::new(
                BusMode::Write,
                Some(Phi1Source::Stack),
                [
                    Phi2::Move {
                        source: MoveSource::InstructionPointer { offset: 0 },
                        destination: MoveDestination::Data,
                    },
                    Phi2::IncrementStack { subtract: true },
                ],
            ),
            Cycle::new(
                BusMode::Write,
                Some(Phi1Source::Stack),
                [
                    Phi2::Move {
                        source: MoveSource::Flags { break_: false },
                        destination: MoveDestination::Data,
                    },
                    Phi2::IncrementStack { subtract: true },
                    Phi2::SelectInterruptVector,
                ],
            ),
            Cycle::new(
                BusMode::Read,
                Some(Phi1Source::InterruptVectorLow),
                [Phi2::Move {
                    source: MoveSource::Data,
                    destination: MoveDestination::EffectiveAddress,
                }],
            ),
            Cycle::new(
                BusMode::Read,
                Some(Phi1Source::InterruptVectorHigh),
                [
                    Phi2::Move {
                        source: MoveSource::Data,
                        destination: MoveDestination::EffectiveAddress,
                    },
                    Phi2::LoadInstructionPointerFromEffectiveAddress,
                    Phi2::SetFlag {
                        flag: Flag::InterruptDisable,
                        value: true,
                    },
                ],
            ),
        ]);
        self.state.in_interrupt_sequence = true;
    }

    #[inline]
    fn task(&mut self, runtime_handle: &RuntimeHandle, quanta_allocator: QuantaAllocator<'_, '_>) {
        let mut address_space = runtime_handle
            .address_space(self.config.assigned_address_space)
            .unwrap();

        for quantum in quanta_allocator {
            let timestamp = quantum.start() + self.phi2_offset;
            let latch_timestamp = quantum.end();

            if self.state.cycle_queue.is_empty() {
                self.state
                    .cycle_queue
                    .push_back(Cycle::new(
                        BusMode::Read,
                        Some(Phi1Source::InstructionPointer),
                        [
                            Phi2::IncrementInstructionPointer,
                            Phi2::Move {
                                source: MoveSource::Data,
                                destination: MoveDestination::Opcode,
                            },
                        ],
                    ))
                    .unwrap();
            }

            let current_cycle = self.state.cycle_queue.front_mut().unwrap();

            match current_cycle.phi1 {
                Some(Phi1Source::InstructionPointer) => {
                    self.state.bus.address = self.state.instruction_pointer;
                }
                Some(Phi1Source::EffectiveAddress) => {
                    match self.state.effective_address.len() {
                        1 => {
                            self.state.bus.address = u16::from(self.state.effective_address[0]);
                        }
                        2 => {
                            self.state.bus.address = u16::from_le_bytes([
                                self.state.effective_address[0],
                                self.state.effective_address[1],
                            ]);
                        }
                        _ => unreachable!(),
                    }

                    self.state.consume_effective_address = true;
                }
                Some(Phi1Source::UnfixedEffectiveAddress) => {
                    self.state.bus.address = u16::from_le_bytes([
                        self.state.effective_address[0],
                        self.state.effective_address[1],
                    ]);
                }
                Some(Phi1Source::Constant(value)) => {
                    self.state.bus.address = value;
                }
                Some(Phi1Source::InterruptVectorLow) => {
                    self.state.bus.address = self.state.interrupt_vector;
                }
                Some(Phi1Source::InterruptVectorHigh) => {
                    self.state.bus.address = self.state.interrupt_vector + 1;
                }
                Some(Phi1Source::Stack) => {
                    self.state.bus.address = u16::from(self.state.stack) | STACK_BASE_ADDRESS;
                }
                None => {}
            }

            let is_read_cycle = match current_cycle.bus_mode {
                BusMode::Read => {
                    if let Ok(value) = address_space.read_le_value_latched_with_seed::<u8, false>(
                        self.state.bus.address as Address,
                        timestamp,
                        latch_timestamp,
                        self.state.bus.data,
                    ) {
                        self.state.bus.data = value;
                    }

                    true
                }
                BusMode::Write => false,
            };

            if self.state.rdy || !is_read_cycle {
                if core::mem::take(&mut self.state.consume_effective_address) {
                    self.state.effective_address.clear();
                }

                let current_cycle = self.state.cycle_queue.pop_front().unwrap();

                self.handle_phi2(&current_cycle);

                match current_cycle.bus_mode {
                    BusMode::Read => {}
                    BusMode::Write => {
                        address_space
                            .write_le_value(
                                self.state.bus.address as Address,
                                timestamp,
                                self.state.bus.data,
                            )
                            .unwrap_or_default();
                    }
                }

                if V::SUPPORTS_INTERRUPTS {
                    match self.state.cycle_queue.len() {
                        0 => {
                            let in_interrupt_sequence =
                                core::mem::take(&mut self.state.in_interrupt_sequence);

                            if !in_interrupt_sequence && self.state.nmi.interrupt_required() {
                                self.state.pending_irq = false;
                                self.handle_nmi();
                            } else if self.state.pending_irq {
                                self.state.pending_irq = false;
                                self.handle_irq();
                            }
                        }
                        1 if !self.state.in_interrupt_sequence => self.poll_interrupts(),
                        _ => {}
                    }
                }
            }
        }
    }
}
