//! HMAC signatures for the caches CI jobs share, keyed by `FERMUT_CACHE_KEY`.

use anyhow::{Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tracing::warn;

/// Env var that activates HMAC-signed caches. When set, every result cache
/// entry (and the ty verdict cache, as a whole) is signed on insert and verified on load; entries that fail to
/// verify are dropped with a warning. When unset, cache I/O behaves as it
/// always has — no signing, no verification.
///
/// Intended for CI where the cache may be restored from a shared artifact
/// store and a malicious PR could otherwise pre-seed `Killed` outcomes for
/// real survivors to game the score. Store the key as a secret and inject
/// it on every job. The value is treated as raw bytes; pick something with
/// at least 128 bits of entropy.
const CACHE_KEY_ENV: &str = "FERMUT_CACHE_KEY";

type HmacSha256 = Hmac<Sha256>;

pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> Result<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).context("hmac key init")?;
    mac.update(msg);
    Ok(mac.finalize().into_bytes().into())
}

/// Hex HMAC of `msg`. Start `msg` with a tag naming what is signed, so a
/// signature can't be moved to another kind of data.
pub(crate) fn sign(key: &[u8], msg: &[u8]) -> Result<String> {
    Ok(hex::encode(hmac_sha256(key, msg)?))
}

/// Whether `stored` is [`sign`]'s output for `msg`, in constant time.
pub(crate) fn signature_matches(key: &[u8], msg: &[u8], stored: &str) -> bool {
    sign(key, msg).is_ok_and(|expected| same_signature(stored, &expected))
}

/// Compare two hex signatures in constant time.
pub(crate) fn same_signature(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

pub(crate) fn cache_key_from_env() -> Option<Vec<u8>> {
    match std::env::var(CACHE_KEY_ENV) {
        Ok(v) if v.is_empty() => {
            // Exporting `FERMUT_CACHE_KEY=` (empty) is almost always a
            // misconfiguration: the user thinks signing is on, but the
            // empty-string branch silently disables it. Warn loudly so
            // the next CI log line points straight at the issue.
            warn!(
                "{CACHE_KEY_ENV} is set but empty; cache HMAC signing is DISABLED. \
                 Unset the variable to suppress this warning, or set a real key."
            );
            None
        }
        Ok(v) => {
            if v.len() < 16 {
                // 16 bytes ≈ 128 bits, the documented floor. Short keys
                // still produce a MAC, but the security margin shrinks.
                warn!(
                    bytes = v.len(),
                    "{CACHE_KEY_ENV} is shorter than the documented 16-byte floor; \
                     HMAC strength is reduced."
                );
            }
            Some(v.into_bytes())
        }
        Err(_) => None,
    }
}
