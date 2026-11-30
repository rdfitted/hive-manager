//! Short-lived encrypted challenge tickets and authenticated replay accounting.

use super::{Failure, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::{
    aead,
    rand::{SecureRandom as _, SystemRandom},
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;
use uuid::Uuid;

const LIFETIME_MS: u64 = 10_000;
const CLAIMS_PER_SEAT: usize = 64;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const BODY_LEN: usize = 8 + KEY_LEN;
const WIRE_LEN: usize = NONCE_LEN + BODY_LEN + aead::MAX_TAG_LEN;
const DOMAIN: &[u8] = b"hive.credential-broker.ticket.v1";

static TICKETS: LazyLock<Result<Tickets>> = LazyLock::new(Tickets::new);

struct Tickets {
    key: aead::LessSafeKey,
    sequence: AtomicU64,
    started: Instant,
    claimed: Mutex<Claims>,
}

#[derive(Default)]
struct Claims {
    seats: HashMap<(String, String), Vec<Proof>>,
    used: HashSet<Uuid>,
}

#[derive(Clone, Copy)]
pub(super) struct Proof {
    id: Uuid,
    expires: u64,
}

impl Tickets {
    fn new() -> Result<Self> {
        let mut secret = [0u8; KEY_LEN];
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| Failure::AppUnavailable)?;
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &secret)
            .map_err(|_| Failure::AppUnavailable)?;
        Ok(Self {
            key: aead::LessSafeKey::new(key),
            sequence: AtomicU64::new(0),
            started: Instant::now(),
            claimed: Mutex::new(Claims::default()),
        })
    }

    fn elapsed_ms(&self) -> u64 {
        self.started
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    fn next_nonce(&self) -> Result<[u8; NONCE_LEN]> {
        let sequence = self
            .sequence
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| Failure::AppUnavailable)?;
        let mut nonce = [0; NONCE_LEN];
        nonce[4..].copy_from_slice(&sequence.to_be_bytes());
        Ok(nonce)
    }

    fn issue(&self, session: &str, id: Uuid, request_key: [u8; KEY_LEN]) -> Result<String> {
        let expires = self
            .elapsed_ms()
            .checked_add(LIFETIME_MS)
            .ok_or(Failure::AppUnavailable)?;
        let bytes = self.next_nonce()?;
        let nonce = aead::Nonce::assume_unique_for_key(bytes);
        let mut sealed = Vec::with_capacity(WIRE_LEN);
        sealed.extend_from_slice(&bytes);
        sealed.extend_from_slice(&expires.to_be_bytes());
        sealed.extend_from_slice(&request_key);
        self.key
            .seal_in_place_separate_tag(nonce, ticket_aad(session, id), &mut sealed[NONCE_LEN..])
            .map(|tag| sealed.extend_from_slice(tag.as_ref()))
            .map_err(|_| Failure::AppUnavailable)?;
        Ok(STANDARD.encode(sealed))
    }

    fn open_at(
        &self,
        session: &str,
        id: Uuid,
        encoded: &str,
        now: u64,
    ) -> Result<([u8; KEY_LEN], Proof)> {
        if encoded.len() != WIRE_LEN.div_ceil(3) * 4 {
            return Err(Failure::ContextInvalid);
        }
        let mut wire = STANDARD
            .decode(encoded)
            .map_err(|_| Failure::ContextInvalid)?;
        if wire.len() != WIRE_LEN {
            return Err(Failure::ContextInvalid);
        }
        let (nonce, ciphertext) = wire.split_at_mut(NONCE_LEN);
        let nonce =
            aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| Failure::ContextInvalid)?;
        let body = self
            .key
            .open_in_place(nonce, ticket_aad(session, id), ciphertext)
            .map_err(|_| Failure::ContextInvalid)?;
        let (expires, key) = body.split_at(8);
        let expires = u64::from_be_bytes(expires.try_into().map_err(|_| Failure::ContextInvalid)?);
        if expires <= now {
            return Err(Failure::ContextInvalid);
        }
        Ok((
            key.try_into().map_err(|_| Failure::ContextInvalid)?,
            Proof { id, expires },
        ))
    }
}

