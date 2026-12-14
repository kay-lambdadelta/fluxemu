use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::Wrapping,
    path::{Path, PathBuf},
    sync::Arc,
};

use fluxemu_database::ProgramDatabase;
use fluxemu_environment::Environment;
use fluxemu_graphics::{
    api::{GraphicsApi, software::Software},
    shader::ShaderSource,
    texture::{Dynamic, Nearest, OwnedTexture},
};
use fluxemu_identity::{Avatar, PlayerName, Profile, ProfileError};
use fluxemu_input::host::HostInputDeviceInstanceId;
use fluxemu_platform::MaybeSend;
use fluxemu_program::{
    ListingProblem, Manifest, ProgramId, ProgramManager, RomId, RomStoreSpecification,
};
use fluxemu_runtime::{
    graphics::{DisplayGeometry, JobQueue, Resources},
    machine::{Machine, RuntimeGuard, builder::SealedMachineBuilder},
    persistence::SnapshotError,
};
use indexmap::IndexMap;
use nalgebra::Vector2;
use palette::{Srgba, named::BLACK};
use tokio::{
    runtime::Handle,
    sync::mpsc::{UnboundedReceiver, error::TryRecvError, unbounded_channel},
    task::JoinHandle,
};

use self::{input::HostInputDeviceState, session::Session};
pub use self::{
    input::InputRouting,
    session::{LiveInputChange, LiveInputTarget, SessionId},
};
#[cfg(feature = "shader-support")]
use crate::shader::{ShaderManager, ShaderScan};
use crate::{
    Platform,
    audio::{AudioRuntime, mixer::AudioMixer},
    graphics::GraphicsRuntime as _,
    library::{LibraryEntry, LibraryKey, LibraryUpdate, scan_library},
    machine::FactoryManager,
    metadata::{
        SlotInfo, SlotKind, SlotMetadata, delete_slot, list_slots, next_free_slot, read_metadata,
        write_metadata,
    },
    save::{
        SaveFlusher, active_save_slot, open_save, program_directory, save_path,
        set_active_save_slot,
    },
    simulation_controller::Controller,
    snapshot,
    spawn::spawn,
};

mod input;
mod session;

struct LibraryScan {
    task: JoinHandle<()>,
    receiver: UnboundedReceiver<LibraryUpdate>,
}

#[derive(Debug, Clone)]
pub enum FrontendEvent {
    MenuToggleRequested,
    DebugOverlayToggleRequested,
}

struct MachineContext<G: GraphicsApi> {
    machine: Arc<Machine>,
    controller: Controller,
    save_slot: Option<u16>,
    _save_flusher: Option<SaveFlusher>,
    graphics_jobs: Arc<JobQueue<G>>,
    graphics_resources: Resources,
}

pub struct FrontendCore<P: Platform> {
    runtime: Handle,
    sessions: BTreeMap<SessionId, Session<P>>,
    next_session: SessionId,
    machine_factory_manager: Arc<FactoryManager<P>>,
    program_manager: Arc<ProgramManager>,
    program_database: Arc<ProgramDatabase>,
    host_input_devices: HashMap<HostInputDeviceInstanceId, HostInputDeviceState>,
    audio_runtime: P::AudioRuntime,
    events: Vec<FrontendEvent>,
    library: BTreeMap<LibraryKey, LibraryEntry>,
    library_keys: BTreeMap<ProgramId, LibraryKey>,
    listing_problems: BTreeMap<String, ListingProblem>,
    library_scan: Option<LibraryScan>,
    #[cfg(feature = "shader-support")]
    shader_manager: Arc<ShaderManager>,
    shader: Option<Arc<ShaderSource>>,
    available_shaders: Vec<PathBuf>,
    #[cfg(feature = "shader-support")]
    shader_scan: Option<JoinHandle<ShaderScan>>,
    environment: Environment,
    avatar: Option<Avatar>,
}

