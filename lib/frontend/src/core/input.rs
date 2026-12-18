use std::{borrow::Cow, collections::HashSet};

use fluxemu_environment::input::InputMapping;
use fluxemu_input::{
    DirectionPart, InputId, InputShape, InputState,
    host::{HostInputDeviceInstanceId, HostInputDeviceKind, hotkey::Hotkey},
};
use fluxemu_runtime::{
    ResourcePath,
    input::{ErasedGuestInputDevice, ResolvedGuestInput},
};
use indexmap::IndexMap;
use nalgebra::Vector2;

use super::{
    FrontendCore, FrontendEvent, MachineContext, Session, SessionId, session::InputDeviceSelection,
};
use crate::Platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostInputDeviceView<'a> {
    pub id: HostInputDeviceInstanceId,
    pub name: &'a str,
    pub kind: HostInputDeviceKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRouting {
    Handled,
    Ui,
}

#[derive(Debug, Clone)]
pub(super) struct HostInputDeviceState {
    /// Should the runtime translate this input device into something the UI can understand
    pub rely_on_frontend_input_handling: bool,
    pub name: Cow<'static, str>,
    pub kind: HostInputDeviceKind,
    pub gui_relevant_input_state: IndexMap<InputId, InputState>,
    pub blocked_inputs: HashSet<InputId>,
}

impl<P: Platform> FrontendCore<P> {
    pub fn insert_input(
        &mut self,
        session: SessionId,
        origin: HostInputDeviceInstanceId,
        input_id: InputId,
        state: InputState,
        machine_has_focus: bool,
    ) -> InputRouting {
        if input_id.split().1 != DirectionPart::All || input_id.shape() != state.shape() {
            tracing::error!(
                "Ignoring {:?} for {:?}, which is not a whole input of that shape",
                state,
                input_id
            );

            return InputRouting::Handled;
        }

        let mut deferred_hotkey = None;

        let routing = self.route_input(
            session,
            origin,
            input_id,
            state,
            machine_has_focus,
            &mut deferred_hotkey,
        );

        if let Some(session) = self.sessions.get(&session) {
            session.apply_speed(self.environment.simulation.fast_forward_speed);
        }

        match deferred_hotkey {
            Some(Hotkey::LoadSnapshot) => {
                let slot = self.active_snapshot_slot().clone();
                self.load_snapshot(session, &slot);
            }
            Some(Hotkey::StoreSnapshot) => {
                let slot = self.active_snapshot_slot().clone();

                if let Some(session) = self.sessions.get_mut(&session) {
                    session.pending_snapshot_stores.push(slot);
                }
            }
            Some(Hotkey::UndoLoadSnapshot) => self.undo_load_snapshot(session),
            Some(Hotkey::UndoStoreSnapshot) => self.undo_store_snapshot(session),
            _ => {}
        }

        routing
    }

