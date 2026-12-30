//! Provider realtime session forwarding.
//!
//! The realtime surface deliberately has its own lifecycle. HTTP relay requests
//! can retry before a response starts, while a realtime session becomes an
//! external side effect as soon as the first media or protocol frame is sent.

mod egress;
mod heartbeat;

pub use heartbeat::ReadProgress;

use axum::{
    extract::{ConnectInfo, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use heartbeat::{Heartbeat, RealtimeLimits};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, time::timeout};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, protocol::Message};

use crate::{
    ProviderProtocol,
    rewrite::{self, RewriteConfig},
    server::{
        AppState, ProtocolCredential, error, extract_credential, model_allowed, route_for_model,
    },
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_HANDSHAKE_FRAMES: usize = 1024;
const STORE_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug, Deserialize)]
pub struct RealtimeQuery {
    pub model: Option<String>,
    pub provider_id: Option<i64>,
    pub upstream_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Handshaking,
    Open,
    Closed,
}

#[derive(Clone, Debug)]
struct SessionSummary {
    session_id: String,
    request_id: String,
    protocol: String,
    model: String,
    provider_id: i64,
    started: Instant,
    state: SessionState,
    client_to_upstream_frames: u64,
    upstream_to_client_frames: u64,
    client_to_upstream_bytes: u64,
    upstream_to_client_bytes: u64,
    sent_side_effect: bool,
    close_reason: &'static str,
}

impl SessionSummary {
    fn new(
        session_id: String,
        request_id: String,
        protocol: String,
        model: String,
        provider_id: i64,
    ) -> Self {
        Self {
            session_id,
            request_id,
            protocol,
            model,
            provider_id,
            started: Instant::now(),
            state: SessionState::Handshaking,
            client_to_upstream_frames: 0,
            upstream_to_client_frames: 0,
            client_to_upstream_bytes: 0,
            upstream_to_client_bytes: 0,
            sent_side_effect: false,
            close_reason: "closed",
        }
    }

    fn note_client_frame(&mut self, bytes: usize) -> u64 {
        self.client_to_upstream_frames += 1;
        self.client_to_upstream_bytes = self.client_to_upstream_bytes.saturating_add(bytes as u64);
        self.sent_side_effect = true;
        self.client_to_upstream_frames + self.upstream_to_client_frames
    }

    fn note_upstream_frame(&mut self, bytes: usize) -> u64 {
        self.upstream_to_client_frames += 1;
        self.upstream_to_client_bytes = self.upstream_to_client_bytes.saturating_add(bytes as u64);
        self.client_to_upstream_frames + self.upstream_to_client_frames
    }

    fn finish(&mut self, reason: &'static str) {
        self.state = SessionState::Closed;
        self.close_reason = reason;
    }
}

fn select_realtime_candidate(
    candidates: &[(i64, String)],
    requested: Option<i64>,
) -> Result<&(i64, String), (StatusCode, &'static str)> {
    let first = candidates.first().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "no enabled realtime provider",
    ))?;
    match requested {
        None => Ok(first),
        Some(id) => candidates
            .iter()
            .find(|candidate| candidate.0 == id)
            .ok_or((StatusCode::FORBIDDEN, "provider not allowed")),
    }
}

