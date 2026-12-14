//! Generic multiplatform frontend implementation for fluxemu

mod file_browser;
mod icon;
mod input;
mod library;
mod marquee;
mod menu_panel;
mod profile;
pub mod rendering;
mod rom_stores;
mod settings;
mod simulation_controller;
mod slots;
mod utils;

use std::{f32::consts::FRAC_PI_4, sync::Arc};

use egui::{
    Align, Align2, CentralPanel, FontDefinitions, FontId, Frame, FullOutput, Id, Layout, RawInput,
    Sense, Vec2, ViewportCommand, vec2,
};
use fluxemu_frontend::{
    FrontendCore, FrontendEvent, Platform, SessionId, SlotKind, notification::NotificationReceiver,
};
use fluxemu_runtime::machine::{Machine, builder::SealedMachineBuilder};
use palette::{
    WithAlpha,
    named::{BLACK, WHITE},
};

use crate::{
    file_browser::{FileBrowser, FileBrowserState},
    input::translator::EguiInputTranslator,
    library::{Library, LibraryState},
    marquee::NotificationMarquee,
    menu_panel::{MenuPanel, TabId},
    profile::ProfileEditor,
    rendering::EguiCapableGraphicsRuntime,
    rom_stores::RomStoreEditor,
    settings::SettingsCategory,
    slots::SlotList,
    utils::{allocate_fill_aspect, paint_focus_outline, setup_egui_context, to_egui_color},
};

rust_i18n::i18n!("locales", fallback = "en");

pub struct Frontend<P: Platform> {
    core: FrontendCore<P>,
    session: SessionId,
    notifications: NotificationReceiver,
    egui_context: egui::Context,
    file_browser_state: FileBrowserState,
    library_state: LibraryState,
    menu_panel: MenuPanel,
    snapshot_slots: SlotList,
    save_slots: SlotList,
    rom_store_editor: RomStoreEditor,
    settings_category: SettingsCategory,
    simulation_controller_ui_state: simulation_controller::State,
    profile_editor: ProfileEditor,
    debug_overlay_visible: bool,
    notification_marquee: NotificationMarquee,
    font_definitions: FontDefinitions,
    egui_input_translator: EguiInputTranslator,
    initial_fullscreen_applied: bool,
    /// ID of area where framebuffers will be drawn
    machine_view_area: Id,
}

impl<P: Platform> Frontend<P> {
    pub fn new(
        core: FrontendCore<P>,
        session: SessionId,
        notifications: NotificationReceiver,
        font_definitions: FontDefinitions,
    ) -> Self {
        let file_browser_state =
            FileBrowserState::new(core.environment().file_browser_home_directory.clone());
        let rom_store_editor = RomStoreEditor::new(&core.environment().rom_stores);

        Self {
            core,
            session,
            notifications,
            egui_context: setup_egui_context(font_definitions.clone()),
            file_browser_state,
            library_state: LibraryState::default(),
            menu_panel: MenuPanel::default(),
            snapshot_slots: SlotList::default(),
            save_slots: SlotList::default(),
            rom_store_editor,
            settings_category: SettingsCategory::default(),
            simulation_controller_ui_state: simulation_controller::State::default(),
            profile_editor: ProfileEditor::default(),
            debug_overlay_visible: false,
            notification_marquee: NotificationMarquee::default(),
            font_definitions,
            egui_input_translator: EguiInputTranslator::default(),
            initial_fullscreen_applied: false,
            machine_view_area: Id::unique(format!(
                "{}/machine_framebuffer_display_area",
                env!("CARGO_CRATE_NAME")
            )),
        }
    }

    pub fn egui_context(&self) -> &egui::Context {
        &self.egui_context
    }

    pub fn machine(&self) -> Option<&Arc<Machine>> {
        self.core.machine(self.session)
    }

