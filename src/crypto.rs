use aes_gcm::{
    aead::{Aead, AeadCore, Generate, KeyInit},
    Aes256Gcm, Key, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::config::CONFIG;

const ENC_INFO: &[u8] = b"services_manager_server/token-encryption/v1";
const HMAC_INFO: &[u8] = b"services_manager_server/token-hmac/v1";

struct TokenCrypto {
    enc_key: Key<Aes256Gcm>,
    hmac_key: [u8; 32],
}

fn derive_subkeys(master: &[u8]) -> ([u8; 32], [u8; 32]) {
    let hk = Hkdf::<Sha256>::new(None, master);
    let mut enc_key = [0u8; 32];
    let mut hmac_key = [0u8; 32];
    hk.expand(ENC_INFO, &mut enc_key)
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    hk.expand(HMAC_INFO, &mut hmac_key)
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    (enc_key, hmac_key)
}

static TOKEN_CRYPTO: once_cell::sync::Lazy<TokenCrypto> = once_cell::sync::Lazy::new(|| {
    let master = STANDARD
        .decode(CONFIG.token_enc_key.trim())
        .expect("TOKEN_ENC_KEY must be valid base64");
    assert_eq!(
        master.len(),
        32,
        "TOKEN_ENC_KEY must decode to exactly 32 bytes"
    );
    let (enc_key, hmac_key) = derive_subkeys(&master);
    TokenCrypto {
        enc_key: enc_key.into(),
        hmac_key,
    }
});

/// Forces key parsing/validation so a bad `TOKEN_ENC_KEY` fails at startup.
pub fn init() {
    once_cell::sync::Lazy::force(&TOKEN_CRYPTO);
}

const NONCE_LEN: usize = 12;

type TokenNonce = Nonce<<Aes256Gcm as AeadCore>::NonceSize>;

fn checked_nonce(nonce: &[u8]) -> Result<&TokenNonce, String> {
    nonce.try_into().map_err(|_| {
        format!(
            "invalid nonce length: expected {}, got {}",
            NONCE_LEN,
            nonce.len()
        )
    })
}

pub struct EncryptedToken {
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
}

pub fn encrypt_token(plaintext: &str) -> EncryptedToken {
    encrypt_with_key(&TOKEN_CRYPTO.enc_key, plaintext)
}

fn encrypt_with_key(key: &Key<Aes256Gcm>, plaintext: &str) -> EncryptedToken {
    let cipher = Aes256Gcm::new(key);
    let nonce = TokenNonce::generate();
    let ciphertext = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .expect("AES-256-GCM encryption must not fail");
    EncryptedToken {
        ciphertext,
        nonce: nonce.to_vec(),
    }
}

#[cfg(test)]
pub(crate) fn encrypt_token_with_other_key(plaintext: &str) -> EncryptedToken {
    let (key, _) = derive_subkeys(&[7; 32]);
    encrypt_with_key(&key.into(), plaintext)
}

pub fn decrypt_token(ciphertext: &[u8], nonce: &[u8]) -> Result<String, String> {
    decrypt_token_with_key(&TOKEN_CRYPTO.enc_key, ciphertext, nonce)
}

fn decrypt_token_with_key(
    key: &Key<Aes256Gcm>,
    ciphertext: &[u8],
    nonce: &[u8],
) -> Result<String, String> {
    let cipher = Aes256Gcm::new(key);
    let nonce = checked_nonce(nonce)?;
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| "failed to decrypt token".to_string())?;
    String::from_utf8(plaintext).map_err(|_| "decrypted token is not valid UTF-8".to_string())
}

