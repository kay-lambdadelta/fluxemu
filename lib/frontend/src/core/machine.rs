#[cfg(feature = "filesystem")]
use std::path::PathBuf;
use std::sync::Arc;

use fluxemu_database::ProgramDatabase;
use fluxemu_environment::SlotId;
use fluxemu_graphics::{
    api::{GraphicsApi, software::Software},
    texture::{Dynamic, Nearest, OwnedTexture},
};
use fluxemu_platform::MaybeSend;
use fluxemu_program::{Manifest, ProgramManager, RomId};
use fluxemu_runtime::{
    graphics::{DisplayGeometry, JobQueue, Resources},
    machine::{Machine, builder::SealedMachineBuilder},
    persistence::SnapshotError,
};
use nalgebra::Vector2;
use palette::{Srgba, named::BLACK};

use super::{FrontendCore, SessionId};
use crate::{
    Platform,
    machine::FactoryManager,
    save::{SaveFlusher, active_save_slot, open_save, program_directory, save_path},
    simulation_controller::Controller,
    spawn::spawn,
};

#[derive(Debug, thiserror::Error)]
pub enum LoadSnapshotError {
    #[error("Session has no running machine")]
    NoMachine,
    #[error("Snapshot loading is locked for this session")]
    Locked,
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

pub(super) struct MachineContext<G: GraphicsApi> {
    pub(super) machine: Arc<Machine>,
    pub(super) controller: Controller,
    pub(super) save_slot: Option<SlotId>,
    pub(super) _save_flusher: Option<SaveFlusher>,
    pub(super) graphics_jobs: Arc<JobQueue<G>>,
    pub(super) graphics_resources: Resources,
}

impl<P: Platform> FrontendCore<P> {
    pub fn launch_program(&mut self, session: SessionId, manifest: Manifest) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };

        let program_manager = self.program_manager.clone();
        let machine_factories = self.machine_factory_manager.clone();
        let seed = session.machine_seed;