impl<P: Platform> FrontendCore<P> {
    pub fn new(
        runtime: Handle,
        environment: Environment,
        machine_factories: FactoryManager<P>,
        program_manager: Arc<ProgramManager>,
        program_database: Arc<ProgramDatabase>,
        audio_runtime: P::AudioRuntime,
    ) -> Self {
        #[cfg(feature = "shader-support")]
        let shader_manager = Arc::new(ShaderManager::new(environment.shader_directory.clone()));

        #[cfg(feature = "shader-support")]
        let shader = P::GraphicsApi::SHADER_LANGUAGE
            .map(|language| shader_manager.get_or_default(language, &environment.graphics.shader));

        #[cfg(not(feature = "shader-support"))]
        let shader = None;

        let mut core = Self {
            runtime,
            sessions: BTreeMap::default(),
            next_session: SessionId::default(),
            machine_factory_manager: Arc::new(machine_factories),
            program_manager,
            program_database,
            host_input_devices: HashMap::default(),
            audio_runtime,
            events: Vec::default(),
            library: BTreeMap::default(),
            library_keys: BTreeMap::default(),
            listing_problems: BTreeMap::default(),
            library_scan: None,
            #[cfg(feature = "shader-support")]
            shader_manager,
            shader,
            available_shaders: Vec::default(),
            #[cfg(feature = "shader-support")]
            shader_scan: None,
            environment,
            avatar: P::load_avatar().unwrap_or_else(|error| {
                tracing::error!("Could not load the profile picture: {}", error);

                None
            }),
        };

        core.start_shader_scan();
        core.refresh_library();

        core
    }

    pub fn profile(&self) -> Profile {
        Profile {
            name: PlayerName::new(&self.environment.profile.name).unwrap_or_default(),
            avatar: self.avatar.clone(),
        }
    }

    pub fn set_profile_name(&mut self, name: impl AsRef<str>) -> Result<(), ProfileError> {
        let name = PlayerName::new(name)?;
        self.environment.profile.name = name.into_string();

        Ok(())
    }

    pub fn set_avatar(
        &mut self,
        avatar: Option<Avatar>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        P::save_avatar(avatar.as_ref())?;
        self.avatar = avatar;

        Ok(())
    }

    pub fn create_session(&mut self, initial_program: Option<Vec<RomId>>) -> SessionId {
        let id = self.next_session;
        self.next_session = id.next();

        let audio_mixer = Arc::new(AudioMixer::new(
            self.audio_runtime.sample_rate(),
            self.environment.audio.volume,
        ));
        self.audio_runtime.set_audio_mixer(audio_mixer.clone());

        self.sessions.insert(id, Session::new(audio_mixer));

        if let Some(roms) = initial_program {
            self.start_machine_initialization(id, async move { Some(roms) });
        }

        id
    }

    pub fn remove_session(&mut self, session: SessionId) {
        self.sessions.remove(&session);
    }

    fn machine_context(&self, session: SessionId) -> Option<&MachineContext<P::GraphicsApi>> {
        self.sessions.get(&session)?.machine_context.as_ref()
    }

    pub fn runtime(&self) -> &Handle {
        &self.runtime
    }

    pub fn environment(&self) -> &Environment {
        &self.environment
    }

    pub fn environment_mut(&mut self) -> &mut Environment {
        &mut self.environment
    }

    pub fn program_manager(&self) -> &Arc<ProgramManager> {
        &self.program_manager
    }

    pub fn program_database(&self) -> &Arc<ProgramDatabase> {
        &self.program_database
    }

    pub fn machine(&self, session: SessionId) -> Option<&Arc<Machine>> {
        self.machine_context(session)
            .map(|context| &context.machine)
    }

    pub fn controller(&self, session: SessionId) -> Option<&Controller> {
        self.machine_context(session)
            .map(|context| &context.controller)
    }

    pub fn set_rom_stores(
        &mut self,
        rom_stores: IndexMap<String, RomStoreSpecification>,
    ) -> Result<(), fluxemu_program::Error> {
        self.program_manager.set_rom_stores(rom_stores.clone())?;
        self.environment.rom_stores = rom_stores;
        self.refresh_library();

        Ok(())
    }

    pub fn library(&self) -> impl Iterator<Item = &LibraryEntry> {
        self.library.values()
    }

    pub fn listing_problems(&self) -> &BTreeMap<String, ListingProblem> {
        &self.listing_problems
    }

    pub fn is_library_scanning(&self) -> bool {
        self.library_scan.is_some()
    }

