//! Encryption of the credentials stored in the instance database.

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};

use crate::data_paths::ENCRYPTION_KEY_CHECK_PLAINTEXT;

/// Length of the AES-256 key in bytes.
const KEY_LEN: usize = 32;

/// Load the AES-256 encryption key, generating one only when allowed.
///
/// If the key file exists at `path`, reads and returns it. Otherwise, when
/// `allow_generate` is set, generates a new random 256-bit key, writes it to
/// `path` with restrictive permissions (0o600), and returns it. Callers pass
/// `allow_generate = false` when the database already holds ciphertext, since
/// a new key would make all of it unreadable.
pub fn load_or_generate_key(path: &Path, allow_generate: bool) -> anyhow::Result<Vec<u8>> {
    if path.exists() {
        let key = fs::read(path)
            .with_context(|| format!("failed to read encryption key: {}", path.display()))?;
        if key.len() != KEY_LEN {
            bail!(
                "encryption key at {} has invalid length: expected {} bytes, got {}",
                path.display(),
                KEY_LEN,
                key.len()
            );
        }
        return Ok(key);
    }

    if !allow_generate {
        bail!(
            "encryption key {} is missing, but the database already holds data encrypted with it. \
             Refusing to generate a new key, because every stored credential would become unreadable. \
             Restore the original key with `oore backup restore`, or set OORED_DATA_DIR to the \
             directory that holds it.",
            path.display()
        );
    }

    let key = generate_random_key()?;
    write_key_file(path, &key)?;
    Ok(key)
}

fn write_key_file(path: &Path, key: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory: {}", parent.display()))?;
    }

    // Private from the start, so nobody else can read it in between.
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, key))
        .with_context(|| format!("failed to write encryption key: {}", path.display()))
}

fn generate_random_key() -> anyhow::Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let mut key = vec![0u8; KEY_LEN];
    rng.fill(&mut key)
        .map_err(|_| anyhow::anyhow!("failed to generate random encryption key"))?;
    Ok(key)
}

fn aead_key(key: &[u8]) -> anyhow::Result<LessSafeKey> {
    let key = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| anyhow::anyhow!("invalid encryption key"))?;
    Ok(LessSafeKey::new(key))
}

/// Encrypt plaintext using AES-256-GCM.
///
/// Returns a base64-encoded string of `nonce || ciphertext || tag`.
pub fn encrypt(plaintext: &str, key: &[u8]) -> anyhow::Result<String> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("failed to generate random nonce"))?;
    let mut in_out = plaintext.as_bytes().to_vec();
    aead_key(key)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut in_out,
        )
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    Ok(BASE64.encode([&nonce[..], &in_out].concat()))
}

/// Decrypt a base64-encoded `nonce || ciphertext || tag` string using AES-256-GCM.
pub fn decrypt(ciphertext_b64: &str, key: &[u8]) -> anyhow::Result<String> {
    let mut data = BASE64
        .decode(ciphertext_b64)
        .context("failed to decode base64 ciphertext")?;
    let (nonce, in_out) = data
        .split_first_chunk_mut::<NONCE_LEN>()
        .context("ciphertext too short to contain nonce and tag")?;
    let plaintext = aead_key(key)?
        .open_in_place(Nonce::assume_unique_for_key(*nonce), Aad::empty(), in_out)
        .map_err(|_| anyhow::anyhow!("decryption failed: invalid key or corrupted data"))?;
    String::from_utf8(plaintext.to_vec()).context("decrypted data is not valid UTF-8")
}

/// Whether `key` decrypts a database's stored key check value.
pub fn key_check_matches(ciphertext: &str, key: &[u8]) -> bool {
    decrypt(ciphertext, key).is_ok_and(|plaintext| plaintext == ENCRYPTION_KEY_CHECK_PLAINTEXT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_ciphertext_stays_readable() {
        // Made with another AES-GCM library: key 7 repeated, nonce 0 to 11.
        let stored = "AAECAwQFBgcICQoLa+SKAnh92OMX0bfZ8glTIR+v5M8vEw==";
        assert_eq!(decrypt(stored, &[7; 32]).unwrap(), "secret");
        assert!(decrypt(stored, &[8; 32]).is_err());
        for short in ["", "AAEC", "AAECAwQFBgcICQoL"] {
            assert!(decrypt(short, &[7; 32]).is_err());
        }

        let sealed = encrypt("secret", &[7; 32]).unwrap();
        assert_ne!(sealed, encrypt("secret", &[7; 32]).unwrap());
        assert_eq!(decrypt(&sealed, &[7; 32]).unwrap(), "secret");
    }
}
