//! Authenticate the bound app before sending an encrypted broker invocation.

use super::{
    approval, channel,
    child::Output,
    context::{self, Context},
    profile, Broker, Failure, Invocation, Result,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::http::state::AppState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(340);
const REQUEST_LIMIT: usize = 128 * 1024;
const REPLY_LIMIT: usize = 1536 * 1024;
const HEAD_LIMIT: usize = 8192;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    nonce: Uuid,
    profile: String,
    executable: String,
    args: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuthenticatedRequest {
    token: String,
    request: Request,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    result: Result<Output>,
    signature: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "stage",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum WireRequest {
    Challenge(channel::Hello),
    Execute(channel::Sealed),
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "stage",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum WireReply {
    Challenge(channel::Challenge),
    Execute(Reply),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    instance: Uuid,
    port: u16,
    signing_key: Vec<u8>,
}

/// Endpoint ownership is scoped to the active listener. A replacement endpoint
/// has a different instance ID and is never removed by this publication.
pub(crate) struct EndpointPublication {
    path: PathBuf,
    instance: Uuid,
}

pub(crate) fn publish_endpoint(
    listener: &tokio::net::TcpListener,
) -> io::Result<EndpointPublication> {
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(io::Error::other(
            "credential broker requires a bound loopback listener",
        ));
    }
    let path = endpoint_path().map_err(io::Error::other)?;
    let endpoint = Endpoint {
        instance: Uuid::new_v4(),
        port: addr.port(),
        signing_key: approval::public_key().map_err(io::Error::other)?,
    };
    context::publish_protected(&path, &endpoint)?;
    Ok(EndpointPublication {
        path,
        instance: endpoint.instance,
    })
}

impl Drop for EndpointPublication {
    fn drop(&mut self) {
        if read_endpoint(&self.path).is_ok_and(|endpoint| endpoint.instance == self.instance) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn endpoint_path() -> Result<PathBuf> {
    Ok(context::app_root()?
        .join("credential-broker")
        .join("endpoint.json"))
}

fn read_endpoint(path: &FsPath) -> Result<Endpoint> {
    let text =
        profile::read_text(context::open_protected(path)?).map_err(|_| Failure::AppUnavailable)?;
    let endpoint: Endpoint = serde_json::from_str(&text).map_err(|_| Failure::AppUnavailable)?;
    if endpoint.port == 0 || endpoint.signing_key.len() != 32 {
        return Err(Failure::AppUnavailable);
    }
    Ok(endpoint)
}

pub(super) fn request(
    context: &Context,
    token: &str,
    invocation: &Invocation,
) -> Result<Result<Output>> {
    if context.api_port == 0 {
        return Err(Failure::AppUnavailable);
    }
    let endpoint = read_endpoint(&endpoint_path()?).map_err(|_| Failure::AppUnavailable)?;
    if context.api_port != endpoint.port {
        return Err(Failure::AppUnavailable);
    }
    request_to(&context.session, &endpoint, token, invocation)
}

fn request_to(
    session: &str,
    endpoint: &Endpoint,
    token: &str,
    invocation: &Invocation,
) -> Result<Result<Output>> {
    let request = invocation_request(token, invocation)?;
    let nonce = request.request.nonce;
    let body = serde_json::to_vec(&request).map_err(|_| Failure::AppUnavailable)?;
    if body.len() > REQUEST_LIMIT {
        return Err(Failure::Usage);
    }
    let client = channel::Client::start()?;
    let hello = WireRequest::Challenge(client.hello().clone());
    let WireReply::Challenge(challenge) =
        exchange(endpoint.port, session, &hello, CONNECT_TIMEOUT)?
    else {
        return Err(Failure::AppUnavailable);
    };
    let sealed = client.seal(session, challenge, &endpoint.signing_key, body)?;
    let WireReply::Execute(reply) = exchange(
        endpoint.port,
        session,
        &WireRequest::Execute(sealed),
        REQUEST_TIMEOUT,
    )?
    else {
        return Err(Failure::AppUnavailable);
    };
    let key = UnparsedPublicKey::new(&ED25519, &endpoint.signing_key);
    key.verify(&response_material(nonce, &reply.result)?, &reply.signature)
        .map_err(|_| Failure::AppUnavailable)?;
    Ok(reply.result)
}

fn invocation_request(token: &str, invocation: &Invocation) -> Result<AuthenticatedRequest> {
    if token.is_empty()
        || token.len() > 256
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(Failure::ContextInvalid);
    }
    Ok(AuthenticatedRequest {
        token: token.to_owned(),
        request: Request {
            nonce: Uuid::new_v4(),
            profile: invocation.profile.clone(),
            executable: invocation
                .executable
                .to_str()
                .ok_or(Failure::CommandDenied)?
                .to_owned(),
            args: invocation
                .args
                .iter()
                .map(|arg| arg.to_str().map(str::to_owned))
                .collect::<Option<_>>()
                .ok_or(Failure::CommandDenied)?,
        },
    })
}

fn exchange(
    port: u16,
    session: &str,
    request: &WireRequest,
    timeout: Duration,
) -> Result<WireReply> {
    let body = serde_json::to_vec(request).map_err(|_| Failure::AppUnavailable)?;
    let wire =
        exchange_bytes(port, session, &body, timeout).map_err(|_| Failure::AppUnavailable)?;
    parse_response(&wire).ok_or(Failure::AppUnavailable)
}

fn exchange_bytes(port: u16, session: &str, body: &[u8], timeout: Duration) -> io::Result<Vec<u8>> {
    if !context::valid_session(session) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let socket = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT)?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    write!(stream,
        "POST /api/sessions/{session}/credential-broker/run HTTP/1.1\r\nHost: {socket}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len())?;
    stream.write_all(body)?;
    let reader = DeadlineReader {
        stream,
        expires: Instant::now() + timeout,
    };
    let mut reply = Vec::new();
    reader
        .take((REPLY_LIMIT + HEAD_LIMIT + 1) as u64)
        .read_to_end(&mut reply)?;
    Ok(reply)
}

struct DeadlineReader {
    stream: TcpStream,
    expires: Instant,
}

impl Read for DeadlineReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.expires.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(bytes)
    }
}

fn parse_response<T: serde::de::DeserializeOwned>(wire: &[u8]) -> Option<T> {
    let split = wire.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
    let body = &wire[split + 4..];
    if split > HEAD_LIMIT || body.len() > REPLY_LIMIT {
        return None;
    }
    let mut headers = std::str::from_utf8(&wire[..split]).ok()?.split("\r\n");
    if headers.next()? != "HTTP/1.1 200 OK" {
        return None;
    }
    let mut length = None;
    for header in headers {
        let (name, value) = header.split_once(':')?;
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return None;
            }
            length = value.trim().parse::<usize>().ok();
        }
    }
    if length != Some(body.len()) {
        return None;
    }
    serde_json::from_slice(body).ok()
}

