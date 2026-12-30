use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey, probe,
    rewrite::{ParamReplaceRule, RewriteConfig, effective_model_for},
    server::{AppState, app},
    store::PluginRecord,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

fn replace(pattern: &str, replacement: &str) -> ParamReplaceRule {
    ParamReplaceRule {
        field: "model".into(),
        pattern: pattern.into(),
        replacement: replacement.into(),
    }
}

fn empty_rewrite() -> RewriteConfig {
    RewriteConfig {
        param_replace: vec![replace("^.+$", "")],
        ..Default::default()
    }
}

#[test]
fn effective_model_falls_back_only_after_chain() {
    let mut config = empty_rewrite();
    assert_eq!(effective_model_for("alias-x", &config), "alias-x");
    config.param_replace.push(replace("^$", "next"));
    assert_eq!(effective_model_for("alias-x", &config), "next");
    config.param_replace = vec![
        replace("^other-", "unused"),
        replace("[", "invalid"),
        ParamReplaceRule {
            field: "user".into(),
            ..replace(".+", "unrelated")
        },
        replace("^alias-", ""),
    ];
    assert_eq!(effective_model_for("alias-x", &config), "x");
    config.param_replace = vec![replace("^.+$", " ")];
    assert_eq!(effective_model_for("alias-x", &config), " ");
}

const CANDIDATE: &str = "alias-x";
const GENERATE: &str = "/v1beta/models/route:generateContent";
const STREAM: &str = "/v1beta/models/route:streamGenerateContent";

fn prompt() -> Value {
    json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]})
}

fn answer(text: &str) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP"}]})
}

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    address
}

#[derive(Default)]
struct Upstream {
    hits: Vec<(String, Bytes)>,
    replies: VecDeque<Response>,
}