        session.machine_initialization = Some(spawn(
            &self.runtime,
            construct_machine(program_manager, machine_factories, manifest, seed),
        ));
    }

    /// Begin the process of turning these files into a running machine
    #[cfg(feature = "filesystem")]
    pub fn load_roms(&mut self, session: SessionId, paths: Vec<PathBuf>) {
        let program_manager = self.program_manager.clone();

        if let Some(session) = self.sessions.get_mut(&session) {
            session.refresh_library_after_initialization = true;
        }

        self.start_machine_initialization(session, async move {
            let mut roms = Vec::with_capacity(paths.len());

            for path in paths {
                match program_manager.register_external_rom(path).await {
                    Ok(rom) => roms.push(rom),
                    Err(err) => {
                        tracing::error!("Failed to calculate ROM ids: {}", err);

                        return None;
                    }
                }
            }

            Some(roms)
        });
    }

    pub fn has_pending_machine(&self, session: SessionId) -> bool {
        self.sessions
            .get(&session)
            .is_some_and(|session| session.pending_machine.is_some())
    }

    /// Replace the current machine with the pending one, returning if the machine started
    pub fn start_pending_machine(
        &mut self,
        session: SessionId,
        initialize_graphics: impl FnOnce(&SealedMachineBuilder<P>),
    ) -> bool {
        let Some(current_session) = self.sessions.get_mut(&session) else {
            return false;
        };

        let Some(sealed_machine_builder) = current_session.pending_machine.take() else {
            return false;
        };

        // NOTE: This will block the ui
        current_session.bring_down_machine();
        let saves_enabled = current_session.saves_enabled;
        let preferred_save_slot = current_session.preferred_save_slot.take();

        initialize_graphics(&sealed_machine_builder);

        let graphics_jobs = Arc::new(JobQueue::default());
        let machine = sealed_machine_builder.build(graphics_jobs.submitter());
        let runtime_guard = machine.enter_runtime();

        // HACK: Assign the first input device to all gamepads
        if let Some(guest_input_device_path) = runtime_guard.input_devices().keys().min() {
            for host_input_device in self.host_input_devices.keys() {
                current_session
                    .controlling_input_devices
                    .entry(*host_input_device)
                    .or_default()
                    .insert(guest_input_device_path.clone());
            }
        }

        // Exit runtime
        drop(runtime_guard);

        let save_location = saves_enabled
            .then(|| machine.program_specification())
            .flatten()
            .and_then(|specification| {
                let directory =
                    program_directory(&self.environment.save_directory, &specification.id);
                let preferred = preferred_save_slot.unwrap_or_else(|| active_save_slot(&directory));
                let slot = self.available_save_slot(session, &specification.id, preferred);

                if slot.is_none() {
                    tracing::error!("Every save slot is in use, progress will not be saved");
                }

                Some((directory, slot?))
            });

        let save_flusher = save_location.as_ref().and_then(|(directory, slot)| {
            let path = save_path(directory, slot);

            let baseline = open_save(&machine, &path, self.environment.check_archive_hashes)?;

            Some(SaveFlusher::new(
                machine.clone(),
                path,
                self.environment.save_flush_interval,
                baseline,
            ))
        });

        let fast_forward_speed = self.environment.simulation.fast_forward_speed;
        let session = self.sessions.get_mut(&session).unwrap();
        let controller = Controller::new(machine.clone(), session.audio_mixer.clone());
        controller.set_speed(session.effective_speed(fast_forward_speed));

        if !session.start_paused {
            // Make sure the simulation is currently running
            controller.set_paused(false);
        }

        session.machine_context = Some(MachineContext {
            controller,
            machine,
            save_slot: save_location.map(|(_, slot)| slot),
            _save_flusher: save_flusher,
            graphics_jobs,
            graphics_resources: Resources::default(),
        });

        true
    }

    pub fn read_framebuffer<T>(
        &self,
        session: SessionId,
        callback: impl FnOnce(&<P::GraphicsApi as GraphicsApi>::Framebuffer, &DisplayGeometry) -> T,
    ) -> Option<T> {
        let context = self.machine_context(session)?;

        let runtime = context.machine.enter_runtime();
        let path = runtime.list_framebuffers().next()?;
        let (framebuffer, display_geometry) = runtime.framebuffer::<P::GraphicsApi>(path)?;
        drop(runtime);

        let framebuffer = context.graphics_resources.get(framebuffer)?;

        Some(callback(framebuffer, &display_geometry))
    }

    pub fn pause_machine(&mut self, session: SessionId) {
        if let Some(controller) = self.controller(session) {
            controller.set_paused(true);
        }
    }

    /// Unpause the machine, setting its inputs to what is held now so nothing is held from before the pause
    pub fn resume_machine(&mut self, session: SessionId) {
        self.apply_held_inputs(session);

        if let Some(controller) = self.controller(session) {
            controller.set_paused(false);
        }
    }

    pub fn set_machine_seed(&mut self, session: SessionId, seed: Option<[u8; 32]>) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.machine_seed = seed;
        }
    }

    pub fn set_start_paused(&mut self, session: SessionId, paused: bool) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.start_paused = paused;
        }
    }

    pub fn set_saves_enabled(&mut self, session: SessionId, enabled: bool) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.saves_enabled = enabled;
        }
    }

    pub fn is_initializing_machine(&self, session: SessionId) -> bool {
        self.sessions.get(&session).is_some_and(|session| {
            session.machine_initialization.is_some() || session.pending_machine.is_some()
        })
    }

    pub fn capture_snapshot_bytes(&self, session: SessionId) -> Option<Vec<u8>> {
        let context = self.machine_context(session)?;
        let mut bytes = Vec::new();

        match context
            .machine
            .enter_runtime_exclusive()
            .store_snapshot(&mut bytes)
        {
            Ok(()) => Some(bytes),
            Err(error) => {
                tracing::error!("Could not capture snapshot: {}", error);
                None
            }
        }
    }

    pub fn load_snapshot_bytes(
        &self,
        session: SessionId,
        snapshot: &[u8],
    ) -> Result<(), LoadSnapshotError> {
        let (Some(context), Some(session_state)) =
            (self.machine_context(session), self.sessions.get(&session))
        else {
            return Err(LoadSnapshotError::NoMachine);
        };

        if session_state.snapshot_loading_locked {
            return Err(LoadSnapshotError::Locked);
        }

        context.controller.bump_state_generation();
        context
            .machine
            .enter_runtime_exclusive()
            .load_snapshot(snapshot, self.environment.check_archive_hashes)?;
        session_state.audio_mixer.clear();
        self.apply_held_inputs(session);

        Ok(())
    }

    pub(super) fn start_machine_initialization(
        &mut self,
        session: SessionId,
        roms: impl Future<Output = Option<Vec<RomId>>> + MaybeSend + 'static,
    ) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };

        let program_manager = self.program_manager.clone();
        let program_database = self.program_database.clone();
        let machine_factories = self.machine_factory_manager.clone();
        let seed = session.machine_seed;

        session.machine_initialization = Some(spawn(&self.runtime, async move {
            initialize_machine(
                program_manager,
                program_database,
                machine_factories,
                roms.await?,
                seed,
            )
            .await
        }));
    }
}