    fn route_input(
        &mut self,
        session: SessionId,
        origin: HostInputDeviceInstanceId,
        input_id: InputId,
        state: InputState,
        machine_has_focus: bool,
        deferred_hotkey: &mut Option<Hotkey>,
    ) -> InputRouting {
        let Some(host_input_device_state) = self.host_input_devices.get_mut(&origin) else {
            tracing::error!("Ignoring unknown device {}", origin);

            return InputRouting::Handled;
        };

        tracing::trace!(
            ?origin,
            ?input_id,
            ?state,
            "{}",
            host_input_device_state.name
        );

        let host_gamepad_configuration =
            self.environment.gamepads.entry(origin.device).or_default();

        let hotkeys_activated_before: Vec<_> = host_gamepad_configuration
            .hotkey
            .keys()
            .map(|combination| {
                is_combination_held(
                    &host_input_device_state.gui_relevant_input_state,
                    combination,
                )
            })
            .collect();

        host_input_device_state
            .gui_relevant_input_state
            .insert(input_id, state);

        let mut was_relevant_for_hotkeys = false;

        // Check for hotkeys
        for ((combination, hotkey_action), was_activated) in host_gamepad_configuration
            .hotkey
            .iter()
            .zip(hotkeys_activated_before)
        {
            if !combination
                .iter()
                .any(|member| member.split().0 == input_id)
            {
                continue;
            }

            let is_activated = is_combination_held(
                &host_input_device_state.gui_relevant_input_state,
                combination,
            );

            if is_activated {
                was_relevant_for_hotkeys = true;

                if !was_activated {
                    match hotkey_action {
                        Hotkey::ToggleMenu => {
                            self.events.push(FrontendEvent::MenuToggleRequested);
                        }
                        Hotkey::ToggleDebugOverlay => {
                            self.events.push(FrontendEvent::DebugOverlayToggleRequested);
                        }
                        Hotkey::FastForward => {
                            if let Some(session) = self.sessions.get_mut(&session) {
                                session.fast_forward = true;
                            }
                        }
                        Hotkey::LoadSnapshot
                        | Hotkey::StoreSnapshot
                        | Hotkey::UndoLoadSnapshot
                        | Hotkey::UndoStoreSnapshot => {
                            *deferred_hotkey = Some(*hotkey_action);
                        }
                        Hotkey::IncrementSnapshotCounter => {
                            self.environment.active_snapshot_slot =
                                self.environment.active_snapshot_slot.increment_counter();

                            tracing::info!(
                                "Active snapshot slot is now {}",
                                self.environment.active_snapshot_slot
                            );
                        }
                        Hotkey::DecrementSnapshotCounter => {
                            self.environment.active_snapshot_slot =
                                self.environment.active_snapshot_slot.decrement_counter();

                            tracing::info!(
                                "Current snapshot slot is now {}",
                                self.environment.active_snapshot_slot
                            );
                        }
                    }
                }
            } else if was_activated
                && *hotkey_action == Hotkey::FastForward
                && let Some(session) = self.sessions.get_mut(&session)
            {
                session.fast_forward = false;
            }
        }

        if state == state.shape().neutral() {
            host_input_device_state.blocked_inputs.remove(&input_id);
        } else if was_relevant_for_hotkeys || !machine_has_focus {
            host_input_device_state.blocked_inputs.insert(input_id);
        }

        let mut routing = InputRouting::Handled;

        // Ignore if that key participated in a hotkey(s)
        if !was_relevant_for_hotkeys {
            if machine_has_focus {
                if let Some(
                    session_state @ Session {
                        machine_context:
                            Some(MachineContext {
                                machine,
                                controller,
                                ..
                            }),
                        controlling_input_devices,
                        ..
                    },
                ) = self.sessions.get(&session)
                    && !controller.get_paused()
                    && let Some(program_specification) = machine.program_specification()
                {
                    // Enter runtime
                    let runtime_guard = machine.enter_runtime();

                    let program_specific_mappings = host_gamepad_configuration
                        .program_specific_mappings
                        .entry(program_specification.id.clone())
                        .or_default();

                    for guest_input_device_path in
                        controlling_input_devices.get(&origin).into_iter().flatten()
                    {
                        let guest_input_device = runtime_guard
                            .input_devices()
                            .get(guest_input_device_path)
                            .unwrap();

                        let guest_input_device_specific_mappings = program_specific_mappings
                            .entry(guest_input_device_path.clone())
                            .or_insert_with(|| {
                                guest_input_device
                                    .metadata()
                                    .default_mappings
                                    .iter()
                                    .map(|(from, to)| (*from, to.clone()))
                                    .collect()
                            });

                        let mut affected_inputs: Vec<_> = Vec::new();

                        for (host_input, guest_input) in guest_input_device_specific_mappings.iter()
                        {
                            if host_input.split().0 != input_id {
                                continue;
                            }

                            let Some(resolved) = guest_input_device.resolve(guest_input) else {
                                continue;
                            };

                            if !affected_inputs.iter().any(|affected: &ResolvedGuestInput| {
                                affected.whole == resolved.whole
                            }) {
                                affected_inputs.push(resolved);
                            }
                        }

                        let combined_inputs: Vec<_> = affected_inputs
                            .into_iter()
                            .map(|affected| {
                                let value = combine_bound_inputs(
                                    &**guest_input_device,
                                    [(
                                        &*host_input_device_state,
                                        &*guest_input_device_specific_mappings,
                                    )],
                                    &affected,
                                );

                                (affected.whole, value)
                            })
                            .collect();

                        session_state.deliver_live_inputs(
                            &runtime_guard,
                            guest_input_device_path,
                            combined_inputs
                                .iter()
                                .map(|(whole, value)| (&**whole, *value)),
                        );
                    }
                }
            } else if host_input_device_state.rely_on_frontend_input_handling {
                routing = InputRouting::Ui;
            }
        }

        routing
    }

