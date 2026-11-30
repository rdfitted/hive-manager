use super::context::Context;
use super::profile::{self, Tier};
use super::{Failure, Result};
use chrono::{DateTime, Duration, Utc};
use ring::rand::SystemRandom;
use ring::signature::{self, Ed25519KeyPair, KeyPair as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use uuid::Uuid;

const DIR: &str = "credential-approvals";
const APPROVAL_TTL_MINUTES: i64 = 3;
static SIGNER: OnceLock<Result<Ed25519KeyPair>> = OnceLock::new();

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pending {
    pub(crate) version: u32,
    pub(crate) invocation_id: Uuid,
    pub(crate) session: String,
    pub(crate) seat: String,
    pub(crate) profile: String,
    pub(crate) tier: Tier,
    pub(crate) command_index: usize,
    pub(crate) command_label: String,
    pub(crate) fingerprint: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) expires_at: DateTime<Utc>,
    pub(crate) status: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    pending: Pending,
    approved: bool,
    signature: Vec<u8>,
}

fn signer() -> Result<&'static Ed25519KeyPair> {
    SIGNER
        .get_or_init(|| {
            let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .map_err(|_| Failure::ApprovalUnavailable)?;
            Ed25519KeyPair::from_pkcs8(document.as_ref()).map_err(|_| Failure::ApprovalUnavailable)
        })
        .as_ref()
        .map_err(|error| *error)
}

pub(super) fn public_key() -> Result<Vec<u8>> {
    Ok(signer()?.public_key().as_ref().to_vec())
}

pub(super) fn sign_response(material: &[u8]) -> Result<Vec<u8>> {
    Ok(signer()?.sign(material).as_ref().to_vec())
}

pub(super) fn wait(
    context: &Context,
    profile: &str,
    command_index: usize,
    fingerprint: String,
) -> Result<()> {
    let pending = pending_record(
        &context.session,
        &context.seat,
        profile,
        command_index,
        fingerprint,
    );
    let request = record(&context.state_dir, pending.invocation_id, "json");
    publish(&request, &pending).map_err(|_| Failure::ApprovalUnavailable)?;
    let outcome = await_decision(context, &pending);
    if outcome.is_err() {
        let _ = fs::remove_file(request);
    }
    outcome
}

fn pending_record(
    session: &str,
    seat: &str,
    profile: &str,
    command_index: usize,
    fingerprint: String,
) -> Pending {
    let created_at = Utc::now();
    Pending {
        version: 1,
        invocation_id: Uuid::new_v4(),
        session: session.to_owned(),
        seat: seat.to_owned(),
        profile: profile.to_owned(),
        tier: Tier::ProdWrite,
        command_index,
        command_label: command_label(profile, command_index),
        fingerprint,
        created_at,
        expires_at: created_at + Duration::minutes(APPROVAL_TTL_MINUTES),
        status: "pending".into(),
    }
}

fn await_decision(context: &Context, pending: &Pending) -> Result<()> {
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(60 * APPROVAL_TTL_MINUTES as u64);
    let decision = record(&context.state_dir, pending.invocation_id, "decision.json");
    loop {
        super::check_ready(context)?;
        if Utc::now() >= pending.expires_at || std::time::Instant::now() >= deadline {
            return Err(Failure::ApprovalExpired);
        }
        match File::open(&decision) {
            Ok(file) => return consume(context, pending, decode(file)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(_) => return Err(Failure::ApprovalUnavailable),
        }
    }
}

fn consume(context: &Context, pending: &Pending, decision: Decision) -> Result<()> {
    let bytes = signing_material(pending, decision.approved)?;
    let public_key = public_key()?;
    let key = signature::UnparsedPublicKey::new(&signature::ED25519, public_key);
    if pending != &decision.pending || key.verify(&bytes, &decision.signature).is_err() {
        return Err(Failure::ApprovalUnavailable);
    }
    if !decision.approved {
        return Err(Failure::ApprovalRejected);
    }
    let claimed = record(&context.state_dir, pending.invocation_id, "consumed");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(claimed)
        .and_then(|file| file.sync_data())
        .map_err(|_| Failure::ApprovalUnavailable)
}

/// Lane D calls this after operator authentication, using the binding displayed by the card.
pub(crate) fn decide_reviewed(
    state_dir: &Path,
    invocation_id: Uuid,
    expected_review_binding: &str,
    approved: bool,
) -> Result<()> {
    let file = File::open(record(state_dir, invocation_id, "json"))
        .map_err(|_| Failure::ApprovalUnavailable)?;
    let pending: Pending = decode(file)?;
    if pending.invocation_id != invocation_id || !pending.valid() {
        return Err(Failure::ApprovalUnavailable);
    }
    if pending.review_binding() != expected_review_binding {
        return Err(Failure::ApprovalMismatch);
    }
    let signature = signer()?
        .sign(&signing_material(&pending, approved)?)
        .as_ref()
        .to_vec();
    publish(
        &record(state_dir, invocation_id, "decision.json"),
        &Decision {
            pending,
            approved,
            signature,
        },
    )
    .map_err(|_| Failure::ApprovalUnavailable)
}

/// The card reads the same schema the broker binds to its signed decision.
pub(crate) fn list_pending(state_dir: &Path) -> Result<Vec<Pending>> {
    let files = match fs::read_dir(state_dir.join(DIR)) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(Failure::ApprovalUnavailable),
    };
    collect_pending(
        state_dir,
        files.map(|entry| entry.map(|entry| entry.path())),
    )
}

