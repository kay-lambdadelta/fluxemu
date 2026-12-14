use data_encoding::HEXLOWER_PERMISSIVE;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Seed(pub(crate) [u8; 32]);

#[derive(Debug, Error)]
#[error("A seed is 64 hexadecimal characters")]
pub struct SeedParseError;

impl Seed {
    pub fn generate() -> Self {
        Self(rand::random())
    }

    pub fn to_hex(&self) -> Zeroizing<String> {
        Zeroizing::new(HEXLOWER_PERMISSIVE.encode(&self.0))
    }

    pub fn from_hex(text: &str) -> Result<Self, SeedParseError> {
        let bytes = Zeroizing::new(
            HEXLOWER_PERMISSIVE
                .decode(text.trim().as_bytes())
                .map_err(|_| SeedParseError)?,
        );

        bytes
            .as_slice()
            .try_into()
            .map(Self)
            .map_err(|_| SeedParseError)
    }
}

impl Serialize for Seed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Seed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Zeroizing::new(String::deserialize(deserializer)?);

        Self::from_hex(&text).map_err(D::Error::custom)
    }
}
