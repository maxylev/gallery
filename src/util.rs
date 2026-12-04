//! Small helpers shared by the storage modules.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Seconds in a UTC day, the bucket size of `views_daily`.
pub(crate) const DAY_SECS: i64 = 86_400;

/// The current time as UTC unix seconds.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// The unix day number (days since 1970-01-01 UTC) of a timestamp.
pub fn unix_day(timestamp: i64) -> i64 {
    timestamp.div_euclid(DAY_SECS)
}

/// Lowercase hexadecimal encoding.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// The SHA-256 digest of `bytes` as 64 lowercase hex digits.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The SHA-256 digest of `text`, for storing secrets and URLs as fixed-size keys.
pub(crate) fn sha256(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// A random 256-bit value as 64 hex digits, from the operating system.
pub(crate) fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).context("the operating system has no random source")?;
    Ok(hex(&bytes))
}

/// Whether `text` is a 64-digit lowercase hexadecimal SHA-256.
pub(crate) fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_ids_use_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(is_sha256_hex(&sha256_hex(b"abc")));
        assert!(!is_sha256_hex(&sha256_hex(b"abc").to_uppercase()));
        assert!(!is_sha256_hex("abc"));
    }

    #[test]
    fn days_floor_toward_the_past() {
        assert_eq!(unix_day(0), 0);
        assert_eq!(unix_day(DAY_SECS - 1), 0);
        assert_eq!(unix_day(DAY_SECS), 1);
        assert_eq!(unix_day(-1), -1);
    }

    #[test]
    fn random_tokens_are_distinct_hex() {
        let (a, b) = (random_hex().unwrap(), random_hex().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
