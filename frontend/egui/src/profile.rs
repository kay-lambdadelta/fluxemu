use std::path::PathBuf;

use egui::{
    Align2, Color32, ColorImage, CornerRadius, FontId, Frame, Grid, Image, Sense, TextEdit,
    TextureHandle, TextureOptions, Ui, vec2,
};
use fluxemu_frontend::{AvatarError, FrontendCore, Platform, prepare_avatar};
use fluxemu_identity::Avatar;
use rust_i18n::t;
use tokio::task::JoinHandle;

use crate::Frontend;

const PREVIEW_SIDE: f32 = 64.0;

#[derive(Default)]
pub struct ProfileEditor {
    name: Option<String>,
    name_error: Option<String>,
    picture_path: String,
    preview: Option<Option<TextureHandle>>,
    import: Option<JoinHandle<Result<Avatar, AvatarError>>>,
    #[cfg(feature = "external-file-dialog")]
    picker: Option<JoinHandle<Option<rfd::FileHandle>>>,
    error: Option<String>,
}

impl<P: Platform> Frontend<P> {
    pub fn show_profile(&mut self, ui: &mut Ui) {
        self.poll_profile_jobs();

        let Self {
            core,
            profile_editor: editor,
            ..
        } = self;
        let name = editor
            .name
            .get_or_insert_with(|| core.profile().name.into_string());

        Grid::new("profile_settings")
            .num_columns(2)
            .spacing(vec2(16.0, 10.0))
            .show(ui, |ui| {
                ui.label(t!("settings.name"));
                ui.vertical(|ui| {
                    if ui.add(TextEdit::singleline(name)).changed() {
                        editor.name_error = core
                            .set_profile_name(name.clone())
                            .err()
                            .map(|error| error.to_string());
                    }

                    if let Some(error) = &editor.name_error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                });
                ui.end_row();

                ui.label(t!("settings.picture"));
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let preview = editor.preview.get_or_insert_with(|| {
                            let avatar = core.profile().avatar?;

                            Some(preview_texture(ui, &avatar))
                        });

                        let preview_size = vec2(PREVIEW_SIDE, PREVIEW_SIDE);

                        match preview {
                            Some(texture) => {
                                ui.add(
                                    Image::new(&*texture)
                                        .fit_to_exact_size(preview_size)
                                        .corner_radius(CornerRadius::same(6)),
                                );
                            }
                            None => {
                                Frame::group(ui.style())
                                    .inner_margin(0.0)
                                    .corner_radius(CornerRadius::same(6))
                                    .show(ui, |ui| {
                                        let (rect, _) =
                                            ui.allocate_exact_size(preview_size, Sense::hover());
                                        ui.painter().text(
                                            rect.center(),
                                            Align2::CENTER_CENTER,
                                            t!("settings.no_picture"),
                                            FontId::proportional(11.0),
                                            ui.visuals().weak_text_color(),
                                        );
                                    });
                            }
                        }

                        ui.vertical(|ui| {
                            if editor.import.is_some() {
                                ui.spinner();
                            } else {
                                #[cfg(feature = "external-file-dialog")]
                                if P::EXTERNAL_FILE_DIALOGS_SUPPORTED
                                    && ui
                                        .button((
                                            crate::icon::FOLDER_OPEN,
                                            t!("settings.load_picture").into_owned(),
                                        ))
                                        .clicked()
                                    && editor.picker.is_none()
                                {
                                    let context = ui.ctx().clone();

                                    editor.picker = Some(core.runtime().spawn(async move {
                                        let extensions: Vec<_> =
                                            fluxemu_frontend::supported_avatar_extensions()
                                                .collect();
                                        let file = rfd::AsyncFileDialog::new()
                                            .add_filter("image", &extensions)
                                            .pick_file()
                                            .await;

                                        context.request_repaint();

                                        file
                                    }));
                                }

                                if core.profile().avatar.is_some()
                                    && ui.button(t!("settings.remove_picture")).clicked()
                                {
                                    match core.set_avatar(None) {
                                        Ok(()) => editor.preview = None,
                                        Err(error) => editor.error = Some(error.to_string()),
                                    }
                                }
                            }
                        });
                    });

                    if !cfg!(feature = "external-file-dialog")
                        || !P::EXTERNAL_FILE_DIALOGS_SUPPORTED
                    {
                        ui.horizontal(|ui| {
                            ui.add(
                                TextEdit::singleline(&mut editor.picture_path)
                                    .hint_text(t!("settings.picture_path_hint")),
                            );

                            if ui.button(t!("settings.load_picture")).clicked()
                                && editor.import.is_none()
                            {
                                let path = PathBuf::from(editor.picture_path.trim());
                                editor.import = Some(spawn_import(core, path));
                            }
                        });
                    }

                    if let Some(error) = &editor.error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                });
                ui.end_row();
            });
    }

    fn poll_profile_jobs(&mut self) {
        #[cfg(feature = "external-file-dialog")]
        if P::EXTERNAL_FILE_DIALOGS_SUPPORTED
            && self
                .profile_editor
                .picker
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
        {
            let picker = self.profile_editor.picker.take().unwrap();

            if let Ok(Some(file)) = self.core.runtime().block_on(picker) {
                let path = file.path().to_path_buf();
                self.profile_editor.import = Some(spawn_import(&self.core, path));
            }
        }

        if self
            .profile_editor
            .import
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            let import = self.profile_editor.import.take().unwrap();

            self.profile_editor.error = match self.core.runtime().block_on(import) {
                Ok(Ok(avatar)) => match self.core.set_avatar(Some(avatar)) {
                    Ok(()) => {
                        self.profile_editor.preview = None;

                        None
                    }
                    Err(error) => Some(error.to_string()),
                },
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
        }

        if self.profile_editor.import.is_some() {
            self.egui_context.request_repaint();
        }
    }
}

fn spawn_import<P: Platform>(
    core: &FrontendCore<P>,
    path: PathBuf,
) -> JoinHandle<Result<Avatar, AvatarError>> {
    core.runtime()
        .spawn_blocking(move || prepare_avatar(&std::fs::read(path)?))
}

fn preview_texture(ui: &Ui, avatar: &Avatar) -> TextureHandle {
    let texture = avatar.texture();

    let pixels: Vec<_> = texture
        .iter_pixels()
        .map(|pixel| {
            Color32::from_rgba_unmultiplied(pixel.red, pixel.green, pixel.blue, pixel.alpha)
        })
        .collect();

    ui.ctx().load_texture(
        "profile-picture",
        ColorImage::new([texture.width(), texture.height()], pixels),
        TextureOptions::LINEAR,
    )
}