    pub(super) fn apply_held_inputs(&self, session: SessionId) {
        let Some(
            session_state @ Session {
                machine_context: Some(MachineContext { machine, .. }),
                controlling_input_devices,
                ..
            },
        ) = self.sessions.get(&session)
        else {
            return;
        };

        let program = machine
            .program_specification()
            .map(|specification| &specification.id);
        let runtime_guard = machine.enter_runtime();

        for (guest_input_device_path, guest_input_device) in runtime_guard.input_devices() {
            let bindings: Vec<_> = controlling_input_devices
                .iter()
                .filter(|(_, guest_input_device_paths)| {
                    guest_input_device_paths.contains(guest_input_device_path)
                })
                .filter_map(|(host_input_device, _)| {
                    let host_input_device_state = self.host_input_devices.get(host_input_device)?;
                    let mappings = program
                        .and_then(|program| {
                            self.environment
                                .gamepads
                                .get(&host_input_device.device)?
                                .program_specific_mappings
                                .get(program)?
                                .get(guest_input_device_path)
                        })
                        .map_or_else(
                            || {
                                Cow::Owned(
                                    guest_input_device
                                        .metadata()
                                        .default_mappings
                                        .iter()
                                        .map(|(from, to)| (*from, to.clone()))
                                        .collect(),
                                )
                            },
                            Cow::Borrowed,
                        );

                    Some((host_input_device_state, mappings))
                })
                .collect();

            let held_inputs: Vec<_> = guest_input_device
                .metadata()
                .inputs
                .iter()
                .filter_map(|descriptor| {
                    let target = guest_input_device.resolve(&descriptor.serialized)?;
                    let value = combine_bound_inputs(
                        &**guest_input_device,
                        bindings.iter().map(|(host_input_device_state, mappings)| {
                            (*host_input_device_state, &**mappings)
                        }),
                        &target,
                    );

                    Some((&*descriptor.serialized, value))
                })
                .collect();

            session_state.deliver_live_inputs(&runtime_guard, guest_input_device_path, held_inputs);
        }
    }

    pub fn release_host_inputs(&mut self, host_device: HostInputDeviceInstanceId) {
        let Some(host_input_device_state) = self.host_input_devices.get(&host_device) else {
            return;
        };

        let held_inputs: Vec<_> = host_input_device_state
            .gui_relevant_input_state
            .keys()
            .copied()
            .collect();
        let sessions: Vec<_> = self.sessions.keys().copied().collect();

        for input_id in held_inputs {
            for &session in &sessions {
                self.insert_input(
                    session,
                    host_device,
                    input_id,
                    input_id.shape().neutral(),
                    true,
                );
            }
        }

        if let Some(host_input_device_state) = self.host_input_devices.get_mut(&host_device) {
            host_input_device_state.gui_relevant_input_state.clear();
        }
    }

