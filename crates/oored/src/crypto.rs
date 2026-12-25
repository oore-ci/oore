use std::path::PathBuf;

pub use oore_contract::crypto::{decrypt, encrypt, load_or_generate_key};

use crate::util::resolve_oored_data_dir;

/// Resolve the encryption key file path from the platform data directory.
///
/// The key is stored at `{data_root}/encryption.key`, the same path the
/// `oore` CLI uses.
pub fn resolve_key_path() -> anyhow::Result<PathBuf> {
    Ok(oore_contract::data_paths::encryption_key_path(
        &resolve_oored_data_dir()?,
    ))
}

/// Encrypts an optional plaintext string.
pub fn encrypt_opt(plaintext: Option<&str>, key: &[u8]) -> anyhow::Result<Option<String>> {
    plaintext.map(|value| encrypt(value, key)).transpose()
}

/// Decrypts an optional base64 ciphertext string.
pub fn decrypt_opt(ciphertext: Option<&str>, key: &[u8]) -> anyhow::Result<Option<String>> {
    ciphertext.map(|value| decrypt(value, key)).transpose()
}

/// Encrypts plaintext and maps failures to a logged 500 `encryption_error`.
pub fn encrypt_api(
    plaintext: &str,
    key: &[u8],
    message: &'static str,
) -> Result<String, crate::util::ApiFailure> {
    encrypt(plaintext, key).map_err(crate::util::log_api_err(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "encryption_error",
        message,
    ))
}

/// Decrypts ciphertext and maps failures to a logged 500 `decryption_error`.
pub fn decrypt_api(
    ciphertext: &str,
    key: &[u8],
    message: &'static str,
) -> Result<String, crate::util::ApiFailure> {
    decrypt(ciphertext, key).map_err(crate::util::log_api_err(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "decryption_error",
        message,
    ))
}
