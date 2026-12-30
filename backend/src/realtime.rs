//! Provider realtime session forwarding.
//!
//! The realtime surface deliberately has its own lifecycle. HTTP relay requests
//! can retry before a response starts, while a realtime session becomes an
//! external side effect as soon as the first media or protocol frame is sent.

mod egress;

use axum::{
    extract::{ConnectInfo, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::Instant};
use tokio::sync::Mutex;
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

#[derive(Debug)]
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

pub async fn realtime_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RealtimeQuery>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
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
    let (provider_id, upstream_model) = query
        .provider_id
        .and_then(|id| {
            route
                .candidates
                .iter()
                .find(|candidate| candidate.0 == id)
                .cloned()
        })
        .or_else(|| route.candidates.first().cloned())
        .unwrap_or_default();
    let Some(provider) = snapshot
        .providers
        .iter()
        .find(|provider| provider.id == provider_id && provider.enabled)
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no enabled realtime provider",
        );
    };
    if !provider.protocol.is_openai() && provider.protocol != ProviderProtocol::Gemini {
        return error(
            StatusCode::BAD_REQUEST,
            "provider protocol does not support realtime forwarding",
        );
    }
    let candidate = if upstream_model.is_empty() {
        &model
    } else {
        &upstream_model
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
        guard.reject("quota_denied").await;
        return error(StatusCode::TOO_MANY_REQUESTS, message);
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
    ws.max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| {
            run_session(
                state,
                socket,
                plan,
                summary,
                guard,
                activity,
                handshake_timeout,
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

async fn run_session(
    state: AppState,
    client_socket: axum::extract::ws::WebSocket,
    plan: RealtimeHandshakePlan,
    summary: Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
    _activity: crate::maintenance::Activity,
    handshake_timeout: std::time::Duration,
) {
    let RealtimeHandshakePlan {
        upstream_url,
        headers,
        key,
        egress,
    } = plan;
    let mut request = match upstream_url.as_str().into_client_request() {
        Ok(request) => request,
        Err(_) => {
            finish_session(&state.store, &summary, guard, "invalid_upstream_url").await;
            return;
        }
    };
    let Ok(value) = format!("Bearer {key}").parse() else {
        finish_session(&state.store, &summary, guard, "invalid_upstream_key").await;
        return;
    };
    request.headers_mut().extend(headers);
    request.headers_mut().insert("authorization", value);
    let (mut client_sink, mut client_stream) = client_socket.split();
    let handshake = egress.connect_upstream(&state.store, request);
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
                    Err(_) => {
                        finish_session(&state.store, &summary, guard, "upstream_handshake_failed").await;
                        return;
                    }
                }
            }
            _ = &mut deadline => {
                egress.record_connect_timeout(&state.store).await;
                finish_session(&state.store, &summary, guard, "upstream_handshake_timeout").await;
                return;
            }
            message = client_stream.next() => {
                let Some(message) = message else {
                    finish_session(&state.store, &summary, guard, "client_disconnected_during_handshake").await;
                    return;
                };
                let message = match message {
                    Ok(message) => message,
                    Err(_) => {
                        finish_session(&state.store, &summary, guard, "client_disconnected_during_handshake").await;
                        return;
                    }
                };
                if matches!(message, axum::extract::ws::Message::Close(_)) {
                    finish_session(&state.store, &summary, guard, "client_disconnected_during_handshake").await;
                    return;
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
                    finish_session(&state.store, &summary, guard, "client_handshake_buffer_limit").await;
                    return;
                }
                if queued.len() >= MAX_HANDSHAKE_FRAMES {
                    finish_session(&state.store, &summary, guard, "client_handshake_frame_limit").await;
                    return;
                }
                queued.push_back(message);
            }
        }
    };
    {
        let mut summary = summary.lock().await;
        summary.state = SessionState::Open;
    }
    let session_id = summary.lock().await.session_id.clone();
    let _ = state.store.open_realtime_session(&session_id).await;
    let mut client_stream =
        futures_util::stream::iter(queued.into_iter().map(Ok)).chain(client_stream);
    let (mut upstream_sink, mut upstream_stream) = upstream.split();
    let shared = summary.clone();
    forward_session(
        &state.store,
        &shared,
        guard,
        &mut client_stream,
        &mut upstream_sink,
        &mut upstream_stream,
        &mut client_sink,
    )
    .await;
}

