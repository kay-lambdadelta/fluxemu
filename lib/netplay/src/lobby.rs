use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use fluxemu_identity::PlayerId;
use fluxemu_runtime::{ResourcePath, scheduler::Period};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc};

use crate::{
    machine_identity::ProgramDescriptor,
    session::{Session, Snapshot},
    stream::{PeerStream, StreamError},
    transport::Connection,
};

const MAX_BUFFERED_ROLLBACK_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceOwner {
    Host,
    Guest { id: PlayerId, name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ProgramRun(u64);

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ProgramStart {
    pub run: ProgramRun,
    pub program: ProgramDescriptor,
    pub assigned_device: Option<ResourcePath>,
    pub initial_snapshot: Snapshot,
    pub confirmed: Period,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RejectReason {
    NotAllowlisted,
    LobbyFull,
    AlreadyConnected,
    Kicked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum UnavailableReason {
    NotInLibrary,
    LaunchFailed,
    NoProgram,
    LoadFailed(String),
    Desynced(String),
}

#[derive(Serialize, Deserialize)]
enum Envelope {
    StartProgram(ProgramStart),
    AssignDevice {
        run: ProgramRun,
        device: Option<ResourcePath>,
    },
    DeviceAssignments {
        run: ProgramRun,
        assignments: BTreeMap<ResourcePath, DeviceOwner>,
    },
    ProgramUnavailable {
        run: ProgramRun,
        reason: UnavailableReason,
    },
    StopProgram {
        run: ProgramRun,
    },
    Rejected(RejectReason),
    Rollback {
        run: ProgramRun,
        payload: Vec<u8>,
    },
}

pub(crate) enum LobbyCommand {
    StartProgram {
        start: ProgramStart,
        session: Arc<Mutex<Session>>,
    },
    AttachProgram {
        run: ProgramRun,
        session: Arc<Mutex<Session>>,
    },
    AssignDevice {
        run: ProgramRun,
        device: Option<ResourcePath>,
    },
    DeviceAssignments {
        run: ProgramRun,
        assignments: BTreeMap<ResourcePath, DeviceOwner>,
    },
    ProgramUnavailable {
        run: ProgramRun,
        reason: UnavailableReason,
    },
    StopProgram {
        run: ProgramRun,
    },
    Reject(RejectReason),
}

pub(crate) enum LobbyEvent {
    StartProgram(ProgramStart),
    AssignDevice {
        run: ProgramRun,
        device: Option<ResourcePath>,
    },
    DeviceAssignments {
        run: ProgramRun,
        assignments: BTreeMap<ResourcePath, DeviceOwner>,
    },
    ProgramUnavailable {
        run: ProgramRun,
        reason: UnavailableReason,
    },
    StopProgram {
        run: ProgramRun,
    },
    Rejected(RejectReason),
    Disconnected(Result<(), StreamError>),
}

struct ActiveSession {
    run: ProgramRun,
    session: Arc<Mutex<Session>>,
}

struct PendingProgram {
    run: ProgramRun,
    frames: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl PendingProgram {
    fn new(run: ProgramRun) -> Self {
        Self {
            run,
            frames: VecDeque::new(),
            bytes: 0,
        }
    }

    fn push(&mut self, frame: Vec<u8>) -> Result<(), StreamError> {
        self.bytes += frame.len();

        if self.bytes > MAX_BUFFERED_ROLLBACK_BYTES {
            return Err(StreamError::BufferOverflow);
        }

        self.frames.push_back(frame);

        Ok(())
    }
}

pub(crate) async fn serve_lobby<C: Connection>(
    peer: PlayerId,
    mut stream: PeerStream<C>,
    mut commands: mpsc::UnboundedReceiver<LobbyCommand>,
    events: mpsc::UnboundedSender<LobbyEvent>,
) {
    let mut active: Option<ActiveSession> = None;
    let result = serve_lobby_inner(peer, &mut stream, &mut commands, &events, &mut active).await;

    if let Some(active_session) = active.take() {
        active_session.session.lock().unwrap().remove_peer(peer);
    }

    let _ = events.send(LobbyEvent::Disconnected(result));
}

async fn serve_lobby_inner<C: Connection>(
    peer: PlayerId,
    stream: &mut PeerStream<C>,
    commands: &mut mpsc::UnboundedReceiver<LobbyCommand>,
    events: &mpsc::UnboundedSender<LobbyEvent>,
    active: &mut Option<ActiveSession>,
) -> Result<(), StreamError> {
    let transmit_notify = Arc::new(Notify::new());
    let mut pending_program: Option<_> = None;

    loop {
        if let Some(active_session) = active.as_ref() {
            loop {
                let outgoing = active_session
                    .session
                    .lock()
                    .unwrap()
                    .poll_transmit_to(peer);
                let Some(payload) = outgoing else {
                    break;
                };

                let encoded = rmp_serde::to_vec(&Envelope::Rollback {
                    run: active_session.run,
                    payload,
                })?;
                stream.send(&encoded).await?;
            }
        }

        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    return Ok(());
                };

                match command {
                    LobbyCommand::StartProgram { start, session } => {
                        let run = start.run;
                        let encoded = rmp_serde::to_vec(&Envelope::StartProgram(start))?;
                        stream.send(&encoded).await?;

                        activate_session(
                            peer,
                            run,
                            session,
                            &transmit_notify,
                            active,
                            &mut pending_program,
                        )?;
                    }
                    LobbyCommand::AttachProgram { run, session } => {
                        activate_session(
                            peer,
                            run,
                            session,
                            &transmit_notify,
                            active,
                            &mut pending_program,
                        )?;
                    }
                    LobbyCommand::AssignDevice { run, device } => {
                        if let Some(active_session) = active.as_ref()
                            && active_session.run == run
                        {
                            active_session
                                .session
                                .lock()
                                .unwrap()
                                .set_peer_devices(peer, device.clone());
                        }

                        let encoded = rmp_serde::to_vec(&Envelope::AssignDevice {
                            run,
                            device,
                        })?;
                        stream.send(&encoded).await?;
                    }
                    LobbyCommand::DeviceAssignments {
                        run,
                        assignments,
                    } => {
                        let encoded = rmp_serde::to_vec(&Envelope::DeviceAssignments {
                            run,
                            assignments,
                        })?;

                        stream.send(&encoded).await?;
                    }
                    LobbyCommand::ProgramUnavailable { run, reason } => {
                        if active.as_ref().is_some_and(|session| session.run == run)
                            && let Some(old) = active.take()
                        {
                            old.session.lock().unwrap().remove_peer(peer);
                        }
                        if pending_program.as_ref().is_some_and(|pending| pending.run == run) {
                            pending_program = None;
                        }

                        let encoded = rmp_serde::to_vec(&Envelope::ProgramUnavailable {
                            run,
                            reason,
                        })?;

                        stream.send(&encoded).await?;
                    }
                    LobbyCommand::StopProgram { run } => {
                        if active.as_ref().is_some_and(|session| session.run == run)
                            && let Some(old) = active.take()
                        {
                            old.session.lock().unwrap().remove_peer(peer);
                        }

                        let encoded = rmp_serde::to_vec(&Envelope::StopProgram { run })?;
                        stream.send(&encoded).await?;
                    }
                    LobbyCommand::Reject(reason) => {
                        let encoded = rmp_serde::to_vec(&Envelope::Rejected(reason))?;
                        let _ = stream.send(&encoded).await;

                        return Ok(());
                    }
                }
            }
            incoming = stream.receive() => {
                let Some(frame) = incoming? else {
                    return Ok(());
                };

                match rmp_serde::from_slice::<Envelope>(&frame)? {
                    Envelope::StartProgram(start) => {
                        if let Some(old) = active.take() {
                            old.session.lock().unwrap().remove_peer(peer);
                        }
                        pending_program = Some(PendingProgram::new(start.run));

                        let _ = events.send(LobbyEvent::StartProgram(start));
                    }
                    Envelope::AssignDevice { run, device } => {
                        let _ = events.send(LobbyEvent::AssignDevice { run, device });
                    }
                    Envelope::DeviceAssignments {
                        run,
                        assignments,
                    } => {
                        let _ = events.send(LobbyEvent::DeviceAssignments {
                            run,
                            assignments,
                        });
                    }
                    Envelope::ProgramUnavailable { run, reason } => {
                        if active.as_ref().is_some_and(|session| session.run == run)
                            && let Some(old) = active.take()
                        {
                            old.session.lock().unwrap().remove_peer(peer);
                        }

                        let _ = events.send(LobbyEvent::ProgramUnavailable { run, reason });
                    }
                    Envelope::StopProgram { run } => {
                        if active.as_ref().is_some_and(|session| session.run == run)
                            && let Some(old) = active.take()
                        {
                            old.session.lock().unwrap().remove_peer(peer);
                        }
                        if pending_program.as_ref().is_some_and(|pending| pending.run == run) {
                            pending_program = None;
                        }

                        let _ = events.send(LobbyEvent::StopProgram { run });
                    }
                    Envelope::Rejected(reason) => {
                        let _ = events.send(LobbyEvent::Rejected(reason));

                        return Ok(());
                    }
                    Envelope::Rollback { run, payload } => {
                        if let Some(active_session) = active.as_ref()
                            && active_session.run == run
                        {
                            active_session
                                .session
                                .lock()
                                .unwrap()
                                .receive(peer, &payload)?;
                        } else if let Some(pending) = &mut pending_program
                            && pending.run == run
                        {
                            pending.push(payload)?;
                        }
                    }
                }
            }
            () = transmit_notify.notified() => {}
        }
    }
}

fn activate_session(
    peer: PlayerId,
    run: ProgramRun,
    session: Arc<Mutex<Session>>,
    transmit_notify: &Arc<Notify>,
    active: &mut Option<ActiveSession>,
    pending_program: &mut Option<PendingProgram>,
) -> Result<(), StreamError> {
    if let Some(old) = active.take() {
        old.session.lock().unwrap().remove_peer(peer);
    }

    {
        let mut guard = session.lock().unwrap();
        let notify = transmit_notify.clone();
        guard.set_peer_transmit_waker(peer, move || notify.notify_one());

        if let Some(pending) = pending_program.take()
            && pending.run == run
        {
            for payload in pending.frames {
                guard.receive(peer, &payload)?;
            }
        }
    }

    *active = Some(ActiveSession { run, session });
    transmit_notify.notify_one();

    Ok(())
}
