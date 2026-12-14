use clatter::{constants::MAX_MESSAGE_LEN, error::TransportError};
use strum::FromRepr;
use thiserror::Error;

use crate::handshake::Transport;

const TAG_LENGTH: usize = 16;
const LENGTH_PREFIX: usize = size_of::<u16>();
const FLAG_LENGTH: usize = size_of::<ChunkFlag>();
const MAX_CHUNK_PLAINTEXT: usize = MAX_MESSAGE_LEN - TAG_LENGTH - FLAG_LENGTH;

#[repr(u8)]
#[derive(Clone, Copy, FromRepr)]
enum ChunkFlag {
    More = 0,
    Final = 1,
}

#[derive(Debug, Error)]
pub enum ChannelError {
    #[error("Encrypted frame is malformed")]
    Malformed,
    #[error("{0}")]
    Transport(TransportError),
}

impl From<TransportError> for ChannelError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

pub struct Channel {
    transport: Transport,
}

impl Channel {
    pub(crate) fn new(transport: Transport) -> Self {
        Self { transport }
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, ChannelError> {
        let mut frame =
            Vec::with_capacity(plaintext.len() + LENGTH_PREFIX + FLAG_LENGTH + TAG_LENGTH);
        let mut payload =
            Vec::with_capacity(plaintext.len().min(MAX_CHUNK_PLAINTEXT) + FLAG_LENGTH);
        let mut chunks = plaintext.chunks(MAX_CHUNK_PLAINTEXT).peekable();

        if chunks.peek().is_none() {
            self.seal_chunk(&[], ChunkFlag::Final, &mut payload, &mut frame)?;
        }

        while let Some(chunk) = chunks.next() {
            let flag = if chunks.peek().is_none() {
                ChunkFlag::Final
            } else {
                ChunkFlag::More
            };
            self.seal_chunk(chunk, flag, &mut payload, &mut frame)?;
        }

        Ok(frame)
    }

    pub fn open(&mut self, mut frame: &[u8]) -> Result<Vec<u8>, ChannelError> {
        if frame.is_empty() {
            return Err(ChannelError::Malformed);
        }

        let mut plaintext = Vec::with_capacity(frame.len());

        loop {
            let (length, rest) = frame
                .split_first_chunk::<LENGTH_PREFIX>()
                .ok_or(ChannelError::Malformed)?;
            let length = usize::from(u16::from_le_bytes(*length));

            if length < TAG_LENGTH + FLAG_LENGTH || rest.len() < length {
                return Err(ChannelError::Malformed);
            }

            let (ciphertext, rest) = rest.split_at(length);
            let start = plaintext.len();
            plaintext.resize(start + length - TAG_LENGTH, 0);
            let written = self
                .transport
                .receive(ciphertext, &mut plaintext[start..])?;
            plaintext.truncate(start + written);

            let flag = plaintext
                .pop()
                .and_then(ChunkFlag::from_repr)
                .ok_or(ChannelError::Malformed)?;
            frame = rest;

            match flag {
                ChunkFlag::More => {
                    if frame.is_empty() {
                        return Err(ChannelError::Malformed);
                    }
                }
                ChunkFlag::Final => {
                    if !frame.is_empty() {
                        return Err(ChannelError::Malformed);
                    }
                    return Ok(plaintext);
                }
            }
        }
    }

    fn seal_chunk(
        &mut self,
        chunk: &[u8],
        flag: ChunkFlag,
        payload: &mut Vec<u8>,
        frame: &mut Vec<u8>,
    ) -> Result<(), ChannelError> {
        payload.clear();
        payload.extend_from_slice(chunk);
        payload.push(flag as u8);

        let header_start = frame.len();
        let cipher_start = header_start + LENGTH_PREFIX;

        frame.resize(cipher_start + payload.len() + TAG_LENGTH, 0);
        let written = self.transport.send(payload, &mut frame[cipher_start..])?;

        frame.truncate(cipher_start + written);
        frame[header_start..cipher_start]
            .copy_from_slice(&u16::try_from(written).unwrap().to_le_bytes());

        Ok(())
    }
}
