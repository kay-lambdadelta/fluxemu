use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use fluxemu_environment::SlotId;
use fluxemu_graphics::texture::{Dynamic, Nearest, OwnedTexture};
use fluxemu_program::ProgramId;
use palette::{Srgba, named::BLACK};

use super::{FrontendCore, SessionId};
use crate::{
    Platform,
    graphics::GraphicsRuntime as _,
    metadata::{
        SlotInfo, SlotKind, SlotMetadata, delete_slot, list_slots, next_free_slot, read_metadata,
        write_metadata,
    },
    save::{program_directory, set_active_save_slot},
    snapshot,
};

impl<P: Platform> FrontendCore<P> {
    pub(super) fn store_pending_snapshots(&mut self, graphics_runtime: &P::GraphicsRuntime) {
        let pending: Vec<_> = self
            .sessions
            .iter_mut()
            .flat_map(|(id, session)| {
                let slots = std::mem::take(&mut session.pending_snapshot_stores);

                slots.into_iter().map(|slot| (*id, slot))
            })
            .collect();

        for (session, slot) in pending {
            self.store_snapshot(session, slot, graphics_runtime);
        }
    }

    fn slot_directory(&self, session: SessionId, kind: SlotKind) -> Option<PathBuf> {
        let specification = self.machine(session)?.program_specification()?;

        let root = match kind {
            SlotKind::Save => &self.environment.save_directory,
            SlotKind::Snapshot => &self.environment.snapshot_directory,
        };

        Some(program_directory(root, &specification.id))
    }

    fn save_slots_claimed_elsewhere(
        &self,
        session: SessionId,
        program: &ProgramId,
    ) -> BTreeSet<SlotId> {
        self.sessions
            .iter()
            .filter(|(id, _)| **id != session)
            .filter_map(|(_, other)| other.machine_context.as_ref())
            .filter(|context| {
                context
                    .machine
                    .program_specification()
                    .is_some_and(|specification| specification.id == *program)
            })
            .filter_map(|context| context.save_slot.clone())
            .collect()
    }

    pub(super) fn available_save_slot(
        &self,
        session: SessionId,
        program: &ProgramId,
        preferred: SlotId,
    ) -> Option<SlotId> {
        let claimed = self.save_slots_claimed_elsewhere(session, program);

        std::iter::once(preferred)
            .chain((0..=u16::MAX).map(SlotId::Numeric))
            .find(|slot| !claimed.contains(slot))
    }

    fn is_save_slot_claimed_elsewhere(&self, session: SessionId, slot: &SlotId) -> bool {
        self.machine(session)
            .and_then(|machine| machine.program_specification())
            .is_some_and(|specification| {
                self.save_slots_claimed_elsewhere(session, &specification.id)
                    .contains(slot)
            })
    }

    pub fn slot_metadata(&self, session: SessionId, kind: SlotKind, slot: &SlotId) -> SlotMetadata {
        self.slot_directory(session, kind)
            .map(|directory| read_metadata(&directory, slot))
            .unwrap_or_default()
    }

    pub fn set_slot_metadata(
        &self,
        session: SessionId,
        kind: SlotKind,
        slot: &SlotId,
        metadata: &SlotMetadata,
    ) {
        let Some(directory) = self.slot_directory(session, kind) else {
            return;
        };

        if let Err(error) = write_metadata(&directory, slot, metadata) {
            tracing::error!("Could not write metadata for slot {}: {}", slot, error);
        }
    }

    pub fn delete_slot(&self, session: SessionId, kind: SlotKind, slot: &SlotId) {
        let Some(directory) = self.slot_directory(session, kind) else {
            return;
        };

        if kind == SlotKind::Save
            && (*slot == self.active_save_slot(session)
                || self.is_save_slot_claimed_elsewhere(session, slot))
        {
            tracing::warn!("Cannot delete the save slot currently in use");

            return;
        }

        if let Err(error) = delete_slot(&directory, slot) {
            tracing::error!("Could not delete slot {}: {}", slot, error);
        }
    }

    pub fn list_slots(&self, session: SessionId, kind: SlotKind) -> Vec<SlotInfo> {
        self.slot_directory(session, kind)
            .map(|directory| list_slots(&directory, kind))
            .unwrap_or_default()
    }

    pub fn next_free_slot(&self, session: SessionId, kind: SlotKind) -> Option<SlotId> {
        let claimed = match kind {
            SlotKind::Save => {
                let specification = self.machine(session)?.program_specification()?;

                self.save_slots_claimed_elsewhere(session, &specification.id)
            }
            SlotKind::Snapshot => BTreeSet::default(),
        };

        next_free_slot(&self.slot_directory(session, kind)?, kind, &claimed)
    }

    pub fn slot_screenshot(
        &self,
        session: SessionId,
        slot: &SlotId,
    ) -> Option<OwnedTexture<Srgba<u8>>> {
        snapshot::read_screenshot(&self.slot_directory(session, SlotKind::Snapshot)?, slot)
    }

    pub fn active_snapshot_slot(&self) -> &SlotId {
        &self.environment.active_snapshot_slot
    }

