//! Authenticated, single-use encryption for the loopback credential request.

use super::{approval, ticket, Failure, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::{aead, agreement, hkdf, rand::SystemRandom, signature};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const DOMAIN: &str = "hive.credential-broker.channel.v2";
const MAX_SEALED_BYTES: usize = 128 * 1024 + 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hello {
    nonce: Uuid,
    client_key: [u8; 32],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Challenge {
    id: Uuid,
    server_key: [u8; 32],
    ticket: String,
    signature: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sealed {
    id: Uuid,
    encoded: String,
    ticket: String,
}

pub(super) struct Opened {
    pub(super) payload: Vec<u8>,
    proof: ticket::Proof,
}

impl Opened {
    pub(super) fn claim_after_authentication(&self, session: &str, seat: &str) -> Result<()> {
        ticket::claim_authenticated(session, seat, self.proof)
    }
}

pub(super) struct Client {
    hello: Hello,
    private: agreement::EphemeralPrivateKey,
}

impl Client {
    pub(super) fn start() -> Result<Self> {
        let (private, client_key) = ephemeral_pair()?;
        Ok(Self {
            hello: Hello {
                nonce: Uuid::new_v4(),
                client_key,
            },
            private,
        })
    }

    pub(super) fn hello(&self) -> &Hello {
        &self.hello
    }

    pub(super) fn seal(
        self,
        session: &str,
        challenge: Challenge,
        pinned_key: &[u8],
        mut payload: Vec<u8>,
    ) -> Result<Sealed> {
        let material = transcript(session, &self.hello, &challenge)?;
        signature::UnparsedPublicKey::new(&signature::ED25519, pinned_key)
            .verify(
                &signed_material(&material, &challenge.ticket)?,
                &challenge.signature,
            )
            .map_err(|_| Failure::AppUnavailable)?;

        let key = aead_key(&derive_key(self.private, &challenge.server_key, &material)?)?;
        key.seal_in_place_append_tag(nonce(), aad(challenge.id), &mut payload)
            .map_err(|_| Failure::AppUnavailable)?;
        Ok(Sealed {
            id: challenge.id,
            encoded: STANDARD.encode(payload),
            ticket: challenge.ticket,
        })
    }
}

pub(super) fn challenge(session: &str, hello: &Hello) -> Result<Challenge> {
    let (private, server_key) = ephemeral_pair()?;
    let mut challenge = Challenge {
        id: Uuid::new_v4(),
        server_key,
        ticket: String::new(),
        signature: Vec::new(),
    };
    let material = transcript(session, hello, &challenge)?;
    let key = derive_key(private, &hello.client_key, &material)?;
    challenge.ticket = ticket::issue(session, challenge.id, key)?;
    challenge.signature = approval::sign_response(&signed_material(&material, &challenge.ticket)?)?;
    Ok(challenge)
}

pub(super) fn open(session: &str, sealed: Sealed) -> Result<Opened> {
    if sealed.encoded.len() > MAX_SEALED_BYTES.div_ceil(3) * 4 {
        return Err(Failure::Usage);
    }
    let (key, proof) = ticket::open(session, sealed.id, &sealed.ticket)?;
    let mut payload = STANDARD
        .decode(sealed.encoded)
        .map_err(|_| Failure::ContextInvalid)?;
    let length = aead_key(&key)?
        .open_in_place(nonce(), aad(sealed.id), &mut payload)
        .map_err(|_| Failure::ContextInvalid)?
        .len();
    payload.truncate(length);
    Ok(Opened { payload, proof })
}

fn signed_material(transcript: &[u8], ticket: &str) -> Result<Vec<u8>> {
    serde_json::to_vec(&(transcript, ticket)).map_err(|_| Failure::AppUnavailable)
}

fn aead_key(bytes: &[u8; 32]) -> Result<aead::LessSafeKey> {
    aead::UnboundKey::new(&aead::AES_256_GCM, bytes)
        .map(aead::LessSafeKey::new)
        .map_err(|_| Failure::AppUnavailable)
}

fn transcript(session: &str, hello: &Hello, challenge: &Challenge) -> Result<Vec<u8>> {
    serde_json::to_vec(&(DOMAIN, session, hello, challenge.id, challenge.server_key))
        .map_err(|_| Failure::AppUnavailable)
}

fn ephemeral_pair() -> Result<(agreement::EphemeralPrivateKey, [u8; 32])> {
    let private =
        agreement::EphemeralPrivateKey::generate(&agreement::X25519, &SystemRandom::new())
            .map_err(|_| Failure::AppUnavailable)?;
    let public = private
        .compute_public_key()
        .map_err(|_| Failure::AppUnavailable)?;
    let public = public
        .as_ref()
        .try_into()
        .map_err(|_| Failure::AppUnavailable)?;
    Ok((private, public))
}

fn derive_key(
    private: agreement::EphemeralPrivateKey,
    public: &[u8; 32],
    transcript: &[u8],
) -> Result<[u8; 32]> {
    let public = agreement::UnparsedPublicKey::new(&agreement::X25519, public);
    agreement::agree_ephemeral(private, &public, |secret| {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, transcript);
        let key = salt.extract(secret);
        let info = [DOMAIN.as_bytes()];
        let key = key
            .expand(&info, &aead::AES_256_GCM)
            .map_err(|_| Failure::AppUnavailable)?;
        let mut bytes = [0; 32];
        key.fill(&mut bytes).map_err(|_| Failure::AppUnavailable)?;
        Ok(bytes)
    })
    .map_err(|_| Failure::AppUnavailable)?
}

/// Each side generates a new X25519 key per challenge, and each challenge accepts one sealed message.
fn nonce() -> aead::Nonce {
    aead::Nonce::assume_unique_for_key([0; 12])
}

fn aad(id: Uuid) -> aead::Aad<[u8; 16]> {
    aead::Aad::from(*id.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_channel_binds_session_key_and_consumes_each_request_once() {
        let client = Client::start().unwrap();
        let challenge = challenge("fixture-session", client.hello()).unwrap();
        let marker = b"synthetic-broker-fixture";
        let sealed = client
            .seal(
                "fixture-session",
                challenge,
                &approval::public_key().unwrap(),
                marker.to_vec(),
            )
            .unwrap();
        let encoded = serde_json::to_string(&sealed).unwrap();
        assert!(!encoded.contains(std::str::from_utf8(marker).unwrap()));
        assert!(open("different-session", serde_json::from_str(&encoded).unwrap()).is_err());
        let request = open("fixture-session", sealed).unwrap();
        assert_eq!(request.payload, marker);
        assert!(request
            .claim_after_authentication("fixture-session", "fixture-seat")
            .is_ok());
        let replay = open("fixture-session", serde_json::from_str(&encoded).unwrap()).unwrap();
        assert!(replay
            .claim_after_authentication("fixture-session", "fixture-seat")
            .is_err());
    }

    #[test]
    fn abandoned_public_challenges_do_not_consume_broker_capacity() {
        for _ in 0..192 {
            let abandoned = Client::start().unwrap();
            assert!(challenge("capacity-fixture", abandoned.hello()).is_ok());
        }
        let client = Client::start().unwrap();
        let reply = challenge("capacity-fixture", client.hello()).unwrap();
        let sealed = client
            .seal(
                "capacity-fixture",
                reply,
                &approval::public_key().unwrap(),
                vec![0],
            )
            .unwrap();
        let request = open("capacity-fixture", sealed).unwrap();
        assert_eq!(request.payload, [0]);
        assert!(request
            .claim_after_authentication("capacity-fixture", "fixture-seat")
            .is_ok());
    }

    #[test]
    fn challenge_for_another_client_cannot_authenticate_this_channel() {
        let client = Client::start().unwrap();
        let other = Client::start().unwrap();
        let challenge = challenge("fixture-session", other.hello()).unwrap();
        assert!(client
            .seal(
                "fixture-session",
                challenge,
                &approval::public_key().unwrap(),
                Vec::new()
            )
            .is_err());
    }
}
