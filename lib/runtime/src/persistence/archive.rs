use std::collections::{BTreeMap, BTreeSet};

use fluxemu_program::{ProgramId, RomId};
use rmp::Marker;
use serde::{Deserialize, Serialize};
use serde_with::{Bytes, serde_as};

use crate::{ComponentPath, ResourcePath, persistence::SnapshotError};

const MAGIC: [u8; 7] = *b"fluxemu";
const FORMAT_VERSION: u32 = 0;

const DOCUMENT_FIELD_COUNT: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
struct Header {
    format: u32,
    kind: ArchiveKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ArchiveKind {
    Save,
    Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum EntryKey {
    Scheduler,
    Component(ComponentPath),
    Memory(ResourcePath),
    Input(ResourcePath),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub program: Option<ProgramId>,
    pub roms: Vec<RomId>,
}

#[serde_as]
#[derive(Debug, Deserialize)]
struct Document<'a> {
    identity: Identity,
    #[serde_as(as = "BTreeMap<_, Bytes>")]
    #[serde(borrow)]
    entries: BTreeMap<EntryKey, &'a [u8]>,
}

pub(crate) fn write_archive(
    output: &mut Vec<u8>,
    kind: ArchiveKind,
    identity: &Identity,
    keys: impl IntoIterator<Item = EntryKey>,
    mut write_entry: impl FnMut(&EntryKey, &mut Vec<u8>) -> Result<(), SnapshotError>,
) -> Result<(), SnapshotError> {
    let keys: BTreeSet<_> = keys.into_iter().collect();
    let entry_count = keys
        .len()
        .try_into()
        .map_err(|_| SnapshotError::TooManyEntries)?;

    output.clear();
    output.extend_from_slice(&MAGIC);
    rmp_serde::encode::write(
        output,
        &Header {
            format: FORMAT_VERSION,
            kind,
        },
    )?;

    rmp::encode::write_array_len(output, DOCUMENT_FIELD_COUNT)
        .map_err(rmp_serde::encode::Error::from)?;
    rmp_serde::encode::write(output, identity)?;
    rmp::encode::write_map_len(output, entry_count).map_err(rmp_serde::encode::Error::from)?;

    for key in &keys {
        rmp_serde::encode::write(output, key)?;

        output.push(Marker::Bin32.to_u8());
        let length_offset = output.len();
        output.extend_from_slice(&[0; size_of::<u32>()]);

        write_entry(key, output)?;

        let length = u32::try_from(output.len() - length_offset - size_of::<u32>())
            .map_err(|_| SnapshotError::EntryTooLarge)?;
        output[length_offset..length_offset + size_of::<u32>()]
            .copy_from_slice(&length.to_be_bytes());
    }

    let hash = blake3::hash(&output[MAGIC.len()..]);
    output.extend_from_slice(hash.as_bytes());

    Ok(())
}

pub(crate) fn stored_hash(
    bytes: &[u8],
    kind: ArchiveKind,
) -> Result<[u8; blake3::OUT_LEN], SnapshotError> {
    Ok(*split_archive(bytes, kind)?.hash)
}

#[derive(Debug)]
struct SplitArchive<'a> {
    hash: &'a [u8; blake3::OUT_LEN],
    hashed: &'a [u8],
    document: &'a [u8],
}

fn split_archive(bytes: &[u8], kind: ArchiveKind) -> Result<SplitArchive<'_>, SnapshotError> {
    let hashed = bytes
        .strip_prefix(&MAGIC)
        .ok_or(SnapshotError::NotAnArchive)?;
    let (hashed, hash) = hashed
        .split_last_chunk()
        .ok_or(SnapshotError::NotAnArchive)?;

    let mut document = hashed;
    let header: Header = rmp_serde::from_read(&mut document)?;

    if header.format != FORMAT_VERSION {
        return Err(SnapshotError::UnsupportedFormat(header.format));
    }

    if header.kind != kind {
        return Err(SnapshotError::WrongKind);
    }

    Ok(SplitArchive {
        hash,
        hashed,
        document,
    })
}

#[derive(Debug)]
pub(crate) struct ArchiveReader<'a>(Document<'a>);

impl<'a> ArchiveReader<'a> {
    pub fn open(
        bytes: &'a [u8],
        kind: ArchiveKind,
        check_hash: bool,
    ) -> Result<Self, SnapshotError> {
        let SplitArchive {
            hash,
            hashed,
            document,
        } = split_archive(bytes, kind)?;

        if check_hash && blake3::hash(hashed) != *hash {
            return Err(SnapshotError::Corrupt);
        }

        Ok(Self(rmp_serde::from_slice(document)?))
    }

    pub fn identity(&self) -> &Identity {
        &self.0.identity
    }

    pub fn entry_count(&self) -> usize {
        self.0.entries.len()
    }

    pub fn entry(&self, key: &EntryKey) -> Option<&'a [u8]> {
        self.0.entries.get(key).copied()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&EntryKey, &'a [u8])> {
        self.0.entries.iter().map(|(key, bytes)| (key, *bytes))
    }
}