impl<P: Platform<GraphicsApi = Software>> FrontendCore<P> {
    pub fn capture_framebuffer(
        &self,
        session: SessionId,
    ) -> Option<(OwnedTexture<Srgba<u8>>, Vector2<f32>)> {
        self.read_framebuffer(session, |framebuffer, display_geometry| {
            let display_rectangle = display_geometry.resolve_display_rectangle(framebuffer);
            let view = framebuffer
                .view::<Dynamic>(display_rectangle.x_range(), display_rectangle.y_range());

            let mut captured = OwnedTexture::from_value(view.width(), view.height(), BLACK.into());
            captured.copy_from::<Nearest>(view);

            (captured, display_geometry.display_size(framebuffer))
        })
    }
}

async fn initialize_machine<P: Platform>(
    program_manager: Arc<ProgramManager>,
    program_database: Arc<ProgramDatabase>,
    machine_factories: Arc<FactoryManager<P>>,
    roms: Vec<RomId>,
    seed: Option<[u8; 32]>,
) -> Option<SealedMachineBuilder<P>> {
    let mut digests = Vec::with_capacity(roms.len());

    for rom in &roms {
        match program_manager.digest(*rom).await {
            Ok(Some(digest)) => digests.push(digest),
            Ok(None) => {
                tracing::error!("Could not find ROM {}", rom);

                return None;
            }
            Err(err) => {
                tracing::error!("Could not read ROM {}: {}", rom, err);

                return None;
            }
        }
    }

    let specifications =
        tokio::task::spawn_blocking(move || program_database.identify_program(&digests))
            .await
            .unwrap();

    let mut specifications = match specifications {
        Ok(specifications) => specifications,
        Err(err) => {
            tracing::error!("Failed to find matching specification: {}", err);

            return None;
        }
    };

    let specification = if !specifications.is_empty() {
        specifications.remove(0).manifest
    } else {
        let Ok(Some(program_specification)) =
            program_manager.auto_generate_specification(roms[0]).await
        else {
            tracing::error!("Could not properly identify program");

            return None;
        };

        program_specification
    };

    construct_machine(program_manager, machine_factories, specification, seed).await
}

async fn construct_machine<P: Platform>(
    program_manager: Arc<ProgramManager>,
    machine_factories: Arc<FactoryManager<P>>,
    specification: Manifest,
    seed: Option<[u8; 32]>,
) -> Option<SealedMachineBuilder<P>> {
    let program_id = specification.id.clone();
    let mut machine_builder = Machine::build(Some(specification), program_manager);

    if let Some(seed) = seed {
        machine_builder = machine_builder.seed(seed);
    }

    match machine_factories
        .construct_machine(ron::Value::from(()), machine_builder)
        .await
    {
        Some(Ok(sealed)) => Some(sealed),
        Some(Err(err)) => {
            tracing::error!("Could not construct machine for {}: {}", program_id, err);

            None
        }
        None => {
            tracing::error!("Could not construct machine for {}", program_id);

            None
        }
    }
}
