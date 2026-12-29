//! Verify Homebrew's JWS signature (RSA-PSS, SHA-512, unencoded payload).
//!
//! Homebrew signs `BASE64URL(protected) || "." || payload` with the key in
//! `keys/homebrew-1.pem`. The protected header must say `"alg": "PS512"` and
//! `"b64": false`.

use anyhow::{Context as _, Result, bail};
use aws_lc_rs::signature::{RSA_PSS_2048_8192_SHA512, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

const HOMEBREW_PUBLIC_KEY_PEM: &str = include_str!("../keys/homebrew-1.pem");

fn decode_url_base64(text: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .context("decode a base64url JWS field")
}

pub(crate) fn check_critical_header(protected: &str) -> Result<()> {
    let header: serde_json::Value = serde_json::from_slice(&decode_url_base64(protected)?)?;
    if header["crit"] != serde_json::json!(["b64"]) {
        bail!("unexpected critical fields in the signed catalog");
    }
    Ok(())
}

fn public_key_der() -> Result<Vec<u8>> {
    let body: String = HOMEBREW_PUBLIC_KEY_PEM
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    STANDARD
        .decode(body)
        .context("decode the built-in Homebrew API public key")
}

pub fn verify_ps512(protected_b64: &str, signature_b64: &str, payload: &[u8]) -> Result<()> {
    let header: serde_json::Value = serde_json::from_slice(&decode_url_base64(protected_b64)?)
        .context("parse the JWS protected header")?;
    if header.get("alg").and_then(|alg| alg.as_str()) != Some("PS512")
        || header.get("b64").and_then(|b64| b64.as_bool()) != Some(false)
    {
        bail!(
            "the Homebrew API file uses an unsupported signature algorithm ({header}). Expected PS512 with an unencoded payload; check HOMEBREW_API_DOMAIN"
        );
    }
    let signature = decode_url_base64(signature_b64)?;
    let mut message = Vec::with_capacity(protected_b64.len() + 1 + payload.len());
    message.extend_from_slice(protected_b64.as_bytes());
    message.push(b'.');
    message.extend_from_slice(payload);
    let key = public_key_der()?;
    UnparsedPublicKey::new(&RSA_PSS_2048_8192_SHA512, &key)
        .verify(&message, &signature)
        .map_err(|_| {
            anyhow::anyhow!(
                "the Homebrew API file failed signature verification. Run `fm update` again; if it keeps failing, a proxy may be changing the download, or HOMEBREW_API_DOMAIN points at an unsigned mirror"
            )
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn verifies_the_cached_homebrew_file_when_present() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let dir = std::path::Path::new(&home).join("Library/Caches/Homebrew/api/internal");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".jws.json") {
                let bytes = std::fs::read(entry.path()).unwrap();
                crate::index::verify_jws(&bytes).unwrap();
                return;
            }
        }
    }
}