/// The first stage accepts only a public challenge. The second stage unseals
/// a single invocation before authenticating its seat with the runtime registry.
pub(crate) async fn run(
    State(state): State<Arc<AppState>>,
    Path(session): Path<String>,
    Json(wire): Json<WireRequest>,
) -> std::result::Result<Json<WireReply>, StatusCode> {
    if !context::valid_session(&session) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let sealed = match wire {
        WireRequest::Challenge(hello) => {
            return channel::challenge(&session, &hello)
                .map(|challenge| Json(WireReply::Challenge(challenge)))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        }
        WireRequest::Execute(sealed) => sealed,
    };
    let opened = channel::open(&session, sealed).map_err(|_| StatusCode::UNAUTHORIZED)?;
    if opened.payload.len() > REQUEST_LIMIT {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let request: AuthenticatedRequest =
        serde_json::from_slice(&opened.payload).map_err(|_| StatusCode::BAD_REQUEST)?;
    let seat = state
        .pty_manager
        .read()
        .authenticate_heartbeat(&session, &request.token)
        .map(|(seat, _)| seat)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    opened
        .claim_after_authentication(&session, &seat)
        .map_err(|error| match error {
            Failure::ContextInvalid => StatusCode::UNAUTHORIZED,
            _ => StatusCode::TOO_MANY_REQUESTS,
        })?;
    let nonce = request.request.nonce;
    let result = tokio::task::spawn_blocking(move || execute(&state, &session, &seat, request))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let signature = response_material(nonce, &result)
        .and_then(|material| approval::sign_response(&material))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(WireReply::Execute(Reply { result, signature })))
}

fn response_material(nonce: Uuid, result: &Result<Output>) -> Result<Vec<u8>> {
    serde_json::to_vec(&("hive.credential-broker.reply.v1", nonce, result))
        .map_err(|_| Failure::AppUnavailable)
}

