use std::{
    cmp::Reverse,
    collections::BTreeSet,
    io::{Error, ErrorKind},
    path::{Path, PathBuf},
    time::SystemTime,
};

use fluxemu_environment::{
    SlotId, SlotName,
    slot::{NAMED_SUBDIRECTORY, NUMERIC_SUBDIRECTORY},
};
use serde::{Deserialize, Serialize};

use crate::save::write_atomically;

const SLOT_FILE_EXTENSIONS: [&str; 4] = ["save", "snapshot", "webp", "toml"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotKind {
    Save,
    Snapshot,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotInfo {
    pub slot: SlotId,
    pub metadata: SlotMetadata,
    pub modified: SystemTime,
}

impl SlotKind {
    fn extension(self) -> &'static str {
        match self {
            SlotKind::Save => "save",
            SlotKind::Snapshot => "snapshot",
        }
    }
}

impl SlotMetadata {
    pub fn display_name(&self) -> Option<&str> {
        self.name
            .as_deref()?
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
    }
}

pub(crate) fn slot_file_path(directory: &Path, slot: &SlotId, extension: &str) -> PathBuf {
    directory.join(slot.relative_path(extension))
}

fn metadata_path(directory: &Path, slot: &SlotId) -> PathBuf {
    slot_file_path(directory, slot, "toml")
}

pub(crate) fn read_metadata(directory: &Path, slot: &SlotId) -> SlotMetadata {
    let path = metadata_path(directory, slot);

    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return SlotMetadata::default(),
        Err(error) => {
            tracing::warn!("Could not read slot metadata {}: {}", path.display(), error);

            return SlotMetadata::default();
        }
    };

    match toml::from_str(&contents) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::warn!(
                "Could not parse slot metadata {}: {}",
                path.display(),
                error
            );

            SlotMetadata::default()
        }
    }
}

pub(crate) fn write_metadata(
    directory: &Path,
    slot: &SlotId,
    metadata: &SlotMetadata,
) -> std::io::Result<()> {
    let contents =
        toml::to_string(metadata).map_err(|error| Error::new(ErrorKind::InvalidData, error))?;

    write_atomically(&metadata_path(directory, slot), contents.as_bytes())
}

fn collect_subdirectory_slots(
    directory: &Path,
    subdirectory: &str,
    kind: SlotKind,
    parse: impl Fn(&str) -> Option<SlotId>,
    slots: &mut Vec<SlotInfo>,
) {
    let Ok(entries) = std::fs::read_dir(directory.join(subdirectory)) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();

        if path.extension().and_then(|extension| extension.to_str()) != Some(kind.extension()) {
            continue;
        }

        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };

        let Some(slot) = parse(stem) else {
            continue;
        };

        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };

        let metadata = read_metadata(directory, &slot);

        slots.push(SlotInfo {
            slot,
            metadata,
            modified,
        });
    }
}

pub(crate) fn list_slots(directory: &Path, kind: SlotKind) -> Vec<SlotInfo> {
    let mut slots = Vec::new();

    collect_subdirectory_slots(
        directory,
        NUMERIC_SUBDIRECTORY,
        kind,
        |stem| stem.parse().ok().map(SlotId::Numeric),
        &mut slots,
    );
    collect_subdirectory_slots(
        directory,
        NAMED_SUBDIRECTORY,
        kind,
        |stem| SlotName::new(stem).ok().map(SlotId::Named),
        &mut slots,
    );

    slots.sort_unstable_by(|left, right| {
        Reverse(left.modified)
            .cmp(&Reverse(right.modified))
            .then_with(|| left.slot.cmp(&right.slot))
    });

    slots
}

pub(crate) fn next_free_slot(
    directory: &Path,
    kind: SlotKind,
    claimed: &BTreeSet<SlotId>,
) -> Option<SlotId> {
    let used: BTreeSet<_> = list_slots(directory, kind)
        .into_iter()
        .map(|info| info.slot)
        .collect();

    (0..=u16::MAX)
        .map(SlotId::Numeric)
        .find(|slot| !used.contains(slot) && !claimed.contains(slot))
}

pub(crate) fn delete_slot(directory: &Path, slot: &SlotId) -> std::io::Result<()> {
    for extension in SLOT_FILE_EXTENSIONS {
        match std::fs::remove_file(slot_file_path(directory, slot, extension)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    Ok(())
}
