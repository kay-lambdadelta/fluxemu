use clatter::{KeyPair, bytearray::ByteArray, traits::Kem};
use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, Keypair, MlDsa87, Signature, Signer, SigningKey,
    Verifier, VerifyingKey,
};
use ml_kem::{B32, EncodedSizeUser, KemCore, MlKem1024};
use zeroize::{Zeroize, Zeroizing};

use crate::{player_id::PlayerId, seed::Seed};

pub(crate) type StaticKem = clatter::crypto::kem::rust_crypto_ml_kem::MlKem1024;
pub(crate) type KemKeyPair = KeyPair<<StaticKem as Kem>::PubKey, <StaticKem as Kem>::SecretKey>;

pub(crate) const SIGNING_PUBLIC_KEY_LENGTH: usize = size_of::<EncodedVerifyingKey<MlDsa87>>();
pub(crate) const SIGNATURE_LENGTH: usize = size_of::<EncodedSignature<MlDsa87>>();

pub struct Identity {
    id: PlayerId,
    pub(crate) kem: KemKeyPair,
    signing_key: SigningKey<MlDsa87>,
    pub(crate) signing_public_key: Box<[u8; SIGNING_PUBLIC_KEY_LENGTH]>,
}

impl Identity {
    pub fn from_seed(seed: &Seed) -> Self {
        let mut xof = blake3::Hasher::new().update(&seed.0).finalize_xof();

        let mut kem_d = B32::default();
        let mut kem_z = B32::default();
        let mut signing_seed = Zeroizing::new(ml_dsa::Seed::default());
        xof.fill(kem_d.as_mut_slice());
        xof.fill(kem_z.as_mut_slice());
        xof.fill(signing_seed.as_mut_slice());

        let (decapsulation_key, encapsulation_key) =
            MlKem1024::generate_deterministic(&kem_d, &kem_z);
        kem_d.as_mut_slice().zeroize();
        kem_z.as_mut_slice().zeroize();

        let kem_public_key = encapsulation_key.as_bytes();
        let mut kem_secret_key = decapsulation_key.as_bytes();

        let signing_key = SigningKey::<MlDsa87>::from_seed(&signing_seed);
        let signing_public_key: Box<[u8; SIGNING_PUBLIC_KEY_LENGTH]> = signing_key
            .verifying_key()
            .encode()
            .to_vec()
            .into_boxed_slice()
            .try_into()
            .unwrap();

        let kem = KeyPair {
            public: ByteArray::from_slice(kem_public_key.as_slice()),
            secret: ByteArray::from_slice(kem_secret_key.as_slice()),
        };
        kem_secret_key.as_mut_slice().zeroize();

        Self {
            id: PlayerId::from_public_keys(
                kem_public_key.as_slice(),
                signing_public_key.as_slice(),
            ),
            kem,
            signing_key,
            signing_public_key,
        }
    }

    pub fn id(&self) -> PlayerId {
        self.id
    }

    pub(crate) fn sign(&self, message: &[u8]) -> Box<[u8; SIGNATURE_LENGTH]> {
        self.signing_key
            .sign(message)
            .encode()
            .to_vec()
            .into_boxed_slice()
            .try_into()
            .unwrap()
    }
}

pub(crate) fn verify_signature(
    signing_public_key: &[u8; SIGNING_PUBLIC_KEY_LENGTH],
    message: &[u8],
    signature: &[u8; SIGNATURE_LENGTH],
) -> bool {
    let encoded_key =
        EncodedVerifyingKey::<MlDsa87>::try_from(signing_public_key.as_slice()).unwrap();
    let Ok(signature) = Signature::<MlDsa87>::try_from(signature.as_slice()) else {
        return false;
    };

    VerifyingKey::<MlDsa87>::decode(&encoded_key)
        .verify(message, &signature)
        .is_ok()
}