enum ForwardEnd {
    Closed,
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
            Self::Closed => "closed",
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

// Only an explicit Close frame ends a forwarding loop successfully.
async fn forward_session<C, U>(
    store: &crate::Store,
    shared: &Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
    client_stream: &mut (impl futures_util::Stream<Item = Result<ClientMessage, C>> + Unpin),
    upstream_sink: &mut (impl futures_util::Sink<Message> + Unpin),
    upstream_stream: &mut (impl futures_util::Stream<Item = Result<Message, U>> + Unpin),
    client_sink: &mut (impl futures_util::Sink<ClientMessage> + Unpin),
) {
    let client_to_upstream = async {
        while let Some(message) = client_stream.next().await {
            let message = match message {
                Ok(message) => message,
                Err(_) => return ForwardEnd::ClientReadError,
            };
            let converted = match message {
                ClientMessage::Text(text) => Message::Text(text.to_string().into()),
                ClientMessage::Binary(bytes) => Message::Binary(bytes.to_vec().into()),
                ClientMessage::Ping(bytes) => Message::Ping(bytes.to_vec().into()),
                ClientMessage::Pong(bytes) => Message::Pong(bytes.to_vec().into()),
                ClientMessage::Close(_) => return ForwardEnd::Closed,
            };
            let bytes = converted.len();
            let (frame_type, event_type, preview) = frame_metadata(&converted);
            if upstream_sink.send(converted).await.is_err() {
                return ForwardEnd::UpstreamWriteError;
            }
            let (sequence, session_id) = {
                let mut summary = shared.lock().await;
                (summary.note_client_frame(bytes), summary.session_id.clone())
            };
            let _ = store
                .record_realtime_event(crate::observability::RealtimeEvent {
                    session_id: &session_id,
                    sequence,
                    direction: "client_to_upstream",
                    frame_type,
                    event_type: event_type.as_deref(),
                    byte_count: bytes as u64,
                    payload_preview: preview.as_deref(),
                })
                .await;
        }
        ForwardEnd::ClientEof
    };
    let upstream_to_client = async {
        while let Some(message) = upstream_stream.next().await {
            let message = match message {
                Ok(message) => message,
                Err(_) => return ForwardEnd::UpstreamReadError,
            };
            let bytes = message.len();
            let (frame_type, event_type, preview) = frame_metadata(&message);
            let converted = match message {
                Message::Text(text) => ClientMessage::Text(text.to_string().into()),
                Message::Binary(bytes) => ClientMessage::Binary(bytes.to_vec().into()),
                Message::Ping(bytes) => ClientMessage::Ping(bytes.to_vec().into()),
                Message::Pong(bytes) => ClientMessage::Pong(bytes.to_vec().into()),
                Message::Close(_) => return ForwardEnd::Closed,
                Message::Frame(_) => continue,
            };
            if client_sink.send(converted).await.is_err() {
                return ForwardEnd::ClientWriteError;
            }
            let (sequence, session_id) = {
                let mut summary = shared.lock().await;
                (
                    summary.note_upstream_frame(bytes),
                    summary.session_id.clone(),
                )
            };
            let _ = store
                .record_realtime_event(crate::observability::RealtimeEvent {
                    session_id: &session_id,
                    sequence,
                    direction: "upstream_to_client",
                    frame_type,
                    event_type: event_type.as_deref(),
                    byte_count: bytes as u64,
                    payload_preview: preview.as_deref(),
                })
                .await;
        }
        ForwardEnd::UpstreamEof
    };
    let end = tokio::select! {
        end = client_to_upstream => end,
        end = upstream_to_client => end,
    };
    finish_session(store, shared, guard, end.reason()).await;
}

async fn finish_session(
    store: &crate::Store,
    summary: &Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
    reason: &'static str,
) {
    let mut summary = summary.lock().await;
    summary.finish(reason);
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
    let _ = store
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
        .await;
    let _ = guard.complete(status, 0, 0, Some(0)).await;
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
            forward_session(
                &store,
                &summary,
                guard,
                &mut client,
                &mut sink::unfold((), |(), _| std::future::ready(Err(()))),
                &mut upstream,
                &mut sink::unfold((), |(), _| std::future::ready(Err(()))),
            )
            .await;
            assert_finished(&store, &id, status, reason).await;
        }
    }

    #[tokio::test]
    async fn rejected_upstream_handshake_fails_the_session_and_request() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("handshake.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store.clone()).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        // The upstream path is deliberately unregistered and returns HTTP 404.
        let router = axum::Router::new().route(
            "/client",
            axum::routing::get(move |ws: WebSocketUpgrade| async move {
                let (summary, guard) = session(&state.store, "handshake").await;
                let activity = state.maintenance().track();
                ws.on_upgrade(move |socket| {
                    run_session(
                        state,
                        socket,
                        RealtimeHandshakePlan {
                            upstream_url: format!("ws://{address}/reject"),
                            headers: HeaderMap::new(),
                            key: String::new(),
                            egress: egress::Egress::Direct,
                        },
                        summary,
                        guard,
                        activity,
                        std::time::Duration::from_secs(5),
                    )
                })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut client, _) = connect_async(format!("ws://{address}/client"))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), client.next())
            .await
            .expect("client connection did not close");
        server.abort();
        assert_finished(&store, "handshake", "failed", "upstream_handshake_failed").await;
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
