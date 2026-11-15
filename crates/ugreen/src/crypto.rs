//! UGOS encryption helpers: MD5 for upload UUIDs and RSA PKCS#1 v1.5 for passwords and the
//! per-request token. The server's key arrives either as a PEM string or as base64 of a PEM.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use md5::{Digest as _, Md5};
use rand_core::OsRng;
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};

/// Decode the server's public key from the forms UGOS uses: base64 of a PEM, a bare PEM, or a
/// base64/DER key. The NAS labels an SPKI key `RSA PUBLIC KEY`, so parse the DER itself rather than
/// trusting the PEM label.
fn public_key(key_text: &str) -> Result<RsaPublicKey, Error> {
    let key_text = key_text.trim();
    if key_text.is_empty() {
        return Err(Error::Other("the server returned an empty RSA key".into()));
    }
    let mut der: Option<Vec<u8>> = None;
    let mut pem = String::new();
    if key_text.contains("-----BEGIN") {
        pem = key_text.to_string();
    } else {
        let decoded = STANDARD.decode(key_text.as_bytes()).map_err(|e| Error::Other(format!("the server's RSA key is not base64: {e}")))?;
        match String::from_utf8(decoded.clone()) {
            Ok(text) if text.contains("-----BEGIN") => pem = text,
            _ => der = Some(decoded),
        }
    }
    if der.is_none() {
        let body: String =
            pem.lines().filter(|line| !line.trim_start().starts_with("-----")).flat_map(|line| line.chars().filter(|c| !c.is_whitespace())).collect();
        der = Some(STANDARD.decode(body.as_bytes()).map_err(|e| Error::Other(format!("the server's RSA key body is not base64: {e}")))?);
    }
    let der = der.ok_or_else(|| Error::Other("the server's RSA key has no DER data".into()))?;
    RsaPublicKey::from_public_key_der(&der)
        .or_else(|_| RsaPublicKey::from_pkcs1_der(&der))
        .map_err(|e| Error::Other(format!("the server's RSA key cannot be read: {e}")))
}

use crate::client::Error;

/// Lower-case hex MD5 of `bytes`.
pub fn md5_hex(bytes: &[u8]) -> String {
    let mut hash = Md5::new();
    hash.update(bytes);
    format!("{:x}", hash.finalize())
}

/// RSA-encrypt `plaintext` with the server's public key and base64 the ciphertext.
///
/// UGOS returns the key in `x-rsa-token` either as PEM or as base64 of PEM text. The key is a
/// public key; decryption happens only on the NAS.
pub fn encrypt_base64(plaintext: &str, key_text: &str) -> Result<String, Error> {
    let key = public_key(key_text)?;
    let mut rng = OsRng;
    let ciphertext = key.encrypt(&mut rng, Pkcs1v15Encrypt, plaintext.as_bytes()).map_err(|e| Error::Other(format!("RSA encryption failed: {e}")))?;
    Ok(STANDARD.encode(ciphertext))
}

/// `URLSearchParams`-style encoding for one query value: unreserved characters stay, everything
/// else is percent-encoded as UTF-8 bytes.
pub fn query_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(char::from(*byte)),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs8::EncodePublicKey;

    #[test]
    fn md5_matches_the_standard_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(query_escape("/Photos & Video/a b.jpg"), "%2FPhotos%20%26%20Video%2Fa%20b.jpg");
    }

    #[test]
    fn rsa_encrypts_a_password_for_the_server() {
        let mut rng = OsRng;
        let private = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let public = rsa::RsaPublicKey::from(&private);
        let pem = public.to_public_key_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        let base64_pem = STANDARD.encode(pem.as_bytes());
        // UGOS labels an SPKI key `RSA PUBLIC KEY`; parse the DER, not the label.
        let mislabelled = pem.replace("BEGIN PUBLIC KEY", "BEGIN RSA PUBLIC KEY").replace("END PUBLIC KEY", "END RSA PUBLIC KEY");
        let base64_mislabelled = STANDARD.encode(mislabelled.as_bytes());
        for key in [pem, base64_pem, mislabelled, base64_mislabelled] {
            let encrypted = encrypt_base64("correct horse battery staple", &key).unwrap();
            let ciphertext = STANDARD.decode(encrypted).unwrap();
            let plain = private.decrypt(Pkcs1v15Encrypt, &ciphertext).unwrap();
            assert_eq!(plain, b"correct horse battery staple");
        }
    }
}