pub async fn realtime_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RealtimeQuery>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    reads: Option<axum::Extension<ReadProgress>>,
    ws: WebSocketUpgrade,
) -> Response {
    let peer = crate::client_ip::client_ip(&headers, peer.ip(), state.trusted_proxy);
    let token = match extract_credential(&headers, ProtocolCredential::OpenAI, None) {
        Ok(token) => token,
        Err(status) => return error(status, "invalid or missing API credentials"),
    };
    let client = match state.store.authenticate_client(&token).await {
        Ok(Some(client)) => client,
        _ => return error(StatusCode::UNAUTHORIZED, "invalid API key"),
    };
    let policy = match state.store.client_policy(client.id).await {
        Ok(policy) => policy,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "client policy unavailable",
            );
        }
    };
    // Answered like an unknown key: the response must not say the key exists.
    if !crate::Store::ip_allowed(&policy, peer) {
        return error(StatusCode::UNAUTHORIZED, "invalid API key");
    }
    let model = query
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .unwrap_or_else(|| "realtime".to_string());
    let snapshot = state.snapshots.get();
    if !model_allowed(&client, &snapshot.routes, &model) {
        return error(StatusCode::FORBIDDEN, "model is not allowed by this key");
    }
    let route = match route_for_model(&snapshot.routes, &model) {
        Some(route) => route,
        None => return error(StatusCode::NOT_FOUND, "no route for model"),
    };
    let (provider_id, upstream_model) =
        match select_realtime_candidate(&route.candidates, query.provider_id) {
            Ok(candidate) => candidate,
            Err((status, message)) => return error(status, message),
        };
    let Some(provider) = snapshot
        .providers
        .iter()
        .find(|provider| provider.id == *provider_id && provider.enabled)
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no enabled realtime provider",
        );
    };
    match state.store.provider_allowed(client.id, provider.id).await {
        Ok(true) => {}
        Ok(false) => return error(StatusCode::FORBIDDEN, "provider not allowed"),
        Err(_) => {
            eprintln!("realtime provider policy unavailable");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider policy unavailable",
            );
        }
    }
    if !provider.protocol.is_openai() && provider.protocol != ProviderProtocol::Gemini {
        return error(
            StatusCode::BAD_REQUEST,
            "provider protocol does not support realtime forwarding",
        );
    }
    let candidate = if upstream_model.is_empty() {
        &model
    } else {
        upstream_model
    };
    let (upstream_model, headers) =
        match prepare_realtime_rewrite(candidate, &provider.rewrite, &route.rewrite) {
            Ok(plan) => plan,
            Err(message) => return error(StatusCode::UNPROCESSABLE_ENTITY, message),
        };
    let upstream_path = query
        .upstream_path
        .unwrap_or_else(|| "/v1/realtime".to_string());
    let upstream_url = match realtime_url(&provider.endpoint, &upstream_path, &upstream_model) {
        Ok(url) => url,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let key = match state.store.upstream_key(provider.id, &state.keys).await {
        Ok(key) => key,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider has no enabled key",
            );
        }
    };
    let egress = match state
        .proxies
        .pick_candidate(
            &state.store,
            &state.keys,
            provider.proxy_pool_id,
            snapshot.proxy_pool_enabled,
        )
        .await
        .and_then(|candidate| egress::Egress::prepare(candidate, &upstream_url))
    {
        Ok(egress) => egress,
        Err(()) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "realtime proxy unavailable",
            );
        }
    };
    let plan = RealtimeHandshakePlan {
        upstream_url,
        headers,
        key,
        egress,
    };
    let request_id = match state
        .store
        .begin_request(client.id, ProviderProtocol::OpenAI, &model)
        .await
    {
        Ok(id) => id,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "observability unavailable",
            );
        }
    };
    let mut guard = crate::lifecycle::RequestGuard::pending(
        state.store.clone(),
        request_id.clone(),
        state.events.clone(),
    );
    state.announce_request();
    let _ = state
        .store
        .set_request_client_ip(&request_id, &peer.to_string())
        .await;
    let _ = state
        .store
        .set_request_route(&request_id, &route.slug)
        .await;
    if let Err(message) = guard.reserve(client.id, 1, 1).await {
        if crate::quota::is_quota_denial(&message) {
            guard.reject("quota_denied").await;
            return error(StatusCode::TOO_MANY_REQUESTS, message);
        }
        eprintln!("realtime quota reservation failed for {request_id}: {message}");
        guard.reject("failed").await;
        return error(StatusCode::INTERNAL_SERVER_ERROR, "quota unavailable");
    }
    let session_id = uuid::Uuid::new_v4().to_string();
    if state
        .store
        .begin_realtime_session(
            &session_id,
            &request_id,
            "websocket",
            "generic",
            &model,
            provider.id,
        )
        .await
        .is_err()
    {
        // The reservation was taken; the request ends like any failure after
        // admission (`failed`), with the stored status the console and the
        // replica backfill know.
        let _ = guard.complete("failed", 0, 0, Some(0)).await;
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "realtime observability unavailable",
        );
    }
    let summary = SessionSummary::new(session_id, request_id, "generic".into(), model, provider.id);
    let summary = Arc::new(Mutex::new(summary));
    let activity = state.maintenance().track();
    let handshake_timeout =
        std::time::Duration::from_secs(snapshot.connect_timeout_seconds.clamp(1, 120));
    let limits = RealtimeLimits {
        probe_after: Duration::from_secs(snapshot.realtime_idle_probe_seconds),
        grace: Duration::from_secs(snapshot.realtime_pong_grace_seconds),
        write: Duration::from_secs(snapshot.realtime_write_timeout_seconds),
    };
    ws.max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| {
            run_session(
                state,
                (socket, reads.unwrap_or_default().0),
                plan,
                summary,
                guard,
                activity,
                handshake_timeout,
                limits,
            )
        })
        .into_response()
}

fn prepare_realtime_rewrite(
    candidate: &str,
    provider: &RewriteConfig,
    route: &RewriteConfig,
) -> Result<(String, HeaderMap), &'static str> {
    let rules = rewrite::merge(provider, route);
    if !rules.prompt_replace.is_empty() {
        return Err("realtime does not support prompt rewrites");
    }
    if !rules.param_defaults.is_empty()
        || rules.param_replace.iter().any(|rule| rule.field != "model")
    {
        return Err("realtime does not support body parameter rules");
    }

    const INVALID: &str = "invalid or reserved realtime header";
    let mut headers = HeaderMap::new();
    for rule in &rules.headers {
        let name = http::HeaderName::from_bytes(rule.name.as_bytes()).map_err(|_| INVALID)?;
        let lower = name.as_str();
        if rewrite::is_sensitive_header(lower)
            || matches!(lower, "upgrade" | "te" | "trailer" | "expect")
            || lower.starts_with("sec-websocket-")
            || lower.starts_with("proxy-")
            || rule.value == rewrite::REDACTED_HEADER_VALUE
        {
            return Err(INVALID);
        }
        let mut value = http::HeaderValue::from_str(&rule.value).map_err(|_| INVALID)?;
        value.set_sensitive(true);
        headers.try_insert(name, value).map_err(|_| INVALID)?;
    }
    let mut model = rewrite::effective_model_for(candidate, &rules);
    if model.is_empty() {
        model = candidate.to_owned();
    }
    Ok((model, headers))
}

fn realtime_url(endpoint: &str, path: &str, model: &str) -> Result<String, String> {
    let endpoint = endpoint.trim_end_matches('/');
    let path = path.trim();
    if !matches!(
        path,
        "/v1/realtime" | "/api-ws/v1/inference" | "/api-ws/v1/realtime"
    ) {
        return Err("unsupported realtime upstream path".into());
    }
    if !path.starts_with('/') || path.contains("..") || path.contains('\n') || path.contains('\r') {
        return Err("invalid realtime upstream path".into());
    }
    let mut url = url::Url::parse(endpoint).map_err(|_| "invalid provider endpoint".to_string())?;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return Err("provider endpoint must use HTTP(S) or WS(S)".into());
    }
    let current_scheme = url.scheme().to_owned();
    let scheme = if current_scheme == "https" {
        "wss"
    } else if current_scheme == "http" {
        "ws"
    } else {
        current_scheme.as_str()
    };
    url.set_scheme(scheme)
        .map_err(|_| "invalid realtime endpoint scheme".to_string())?;
    let base_path = url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .or_else(|| url.path().trim_end_matches('/').strip_suffix("/v1beta"))
        .unwrap_or_else(|| url.path().trim_end_matches('/'));
    url.set_path(&format!("{base_path}{path}"));
    url.set_query(None);
    url.query_pairs_mut().append_pair("model", model);
    Ok(url.to_string())
}

