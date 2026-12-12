use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, Generate, KeyInit},
};
use memsafe::MemSafe;
use std::sync::{Mutex, OnceLock};

/// Cache cipher kept for the life of the process.
///
/// `ChaCha20Poly1305` stores its 32-byte key inline. `Sealed` keeps that key
/// in a locked page and unseals it only while an operation borrows it.
/// `Open` is the same cipher in ordinary memory when the OS refuses the lock
/// (for example a container without `CAP_IPC_LOCK`), so caching still works.
pub enum ResidentCipher {
    Sealed(MemSafe<ChaCha20Poly1305>),
    Open(ChaCha20Poly1305),
}

/// Process-lifetime cache cipher.
pub static CIPHER: OnceLock<Mutex<ResidentCipher>> = OnceLock::new();

/// Nonce used with the cache cipher. This is not the key.
pub static ENCRYPTION_KEY: OnceLock<Nonce> = OnceLock::new();

pub fn cache_cipher() -> &'static Mutex<ResidentCipher> {
    CIPHER.get_or_init(|| {
        let cipher = ChaCha20Poly1305::new(&Key::generate());
        let resident = match MemSafe::new(cipher) {
            Ok(sealed) => ResidentCipher::Sealed(sealed),
            Err(_) => ResidentCipher::Open(ChaCha20Poly1305::new(&Key::generate())),
        };
        Mutex::new(resident)
    })
}

pub fn apply(
    resident: &mut ResidentCipher,
    nonce: &Nonce,
    bytes: &[u8],
    encrypt: bool,
) -> Result<Vec<u8>, chacha20poly1305::aead::Error> {
    let transform = |cipher: &ChaCha20Poly1305| {
        if encrypt {
            cipher.encrypt(nonce, bytes)
        } else {
            cipher.decrypt(nonce, bytes)
        }
    };
    match resident {
        ResidentCipher::Sealed(protected) => {
            let cipher = protected
                .read()
                .map_err(|_| chacha20poly1305::aead::Error)?;
            transform(&cipher)
        }
        ResidentCipher::Open(cipher) => transform(cipher),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(resident: &mut ResidentCipher) {
        let nonce = Nonce::generate();
        let plain = b"cached-search-results";
        let encrypted = apply(resident, &nonce, plain, true).expect("encrypt");
        let decrypted = apply(resident, &nonce, &encrypted, false).expect("decrypt");
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn sealed_or_open_cipher_round_trips() {
        let cipher = ChaCha20Poly1305::new(&Key::generate());
        let mut resident = match MemSafe::new(cipher) {
            Ok(sealed) => ResidentCipher::Sealed(sealed),
            Err(_) => ResidentCipher::Open(ChaCha20Poly1305::new(&Key::generate())),
        };
        round_trip(&mut resident);
    }

    #[test]
    fn open_cipher_round_trips_when_locking_is_unavailable() {
        let mut resident = ResidentCipher::Open(ChaCha20Poly1305::new(&Key::generate()));
        round_trip(&mut resident);
    }
}
