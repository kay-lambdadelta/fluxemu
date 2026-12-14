use std::ops::RangeInclusive;

use egui::{
    Align, Button, CentralPanel, ComboBox, Grid, Layout, Panel, ScrollArea, Slider, Ui,
    ViewportCommand, vec2,
};
use fluxemu_environment::graphics::GraphicsApi;
use fluxemu_frontend::Platform;
use rust_i18n::t;
use strum::{EnumIter, IntoEnumIterator};

use crate::{Frontend, icon};

const SIDEBAR_WIDTH: f32 = 160.0;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, EnumIter)]
pub enum SettingsCategory {
    #[default]
    Profile,
    Graphics,
    Audio,
    Simulation,
    RomStores,
}

impl SettingsCategory {
    fn label(self) -> String {
        match self {
            Self::Profile => t!("settings.profile").into_owned(),
            Self::Graphics => t!("settings.graphics").into_owned(),
            Self::Audio => t!("settings.audio").into_owned(),
            Self::Simulation => t!("settings.simulation").into_owned(),
            Self::RomStores => t!("rom_stores.heading").into_owned(),
        }
    }
}

impl<P: Platform> Frontend<P> {
    pub fn handle_settings(&mut self, ui: &mut Ui) {
        let mut save_clicked = false;

        Panel::left("settings_categories")
            .resizable(false)
            .exact_size(SIDEBAR_WIDTH)
            .show(ui, |ui| {
                ui.add_space(4.0);

                for category in SettingsCategory::iter() {
                    let selected = self.settings_category == category;

                    if ui
                        .add_sized(
                            vec2(ui.available_width(), 28.0),
                            Button::selectable(selected, category.label()),
                        )
                        .clicked()
                    {
                        self.settings_category = category;
                    }
                }

                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    ui.add_space(4.0);
                    save_clicked = ui
                        .add_sized(
                            vec2(ui.available_width(), 28.0),
                            Button::new((icon::SAVE, t!("settings.save").into_owned())),
                        )
                        .on_hover_text(t!("settings.save_hint"))
                        .clicked();
                    ui.separator();
                });
            });

        if save_clicked {
            self.core.save_environment();
        }

        CentralPanel::default_margins().show(ui, |ui| {
            ui.heading(self.settings_category.label());
            ui.separator();
            ui.add_space(6.0);

            ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| match self.settings_category {
                    SettingsCategory::Profile => self.show_profile(ui),
                    SettingsCategory::Graphics => self.show_graphics_settings(ui),
                    SettingsCategory::Audio => self.show_audio_settings(ui),
                    SettingsCategory::Simulation => self.show_simulation_settings(ui),
                    SettingsCategory::RomStores => {
                        self.rom_store_editor.show(ui, &mut self.core);
                    }
                });
        });
    }

    fn show_graphics_settings(&mut self, ui: &mut Ui) {
        settings_grid("graphics_settings").show(ui, |ui| {
            let environment = self.core.environment_mut();

            ui.label(t!("settings.fullscreen"));
            if ui
                .toggle_value(&mut environment.graphics.fullscreen, icon::FULLSCREEN)
                .changed()
            {
                ui.send_viewport_cmd(ViewportCommand::Fullscreen(environment.graphics.fullscreen));
            }
            ui.end_row();

            ui.label(t!("settings.graphics_api"))
                .on_hover_text(t!("settings.requires_restart"));
            ComboBox::from_id_salt("graphics_api")
                .selected_text(environment.graphics.api.to_string())
                .show_ui(ui, |ui| {
                    for api in GraphicsApi::iter() {
                        ui.selectable_value(&mut environment.graphics.api, api, api.to_string());
                    }
                });
            ui.end_row();

            let current_shader = environment.graphics.shader.clone();
            let mut selected_shader = None;

            ui.label(t!("settings.shader"));
            ui.horizontal(|ui| {
                ComboBox::from_id_salt("shader")
                    .selected_text(current_shader.display().to_string())
                    .show_ui(ui, |ui| {
                        for shader in self.core.available_shaders() {
                            if ui
                                .selectable_label(
                                    *shader == current_shader,
                                    shader.display().to_string(),
                                )
                                .clicked()
                            {
                                selected_shader = Some(shader.clone());
                            }
                        }
                    });

                if ui
                    .button(icon::REFRESH_CW)
                    .on_hover_text(t!("settings.reload_shaders_hint"))
                    .clicked()
                {
                    self.core.reload_shaders();
                }
            });

            if let Some(shader) = selected_shader {
                self.core.set_shader(shader);
            }
            ui.end_row();
        });
    }

    fn show_audio_settings(&mut self, ui: &mut Ui) {
        settings_grid("audio_settings").show(ui, |ui| {
            let old_volume = self.core.environment().audio.volume;
            let mut volume = old_volume;

            ui.label(t!("settings.volume"));
            ui.add(
                Slider::new(&mut volume, 0.0..=1.0)
                    .custom_formatter(|value, _| format!("{:.0}%", value * 100.0))
                    .custom_parser(|text| {
                        text.replace('%', "")
                            .trim()
                            .parse::<f64>()
                            .map(|percentage| percentage / 100.0)
                            .ok()
                    }),
            );
            ui.end_row();

            if volume != old_volume {
                self.core.set_volume(volume);
            }
        });
    }

    fn show_simulation_settings(&mut self, ui: &mut Ui) {
        settings_grid("simulation_settings").show(ui, |ui| {
            let old_speed = self.core.speed(self.session).unwrap_or(1.0);
            let old_fast_forward_speed = self.core.environment().simulation.fast_forward_speed;
            let mut speed = old_speed;
            let mut fast_forward_speed = old_fast_forward_speed;

            ui.label(t!("settings.speed"));
            ui.add(speed_slider(&mut speed, 0.1..=4.0));
            ui.end_row();

            ui.label(t!("settings.fast_forward_speed"));
            ui.add(speed_slider(&mut fast_forward_speed, 1.0..=16.0));
            ui.end_row();

            if speed != old_speed {
                self.core.set_speed(self.session, speed);
            }

            if fast_forward_speed != old_fast_forward_speed {
                self.core.set_fast_forward_speed(fast_forward_speed);
            }
        });
    }
}

fn settings_grid(id: &str) -> Grid {
    Grid::new(id).num_columns(2).spacing(vec2(16.0, 10.0))
}

fn speed_slider(speed: &mut f32, range: RangeInclusive<f32>) -> Slider<'_> {
    Slider::new(speed, range)
        .logarithmic(true)
        .custom_formatter(|value, _| format!("{value:.2}x"))
        .custom_parser(|text| text.replace('x', "").trim().parse::<f64>().ok())
}
