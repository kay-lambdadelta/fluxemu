use std::{sync::Arc, time::Instant};

use egui::{Context, ViewportId, ViewportInfo};
use fluxemu_database::ProgramDatabase;
use fluxemu_environment::Environment;
use fluxemu_frontend::{
    FrontendCore,
    graphics::{DisplayContext, GraphicsRuntime, ProducableGraphicsRuntime},
    machine::FactoryManager,
    notification::NotificationReceiver,
};
use fluxemu_frontend_egui::{Frontend, rendering::EguiCapableGraphicsRuntime};
use fluxemu_input::{
    InputId, InputState,
    host::{HostInputDeviceInstanceId, HostInputDeviceKind},
};
use fluxemu_program::{ProgramManager, RomId};
use fluxemu_runtime::graphics::GraphicsRequirements;
use nalgebra::Vector2;
use palette::named::BLACK;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use tokio::runtime::Handle;
use winit::{
    application::ApplicationHandler,
    event::{ElementState, StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::WindowId,
};

use crate::{
    audio::CpalAudioRuntime,
    event_loop::windowing::key::winit2key,
    font::load_fonts,
    gamepad::{GamepadContext, InputMessage, InputMessageSink},
    platform::DesktopPlatform,
};

mod key;

pub fn run<R: ProducableGraphicsRuntime<Window> + EguiCapableGraphicsRuntime>(
    runtime: Handle,
    environment: Environment,
    program_manager: Arc<ProgramManager>,
    program_database: Arc<ProgramDatabase>,
    machine_factories: FactoryManager<DesktopPlatform<R, true>>,
    initial_program: Option<Vec<RomId>>,
    notifications: NotificationReceiver,
) -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::with_user_event().build()?;
    let audio_runtime = CpalAudioRuntime::new().unwrap();

    let mut core = FrontendCore::new(
        runtime,
        environment,
        machine_factories,
        program_manager,
        program_database,
        audio_runtime,
    );
    let session = core.create_session(initial_program);
    let mut frontend = Frontend::new(core, session, notifications, load_fonts());

    frontend.register_gamepad(
        HostInputDeviceInstanceId::PLATFORM_RESERVED,
        "Keyboard",
        HostInputDeviceKind::Keyboard,
        false,
    );

    let gamepad_context = GamepadContext::new(&mut frontend);
    let event_loop_proxy = event_loop.create_proxy();

    match gamepad_context {
        Ok(mut context) => {
            let event_loop_proxy = event_loop_proxy.clone();

            std::thread::Builder::new()
                .name("Gamepad Poll Thread".to_string())
                .spawn(move || {
                    let mut sink = InputMessageSink(|message| {
                        let _ = event_loop_proxy.send_event(Message::Input(message));
                    });

                    loop {
                        if let Some(callback) = context.poll_gamepad_events(None) {
                            callback(&mut sink);
                        }
                    }
                })
                .unwrap();
        }
        Err(err) => {
            tracing::error!(
                "Gamepad context could not be created: {}, you will not have gamepad support",
                err
            );
        }
    }

    let mut me = WindowingEventLoop {
        frontend,
        windowing_context: None,
        event_loop_proxy,
        refresh_surface: false,
    };

    event_loop.run_app(&mut me)?;

    Ok(())
}

#[derive(Debug)]
enum Message {
    RedrawAt(Instant),
    Input(InputMessage),
}

struct WindowingContext<R> {
    window: Window,
    egui_winit_context: egui_winit::State,
    viewport_info: ViewportInfo,
    graphics_runtime: R,
}

struct WindowingEventLoop<R: GraphicsRuntime> {
    windowing_context: Option<WindowingContext<R>>,
    frontend: Frontend<DesktopPlatform<R, true>>,
    event_loop_proxy: EventLoopProxy<Message>,
    refresh_surface: bool,
}

