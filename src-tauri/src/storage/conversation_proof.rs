//! Canonical conversation envelopes and authenticated reviewer proof.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::coordination::role_contract::{lifecycle_message, review_reply, DeferralLifecycle, ReviewAuthor};
use super::{ConversationMessage, SessionStorage, StorageError};

const MAX_REVIEW_BYTES: u64 = 4096;
static LIFECYCLE_WRITE: parking_lot::Mutex<()> = parking_lot::const_mutex(());

/// App-owned transcript entry. The authentication marker is not part of the
/// public conversation message or its user-controlled renderer payload.
#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct StoredConversationEntry {
    pub message: ConversationMessage,
    pub authenticated_actor: Option<String>,
    #[serde(default)]
    pub review_author: Option<ReviewAuthor>,
}

pub(crate) struct ConversationAuthor {
    pub id: String,
    pub review: Option<ReviewAuthor>,
    pub deferral_coordinator: bool,
}

impl SessionStorage {
    /// Synchronous variant used when draining queued messages on tripwire resume.
    pub(crate) fn append_conversation_message_from_sync(
        &self,
        session_id: &str,
        agent_id: &str,
        from: &str,
        content: &str,
        authenticated_actor: Option<ConversationAuthor>,
    ) -> Result<ConversationMessage, StorageError> {
        let (renderer, data) = crate::actions::render::content_payload(content);
        let message = ConversationMessage {
            timestamp: Utc::now(),
            from: from.to_string(),
            content: content.to_string(),
            renderer,
            data,
        };
        let conversations_dir = self.session_dir(session_id).join("conversations");
        fs::create_dir_all(&conversations_dir)?;
        let path = self.conversation_file_path(session_id, agent_id);
        let mut metadata = serde_json::json!({
            "renderer": message.renderer, "data": message.data, "body_bytes": message.content.len(),
        });
        if let Some(actor) = authenticated_actor.as_ref() {
            metadata["authenticated_actor"] = serde_json::Value::String(actor.id.clone());
        }
        let metadata = format!("<!-- hive-envelope: {metadata} -->\n");
        let entry = format!(
            "---\n[{}] from @{}\n{}{}\n\n",
            message.timestamp.to_rfc3339(),
            message.from,
            metadata,
            message.content
        );
        let shared_author = authenticated_actor.filter(|_| agent_id == "shared");
        let lifecycle = shared_author
            .as_ref()
            .filter(|actor| actor.deferral_coordinator)
            .and_then(|_| lifecycle_message(&message.content, message.timestamp))
            .map(|(target, event)| (self.lifecycle_path(session_id, &target), event));
        let indexed_review = shared_author
            .filter(|actor| actor.review.is_some() && review_reply(&message.content).is_some())
            .and_then(|actor| {
                self.review_path(session_id, &actor.id, message.timestamp)
                    .map(|path| {
                        (
                            path,
                            StoredConversationEntry {
                                message: message.clone(),
                                authenticated_actor: Some(actor.id),
                                review_author: actor.review,
                            },
                        )
                    })
            });
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if let Some((review_path, review)) = &indexed_review {
            let bytes = serde_json::to_vec(review)?;
            if bytes.len() as u64 <= MAX_REVIEW_BYTES {
                write_record(review_path, &bytes, false)?;
            }
        }
        if let Some((lifecycle_path, event)) = lifecycle {
            let _guard = LIFECYCLE_WRITE.lock();
            let current: Option<DeferralLifecycle> = read_record(&lifecycle_path)?;
            if current.is_none_or(|current| current.at < event.at) {
                write_record(&lifecycle_path, &serde_json::to_vec(&event)?, true)?;
            }
        }
        file.write_all(entry.as_bytes())?;
        Ok(message)
    }

    /// Called with a verified actor only by the token-authenticated append route.
    pub(crate) async fn append_conversation_message_from(
        &self,
        session_id: &str,
        agent_id: &str,
        from: &str,
        content: &str,
        authenticated_actor: Option<ConversationAuthor>,
    ) -> Result<ConversationMessage, StorageError> {
        let (renderer, data) = crate::actions::render::content_payload(content);
        let message = ConversationMessage {
            timestamp: Utc::now(),
            from: from.to_string(),
            content: content.to_string(),
            renderer,
            data,
        };
        self.append_conversation_entry(session_id, agent_id, message, authenticated_actor)
            .await
    }

    /// Preserve structured metadata alongside the human-readable conversation body.
    pub async fn append_conversation_envelope(
        &self,
        session_id: &str,
        agent_id: &str,
        from: &str,
        content: &str,
        renderer: Option<String>,
        data: Option<serde_json::Value>,
    ) -> Result<ConversationMessage, StorageError> {
        let message = ConversationMessage {
            timestamp: Utc::now(),
            from: from.to_string(),
            content: content.to_string(),
            renderer,
            data,
        };
        self.append_conversation_entry(session_id, agent_id, message, None)
            .await
    }