struct RealtimeHandshakePlan {
    upstream_url: String,
    headers: HeaderMap,
    key: String,
    egress: egress::Egress,
}

// The inbound permit and both sockets travel with the plan; the remaining
// clocks and settlement handles are session state, not transport.
#[allow(clippy::too_many_arguments)]
async fn run_session(
    state: AppState,
    client: (axum::extract::ws::WebSocket, ReadProgress),
    plan: RealtimeHandshakePlan,
    summary: Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
    _activity: crate::maintenance::Activity,
    handshake_timeout: std::time::Duration,
    limits: RealtimeLimits,
) {
    // The I/O future owns both sockets, including the inbound permit. Drop
    // it on every exit (even handshake failure) before waiting on settlement.
    let reason = drive_session(
        &state.store,
        client,
        plan,
        &summary,
        handshake_timeout,
        limits,
    )
    .await;
    finish_session(&state.store, &summary, guard, reason).await;
}

async fn drive_session(
    store: &crate::Store,
    (client_socket, client_reads): (axum::extract::ws::WebSocket, ReadProgress),
    plan: RealtimeHandshakePlan,
    summary: &Mutex<SessionSummary>,
    handshake_timeout: Duration,
    limits: RealtimeLimits,
) -> &'static str {
    let RealtimeHandshakePlan {
        upstream_url,
        headers,
        key,
        egress,
    } = plan;
    let Ok(mut request) = upstream_url.as_str().into_client_request() else {
        return "invalid_upstream_url";
    };
    let Ok(value) = format!("Bearer {key}").parse() else {
        return "invalid_upstream_key";
    };
    request.headers_mut().extend(headers);
    request.headers_mut().insert("authorization", value);
    let (mut client_sink, mut client_stream) = client_socket.split();
    let upstream_reads = ReadProgress::default();
    // Dial, proxy negotiation, TLS and the WebSocket upgrade share the
    // handshake deadline; the monitored transport keeps the upstream clock
    // informed about bytes that arrive while a frame is still decoding.
    let handshake = egress.connect_upstream(store, request, upstream_reads.clone());
    tokio::pin!(handshake);
    let deadline = tokio::time::sleep(handshake_timeout);
    tokio::pin!(deadline);
    let mut queued = VecDeque::new();
    let mut queued_bytes = 0usize;
    let upstream = loop {
        tokio::select! {
            result = &mut handshake => {
                match result {
                    Ok(socket) => break socket,
                    Err(_) => return "upstream_handshake_failed",
                }
            }
            _ = &mut deadline => {
                egress.record_connect_timeout(store).await;
                return "upstream_handshake_timeout";
            }
            message = client_stream.next() => {
                let Some(Ok(message)) = message else {
                    return "client_disconnected_during_handshake";
                };
                if matches!(message, axum::extract::ws::Message::Close(_)) {
                    return "client_disconnected_during_handshake";
                }
                let message_bytes = match &message {
                    axum::extract::ws::Message::Text(text) => text.len(),
                    axum::extract::ws::Message::Binary(bytes)
                    | axum::extract::ws::Message::Ping(bytes)
                    | axum::extract::ws::Message::Pong(bytes) => bytes.len(),
                    axum::extract::ws::Message::Close(_) => 0,
                };
                queued_bytes = queued_bytes.saturating_add(message_bytes);
                if queued_bytes > MAX_FRAME_BYTES {
                    return "client_handshake_buffer_limit";
                }
                if queued.len() >= MAX_HANDSHAKE_FRAMES {
                    return "client_handshake_frame_limit";
                }
                queued.push_back(message);
            }
        }
    };
    let session_id = {
        let mut summary = summary.lock().await;
        summary.state = SessionState::Open;
        summary.session_id.clone()
    };
    match timeout(STORE_TIMEOUT, store.open_realtime_session(&session_id)).await {
        Err(_) => eprintln!("realtime_session_open_timeout"),
        Ok(Err(_)) => eprintln!("realtime_session_open_failed"),
        Ok(Ok(())) => (),
    }
    let forwarding = Forwarding::new(store, summary, limits);
    let mut client_stream = futures_util::stream::iter(queued.into_iter().map(Ok))
        .chain(client_reads.observe(client_stream, &forwarding.client));
    let (mut upstream_sink, upstream_stream) = upstream.split();
    let mut upstream_stream = upstream_reads.observe(upstream_stream, &forwarding.upstream);
    forward_session(
        &forwarding,
        &mut client_stream,
        &mut upstream_sink,
        &mut upstream_stream,
        &mut client_sink,
    )
    .await
    .reason()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardEnd {
    ClientClosed,
    UpstreamClosed,
    ClientHeartbeatTimeout,
    UpstreamHeartbeatTimeout,
    ClientWriteTimeout,
    UpstreamWriteTimeout,
    ClientReadError,
    UpstreamWriteError,
    ClientEof,
    UpstreamReadError,
    ClientWriteError,
    UpstreamEof,
}

