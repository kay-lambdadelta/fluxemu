use std::{collections::HashMap, sync::Arc};

use fluxemu_graphics::api::GraphicsApi;
use fluxemu_input::host::HostInputDeviceInstanceId;
use fluxemu_runtime::{ResourcePath, graphics::Gpu, machine::builder::SealedMachineBuilder};
use indexmap::IndexSet;
use tokio::{runtime::Handle, task::JoinHandle};

use super::MachineContext;
use crate::{Platform, audio::mixer::AudioMixer, graphics::GraphicsRuntime};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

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
    pub pending_snapshot_stores: Vec<u16>,
    pub audio_mixer: Arc<AudioMixer>,
    pub controlling_input_devices: HashMap<HostInputDeviceInstanceId, IndexSet<ResourcePath>>,
}

impl<P: Platform> Session<P> {
    pub fn new(audio_mixer: Arc<AudioMixer>) -> Self {
        Self {
            machine_context: None,
            pending_machine: None,
            machine_initialization: None,
            refresh_library_after_initialization: false,
            pending_snapshot_stores: Vec::default(),
            audio_mixer,
            controlling_input_devices: HashMap::default(),
        }
    }

    pub fn bring_down_machine(&mut self) {
        self.machine_context = None;
        self.controlling_input_devices.clear();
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
