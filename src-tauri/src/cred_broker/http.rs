//! Single bounded loopback request for secrets resident in the app process.

use super::{
    child::Output, context::Context, profile, Broker, Failure, Invocation, Result, Source,
};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::http::state::AppState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(340);
const REQUEST_LIMIT: usize = 128 * 1024;
const REPLY_LIMIT: usize = 1536 * 1024;
const HEAD_LIMIT: usize = 8192;
const SEAT_HEADER: &str = "X-Hive-Agent-Token";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    nonce: uuid::Uuid,
    profile: String,
    executable: String,
    args: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    result: Result<Output>,
    signature: Vec<u8>,
}

pub(super) fn request(
    context: &Context,
    token: &str,
    invocation: &Invocation,
) -> Result<Result<Output>> {
    if !token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(Failure::ContextInvalid);
    }
    let request = Request {
        nonce: uuid::Uuid::new_v4(),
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
    };
    let body = serde_json::to_vec(&request).map_err(|_| Failure::AppUnavailable)?;
    if body.len() > REQUEST_LIMIT {
        return Err(Failure::Usage);
    }
    let wire = exchange(context, token, &body).map_err(|_| Failure::AppUnavailable)?;
    let reply = parse_response(&wire).ok_or(Failure::AppUnavailable)?;
    let key = UnparsedPublicKey::new(&ED25519, &context.approval_key);
    let signed = response_material(request.nonce, &reply.result)?;
    key.verify(&signed, &reply.signature)
        .map_err(|_| Failure::AppUnavailable)?;
    Ok(reply.result)
}

fn exchange(context: &Context, token: &str, body: &[u8]) -> io::Result<Vec<u8>> {
    let socket = SocketAddr::from((Ipv4Addr::LOCALHOST, context.api_port));
    let mut stream = TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT)?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    write!(stream,
        "POST /api/sessions/{}/credential-broker/run HTTP/1.1\r\nHost: {socket}\r\n{SEAT_HEADER}: {token}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        context.session, body.len())?;
    stream.write_all(body)?;

    let reader = DeadlineReader {
        stream,
        expires: Instant::now() + REQUEST_TIMEOUT,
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

fn parse_response(wire: &[u8]) -> Option<Reply> {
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

/// The authenticated app boundary independently enforces the same profile and runs only app sources.
pub(crate) async fn run(
    State(state): State<Arc<AppState>>,
    Path(session): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> std::result::Result<Json<Reply>, StatusCode> {
    let token = seat_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let seat = state
        .pty_manager
        .read()
        .authenticate_heartbeat(&session, &token)
        .map(|(seat, _)| seat)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce = request.nonce;
    let result = tokio::task::spawn_blocking(move || execute(&session, &seat, &token, request))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let signature = response_material(nonce, &result)
        .and_then(|material| super::approval::sign_response(&material))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(Reply { result, signature }))
}

fn response_material(nonce: uuid::Uuid, result: &Result<Output>) -> Result<Vec<u8>> {
    serde_json::to_vec(&("hive.credential-broker.reply.v1", nonce, result))
        .map_err(|_| Failure::AppUnavailable)
}

fn seat_token(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(SEAT_HEADER).iter();
    let value = values.next()?.to_str().ok()?;
    (values.next().is_none() && !value.is_empty() && value.len() <= 256).then(|| value.to_owned())
}

fn execute(session: &str, seat: &str, token: &str, request: Request) -> Result<Output> {
    let context = Context::load(session, seat, token)?;
    let broker = Broker::new(&context)?;
    if !profile::valid_label(&request.profile) || request.args.len() > 128 {
        return broker.refuse(None, None, Failure::Usage);
    }
    let invocation = Invocation {
        profile: request.profile,
        executable: request.executable.into(),
        args: request.args.into_iter().map(OsString::from).collect(),
    };
    let matched = broker.admit(&invocation)?;
    if !matches!(matched.profile.source, Source::AppEnv { .. }) {
        return broker.refuse(
            Some(&invocation.profile),
            Some(matched.profile.tier),
            Failure::ContextInvalid,
        );
    }
    broker.execute(&invocation, matched, true)
}