    pub fn set_active_snapshot_slot(&mut self, slot: SlotId) {
        self.environment.active_snapshot_slot = slot;
    }

    pub fn store_snapshot(
        &self,
        session: SessionId,
        slot: SlotId,
        graphics_runtime: &P::GraphicsRuntime,
    ) {
        let (Some(context), Some(directory)) = (
            self.machine_context(session),
            self.slot_directory(session, SlotKind::Snapshot),
        ) else {
            return;
        };

        let capture_screenshots = self.environment.snapshot_screenshots;

        snapshot::store_snapshot(&context.machine, directory, slot, &self.runtime, |guard| {
            if !capture_screenshots {
                return None;
            }

            guard
                .read_primary_framebuffer::<P::GraphicsApi, _>(|framebuffer, display_geometry| {
                    let framebuffer = context.graphics_resources.get(framebuffer)?;
                    let display_rectangle = display_geometry.resolve_display_rectangle(framebuffer);
                    let screenshot = graphics_runtime.screenshot(framebuffer)?;
                    let screenshot = screenshot
                        .view::<Dynamic>(display_rectangle.x_range(), display_rectangle.y_range());

                    let mut cropped = OwnedTexture::from_value(
                        screenshot.width(),
                        screenshot.height(),
                        BLACK.into(),
                    );
                    cropped.copy_from::<Nearest>(screenshot);

                    Some(cropped)
                })
                .flatten()
        });
    }

    fn load_snapshot_file(
        &self,
        session: SessionId,
        source: impl FnOnce(&Path) -> PathBuf,
    ) -> bool {
        if !self.can_load_snapshot(session) {
            tracing::warn!("Snapshot loading is locked for this session");

            return false;
        }

        let (Some(context), Some(directory)) = (
            self.machine_context(session),
            self.slot_directory(session, SlotKind::Snapshot),
        ) else {
            return false;
        };

        context.controller.bump_state_generation();

        let loaded = snapshot::load_snapshot(
            &context.machine,
            &self.sessions[&session].audio_mixer,
            &source(&directory),
            &directory,
            self.environment.check_archive_hashes,
            &self.runtime,
        )
        .is_some();

        if loaded {
            self.apply_held_inputs(session);
        }

        loaded
    }

    pub fn load_snapshot(&self, session: SessionId, slot: &SlotId) {
        if self.load_snapshot_file(session, |directory| {
            snapshot::snapshot_path(directory, slot)
        }) {
            tracing::info!("Loaded snapshot from slot {}", slot);
        }
    }

    pub fn can_undo_load_snapshot(&self, session: SessionId) -> bool {
        self.can_load_snapshot(session)
            && self
                .slot_directory(session, SlotKind::Snapshot)
                .is_some_and(|directory| snapshot::undo_load_path(&directory).exists())
    }

    pub fn undo_load_snapshot(&self, session: SessionId) {
        if self.load_snapshot_file(session, snapshot::undo_load_path) {
            tracing::info!("Undid snapshot load");
        }
    }

    pub fn can_undo_store_snapshot(&self, session: SessionId) -> bool {
        self.slot_directory(session, SlotKind::Snapshot)
            .is_some_and(|directory| snapshot::can_undo_store(&directory))
    }

    pub fn undo_store_snapshot(&self, session: SessionId) {
        let Some(directory) = self.slot_directory(session, SlotKind::Snapshot) else {
            return;
        };

        match snapshot::undo_store(&directory) {
            Ok(Some(slot)) => tracing::info!("Undid snapshot store in slot {}", slot),
            Ok(None) => tracing::warn!("No snapshot store to undo"),
            Err(error) => tracing::error!("Could not undo snapshot store: {}", error),
        }
    }

    pub fn active_save_slot(&self, session: SessionId) -> SlotId {
        self.machine_context(session)
            .and_then(|context| context.save_slot.clone())
            .unwrap_or_default()
    }

    pub fn prefer_save_slot(&mut self, session: SessionId, slot: SlotId) {
        if let Some(session) = self.sessions.get_mut(&session) {
            session.preferred_save_slot = Some(slot);
        }
    }

    pub fn use_save_slot(&mut self, session: SessionId, slot: SlotId) {
        if !self
            .sessions
            .get(&session)
            .is_some_and(|session| session.saves_enabled)
        {
            tracing::warn!("Cannot switch save slot while saves are disabled for this session");

            return;
        }

        let Some(directory) = self.slot_directory(session, SlotKind::Save) else {
            return;
        };

        if self.is_save_slot_claimed_elsewhere(session, &slot) {
            tracing::error!("Save slot {} is already in use", slot);

            return;
        }

        let Some(specification) = self
            .machine(session)
            .and_then(|machine| machine.program_specification())
        else {
            return;
        };

        let roms: Vec<_> = specification
            .files
            .values()
            .map(|file_match| file_match.rom_id)
            .collect();

        if let Err(error) = set_active_save_slot(&directory, &slot) {
            tracing::error!("Could not switch save slot: {}", error);

            return;
        }

        self.start_machine_initialization(session, async move { Some(roms) });
    }
}
