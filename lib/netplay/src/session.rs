use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use fluxemu_identity::PlayerId;
use fluxemu_input::InputState;
use fluxemu_runtime::{
    ResourcePath,
    input::LateInput,
    machine::{Machine, RuntimeGuard},
    persistence::{SnapshotError, snapshot_hash},
    scheduler::Period,
};
use ron::value::RawValue;
use rustc_hash::FxBuildHasher;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    machine_identity::MachineIdentity,
    wire::{Message, WireError, decode, encode},
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub timestamp: Period,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct InputChange {
    pub timestamp: Period,
    pub path: ResourcePath,
    pub inputs: Vec<(Box<RawValue>, InputState)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DriveOutcome {
    pub hold: bool,
    pub run_limit: Option<Period>,
    pub speed_adjustment: f32,
    pub rolled_back: bool,
}

const INPUT_DELAY_LATENCY_THRESHOLD: Duration = Duration::from_millis(25);
const INPUT_DELAY_TIME_CONSTANT: Duration = Duration::from_millis(500);
const INPUT_DELAY_EXCESS_RATIO: f32 = 0.5;
const KEPT_CHECKSUMS: usize = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SessionStatus {
    pub rollbacks: u64,
    pub holding: bool,
    pub ahead: f32,
    pub input_delay: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub max_input_delay: Duration,
    pub snapshot_interval: Duration,
    pub max_prediction: Duration,
    pub min_run: Duration,
    pub confirmation_interval: Duration,
    pub speed_adjustment_limit: f32,
    pub speed_adjustment_per_second: f32,
    pub checksum_interval: Option<Duration>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_input_delay: Duration::from_millis(50),
            snapshot_interval: Duration::from_millis(50),
            max_prediction: Duration::from_millis(250),
            min_run: Duration::from_millis(1),
            confirmation_interval: Duration::from_millis(4),
            speed_adjustment_limit: 0.01,
            speed_adjustment_per_second: 0.5,
            checksum_interval: Some(Duration::from_secs(1)),
        }
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub(crate) enum RollbackError {
    #[error("Peer is running a different machine, ours is {ours:?} and theirs is {theirs:?}")]
    IdentityMismatch {
        ours: Box<MachineIdentity>,
        theirs: Box<MachineIdentity>,
    },
    #[error("Peer sent {0} before saying hello")]
    NoHello(&'static str),
    #[error("Peer sent hello twice")]
    DuplicateHello,
    #[error("Input at {timestamp} is older than every kept snapshot, the peers have desynced")]
    Desync { timestamp: Period },
    #[error("Machine state at {timestamp} differs from the peer's, the peers have desynced")]
    ChecksumMismatch { timestamp: Period },
    #[error("Machine state was replaced outside the session")]
    StateReplaced,
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

struct PeerState {
    hello_received: bool,
    devices: BTreeSet<ResourcePath>,
    spectator: bool,
    confirmed: Period,
    lead: f32,
    last_confirmed_sent: Option<Period>,
    checksums: BTreeMap<Period, [u8; 32]>,
    outgoing: VecDeque<Vec<u8>>,
    transmit_waker: Option<Box<dyn Fn() + Send + Sync>>,
}

impl PeerState {
    fn is_blocking(&self) -> bool {
        !self.spectator
    }

    fn push_outgoing(&mut self, frame: Vec<u8>) {
        self.outgoing.push_back(frame);

        if let Some(waker) = &self.transmit_waker {
            waker();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Host,
    Guest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desynced {
    pub peer_id: PlayerId,
    pub timestamp: Period,
}

pub(crate) struct Session {
    settings: Settings,
    identity: MachineIdentity,
    role: Role,
    local_devices: BTreeSet<ResourcePath>,
    peers: HashMap<PlayerId, PeerState, FxBuildHasher>,
    pending: Vec<InputChange>,
    log: Vec<InputChange>,
    snapshots: VecDeque<Snapshot>,
    pending_checksums: BTreeMap<Period, [u8; 32]>,
    final_checksums: BTreeMap<Period, [u8; 32]>,
    initial_timestamp: Period,
    last_drive: Option<Period>,
    input_delay: f32,
    last_local_timestamp: Option<Period>,
    confirmed: Period,
    status: SessionStatus,
    failure: Option<RollbackError>,
    desynced: Vec<Desynced>,
    hold_waker: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Session {
    pub fn new_at(
        settings: Settings,
        identity: MachineIdentity,
        role: Role,
        local_devices: impl IntoIterator<Item = ResourcePath>,
        initial_snapshot: Option<Snapshot>,
    ) -> Self {
        let initial_timestamp = initial_snapshot
            .as_ref()
            .map_or(Period::ZERO, |snapshot| snapshot.timestamp);
        let snapshots = initial_snapshot.into_iter().collect();

        Self {
            settings,
            identity,
            role,
            local_devices: local_devices.into_iter().collect(),
            peers: HashMap::default(),
            pending: Vec::new(),
            log: Vec::new(),
            snapshots,
            pending_checksums: BTreeMap::new(),
            final_checksums: BTreeMap::new(),
            initial_timestamp,
            last_drive: None,
            input_delay: 0.0,
            last_local_timestamp: None,
            confirmed: initial_timestamp,
            status: SessionStatus::default(),
            failure: None,
            desynced: Vec::new(),
            hold_waker: None,
        }
    }

    pub fn set_hold_waker(&mut self, waker: impl Fn() + Send + Sync + 'static) {
        self.hold_waker = Some(Box::new(waker));
    }

    pub fn set_peer_transmit_waker(
        &mut self,
        peer: PlayerId,
        waker: impl Fn() + Send + Sync + 'static,
    ) {
        if let Some(state) = self.peers.get_mut(&peer) {
            let has_outgoing = !state.outgoing.is_empty();
            state.transmit_waker = Some(Box::new(waker));

            if has_outgoing && let Some(waker) = &state.transmit_waker {
                waker();
            }
        }
    }

    pub fn add_peer(&mut self, peer: PlayerId) {
        self.add_peer_at(peer, self.initial_timestamp, BTreeSet::new());
    }

    pub fn add_peer_at(
        &mut self,
        peer: PlayerId,
        confirmed: Period,
        devices: BTreeSet<ResourcePath>,
    ) {
        let spectator = self.is_spectator(&devices);

        let announced_devices = self.announced_devices_for(peer);
        let hello = encode(&Message::Hello {
            identity: self.identity.clone(),
            controlled_devices: announced_devices,
        });

        let mut outgoing = VecDeque::new();
        outgoing.push_back(hello);

        let mut unseen: Vec<_> = self
            .log
            .iter()
            .chain(&self.pending)
            .filter(|change| change.timestamp >= confirmed)
            .collect();
        unseen.sort_by_key(|change| change.timestamp);
        outgoing.extend(
            unseen
                .into_iter()
                .map(|change| encode(&Message::Input(change.clone()))),
        );

        let existing_waker = self
            .peers
            .get_mut(&peer)
            .and_then(|state| state.transmit_waker.take());

        self.peers.insert(
            peer,
            PeerState {
                hello_received: false,
                devices,
                spectator,
                confirmed,
                lead: 0.0,
                last_confirmed_sent: None,
                checksums: BTreeMap::new(),
                outgoing,
                transmit_waker: existing_waker,
            },
        );

        if let Some(state) = self.peers.get(&peer)
            && let Some(waker) = &state.transmit_waker
        {
            waker();
        }

        if self.role == Role::Host {
            self.broadcast_announced_devices();
        }

        self.wake_held();
    }

    pub fn add_peer_with_snapshot(
        &mut self,
        peer: PlayerId,
        machine: &Arc<Machine>,
        assigned_devices: BTreeSet<ResourcePath>,
    ) -> Result<(Period, Snapshot), SnapshotError> {
        let snapshot = capture_snapshot(machine)?;
        let replay_from = snapshot.timestamp;
        let confirmed = self.confirmed.max(replay_from);

        self.add_peer_at(peer, replay_from, assigned_devices);

        if let Some(state) = self.peers.get_mut(&peer) {
            state.confirmed = confirmed;
        }

        Ok((confirmed, snapshot))
    }

    pub fn remove_peer(&mut self, peer: PlayerId) {
        if self.peers.remove(&peer).is_some() && self.role == Role::Host {
            self.broadcast_announced_devices();
        }

        self.wake_held();
    }

    pub fn set_local_devices(&mut self, devices: impl IntoIterator<Item = ResourcePath>) {
        self.local_devices = devices.into_iter().collect();

        if self.role == Role::Host {
            self.broadcast_announced_devices();
        }
    }

    pub fn set_peer_devices(
        &mut self,
        peer: PlayerId,
        devices: impl IntoIterator<Item = ResourcePath>,
    ) {
        if self.role != Role::Host {
            tracing::warn!("Only the host assigns devices to peers");

            return;
        }

        let devices: BTreeSet<_> = devices.into_iter().collect();
        let spectator = self.is_spectator(&devices);

        if let Some(state) = self.peers.get_mut(&peer) {
            state.devices = devices;
            state.spectator = spectator;
        }

        self.broadcast_announced_devices();
        self.wake_held();
    }

    pub fn status(&self) -> SessionStatus {
        self.status
    }

    pub fn peer_ready(&self, peer: PlayerId) -> bool {
        self.peers
            .get(&peer)
            .is_some_and(|state| state.hello_received)
    }

    pub fn failure(&self) -> Option<&RollbackError> {
        self.failure.as_ref()
    }

    pub fn take_desynced(&mut self) -> Vec<Desynced> {
        std::mem::take(&mut self.desynced)
    }

    pub fn raise_confirmed(&mut self, floor: Period) {
        self.confirmed = self.confirmed.max(floor);
    }

    pub fn mark_state_replaced(&mut self) {
        if self.failure.is_none() {
            self.failure = Some(RollbackError::StateReplaced);
        }

        self.wake_held();
    }

    pub fn receive(&mut self, from: PlayerId, frame: &[u8]) -> Result<(), RollbackError> {
        let result = self.receive_inner(from, frame);
        self.wake_held();

        result
    }

    fn receive_inner(&mut self, from: PlayerId, frame: &[u8]) -> Result<(), RollbackError> {
        let Some(peer) = self.peers.get_mut(&from) else {
            tracing::warn!("Ignoring a frame from a peer that is not part of the session");

            return Ok(());
        };

        match decode(frame)? {
            Message::Hello {
                identity,
                controlled_devices,
            } => {
                if peer.hello_received {
                    return Err(RollbackError::DuplicateHello);
                }

                if identity != self.identity {
                    return Err(RollbackError::IdentityMismatch {
                        ours: Box::new(self.identity.clone()),
                        theirs: Box::new(identity),
                    });
                }

                peer.hello_received = true;

                if self.role == Role::Guest {
                    peer.devices = controlled_devices;
                }
            }
            Message::ControlledDevices(controlled_devices) => {
                if !peer.hello_received {
                    return Err(RollbackError::NoHello("a device update"));
                }

                match self.role {
                    Role::Guest => peer.devices = controlled_devices,
                    Role::Host => {
                        tracing::warn!("Ignoring a device update from a guest");
                    }
                }
            }
            Message::Input(change) => {
                if !peer.hello_received {
                    return Err(RollbackError::NoHello("input"));
                }

                if peer.devices.contains(&change.path) {
                    if self.role == Role::Host {
                        self.broadcast_except(from, &Message::Input(change.clone()));
                    }
                    self.pending.push(change);
                } else {
                    tracing::warn!(
                        "Ignoring input for {}, which that peer does not control",
                        change.path
                    );
                }
            }
            Message::InputConfirmation { until, lead } => {
                if !peer.hello_received {
                    return Err(RollbackError::NoHello("a confirmation"));
                }

                peer.confirmed = peer.confirmed.max(until);
                if lead.is_finite() {
                    peer.lead = lead.max(0.0);
                }
            }
            Message::Checksum { at, hash } => {
                if !peer.hello_received {
                    return Err(RollbackError::NoHello("a checksum"));
                }

                peer.checksums.insert(at, hash);

                if peer.checksums.len() > KEPT_CHECKSUMS {
                    peer.checksums.pop_first();
                }

                self.compare_checksums();
            }
        }

        Ok(())
    }

    pub fn local_input(
        &mut self,
        queued_at: Period,
        path: ResourcePath,
        inputs: Vec<(Box<RawValue>, InputState)>,
    ) {
        if !self.local_devices.contains(&path) {
            return;
        }

        let mut timestamp =
            (queued_at + Period::from_num(self.input_delay)).max(self.confirmed + Period::DELTA);

        if let Some(last) = self.last_local_timestamp {
            timestamp = timestamp.max(last + Period::DELTA);
        }

        self.last_local_timestamp = Some(timestamp);

        let change = InputChange {
            timestamp,
            path,
            inputs,
        };

        self.broadcast(&Message::Input(change.clone()));
        self.pending.push(change);
    }

    pub fn poll_transmit_to(&mut self, peer: PlayerId) -> Option<Vec<u8>> {
        self.peers.get_mut(&peer)?.outgoing.pop_front()
    }

    pub fn drive(&mut self, machine: &Arc<Machine>) -> DriveOutcome {
        if self.failure.is_some() {
            return DriveOutcome {
                hold: true,
                run_limit: None,
                speed_adjustment: 1.0,
                rolled_back: false,
            };
        }

        match self.drive_inner(machine) {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::error!("Rollback session failed: {}", error);
                self.failure = Some(error);

                DriveOutcome {
                    hold: true,
                    run_limit: None,
                    speed_adjustment: 1.0,
                    rolled_back: false,
                }
            }
        }
    }

    fn drive_inner(&mut self, machine: &Arc<Machine>) -> Result<DriveOutcome, RollbackError> {
        if self.snapshots.is_empty() {
            self.snapshots.push_back(capture_snapshot(machine)?);
        }

        let mut earliest_late = None;

        {
            let runtime_guard = machine.enter_runtime();

            for change in std::mem::take(&mut self.pending) {
                if insert_change(&runtime_guard, &change).is_err() {
                    earliest_late =
                        Some(earliest_late.map_or(change.timestamp, |earliest: Period| {
                            earliest.min(change.timestamp)
                        }));
                }

                let index = self
                    .log
                    .partition_point(|logged| logged.timestamp <= change.timestamp);
                self.log.insert(index, change);
            }
        }

        let rolled_back = earliest_late.is_some();

        if let Some(timestamp) = earliest_late {
            self.roll_back(machine, timestamp)?;
        }

        let mut now = machine.enter_runtime().safe_advance_timestamp();
        let last_run = self
            .last_drive
            .map_or(Period::ZERO, |last| now.saturating_sub(last));

        if let Some(checkpoint) = self.checkpoint_at_or_after(now)
            && !self.pending_checksums.contains_key(&checkpoint)
            && !self.final_checksums.contains_key(&checkpoint)
            && (checkpoint == now || checkpoint - now <= last_run * 2)
        {
            if checkpoint > now {
                machine.enter_runtime_exclusive().run(checkpoint - now);
                now = checkpoint;
            }

            let snapshot = capture_snapshot(machine)?;
            self.pending_checksums
                .insert(checkpoint, snapshot_hash(&snapshot.data)?);

            if self
                .snapshots
                .back()
                .is_none_or(|latest| latest.timestamp < snapshot.timestamp)
            {
                self.snapshots.push_back(snapshot);
            }
        }

        let elapsed = self
            .last_drive
            .replace(now)
            .map_or(0.0, |last| now.saturating_sub(last).to_num::<f32>());

        let snapshot_interval = duration_to_period(self.settings.snapshot_interval);
        if self
            .snapshots
            .back()
            .is_none_or(|latest| now - latest.timestamp >= snapshot_interval)
        {
            self.snapshots.push_back(capture_snapshot(machine)?);
        }

        let own_confirmed = self.confirmed.to_num::<f32>();
        let one_way_latency = self
            .peers
            .values()
            .filter(|peer| peer.is_blocking() && peer.hello_received)
            .map(|peer| {
                ((own_confirmed - peer.confirmed.to_num::<f32>()).max(0.0) + peer.lead) / 2.0
            })
            .fold(0.0, f32::max);

        let target_delay = ((one_way_latency - INPUT_DELAY_LATENCY_THRESHOLD.as_secs_f32())
            * INPUT_DELAY_EXCESS_RATIO)
            .clamp(0.0, self.settings.max_input_delay.as_secs_f32());

        if elapsed > 0.0 {
            let retained = (-elapsed / INPUT_DELAY_TIME_CONSTANT.as_secs_f32()).exp();
            self.input_delay =
                (retained * self.input_delay + (1.0 - retained) * target_delay).max(0.0);
        }

        self.confirmed = self.confirmed.max(now + Period::from_num(self.input_delay));
        let own_confirmed = self.confirmed.to_num::<f32>();

        let lead = self
            .peers
            .values()
            .filter(|peer| peer.is_blocking())
            .map(|peer| own_confirmed - peer.confirmed.to_num::<f32>())
            .fold(0.0, f32::max);

        let max_prediction = duration_to_period(self.settings.max_prediction);
        let min_run = duration_to_period(self.settings.min_run);
        let run_limit = self
            .peers
            .values()
            .filter(|peer| peer.is_blocking())
            .map(|peer| (peer.confirmed + max_prediction).saturating_sub(self.confirmed))
            .min();
        let hold = run_limit.is_some_and(|limit| limit < min_run)
            || self
                .peers
                .values()
                .any(|peer| peer.is_blocking() && !peer.hello_received);

        let confirmation_interval = duration_to_period(self.settings.confirmation_interval);
        let peer_keys: Vec<_> = self.peers.keys().copied().collect();

        for peer_id in peer_keys {
            let until = if self.role == Role::Host {
                self.peers
                    .iter()
                    .filter(|(other_id, state)| **other_id != peer_id && state.is_blocking())
                    .map(|(_, state)| state.confirmed)
                    .fold(self.confirmed, Period::min)
            } else {
                self.confirmed
            };

            let state = self.peers.get_mut(&peer_id).unwrap();
            let due = state
                .last_confirmed_sent
                .is_none_or(|last| until > last && (hold || until - last >= confirmation_interval));

            if due {
                state.last_confirmed_sent = Some(until);
                state.push_outgoing(encode(&Message::InputConfirmation { until, lead }));
            }
        }

        self.settle_checksums();
        self.trim(now);

        let corrected_lead = self
            .peers
            .values()
            .filter(|peer| peer.is_blocking())
            .map(|peer| ((own_confirmed - peer.confirmed.to_num::<f32>()) - peer.lead) / 2.0)
            .fold(0.0, f32::max);
        let adjustment = (corrected_lead * self.settings.speed_adjustment_per_second)
            .clamp(0.0, self.settings.speed_adjustment_limit);

        if rolled_back {
            self.status.rollbacks = self.status.rollbacks.saturating_add(1);
        }
        self.status.holding = hold;
        self.status.ahead = lead.max(0.0);
        self.status.input_delay = self.input_delay;

        Ok(DriveOutcome {
            hold,
            run_limit,
            speed_adjustment: 1.0 - adjustment,
            rolled_back,
        })
    }

    fn roll_back(
        &mut self,
        machine: &Arc<Machine>,
        timestamp: Period,
    ) -> Result<(), RollbackError> {
        let index = self
            .snapshots
            .iter()
            .rposition(|snapshot| snapshot.timestamp <= timestamp)
            .ok_or(RollbackError::Desync { timestamp })?;

        self.snapshots.truncate(index + 1);
        self.pending_checksums
            .retain(|&checkpoint, _| checkpoint < timestamp);

        let runtime_guard = machine.enter_runtime_exclusive();
        let target = runtime_guard.safe_advance_timestamp();

        {
            let snapshot = &self.snapshots[index];

            let replay = &self.log[self
                .log
                .partition_point(|logged| logged.timestamp < snapshot.timestamp)..];

            tracing::debug!(
                "Rolling back to {} for an input at {}",
                snapshot.timestamp,
                timestamp
            );

            runtime_guard.load_snapshot(&snapshot.data, false)?;

            for change in replay {
                if insert_change(&runtime_guard, change).is_err() {
                    tracing::error!("Replayed input at {} was late", change.timestamp);
                }
            }
        }

        let mut position = runtime_guard.safe_advance_timestamp();

        while let Some(checkpoint) = self.checkpoint_at_or_after(position + Period::DELTA)
            && checkpoint <= target
        {
            runtime_guard.run(checkpoint - position);
            position = checkpoint;

            if self.final_checksums.contains_key(&checkpoint) {
                continue;
            }

            let mut data = Vec::new();
            runtime_guard.store_snapshot(&mut data)?;
            self.pending_checksums
                .insert(checkpoint, snapshot_hash(&data)?);
            self.snapshots.push_back(Snapshot {
                timestamp: checkpoint,
                data,
            });
        }

        if target > position {
            runtime_guard.run(target - position);
        }

        Ok(())
    }

    fn trim(&mut self, now: Period) {
        let confirmed = self
            .peers
            .values()
            .filter(|peer| peer.is_blocking())
            .map(|peer| peer.confirmed)
            .fold(now, Period::min);

        let Some(keep_from) = self
            .snapshots
            .iter()
            .rposition(|snapshot| snapshot.timestamp <= confirmed)
        else {
            return;
        };

        self.snapshots.drain(..keep_from);

        let oldest_snapshot = self.snapshots[0].timestamp;
        let stale = self
            .log
            .partition_point(|logged| logged.timestamp < oldest_snapshot);
        self.log.drain(..stale);
    }

    fn checkpoint_at_or_after(&self, timestamp: Period) -> Option<Period> {
        let interval = duration_to_period(self.settings.checksum_interval?);

        if interval == Period::ZERO {
            return None;
        }

        Some((timestamp / interval).ceil() * interval)
    }

    fn settle_checksums(&mut self) {
        let settled = self
            .peers
            .values()
            .filter(|peer| peer.is_blocking())
            .map(|peer| peer.confirmed)
            .fold(self.confirmed, Period::min);

        while let Some(entry) = self.pending_checksums.first_entry()
            && *entry.key() <= settled
        {
            let (at, hash) = entry.remove_entry();
            self.final_checksums.insert(at, hash);
            self.broadcast(&Message::Checksum { at, hash });
        }

        while self.final_checksums.len() > KEPT_CHECKSUMS {
            self.final_checksums.pop_first();
        }

        self.compare_checksums();
    }

    fn compare_checksums(&mut self) {
        let mut mismatched = Vec::new();

        for (&peer_id, peer) in &mut self.peers {
            let compared: Vec<_> = peer
                .checksums
                .iter()
                .filter_map(|(at, theirs)| Some((*at, self.final_checksums.get(at)? == theirs)))
                .collect();

            for (at, matches) in compared {
                peer.checksums.remove(&at);

                if !matches {
                    mismatched.push((peer_id, at));

                    break;
                }
            }
        }

        for (peer_id, timestamp) in mismatched {
            match self.role {
                Role::Host => {
                    tracing::error!("Peer desynced at {}, removing it", timestamp);
                    self.remove_peer(peer_id);
                    self.desynced.push(Desynced { peer_id, timestamp });
                }
                Role::Guest => {
                    if self.failure.is_none() {
                        self.failure = Some(RollbackError::ChecksumMismatch { timestamp });
                    }
                }
            }
        }
    }

    fn wake_held(&self) {
        if let Some(waker) = &self.hold_waker {
            waker();
        }
    }

    fn is_spectator(&self, devices: &BTreeSet<ResourcePath>) -> bool {
        self.role == Role::Host && devices.is_empty()
    }

    fn announced_devices_for(&self, target: PlayerId) -> BTreeSet<ResourcePath> {
        let mut devices = self.local_devices.clone();

        if self.role == Role::Host {
            for (&other_peer, state) in &self.peers {
                if other_peer != target {
                    devices.extend(state.devices.iter().cloned());
                }
            }
        }

        devices
    }

    fn broadcast_announced_devices(&mut self) {
        if self.peers.is_empty() {
            return;
        }

        let peer_keys: Vec<_> = self.peers.keys().copied().collect();

        for peer_id in peer_keys {
            let devices = self.announced_devices_for(peer_id);
            let frame = encode(&Message::ControlledDevices(devices));

            if let Some(state) = self.peers.get_mut(&peer_id) {
                state.push_outgoing(frame);
            }
        }
    }

    fn broadcast(&mut self, message: &Message) {
        if self.peers.is_empty() {
            return;
        }

        let frame = encode(message);

        for peer in self.peers.values_mut() {
            peer.push_outgoing(frame.clone());
        }
    }

    fn broadcast_except(&mut self, excluded: PlayerId, message: &Message) {
        let frame = encode(message);

        for (&peer_id, state) in &mut self.peers {
            if peer_id != excluded {
                state.push_outgoing(frame.clone());
            }
        }
    }
}

fn duration_to_period(duration: Duration) -> Period {
    Period::from_num(duration.as_secs_f64())
}

pub(crate) fn capture_snapshot(machine: &Arc<Machine>) -> Result<Snapshot, SnapshotError> {
    let runtime_guard = machine.enter_runtime_exclusive();
    let mut data = Vec::new();
    runtime_guard.store_snapshot(&mut data)?;

    Ok(Snapshot {
        timestamp: runtime_guard.safe_advance_timestamp(),
        data,
    })
}

fn insert_change(runtime_guard: &RuntimeGuard<'_>, change: &InputChange) -> Result<(), LateInput> {
    if !runtime_guard.input_devices().contains_key(&change.path) {
        tracing::warn!("Ignoring input for unknown device {}", change.path);

        return Ok(());
    }

    runtime_guard.insert_inputs_at(
        &change.path,
        change.timestamp,
        change
            .inputs
            .iter()
            .map(|(input, state)| (input.as_ref(), *state)),
    )
}
