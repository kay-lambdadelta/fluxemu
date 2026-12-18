pub mod audio;
mod core;
pub mod graphics;
mod library;
pub mod machine;
mod metadata;
pub mod notification;
mod platform;
mod profile;
mod save;
#[cfg(feature = "shader-support")]
pub mod shader;
pub mod simulation_controller;
mod snapshot;
mod spawn;

pub use core::{
    FrontendCore, FrontendEvent, HostInputDeviceView, InputRouting, LiveInputChange,
    LiveInputTarget, LoadSnapshotError, SessionId,
};

pub use fluxemu_environment::{SlotId, SlotName, SlotNameError};
pub use library::{Identification, LibraryEntry};
pub use metadata::{SlotInfo, SlotKind, SlotMetadata};
pub use platform::Platform;
pub use profile::{AvatarError, prepare_avatar, supported_avatar_extensions};

rust_i18n::i18n!("locales", fallback = "en");