impl ForwardEnd {
    fn reason(self) -> &'static str {
        match self {
            Self::ClientClosed | Self::UpstreamClosed => "closed",
            Self::ClientHeartbeatTimeout => "client_heartbeat_timeout",
            Self::UpstreamHeartbeatTimeout => "upstream_heartbeat_timeout",
            Self::ClientWriteTimeout => "client_write_timeout",
            Self::UpstreamWriteTimeout => "upstream_write_timeout",
            Self::ClientReadError => "client_read_error",
            Self::UpstreamWriteError => "upstream_write_error",
            Self::ClientEof => "client_eof",
            Self::UpstreamReadError => "upstream_read_error",
            Self::ClientWriteError => "client_write_error",
            Self::UpstreamEof => "upstream_eof",
        }
    }
}

use axum::extract::ws::Message as ClientMessage;

fn from_client(message: ClientMessage) -> Message {
    match message {
        ClientMessage::Text(text) => Message::Text(text.to_string().into()),
        ClientMessage::Binary(bytes) => Message::Binary(bytes),
        ClientMessage::Ping(bytes) => Message::Ping(bytes),
        ClientMessage::Pong(bytes) => Message::Pong(bytes),
        ClientMessage::Close(_) => Message::Close(None),
    }
}

fn to_client(message: Message) -> ClientMessage {
    match message {
        Message::Text(text) => ClientMessage::Text(text.to_string().into()),
        Message::Binary(bytes) => ClientMessage::Binary(bytes),
        Message::Ping(bytes) => ClientMessage::Ping(bytes),
        Message::Pong(bytes) => ClientMessage::Pong(bytes),
        Message::Close(frame) => {
            ClientMessage::Close(frame.map(|frame| axum::extract::ws::CloseFrame {
                code: frame.code.into(),
                reason: Default::default(),
            }))
        }
        Message::Frame(_) => unreachable!("raw frames are filtered before forwarding"),
    }
}

enum Direction {
    ToUpstream,
    ToClient,
}

struct Forwarding<'a> {
    store: &'a crate::Store,
    summary: &'a Mutex<SessionSummary>,
    client: Heartbeat,
    upstream: Heartbeat,
    limits: RealtimeLimits,
}

impl<'a> Forwarding<'a> {
    fn new(
        store: &'a crate::Store,
        summary: &'a Mutex<SessionSummary>,
        limits: RealtimeLimits,
    ) -> Self {
        Self {
            store,
            summary,
            client: Heartbeat::new(limits),
            upstream: Heartbeat::new(limits),
            limits,
        }
    }

    // Each direction has exclusive access to its destination sink, including probes.
    async fn relay<E>(
        &self,
        direction: Direction,
        mut stream: impl futures_util::Stream<Item = Result<Message, E>> + Unpin,
        mut sink: impl futures_util::Sink<Message> + Unpin,
        writing: &mut bool,
    ) -> ForwardEnd {
        use ForwardEnd::*;
        let (source, target, closed, eof, read_error, write_error, write_timeout) = match direction
        {
            Direction::ToUpstream => (
                &self.client,
                &self.upstream,
                ClientClosed,
                ClientEof,
                ClientReadError,
                UpstreamWriteError,
                UpstreamWriteTimeout,
            ),
            Direction::ToClient => (
                &self.upstream,
                &self.client,
                UpstreamClosed,
                UpstreamEof,
                UpstreamReadError,
                ClientWriteError,
                ClientWriteTimeout,
            ),
        };
        loop {
            tokio::task::consume_budget().await;
            // Recheck before reading so sustained one-way traffic cannot starve a probe.
            let (message, probe) = if let Some(payload) = target.begin_probe() {
                (Message::Ping(payload), true)
            } else {
                let frame = tokio::select! {
                    biased;
                    frame = stream.next() => frame,
                    _ = target.probe_due() => continue,
                };
                let message = match frame {
                    None => return eof,
                    Some(Err(_)) => return read_error,
                    Some(Ok(Message::Close(_))) => return closed,
                    Some(Ok(Message::Frame(_))) => continue,
                    Some(Ok(message)) => message,
                };
                let pong = match &message {
                    Message::Pong(payload) => Some(payload.as_ref()),
                    _ => None,
                };
                if source.received(pong) {
                    continue;
                }
                (message, false)
            };
            let bytes = message.len();
            let metadata = (!probe).then(|| frame_metadata(&message));
            source.pause();
            if !probe && let Message::Ping(payload) = &message {
                // Keep the source paused while waiting for space. Register
                // before sending because the reply can arrive during flush.
                target.forwarding_ping(payload).await;
            }
            *writing = true;
            match timeout(self.limits.write, sink.send(message)).await {
                Ok(Ok(())) => *writing = false,
                Ok(Err(_)) => return write_error,
                Err(_) => {
                    // Give an already readable Close on the other leg priority.
                    tokio::task::yield_now().await;
                    return write_timeout;
                }
            }
            if let Some((frame_type, event_type, preview)) = metadata {
                let (sequence, session_id, direction) = {
                    let mut summary = self.summary.lock().await;
                    let (sequence, label) = match direction {
                        Direction::ToUpstream => {
                            (summary.note_client_frame(bytes), "client_to_upstream")
                        }
                        Direction::ToClient => {
                            (summary.note_upstream_frame(bytes), "upstream_to_client")
                        }
                    };
                    (sequence, summary.session_id.clone(), label)
                };
                let record =
                    self.store
                        .record_realtime_event(crate::observability::RealtimeEvent {
                            session_id: &session_id,
                            sequence,
                            direction,
                            frame_type,
                            event_type: event_type.as_deref(),
                            byte_count: bytes as u64,
                            payload_preview: preview.as_deref(),
                        });
                match timeout(STORE_TIMEOUT, record).await {
                    Err(_) => eprintln!("realtime_event_store_timeout"),
                    Ok(Err(_)) => eprintln!("realtime_event_store_failed"),
                    Ok(Ok(())) => (),
                }
            } else {
                target.flushed();
            }
            source.resume();
        }
    }
}