impl Claims {
    fn claim(&mut self, session: &str, seat: &str, proof: Proof, now: u64) -> Result<()> {
        let used = &mut self.used;
        self.seats.retain(|_, claims| {
            claims.retain(|claim| {
                if claim.expires <= now {
                    used.remove(&claim.id);
                    false
                } else {
                    true
                }
            });
            !claims.is_empty()
        });
        if proof.expires <= now || used.contains(&proof.id) {
            return Err(Failure::ContextInvalid);
        }
        let claims = self
            .seats
            .entry((session.to_owned(), seat.to_owned()))
            .or_default();
        if claims.len() >= CLAIMS_PER_SEAT {
            return Err(Failure::AppUnavailable);
        }
        claims.push(proof);
        used.insert(proof.id);
        Ok(())
    }
}

fn ticket_aad(session: &str, id: Uuid) -> aead::Aad<Vec<u8>> {
    aead::Aad::from([DOMAIN, session.as_bytes(), id.as_bytes()].concat())
}

fn tickets() -> Result<&'static Tickets> {
    TICKETS.as_ref().map_err(|error| *error)
}

pub(super) fn issue(session: &str, id: Uuid, request_key: [u8; KEY_LEN]) -> Result<String> {
    tickets()?.issue(session, id, request_key)
}

pub(super) fn open(session: &str, id: Uuid, encoded: &str) -> Result<([u8; KEY_LEN], Proof)> {
    let tickets = tickets()?;
    tickets.open_at(session, id, encoded, tickets.elapsed_ms())
}

/// Called only after the runtime resolves a live seat from its credential.
pub(super) fn claim_authenticated(session: &str, seat: &str, proof: Proof) -> Result<()> {
    let tickets = tickets()?;
    tickets
        .claimed
        .lock()
        .map_err(|_| Failure::AppUnavailable)?
        .claim(session, seat, proof, tickets.elapsed_ms())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_ticket_is_bound_to_session_and_id_and_expires() {
        let tickets = Tickets::new().unwrap();
        let id = Uuid::new_v4();
        let encoded = tickets.issue("session-a", id, [3; KEY_LEN]).unwrap();
        let (key, proof) = tickets.open_at("session-a", id, &encoded, 0).unwrap();
        assert_eq!(key, [3; KEY_LEN]);
        assert!(tickets.open_at("session-b", id, &encoded, 0).is_err());
        assert!(tickets
            .open_at("session-a", Uuid::new_v4(), &encoded, 0)
            .is_err());
        assert!(tickets
            .open_at("session-a", id, &encoded, proof.expires)
            .is_err());
    }

    #[test]
    fn replay_claims_are_global_but_capacity_is_per_authenticated_seat() {
        let mut registry = Claims::default();
        let proof = Proof {
            id: Uuid::new_v4(),
            expires: 10,
        };
        assert!(registry.claim("session", "alpha", proof, 0).is_ok());
        assert!(registry.claim("session", "beta", proof, 0).is_err());
        for _ in 1..CLAIMS_PER_SEAT {
            assert!(registry
                .claim(
                    "session",
                    "alpha",
                    Proof {
                        id: Uuid::new_v4(),
                        ..proof
                    },
                    0
                )
                .is_ok());
        }
        let later = Proof {
            id: Uuid::new_v4(),
            expires: 20,
        };
        assert!(matches!(
            registry.claim("session", "alpha", later, 0),
            Err(Failure::AppUnavailable)
        ));
        assert!(registry
            .claim(
                "session",
                "beta",
                Proof {
                    id: Uuid::new_v4(),
                    ..later
                },
                0
            )
            .is_ok());
        assert!(registry.claim("session", "alpha", later, 10).is_ok());
    }
}
