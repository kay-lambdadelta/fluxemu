use std::{pin::Pin, time::Duration};

use bytes::Bytes;
use fluxemu_identity::{
    Channel, ChannelError, Handshake, HandshakeError, Identity, PlayerId, Profile, Step,
};
use futures::{SinkExt, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::time::timeout;

use crate::{
    session::RollbackError,
    transport::{
        BoxedConnection, Connection, FrameLimit, MAX_FRAME_LENGTH, MAX_HANDSHAKE_FRAME_LENGTH,
        TransportError,
    },
    wire::{PROTOCOL_VERSION, ProtocolVersion},
};

const HANDSHAKE_PROLOGUE: &[u8] = b"FluxEMU";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct StreamConnection<C = BoxedConnection> {
    pub stream: PeerStream<C>,
    pub peer: PlayerId,
    pub peer_profile: Profile,
}

pub(crate) async fn accept_connection<C: Connection>(
    connection: C,
    frame_limit: FrameLimit,
    identity: &Identity,
    profile: &Profile,
) -> Result<StreamConnection<C>, StreamError> {
    timeout(HANDSHAKE_TIMEOUT, async move {
        let (mut stream, peer) = PeerStream::respond(connection, identity).await?;

        if peer == identity.id() {
            return Err(StreamError::SelfConnection);
        }

        frame_limit.set(MAX_FRAME_LENGTH);

        stream.send_message(&PROTOCOL_VERSION).await?;
        stream.send_message(profile).await?;

        let version: ProtocolVersion = stream.receive_message().await?;

        if version != PROTOCOL_VERSION {
            return Err(StreamError::VersionMismatch(version));
        }

        let peer_profile = stream.receive_message().await?;

        Ok(StreamConnection {
            stream,
            peer,
            peer_profile,
        })
    })
    .await
    .map_err(|_| StreamError::HandshakeTimeout)?
}

pub(crate) async fn connect_connection<C: Connection>(
    connection: C,
    frame_limit: FrameLimit,
    identity: &Identity,
    profile: &Profile,
) -> Result<StreamConnection<C>, StreamError> {
    timeout(HANDSHAKE_TIMEOUT, async move {
        let (mut stream, peer) = PeerStream::initiate(connection, identity).await?;

        if peer == identity.id() {
            return Err(StreamError::SelfConnection);
        }

        frame_limit.set(MAX_FRAME_LENGTH);

        let version: ProtocolVersion = stream.receive_message().await?;
        stream.send_message(&PROTOCOL_VERSION).await?;

        if version != PROTOCOL_VERSION {
            return Err(StreamError::VersionMismatch(version));
        }

        let peer_profile = stream.receive_message().await?;
        stream.send_message(profile).await?;

        Ok(StreamConnection {
            stream,
            peer,
            peer_profile,
        })
    })
    .await
    .map_err(|_| StreamError::HandshakeTimeout)?
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub(crate) enum StreamError {
    #[error("Peer speaks protocol version {0}, this build speaks {PROTOCOL_VERSION}")]
    VersionMismatch(ProtocolVersion),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Rollback(#[from] RollbackError),
    #[error(transparent)]
    Handshake(#[from] HandshakeError),
    #[error(transparent)]
    Channel(#[from] ChannelError),
    #[error(transparent)]
    Encode(#[from] rmp_serde::encode::Error),
    #[error(transparent)]
    Decode(#[from] rmp_serde::decode::Error),
    #[error("Frame length {0} exceeds maximum allowed size")]
    FrameTooLarge(usize),
    #[error("Peer disconnected unexpectedly")]
    UnexpectedEof,
    #[error("Handshake timed out")]
    HandshakeTimeout,
    #[error("Connected to a peer with this player's own identity")]
    SelfConnection,
    #[error("Peer sent too much program data before the program started")]
    BufferOverflow,
}

pub(crate) struct PeerStream<C = BoxedConnection> {
    connection: Pin<Box<C>>,
    channel: Channel,
}

impl<C: Connection> PeerStream<C> {
    pub async fn initiate(
        connection: C,
        identity: &Identity,
    ) -> Result<(Self, PlayerId), StreamError> {
        let mut connection = Box::pin(connection);
        let (mut handshake, hello) = Handshake::initiate(identity, HANDSHAKE_PROLOGUE)?;
        send_frame(connection.as_mut(), Bytes::from(hello)).await?;

        let response = recv_frame(connection.as_mut(), MAX_HANDSHAKE_FRAME_LENGTH)
            .await?
            .ok_or(StreamError::UnexpectedEof)?;
        let Step::Established { send, established } = handshake.receive(identity, &response)?
        else {
            return Err(HandshakeError::UnexpectedMessage.into());
        };

        if let Some(finish) = send {
            send_frame(connection.as_mut(), Bytes::from(finish)).await?;
        }

        let established = *established;

        Ok((
            Self {
                connection,
                channel: established.channel,
            },
            established.peer,
        ))
    }

    pub async fn respond(
        connection: C,
        identity: &Identity,
    ) -> Result<(Self, PlayerId), StreamError> {
        let mut connection = Box::pin(connection);
        let mut handshake = Handshake::respond(identity, HANDSHAKE_PROLOGUE)?;

        loop {
            let incoming = recv_frame(connection.as_mut(), MAX_HANDSHAKE_FRAME_LENGTH)
                .await?
                .ok_or(StreamError::UnexpectedEof)?;

            match handshake.receive(identity, &incoming)? {
                Step::Send(reply) => {
                    send_frame(connection.as_mut(), Bytes::from(reply)).await?;
                }
                Step::Established { send, established } => {
                    if let Some(reply) = send {
                        send_frame(connection.as_mut(), Bytes::from(reply)).await?;
                    }

                    let established = *established;

                    return Ok((
                        Self {
                            connection,
                            channel: established.channel,
                        },
                        established.peer,
                    ));
                }
            }
        }
    }

    pub async fn send(&mut self, plaintext: &[u8]) -> Result<(), StreamError> {
        let ciphertext = self.channel.seal(plaintext)?;
        send_frame(self.connection.as_mut(), Bytes::from(ciphertext)).await
    }

    pub async fn receive(&mut self) -> Result<Option<Vec<u8>>, StreamError> {
        let Some(frame) = recv_frame(self.connection.as_mut(), MAX_FRAME_LENGTH).await? else {
            return Ok(None);
        };

        Ok(Some(self.channel.open(&frame)?))
    }

    async fn send_message(&mut self, message: &impl Serialize) -> Result<(), StreamError> {
        self.send(&rmp_serde::to_vec(message)?).await
    }

    async fn receive_message<T: DeserializeOwned>(&mut self) -> Result<T, StreamError> {
        let frame = self.receive().await?.ok_or(StreamError::UnexpectedEof)?;

        Ok(rmp_serde::from_slice(&frame)?)
    }
}

async fn send_frame<C: Connection>(
    mut connection: Pin<&mut C>,
    frame: Bytes,
) -> Result<(), StreamError> {
    connection
        .send(frame)
        .await
        .map_err(|error| StreamError::Transport(TransportError::new(error)))
}

async fn recv_frame<C: Connection>(
    mut connection: Pin<&mut C>,
    max_length: usize,
) -> Result<Option<Bytes>, StreamError> {
    let Some(frame) = connection.next().await else {
        return Ok(None);
    };
    let frame = frame.map_err(|error| StreamError::Transport(TransportError::new(error)))?;

    if frame.len() > max_length {
        return Err(StreamError::FrameTooLarge(frame.len()));
    }

    Ok(Some(frame))
}