    pub fn maybe_reset_graphics_to_meet_machine_requirements(
        &mut self,
        callback: impl FnOnce(&egui::Context, &SealedMachineBuilder<P>),
    ) {
        if !self.core.has_pending_machine(self.session) {
            return;
        }

        self.egui_context = setup_egui_context(self.font_definitions.clone());
        let egui_context = self.egui_context.clone();

        self.core
            .start_pending_machine(self.session, |sealed_machine_builder| {
                callback(&egui_context, sealed_machine_builder)
            });

        self.simulation_controller_ui_state = simulation_controller::State::default();
        self.set_machine_focus(true);
        self.menu_panel.is_expanded = false;
        self.menu_panel.current_tab = TabId::Machine;
    }

    pub fn run(
        &mut self,
        mut external_input: RawInput,
        graphics_runtime: &mut P::GraphicsRuntime,
    ) -> FullOutput
    where
        P::GraphicsRuntime: EguiCapableGraphicsRuntime,
    {
        external_input
            .events
            .extend(self.egui_input_translator.drain_events());

        self.core.poll(graphics_runtime);
        self.handle_core_events();

        let full_output = self.egui_context.clone().run_ui(external_input, |ui| {
            if !std::mem::replace(&mut self.initial_fullscreen_applied, true) {
                ui.send_viewport_cmd(ViewportCommand::Fullscreen(
                    self.core.environment().graphics.fullscreen,
                ));
            }

            self.notification_marquee.show(ui);

            self.menu_panel.machine_running = self.core.machine(self.session).is_some();
            ui.add(&mut self.menu_panel);

            // Remove the margin on the machine tab
            let panel_frame = if let TabId::Machine = self.menu_panel.current_tab {
                Frame::central_panel(ui.style()).inner_margin(0.0)
            } else {
                Frame::central_panel(ui.style())
            };

            CentralPanel::default().frame(panel_frame).show(ui, |ui| {
                ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| {
                    Frame::new().show(ui, |ui| match self.menu_panel.current_tab {
                        TabId::Machine => {
                            self.draw_machine_view_area(ui, graphics_runtime);
                        }
                        TabId::Library => {
                            ui.add(Library {
                                state: &mut self.library_state,
                                core: &mut self.core,
                                session: self.session,
                            });
                        }
                        TabId::Snapshots => {
                            self.handle_slots(ui, SlotKind::Snapshot, graphics_runtime);
                        }
                        TabId::Saves => self.handle_slots(ui, SlotKind::Save, graphics_runtime),
                        TabId::FileBrowser => {
                            ui.add(FileBrowser {
                                state: &mut self.file_browser_state,
                                core: &mut self.core,
                                session: self.session,
                            });
                        }
                        TabId::Settings => {
                            self.handle_settings(ui);
                        }
                    });
                });
            });

            paint_focus_outline(ui.ctx(), self.machine_view_area);
        });

        // Pick up anything the UI caused this frame
        self.handle_core_events();

