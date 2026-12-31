//! Optional `age` scrypt passphrase encryption (PLAN.md §9.6).
//!
//! Encryption runs on the compressed `DKL1` stream before chunking and FEC, so
//! cross-block parity protects ciphertext and a print spooler never receives
//! plaintext bytes. Output is standard `age` format decodable by `age -d`.

use age::secrecy::SecretString;
use std::io::{Read, Write};
use std::iter;

/// Encrypt `plaintext` using a standard `age` scrypt passphrase recipient.
pub fn encrypt_passphrase(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>, String> {
    if passphrase.is_empty() {
        return Err("encryption passphrase must not be empty".into());
    }
    let secret = SecretString::from(passphrase.to_owned());
    let encryptor = age::Encryptor::with_user_passphrase(secret);
    let mut out = Vec::with_capacity(plaintext.len() + 256);
    let mut writer = encryptor
        .wrap_output(&mut out)
        .map_err(|e| format!("age encrypt init failed: {e}"))?;
    writer
        .write_all(plaintext)
        .map_err(|e| format!("age encrypt write failed: {e}"))?;
    writer
        .finish()
        .map_err(|e| format!("age encrypt finish failed: {e}"))?;
    Ok(out)
}

/// Decrypt an `age` scrypt-encrypted ciphertext using `passphrase`.
pub fn decrypt_passphrase(ciphertext: &[u8], passphrase: &str) -> Result<Vec<u8>, String> {
    if passphrase.is_empty() {
        return Err("archive is encrypted; supply a passphrase to decrypt".into());
    }
    let secret = SecretString::from(passphrase.to_owned());
    let decryptor =
        age::Decryptor::new(ciphertext).map_err(|e| format!("invalid age ciphertext: {e}"))?;
    let identity = age::scrypt::Identity::new(secret);
    let mut reader = decryptor
        .decrypt(iter::once(&identity as &dyn age::Identity))
        .map_err(|e| format!("age decryption failed (wrong passphrase or damaged stream): {e}"))?;
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .map_err(|e| format!("age decryption read failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_passphrase_and_rejects_wrong_key() {
        let msg = b"deckle archival secret payload 1234567890";
        let ct = encrypt_passphrase(msg, "correct-horse-battery").expect("encrypt");
        assert!(ct.starts_with(b"age-encryption.org/v1\n"));
        assert_eq!(
            decrypt_passphrase(&ct, "correct-horse-battery").expect("decrypt"),
            msg
        );
        assert!(decrypt_passphrase(&ct, "wrong-passphrase").is_err());
    }
}
