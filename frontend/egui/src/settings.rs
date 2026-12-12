use std::ops::RangeInclusive;

use egui::{ComboBox, Grid, ScrollArea, Slider, Ui, ViewportCommand, WidgetText};
use fluxemu_environment::graphics::GraphicsApi;
use fluxemu_frontend::Platform;
use rust_i18n::t;
use strum::IntoEnumIterator;

use crate::{Frontend, icon};

impl<P: Platform> Frontend<P> {
    pub fn handle_settings(&mut self, ui: &mut Ui) {
        ui.horizontal_top(|ui| {
            if ui
                .button(t!("settings.save"))
                .on_hover_text(t!("settings.save_hint"))
                .clicked()
            {
                self.core.save_environment();
            }
        });
        ui.separator();

        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            section(ui, t!("settings.graphics"), |ui| {
                Grid::new("graphics_settings")
                    .num_columns(2)
                    .show(ui, |ui| {
                        let environment = self.core.environment_mut();

                        ui.label(t!("settings.fullscreen"));
                        if ui
                            .toggle_value(&mut environment.graphics.fullscreen, icon::FULLSCREEN)
                            .changed()
                        {
                            ui.send_viewport_cmd(ViewportCommand::Fullscreen(
                                environment.graphics.fullscreen,
                            ));
                        }

                        ui.end_row();

                        ui.label(t!("settings.graphics_api"))
                            .on_hover_text(t!("settings.requires_restart"));

                        ComboBox::from_id_salt("graphics_api")
                            .selected_text(environment.graphics.api.to_string())
                            .show_ui(ui, |ui| {
                                for api in GraphicsApi::iter() {
                                    ui.selectable_value(
                                        &mut environment.graphics.api,
                                        api,
                                        api.to_string(),
                                    );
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
                                .button(t!("settings.reload_shaders"))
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
            });

            section(ui, t!("settings.audio"), |ui| {
                Grid::new("audio_settings").num_columns(2).show(ui, |ui| {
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
            });

            section(ui, t!("settings.simulation"), |ui| {
                Grid::new("simulation_settings")
                    .num_columns(2)
                    .show(ui, |ui| {
                        let old_speed = self.core.speed(self.session).unwrap_or(1.0);
                        let old_fast_forward_speed =
                            self.core.environment().simulation.fast_forward_speed;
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
            });

            section(ui, t!("rom_stores.heading"), |ui| {
                self.rom_store_editor.show(ui, &mut self.core);
            });
        });
    }
}

fn speed_slider(speed: &mut f32, range: RangeInclusive<f32>) -> Slider<'_> {
    Slider::new(speed, range)
        .logarithmic(true)
        .custom_formatter(|value, _| format!("{value:.2}x"))
        .custom_parser(|text| text.replace('x', "").trim().parse::<f64>().ok())
}

fn section(ui: &mut Ui, title: impl Into<WidgetText>, add_contents: impl FnOnce(&mut Ui)) {
    ui.label(title.into().strong());
    add_contents(ui);
    ui.separator();
}
