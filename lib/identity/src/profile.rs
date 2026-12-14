use std::{
    fmt::{self, Display},
    io::Cursor,
    ops::Deref,
    str::FromStr,
};

use fluxemu_graphics::texture::OwnedTexture;
use image::{ExtendedColorType, ImageFormat, ImageReader, Limits, codecs::webp::WebPEncoder};
use palette::Srgba;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _, ser::Error as _};
use serde_with::{Bytes, DeserializeAs, SerializeAs};
use thiserror::Error;

pub const MAX_NAME_CHARACTERS: usize = 32;
pub const MAX_AVATAR_BYTES: usize = 128 * 1024;
pub const MAX_AVATAR_SIDE: u32 = 256;
pub const AVATAR_SIDE: u32 = 128;

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("Names cannot be empty")]
    EmptyName,
    #[error("Names are at most {MAX_NAME_CHARACTERS} characters")]
    NameTooLong,
    #[error("Names cannot contain control characters")]
    ControlCharacter,
    #[error("Profile pictures are at most {MAX_AVATAR_BYTES} bytes")]
    AvatarTooLarge,
    #[error("Profile pictures must be between 1x1 and {MAX_AVATAR_SIDE}x{MAX_AVATAR_SIDE} pixels")]
    InvalidAvatarDimensions,
    #[error(transparent)]
    Image(#[from] image::ImageError),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlayerName(String);

impl PlayerName {
    pub fn new(name: impl AsRef<str>) -> Result<Self, ProfileError> {
        let trimmed = name.as_ref().trim();

        if trimmed.is_empty() {
            return Err(ProfileError::EmptyName);
        }

        if trimmed.chars().count() > MAX_NAME_CHARACTERS {
            return Err(ProfileError::NameTooLong);
        }

        if trimmed.chars().any(char::is_control) {
            return Err(ProfileError::ControlCharacter);
        }

        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl Default for PlayerName {
    fn default() -> Self {
        Self("Player".to_owned())
    }
}

impl Deref for PlayerName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for PlayerName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Display for PlayerName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for PlayerName {
    type Err = ProfileError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

impl Serialize for PlayerName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PlayerName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;

        Self::new(text).map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Avatar(OwnedTexture<Srgba<u8>>);

impl Avatar {
    pub fn from_texture(texture: OwnedTexture<Srgba<u8>>) -> Result<Self, ProfileError> {
        let max_side = MAX_AVATAR_SIDE as usize;

        if texture.width() == 0
            || texture.height() == 0
            || texture.width() > max_side
            || texture.height() > max_side
        {
            return Err(ProfileError::InvalidAvatarDimensions);
        }

        Ok(Self(texture))
    }

    pub fn from_webp(webp: &[u8]) -> Result<Self, ProfileError> {
        if webp.len() > MAX_AVATAR_BYTES {
            return Err(ProfileError::AvatarTooLarge);
        }

        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_AVATAR_SIDE);
        limits.max_image_height = Some(MAX_AVATAR_SIDE);

        let mut reader = ImageReader::with_format(Cursor::new(webp), ImageFormat::WebP);
        reader.limits(limits);
        let pixels = reader.decode()?.into_rgba8();

        let (width, height) = pixels.dimensions();
        let texture = OwnedTexture::from_storage(
            width as usize,
            height as usize,
            bytemuck::pod_collect_to_vec(pixels.as_raw()).into_boxed_slice(),
        );

        Self::from_texture(texture)
    }

    pub fn to_webp(&self) -> Result<Vec<u8>, ProfileError> {
        let mut webp = Vec::new();
        let encoder = WebPEncoder::new_lossless(&mut webp);
        let width = self.0.width() as u32;
        let height = self.0.height() as u32;

        if let Some(slice) = self.0.as_slice() {
            encoder.encode(
                bytemuck::cast_slice(slice),
                width,
                height,
                ExtendedColorType::Rgba8,
            )?;
        } else {
            let pixels: Vec<_> = self.0.iter_pixels().copied().collect();
            encoder.encode(
                bytemuck::cast_slice(&pixels),
                width,
                height,
                ExtendedColorType::Rgba8,
            )?;
        }

        if webp.len() > MAX_AVATAR_BYTES {
            return Err(ProfileError::AvatarTooLarge);
        }

        Ok(webp)
    }

    pub fn texture(&self) -> &OwnedTexture<Srgba<u8>> {
        &self.0
    }

    pub fn into_texture(self) -> OwnedTexture<Srgba<u8>> {
        self.0
    }
}

impl Serialize for Avatar {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let webp = self.to_webp().map_err(S::Error::custom)?;

        Bytes::serialize_as(&webp, serializer)
    }
}

impl<'de> Deserialize<'de> for Avatar {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let webp: Vec<u8> = Bytes::deserialize_as(deserializer)?;

        Self::from_webp(&webp).map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: PlayerName,
    pub avatar: Option<Avatar>,
}