    pub fn refresh_library(&mut self) {
        if let Some(scan) = self.library_scan.take() {
            scan.task.abort();
        }

        self.library.clear();
        self.library_keys.clear();
        self.listing_problems.clear();

        let (sender, receiver) = unbounded_channel();
        let task = spawn(
            &self.runtime,
            scan_library(
                self.runtime.clone(),
                self.program_manager.clone(),
                self.program_database.clone(),
                sender,
            ),
        );

        self.library_scan = Some(LibraryScan { task, receiver });
    }

    fn receive_library_entries(&mut self) {
        let Some(scan) = &mut self.library_scan else {
            return;
        };

        loop {
            match scan.receiver.try_recv() {
                Ok(LibraryUpdate::ListingProblem {
                    rom_store_name,
                    problem,
                }) => {
                    self.listing_problems.insert(rom_store_name, problem);
                }
                Ok(LibraryUpdate::Entry(entry)) => {
                    let entry = *entry;
                    let key = LibraryKey::new(&entry);

                    if let Some(old_key) = self
                        .library_keys
                        .insert(entry.manifest.id.clone(), key.clone())
                    {
                        self.library.remove(&old_key);
                    }

                    self.library.insert(key, entry);
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.library_scan = None;

                    return;
                }
            }
        }
    }