async fn capture(State(state): State<Arc<Mutex<Upstream>>>, uri: Uri, body: Bytes) -> Response {
    let mut upstream = state.lock().unwrap();
    upstream.hits.push((uri.path().into(), body));
    upstream
        .replies
        .pop_front()
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

#[derive(Clone, Copy)]
enum Target {
    Gemini,
    Chat,
    Plugin,
}

struct Gateway {
    directory: tempfile::TempDir,
    state: AppState,
    address: SocketAddr,
    client: reqwest::Client,
    access: String,
    upstream: Arc<Mutex<Upstream>>,
}

impl Gateway {
    async fn new(targets: &[Target], budget: i64, rewrite: RewriteConfig) -> Self {
        let upstream = Arc::new(Mutex::new(Upstream::default()));
        let address = serve(Router::new().fallback(capture).with_state(upstream.clone())).await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("gateway.db")).await.unwrap();
        let mut candidates = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            let (protocol, endpoint, plugin_id) = match target {
                Target::Gemini => (ProviderProtocol::Gemini, format!("http://{address}/v1beta"), None),
                Target::Chat => (ProviderProtocol::OpenAIChatOnly, format!("http://{address}/v1"), None),
                Target::Plugin => {
                    install_plugin(&store).await;
                    (ProviderProtocol::Gemini, "plugin://native".into(), Some("native".into()))
                }
            };
            let provider = store
                .create_provider(
                    NewProvider {
                        name: format!("candidate-{index}"),
                        protocol,
                        endpoint,
                        models: vec![CANDIDATE.into()],
                        plugin_id,
                        mode: "single".into(),
                        rewrite: rewrite.clone(),
                    },
                    &uuid::Uuid::new_v4().to_string(),
                    &[],
                    &KeyStore::testing(),
                )
                .await
                .unwrap();
            candidates.push((provider.id, CANDIDATE.into()));
        }
        let route = store
            .create_route(NewRoute {
                slug: "route".into(),
                name: "route".into(),
                description: String::new(),
                patterns: vec!["route".into()],
                provider_id: candidates[0].0,
                model: CANDIDATE.into(),
                is_default: true,
                list_members: false,
                candidates,
                rewrite: Default::default(),
            })
            .await
            .unwrap();
        store.set_route_max_attempts(route.id, Some(budget)).await.unwrap();
        let access = store
            .create_client_key(UpsertClientKey {
                name: "gemini".into(),
                models: vec!["*".into()],
                token_limit: 100_000,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap()
            .plaintext;
        let state = AppState::for_testing(store.clone()).await;
        state.plugins.write().await.reload(&store).await.unwrap();
        let address = serve(app(state.clone())).await;
        Self {
            directory,
            state,
            address,
            client: reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap(),
            access,
            upstream,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        let request = self.client.post(format!("http://{}{path}", self.address));
        if path.starts_with("/v1beta/") {
            request.header("x-goog-api-key", &self.access)
        } else {
            request.bearer_auth(&self.access)
        }
    }

    fn reply(&self, response: impl IntoResponse) {
        self.upstream.lock().unwrap().replies.push_back(response.into_response());
    }

    fn hits(&self) -> Vec<(String, Bytes)> {
        self.upstream.lock().unwrap().hits.clone()
    }
}

// A provider.fetch guest with a fixed native response. Offset zero is reserved
// for the result; the host writes its input at offset 1024.
async fn install_plugin(store: &Store) {
    let payload = json!({"body":answer("plugin")}).to_string();
    let wasm = wat::parse_str(format!(
        r#"(module (memory (export "memory") 1)
            (data (i32.const 0) {payload:?})
            (func (export "handle") (param i32 i32) (result i64) i64.const {}))"#,
        payload.len()
    ))
    .unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    store
        .insert_plugin(
            &PluginRecord {
                id: "native".into(),
                name: "Native".into(),
                version: "1.0.0".into(),
                enabled: true,
                status: "enabled".into(),
                manifest: serde_json::from_value(json!({
                    "id":"native","name":"Native","version":"1.0.0",
                    "events":["provider.fetch"],"permissions":["provider"]
                }))
                .unwrap(),
                config: json!({}),
                wasm,
                ui_bundle: json!({}),
                sha256: String::new(),
                installed_at: now.clone(),
                updated_at: now,
            },
            false,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn gemini_empty_rewrite_preserves_candidate_path() {
    let gateway = Gateway::new(&[Target::Gemini], 1, empty_rewrite()).await;
    for (index, path) in [GENERATE, STREAM].into_iter().enumerate() {
        let reply = answer("ok");
        if path == STREAM {
            gateway.reply(([("content-type", "text/event-stream")], format!("data: {reply}\n\n")));
        } else {
            gateway.reply(Json(reply));
        }
        let response = gateway.post(path).json(&prompt()).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.text().await.unwrap().contains("ok"));
        let hits = gateway.hits();
        assert_eq!(hits.len(), index + 1);
        assert_eq!(hits[index].0, path.replace("route", CANDIDATE));
        let body: Value = serde_json::from_slice(&hits[index].1).unwrap();
        assert!(body.get("model").is_none());
    }
    let records = gateway.state.store.requests().await.unwrap();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|row| row.model == CANDIDATE && row.requested_model == "route"));
}

#[tokio::test]
async fn probe_and_multipart_keep_original_model() {
    let gateway = Gateway::new(&[Target::Gemini, Target::Plugin], 1, empty_rewrite()).await;
    gateway.reply(Json(answer("http")));
    let providers = gateway.state.store.providers().await.unwrap();
    assert_eq!(providers.len(), 2);
    for provider in providers {
        let result = probe::probe_route_candidate(
            &gateway.state, &provider, CANDIDATE, &RewriteConfig::default(),
        )
        .await
        .unwrap();
        assert!(result.ok, "{:?}", result.error);
        assert_eq!(result.effective_model, CANDIDATE);
        assert_eq!(result.reply.unwrap(), if provider.plugin_id.is_some() { "plugin" } else { "http" });
    }
    let hits = gateway.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, GENERATE.replace("route", CANDIDATE));

    let gateway = Gateway::new(&[Target::Chat], 1, empty_rewrite()).await;
    gateway.reply(Json(json!({"text":"ok"})));
    let response = gateway
        .post("/v1/audio/transcriptions")
        .multipart(reqwest::multipart::Form::new().text("model", "route").text("language", "en"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let hits = gateway.hits();
    assert_eq!(hits.len(), 1);
    let body = std::str::from_utf8(&hits[0].1).unwrap();
    assert!(body.contains(&format!("name=\"model\"\r\n\r\n{CANDIDATE}\r\n")));
}
