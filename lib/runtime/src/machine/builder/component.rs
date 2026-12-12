use std::{
    any::Any, borrow::Cow, collections::HashMap, marker::PhantomData, ops::RangeInclusive,
    sync::Arc,
};

use bytes::Bytes;
use fluxemu_graphics::api::GraphicsApi;
use fluxemu_input::InputId;
use fluxemu_platform::Platform;
use fluxemu_program::{ProgramManager, RomId};
use rand::SeedableRng;

use crate::{
    component::{Component, ComponentHandle, TaskEntry, config::ComponentConfig},
    graphics::{DisplayGeometry, GraphicsRequirements, Handle},
    input::{GuestInput, GuestInputDevice},
    machine::builder::{ComponentLateInitializer, MachineBuilder, MachineError, RomRequirement},
    memory::{Address, AddressSpaceId, MemoryMapCommand},
    path::{ComponentPath, ResourcePath},
    persistence::PersistentRandomGenerator,
    scheduler::{
        Period,
        event::EventMode,
        task::{self, Mode, Task},
    },
};

/// Overall data extracted from components needed for machine initialization
pub(super) struct ComponentData<P: Platform> {
    pub late_initializer: ComponentLateInitializer<P>,
    pub graphics_requirements: GraphicsRequirements<P::GraphicsApi>,
    pub tasks: HashMap<Cow<'static, str>, TaskEntry>,
    pub bus_masters: Vec<AddressSpaceId>,
}

impl<P: Platform> ComponentData<P> {
    pub fn new<B: ComponentConfig<P>>() -> Self {
        Self {
            late_initializer: Box::new(|component, data| {
                let component: &mut B::Component =
                    (component as &mut dyn Any).downcast_mut().unwrap();

                B::late_initialize(component, data);
            }),
            graphics_requirements: GraphicsRequirements::default(),
            tasks: HashMap::new(),
            bus_masters: Vec::new(),
        }
    }
}

/// Builder for a component
///
/// This is used as a way for components to construct themselves
pub struct ComponentBuilder<'a, P: Platform, C: Component> {
    pub(super) machine_builder: &'a mut MachineBuilder<P>,
    pub(super) component_data: &'a mut ComponentData<P>,
    pub(super) path: &'a ComponentPath,
    pub(super) _phantom: PhantomData<C>,
}

