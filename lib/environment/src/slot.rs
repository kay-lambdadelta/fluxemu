use std::{
    fmt,
    ops::Deref,
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Deserializer, Serialize};

pub const NUMERIC_SUBDIRECTORY: &str = "numeric";
pub const NAMED_SUBDIRECTORY: &str = "named";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SlotNameError {
    #[error("Slot name cannot be empty")]
    Empty,
    #[error("Slot name cannot be '.' or '..'")]
    ReservedPathSegment,
    #[error("Slot name cannot end with a space or '.'")]
    TrailingWhitespaceOrDot,
    #[error("Slot name contains invalid character '{0}'")]
    InvalidCharacter(char),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SlotName(String);

impl SlotName {
    pub fn new(name: impl Into<String>) -> Result<Self, SlotNameError> {
        let name = name.into();

        if name.trim().is_empty() {
            return Err(SlotNameError::Empty);
        }

        if name == "." || name == ".." {
            return Err(SlotNameError::ReservedPathSegment);
        }

        if name.ends_with([' ', '.']) {
            return Err(SlotNameError::TrailingWhitespaceOrDot);
        }

        for character in name.chars() {
            if character.is_control()
                || matches!(
                    character,
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
            {
                return Err(SlotNameError::InvalidCharacter(character));
            }
        }

        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for SlotName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for SlotName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SlotName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for SlotName {
    type Err = SlotNameError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl TryFrom<String> for SlotName {
    type Error = SlotNameError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for SlotName {
    type Error = SlotNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SlotName> for String {
    fn from(value: SlotName) -> Self {
        value.0
    }
}

impl<'de> Deserialize<'de> for SlotName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SlotId {
    Numeric(u16),
    Named(SlotName),
}

impl SlotId {
    pub fn increment_counter(&self) -> Self {
        match self {
            Self::Numeric(slot) => Self::Numeric(slot.wrapping_add(1)),
            Self::Named(_) => Self::Numeric(0),
        }
    }

    pub fn decrement_counter(&self) -> Self {
        match self {
            Self::Numeric(slot) => Self::Numeric(slot.wrapping_sub(1)),
            Self::Named(_) => Self::Numeric(0),
        }
    }

    pub fn subdirectory(&self) -> &'static str {
        match self {
            Self::Numeric(_) => NUMERIC_SUBDIRECTORY,
            Self::Named(_) => NAMED_SUBDIRECTORY,
        }
    }

    pub fn relative_path(&self, extension: &str) -> PathBuf {
        Path::new(self.subdirectory()).join(format!("{self}.{extension}"))
    }
}

impl Default for SlotId {
    fn default() -> Self {
        Self::Numeric(0)
    }
}

impl From<u16> for SlotId {
    fn from(slot: u16) -> Self {
        Self::Numeric(slot)
    }
}

impl From<SlotName> for SlotId {
    fn from(name: SlotName) -> Self {
        Self::Named(name)
    }
}

impl fmt::Display for SlotId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(slot) => write!(formatter, "{slot}"),
            Self::Named(name) => write!(formatter, "{name}"),
        }
    }
}