fn collect_pending(
    state_dir: &Path,
    paths: impl Iterator<Item = io::Result<PathBuf>>,
) -> Result<Vec<Pending>> {
    let mut pending = Vec::new();
    for path in paths {
        let path = match path {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(Failure::ApprovalUnavailable),
        };
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        if record(state_dir, id, "decision.json").exists() {
            continue;
        }
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(Failure::ApprovalUnavailable),
        };
        let data: Pending = decode(file)?;
        if id == data.invocation_id && data.valid() {
            pending.push(data);
            if pending.len() == 4096 {
                break;
            }
        }
    }
    pending.sort_by_key(|row| row.created_at);
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_approvals_do_not_hide_a_later_active_request() {
        let state = tempfile::tempdir().unwrap();
        let completed = fixture_pending(state.path(), "fixture-session", "fixture-seat").unwrap();
        let active = fixture_pending(state.path(), "fixture-session", "fixture-seat").unwrap();
        fs::write(
            record(state.path(), completed.invocation_id, "decision.json"),
            "{}",
        )
        .unwrap();
        let completed_path = record(state.path(), completed.invocation_id, "json");
        let paths = std::iter::repeat_n(completed_path, 4096)
            .chain(std::iter::once(record(
                state.path(),
                active.invocation_id,
                "json",
            )))
            .map(Ok);

        let pending = collect_pending(state.path(), paths).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].invocation_id, active.invocation_id);
    }

    #[test]
    fn list_pending_ignores_entries_removed_after_enumeration() {
        let state = tempfile::tempdir().unwrap();
        let removed = fixture_pending(state.path(), "fixture-session", "fixture-seat").unwrap();
        let remaining = fixture_pending(state.path(), "fixture-session", "fixture-seat").unwrap();
        let paths = fs::read_dir(state.path().join(DIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        fs::remove_file(record(state.path(), removed.invocation_id, "json")).unwrap();

        let vanished_entry = Err(io::ErrorKind::NotFound.into());
        let entries = std::iter::once(vanished_entry).chain(paths.into_iter().map(Ok));
        let pending = collect_pending(state.path(), entries).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].invocation_id, remaining.invocation_id);
    }
}

impl Pending {
    pub(crate) fn review_binding(&self) -> String {
        let bytes = serde_json::to_vec(&("hive.credential-approval.review.v1", self))
            .expect("an approval record consists of serializable fields");
        super::context::fingerprint(&bytes)
    }

    fn valid(&self) -> bool {
        self.version == 1
            && self.tier == Tier::ProdWrite
            && self.status == "pending"
            && profile::valid_label(&self.profile)
            && self.command_index > 0
            && self.command_label == command_label(&self.profile, self.command_index)
            && self.fingerprint.len() == 64
            && self
                .fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            && self.expires_at > Utc::now()
            && self.expires_at - self.created_at == Duration::minutes(APPROVAL_TTL_MINUTES)
    }
}

#[cfg(test)]
pub(crate) fn fixture_pending(state_dir: &Path, session: &str, seat: &str) -> Result<Pending> {
    let fingerprint = super::context::fingerprint(b"synthetic prod_write repo_env_file invocation");
    let pending = pending_record(session, seat, "fixture_repo", 1, fingerprint);
    publish(&record(state_dir, pending.invocation_id, "json"), &pending)
        .map_err(|_| Failure::ApprovalUnavailable)?;
    Ok(pending)
}

fn command_label(profile: &str, index: usize) -> String {
    format!("Command {index} of production profile {profile}")
}

fn signing_material(pending: &Pending, approved: bool) -> Result<Vec<u8>> {
    serde_json::to_vec(&("hive.credential-approval.v1", pending, approved))
        .map_err(|_| Failure::ApprovalUnavailable)
}

fn record(state_dir: &Path, id: Uuid, suffix: &str) -> PathBuf {
    state_dir.join(DIR).join(format!("{id}.{suffix}"))
}

fn decode<T: DeserializeOwned>(file: File) -> Result<T> {
    let text = profile::read_text(file).map_err(|_| Failure::ApprovalUnavailable)?;
    serde_json::from_str(&text).map_err(|_| Failure::ApprovalUnavailable)
}

fn publish(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("missing approval directory"))?;
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.as_file().sync_data()?;
    file.persist_noclobber(path)
        .map(|_| ())
        .map_err(|err| err.error)
}

#[cfg(test)]
mod verification_tests {
    use super::*;

    #[test]
    fn untrusted_decision_signature_is_rejected_without_claiming_approval() {
        let scratch = tempfile::tempdir().unwrap();
        let context = Context {
            session: "approval-session".into(),
            seat: "approval-seat".into(),
            vendor: "codex".into(),
            state_dir: scratch.path().to_owned(),
            project_root: scratch.path().to_owned(),
            worktree: scratch.path().to_owned(),
            api_port: 0,
            scrubbed_app_env: Vec::new(),
            child_environment: Default::default(),
            token_tag: Vec::new(),
            record_path: None,
            live: false,
        };
        let pending = pending_record(
            &context.session,
            &context.seat,
            "fixture",
            1,
            "fixture".into(),
        );
        fs::create_dir(scratch.path().join(DIR)).unwrap();
        let unexpected = Decision {
            pending: pending.clone(),
            approved: true,
            signature: vec![0; 64],
        };
        assert!(matches!(
            consume(&context, &pending, unexpected),
            Err(Failure::ApprovalUnavailable)
        ));
        assert!(!record(&context.state_dir, pending.invocation_id, "consumed").exists());

        let signature = sign_response(&signing_material(&pending, true).unwrap()).unwrap();
        let authentic = Decision {
            pending: pending.clone(),
            approved: true,
            signature,
        };
        assert!(consume(&context, &pending, authentic).is_ok());
        assert!(record(&context.state_dir, pending.invocation_id, "consumed").is_file());
    }
}