impl<P: Platform, C: Component> ComponentBuilder<'_, P, C> {
    /// Resulting path of the component
    pub fn path(&self) -> &ComponentPath {
        self.path
    }

    pub async fn open_rom(
        &self,
        id: RomId,
        requirement: RomRequirement,
    ) -> Result<Option<Bytes>, MachineError> {
        self.machine_builder.open_rom(id, requirement).await
    }

    pub fn program_manager(&self) -> &ProgramManager {
        self.machine_builder.program_manager()
    }

    pub fn random_generator(&self) -> PersistentRandomGenerator {
        let seed = blake3::keyed_hash(&self.machine_builder.seed, self.path.to_string().as_bytes());

        PersistentRandomGenerator::from_seed(*seed.as_bytes())
    }

    /// Insert a component into the machine
    pub fn component<B: ComponentConfig<P>>(
        self,
        name: impl Into<Cow<'static, str>>,
        config: B,
    ) -> Result<(Self, ComponentHandle<B::Component>), MachineError> {
        let component_path = self.path.join(&name.into()).unwrap();

        let id = self
            .machine_builder
            .insert_component_with_path(component_path.clone(), config)?;

        Ok((self, ComponentHandle::new(id, component_path)))
    }

    /// Insert a component with a default config
    pub fn default_component<B: ComponentConfig<P> + Default>(
        self,
        name: impl Into<Cow<'static, str>>,
    ) -> Result<(Self, ComponentHandle<B::Component>), MachineError> {
        let config = B::default();

        self.component(name, config)
    }

    pub fn audio_channel(self, name: impl Into<Cow<'static, str>>) -> (Self, ResourcePath) {
        let resource_path = self.path.clone().into_resource(name).unwrap();

        assert!(
            self.machine_builder
                .audio_channels
                .insert(resource_path.clone()),
            "Duplicate audio channel path: {resource_path}"
        );

        (self, resource_path)
    }

    pub fn framebuffer(
        self,
        name: impl Into<Cow<'static, str>>,
        display_geometry: DisplayGeometry,
        produce_initial_framebuffer: impl FnOnce(
            &mut C,
            &ResourcePath,
        )
            -> Handle<<P::GraphicsApi as GraphicsApi>::Framebuffer>
        + Send
        + Sync
        + 'static,
    ) -> (Self, ResourcePath) {
        let resource_path = self.path.clone().into_resource(name).unwrap();

        let previous = self.machine_builder.framebuffer_late_initializers.insert(
            resource_path.clone(),
            Box::new(|component, path| {
                let component = (component as &mut dyn Any).downcast_mut().unwrap();

                produce_initial_framebuffer(component, path)
            }),
        );

        assert!(
            previous.is_none(),
            "Duplicate framebuffer path: {resource_path}"
        );

        self.machine_builder
            .framebuffer_display_geometries
            .insert(resource_path.clone(), display_geometry);

        (self, resource_path)
    }

    /// Create a input device resource that this component owns
    pub fn input<T: GuestInput>(
        self,
        name: impl Into<Cow<'static, str>>,
        default_mappings: impl IntoIterator<Item = (InputId, T)>,
    ) -> (Self, Arc<GuestInputDevice<T>>) {
        let resource_path = self.path.clone().into_resource(name).unwrap();

        let device = Arc::new(GuestInputDevice::new(
            resource_path.clone(),
            default_mappings,
        ));

        let previous = self
            .machine_builder
            .input_devices
            .insert(resource_path.clone(), device.clone());

        assert!(
            previous.is_none(),
            "Duplicate input device path: {resource_path}"
        );

        (self, device)
    }

    /// Creates a mutable memory region
    pub fn memory(
        self,
        name: impl Into<Cow<'static, str>>,
        size: usize,
        initial_contents: impl IntoIterator<Item = (RangeInclusive<Address>, Bytes)>,
    ) -> (Self, ResourcePath) {
        let path = self.path.clone().into_resource(name).unwrap();
        self.machine_builder
            .insert_memory_region(path.clone(), size, false, initial_contents);

        (self, path)
    }

    /// Creates a mutable memory region that will be committed to saves
    pub fn save_memory(
        self,
        name: impl Into<Cow<'static, str>>,
        size: usize,
        initial_contents: impl IntoIterator<Item = (RangeInclusive<Address>, Bytes)>,
    ) -> (Self, ResourcePath) {
        let path = self.path.clone().into_resource(name).unwrap();
        self.machine_builder
            .insert_memory_region(path.clone(), size, true, initial_contents);

        (self, path)
    }

    pub fn map_memory(
        self,
        address_space: AddressSpaceId,
        commands: impl IntoIterator<Item = MemoryMapCommand>,
    ) -> Self {
        self.machine_builder
            .insert_memory_map_commands(address_space, commands);

        self
    }

    pub fn schedule_event<C2: Component>(
        self,
        target_path: &ComponentPath,
        time: Period,
        event_mode: EventMode,
        data: C2::Event,
    ) -> Self {
        self.machine_builder.scheduler.queue.schedule_event(
            target_path.clone(),
            time,
            event_mode,
            Box::new(data),
        );

        self
    }

    pub fn add_graphics_requirements(
        self,
        requirements: GraphicsRequirements<P::GraphicsApi>,
    ) -> Self {
        self.component_data.graphics_requirements =
            self.component_data.graphics_requirements.clone() | requirements;

        self
    }

    /// Set the bus master for this component, so synchronization occurs on bus remaps
    pub fn bus_master(self, address_space: AddressSpaceId) -> Self {
        assert!(
            self.machine_builder
                .address_spaces
                .contains_key(&address_space),
            "Address space does not exist"
        );

        if !self.component_data.bus_masters.contains(&address_space) {
            self.component_data.bus_masters.push(address_space);
        }

        self
    }

    pub fn task(
        self,
        name: impl Into<Cow<'static, str>>,
        mode: task::Mode,
        task: impl Task<Component = C>,
    ) -> Self {
        let name = name.into();

        if mode == Mode::Always {
            let path = self.path.clone().into_resource(name.clone()).unwrap();

            self.machine_builder
                .scheduler
                .queue
                .reschedule_task(path, Period::ZERO);
        }

        let previous = self
            .component_data
            .tasks
            .insert(name.clone(), TaskEntry::new(mode, task));

        assert!(previous.is_none(), "Duplicate task name: {name}");

        self
    }
}