    async fn append_conversation_entry(
        &self,
        session_id: &str,
        agent_id: &str,
        message: ConversationMessage,
        authenticated_actor: Option<ConversationAuthor>,
    ) -> Result<ConversationMessage, StorageError> {
        let conversations_dir = self.session_dir(session_id).join("conversations");
        fs::create_dir_all(&conversations_dir)?;
        let path = self.conversation_file_path(session_id, agent_id);
        // Always write the server's metadata line. User content starting with the
        // marker then remains body text and cannot mint an approval on reload.
        let mut metadata = serde_json::json!({
            "renderer": message.renderer, "data": message.data, "body_bytes": message.content.len(),
        });
        if let Some(actor) = authenticated_actor.as_ref() {
            metadata["authenticated_actor"] = serde_json::Value::String(actor.id.clone());
        }
        let metadata = format!("<!-- hive-envelope: {metadata} -->\n");
        let entry = format!(
            "---\n[{}] from @{}\n{}{}\n\n",
            message.timestamp.to_rfc3339(),
            message.from,
            metadata,
            message.content
        );
        let shared_author = authenticated_actor.filter(|_| agent_id == "shared");
        let lifecycle = shared_author.as_ref()
            .filter(|actor| actor.deferral_coordinator)
            .and_then(|_| lifecycle_message(&message.content, message.timestamp))
            .map(|(target, event)| (self.lifecycle_path(session_id, &target), event));
        let indexed_review = shared_author
            .filter(|actor| actor.review.is_some() && review_reply(&message.content).is_some())
            .and_then(|actor| self.review_path(session_id, &actor.id, message.timestamp)
                .map(|path| (path, StoredConversationEntry {
                    message: message.clone(),
                    authenticated_actor: Some(actor.id),
                    review_author: actor.review,
                })));

        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            if let Some((review_path, review)) = &indexed_review {
                let bytes = serde_json::to_vec(review)?;
                if bytes.len() as u64 <= MAX_REVIEW_BYTES {
                    write_record(review_path, &bytes, false)?;
                }
            }
            if let Some((lifecycle_path, event)) = lifecycle {
                let _guard = LIFECYCLE_WRITE.lock();
                let current: Option<DeferralLifecycle> = read_record(&lifecycle_path)?;
                if current.is_none_or(|current| current.at < event.at) {
                    write_record(&lifecycle_path, &serde_json::to_vec(&event)?, true)?;
                }
            }
            // Even an incomplete transcript write must leave its proof intact:
            // a concurrent reader may already have received a complete frame.
            file.write_all(entry.as_bytes())?;
            Ok(())
        })
        .await
        .map_err(|e| {
            StorageError::InvalidPath(format!("Join error in append conversation: {}", e))
        })??;

        Ok(message)
    }

    /// Load one app-owned record addressed by a verified sender and exact reply
    /// timestamp. Ordinary transcript growth cannot hide an indexed review.
    pub(crate) fn authenticated_shared_review(
        &self,
        session_id: &str,
        actor: &str,
        timestamp: DateTime<Utc>,
    ) -> Result<Option<StoredConversationEntry>, StorageError> {
        let Some(path) = self.review_path(session_id, actor, timestamp) else {
            return Ok(None);
        };
        read_record(&path)
    }

    pub(crate) fn deferral_lifecycle(&self, session_id: &str, target: &str) -> Result<Option<DeferralLifecycle>, StorageError> {
        read_record(&self.lifecycle_path(session_id, target))
    }

    fn lifecycle_path(&self, session_id: &str, target: &str) -> PathBuf {
        self.session_dir(session_id).join("conversations").join("deferral-lifecycle")
            .join(format!("{:x}.json", Sha256::digest(target.as_bytes())))
    }

    fn review_path(
        &self,
        session_id: &str,
        actor: &str,
        timestamp: DateTime<Utc>,
    ) -> Option<PathBuf> {
        if actor.is_empty() || !actor.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
            return None;
        }
        Some(self.session_dir(session_id).join("conversations").join("deferral-reviews")
            .join(actor).join(format!("{}-{:09}.json", timestamp.timestamp(), timestamp.timestamp_subsec_nanos())))
    }
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, StorageError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut content = Vec::new();
    file.take(MAX_REVIEW_BYTES + 1).read_to_end(&mut content)?;
    if content.len() as u64 > MAX_REVIEW_BYTES {
        return Err(StorageError::InvalidPath("Indexed reviewer evidence exceeds its read budget".into()));
    }
    Ok(Some(serde_json::from_slice(&content)?))
}

fn write_record(path: &Path, bytes: &[u8], replace: bool) -> Result<(), StorageError> {
    let dir = path.parent().expect("review index path has an actor directory");
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    if replace { temp.persist(path) } else { temp.persist_noclobber(path) }
        .map_err(|error| StorageError::Io(error.error))?;
    Ok(())
}