    pub fn register_gamepad(
        &mut self,
        id: HostInputDeviceInstanceId,
        name: impl Into<Cow<'static, str>>,
        kind: HostInputDeviceKind,
        rely_on_frontend_input_handling: bool,
    ) {
        let name = name.into();

        tracing::info!("Gamepad with name {} attached ({})", name, id);

        // HACK: Make sure this gamepad picks up a input device
        for session in self.sessions.values_mut() {
            let Some(MachineContext { machine, .. }) = &session.machine_context else {
                continue;
            };

            let input_device_path = match &session.input_device_selection {
                InputDeviceSelection::FirstAvailable => {
                    let runtime_guard = machine.enter_runtime();
                    runtime_guard.input_devices().keys().min().cloned()
                }
                InputDeviceSelection::Nothing => None,
                InputDeviceSelection::Device(path) => Some(path.clone()),
            };

            if let Some(input_device_path) = input_device_path {
                session
                    .controlling_input_devices
                    .entry(id)
                    .or_default()
                    .insert(input_device_path);
            }
        }

        self.host_input_devices.insert(
            id,
            HostInputDeviceState {
                name,
                kind,
                rely_on_frontend_input_handling,
                gui_relevant_input_state: IndexMap::default(),
                blocked_inputs: HashSet::default(),
            },
        );
    }

    pub fn host_input_devices(&self) -> impl Iterator<Item = HostInputDeviceView<'_>> {
        self.host_input_devices
            .iter()
            .map(|(&id, state)| HostInputDeviceView {
                id,
                name: state.name.as_ref(),
                kind: state.kind,
            })
    }

    pub fn controlling_host_devices<'a>(
        &'a self,
        session: SessionId,
        guest_input: &'a ResourcePath,
    ) -> impl Iterator<Item = HostInputDeviceView<'a>> {
        let controlling = self
            .sessions
            .get(&session)
            .map(|session| &session.controlling_input_devices);

        self.host_input_devices
            .iter()
            .filter(move |(id, _)| {
                controlling
                    .and_then(|map| map.get(*id))
                    .is_some_and(|devices| devices.contains(guest_input))
            })
            .map(|(&id, state)| HostInputDeviceView {
                id,
                name: state.name.as_ref(),
                kind: state.kind,
            })
    }

    pub fn controlled_guest_devices(
        &self,
        session: SessionId,
        host_device: HostInputDeviceInstanceId,
    ) -> impl Iterator<Item = &ResourcePath> {
        self.sessions
            .get(&session)
            .and_then(|session| session.controlling_input_devices.get(&host_device))
            .into_iter()
            .flatten()
    }

    pub fn assign_host_input_device(
        &mut self,
        session: SessionId,
        host_device: HostInputDeviceInstanceId,
        guest_input_device_path: Option<ResourcePath>,
    ) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };

        if let Some(path) = guest_input_device_path {
            session
                .controlling_input_devices
                .insert(host_device, [path].into_iter().collect());
        } else {
            session.controlling_input_devices.remove(&host_device);
        }
    }

    pub fn control_guest_input_device(
        &mut self,
        session: SessionId,
        guest_input_device_path: Option<ResourcePath>,
    ) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };

        session.input_device_selection = match &guest_input_device_path {
            Some(path) => InputDeviceSelection::Device(path.clone()),
            None => InputDeviceSelection::Nothing,
        };
        session.controlling_input_devices = self
            .host_input_devices
            .keys()
            .map(|host_input_device| {
                (
                    *host_input_device,
                    guest_input_device_path.iter().cloned().collect(),
                )
            })
            .collect();
    }

    pub fn reset_guest_input_device(&mut self, session: SessionId) {
        let first_device = self.machine(session).and_then(|machine| {
            machine
                .enter_runtime()
                .input_devices()
                .keys()
                .min()
                .cloned()
        });

        self.control_guest_input_device(session, first_device);

        if let Some(session) = self.sessions.get_mut(&session) {
            session.input_device_selection = InputDeviceSelection::FirstAvailable;
        }
    }

    pub fn unregister_gamepad(&mut self, id: HostInputDeviceInstanceId) {
        let Some(host_input_device_state) = self.host_input_devices.remove(&id) else {
            return;
        };

        for session in self.sessions.values_mut() {
            let Some(controlling_input_devices) = session.controlling_input_devices.remove(&id)
            else {
                continue;
            };

            let Some(MachineContext { machine, .. }) = &session.machine_context else {
                continue;
            };

            let Some(program_specific_mappings) =
                machine.program_specification().and_then(|specification| {
                    self.environment
                        .gamepads
                        .get(&id.device)?
                        .program_specific_mappings
                        .get(&specification.id)
                })
            else {
                continue;
            };

            let runtime_guard = machine.enter_runtime();

            for guest_input_device_path in &controlling_input_devices {
                let Some(mappings) = program_specific_mappings.get(guest_input_device_path) else {
                    continue;
                };

                let Some(guest_input_device) =
                    runtime_guard.input_devices().get(guest_input_device_path)
                else {
                    continue;
                };

                let released_inputs: Vec<_> = mappings
                    .iter()
                    .filter(|(host_input, _)| {
                        host_input_device_state
                            .gui_relevant_input_state
                            .get(&host_input.split().0)
                            .is_some_and(|value| *value != value.shape().neutral())
                    })
                    .filter_map(|(_, guest_input)| guest_input_device.resolve(guest_input))
                    .map(|resolved| (resolved.whole, resolved.shape.neutral()))
                    .collect();

                runtime_guard.insert_inputs(
                    guest_input_device_path,
                    released_inputs
                        .iter()
                        .map(|(whole, value)| (&**whole, *value)),
                );
            }
        }
    }
}

