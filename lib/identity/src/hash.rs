use clatter::{
    bytearray::{ByteArray, SensitiveByteArray},
    traits::{CryptoComponent, Hash},
};

// Clatter does not natively support BLAKE3, but it is very good, and already the standard for the codebase

#[derive(Default, Clone)]
pub struct Blake3(blake3::Hasher);

impl CryptoComponent for Blake3 {
    fn name() -> &'static str {
        "BLAKE3"
    }
}

impl Hash for Blake3 {
    type Block = [u8; blake3::BLOCK_LEN];
    type Output = SensitiveByteArray<[u8; blake3::OUT_LEN]>;

    fn input(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn result(self) -> Self::Output {
        Self::Output::from_slice(self.0.finalize().as_bytes())
    }
}
