use std::{
    collections::HashMap,
    fmt::{self, Debug},
    sync::Arc,
};

use fluxemu_environment::SlotId;
use fluxemu_graphics::api::GraphicsApi;
use fluxemu_input::{InputState, host::HostInputDeviceInstanceId};
use fluxemu_runtime::{
    ResourcePath,
    graphics::Gpu,
    machine::{RuntimeGuard, builder::SealedMachineBuilder},
    scheduler::Period,
};
use indexmap::IndexSet;
use ron::value::RawValue;
use tokio::{runtime::Handle, task::JoinHandle};

use super::MachineContext;
use crate::{Platform, audio::mixer::AudioMixer, graphics::GraphicsRuntime};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

#[derive(Clone, Default)]
pub enum LiveInputTarget {
    #[default]
    Machine,
    Sink(Arc<dyn Fn(LiveInputChange) + Send + Sync>),
}

impl Debug for LiveInputTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine => formatter.write_str("Machine"),
            Self::Sink(_) => formatter.write_str("Sink"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) enum InputDeviceSelection {
    #[default]
    FirstAvailable,
    Nothing,
    Device(ResourcePath),
}

#[derive(Debug, Clone)]
pub struct LiveInputChange {
    pub timestamp: Period,
    pub path: ResourcePath,
    pub inputs: Vec<(Box<RawValue>, InputState)>,
}

impl SessionId {
    pub(super) fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

pub(super) struct Session<P: Platform> {
    pub machine_context: Option<MachineContext<P::GraphicsApi>>,
    pub pending_machine: Option<SealedMachineBuilder<P>>,
    pub machine_initialization: Option<JoinHandle<Option<SealedMachineBuilder<P>>>>,
    pub refresh_library_after_initialization: bool,
    pub preferred_save_slot: Option<SlotId>,
    pub pending_snapshot_stores: Vec<SlotId>,
    pub audio_mixer: Arc<AudioMixer>,
    pub controlling_input_devices: HashMap<HostInputDeviceInstanceId, IndexSet<ResourcePath>>,
    pub input_device_selection: InputDeviceSelection,
    pub live_input_target: LiveInputTarget,
    pub speed: f32,
    pub fast_forward: bool,
    pub speed_locked: bool,
    pub snapshot_loading_locked: bool,
    pub start_paused: bool,
    pub saves_enabled: bool,
    pub machine_seed: Option<[u8; 32]>,
}

impl<P: Platform> Session<P> {
    pub fn new(audio_mixer: Arc<AudioMixer>) -> Self {
        Self {
            machine_context: None,
            pending_machine: None,
            machine_initialization: None,
            refresh_library_after_initialization: false,
            preferred_save_slot: None,
            pending_snapshot_stores: Vec::default(),
            audio_mixer,
            controlling_input_devices: HashMap::default(),
            input_device_selection: InputDeviceSelection::default(),
            live_input_target: LiveInputTarget::default(),
            speed: 1.0,
            fast_forward: false,
            speed_locked: false,
            snapshot_loading_locked: false,
            start_paused: false,
            saves_enabled: true,
            machine_seed: None,
        }
    }

    pub fn effective_speed(&self, fast_forward_speed: f32) -> f32 {
        if self.speed_locked {
            1.0
        } else if self.fast_forward {
            fast_forward_speed
        } else {
            self.speed
        }
    }

    pub fn apply_speed(&self, fast_forward_speed: f32) {
        if let Some(context) = &self.machine_context {
            context
                .controller
                .set_speed(self.effective_speed(fast_forward_speed));
        }
    }

    pub fn deliver_live_inputs<'a>(
        &self,
        runtime_guard: &RuntimeGuard<'_>,
        path: &ResourcePath,
        inputs: impl IntoIterator<Item = (&'a RawValue, InputState)>,
    ) {
        match &self.live_input_target {
            LiveInputTarget::Machine => runtime_guard.insert_inputs(path, inputs),
            LiveInputTarget::Sink(sink) => sink(LiveInputChange {
                timestamp: runtime_guard.input_horizon(),
                path: path.clone(),
                inputs: inputs
                    .into_iter()
                    .map(|(input, state)| (input.to_owned(), state))
                    .collect(),
            }),
        }
    }

    pub fn bring_down_machine(&mut self) {
        self.machine_context = None;
        self.controlling_input_devices.clear();
        self.input_device_selection = InputDeviceSelection::default();
    }

    pub fn receive_machine(&mut self, runtime: &Handle) -> bool {
        let Some(job) = self.machine_initialization.take_if(|job| job.is_finished()) else {
            return false;
        };

        if let Some(sealed) = runtime.block_on(job).unwrap() {
            self.pending_machine = Some(sealed);
        }

        std::mem::take(&mut self.refresh_library_after_initialization)
    }

    pub fn run_graphics_jobs(&mut self, graphics_runtime: &mut P::GraphicsRuntime) {
        let Some(context) = &mut self.machine_context else {
            return;
        };

        let runtime = context.machine.enter_runtime();

        if let Some(path) = runtime.list_framebuffers().next() {
            runtime.read_framebuffer::<P::GraphicsApi, _>(
                path,
                runtime.safe_advance_timestamp(),
                |_, _| {},
            );
        }

        drop(runtime);

        graphics_runtime.with_context(
            |graphics_context: &mut <P::GraphicsApi as GraphicsApi>::Context| {
                context.graphics_jobs.run(&mut Gpu {
                    context: graphics_context,
                    resources: &mut context.graphics_resources,
                });
            },
        );
    }
}