// Only an explicit Close frame ends a forwarding loop successfully.
async fn forward_session<C, U, S: futures_util::Sink<ClientMessage> + Unpin>(
    session: &Forwarding<'_>,
    client_stream: &mut (impl futures_util::Stream<Item = Result<ClientMessage, C>> + Unpin),
    upstream_sink: &mut (impl futures_util::Sink<Message> + Unpin),
    upstream_stream: &mut (impl futures_util::Stream<Item = Result<Message, U>> + Unpin),
    client_sink: &mut S,
) -> ForwardEnd {
    use ForwardEnd::*;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let client_stream = client_stream.map(|item| item.map(from_client));
    let mut client_sink =
        client_sink.with(|message| std::future::ready(Ok::<_, S::Error>(to_client(message))));
    let (mut writing_client, mut writing_upstream) = (false, false);
    let end = tokio::select! {
        biased;
        end = session.relay(Direction::ToUpstream, client_stream, &mut *upstream_sink, &mut writing_upstream) => end,
        end = session.relay(Direction::ToClient, upstream_stream, &mut client_sink, &mut writing_client) => end,
        _ = session.client.expired() => ClientHeartbeatTimeout,
        _ = session.upstream.expired() => UpstreamHeartbeatTimeout,
    };

    // Never resume a cancelled send. Flush the library's automatic Close reply
    // and only send a new Close on the opposite, writable leg.
    let close = |code| {
        Message::Close(Some(CloseFrame {
            code,
            reason: Default::default(),
        }))
    };
    let close_client = async {
        if !writing_client {
            let _ = match end {
                ClientClosed => client_sink.flush().await,
                UpstreamClosed => client_sink.send(close(CloseCode::Normal)).await,
                UpstreamHeartbeatTimeout | UpstreamWriteTimeout => {
                    client_sink.send(close(CloseCode::Error)).await
                }
                _ => return,
            };
        }
    };
    let close_upstream = async {
        if !writing_upstream {
            let _ = match end {
                UpstreamClosed => upstream_sink.flush().await,
                ClientClosed => upstream_sink.send(close(CloseCode::Normal)).await,
                ClientHeartbeatTimeout | ClientWriteTimeout => {
                    upstream_sink.send(close(CloseCode::Error)).await
                }
                _ => return,
            };
        }
    };
    let _ = timeout(CLOSE_GRACE, async {
        tokio::join!(close_client, close_upstream);
    })
    .await;
    end
}

async fn finish_session(
    store: &crate::Store,
    summary: &Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
    reason: &'static str,
) {
    let summary = {
        let mut summary = summary.lock().await;
        summary.finish(reason);
        summary.clone()
    };
    let status = if reason == "closed" {
        "success"
    } else {
        "failed"
    };
    eprintln!(
        "realtime session {} protocol={} model={} provider={} status={} reason={} duration_ms={} c2u_frames={} u2c_frames={} c2u_bytes={} u2c_bytes={} side_effect={}",
        summary.request_id,
        summary.protocol,
        summary.model,
        summary.provider_id,
        status,
        summary.close_reason,
        summary.started.elapsed().as_millis(),
        summary.client_to_upstream_frames,
        summary.upstream_to_client_frames,
        summary.client_to_upstream_bytes,
        summary.upstream_to_client_bytes,
        summary.sent_side_effect,
    );
    if store
        .finish_realtime_session(
            &summary.session_id,
            status,
            summary.close_reason,
            crate::observability::RealtimeCounters {
                client_to_upstream_frames: summary.client_to_upstream_frames,
                upstream_to_client_frames: summary.upstream_to_client_frames,
                client_to_upstream_bytes: summary.client_to_upstream_bytes,
                upstream_to_client_bytes: summary.upstream_to_client_bytes,
            },
        )
        .await
        .is_err()
    {
        eprintln!("realtime_session_finish_failed");
    }
    if guard.complete(status, 0, 0, Some(0)).await.is_err() {
        eprintln!("realtime_request_finish_failed");
    }
}

