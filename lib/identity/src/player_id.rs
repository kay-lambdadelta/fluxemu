use std::{
    fmt::{self, Display},
    str::FromStr,
};

use data_encoding::HEXLOWER_PERMISSIVE;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use serde_with::{Bytes, DeserializeAs, SerializeAs};
use thiserror::Error;

const VERSION: u8 = 0;
const FINGERPRINT_LENGTH: usize = 8;

#[derive(Debug, Error)]
pub enum PlayerIdParseError {
    #[error("A player id is 33 bytes")]
    Malformed,
    #[error("Unsupported player id version {0}")]
    Version(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlayerId {
    version: u8,
    hash: [u8; 32],
}

impl PlayerId {
    pub(crate) fn from_public_keys(kem_public_key: &[u8], signing_public_key: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(kem_public_key);
        hasher.update(signing_public_key);

        Self {
            version: VERSION,
            hash: *hasher.finalize().as_bytes(),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PlayerIdParseError> {
        let (&version, hash) = bytes.split_first().ok_or(PlayerIdParseError::Malformed)?;

        if version != VERSION {
            return Err(PlayerIdParseError::Version(version));
        }

        Ok(Self {
            version,
            hash: hash.try_into().map_err(|_| PlayerIdParseError::Malformed)?,
        })
    }

    pub fn to_bytes(&self) -> [u8; 33] {
        let mut bytes = [0; 33];
        bytes[0] = self.version;
        bytes[1..].copy_from_slice(&self.hash);

        bytes
    }

    pub fn fingerprint(&self) -> String {
        HEXLOWER_PERMISSIVE
            .encode(&self.hash[..FINGERPRINT_LENGTH])
            .as_bytes()
            .chunks(4)
            .map(|group| std::str::from_utf8(group).unwrap())
            .collect::<Vec<_>>()
            .join("-")
    }
}

impl Display for PlayerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&HEXLOWER_PERMISSIVE.encode(&self.to_bytes()))
    }
}

impl FromStr for PlayerId {
    type Err = PlayerIdParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = HEXLOWER_PERMISSIVE
            .decode(text.trim().as_bytes())
            .map_err(|_| PlayerIdParseError::Malformed)?;

        Self::from_bytes(&bytes)
    }
}

impl Serialize for PlayerId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.to_string())
        } else {
            Bytes::serialize_as(&self.to_bytes(), serializer)
        }
    }
}

impl<'de> Deserialize<'de> for PlayerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            String::deserialize(deserializer)?
                .parse()
                .map_err(D::Error::custom)
        } else {
            let bytes: Vec<u8> = Bytes::deserialize_as(deserializer)?;

            Self::from_bytes(&bytes).map_err(D::Error::custom)
        }
    }
}