fn host_part_value(state: &IndexMap<InputId, InputState>, input: InputId) -> Option<InputState> {
    let (whole, part) = input.split();

    state
        .get(&whole)
        .copied()
        .unwrap_or_else(|| whole.shape().neutral())
        .part(part)
}

fn is_combination_held<'a>(
    state: &IndexMap<InputId, InputState>,
    combination: impl IntoIterator<Item = &'a InputId>,
) -> bool {
    combination
        .into_iter()
        .all(|member| host_part_value(state, *member).is_some_and(|value| value.is_held()))
}

fn unblocked_part_value(
    host_input_device_state: &HostInputDeviceState,
    input: InputId,
) -> Option<InputState> {
    if host_input_device_state
        .blocked_inputs
        .contains(&input.split().0)
    {
        return input.shape().neutral().part(input.split().1);
    }

    host_part_value(&host_input_device_state.gui_relevant_input_state, input)
}

fn combine_bound_inputs<'a>(
    guest_input_device: &dyn ErasedGuestInputDevice,
    bindings: impl IntoIterator<Item = (&'a HostInputDeviceState, &'a InputMapping)>,
    target: &ResolvedGuestInput,
) -> InputState {
    let mut button = 0.0f32;
    let mut direction = Vector2::zeros();

    for (host_input_device_state, mappings) in bindings {
        combine_host_bindings(
            guest_input_device,
            host_input_device_state,
            mappings,
            target,
            &mut button,
            &mut direction,
        );
    }

    match target.shape {
        InputShape::Button => InputState::button(button),
        InputShape::Direction => InputState::direction(direction),
    }
}

fn combine_host_bindings(
    guest_input_device: &dyn ErasedGuestInputDevice,
    host_input_device_state: &HostInputDeviceState,
    mappings: &InputMapping,
    target: &ResolvedGuestInput,
    button: &mut f32,
    direction: &mut Vector2<f32>,
) {
    for (host_input, guest_input) in mappings {
        let Some(resolved) = guest_input_device.resolve(guest_input) else {
            continue;
        };

        if resolved.whole != target.whole {
            continue;
        }

        let Some(host_value) = unblocked_part_value(host_input_device_state, *host_input) else {
            continue;
        };

        match (target.shape, resolved.part.unit_vector(), host_value) {
            (InputShape::Button, _, InputState::Button(value)) => *button = button.max(value),
            (InputShape::Direction, None, InputState::Direction(value)) => *direction += value,
            (InputShape::Direction, Some(cardinal), InputState::Button(value)) => {
                *direction += cardinal * value
            }
            _ => tracing::warn!(
                "Binding {:?} to {} has mismatched shapes",
                host_input,
                guest_input
            ),
        }
    }
}