pub fn hmac_token(plaintext: &str) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&TOKEN_CRYPTO.hmac_key)
        .expect("HMAC accepts any key size");
    mac.update(plaintext.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Use fixed test keys instead of the env-backed CONFIG/TOKEN_CRYPTO singleton.

    #[test]
    fn existing_padded_standard_base64_key_decodes_to_the_same_bytes() {
        // Synthetic 32-byte key encoded with base64 0.22's STANDARD engine.
        let encoded = "+/v7+/v7+/v7+/v7+/v7+/v7+/v7+/v7+/v7+/v7+/s=";
        assert_eq!(STANDARD.decode(encoded).unwrap(), [0xfb; 32]);
        assert!(STANDARD.decode(encoded.trim_end_matches('=')).is_err());
    }

    #[test]
    fn nonce_length_is_checked() {
        assert!(checked_nonce(&[0u8; 12]).is_ok());
        assert!(checked_nonce(&[0u8; 11]).is_err());
        assert!(checked_nonce(&[0u8; 13]).is_err());
        assert!(checked_nonce(&[]).is_err());
    }

    #[test]
    fn decrypts_token_written_by_aes_gcm_0_10() {
        // Generated with aes-gcm 0.10.3 and the original v1 key derivation:
        // master key [7u8; 32], nonce b"0123456789ab", no AAD.
        // The ciphertext includes the trailing 16-byte authentication tag.
        let ciphertext = STANDARD
            .decode("YCwlpKljKDk2ZfOYct1hl/oJpWV+6Xl7qNGKyxwiuIc=")
            .unwrap();
        let (enc_key, _) = derive_subkeys(&[7u8; 32]);
        assert_eq!(
            decrypt_token_with_key(&enc_key.into(), &ciphertext, b"0123456789ab").unwrap(),
            "legacy-bot-token"
        );
    }

    #[test]
    fn persisted_token_key_and_hmac_vectors() {
        // HKDF-SHA256 with no salt and the v1 info strings is part of the
        // persisted token format. These fixed values were independently
        // calculated with Python's hashlib/hmac (RFC 5869 extract + expand).
        let (enc_key, hmac_key) = derive_subkeys(&[7u8; 32]);
        assert_eq!(
            enc_key,
            [
                220, 245, 244, 136, 190, 174, 66, 137, 160, 62, 115, 2, 73, 157, 132, 152, 18, 140,
                56, 130, 32, 16, 160, 34, 249, 227, 200, 60, 53, 217, 173, 254
            ]
        );
        assert_eq!(
            hmac_key,
            [
                179, 206, 160, 186, 1, 177, 25, 117, 151, 72, 12, 1, 101, 77, 232, 231, 47, 185,
                206, 180, 170, 97, 187, 96, 26, 127, 22, 210, 121, 224, 88, 48
            ]
        );
        let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&hmac_key).unwrap();
        mac.update(b"token-a");
        assert_eq!(
            mac.finalize().into_bytes().as_slice(),
            [
                5, 67, 105, 235, 139, 175, 106, 189, 98, 37, 73, 69, 3, 218, 138, 152, 83, 150,
                194, 52, 46, 57, 52, 243, 210, 165, 114, 73, 133, 40, 232, 46
            ]
        );
    }

    #[test]
    fn derive_subkeys_is_deterministic() {
        let master = [7u8; 32];
        let (enc1, hmac1) = derive_subkeys(&master);
        let (enc2, hmac2) = derive_subkeys(&master);
        assert_eq!(enc1, enc2);
        assert_eq!(hmac1, hmac2);
    }

    #[test]
    fn derive_subkeys_enc_and_hmac_differ() {
        let master = [7u8; 32];
        let (enc, hmac) = derive_subkeys(&master);
        assert_ne!(enc, hmac);
    }

    #[test]
    fn derive_subkeys_differs_for_different_master_keys() {
        let master_a = [1u8; 32];
        let master_b = [2u8; 32];
        let (enc_a, hmac_a) = derive_subkeys(&master_a);
        let (enc_b, hmac_b) = derive_subkeys(&master_b);
        assert_ne!(enc_a, enc_b);
        assert_ne!(hmac_a, hmac_b);
    }

    #[test]
    fn encrypt_decrypt_round_trip_with_manual_key() {
        // Exercise the AES-GCM encrypt/decrypt primitives directly (not via
        // the CONFIG-backed singleton) to keep this test independent of env vars.
        let master = [9u8; 32];
        let (enc_key, _hmac_key) = derive_subkeys(&master);
        let key = enc_key.into();
        let cipher = Aes256Gcm::new(&key);

        let plaintext = "super-secret-bot-token";

        let nonce1 = TokenNonce::generate();
        let ct1 = cipher.encrypt(&nonce1, plaintext.as_bytes()).unwrap();
        let nonce2 = TokenNonce::generate();
        let ct2 = cipher.encrypt(&nonce2, plaintext.as_bytes()).unwrap();

        // Random nonces => different ciphertexts/nonces for identical plaintext.
        assert_ne!(nonce1.to_vec(), nonce2.to_vec());
        assert_ne!(ct1, ct2);

        let decrypted = cipher.decrypt(&nonce1, ct1.as_ref()).unwrap();
        assert_eq!(String::from_utf8(decrypted).unwrap(), plaintext);
    }

    #[test]
    fn hmac_is_deterministic_and_distinguishes_inputs_manual_key() {
        let master = [3u8; 32];
        let (_enc_key, hmac_key) = derive_subkeys(&master);

        let mac_for = |input: &str| {
            let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&hmac_key).unwrap();
            mac.update(input.as_bytes());
            mac.finalize().into_bytes().to_vec()
        };

        let a1 = mac_for("token-a");
        let a2 = mac_for("token-a");
        let b = mac_for("token-b");

        assert_eq!(a1, a2);
        assert_ne!(a1, b);
    }
}