fn execute(
    state: &AppState,
    session: &str,
    seat: &str,
    authenticated: AuthenticatedRequest,
) -> Result<Output> {
    let project = state
        .session_controller
        .read()
        .get_session(session)
        .map(|record| record.project_path)
        .ok_or(Failure::ContextInvalid)?;
    let context = Context::from_live(session, seat, &authenticated.token, &project)?;
    let broker = Broker::new(&context)?;
    let request = authenticated.request;
    if !profile::valid_label(&request.profile) || request.args.len() > 128 {
        return broker.refuse(None, None, Failure::Usage);
    }
    let invocation = Invocation {
        profile: request.profile,
        executable: request.executable.into(),
        args: request.args.into_iter().map(OsString::from).collect(),
    };
    broker.execute_from_app(&invocation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    fn accept_fixture(listener: &TcpListener) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("fixture connection unavailable: {error}"),
            }
        }
    }

    #[test]
    fn unauthenticated_listener_receives_only_the_public_challenge() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let session = Uuid::new_v4().to_string();
        let invalid_challenge =
            channel::challenge(&session, channel::Client::start().unwrap().hello()).unwrap();
        let responder = std::thread::spawn(move || {
            let mut stream = accept_fixture(&listener);
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                assert!(!line.to_ascii_lowercase().starts_with("x-hive-agent-token:"));
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut request = vec![0; length.unwrap()];
            reader.read_exact(&mut request).unwrap();
            assert!(matches!(
                serde_json::from_slice::<WireRequest>(&request),
                Ok(WireRequest::Challenge(_))
            ));

            let response = serde_json::to_vec(&WireReply::Challenge(invalid_challenge)).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            )
            .unwrap();
            stream.write_all(&response).unwrap();
            drop(stream);
            // Record only whether a second connection was opened. This fixture never
            // reads an execution request or captures a credential.
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match listener.accept() {
                    Ok(_) => break true,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break false,
                    Err(error) => panic!("fixture listener failed: {error}"),
                }
            }
        });
        let endpoint = Endpoint {
            instance: Uuid::new_v4(),
            port,
            signing_key: approval::public_key().unwrap(),
        };
        let invocation = Invocation {
            profile: "fixture".into(),
            executable: "fixture-tool".into(),
            args: Vec::new(),
        };
        assert!(matches!(
            request_to(
                &session,
                &endpoint,
                "synthetic-no-access-token",
                &invocation
            ),
            Err(Failure::AppUnavailable)
        ));
        assert!(
            !responder.join().unwrap(),
            "client opened an execution connection after an invalid challenge"
        );
    }
    #[tokio::test]
    async fn pinned_listener_authenticates_the_seat_and_returns_a_signed_app_result() {
        use crate::coordination::{InjectionManager, QueueManager};
        use crate::events::EventBus;
        use crate::pty::PtyManager;
        use crate::session::SessionController;
        use crate::storage::{ApplicationStateDb, QueueRepo, SessionStorage};
        use parking_lot::RwLock;

        let storage_dir = tempfile::tempdir().unwrap();
        let storage =
            Arc::new(SessionStorage::new_with_base(storage_dir.path().to_owned()).unwrap());
        let pty = Arc::new(RwLock::new(PtyManager::new()));
        let controller = Arc::new(RwLock::new(SessionController::new(Arc::clone(&pty))));
        let injection = Arc::new(RwLock::new(InjectionManager::new(
            Arc::clone(&pty),
            SessionStorage::new_with_base(storage_dir.path().to_owned()).unwrap(),
        )));
        let bus = EventBus::new(storage.base_dir().clone());
        let database = Arc::new(ApplicationStateDb::open_in_memory().unwrap());
        let repository = Arc::new(QueueRepo::new(Arc::clone(&database)));
        repository.ensure_schema().unwrap();
        let queue = Arc::new(QueueManager::new(repository, Arc::clone(&bus)));
        let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
        let state = Arc::new(AppState::new(
            config, pty, controller, injection, storage, bus, database, queue, None,
        ));
        let session = Uuid::new_v4().to_string();
        let seat = format!("{session}-broker-fixture");
        let token = state
            .pty_manager
            .read()
            .mint_heartbeat_token_for_test(&seat, &session, false);

        let app = axum::Router::new()
            .route(
                "/api/sessions/{id}/credential-broker/run",
                axum::routing::post(run),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = Endpoint {
            instance: Uuid::new_v4(),
            port: listener.local_addr().unwrap().port(),
            signing_key: approval::public_key().unwrap(),
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = tokio::task::spawn_blocking(move || {
            let invocation = Invocation {
                profile: "fixture".into(),
                executable: "fixture-tool".into(),
                args: Vec::new(),
            };
            request_to(&session, &endpoint, &token, &invocation)
        })
        .await
        .unwrap();
        server.abort();
        // The fixture issues a live seat token but deliberately registers no broker session.
        // Only the real app result can reach this nested error.
        assert!(matches!(result, Ok(Err(Failure::ContextInvalid))));
    }
}