fn frame_metadata(message: &Message) -> (&'static str, Option<String>, Option<String>) {
    match message {
        Message::Text(text) => {
            let value = text.to_string();
            let event_type = serde_json::from_str::<Value>(&value)
                .ok()
                .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned));
            let preview = value.chars().take(512).collect();
            ("text", event_type, Some(preview))
        }
        Message::Binary(_) => ("binary", None, None),
        Message::Ping(_) => ("ping", None, None),
        Message::Pong(_) => ("pong", None, None),
        Message::Close(_) => ("close", None, None),
        Message::Frame(_) => ("frame", None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{sink, stream};
    use tokio_tungstenite::connect_async;

    const LIMITS: RealtimeLimits = RealtimeLimits {
        probe_after: Duration::from_secs(60),
        grace: Duration::from_secs(30),
        write: Duration::from_secs(120),
    };

    #[test]
    fn empty_realtime_route_is_unavailable_even_with_a_provider_id() {
        for requested in [None, Some(1)] {
            let (status, _) = select_realtime_candidate(&[], requested).unwrap_err();
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    async fn session(
        store: &crate::Store,
        id: &str,
    ) -> (Arc<Mutex<SessionSummary>>, crate::lifecycle::RequestGuard) {
        // Nullable foreign keys keep this fixture independent of provider and quota setup.
        sqlx::query(
            "INSERT INTO requests (id, protocol, model, status, created_at)
             VALUES (?, 'openai', 'audio', 'pending', CURRENT_TIMESTAMP)",
        )
        .bind(id)
        .execute(&store.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO realtime_sessions
             (id, request_id, transport, protocol, model, status, started_at)
             VALUES (?, ?, 'websocket', 'generic', 'audio', 'connecting', CURRENT_TIMESTAMP)",
        )
        .bind(id)
        .bind(id)
        .execute(&store.pool)
        .await
        .unwrap();
        let summary =
            SessionSummary::new(id.into(), id.into(), "generic".into(), "audio".into(), 1);
        let guard =
            crate::lifecycle::RequestGuard::pending(store.clone(), id.into(), Default::default());
        (Arc::new(Mutex::new(summary)), guard)
    }

    async fn assert_finished(store: &crate::Store, id: &str, status: &str, reason: &str) {
        let actual: (String, String, String) = sqlx::query_as(
            "SELECT r.status, s.status, s.close_reason FROM realtime_sessions s
             JOIN requests r ON s.request_id = r.id WHERE s.id = ? AND s.ended_at IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            actual,
            (status.into(), status.into(), reason.into()),
            "{id}"
        );
    }

    fn incoming<T>() -> (
        tokio::sync::mpsc::Sender<Result<T, ()>>,
        impl futures_util::Stream<Item = Result<T, ()>> + Unpin,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        (tx, stream::poll_fn(move |cx| rx.poll_recv(cx)))
    }

    fn outgoing<T>() -> (
        impl futures_util::Sink<T> + Unpin,
        tokio::sync::mpsc::Receiver<T>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let sink = sink::unfold(tx, |tx, frame| {
            std::future::ready(tx.try_send(frame).map(|_| tx).map_err(|_| ()))
        });
        (sink, rx)
    }

    #[tokio::test]
    async fn idle_sessions_probe_each_peer_without_recording_control_traffic() {
        use tokio::time::{advance, pause, resume};
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&dir.path().join("idle.db"))
            .await
            .unwrap();
        for reason in [
            "client_heartbeat_timeout",
            "upstream_heartbeat_timeout",
            "closed",
        ] {
            let (summary, guard) = session(&store, reason).await;
            let (client_tx, mut client) = incoming();
            let (upstream_tx, mut upstream) = incoming();
            let (mut client_sink, mut client_rx) = outgoing();
            let (mut upstream_sink, mut upstream_rx) = outgoing();
            pause();
            let forwarding = Forwarding::new(&store, &summary, LIMITS);
            let forward = forward_session(
                &forwarding,
                &mut client,
                &mut upstream_sink,
                &mut upstream,
                &mut client_sink,
            );
            tokio::pin!(forward);
            assert!(futures_util::poll!(&mut forward).is_pending());
            for cycle in 0..12 {
                advance(LIMITS.probe_after + Duration::from_millis(1)).await;
                assert!(futures_util::poll!(&mut forward).is_pending());
                let ClientMessage::Ping(client_probe) = client_rx.try_recv().unwrap() else {
                    panic!("expected a client probe")
                };
                let Message::Ping(upstream_probe) = upstream_rx.try_recv().unwrap() else {
                    panic!("expected an upstream probe")
                };
                if cycle < 11 || reason == "upstream_heartbeat_timeout" {
                    client_tx
                        .try_send(Ok(ClientMessage::Pong(client_probe)))
                        .unwrap();
                }
                if cycle < 11 || reason == "client_heartbeat_timeout" {
                    upstream_tx
                        .try_send(Ok(Message::Pong(upstream_probe)))
                        .unwrap();
                }
                assert!(futures_util::poll!(&mut forward).is_pending());
            }
            advance(LIMITS.grace + Duration::from_millis(1)).await;
            if reason == "closed" {
                client_tx.try_send(Ok(ClientMessage::Close(None))).unwrap();
            }
            resume();
            let end = timeout(Duration::from_secs(5), forward).await.unwrap();
            finish_session(&store, &summary, guard, end.reason()).await;
            let status = if reason == "closed" {
                "success"
            } else {
                "failed"
            };
            assert_finished(&store, reason, status, reason).await;
            let close_code = if reason == "upstream_heartbeat_timeout" {
                let ClientMessage::Close(Some(frame)) = client_rx.try_recv().unwrap() else {
                    panic!("expected client close")
                };
                frame.code
            } else {
                let Message::Close(Some(frame)) = upstream_rx.try_recv().unwrap() else {
                    panic!("expected upstream close")
                };
                u16::from(frame.code)
            };
            assert_eq!(close_code, if reason == "closed" { 1000 } else { 1011 });
            let events: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM realtime_events WHERE session_id = ?")
                    .bind(reason)
                    .fetch_one(&store.pool)
                    .await
                    .unwrap();
            assert_eq!(events, 0);
            let summary = summary.lock().await;
            assert!(!summary.sent_side_effect);
            assert_eq!(
                summary.client_to_upstream_frames + summary.upstream_to_client_frames,
                0
            );
            assert_eq!(
                summary.client_to_upstream_bytes + summary.upstream_to_client_bytes,
                0
            );
        }
    }

    #[tokio::test]
    async fn blocked_frame_or_probe_times_out_once_on_the_destination() {
        use std::cell::Cell;
        use tokio::time::{advance, pause, resume};

        fn writer<T>(blocked: bool, writes: &Cell<usize>) -> impl futures_util::Sink<T> + Unpin {
            sink::unfold((), move |(), _| {
                writes.set(writes.get() + 1);
                if blocked {
                    futures_util::future::Either::Left(std::future::pending())
                } else {
                    futures_util::future::Either::Right(std::future::ready(Ok::<_, ()>(())))
                }
            })
        }

        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&dir.path().join("blocked.db"))
            .await
            .unwrap();
        for (index, (to_client, probe)) in
            [(true, false), (false, false), (true, true), (false, true)]
                .into_iter()
                .enumerate()
        {
            let id = format!("blocked-{index}");
            let (summary, guard) = session(&store, &id).await;
            let (client_tx, mut client) = incoming();
            let (upstream_tx, mut upstream) = incoming();
            if !probe {
                if to_client {
                    upstream_tx
                        .try_send(Ok(Message::Binary(Default::default())))
                        .unwrap();
                } else {
                    client_tx
                        .try_send(Ok(ClientMessage::Binary(Default::default())))
                        .unwrap();
                }
            }
            let client_writes = Cell::new(0);
            let upstream_writes = Cell::new(0);
            let mut client_sink = writer(to_client, &client_writes);
            let mut upstream_sink = writer(!to_client, &upstream_writes);
            pause();
            let forwarding = Forwarding::new(&store, &summary, LIMITS);
            let forward = forward_session(
                &forwarding,
                &mut client,
                &mut upstream_sink,
                &mut upstream,
                &mut client_sink,
            );
            tokio::pin!(forward);
            assert!(futures_util::poll!(&mut forward).is_pending());
            if probe {
                advance(LIMITS.probe_after + Duration::from_millis(1)).await;
                assert!(futures_util::poll!(&mut forward).is_pending());
            }
            // The source reader cannot see replies while the destination is stuck.
            advance(LIMITS.probe_after + Duration::from_millis(1)).await;
            assert!(futures_util::poll!(&mut forward).is_pending());
            advance(LIMITS.grace + Duration::from_millis(1)).await;
            assert!(futures_util::poll!(&mut forward).is_pending());
            advance(LIMITS.write - LIMITS.probe_after - LIMITS.grace).await;
            resume();
            let end = timeout(Duration::from_secs(5), forward).await.unwrap();
            finish_session(&store, &summary, guard, end.reason()).await;
            let reason = if to_client {
                "client_write_timeout"
            } else {
                "upstream_write_timeout"
            };
            assert_finished(&store, &id, "failed", reason).await;
            assert_eq!(
                if to_client {
                    client_writes.get()
                } else {
                    upstream_writes.get()
                },
                1
            );
            assert!(!summary.lock().await.sent_side_effect);
        }
    }

    #[tokio::test]
    async fn business_frames_and_peer_control_frames_still_reach_the_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&dir.path().join("frames.db"))
            .await
            .unwrap();
        let (summary, guard) = session(&store, "frames").await;
        let mut client = stream::iter([
            Ok::<_, ()>(ClientMessage::Binary(bytes::Bytes::from_static(b"audio"))),
            Ok(ClientMessage::Pong(Default::default())),
            Ok(ClientMessage::Close(None)),
        ]);
        let mut sent = Vec::new();
        let mut upstream_sink = sink::unfold((), |(), frame| {
            sent.push(frame);
            std::future::ready(Ok::<_, ()>(()))
        });
        let forwarding = Forwarding::new(&store, &summary, LIMITS);
        let end = forward_session(
            &forwarding,
            &mut client,
            &mut upstream_sink,
            &mut stream::pending::<Result<Message, ()>>(),
            &mut sink::drain(),
        )
        .await;
        finish_session(&store, &summary, guard, end.reason()).await;
        assert_finished(&store, "frames", "success", "closed").await;
        assert!(matches!(
            sent.as_slice(),
            [Message::Binary(_), Message::Pong(_), Message::Close(_)]
        ));
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM realtime_events WHERE session_id = ?")
                .bind("frames")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(events, 2);
        let summary = summary.lock().await;
        assert!(summary.sent_side_effect);
        assert_eq!(summary.client_to_upstream_frames, 2);
        assert_eq!(summary.client_to_upstream_bytes, 5);
    }

    #[tokio::test]
    async fn session_finish_failure_still_settles_the_request() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("finish.db"))
            .await
            .unwrap();
        let (summary, guard) = session(&store, "finish").await;
        // Force the session counter conversion to fail before its UPDATE.
        summary.lock().await.client_to_upstream_frames = u64::MAX;
        finish_session(&store, &summary, guard, "client_heartbeat_timeout").await;
        let status: (String, String) = sqlx::query_as(
            "SELECT r.status, s.status FROM realtime_sessions s JOIN requests r ON s.request_id = r.id WHERE s.id = ?",
        ).bind("finish").fetch_one(&store.pool).await.unwrap();
        assert_eq!(status, ("failed".into(), "connecting".into()));
    }

    #[tokio::test]
    async fn forwarding_records_the_first_terminal_event() {
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

        type Input<T> = stream::BoxStream<'static, Result<T, ()>>;
        fn idle<T: Send + 'static>() -> Input<T> {
            stream::pending().boxed()
        }
        fn frame<T: Send + 'static>(item: Result<T, ()>) -> Input<T> {
            stream::iter([item]).boxed()
        }

        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("forward.db"))
            .await
            .unwrap();
        let client_close = ClientMessage::Close(Some(axum::extract::ws::CloseFrame {
            code: 1000,
            reason: Default::default(),
        }));
        let upstream_close = Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: Default::default(),
        }));

        // The other stream stays pending. Any data frame hits a failing sink.
        let client_data = ClientMessage::Text("data".into());
        let upstream_data = Message::Text("data".into());
        let cases = [
            (frame(Err(())), idle(), "failed", "client_read_error"),
            (idle(), frame(Err(())), "failed", "upstream_read_error"),
            (
                frame(Ok(client_data)),
                idle(),
                "failed",
                "upstream_write_error",
            ),
            (
                idle(),
                frame(Ok(upstream_data)),
                "failed",
                "client_write_error",
            ),
            (stream::empty().boxed(), idle(), "failed", "client_eof"),
            (idle(), stream::empty().boxed(), "failed", "upstream_eof"),
            (frame(Ok(client_close)), idle(), "success", "closed"),
            (idle(), frame(Ok(upstream_close)), "success", "closed"),
        ];
        for (index, (mut client, mut upstream, status, reason)) in cases.into_iter().enumerate() {
            let id = format!("session-{index}");
            let (summary, guard) = session(&store, &id).await;
            let forwarding = Forwarding::new(&store, &summary, LIMITS);
            let end = forward_session(
                &forwarding,
                &mut client,
                &mut sink::unfold((), |(), _| std::future::ready(Err(()))),
                &mut upstream,
                &mut sink::unfold((), |(), _| std::future::ready(Err(()))),
            )
            .await;
            finish_session(&store, &summary, guard, end.reason()).await;
            assert_finished(&store, &id, status, reason).await;
        }
    }

    #[tokio::test]
    async fn sockets_close_before_settlement_even_when_the_database_is_stalled() {
        use tokio::io::AsyncReadExt;

        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("settlement.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store.clone()).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, mut upgrades) = tokio::sync::mpsc::channel(2);
        let router = axum::Router::new().route(
            "/socket",
            axum::routing::get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |socket| async move {
                    tx.send(socket).await.unwrap();
                })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let wait = Duration::from_secs(5);
        for (path, reason) in [
            ("reject", "upstream_handshake_failed"), // unregistered route
            ("socket", "client_heartbeat_timeout"),
        ] {
            let (summary, guard) = session(&store, path).await;
            let (mut client, _) = connect_async(format!("ws://{address}/socket"))
                .await
                .unwrap();
            let socket = timeout(wait, upgrades.recv()).await.unwrap().unwrap();

            // Hold the whole pool so both open and finish must wait, without
            // relying on SQLite's lock retry timing.
            let pool = store.pool.raw();
            let mut held = Vec::new();
            for _ in 0..pool.options().get_max_connections() {
                held.push(pool.acquire().await.unwrap());
            }
            let task = tokio::spawn(run_session(
                state.clone(),
                (socket, ReadProgress::default()),
                RealtimeHandshakePlan {
                    upstream_url: format!("ws://{address}/{path}"),
                    headers: HeaderMap::new(),
                    key: String::new(),
                    egress: egress::Egress::Direct,
                },
                summary.clone(),
                guard,
                state.maintenance().track(),
                wait,
                LIMITS,
            ));
            if path == "socket" {
                let _silent_upstream = timeout(wait, upgrades.recv()).await.unwrap().unwrap();
                timeout(wait, async {
                    while summary.lock().await.state == SessionState::Handshaking {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                tokio::time::pause();
                let budget = STORE_TIMEOUT + LIMITS.probe_after + LIMITS.grace + CLOSE_GRACE;
                timeout(budget + wait, async {
                    while summary.lock().await.state != SessionState::Closed {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                })
                .await
                .unwrap();
                tokio::time::resume();
            }
            // Read the transport directly to avoid automatically answering Ping.
            timeout(wait, client.get_mut().read_to_end(&mut Vec::new()))
                .await
                .unwrap()
                .unwrap();
            assert!(!task.is_finished());
            assert_eq!(summary.lock().await.close_reason, reason);
            drop(held);
            timeout(wait, task).await.unwrap().unwrap();
            // A late open must not resurrect the session.
            store.open_realtime_session(path).await.unwrap();
            assert_finished(&store, path, "failed", reason).await;
        }
        server.abort();
    }

    #[test]
    fn realtime_model_changes_only_for_nonempty_matches() {
        let mut provider = RewriteConfig::default();
        provider.param_replace.push(rewrite::ParamReplaceRule {
            field: "model".into(),
            pattern: "^audio$".into(),
            replacement: "voice".into(),
        });
        let route = RewriteConfig::default();
        assert_eq!(
            prepare_realtime_rewrite("audio", &provider, &route)
                .unwrap()
                .0,
            "voice"
        );
        provider.param_replace[0].replacement.clear();
        assert_eq!(
            prepare_realtime_rewrite("audio", &provider, &route)
                .unwrap()
                .0,
            "audio"
        );
    }

    #[test]
    fn handshake_control_and_body_rules_are_rejected() {
        let provider = RewriteConfig::default();
        let mut route = RewriteConfig::default();
        for name in [
            "Host",
            "UPGRADE",
            "cOnNection",
            "Content-Length",
            "Transfer-Encoding",
            "Sec-WebSocket-Extensions",
            "Proxy-Connection",
            "TE",
            "Trailer",
            "bad name",
            http::header::AUTHORIZATION.as_str(),
            http::header::PROXY_AUTHORIZATION.as_str(),
        ] {
            route.headers = vec![rewrite::HeaderRule {
                name: name.into(),
                value: String::new(),
            }];
            assert!(prepare_realtime_rewrite("audio", &provider, &route).is_err());
        }
        route.headers.clear();
        route.prompt_replace.push(Default::default());
        assert!(prepare_realtime_rewrite("audio", &provider, &route).is_err());
        route.prompt_replace.clear();
        route.param_defaults.push(rewrite::ParamDefaultRule {
            field: "model".into(),
            value: Value::Null,
        });
        assert!(prepare_realtime_rewrite("audio", &provider, &route).is_err());
    }

    #[test]
    fn realtime_url_converts_http_endpoint_to_ws_and_adds_model() {
        let url = realtime_url(
            "https://example.test/v1",
            "/api-ws/v1/inference",
            "qwen-audio",
        )
        .unwrap();
        assert_eq!(
            url,
            "wss://example.test/api-ws/v1/inference?model=qwen-audio"
        );
    }

    #[test]
    fn realtime_url_rejects_path_escape() {
        assert!(realtime_url("https://example.test", "/../secret", "m").is_err());
    }
}
