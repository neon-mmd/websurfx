use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, Generate, KeyInit},
};
use memsafe::Secret;
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroize;

/// Cache key kept for the life of the process.
///
/// The 32-byte key lives here, not inside a long-lived cipher. `Sealed` keeps
/// it in a locked page and unseals it only while an operation borrows it.
/// `Open` is that same key in ordinary memory when the OS refuses the lock
/// (for example a container without `CAP_IPC_LOCK`), so caching still works.
///
/// Dropping the read guard reseals the page. If that reseal fails, `memsafe`
/// aborts the process. That is not the lock-failure path: a failed `mlock`
/// returns `Err` and this process stores `Open` instead.
pub enum ResidentKey {
    /// Key in a locked page.
    Sealed(Secret<32>),
    /// Key in ordinary memory. Drop zeroes it.
    Open(zeroize::Zeroizing<[u8; 32]>),
}

/// Process-lifetime cache key.
pub static CIPHER: OnceLock<Mutex<ResidentKey>> = OnceLock::new();

/// Nonce used with the cache key. This is not the key.
pub static ENCRYPTION_KEY: OnceLock<Nonce> = OnceLock::new();

/// Returns the process-lifetime cache key, creating it on first use.
///
/// A failed lock does not fail this function. The key is stored in [`ResidentKey::Open`]
/// and cache encryption still works.
pub fn cache_cipher() -> &'static Mutex<ResidentKey> {
    CIPHER.get_or_init(|| Mutex::new(install_key()))
}

/// Encrypts or decrypts `bytes` with the resident cache key.
///
/// # Arguments
///
/// * `resident` - The process-lifetime key.
/// * `nonce` - The nonce paired with that key.
/// * `bytes` - Plaintext when `encrypt` is set, ciphertext otherwise.
/// * `encrypt` - Set to encrypt, clear to decrypt.
///
/// # Error
///
/// Returns the AEAD error when the tag does not match or the key cannot be unsealed.
/// Unseal failure is reported as that same error so the cache maps it to
/// `CacheError::EncryptionError` and keeps serving. A failed reseal after a
/// successful unseal aborts inside `memsafe` and does not return.
pub fn apply(
    resident: &mut ResidentKey,
    nonce: &Nonce,
    bytes: &[u8],
    encrypt: bool,
) -> Result<Vec<u8>, chacha20poly1305::aead::Error> {
    match resident {
        ResidentKey::Sealed(protected) => {
            let key = protected
                .read()
                .map_err(|_| chacha20poly1305::aead::Error)?;
            encrypt_with(&key, nonce, bytes, encrypt)
        }
        ResidentKey::Open(key) => encrypt_with(key, nonce, bytes, encrypt),
    }
}

/// Builds a cipher for this call and drops it before returning.
///
/// `ChaCha20Poly1305` copies the key into the cipher. The `zeroize` feature
/// wipes that copy, and the stream-cipher state, when the cipher drops.
fn encrypt_with(
    key: &[u8],
    nonce: &Nonce,
    bytes: &[u8],
    encrypt: bool,
) -> Result<Vec<u8>, chacha20poly1305::aead::Error> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    if encrypt {
        cipher.encrypt(nonce, bytes)
    } else {
        cipher.decrypt(nonce, bytes)
    }
}

/// Installs one random key.
///
/// `Secret::new_with` runs [`fill_key`] only after the page is locked. If
/// locking fails first, the closure never runs and [`random_open_key`] is the
/// only key. If a later protection call fails, `memsafe` wipes the page
/// before returning, and the open key is the one that remains.
fn install_key() -> ResidentKey {
    match Secret::<32>::new_with(fill_key) {
        Ok(sealed) => ResidentKey::Sealed(sealed),
        Err(_) => ResidentKey::Open(random_open_key()),
    }
}

/// Fills `buf` from the system RNG and wipes the staging array.
fn fill_key(buf: &mut [u8; 32]) {
    let mut generated = Key::generate();
    buf.copy_from_slice(generated.as_slice());
    generated.as_mut_slice().zeroize();
}

/// A random key in ordinary memory. Drop zeroes it.
fn random_open_key() -> zeroize::Zeroizing<[u8; 32]> {
    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    fill_key(&mut key);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copies `key` into a locked page, or keeps those same bytes when locking fails.
    fn protect_key(key: &[u8; 32]) -> ResidentKey {
        match Secret::<32>::new_with(|buf| *buf = *key) {
            Ok(sealed) => ResidentKey::Sealed(sealed),
            Err(_) => ResidentKey::Open(zeroize::Zeroizing::new(*key)),
        }
    }

    /// Encrypts a fixed plaintext and checks the decrypt.
    fn round_trip(resident: &mut ResidentKey) {
        let nonce = Nonce::generate();
        let plain = b"cached-search-results";
        let encrypted = apply(resident, &nonce, plain, true).expect("encrypt");
        let decrypted = apply(resident, &nonce, &encrypted, false).expect("decrypt");
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn cache_cipher_round_trips() {
        let mut guard = cache_cipher()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        round_trip(&mut guard);
    }

    #[test]
    fn known_key_round_trips_on_either_path() {
        let key = [7u8; 32];
        let mut resident = protect_key(&key);
        let nonce = Nonce::from_slice(b"unique nonce");
        let encrypted =
            apply(&mut resident, nonce, b"cached-search-results", true).expect("encrypt");
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
        let decrypted = cipher
            .decrypt(nonce, encrypted.as_ref())
            .expect("decrypt with the same key");
        assert_eq!(decrypted, b"cached-search-results");
    }

    #[test]
    fn open_key_round_trips_when_locking_is_unavailable() {
        let mut resident = ResidentKey::Open(random_open_key());
        round_trip(&mut resident);
    }
}