        full_output
    }

    fn handle_core_events(&mut self) {
        for notification in self.notifications.drain() {
            self.notification_marquee.push(notification);
            self.egui_context.request_repaint();
        }

        for event in self.core.drain_events() {
            match event {
                FrontendEvent::MenuToggleRequested => {
                    if self.core.machine(self.session).is_none()
                        || self.menu_panel.current_tab != TabId::Machine
                    {
                        continue;
                    }

                    if self.menu_panel.is_expanded {
                        self.core.resume_machine(self.session);
                        self.set_machine_focus(true);
                        self.menu_panel.is_expanded = false;
                    } else {
                        self.core.pause_machine(self.session);
                        self.set_machine_focus(false);
                        self.menu_panel.is_expanded = true;
                    }
                }
                FrontendEvent::DebugOverlayToggleRequested => {
                    self.debug_overlay_visible = !self.debug_overlay_visible;
                    self.egui_context.request_repaint();
                }
            }
        }
    }

    fn draw_machine_view_area(
        &mut self,
        ui: &mut egui::Ui,
        graphics_runtime: &mut P::GraphicsRuntime,
    ) where
        P::GraphicsRuntime: EguiCapableGraphicsRuntime,
    {
        let mut resume_requested = false;

        if let Some(controller) = self.core.controller(self.session) {
            let shader = self.core.shader().cloned();

            let Some(callback) =
                self.core
                    .read_framebuffer(self.session, |framebuffer, display_geometry| {
                        let size = display_geometry.display_size(framebuffer);

                        let (rect, response) =
                            allocate_fill_aspect(ui, size, self.machine_view_area, Sense::click());

                        resume_requested = response.clicked() && controller.get_paused();

                        graphics_runtime.produce_callback_for_framebuffer(
                            rect,
                            framebuffer,
                            display_geometry.resolve_display_rectangle(framebuffer),
                            shader.as_ref(),
                        )
                    })
            else {
                self.egui_context.request_repaint();

                return;
            };

            let rect = callback.rect;
            let painter = ui.painter_at(rect);

            painter.add(callback);

            if controller.get_paused() {
                // Grey out framebuffer
                painter.rect_filled(rect, 0.0, to_egui_color(BLACK.with_alpha(140)));

                paint_pause_grid(&painter, rect, ui.input(|input| input.time));
            }

            // Repaint as soon as possible, in reality limited to vsync
            self.egui_context.request_repaint();

            if self.debug_overlay_visible {
                let ui_state = &mut self.simulation_controller_ui_state;

                ui_state.update(controller);
                ui_state.show_overlay(ui.ctx(), rect.min + ui.spacing().window_margin.left_top());
            }
        }

        if resume_requested {
            self.menu_panel.is_expanded = false;
            self.core.resume_machine(self.session);
            self.set_machine_focus(true);
        }
    }

    /// Check if any framebuffer currently has UI focus
    pub fn machine_has_focus(&self) -> bool {
        self.egui_context
            .memory(|memory| memory.has_focus(self.machine_view_area))
    }

    /// Set the focus state of the machine
    pub fn set_machine_focus(&mut self, focus: bool) {
        self.egui_context.memory_mut(|memory| {
            if focus {
                memory.request_focus(self.machine_view_area);
            } else {
                memory.surrender_focus(self.machine_view_area);
            }
        })
    }
}

/// Draw a staggered grid of pause symbols that pans and scales to the machine view
fn paint_pause_grid(painter: &egui::Painter, rect: egui::Rect, time: f64) {
    const ICON_SCALE: f32 = 0.125;
    const SPACING_SCALE: f32 = 1.5;
    const SPEED_SCALE: f32 = 0.27;
    const ICON_SIZE_STEP: f32 = 4.0;

    let icon_size =
        (rect.width().min(rect.height()) * ICON_SCALE / ICON_SIZE_STEP).round() * ICON_SIZE_STEP;
    let icon_size = icon_size.max(ICON_SIZE_STEP);
    let spacing = icon_size * SPACING_SCALE;
    let speed = icon_size * SPEED_SCALE;

    let color = to_egui_color(WHITE.with_alpha(160));
    let galley = painter.layout_no_wrap(
        icon::PAUSE.to_string(),
        FontId::proportional(icon_size),
        color,
    );

    // Wrap vertically every two rows so the row stagger lines up
    let distance = Vec2::angled(FRAC_PI_4) * time as f32 * speed;
    let scroll = vec2(
        distance.x.rem_euclid(spacing),
        distance.y.rem_euclid(spacing * 2.0),
    );
    let origin = rect.min + scroll - vec2(spacing * 2.0, spacing * 2.0);

    let columns = (rect.width() / spacing).ceil() as usize + 3;
    let rows = (rect.height() / spacing).ceil() as usize + 3;

    for row in 0..rows {
        let stagger = if row % 2 == 0 { 0.0 } else { spacing / 2.0 };

        for column in 0..columns {
            let position = origin + vec2(column as f32 * spacing + stagger, row as f32 * spacing);

            let top_left = Align2::CENTER_CENTER
                .anchor_size(position, galley.size())
                .min;

            painter.galley(top_left, galley.clone(), color);
        }
    }
}