impl<R: ProducableGraphicsRuntime<Window> + EguiCapableGraphicsRuntime> ApplicationHandler<Message>
    for WindowingEventLoop<R>
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
        let frontend = &self.frontend;

        let window = Window::new(event_loop);
        let graphics_runtime = R::new(&window, GraphicsRequirements::default());
        let egui_context = frontend.egui_context();

        setup_egui_context(egui_context, self.event_loop_proxy.clone(), window.clone());

        let egui_winit_context = egui_winit::State::new(
            egui_context.clone(),
            ViewportId::ROOT,
            &window,
            Some(window.0.scale_factor() as f32),
            window.0.theme(),
            Some(graphics_runtime.max_texture_side() as usize),
        );

        let mut viewport_info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut viewport_info, egui_context, &window.0, true);

        self.windowing_context = Some(WindowingContext {
            window,
            graphics_runtime,
            egui_winit_context,
            viewport_info,
        });
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let WindowingContext {
            window,
            graphics_runtime,
            egui_winit_context,
            viewport_info,
        } = self.windowing_context.as_mut().unwrap();
        let frontend = &mut self.frontend;

        let response = egui_winit_context.on_window_event(&window.0, &event);
        let repaint = response.repaint && event != WindowEvent::RedrawRequested;

        if repaint {
            window.0.request_redraw();
        }

        match event {
            WindowEvent::Resized(_) => {
                self.refresh_surface = true;
            }
            WindowEvent::RedrawRequested => {
                if std::mem::take(&mut self.refresh_surface) {
                    graphics_runtime.refresh_surface();
                }

                egui_winit::update_viewport_info(
                    viewport_info,
                    frontend.egui_context(),
                    &window.0,
                    false,
                );

                let mut raw_input = egui_winit_context.take_egui_input(&window.0);
                raw_input
                    .viewports
                    .insert(ViewportId::ROOT, viewport_info.clone());

                let mut full_output = frontend.run(raw_input, graphics_runtime);

                egui_winit_context
                    .handle_platform_output(&window.0, full_output.platform_output.clone());

                if let Some(viewport_output) =
                    full_output.viewport_output.get_mut(&ViewportId::ROOT)
                {
                    egui_winit::process_viewport_commands(
                        frontend.egui_context(),
                        viewport_info,
                        std::mem::take(&mut viewport_output.commands),
                        &window.0,
                        &mut Vec::new(),
                    );
                }

                graphics_runtime.present(frontend.egui_context(), BLACK, full_output);
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if !is_synthetic
                    && !event.repeat
                    && let Some(key) = winit2key(event.physical_key)
                {
                    frontend.insert_input(
                        HostInputDeviceInstanceId::PLATFORM_RESERVED,
                        InputId::Keyboard(key),
                        if event.state == ElementState::Pressed {
                            InputState::PRESSED
                        } else {
                            InputState::RELEASED
                        },
                    );
                }
            }
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        self.frontend
            .maybe_reset_graphics_to_meet_machine_requirements(
                |egui_context, sealed_machine_builder| {
                    let WindowingContext {
                        window,
                        graphics_runtime,
                        egui_winit_context,
                        ..
                    } = self.windowing_context.as_mut().unwrap();
                    setup_egui_context(egui_context, self.event_loop_proxy.clone(), window.clone());

                    // Reconfigure graphics backend
                    graphics_runtime.reconfigure(sealed_machine_builder.graphics_requirements());

                    *egui_winit_context = egui_winit::State::new(
                        egui_context.clone(),
                        ViewportId::ROOT,
                        &window,
                        Some(window.0.scale_factor() as f32),
                        window.0.theme(),
                        Some(graphics_runtime.max_texture_side() as usize),
                    );

                    // Immediately refresh since the backend changed
                    window.0.request_redraw();
                },
            );
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Message) {
        match event {
            Message::RedrawAt(at) => {
                event_loop.set_control_flow(ControlFlow::WaitUntil(at));
            }
            Message::Input(message) => {
                message.apply(&mut self.frontend);
            }
        }
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        // Timer ran out. Redraw and return to waiting
        if let StartCause::ResumeTimeReached { .. } = cause {
            let WindowingContext { window, .. } = self.windowing_context.as_mut().unwrap();

            event_loop.set_control_flow(ControlFlow::Wait);
            window.0.request_redraw();
        }
    }
}

fn setup_egui_context(
    context: &Context,
    event_loop_proxy: EventLoopProxy<Message>,
    window: Window,
) {
    context.set_request_repaint_callback(move |info| {
        if info.delay.is_zero() {
            window.0.request_redraw();
        } else {
            let at = Instant::now() + info.delay;
            let _ = event_loop_proxy.send_event(Message::RedrawAt(at));
        }
    });
}

#[derive(Debug, Clone)]
pub struct Window(pub Arc<winit::window::Window>);

impl Window {
    pub fn new(event_loop: &ActiveEventLoop) -> Self {
        let window_attributes = winit::window::Window::default_attributes()
            .with_title("FluxEMU")
            .with_resizable(true)
            .with_transparent(false)
            .with_decorations(true);

        Window(Arc::new(
            event_loop.create_window(window_attributes).unwrap(),
        ))
    }
}

impl HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.0.display_handle()
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.0.window_handle()
    }
}

impl DisplayContext for Window {
    fn dimensions(&self) -> Vector2<u32> {
        let size = self.0.inner_size();

        Vector2::new(size.width, size.height)
    }

    fn pre_present_notify(&mut self) {
        self.0.pre_present_notify();
    }
}
