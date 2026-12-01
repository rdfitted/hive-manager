//! Operator credential for the local API (#499).
//!
//! Agents can call the local API, so a request needs more than loopback to prove
//! that the operator sent it. Each launch writes a random token under
//! `<app root>/credential-broker/`, which every seat's tool guard already refuses
//! to read (credential material). No agent environment carries it. A request that
//! sends it in `X-Hive-Operator-Token` is the operator: the UI, T3 or an outer agent.
//!
//! The separation comes from the guard, not the OS: agents run as the same user.
//! It grants exactly two privileges: an injection admitted while the hive is frozen,
//! and `POST /api/sessions/{id}/tripwire/resume`. Tool calls stay frozen either way.

use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::RwLock;

pub(crate) const HEADER: &str = "x-hive-operator-token";
const FILE_NAME: &str = "operator-token.json";

static DIGEST: RwLock<Option<[u8; 32]>> = RwLock::new(None);

#[derive(serde::Serialize)]
struct Record<'a> {
    token: &'a str,
}

pub(crate) fn token_path() -> std::io::Result<PathBuf> {
    crate::cred_broker::context::app_root()
        .map(|root| root.join("credential-broker").join(FILE_NAME))
        .map_err(|_| std::io::Error::other("cannot resolve the Hive Manager data directory"))
}

/// Generate this launch's token, accept it, then publish it for operator tools.
/// Call only after the API listener has bound, so an instance that failed to bind
/// never replaces the live token.
pub(crate) fn publish() -> std::io::Result<()> {
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    install(&token);
    crate::cred_broker::context::publish_protected(&token_path()?, &Record { token: &token })
}

pub(crate) fn install(token: &str) {
    *DIGEST.write().unwrap_or_else(|poison| poison.into_inner()) =
        Some(Sha256::digest(token.as_bytes()).into());
}

/// True only for exactly one `X-Hive-Operator-Token` header that matches this
/// launch's token. Compared as SHA-256 digests in constant time.
pub(crate) fn verify(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(HEADER).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some(expected) = *DIGEST.read().unwrap_or_else(|poison| poison.into_inner()) else {
        return false;
    };
    let actual: [u8; 32] = Sha256::digest(value.trim().as_bytes()).into();
    actual
        .iter()
        .zip(expected.iter())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

#[cfg(test)]
pub(crate) const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn verify_accepts_only_one_matching_header() {
        install(TEST_TOKEN);
        let mut headers = HeaderMap::new();
        assert!(!verify(&headers));
        headers.insert(HEADER, HeaderValue::from_static(TEST_TOKEN));
        assert!(verify(&headers));
        headers.append(HEADER, HeaderValue::from_static(TEST_TOKEN));
        assert!(!verify(&headers), "a duplicate header is refused");
        let mut wrong = HeaderMap::new();
        wrong.insert(HEADER, HeaderValue::from_static("0123"));
        assert!(!verify(&wrong));
    }

    #[test]
    fn the_token_lives_where_every_seat_guard_refuses_reads() {
        let path = token_path().unwrap();
        let parts: Vec<_> = path.components().rev().take(3).map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
        assert_eq!(parts, ["operator-token.json", "credential-broker", "hive-manager"]);
    }
}
