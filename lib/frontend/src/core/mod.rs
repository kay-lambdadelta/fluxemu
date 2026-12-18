use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
};

use fluxemu_database::ProgramDatabase;
use fluxemu_environment::Environment;
#[cfg(feature = "shader-support")]
use fluxemu_graphics::api::GraphicsApi;
use fluxemu_graphics::shader::ShaderSource;
use fluxemu_identity::{Avatar, Identity, PlayerName, Profile, ProfileError, Seed};
use fluxemu_input::host::HostInputDeviceInstanceId;
use fluxemu_program::{ListingProblem, ProgramId, ProgramManager, RomId, RomStoreSpecification};
use fluxemu_runtime::machine::Machine;
use indexmap::IndexMap;
use tokio::{
    runtime::Handle,
    sync::{
        OnceCell,
        mpsc::{UnboundedReceiver, error::TryRecvError, unbounded_channel},
    },
    task::JoinHandle,
};

use self::{input::HostInputDeviceState, machine::MachineContext, session::Session};
pub use self::{
    input::{HostInputDeviceView, InputRouting},
    machine::LoadSnapshotError,
    session::{LiveInputChange, LiveInputTarget, SessionId},
};
#[cfg(feature = "shader-support")]
use crate::shader::{ShaderManager, ShaderScan};
use crate::{
    Platform,
    audio::{AudioRuntime, mixer::AudioMixer},
    library::{LibraryEntry, LibraryKey, LibraryUpdate, scan_library},
    machine::FactoryManager,
    simulation_controller::Controller,
    spawn::spawn,
};

mod input;
mod machine;
mod session;
mod slots;

struct LibraryScan {
    task: JoinHandle<()>,
    receiver: UnboundedReceiver<LibraryUpdate>,
}

#[derive(Debug, Clone)]
pub enum FrontendEvent {
    MenuToggleRequested,
    DebugOverlayToggleRequested,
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
    identity: Arc<OnceCell<Arc<Identity>>>,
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
            identity: Arc::new(OnceCell::new()),
            avatar: P::load_avatar().unwrap_or_else(|error| {
                tracing::error!("Could not load the profile picture: {}", error);

                None
            }),
        };

        core.start_shader_scan();
        core.refresh_library();

        core
    }

    pub fn load_identity(&self) -> impl Future<Output = Arc<Identity>> + Send + 'static {
        let cell = self.identity.clone();
        #[cfg(not(target_family = "wasm"))]
        let runtime = self.runtime.clone();

        async move {
            let loaded = cell
                .get_or_try_init(|| async move {
                    let result = cfg_select! {
                        target_family = "wasm" => P::load_identity().await,
                        _ => runtime
                            .spawn(P::load_identity())
                            .await
                            .unwrap_or_else(|error| Err(Box::new(error))),
                    };

                    result.map(|seed| Arc::new(Identity::from_seed(&seed)))
                })
                .await;

            match loaded {
                Ok(identity) => identity.clone(),
                Err(error) => {
                    tracing::error!("Could not load the player identity: {}", error);

                    Arc::new(Identity::from_seed(&Seed::generate()))
                }
            }
        }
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

    pub fn audio_mixer(&self, session: SessionId) -> Option<&Arc<AudioMixer>> {
        self.sessions
            .get(&session)
            .map(|session| &session.audio_mixer)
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

    pub fn set_speed_locked(&mut self, session: SessionId, locked: bool) {
        let fast_forward_speed = self.environment.simulation.fast_forward_speed;

        if let Some(session) = self.sessions.get_mut(&session) {
            session.speed_locked = locked;
            session.apply_speed(fast_forward_speed);
        }
    }

    pub fn set_snapshot_loading_locked(&mut self, session: SessionId, locked: bool) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.snapshot_loading_locked = locked;
        }
    }

    pub fn can_load_snapshot(&self, session: SessionId) -> bool {
        self.sessions
            .get(&session)
            .is_some_and(|session| !session.snapshot_loading_locked)
    }

    pub fn set_live_input_target(&mut self, session: SessionId, target: LiveInputTarget) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.live_input_target = target;
        }
    }

    pub fn drain_events(&mut self) -> impl Iterator<Item = FrontendEvent> + use<P> {
        std::mem::take(&mut self.events).into_iter()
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

    pub fn save_environment(&self) {
        if let Err(err) = P::save_environment(&self.environment) {
            tracing::error!("Could not save environment: {}", err);
        }
    }
}

impl<P: Platform> Drop for FrontendCore<P> {
    // Save on exit
    fn drop(&mut self) {
        self.save_environment();
    }
}
