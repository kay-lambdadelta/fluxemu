use std::fmt::{self, Display};

use clatter::{
    Handshaker, PqHandshake, bytearray::ByteArray, constants::MAX_MESSAGE_LEN,
    crypto::cipher::ChaChaPoly, handshakepattern::noise_pqix, transportstate::TransportState,
};
use serde::{Deserialize, Serialize};
use serde_with::{Bytes, serde_as};
use thiserror::Error;

use crate::{
    channel::Channel,
    hash::Blake3,
    identity::{
        Identity, SIGNATURE_LENGTH, SIGNING_PUBLIC_KEY_LENGTH, StaticKem, verify_signature,
    },
    player_id::PlayerId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl Display for ProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion {
    major: match u16::from_str_radix(env!("CARGO_PKG_VERSION_MAJOR"), 10) {
        Ok(major) => major,
        Err(_) => unreachable!(),
    },
    minor: match u16::from_str_radix(env!("CARGO_PKG_VERSION_MINOR"), 10) {
        Ok(minor) => minor,
        Err(_) => unreachable!(),
    },
};

type NoiseHandshake = PqHandshake<StaticKem, StaticKem, ChaChaPoly, Blake3>;
pub(crate) type Transport = TransportState<ChaChaPoly, Blake3>;

#[derive(Debug, Error)]
pub enum HandshakeError {
    #[error("Peer has handshake version {peer}, this build has {ours}")]
    VersionMismatch {
        peer: ProtocolVersion,
        ours: ProtocolVersion,
    },
    #[error("Peer sent a handshake message out of order")]
    UnexpectedMessage,
    #[error("Peer failed to prove it owns its signing key")]
    InvalidSignature,
    #[error("The handshake already finished or failed")]
    Finished,
    #[error("{0}")]
    Noise(clatter::error::HandshakeError),
    #[error(transparent)]
    Encode(#[from] rmp_serde::encode::Error),
    #[error(transparent)]
    Decode(#[from] rmp_serde::decode::Error),
}

impl From<clatter::error::HandshakeError> for HandshakeError {
    fn from(error: clatter::error::HandshakeError) -> Self {
        Self::Noise(error)
    }
}

#[serde_as]
#[derive(Serialize, Deserialize)]
enum Payload {
    Hello {
        version: ProtocolVersion,
    },
    Response {
        version: ProtocolVersion,
        #[serde_as(as = "Bytes")]
        signing_public_key: Box<[u8; SIGNING_PUBLIC_KEY_LENGTH]>,
        #[serde_as(as = "Bytes")]
        signature: Box<[u8; SIGNATURE_LENGTH]>,
    },
    Finish {
        #[serde_as(as = "Bytes")]
        signing_public_key: Box<[u8; SIGNING_PUBLIC_KEY_LENGTH]>,
        #[serde_as(as = "Bytes")]
        signature: Box<[u8; SIGNATURE_LENGTH]>,
    },
}

pub struct Established {
    pub peer: PlayerId,
    pub channel: Channel,
}

pub enum Step {
    Send(Vec<u8>),
    Established {
        send: Option<Vec<u8>>,
        established: Box<Established>,
    },
}

enum Stage {
    AwaitingHello,
    AwaitingResponse,
    AwaitingFinish,
    Done,
}

pub struct Handshake {
    noise: Option<NoiseHandshake>,
    stage: Stage,
}

impl Handshake {
    pub fn initiate(
        identity: &Identity,
        prologue: &[u8],
    ) -> Result<(Self, Vec<u8>), HandshakeError> {
        let mut handshake = Self {
            noise: Some(new_noise(identity, prologue, true)?),
            stage: Stage::AwaitingResponse,
        };

        let hello = handshake.write(&Payload::Hello {
            version: PROTOCOL_VERSION,
        })?;

        Ok((handshake, hello))
    }

    pub fn respond(identity: &Identity, prologue: &[u8]) -> Result<Self, HandshakeError> {
        Ok(Self {
            noise: Some(new_noise(identity, prologue, false)?),
            stage: Stage::AwaitingHello,
        })
    }

    pub fn receive(&mut self, identity: &Identity, message: &[u8]) -> Result<Step, HandshakeError> {
        match std::mem::replace(&mut self.stage, Stage::Done) {
            Stage::AwaitingHello => self.receive_hello(identity, message),
            Stage::AwaitingResponse => self.receive_response(identity, message),
            Stage::AwaitingFinish => self.receive_finish(message),
            Stage::Done => Err(HandshakeError::Finished),
        }
    }

    fn receive_hello(
        &mut self,
        identity: &Identity,
        message: &[u8],
    ) -> Result<Step, HandshakeError> {
        let Payload::Hello { version } = self.read(message)? else {
            return Err(HandshakeError::UnexpectedMessage);
        };

        if version != PROTOCOL_VERSION {
            return Err(HandshakeError::VersionMismatch {
                peer: version,
                ours: PROTOCOL_VERSION,
            });
        }

        let transcript = self.transcript_hash()?;
        let response = self.write(&Payload::Response {
            version: PROTOCOL_VERSION,
            signing_public_key: identity.signing_public_key.clone(),
            signature: sign_binding(identity, &transcript),
        })?;

        self.stage = Stage::AwaitingFinish;

        Ok(Step::Send(response))
    }

    fn receive_response(
        &mut self,
        identity: &Identity,
        message: &[u8],
    ) -> Result<Step, HandshakeError> {
        let transcript = self.transcript_hash()?;

        let Payload::Response {
            version,
            signing_public_key,
            signature,
        } = self.read(message)?
        else {
            return Err(HandshakeError::UnexpectedMessage);
        };

        if version != PROTOCOL_VERSION {
            return Err(HandshakeError::VersionMismatch {
                peer: version,
                ours: PROTOCOL_VERSION,
            });
        }

        let peer = self.verify_peer(&signing_public_key, &transcript, &signature)?;

        let transcript = self.transcript_hash()?;
        let finish = self.write(&Payload::Finish {
            signing_public_key: identity.signing_public_key.clone(),
            signature: sign_binding(identity, &transcript),
        })?;

        Ok(Step::Established {
            send: Some(finish),
            established: self.establish(peer)?,
        })
    }

    fn receive_finish(&mut self, message: &[u8]) -> Result<Step, HandshakeError> {
        let transcript = self.transcript_hash()?;

        let Payload::Finish {
            signing_public_key,
            signature,
        } = self.read(message)?
        else {
            return Err(HandshakeError::UnexpectedMessage);
        };

        let peer = self.verify_peer(&signing_public_key, &transcript, &signature)?;

        Ok(Step::Established {
            send: None,
            established: self.establish(peer)?,
        })
    }

    fn establish(&mut self, peer: PlayerId) -> Result<Box<Established>, HandshakeError> {
        let noise = self.noise.take().ok_or(HandshakeError::Finished)?;

        Ok(Box::new(Established {
            peer,
            channel: Channel::new(noise.finalize()?),
        }))
    }

    fn noise(&mut self) -> Result<&mut NoiseHandshake, HandshakeError> {
        self.noise.as_mut().ok_or(HandshakeError::Finished)
    }

    fn transcript_hash(&mut self) -> Result<Vec<u8>, HandshakeError> {
        Ok(self.noise()?.get_state().get_hash().as_slice().to_vec())
    }

    fn verify_peer(
        &mut self,
        signing_public_key: &[u8; SIGNING_PUBLIC_KEY_LENGTH],
        transcript: &[u8],
        signature: &[u8; SIGNATURE_LENGTH],
    ) -> Result<PlayerId, HandshakeError> {
        let kem_public_key = self.noise()?.get_remote_static().unwrap();

        let mut message = transcript.to_vec();
        message.extend_from_slice(kem_public_key.as_slice());

        if !verify_signature(signing_public_key, &message, signature) {
            return Err(HandshakeError::InvalidSignature);
        }

        Ok(PlayerId::from_public_keys(
            kem_public_key.as_slice(),
            signing_public_key,
        ))
    }

    fn write(&mut self, payload: &Payload) -> Result<Vec<u8>, HandshakeError> {
        let encoded = rmp_serde::to_vec(payload)?;
        let mut buffer = vec![0; MAX_MESSAGE_LEN];
        let length = self.noise()?.write_message(&encoded, &mut buffer)?;
        buffer.truncate(length);

        Ok(buffer)
    }

    fn read(&mut self, message: &[u8]) -> Result<Payload, HandshakeError> {
        let mut buffer = vec![0; MAX_MESSAGE_LEN];
        let length = self.noise()?.read_message(message, &mut buffer)?;

        Ok(rmp_serde::from_slice(&buffer[..length])?)
    }
}

fn new_noise(
    identity: &Identity,
    prologue: &[u8],
    initiator: bool,
) -> Result<NoiseHandshake, HandshakeError> {
    Ok(NoiseHandshake::new(
        noise_pqix(),
        prologue,
        initiator,
        Some(identity.kem.clone()),
        None,
        None,
        None,
    )?)
}

fn sign_binding(identity: &Identity, transcript: &[u8]) -> Box<[u8; SIGNATURE_LENGTH]> {
    let mut message = transcript.to_vec();
    message.extend_from_slice(identity.kem.public.as_slice());

    identity.sign(&message)
}
