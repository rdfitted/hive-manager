use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::deferral::record_target;

pub(super) fn unquote(value: &str) -> &str {
    let value = value.trim();
    let opening = value.bytes().take_while(|&byte| byte == b'`').count();
    let closing = value.bytes().rev().take_while(|&byte| byte == b'`').count();
    if opening != 0 && opening == closing && opening + closing < value.len() {
        value[opening..value.len() - closing].trim()
    } else {
        value
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct DeferralBinding {
    pub id: Uuid,
    evidence_digest: [u8; 32],
}

impl DeferralBinding {
    pub(super) fn new(id: &str, tried: &str, blocking: &str) -> Option<Self> {
        let id = Uuid::parse_str(unquote(id)).ok()?;
        let (tried, blocking) = (unquote(tried), unquote(blocking));
        if tried.is_empty() || blocking.is_empty() || id.is_nil() {
            return None;
        }
        let mut hash = Sha256::new();
        for field in [tried, blocking] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        Some(Self { id, evidence_digest: hash.finalize().into() })
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DeferralLifecycle {
    pub at: DateTime<Utc>,
    pub binding: Option<DeferralBinding>,
}

/// Canonicalize only complete, unambiguous protocol records.
pub(crate) fn review_reply(content: &str) -> Option<(String, Uuid)> {
    let mut fields = unquote(content).split('|').map(str::trim);
    match (fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()) {
        ("LANE_DEFERRAL_REVIEW", target, request, "verdict=infeasible", None) => Some((
            record_target(target.strip_prefix("target=")?)?,
            Uuid::parse_str(unquote(request.strip_prefix("request_id=")?)).ok()?,
        )),
        _ => None,
    }
}

pub(crate) fn lifecycle_message(content: &str, at: DateTime<Utc>) -> Option<(String, DeferralLifecycle)> {
    let mut fields = unquote(content).split('|').map(str::trim);
    let marker = fields.next()?;
    let target = record_target(fields.next()?.strip_prefix("target=")?)?;
    let binding = match marker {
        "LANE_REOPENED" => None,
        "LANE_DEFERRAL_REVIEW_REQUEST" => Some(DeferralBinding::new(
            fields.next()?.strip_prefix("request_id=")?,
            fields.next()?.strip_prefix("tried=")?,
            fields.next()?.strip_prefix("blocking_fact=")?,
        )?),
        _ => return None,
    };
    if fields.next().is_some() {
        return None;
    }
    Some((target, DeferralLifecycle { at, binding }))
}
