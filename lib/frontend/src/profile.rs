use std::io::Cursor;

use fluxemu_graphics::texture::{Dynamic, Lanczos, RefTexture};
use fluxemu_identity::{AVATAR_SIDE, Avatar, ProfileError};
use image::{ImageFormat, ImageReader, Limits};
use nalgebra::Vector2;
use palette::Srgba;
use thiserror::Error;

const MAX_PICTURE_SIDE: u32 = 8192;

#[derive(Debug, Error)]
pub enum AvatarError {
    #[error(transparent)]
    Image(#[from] image::ImageError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Profile(#[from] ProfileError),
}

fn limits(max_side: u32) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);

    limits
}

pub fn supported_avatar_extensions() -> impl Iterator<Item = &'static str> {
    ImageFormat::all()
        .filter(ImageFormat::reading_enabled)
        .flat_map(|format| format.extensions_str().iter().copied())
}

pub fn prepare_avatar(picture: &[u8]) -> Result<Avatar, AvatarError> {
    let mut reader = ImageReader::new(Cursor::new(picture)).with_guessed_format()?;
    reader.limits(limits(MAX_PICTURE_SIDE));
    let pixels = reader.decode()?.into_rgba8();

    let (width, height) = pixels.dimensions();
    let texture = RefTexture::<Srgba<u8>>::from_storage(
        width as usize,
        height as usize,
        bytemuck::cast_slice(pixels.as_raw()),
    );

    let side = texture.width().min(texture.height());
    let offset = Vector2::new((texture.width() - side) / 2, (texture.height() - side) / 2);

    let square = texture.view::<Dynamic>(offset.x..offset.x + side, offset.y..offset.y + side);
    let avatar = square.resized::<Lanczos<3>>(AVATAR_SIDE as usize, AVATAR_SIDE as usize);

    Ok(Avatar::from_texture(avatar)?)
}