    pub fn launch_program(&mut self, session: SessionId, manifest: Manifest) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };

        let program_manager = self.program_manager.clone();
        let machine_factories = self.machine_factory_manager.clone();

        session.machine_initialization = Some(spawn(
            &self.runtime,
            construct_machine(program_manager, machine_factories, manifest),
        ));
    }

    pub fn shader(&self) -> Option<&Arc<ShaderSource>> {
        self.shader.as_ref()
    }

    pub fn available_shaders(&self) -> &[PathBuf] {
        &self.available_shaders
    }

    pub fn set_shader(&mut self, shader: PathBuf) {
        self.environment.graphics.shader = shader;
        self.start_shader_scan();
    }

    pub fn reload_shaders(&mut self) {
        #[cfg(feature = "shader-support")]
        self.shader_manager.clear();

        self.start_shader_scan();
    }

    #[cfg(not(feature = "shader-support"))]
    fn start_shader_scan(&mut self) {}

    #[cfg(feature = "shader-support")]
    fn start_shader_scan(&mut self) {
        if let Some(scan) = self.shader_scan.take() {
            scan.abort();
        }

        let shader_manager = self.shader_manager.clone();
        let selected = self.environment.graphics.shader.clone();
        let language = P::GraphicsApi::SHADER_LANGUAGE;

        self.shader_scan = Some(spawn(&self.runtime, async move {
            shader_manager.scan(language, &selected)
        }));
    }

    #[cfg(not(feature = "shader-support"))]
    fn receive_shader_scan(&mut self) {}

    #[cfg(feature = "shader-support")]
    fn receive_shader_scan(&mut self) {
        let Some(job) = self.shader_scan.take_if(|job| job.is_finished()) else {
            return;
        };

        if let Ok(ShaderScan { available, source }) = self.runtime.block_on(job) {
            self.available_shaders = available;
            self.shader = source;
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.environment.audio.volume = volume;

        for session in self.sessions.values() {
            session.audio_mixer.set_volume(volume);
        }
    }

    pub fn set_speed(&mut self, session: SessionId, speed: f32) {
        let fast_forward_speed = self.environment.simulation.fast_forward_speed;

        if let Some(session) = self.sessions.get_mut(&session) {
            session.speed = speed;
            session.apply_speed(fast_forward_speed);
        }
    }

    pub fn set_fast_forward_speed(&mut self, speed: f32) {
        self.environment.simulation.fast_forward_speed = speed;

        for session in self.sessions.values() {
            session.apply_speed(speed);
        }
    }

    pub fn set_fast_forward(&mut self, session: SessionId, fast_forward: bool) {
        let fast_forward_speed = self.environment.simulation.fast_forward_speed;

        if let Some(session) = self.sessions.get_mut(&session) {
            session.fast_forward = fast_forward;
            session.apply_speed(fast_forward_speed);
        }
    }

    pub fn speed(&self, session: SessionId) -> Option<f32> {
        self.sessions.get(&session).map(|session| session.speed)
    }

    pub fn fast_forward(&self, session: SessionId) -> bool {
        self.sessions
            .get(&session)
            .is_some_and(|session| session.fast_forward)
    }

    pub fn drain_events(&mut self) -> impl Iterator<Item = FrontendEvent> + use<P> {
        std::mem::take(&mut self.events).into_iter()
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

    /// Advance any in progress machine initialization
    pub fn poll(&mut self, graphics_runtime: &mut P::GraphicsRuntime) {
        for session in self.sessions.values_mut() {
            session.run_graphics_jobs(graphics_runtime);
        }

        self.store_pending_snapshots(graphics_runtime);
        self.receive_library_entries();
        self.receive_shader_scan();

        let mut should_refresh_library = false;

        for session in self.sessions.values_mut() {
            should_refresh_library |= session.receive_machine(&self.runtime);
        }

        if should_refresh_library {
            self.refresh_library();
        }
    }

    fn store_pending_snapshots(&mut self, graphics_runtime: &P::GraphicsRuntime) {
        let pending: Vec<_> = self
            .sessions
            .iter_mut()
            .flat_map(|(id, session)| {
                let slots = std::mem::take(&mut session.pending_snapshot_stores);

                slots.into_iter().map(|slot| (*id, slot))
            })
            .collect();

        for (session, slot) in pending {
            self.store_snapshot(session, slot, graphics_runtime);
        }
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

        let save_location = machine.program_specification().and_then(|specification| {
            let directory = program_directory(&self.environment.save_directory, &specification.id);
            let slot = self.available_save_slot(session, &specification.id, &directory);

            if slot.is_none() {
                tracing::error!("Every save slot is in use, progress will not be saved");
            }

            Some((directory, slot?))
        });

        let save_flusher = save_location.as_ref().and_then(|(directory, slot)| {
            let path = save_path(directory, *slot);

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

        // Make sure the simulation is currently running
        controller.set_paused(false);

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

    fn slot_directory(&self, session: SessionId, kind: SlotKind) -> Option<PathBuf> {
        let specification = self.machine(session)?.program_specification()?;

        let root = match kind {
            SlotKind::Save => &self.environment.save_directory,
            SlotKind::Snapshot => &self.environment.snapshot_directory,
        };

        Some(program_directory(root, &specification.id))
    }

    fn save_slots_claimed_elsewhere(
        &self,
        session: SessionId,
        program: &ProgramId,
    ) -> BTreeSet<u16> {
        self.sessions
            .iter()
            .filter(|(id, _)| **id != session)
            .filter_map(|(_, other)| other.machine_context.as_ref())
            .filter(|context| {
                context
                    .machine
                    .program_specification()
                    .is_some_and(|specification| specification.id == *program)
            })
            .filter_map(|context| context.save_slot)
            .collect()
    }

    fn available_save_slot(
        &self,
        session: SessionId,
        program: &ProgramId,
        directory: &Path,
    ) -> Option<u16> {
        let claimed = self.save_slots_claimed_elsewhere(session, program);

        std::iter::once(active_save_slot(directory))
            .chain(0..=u16::MAX)
            .find(|slot| !claimed.contains(slot))
    }

    fn is_save_slot_claimed_elsewhere(&self, session: SessionId, slot: u16) -> bool {
        self.machine(session)
            .and_then(|machine| machine.program_specification())
            .is_some_and(|specification| {
                self.save_slots_claimed_elsewhere(session, &specification.id)
                    .contains(&slot)
            })
    }

    pub fn slot_metadata(&self, session: SessionId, kind: SlotKind, slot: u16) -> SlotMetadata {
        self.slot_directory(session, kind)
            .map(|directory| read_metadata(&directory, slot))
            .unwrap_or_default()
    }

    pub fn set_slot_metadata(
        &self,
        session: SessionId,
        kind: SlotKind,
        slot: u16,
        metadata: &SlotMetadata,
    ) {
        let Some(directory) = self.slot_directory(session, kind) else {
            return;
        };

        if let Err(error) = write_metadata(&directory, slot, metadata) {
            tracing::error!("Could not write metadata for slot {}: {}", slot, error);
        }
    }

    pub fn delete_slot(&self, session: SessionId, kind: SlotKind, slot: u16) {
        let Some(directory) = self.slot_directory(session, kind) else {
            return;
        };

        if kind == SlotKind::Save
            && (slot == self.active_save_slot(session)
                || self.is_save_slot_claimed_elsewhere(session, slot))
        {
            tracing::warn!("Cannot delete the save slot currently in use");

            return;
        }

        if let Err(error) = delete_slot(&directory, slot) {
            tracing::error!("Could not delete slot {}: {}", slot, error);
        }
    }

    pub fn list_slots(&self, session: SessionId, kind: SlotKind) -> Vec<SlotInfo> {
        self.slot_directory(session, kind)
            .map(|directory| list_slots(&directory, kind))
            .unwrap_or_default()
    }

    pub fn next_free_slot(&self, session: SessionId, kind: SlotKind) -> Option<u16> {
        let claimed = match kind {
            SlotKind::Save => {
                let specification = self.machine(session)?.program_specification()?;

                self.save_slots_claimed_elsewhere(session, &specification.id)
            }
            SlotKind::Snapshot => BTreeSet::default(),
        };

        next_free_slot(&self.slot_directory(session, kind)?, kind, &claimed)
    }

    pub fn slot_screenshot(
        &self,
        session: SessionId,
        slot: u16,
    ) -> Option<OwnedTexture<Srgba<u8>>> {
        snapshot::read_screenshot(&self.slot_directory(session, SlotKind::Snapshot)?, slot)
    }

    pub fn active_snapshot_slot(&self) -> u16 {
        self.environment.active_snapshot_slot.0
    }

    pub fn set_active_snapshot_slot(&mut self, slot: u16) {
        self.environment.active_snapshot_slot = Wrapping(slot);
    }

    pub fn store_snapshot(
        &self,
        session: SessionId,
        slot: u16,
        graphics_runtime: &P::GraphicsRuntime,
    ) {
        let (Some(context), Some(directory)) = (
            self.machine_context(session),
            self.slot_directory(session, SlotKind::Snapshot),
        ) else {
            return;
        };

        let capture_screenshots = self.environment.snapshot_screenshots;

        snapshot::store_snapshot(&context.machine, directory, slot, &self.runtime, |guard| {
            if !capture_screenshots {
                return None;
            }

            guard
                .read_primary_framebuffer::<P::GraphicsApi, _>(|framebuffer, display_geometry| {
                    let framebuffer = context.graphics_resources.get(framebuffer)?;
                    let display_rectangle = display_geometry.resolve_display_rectangle(framebuffer);
                    let screenshot = graphics_runtime.screenshot(framebuffer)?;
                    let screenshot = screenshot
                        .view::<Dynamic>(display_rectangle.x_range(), display_rectangle.y_range());

                    let mut cropped = OwnedTexture::from_value(
                        screenshot.width(),
                        screenshot.height(),
                        BLACK.into(),
                    );
                    cropped.copy_from::<Nearest>(screenshot);

                    Some(cropped)
                })
                .flatten()
        });
    }

    fn load_snapshot_file(
        &self,
        session: SessionId,
        source: impl FnOnce(&Path) -> PathBuf,
    ) -> bool {
        let (Some(context), Some(directory)) = (
            self.machine_context(session),
            self.slot_directory(session, SlotKind::Snapshot),
        ) else {
            return false;
        };

        let loaded = snapshot::load_snapshot(
            &context.machine,
            &self.sessions[&session].audio_mixer,
            &source(&directory),
            &directory,
            self.environment.check_archive_hashes,
            &self.runtime,
        )
        .is_some();

        if loaded {
            self.apply_held_inputs(session);
        }

        loaded
    }

    pub fn load_snapshot(&self, session: SessionId, slot: u16) {
        if self.load_snapshot_file(session, |directory| {
            snapshot::snapshot_path(directory, slot)
        }) {
            tracing::info!("Loaded snapshot from slot {}", slot);
        }
    }

    pub fn can_undo_load_snapshot(&self, session: SessionId) -> bool {
        self.slot_directory(session, SlotKind::Snapshot)
            .is_some_and(|directory| snapshot::undo_load_path(&directory).exists())
    }

    pub fn set_live_input_target(&mut self, session: SessionId, target: LiveInputTarget) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.live_input_target = target;
        }
    }

    pub fn drain_live_inputs(&self, session: SessionId) -> Vec<LiveInputChange> {
        self.sessions
            .get(&session)
            .map(|session| std::mem::take(&mut *session.queued_live_inputs.lock().unwrap()))
            .unwrap_or_default()
    }

    pub fn resimulate(
        &self,
        session: SessionId,
        snapshot: &[u8],
        prepare: impl FnOnce(&RuntimeGuard<'_>),
    ) -> Result<(), SnapshotError> {
        let (Some(context), Some(session)) =
            (self.machine_context(session), self.sessions.get(&session))
        else {
            return Ok(());
        };

        let runtime_guard = context.machine.enter_runtime_exclusive();
        let target = runtime_guard.safe_advance_timestamp();

        runtime_guard.load_snapshot(snapshot, self.environment.check_archive_hashes)?;
        prepare(&runtime_guard);

        let restored = runtime_guard.safe_advance_timestamp();

        if target > restored {
            runtime_guard.run(target - restored);
        }

        session.audio_mixer.discard_machine_samples(&runtime_guard);

        Ok(())
    }

    pub fn undo_load_snapshot(&self, session: SessionId) {
        if self.load_snapshot_file(session, snapshot::undo_load_path) {
            tracing::info!("Undid snapshot load");
        }
    }

    pub fn can_undo_store_snapshot(&self, session: SessionId) -> bool {
        self.slot_directory(session, SlotKind::Snapshot)
            .is_some_and(|directory| snapshot::can_undo_store(&directory))
    }

    pub fn undo_store_snapshot(&self, session: SessionId) {
        let Some(directory) = self.slot_directory(session, SlotKind::Snapshot) else {
            return;
        };

        match snapshot::undo_store(&directory) {
            Ok(Some(slot)) => tracing::info!("Undid snapshot store in slot {}", slot),
            Ok(None) => tracing::warn!("No snapshot store to undo"),
            Err(error) => tracing::error!("Could not undo snapshot store: {}", error),
        }
    }

    pub fn active_save_slot(&self, session: SessionId) -> u16 {
        self.machine_context(session)
            .and_then(|context| context.save_slot)
            .unwrap_or_default()
    }

    pub fn use_save_slot(&mut self, session: SessionId, slot: u16) {
        let Some(directory) = self.slot_directory(session, SlotKind::Save) else {
            return;
        };

        if self.is_save_slot_claimed_elsewhere(session, slot) {
            tracing::error!("Save slot {} is already in use", slot);

            return;
        }

        let Some(specification) = self
            .machine(session)
            .and_then(|machine| machine.program_specification())
        else {
            return;
        };

        let roms: Vec<_> = specification
            .files
            .values()
            .map(|file_match| file_match.rom_id)
            .collect();

        if let Err(error) = set_active_save_slot(&directory, slot) {
            tracing::error!("Could not switch save slot: {}", error);

            return;
        }

        self.start_machine_initialization(session, async move { Some(roms) });
    }

    pub fn save_environment(&self) {
        if let Err(err) = P::save_environment(&self.environment) {
            tracing::error!("Could not save environment: {}", err);
        }
    }

    fn start_machine_initialization(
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

        session.machine_initialization = Some(spawn(&self.runtime, async move {
            initialize_machine(
                program_manager,
                program_database,
                machine_factories,
                roms.await?,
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

impl<P: Platform> Drop for FrontendCore<P> {
    // Save on exit
    fn drop(&mut self) {
        self.save_environment();
    }
}

async fn initialize_machine<P: Platform>(
    program_manager: Arc<ProgramManager>,
    program_database: Arc<ProgramDatabase>,
    machine_factories: Arc<FactoryManager<P>>,
    roms: Vec<RomId>,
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

    construct_machine(program_manager, machine_factories, specification).await
}

async fn construct_machine<P: Platform>(
    program_manager: Arc<ProgramManager>,
    machine_factories: Arc<FactoryManager<P>>,
    specification: Manifest,
) -> Option<SealedMachineBuilder<P>> {
    let program_id = specification.id.clone();
    let machine_builder = Machine::build(Some(specification), program_manager);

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
