use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use axum::{
    body::{to_bytes, Body},
    extract::{OriginalUri, Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::{
    domain::{
        ConnectionState, ControlOutcome, ControlState, FleetLoadModelRequest,
        FleetUnloadModelsRequest, LoadModelRequest, ModelProfile, ProfileCapability,
        ReasoningEffort, UnloadModelsRequest, WorkloadKind,
    },
    fleet::SharedFleetService,
    hermes_bridge::{HermesPresence, HermesSwitchAck, SharedHermesBridge},
    llama_swap::SharedLlamaSwapSupervisor,
    telemetry::{now_ms, RequestTelemetry, SharedTelemetry},
};

const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
/// A queued request for a client at its `max_concurrent` limit waits up to this
/// long: long enough for a full agent reply, released if the client disconnects.
const CLIENT_QUEUE_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_COMFY_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
const GENERATION_DRAINING: u64 = 1 << 63;
const GENERATION_COUNT_MASK: u64 = !GENERATION_DRAINING;
pub(crate) const ROUTED_MODEL_ID: &str = "agentrelay";
static GENERATION_GATE: GenerationGate = GenerationGate::new();

pub(crate) fn client_proxy_base_url(proxy_endpoint: &str, client: &str) -> String {
    format!(
        "{}/clients/{client}/v1",
        proxy_endpoint.trim_end_matches('/')
    )
}

pub(crate) fn begin_generation_drain() -> Result<GenerationDrain<'static>, u32> {
    GENERATION_GATE.begin_drain()
}

pub(crate) fn track_voice_session() -> Option<ActiveGenerationRequest<'static>> {
    GENERATION_GATE.try_track()
}

#[derive(Clone)]
struct ProxyState {
    app: tauri::AppHandle,
    fleet: SharedFleetService,
    llama_swap: SharedLlamaSwapSupervisor,
    hermes_bridge: SharedHermesBridge,
    client: reqwest::Client,

    telemetry: SharedTelemetry,
}

#[derive(Clone)]
pub(crate) struct ProxyIntegrations {
    pub(crate) app: tauri::AppHandle,
    pub(crate) hermes_bridge: SharedHermesBridge,
}

#[derive(Serialize)]
struct ModelsResponse {
    object: &'static str,
    data: Vec<ProxyModel>,
}

#[derive(Serialize)]
struct ProxyModel {
    id: String,
    object: &'static str,
    created: u8,
    owned_by: String,
    display_name: String,
    runtime: String,
    online: bool,
}

pub async fn serve(
    fleet: SharedFleetService,
    integrations: ProxyIntegrations,
    llama_swap: SharedLlamaSwapSupervisor,

    telemetry: SharedTelemetry,
) -> Result<(), String> {
    let listen_address = fleet.proxy_listen_address().to_owned();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(1_500))
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("failed to create fleet proxy HTTP client: {error}"))?;
    let hermes_bridge_routes = Router::new()
        .route("/agent-relay/hermes/presence", post(hermes_presence))
        .route("/agent-relay/hermes/ack", post(hermes_ack))
        .route("/agent-relay/hermes/status", get(hermes_status))
        .layer(hermes_bridge_cors());
    let app = Router::new()
        .route("/api/v1/status", get(fleet_status))
        .route("/api/v1/ready", get(clients_ready))
        .route("/api/v1/routing/waiting", get(routing_waiting))
        .route("/api/v1/routing/decisions", get(routing_decisions))
        .route("/api/v1/clients/last-requests", get(all_last_requests))
        .route(
            "/api/v1/clients/{client}/last-request",
            get(client_last_request),
        )
        .route(
            "/api/v1/models/{model_id}/capacity",
            get(local_model_capacity),
        )
        .route("/api/v1/manage", post(manage_cli))
        .route("/api/v1/control/load", post(fleet_load_model))
        .route("/api/v1/control/unload", post(fleet_unload_models))
        .route("/api/v1/holds", post(fleet_hold))
        .route("/api/v1/lends", post(fleet_lend))
        .route("/api/v1/lends/{lend_id}/renew", post(fleet_renew_lend))
        .route(
            "/api/v1/lends/{lend_id}",
            axum::routing::delete(fleet_release_lend),
        )
        .route("/api/v1/holds/{hold_id}/renew", post(fleet_renew_hold))
        .route(
            "/api/v1/holds/{hold_id}",
            axum::routing::delete(fleet_release_hold),
        )
        .route("/metrics", get(prometheus_metrics))
        .route(
            "/api/comfy/{host_id}/{model_id}/{*path}",
            any(comfy_proxy_request),
        )
        .route(
            "/api/worker/{host_id}/{model_id}/{*path}",
            any(worker_proxy_request),
        )
        .route(
            "/clients/{client}/voice/v1/{*path}",
            any(client_voice_request),
        )
        .route("/clients/{client}/v1/models", get(client_models))
        .route("/clients/{client}/v1/{*path}", any(client_proxy_request))
        .route("/v1/models", get(models))
        .route("/v1/{*path}", any(proxy_request))
        .merge(hermes_bridge_routes)
        .merge(crate::voice::local_router(
            fleet.clone(),
            llama_swap.clone(),
        ))
        .with_state(ProxyState {
            app: integrations.app,
            fleet,
            llama_swap,
            hermes_bridge: integrations.hermes_bridge,
            client,

            telemetry,
        });
    let listener = tokio::net::TcpListener::bind(&listen_address)
        .await
        .map_err(|error| format!("failed to bind fleet proxy to {listen_address}: {error}"))?;

    axum::serve(listener, app)
        .await
        .map_err(|error| format!("fleet proxy stopped: {error}"))
}

async fn local_model_capacity(
    State(state): State<ProxyState>,
    Path(model_id): Path<String>,
) -> Response {
    let snapshot = state.fleet.snapshot();
    let profile = snapshot
        .hosts
        .iter()
        .find(|h| h.id == snapshot.local_host_id)
        .and_then(|h| h.models.iter().find(|p| p.id == model_id));
    let Some(profile) = profile else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unknown_model",
            "unknown local model",
        );
    };
    if profile.runtime != "llama.cpp" {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "unsupported_runtime",
            "slot inspection requires llama.cpp",
        );
    }
    match state.llama_swap.model_capacity(&model_id).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "capacity_unavailable",
            error,
        ),
    }
}

async fn manage_cli(
    State(state): State<ProxyState>,
    Json(body): Json<crate::cli_control::Request>,
) -> Response {
    match crate::cli_control::execute(state.app, body).await {
        Ok(value) => {
            let status = if value.get("state").and_then(Value::as_str) == Some("conflict") {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            };
            (status, Json(value)).into_response()
        }
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": error})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct DecisionQuery {
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    limit: Option<u32>,
}

/// Recorded Auto outcomes (default: last hour, newest first, at most 500).
/// The route a client is on and the last request it sent through this Relay:
/// which model served it and its prefill and decode speed. No content.
async fn client_last_request(
    State(state): State<ProxyState>,
    Path(client): Path<String>,
) -> Response {
    if !(crate::routing::is_builtin_client(&client)
        || crate::routing::is_valid_client_name(&client))
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_client",
            "client must be a built-in harness or a routing client name",
        );
    }
    Json(last_request_report(&state, &client)).into_response()
}

async fn all_last_requests(State(state): State<ProxyState>) -> Response {
    let mut clients: Vec<String> = state.fleet.last_requests.all().into_keys().collect();
    clients.sort();
    let reports: Vec<Value> = clients
        .iter()
        .map(|client| last_request_report(&state, client))
        .collect();
    Json(serde_json::json!({ "clients": reports })).into_response()
}

fn last_request_report(state: &ProxyState, client: &str) -> Value {
    let last = state.fleet.last_requests.get(client);
    let route = state.fleet.routing_config().ok().map(|routing| {
        let policy = routing.policy(client);
        match policy.mode {
            crate::routing::RouteMode::Auto => serde_json::json!({
                "mode": "auto",
                "models": policy
                    .models
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| m.model)
                    .collect::<Vec<_>>(),
            }),
            crate::routing::RouteMode::Pinned => serde_json::json!({
                "mode": "pinned",
                "model": state.fleet.route_choices().get(client).cloned(),
            }),
        }
    });
    let age_seconds = last
        .as_ref()
        .map(|l| ((now_ms() - l.completed_at_ms).max(0) / 1000) as u64);
    serde_json::json!({
        "client": client,
        "route": route,
        "last_request": last,
        "age_seconds": age_seconds,
    })
}

async fn routing_decisions(
    State(state): State<ProxyState>,
    axum::extract::Query(query): axum::extract::Query<DecisionQuery>,
) -> Response {
    let until = query.until_ms.unwrap_or_else(crate::telemetry::now_ms);
    let since = query.since_ms.unwrap_or(until - 60 * 60 * 1_000);
    match state
        .telemetry
        .route_decisions(since, until, query.limit.unwrap_or(200))
    {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "telemetry_unavailable",
            error,
        ),
    }
}

/// `?client=a&client=b`: whether each Auto client's work would be served now, and
/// where. Loads and reserves nothing.
async fn clients_ready(State(state): State<ProxyState>, OriginalUri(uri): OriginalUri) -> Response {
    let clients = match ready_clients(uri.query()) {
        Ok(clients) => clients,
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_request", error),
    };
    let routing = match state.fleet.routing_config() {
        Ok(routing) => routing,
        Err(error) => {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "routing_config_error",
                error,
            )
        }
    };
    let snapshot = state.fleet.refresh().await;
    let clients: Vec<_> = clients
        .iter()
        .map(|client| crate::routing::readiness(&routing, client, &snapshot))
        .collect();
    Json(serde_json::json!({"clients": clients})).into_response()
}

/// Client names need no percent-decoding: valid ones are letters, digits and `_`.
fn ready_clients(query: Option<&str>) -> Result<Vec<String>, String> {
    let clients: Vec<String> = query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.strip_prefix("client="))
        .map(str::to_owned)
        .collect();
    if clients.is_empty() || clients.len() > crate::routing::MAX_CONFIG_CLIENTS {
        return Err("Name 1 to 32 clients, as ?client=recall_text&client=recall_ocr".into());
    }
    if let Some(bad) = clients
        .iter()
        .find(|c| !crate::routing::is_valid_client_name(c))
    {
        let shown: String = bad.chars().take(40).collect();
        return Err(format!("Not a client name: {shown}"));
    }
    Ok(clients)
}

/// How long a request that found no slot may wait for one, or None when waiting would
/// not help. Queued work is never cancelled for a chat, so a chat waits it out, and a
/// chat waits for a model that is in use on the only machines that could take it.
fn busy_wait(
    failures: &[String],
    in_use: &[String],
    queued: bool,
    routing: &crate::routing::RoutingConfig,
) -> Option<Duration> {
    let refused = |text: &str| failures.iter().any(|error| error.contains(text));
    if in_use.is_empty() && !refused(": capacity_busy:") {
        return None;
    }
    let mut wait = Duration::from_secs(30);
    if !queued && refused(crate::admission::BEHIND_QUEUED_WORK) {
        wait = wait.max(Duration::from_secs(routing.queued_work_wait_seconds));
    }
    // Each round asks every machine again, so one that fails to load its model is not
    // made to try for the whole wait.
    let failing = failures
        .iter()
        .any(|error| !error.contains(": capacity_busy:"));
    if !queued && !failing && (!in_use.is_empty() || refused(crate::admission::MODEL_IN_USE)) {
        wait = wait.max(Duration::from_secs(routing.busy_model_wait_seconds));
    }
    Some(wait)
}

fn in_use_message(in_use: &[String], waited: Duration) -> String {
    format!(
        "No machine is free for this message: {}. Relay waited {} seconds. Try again when it \
         finishes, unload that model in Agent Relay, or turn on another machine.",
        in_use.join("; "),
        waited.as_secs()
    )
}

/// `x-agentrelay-priority: background` marks queued work. `low` means the same.
fn is_queued_work(headers: &HeaderMap) -> bool {
    headers
        .get("x-agentrelay-priority")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.eq_ignore_ascii_case("background") || value.eq_ignore_ascii_case("low")
        })
}

async fn routing_waiting(
    State(state): State<ProxyState>,
) -> Json<std::collections::HashMap<String, u32>> {
    Json(state.fleet.routing_waiting.snapshot())
}

/// Fleet snapshot plus `routes`: each Auto client's last routed `host/model`.
async fn fleet_status(State(state): State<ProxyState>) -> Json<Value> {
    let snapshot = state.fleet.refresh().await;
    Json(status_with_routes(snapshot, state.fleet.route_choices()))
}

fn status_with_routes(
    snapshot: impl Serialize,
    routes: std::collections::HashMap<String, String>,
) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(object) = value.as_object_mut() {
        let routes: std::collections::BTreeMap<String, String> = routes.into_iter().collect();
        object.insert("routes".into(), serde_json::json!(routes));
    }
    value
}

async fn prometheus_metrics(State(state): State<ProxyState>) -> Response {
    match state.telemetry.prometheus(&state.fleet.snapshot()) {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    }
}

async fn comfy_proxy_request(
    State(state): State<ProxyState>,
    Path((host_id, model_id, path)): Path<(String, String, String)>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !comfy_path_allowed(&path, &method) {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unsupported_comfy_route",
            format!("ComfyUI route is not exposed: {method} /{path}"),
        );
    }
    if headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
    {
        return openai_error(
            StatusCode::NOT_IMPLEMENTED,
            "websocket_not_supported",
            "ComfyUI WebSocket relay is not available in this release",
        );
    }

    let snapshot = state.fleet.snapshot();
    let host = match crate::routing::named_host(&snapshot, &host_id, &model_id) {
        Ok(host) => host,
        Err((code, error)) => return named_host_error(code, error),
    };
    let host_id = host.id.clone();
    let Some(profile) = host.models.iter().find(|profile| profile.id == model_id) else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unknown_profile",
            format!("{} has no profile named {model_id}", host.display_name),
        );
    };
    if profile.kind != WorkloadKind::Image
        || !profile
            .capabilities
            .contains(&ProfileCapability::WorkflowQueue)
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "unsupported_workload",
            format!("{model_id} is not a ComfyUI workflow profile"),
        );
    }

    let path_and_query = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    let endpoint = if state.fleet.is_local_host(&host_id) {
        match local_upstream_endpoint(&state, &model_id, &path_and_query).await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                return openai_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "profile_unavailable",
                    error,
                )
            }
        }
    } else {
        match state
            .fleet
            .peer_comfy_endpoint(&host_id, &model_id, &path_and_query)
        {
            Ok(endpoint) => endpoint,
            Err(error) => return openai_error(StatusCode::NOT_FOUND, "unknown_host", error),
        }
    };
    let body = match to_bytes(body, MAX_COMFY_REQUEST_BODY_BYTES).await {
        Ok(body) => body.to_vec(),
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_request", error),
    };
    forward_buffered(&state.client, method, headers, endpoint, body, None).await
}

/// Proxy a request to a supervised HTTP worker profile (`kind: worker`) on any host.
/// Mirrors the ComfyUI passthrough but streams the body, because worker responses
/// (embeddings, masks) can be large.
async fn worker_proxy_request(
    State(state): State<ProxyState>,
    Path((host_id, model_id, path)): Path<(String, String, String)>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !worker_path_allowed(&path, &method) {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unsupported_worker_route",
            format!("worker route is not exposed: {method} /{path}"),
        );
    }
    if headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
    {
        return openai_error(
            StatusCode::NOT_IMPLEMENTED,
            "websocket_not_supported",
            "worker WebSocket relay is not available",
        );
    }

    let snapshot = state.fleet.snapshot();
    let host = match crate::routing::named_host(&snapshot, &host_id, &model_id) {
        Ok(host) => host,
        Err((code, error)) => return named_host_error(code, error),
    };
    let host_id = host.id.clone();
    let Some(profile) = host.models.iter().find(|profile| profile.id == model_id) else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unknown_profile",
            format!("{} has no profile named {model_id}", host.display_name),
        );
    };
    if !profile.is_worker_service() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "unsupported_workload",
            format!("{model_id} is not a worker service profile"),
        );
    }

    let path_and_query = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    let (endpoint, lease) = if state.fleet.is_local_host(&host_id) {
        if let Err(error) = state.fleet.require_local_available() {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "profile_unavailable",
                error,
            );
        }
        match state
            .llama_swap
            .begin_worker_request(&model_id, &path_and_query)
            .await
        {
            Ok(ready) => ready,
            Err(error) => {
                return openai_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "profile_unavailable",
                    error,
                )
            }
        }
    } else {
        match state
            .fleet
            .peer_worker_endpoint(&host_id, &model_id, &path_and_query)
        {
            Ok(endpoint) => (endpoint, None),
            Err(error) => return openai_error(StatusCode::NOT_FOUND, "unknown_host", error),
        }
    };
    let response = forward_streaming(&state.client, method, headers, endpoint, body, None).await;
    hold_while_sending(response, lease)
}

/// Keep `lease` until the whole response is sent or the client goes away.
pub(crate) fn hold_while_sending(
    response: Response,
    lease: Option<crate::admission::SlotLease>,
) -> Response {
    let Some(lease) = lease else { return response };
    response.map(|body| {
        let mut data = body.into_data_stream();
        Body::from_stream(async_stream::stream! {
            let _lease = lease;
            while let Some(item) = data.next().await {
                yield item;
            }
        })
    })
}

/// The speech route a voice request needs, or None when the path is not a speech route.
fn voice_route(method: &Method, path: &str) -> Option<ProfileCapability> {
    match (method, path) {
        (&Method::GET, "models" | "audio/voices" | "audio/speech/voices") => {
            Some(ProfileCapability::TextToSpeech)
        }
        (&Method::POST, "audio/speech") => Some(ProfileCapability::TextToSpeech),
        (&Method::POST, "audio/transcriptions") => Some(ProfileCapability::SpeechToText),
        _ => None,
    }
}

/// The fleet's speech worker for `capability`: this machine's first, then any
/// other online machine that is switched on. Model listings fall back to a
/// transcription-only worker so a client can still discover it.
fn pick_speech_worker(
    snapshot: &crate::domain::FleetSnapshot,
    capability: &ProfileCapability,
    listing: bool,
) -> Option<(String, String)> {
    let mut hosts: Vec<_> = snapshot
        .hosts
        .iter()
        .filter(|h| h.available && h.connection != ConnectionState::Offline)
        .collect();
    hosts.sort_by_key(|h| h.id != snapshot.local_host_id);
    let find = |wanted: &ProfileCapability| {
        hosts.iter().find_map(|h| {
            h.models
                .iter()
                .find(|p| p.is_speech_worker(wanted))
                .map(|p| (h.id.clone(), p.id.clone()))
        })
    };
    find(capability).or_else(|| {
        listing
            .then(|| find(&ProfileCapability::SpeechToText))
            .flatten()
    })
}

/// OpenAI-style voice server for a client (OpenBot's "Voice server" setting):
/// `/clients/<client>/voice/v1/{models,audio/voices,audio/speech,...}` forwarded to
/// the fleet's speech worker. Kept apart from the chat base so model lists stay clean.
async fn client_voice_request(
    State(state): State<ProxyState>,
    Path((_client, path)): Path<(String, String)>,
    uri: OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(capability) = voice_route(&method, &path) else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unsupported_voice_route",
            format!("voice route is not exposed: {method} /{path}"),
        );
    };
    let snapshot = state.fleet.snapshot();
    let Some((host_id, model_id)) = pick_speech_worker(&snapshot, &capability, path == "models")
    else {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_speech_worker",
            "No online machine that is switched on has a speech worker for this request",
        );
    };
    worker_proxy_request(
        State(state),
        Path((host_id, model_id, format!("v1/{path}"))),
        uri,
        method,
        headers,
        body,
    )
    .await
}

/// Worker profiles expose a health probe and a versioned API surface only.
pub(crate) fn worker_path_allowed(path: &str, method: &Method) -> bool {
    let mut segments = path.split('/');
    let root = segments.next().unwrap_or_default();
    match root {
        "health" => *method == Method::GET && segments.next().is_none(),
        "v1" => {
            segments.next().is_some_and(|segment| !segment.is_empty())
                && (*method == Method::GET || *method == Method::POST)
        }
        _ => false,
    }
}

pub(crate) fn comfy_path_allowed(path: &str, method: &Method) -> bool {
    let root = path.split('/').next().unwrap_or_default();
    match root {
        "prompt" | "history" | "queue" => *method == Method::GET || *method == Method::POST,
        "view" | "system_stats" => *method == Method::GET,
        "interrupt" | "free" => *method == Method::POST,
        _ => false,
    }
}

async fn fleet_load_model(
    State(state): State<ProxyState>,
    Json(request): Json<FleetLoadModelRequest>,
) -> Response {
    let snapshot = state.fleet.refresh().await;
    let Some(host) = snapshot
        .hosts
        .iter()
        .find(|host| host.id == request.host_id)
    else {
        return management_error(
            StatusCode::NOT_FOUND,
            format!("unknown fleet host: {}", request.host_id),
        );
    };
    if host.connection == ConnectionState::Offline {
        return management_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{} is offline", host.display_name),
        );
    }
    if !host.models.iter().any(|model| model.id == request.model_id) {
        return management_error(
            StatusCode::NOT_FOUND,
            format!(
                "{} has no profile named {}",
                host.display_name, request.model_id
            ),
        );
    }

    let result = if state.fleet.is_local_host(&request.host_id) {
        state
            .llama_swap
            .load_selected_model(&request.model_id, request.force, request.context_window)
            .await
    } else {
        state
            .fleet
            .request_peer_load(
                &request.host_id,
                &LoadModelRequest {
                    model_id: request.model_id,
                    force: request.force,
                    context_window: request.context_window,
                },
            )
            .await
    };
    management_control_response(&state, result).await
}

/// Why an unload cannot be sent. The Off switch blocks new work and loads, not
/// unloads: an operator who switched a machine off can still free its model.
fn unload_refusal(host: &crate::domain::HostStatus) -> Option<String> {
    (host.connection == ConnectionState::Offline)
        .then(|| format!("{} is offline", host.display_name))
}

async fn fleet_unload_models(
    State(state): State<ProxyState>,
    Json(request): Json<FleetUnloadModelsRequest>,
) -> Response {
    let snapshot = state.fleet.refresh().await;
    let Some(host) = snapshot
        .hosts
        .iter()
        .find(|host| host.id == request.host_id)
    else {
        return management_error(
            StatusCode::NOT_FOUND,
            format!("unknown fleet host: {}", request.host_id),
        );
    };
    if let Some(refusal) = unload_refusal(host) {
        return management_error(StatusCode::SERVICE_UNAVAILABLE, refusal);
    }

    // Agents use this API: a non-forced unload never removes a held model.
    let unload = UnloadModelsRequest {
        force: request.force,
        model: request.model.clone(),
        respect_holds: true,
    };
    let result = if state.fleet.is_local_host(&request.host_id) {
        state.llama_swap.unload_models_guarded(&unload).await
    } else {
        // Older peers ignore the guard and would unload whatever is loaded.
        if request.model.is_some() && host.routing_version < crate::fleet::HOLD_ROUTING_VERSION {
            return management_error(
                StatusCode::CONFLICT,
                format!(
                    "peer_outdated: {} needs Agent Relay 2.10.0 for a model-guarded unload",
                    host.display_name
                ),
            );
        }
        state
            .fleet
            .request_peer_unload(&request.host_id, &unload)
            .await
    };
    management_control_response(&state, result).await
}

#[derive(Deserialize)]
struct FleetHoldRequest {
    /// Hold this Auto client's last routed model (e.g. "openbot").
    #[serde(default)]
    client: Option<String>,
    /// Or name it as `host/model`, as in `x-agentrelay-model`.
    #[serde(default)]
    model: Option<String>,
    #[serde(default = "default_fleet_hold_seconds")]
    seconds: u64,
}

fn default_fleet_hold_seconds() -> u64 {
    600
}

#[derive(Deserialize)]
struct FleetRenewRequest {
    #[serde(default = "default_fleet_hold_seconds")]
    seconds: u64,
}

fn hold_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let message = message.into();
    (
        status,
        Json(serde_json::json!({"error": format!("{code}: {message}"), "code": code})),
    )
        .into_response()
}

/// Map a `<code>: <message>` refusal from the supervisor or a peer.
fn hold_refusal(error: &str) -> Response {
    let (code, message) = error
        .split_once(':')
        .map(|(c, m)| (c.trim(), m.trim()))
        .unwrap_or(("hold_failed", error));
    let status = match code {
        "hold_not_found" => StatusCode::NOT_FOUND,
        "not_loaded" | "no_recent_route" | "peer_outdated" | "host_offline" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_GATEWAY,
    };
    hold_error(status, code, message)
}

/// Fleet hold IDs carry their host: `<host>~<peer hold id>`.
fn split_hold_id(id: &str) -> Option<(&str, &str)> {
    id.split_once('~')
        .filter(|(h, i)| !h.is_empty() && !i.is_empty())
}

fn hold_grant(host: &str, hold_id: &str, model: &str, expires_at_ms: u64) -> Response {
    Json(crate::domain::HoldGrant {
        hold_id: format!("{host}~{hold_id}"),
        model: format!("{host}/{model}"),
        expires_at_ms,
    })
    .into_response()
}

/// Forward a hold call to a peer that supports holds.
async fn peer_hold_call<T: Serialize>(
    state: &ProxyState,
    host_id: &str,
    action: &str,
    body: &T,
) -> Result<(u16, Value), Response> {
    let snapshot = state.fleet.snapshot();
    let Some(host) = snapshot.hosts.iter().find(|h| h.id == host_id) else {
        return Err(hold_error(
            StatusCode::NOT_FOUND,
            "hold_not_found",
            "unknown host",
        ));
    };
    if host.connection == ConnectionState::Offline {
        return Err(hold_error(
            StatusCode::CONFLICT,
            "host_offline",
            format!("{} is offline", host.display_name),
        ));
    }
    if host.routing_version < crate::fleet::HOLD_ROUTING_VERSION {
        return Err(hold_error(
            StatusCode::CONFLICT,
            "peer_outdated",
            format!("{} needs Agent Relay 2.10.0 for holds", host.display_name),
        ));
    }
    state
        .fleet
        .request_peer_hold(host_id, action, body)
        .await
        .map_err(|e| hold_error(StatusCode::BAD_GATEWAY, "hold_failed", e))
}

fn peer_error(body: &Value) -> Response {
    hold_refusal(
        body["error"]
            .as_str()
            .unwrap_or("hold_failed: peer refused"),
    )
}

async fn fleet_hold(
    State(state): State<ProxyState>,
    Json(request): Json<FleetHoldRequest>,
) -> Response {
    let target = match (&request.model, &request.client) {
        (Some(model), _) => model.clone(),
        (None, Some(client)) => match state.fleet.route_choices().get(client) {
            Some(model) => model.clone(),
            None => {
                return hold_error(
                    StatusCode::CONFLICT,
                    "no_recent_route",
                    format!("{client} has no Auto route since Relay started"),
                )
            }
        },
        (None, None) => {
            return management_error(StatusCode::BAD_REQUEST, "name a client or a host/model")
        }
    };
    let Some((host_id, model)) = target.split_once('/') else {
        return management_error(StatusCode::BAD_REQUEST, "model must be host/model");
    };
    if state.fleet.is_local_host(host_id) {
        return match state.llama_swap.hold_model(model, request.seconds).await {
            Ok((id, until)) => hold_grant(host_id, &id, model, until),
            Err(error) => hold_refusal(&error),
        };
    }
    let body = crate::domain::HoldRequest {
        model: model.to_owned(),
        seconds: request.seconds,
    };
    match peer_hold_call(&state, host_id, "hold", &body).await {
        Ok((200, value)) => match serde_json::from_value::<crate::domain::HoldGrant>(value) {
            Ok(grant) => hold_grant(host_id, &grant.hold_id, model, grant.expires_at_ms),
            Err(e) => hold_error(StatusCode::BAD_GATEWAY, "hold_failed", e.to_string()),
        },
        Ok((_, value)) => peer_error(&value),
        Err(response) => response,
    }
}

async fn fleet_renew_hold(
    State(state): State<ProxyState>,
    Path(hold_id): Path<String>,
    body: Option<Json<FleetRenewRequest>>,
) -> Response {
    let seconds = body.map_or(default_fleet_hold_seconds(), |Json(b)| b.seconds);
    let Some((host_id, id)) = split_hold_id(&hold_id) else {
        return hold_error(StatusCode::NOT_FOUND, "hold_not_found", "unknown hold id");
    };
    if state.fleet.is_local_host(host_id) {
        return match state.llama_swap.renew_hold(id, seconds).await {
            Ok((model, until)) => hold_grant(host_id, id, &model, until),
            Err(error) => hold_refusal(&error),
        };
    }
    let body = crate::domain::HoldRenewRequest {
        hold_id: id.to_owned(),
        seconds,
    };
    match peer_hold_call(&state, host_id, "hold-renew", &body).await {
        Ok((200, value)) => match serde_json::from_value::<crate::domain::HoldGrant>(value) {
            Ok(grant) => hold_grant(host_id, id, &grant.model, grant.expires_at_ms),
            Err(e) => hold_error(StatusCode::BAD_GATEWAY, "hold_failed", e.to_string()),
        },
        Ok((_, value)) => peer_error(&value),
        Err(response) => response,
    }
}

async fn fleet_release_hold(
    State(state): State<ProxyState>,
    Path(hold_id): Path<String>,
) -> Response {
    let Some((host_id, id)) = split_hold_id(&hold_id) else {
        return hold_error(StatusCode::NOT_FOUND, "hold_not_found", "unknown hold id");
    };
    if state.fleet.is_local_host(host_id) {
        return match state.llama_swap.release_hold(id).await {
            Ok(_) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => hold_refusal(&error),
        };
    }
    let body = crate::domain::HoldReleaseRequest {
        hold_id: id.to_owned(),
    };
    match peer_hold_call(&state, host_id, "hold-release", &body).await {
        Ok((204, _)) | Ok((200, _)) => StatusCode::NO_CONTENT.into_response(),
        Ok((_, value)) => peer_error(&value),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct FleetLendRequest {
    /// The Auto client whose last routed model is asked for (e.g. "mausbot").
    client: String,
    /// The Auto clients that will use the machine (e.g. "recall_ocr").
    borrowers: Vec<String>,
    #[serde(default = "default_fleet_hold_seconds")]
    seconds: u64,
    /// A fleet hold ID on the same model, replaced when the lend is granted.
    #[serde(default)]
    hold_id: Option<String>,
}

/// Refusals a borrower waits out or ignores answer 200 with a reason.
fn lend_refusal(error: &str) -> Response {
    let (code, message) = error
        .split_once(':')
        .map_or(("lend_failed", error), |(c, m)| (c.trim(), m.trim()));
    match code {
        "bot_active" | "nothing_loaded" | "not_needed" | "held" => {
            Json(serde_json::json!({"lend_id": null, "reason": code})).into_response()
        }
        "lend_not_found" => hold_error(StatusCode::NOT_FOUND, code, message),
        "invalid_lend" => hold_error(StatusCode::BAD_REQUEST, code, message),
        "host_unavailable" | "peer_outdated" | "host_offline" => {
            hold_error(StatusCode::CONFLICT, code, message)
        }
        _ => hold_error(StatusCode::BAD_GATEWAY, "lend_failed", message),
    }
}

fn lend_grant(host: &str, grant: crate::domain::LendGrant) -> Response {
    let mut body = serde_json::json!({
        "lend_id": format!("{host}~{}", grant.lend_id),
        "host_id": host,
        "model": format!("{host}/{}", grant.model),
        "expires_at_ms": grant.expires_at_ms,
    });
    if let Some(saved) = grant.saved {
        body["saved"] = saved.into();
    }
    Json(body).into_response()
}

/// Forward a lend call to a peer that supports lends.
async fn peer_lend_call<T: Serialize>(
    state: &ProxyState,
    host_id: &str,
    action: &str,
    body: &T,
) -> Result<Value, Response> {
    let snapshot = state.fleet.snapshot();
    let Some(host) = snapshot.hosts.iter().find(|h| h.id == host_id) else {
        return Err(lend_refusal("lend_not_found: unknown host"));
    };
    if host.connection == ConnectionState::Offline {
        return Err(lend_refusal("host_offline: the machine is offline"));
    }
    if host.routing_version < crate::fleet::LEND_ROUTING_VERSION {
        return Err(lend_refusal(
            "peer_outdated: the machine needs an Agent Relay update for lends",
        ));
    }
    match state.fleet.request_peer_hold(host_id, action, body).await {
        Ok((200 | 204, value)) => Ok(value),
        Ok((_, value)) => Err(lend_refusal(
            value["error"]
                .as_str()
                .unwrap_or("lend_failed: peer refused"),
        )),
        Err(error) => Err(lend_refusal(&format!("lend_failed: {error}"))),
    }
}

fn parse_lend(host: &str, value: Value) -> Response {
    match serde_json::from_value::<crate::domain::LendGrant>(value) {
        Ok(grant) => lend_grant(host, grant),
        Err(error) => lend_refusal(&format!("lend_failed: {error}")),
    }
}

async fn fleet_lend(
    State(state): State<ProxyState>,
    Json(request): Json<FleetLendRequest>,
) -> Response {
    let routes = state.fleet.route_choices();
    let Some((host_id, model)) = routes
        .get(&request.client)
        .and_then(|target| target.split_once('/'))
    else {
        return lend_refusal("nothing_loaded: the client has no Auto route");
    };
    let Ok(routing) = state.fleet.routing_config() else {
        return lend_refusal("lend_failed: routing configuration is unavailable");
    };
    let snapshot = state.fleet.refresh().await;
    let borrowers = match crate::routing::lend_borrowers(
        &routing,
        &snapshot,
        host_id,
        &request.client,
        &request.borrowers,
    ) {
        Ok(models) => models,
        Err(error) => return lend_refusal(&error),
    };
    let body = crate::domain::LendRequest {
        model: model.to_owned(),
        borrowers,
        seconds: request.seconds,
        hold_id: request
            .hold_id
            .as_deref()
            .and_then(split_hold_id)
            .filter(|(host, _)| *host == host_id)
            .map(|(_, id)| id.to_owned()),
    };
    let response = if state.fleet.is_local_host(host_id) {
        match state.llama_swap.lend_model(&body).await {
            Ok(grant) => lend_grant(host_id, grant),
            Err(error) => lend_refusal(&error),
        }
    } else {
        match peer_lend_call(&state, host_id, "lend", &body).await {
            Ok(value) => parse_lend(host_id, value),
            Err(response) => response,
        }
    };
    // Borrowers route on the new state at once.
    state.fleet.refresh().await;
    response
}

async fn fleet_renew_lend(
    State(state): State<ProxyState>,
    Path(lend_id): Path<String>,
    body: Option<Json<FleetRenewRequest>>,
) -> Response {
    let seconds = body.map_or(default_fleet_hold_seconds(), |Json(b)| b.seconds);
    let Some((host_id, id)) = split_hold_id(&lend_id) else {
        return lend_refusal("lend_not_found: unknown lend id");
    };
    if state.fleet.is_local_host(host_id) {
        return match state.llama_swap.renew_lend(id, seconds) {
            Ok(grant) => lend_grant(host_id, grant),
            Err(error) => lend_refusal(&error),
        };
    }
    let body = crate::domain::LendRenewRequest {
        lend_id: id.to_owned(),
        seconds,
    };
    match peer_lend_call(&state, host_id, "lend-renew", &body).await {
        Ok(value) => parse_lend(host_id, value),
        Err(response) => response,
    }
}

async fn fleet_release_lend(
    State(state): State<ProxyState>,
    Path(lend_id): Path<String>,
) -> Response {
    let Some((host_id, id)) = split_hold_id(&lend_id) else {
        return lend_refusal("lend_not_found: unknown lend id");
    };
    if state.fleet.is_local_host(host_id) {
        return match state.llama_swap.release_lend(id) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => lend_refusal(&error),
        };
    }
    let body = crate::domain::LendReleaseRequest {
        lend_id: id.to_owned(),
    };
    match peer_lend_call(&state, host_id, "lend-release", &body).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

async fn management_control_response(
    state: &ProxyState,
    result: Result<ControlOutcome, String>,
) -> Response {
    match result {
        Ok(outcome) => {
            state.fleet.refresh().await;
            let status = if outcome.state == ControlState::Conflict {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            };
            (status, Json(outcome)).into_response()
        }
        Err(error) => management_error(StatusCode::BAD_GATEWAY, error),
    }
}

fn management_error(status: StatusCode, error: impl Into<String>) -> Response {
    (
        status,
        Json(ManagementError {
            error: error.into(),
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ManagementError {
    error: String,
}

fn hermes_bridge_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            trusted_hermes_origin(origin)
        }))
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([header::CONTENT_TYPE])
}

fn trusted_hermes_origin(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if matches!(
        origin,
        // Packaged Electron pages have an opaque origin and serialize it as
        // `null`. The Tauri entries support local development and packaging.
        "null" | "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) {
        return true;
    }

    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    authority.is_some_and(trusted_loopback_authority)
}

fn trusted_loopback_authority(authority: &str) -> bool {
    let (host, port) = if let Some(port) = authority.strip_prefix("[::1]:") {
        ("[::1]", Some(port))
    } else if authority == "[::1]" {
        ("[::1]", None)
    } else if let Some((host, port)) = authority.split_once(':') {
        (host, Some(port))
    } else {
        (authority, None)
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        && port.is_none_or(|port| !port.is_empty() && port.parse::<u16>().is_ok())
}

async fn hermes_presence(
    State(state): State<ProxyState>,
    Json(presence): Json<HermesPresence>,
) -> Json<crate::hermes_bridge::HermesPresenceResponse> {
    Json(state.hermes_bridge.presence(presence))
}

async fn hermes_ack(
    State(state): State<ProxyState>,
    Json(ack): Json<HermesSwitchAck>,
) -> StatusCode {
    if state.hermes_bridge.acknowledge(ack) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CONFLICT
    }
}

async fn hermes_status(
    State(state): State<ProxyState>,
) -> Json<crate::hermes_bridge::HermesBridgeStatus> {
    Json(state.hermes_bridge.status())
}

async fn models(State(state): State<ProxyState>) -> Json<ModelsResponse> {
    let snapshot = state.fleet.snapshot();
    let data = snapshot
        .hosts
        .into_iter()
        .flat_map(|host| {
            let online = host.connection != ConnectionState::Offline;
            host.models
                .into_iter()
                .filter(|model| {
                    model.supports_text_inference()
                        || model.supports_capability(&crate::domain::ProfileCapability::Embeddings)
                })
                .map(move |model| ProxyModel {
                    id: format!("{}/{}", host.id, model.id),
                    object: "model",
                    created: 0,
                    owned_by: host.id.clone(),
                    display_name: model.display_name,
                    runtime: model.runtime,
                    online,
                })
        })
        .collect();

    Json(ModelsResponse {
        object: "list",
        data,
    })
}

async fn client_models(State(state): State<ProxyState>, Path(client): Path<String>) -> Response {
    let snapshot = state.fleet.snapshot();
    let config_client = state
        .fleet
        .routing_config()
        .is_ok_and(|routing| routing.is_config_client(&client));
    let selected_model = match client_selected_model(&snapshot, &client) {
        Ok(selected_model) => selected_model,
        // Clients defined in fleet.json are Auto only and have no saved route.
        Err(_) if config_client => None,
        Err(error) => return openai_error(StatusCode::NOT_FOUND, "unknown_client", error),
    };
    let manual =
        selected_model.and_then(|saved| crate::routing::manual_target(&snapshot, saved).ok());
    let mut online = manual
        .as_deref()
        .and_then(|qualified| qualified.split_once('/'))
        .and_then(|(host_id, model_id)| {
            snapshot
                .hosts
                .iter()
                .find(|host| host.id == host_id)
                .map(|host| {
                    host.available
                        && host.connection != ConnectionState::Offline
                        && host.loaded_model_id.as_deref() == Some(model_id)
                })
        })
        .unwrap_or(false);

    let mut groups = Vec::new();
    if let Ok(routing) = state.fleet.routing_config() {
        let policy = routing.policy(&client);
        let needs = crate::routing::Requirements {
            capability: if client == "codex" {
                ProfileCapability::Responses
            } else if client == "claude_code" {
                ProfileCapability::AnthropicMessages
            } else {
                ProfileCapability::Chat
            },
            vision: false,
            tools: false,
            context: policy.minimum_context,
            min_context: policy.minimum_context,
        };
        let ready = |group: Option<&str>| {
            let resolved = routing.resolved(&client, group, &snapshot);
            !crate::routing::candidates(&resolved, &client, &snapshot, &needs, None).is_empty()
        };
        if policy.mode == crate::routing::RouteMode::Auto {
            online = ready(None);
        }
        groups = routing
            .model_groups
            .keys()
            .map(|name| ProxyModel {
                id: name.clone(),
                object: "model",
                created: 0,
                owned_by: "agentrelay".into(),
                display_name: name.clone(),
                runtime: "routed".into(),
                online: ready(Some(name)),
            })
            .collect();
    }
    Json(ModelsResponse {
        object: "list",
        data: std::iter::once(ProxyModel {
            id: ROUTED_MODEL_ID.to_owned(),
            object: "model",
            created: 0,
            owned_by: "agentrelay".into(),
            display_name: "Agent Relay".into(),
            runtime: "routed".into(),
            online,
        })
        .chain(groups)
        .collect(),
    })
    .into_response()
}

async fn client_proxy_request(
    State(state): State<ProxyState>,
    Path((client, path)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let snapshot = state.fleet.snapshot();
    let bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_request", error),
    };
    let routing = match state.fleet.routing_config() {
        Ok(routing) => routing,
        Err(error) => {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "routing_config_error",
                error,
            )
        }
    };
    // A request may name a model group instead of the client's own route.
    let group = (is_generation_path(&path)
        && (crate::routing::is_builtin_client(&client) || routing.is_config_client(&client)))
    .then(|| routing.requested_group(&bytes))
    .flatten();
    let policy = routing
        .resolved(&client, group.as_deref(), &snapshot)
        .policy(&client);
    let auto = policy.mode == crate::routing::RouteMode::Auto;
    let request_started = Instant::now();
    let record = |outcome: &str, chosen: Option<&str>, detail: Vec<String>| {
        if auto && is_generation_path(&path) {
            state
                .telemetry
                .record_route(crate::telemetry::RouteDecision {
                    decided_at_ms: crate::telemetry::now_ms(),
                    client: client.clone(),
                    outcome: outcome.into(),
                    chosen: chosen.map(str::to_owned),
                    waited_ms: request_started.elapsed().as_millis() as u64,
                    detail: detail.join("; "),
                });
        }
    };
    // Queue before routing: while this client's own request runs, the next one
    // waits for it instead of seeing a full preferred model and spilling over.
    let client_permit = match acquire_client_slot(
        &state.fleet,
        &policy,
        &client,
        &path,
        CLIENT_QUEUE_TIMEOUT,
    )
    .await
    {
        Ok(permit) => permit,
        Err(error) => {
            record("client_busy", None, vec![error.clone()]);
            return client_busy(error);
        }
    };
    let affinity = session_affinity(&headers);
    let mut reservation = None;
    let mut headers = headers;
    headers.remove("x-agentrelay-reservation");
    headers.remove("x-agentrelay-auto");
    let queued = is_queued_work(&headers);
    headers.remove("x-agentrelay-priority");
    let selected_model = if auto {
        let previous = state.fleet.session_route(&client, affinity);
        let started = Instant::now();
        let mut waiting = None;
        let mut wait_limit = Duration::from_secs(30);
        let selected = loop {
            let current = state.fleet.snapshot();
            let current_routing = match state
                .fleet
                .routing_config()
                .map(|c| c.resolved(&client, group.as_deref(), &current))
            {
                Ok(c) if c.policy(&client).mode == crate::routing::RouteMode::Auto => c,
                _ => {
                    record("routing_changed", None, Vec::new());
                    return openai_error(
                        StatusCode::CONFLICT,
                        "routing_changed",
                        "Routing changed while waiting; prompt not submitted",
                    );
                }
            };
            let requirements = match crate::routing::Requirements::parse(
                &path,
                &bytes,
                current_routing.policy(&client).minimum_context,
            ) {
                Ok(value) => value,
                Err(error) => {
                    return openai_error(StatusCode::BAD_REQUEST, "unsupported_auto_request", error)
                }
            };
            let choices = crate::routing::candidates(
                &current_routing,
                &client,
                &current,
                &requirements,
                previous.as_deref(),
            );
            let choices = if queued {
                crate::routing::for_queued_work(choices, &current, &requirements)
            } else {
                choices
            };
            // Only the first machine is asked to free itself, and only for queued work.
            let make_room = queued
                .then(|| crate::routing::makes_room_for(&choices, &current, &requirements))
                .flatten()
                .map(str::to_owned);
            let reserved = crate::routing::reserve_first(choices, |candidate| {
                let state = &state;
                let priority = crate::admission::AutoPriority {
                    queued,
                    make_room: make_room.as_deref() == Some(candidate.as_str()),
                };
                async move {
                    let (host, model) = candidate.split_once('/').expect("validated candidate");
                    let local = state.fleet.is_local_host(host);
                    let token = if local {
                        state.llama_swap.reserve_auto_as(model, priority).await
                    } else {
                        state.fleet.reserve_peer_auto(host, model, priority).await
                    }?;
                    Ok(AutoReservation {
                        token,
                        host: host.into(),
                        fleet: state.fleet.clone(),
                        local: local.then(|| state.llama_swap.admissions.clone()),
                    })
                }
            })
            .await;
            let failures = match reserved {
                Ok((model, ticket, skipped)) => {
                    // Why earlier-listed models were passed over, for later diagnosis.
                    let mut detail = skipped;
                    detail.extend(crate::routing::ineligible_reasons(
                        &current_routing,
                        &client,
                        &current,
                        &requirements,
                    ));
                    record("routed", Some(&model), detail);
                    reservation = Some(ticket);
                    break model;
                }
                Err(failures) => failures,
            };
            // Queued work has its own retry; a person's request waits for the model.
            let in_use = if queued {
                Vec::new()
            } else {
                crate::routing::machines_in_use(&current_routing, &client, &current, &requirements)
            };
            let wait = busy_wait(&failures, &in_use, queued, &current_routing);
            let busy = wait.is_some();
            // A longer reason to wait, once seen, holds for the whole wait.
            wait_limit = wait_limit.max(wait.unwrap_or_default());
            if busy && started.elapsed() < wait_limit {
                if waiting.is_none() {
                    let guard = match state.fleet.routing_waiting.enter(&client) {
                        Ok(g) => g,
                        Err(e) => {
                            return openai_error(
                                StatusCode::TOO_MANY_REQUESTS,
                                "routing_queue_full",
                                e,
                            )
                        }
                    };
                    let Some(active) = GENERATION_GATE.try_track() else {
                        return openai_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "proxy_draining",
                            "Relay is shutting down",
                        );
                    };
                    waiting = Some((guard, active));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            record(
                if busy {
                    "models_busy"
                } else {
                    "no_eligible_model"
                },
                None,
                if failures.is_empty() {
                    crate::routing::ineligible_reasons(
                        &current_routing,
                        &client,
                        &current,
                        &requirements,
                    )
                } else {
                    failures.clone()
                },
            );
            // Worded as an OpenAI context-length error so that clients compact
            // the conversation instead of retrying the same request.
            let overflow = (failures.is_empty() && !busy)
                .then(|| {
                    crate::routing::context_overflow(
                        &current_routing,
                        &client,
                        &current,
                        &requirements,
                    )
                })
                .flatten();
            if let Some(limit) = overflow {
                return context_length_exceeded(limit, requirements.min_context);
            }
            let reason = if !in_use.is_empty() {
                in_use_message(&in_use, started.elapsed())
            } else if failures.is_empty() {
                crate::routing::rejection_message(
                    &current_routing,
                    &client,
                    &current,
                    &requirements,
                )
            } else {
                format!(
                    "Approved models could not admit this request: {}",
                    failures.join("; ")
                )
            };
            let mut response = openai_error(
                if busy {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                if busy {
                    "models_busy"
                } else {
                    "no_eligible_model"
                },
                reason,
            );
            if busy || queued {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            }
            return response;
        };
        headers.insert("x-agentrelay-auto", HeaderValue::from_static("true"));
        headers.insert(
            "x-agentrelay-reservation",
            HeaderValue::from_str(&reservation.as_ref().expect("reserved").token)
                .expect("UUID header"),
        );
        selected
    } else {
        match client_selected_model(&snapshot, &client) {
            Ok(Some(saved)) => match crate::routing::manual_target(&snapshot, saved) {
                Ok(target) => target,
                Err(error) => {
                    return openai_error(StatusCode::CONFLICT, "manual_model_unavailable", error)
                }
            },
            Ok(None) => {
                return openai_error(
                    StatusCode::CONFLICT,
                    "route_not_selected",
                    format!("choose an Agent Relay target for {client} first"),
                )
            }
            Err(error) => return openai_error(StatusCode::NOT_FOUND, "unknown_client", error),
        }
    };
    let (body, host_id, model_id) = match rewrite_model_to_route(&bytes, &selected_model) {
        Ok(value) => value,
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_model", error),
    };
    let body = if client == "codex" && path == "responses" {
        match normalize_codex_instructions(&body) {
            Ok(body) => body,
            Err(error) => {
                return openai_error(StatusCode::BAD_REQUEST, "invalid_codex_input", error)
            }
        }
    } else {
        body
    };
    proxy_target_request(
        &state,
        TargetRequest {
            path,
            uri,
            method,
            headers,
            body,
            client,
            reservation,
            client_permit,
        },
        host_id,
        model_id,
    )
    .await
}

/// Wait for this client's `max_concurrent` slot. Only generation requests count;
/// model listings and other reads never queue. The tray shows queued requests.
async fn acquire_client_slot(
    fleet: &SharedFleetService,
    policy: &crate::routing::ClientPolicy,
    client: &str,
    path: &str,
    timeout: Duration,
) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, String> {
    let Some(limit) = policy.max_concurrent.filter(|_| is_generation_path(path)) else {
        return Ok(None);
    };
    let queued = fleet.routing_waiting.enter(client).ok();
    let permit = fleet.client_limits.acquire(client, limit, timeout).await;
    drop(queued);
    permit.map(Some)
}

/// Retryable refusal for a request that waited too long for its client slot.
fn client_busy(error: String) -> Response {
    let mut response = openai_error(StatusCode::TOO_MANY_REQUESTS, "client_busy", error);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

// Qwen-family templates accept system instructions only at the beginning.
// Keep trusted system/developer text in Responses instructions; never promote
// user or tool output into this field, and retain the order of conversation items.
fn normalize_codex_instructions(body: &[u8]) -> Result<Vec<u8>, String> {
    let mut payload: Value = serde_json::from_slice(body).map_err(|error| error.to_string())?;
    let Some(items) = payload.get("input").and_then(Value::as_array) else {
        return Ok(body.to_vec());
    };
    let mut instructions = Vec::new();
    if let Some(existing) = payload.get("instructions").filter(|value| !value.is_null()) {
        instructions.push(
            existing
                .as_str()
                .ok_or("instructions must be text")?
                .to_owned(),
        );
    }
    let mut conversation = Vec::new();
    let mut changed = false;
    for item in items {
        if matches!(
            item.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        ) {
            let content = item
                .get("content")
                .ok_or("instruction message has no content")?;
            if let Some(text) = content.as_str() {
                instructions.push(text.to_owned());
            } else if let Some(parts) = content.as_array() {
                for part in parts {
                    instructions.push(
                        part.get("text")
                            .and_then(Value::as_str)
                            .ok_or("instruction content must be text")?
                            .to_owned(),
                    );
                }
            } else {
                return Err("instruction content must be text".into());
            }
            changed = true;
        } else {
            conversation.push(item.clone());
        }
    }
    if !changed {
        return Ok(body.to_vec());
    }
    payload["instructions"] = Value::String(instructions.join("\n\n"));
    payload["input"] = Value::Array(conversation);
    serde_json::to_vec(&payload).map_err(|error| error.to_string())
}

async fn proxy_request(
    State(state): State<ProxyState>,
    Path(path): Path<String>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mut headers = headers;
    headers.remove("x-agentrelay-auto");
    headers.remove("x-agentrelay-reservation");
    headers.remove("x-agentrelay-priority");
    let bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_request", error),
    };
    let (body, host_id, model_id) = match rewrite_model(&bytes) {
        Ok(value) => value,
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_model", error),
    };
    proxy_target_request(
        &state,
        TargetRequest {
            path,
            uri,
            method,
            headers,
            body,
            client: "openai".into(),
            reservation: None,
            client_permit: None,
        },
        host_id,
        model_id,
    )
    .await
}

struct AutoReservation {
    token: String,
    host: String,
    fleet: SharedFleetService,
    local: Option<std::sync::Arc<crate::admission::Admissions>>,
}
impl Drop for AutoReservation {
    fn drop(&mut self) {
        if let Some(pool) = &self.local {
            pool.release_pending(&self.token);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (fleet, host, token) = (self.fleet.clone(), self.host.clone(), self.token.clone());
            runtime.spawn(async move {
                fleet.release_peer_auto(&host, &token).await;
            });
        }
    }
}

// Keep only an opaque in-memory affinity key, never a session identifier in telemetry.
fn session_affinity(headers: &HeaderMap) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let value = headers.get("x-agentrelay-session")?.to_str().ok()?;
    if value.is_empty() || value.len() > 128 {
        return None;
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hash);
    Some(hash.finish())
}

struct TargetRequest {
    path: String,
    uri: axum::http::Uri,
    method: Method,
    headers: HeaderMap,
    body: Vec<u8>,
    client: String,
    reservation: Option<AutoReservation>,
    client_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

fn named_host_error(code: &'static str, error: String) -> Response {
    let status = if code == "unknown_host" {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    openai_error(status, code, error)
}

async fn proxy_target_request(
    state: &ProxyState,
    mut request: TargetRequest,
    host_id: String,
    model_id: String,
) -> Response {
    let snapshot = state.fleet.snapshot();
    // An Auto request holds a reservation on its host, which checks Off itself.
    let reserved = request.reservation.is_some();
    let found = match snapshot.hosts.iter().find(|h| h.id == host_id) {
        Some(host) if reserved && host.connection != ConnectionState::Offline => Ok(host),
        _ if reserved => Err(("host_offline", format!("{host_id} is offline"))),
        _ => crate::routing::named_host(&snapshot, &host_id, &model_id),
    };
    let host = match found {
        Ok(host) => host,
        Err((code, error)) => return named_host_error(code, error),
    };
    let host_id = host.id.clone();
    let Some(profile) = host.models.iter().find(|model| model.id == model_id) else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "unknown_model",
            format!("{} has no profile named {model_id}", host.display_name),
        );
    };
    if profile.kind != WorkloadKind::Text {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "unsupported_workload",
            format!("{model_id} is not a text inference profile"),
        );
    }

    let mut applied_effort = None;
    let mut applied_temperature = None;
    let body = if is_generation_path(&request.path) {
        let policy = state
            .fleet
            .routing_config()
            .ok()
            .map(|routing| routing.policy(&request.client));
        let harness_effort = policy.as_ref().and_then(|p| p.reasoning_effort);
        // Direct /v1 requests ("openai") never get a client policy: always locked.
        let temperature_policy = policy
            .as_ref()
            .filter(|_| request.client != "openai")
            .map(TemperaturePolicy::from_client)
            .unwrap_or_default();
        match apply_inference_controls_with(
            &request.path,
            &request.body,
            profile,
            harness_effort,
            &temperature_policy,
        ) {
            Ok(applied) => {
                applied_effort = applied.effort;
                applied_temperature = applied.temperature;
                applied.body
            }
            Err(error) => {
                return openai_error(StatusCode::BAD_REQUEST, "invalid_inference_controls", error)
            }
        }
    } else {
        request.body
    };

    let path_and_query = match request.uri.query() {
        Some(query) => format!("v1/{}?{query}", request.path),
        None => format!("v1/{}", request.path),
    };
    // Independent services are untracked, except an Auto side model, whose
    // reservation must be claimed so its slots free up.
    let slot = if state.fleet.is_local_host(&host_id)
        && is_generation_path(&request.path)
        && (!profile.is_independent_service()
            || (profile.is_side_model() && request.reservation.is_some()))
    {
        if let Some(reservation) = &request.reservation {
            match state
                .llama_swap
                .admissions
                .claim(&reservation.token, &model_id)
            {
                Ok(lease) => Some(lease),
                Err(e) => return openai_error(StatusCode::CONFLICT, "reservation_expired", e),
            }
        } else {
            match state.llama_swap.track_inference(&model_id) {
                Ok(lease) => Some(lease),
                Err(error) => return background_busy(error),
            }
        }
    } else {
        None
    };
    let mut admission = None;
    let endpoint = if state.fleet.is_local_host(&host_id) {
        match state
            .llama_swap
            .prepare_inference(
                &model_id,
                &path_and_query,
                request.headers.contains_key("x-agentrelay-auto"),
            )
            .await
        {
            Ok((endpoint, guard)) => {
                admission = Some(guard);
                endpoint
            }
            Err(error) => {
                return if error.starts_with("capacity_busy:")
                    || error.starts_with("host_occupied:")
                    || error.starts_with("host_reclaimed:")
                {
                    background_busy(error)
                } else {
                    openai_error(StatusCode::SERVICE_UNAVAILABLE, "model_unavailable", error)
                }
            }
        }
    } else {
        match state.fleet.peer_proxy_endpoint(&host_id, &path_and_query) {
            Ok(endpoint) => endpoint,
            Err(error) => return openai_error(StatusCode::NOT_FOUND, "unknown_host", error),
        }
    };

    let mut observer = if is_generation_path(&request.path) {
        match GenerationObserver::try_new_tracked(
            state.fleet.clone(),
            state.telemetry.clone(),
            host_id.clone(),
            model_id.clone(),
            request.client.clone(),
        ) {
            Ok(observer) => Some(observer),
            Err(error) => {
                return openai_error(StatusCode::SERVICE_UNAVAILABLE, "proxy_draining", error)
            }
        }
    } else {
        None
    };
    if let Some(observer) = &mut observer {
        observer.hold_slot(slot);
    }
    drop(admission);
    if request.headers.contains_key("x-agentrelay-auto") {
        state
            .fleet
            .note_route_choice(&request.client, &format!("{host_id}/{model_id}"));
    }
    let auto = request.headers.contains_key("x-agentrelay-auto");
    if auto {
        state.fleet.note_session_route(
            &request.client,
            session_affinity(&request.headers),
            &format!("{host_id}/{model_id}"),
        );
    }
    if let Some(observer) = &mut observer {
        observer.reservation = request.reservation;
        // Held until the response body finishes or the client disconnects.
        observer.client_permit = request.client_permit;
    }
    if state.fleet.is_local_host(&host_id) {
        request.headers.remove("x-agentrelay-reservation");
        request.headers.remove("x-agentrelay-auto");
    }
    let mut response = forward_buffered(
        &state.client,
        request.method,
        request.headers,
        endpoint,
        body,
        observer,
    )
    .await;
    if let Ok(value) = HeaderValue::from_str(&format!("{host_id}/{model_id}")) {
        response.headers_mut().insert("x-agentrelay-model", value);
    }
    response.headers_mut().insert(
        "x-agentrelay-route-mode",
        HeaderValue::from_static(if auto { "auto" } else { "pinned" }),
    );
    if let Some(value) = applied_temperature
        .map(format_temperature)
        .and_then(|t| HeaderValue::from_str(&t).ok())
    {
        response
            .headers_mut()
            .insert("x-agentrelay-temperature", value);
    }
    if let Some(effort) = applied_effort {
        response.headers_mut().insert(
            "x-agentrelay-reasoning",
            HeaderValue::from_static(effort.as_str()),
        );
    }
    response
}

/// Header form of an applied temperature: up to three decimals, no trailing zeros.
fn format_temperature(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Effort the client put on the request, if any.
fn requested_effort(payload: &Value) -> Option<ReasoningEffort> {
    let named = payload
        .get("reasoning_effort")
        .or_else(|| payload.pointer("/reasoning/effort"))
        .and_then(Value::as_str)
        .and_then(ReasoningEffort::from_request);
    named.or_else(|| {
        match payload
            .pointer("/chat_template_kwargs/enable_thinking")
            .or_else(|| payload.get("enable_thinking"))
            .and_then(Value::as_bool)
        {
            Some(false) => Some(ReasoningEffort::Off),
            _ => None,
        }
    })
}

/// Apply the model's thinking and temperature controls. The effort is the
/// one the harness sent, else the harness's saved level, else the model
/// default, mapped to the nearest level the model supports; the reasoning
/// limit always follows that level. Returns the body and the applied level.
#[cfg(test)]
fn apply_inference_controls(
    request_path: &str,
    body: &[u8],
    profile: &ModelProfile,
    harness_effort: Option<ReasoningEffort>,
) -> Result<(Vec<u8>, Option<ReasoningEffort>), String> {
    apply_inference_controls_with(
        request_path,
        body,
        profile,
        harness_effort,
        &TemperaturePolicy::default(),
    )
    .map(|applied| (applied.body, applied.effort))
}

/// A client policy's temperature settings (`allow_request_temperature`, `temperature`).
#[derive(Clone, Copy, Debug, Default)]
struct TemperaturePolicy {
    allow_request: bool,
    default: Option<f32>,
}

impl TemperaturePolicy {
    fn from_client(policy: &crate::routing::ClientPolicy) -> Self {
        Self {
            allow_request: policy.allow_request_temperature,
            default: policy.temperature,
        }
    }
}

struct AppliedControls {
    body: Vec<u8>,
    effort: Option<ReasoningEffort>,
    temperature: Option<f64>,
}

/// Temperature order: the request's own value when the client allows it, else
/// the client's default (only when allowed), else the model profile default.
/// Allowed values are clamped to the profile's min/max, never rejected.
fn select_temperature(
    payload: &Value,
    profile: Option<&crate::domain::TemperatureControls>,
    policy: &TemperaturePolicy,
) -> Option<f64> {
    let requested = policy
        .allow_request
        .then(|| payload.get("temperature").and_then(Value::as_f64))
        .flatten()
        .filter(|t| t.is_finite());
    let client_default = policy
        .allow_request
        .then_some(policy.default)
        .flatten()
        .map(f64::from);
    let chosen = requested
        .or(client_default)
        .or_else(|| profile.and_then(|t| t.default).map(f64::from))?;
    let min = profile.and_then(|t| t.min).map_or(0.0, f64::from);
    let max = profile.and_then(|t| t.max).map(f64::from);
    let clamped = chosen.max(min);
    Some(max.map_or(clamped, |max| clamped.min(max.max(min))))
}

fn apply_inference_controls_with(
    request_path: &str,
    body: &[u8],
    profile: &ModelProfile,
    harness_effort: Option<ReasoningEffort>,
    temperature_policy: &TemperaturePolicy,
) -> Result<AppliedControls, String> {
    let controls = &profile.inference_controls;
    let client_temperature = temperature_policy.allow_request;
    if controls.thinking.is_none() && controls.temperature.is_none() && !client_temperature {
        return Ok(AppliedControls {
            body: body.to_vec(),
            effort: None,
            temperature: None,
        });
    }
    let mut payload: Value = serde_json::from_slice(body)
        .map_err(|error| format!("request body must be JSON: {error}"))?;
    let mut applied = None;

    if let Some(thinking) = controls.thinking.as_ref() {
        let effort = requested_effort(&payload)
            .or(harness_effort)
            .or(thinking.default_effort)
            .map(|effort| thinking.resolve_effort(effort));
        applied = effort;
        // The resolved level replaces whatever the client sent, and so does
        // the fixed reasoning limit for that level.
        let effort_is_override = effort.is_some();
        let budget = thinking.budget_for(effort);
        let budget_is_override = effort_is_override;
        match thinking.adapter.as_str() {
            "strata" => {
                if let Some(effort) = effort {
                    let value = match effort {
                        ReasoningEffort::Off => "none",
                        ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
                        ReasoningEffort::Medium => "medium",
                        ReasoningEffort::On | ReasoningEffort::High => "high",
                        // Reached only when the profile lists xhigh (Qwen4); Strata
                        // reads max as xhigh too.
                        ReasoningEffort::Xhigh | ReasoningEffort::Max => "xhigh",
                    };
                    if effort_is_override {
                        clear_reasoning_effort(&mut payload, request_path)?;
                        if let Some(kwargs) = payload
                            .get_mut("chat_template_kwargs")
                            .and_then(Value::as_object_mut)
                        {
                            kwargs.remove("enable_thinking");
                        }
                    }
                    if effort_is_override
                        || (payload.get("reasoning_effort").is_none()
                            && payload.pointer("/reasoning/effort").is_none())
                    {
                        payload["reasoning_effort"] = Value::String(value.into());
                    }
                }
                if let Some(budget) = budget {
                    if budget < 0 {
                        return Err(
                            "Strata thinking budget must be nonnegative (0 means unlimited)".into(),
                        );
                    }
                    if budget_is_override || payload.get("reasoning_budget_tokens").is_none() {
                        payload["reasoning_budget_tokens"] = Value::Number(budget.into());
                    }
                }
            }
            "llama_cpp" => {
                if let Some(effort) = effort {
                    let effort_is_missing = if request_path == "responses" {
                        payload.pointer("/reasoning/effort").is_none()
                    } else {
                        payload.get("reasoning_effort").is_none()
                    };
                    if effort_is_override || effort_is_missing {
                        if effort == ReasoningEffort::Off {
                            // `none` is a model-specific reasoning effort (for
                            // example, GPT-OSS), not llama.cpp's universal
                            // spelling for disabled thinking. Qwen templates
                            // reject it. Disable thinking through the template
                            // flag and budget, and remove any overridden effort.
                            clear_reasoning_effort(&mut payload, request_path)?;
                            set_chat_template_thinking(&mut payload, false, effort_is_override)?;
                            if effort_is_override || payload.get("thinking_budget_tokens").is_none()
                            {
                                payload["thinking_budget_tokens"] = Value::Number(0.into());
                            }
                        } else {
                            set_reasoning_effort(
                                &mut payload,
                                request_path,
                                effort,
                                effort_is_override,
                            )?;
                            if effort_is_override {
                                // A client's enable_thinking:false for a model
                                // with no off level resolves to its lowest
                                // level; keeping the flag beside that effort
                                // makes llama.cpp refuse the request.
                                clear_thinking_flag(&mut payload);
                            }
                        }
                    }
                }
                if effort != Some(ReasoningEffort::Off) {
                    if let Some(budget) = budget {
                        if budget_is_override || payload.get("thinking_budget_tokens").is_none() {
                            payload["thinking_budget_tokens"] = Value::Number(budget.into());
                        }
                    }
                }
            }
            "llama_cpp_toggle" => {
                if let Some(effort) = effort {
                    let enabled = effort != ReasoningEffort::Off;
                    set_chat_template_thinking(&mut payload, enabled, effort_is_override)?;
                    if !enabled
                        && (effort_is_override || payload.get("thinking_budget_tokens").is_none())
                    {
                        payload["thinking_budget_tokens"] = Value::Number(0.into());
                    }
                }
                if effort != Some(ReasoningEffort::Off) {
                    if let Some(budget) = budget {
                        if budget_is_override || payload.get("thinking_budget_tokens").is_none() {
                            payload["thinking_budget_tokens"] = Value::Number(budget.into());
                        }
                    }
                }
            }
            "mlx_toggle" => {
                if let Some(effort) = effort {
                    let enabled = effort != ReasoningEffort::Off;
                    set_chat_template_thinking(&mut payload, enabled, effort_is_override)?;
                    if !enabled
                        && (effort_is_override || payload.get("thinking_token_budget").is_none())
                    {
                        payload["thinking_token_budget"] = Value::Number(0.into());
                    }
                }
                if effort != Some(ReasoningEffort::Off) {
                    if let Some(budget) = budget {
                        if budget_is_override || payload.get("thinking_token_budget").is_none() {
                            payload["thinking_token_budget"] = Value::Number(budget.into());
                        }
                    }
                }
            }
            "mtplx" => {
                if let Some(effort) = effort {
                    let enabled = effort != ReasoningEffort::Off;
                    set_top_level_bool(
                        &mut payload,
                        "enable_thinking",
                        enabled,
                        effort_is_override,
                    )?;
                    if !matches!(effort, ReasoningEffort::Off | ReasoningEffort::On) {
                        set_reasoning_effort(
                            &mut payload,
                            request_path,
                            effort,
                            effort_is_override,
                        )?;
                    }
                }
                if budget.is_some() {
                    return Err(
                        "mtplx does not support a request-level reasoning budget".to_owned()
                    );
                }
            }
            "muse_system_prompt" => {
                if let Some(effort) = effort {
                    apply_muse_reasoning_strength(
                        &mut payload,
                        request_path,
                        effort,
                        effort_is_override,
                    )?;
                }
                if budget.is_some() {
                    return Err("Muse Glimmer does not support a reasoning-token budget".to_owned());
                }
            }
            adapter => return Err(format!("unsupported thinking adapter '{adapter}'")),
        }
    }

    // Locked to the model profile unless the client policy allows request values.
    let temperature =
        select_temperature(&payload, controls.temperature.as_ref(), temperature_policy);
    if let Some(selected) = temperature {
        let number = serde_json::Number::from_f64(selected)
            .ok_or_else(|| "temperature must be a finite number".to_owned())?;
        payload["temperature"] = Value::Number(number);
    }
    serde_json::to_vec(&payload)
        .map(|body| AppliedControls {
            body,
            effort: applied,
            temperature,
        })
        .map_err(|error| format!("failed to apply inference controls: {error}"))
}

fn apply_muse_reasoning_strength(
    payload: &mut Value,
    request_path: &str,
    effort: ReasoningEffort,
    force: bool,
) -> Result<(), String> {
    let strength = match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        _ => {
            return Err(
                "Muse Glimmer supports only low, medium, high, and xhigh reasoning".to_owned(),
            )
        }
    };
    let directive = format!("Reasoning strength: {strength}");
    let path = request_path
        .trim_start_matches('/')
        .strip_prefix("v1/")
        .unwrap_or(request_path.trim_start_matches('/'));
    let root = payload
        .as_object_mut()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;

    match path {
        "chat/completions" => {
            let messages = root
                .get_mut("messages")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| "messages must be a JSON array".to_owned())?;
            if let Some(system) = messages
                .iter_mut()
                .find(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            {
                let content = system
                    .get_mut("content")
                    .ok_or_else(|| "system message must contain content".to_owned())?;
                upsert_reasoning_directive(content, &directive, force)?;
            } else {
                messages.insert(
                    0,
                    serde_json::json!({ "role": "system", "content": directive }),
                );
            }
        }
        "responses" => {
            if let Some(instructions) = root.get_mut("instructions") {
                upsert_reasoning_directive(instructions, &directive, force)?;
            } else {
                root.insert("instructions".to_owned(), Value::String(directive));
            }
        }
        "messages" => {
            if let Some(system) = root.get_mut("system") {
                upsert_reasoning_directive(system, &directive, force)?;
            } else {
                root.insert("system".to_owned(), Value::String(directive));
            }
        }
        "completions" => {
            let prompt = root
                .get_mut("prompt")
                .ok_or_else(|| "prompt is required for completions".to_owned())?;
            upsert_reasoning_directive(prompt, &directive, force)?;
        }
        _ => return Err(format!("unsupported generation path '{request_path}'")),
    }
    Ok(())
}

fn upsert_reasoning_directive(
    content: &mut Value,
    directive: &str,
    force: bool,
) -> Result<(), String> {
    match content {
        Value::String(text) => {
            upsert_reasoning_directive_text(text, directive, force);
            Ok(())
        }
        Value::Array(blocks) => {
            let mut found = false;
            for block in blocks.iter_mut() {
                let Some(text) = block
                    .get_mut("text")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if has_reasoning_directive(&text) {
                    found = true;
                    if force {
                        let target = block
                            .get_mut("text")
                            .and_then(|value| value.as_str())
                            .expect("text was read above");
                        let mut updated = target.to_owned();
                        upsert_reasoning_directive_text(&mut updated, directive, true);
                        block["text"] = Value::String(updated);
                    }
                }
            }
            if !found {
                blocks.insert(0, serde_json::json!({ "type": "text", "text": directive }));
            }
            Ok(())
        }
        _ => Err("system content must be a string or text-block array".to_owned()),
    }
}

fn has_reasoning_directive(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start()
            .to_ascii_lowercase()
            .starts_with("reasoning strength:")
    })
}

fn upsert_reasoning_directive_text(text: &mut String, directive: &str, force: bool) {
    if has_reasoning_directive(text) {
        if !force {
            return;
        }
        let mut replaced = false;
        *text = text
            .lines()
            .filter_map(|line| {
                if line
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("reasoning strength:")
                {
                    if replaced {
                        None
                    } else {
                        replaced = true;
                        Some(directive)
                    }
                } else {
                    Some(line)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    } else if text.is_empty() {
        text.push_str(directive);
    } else {
        *text = format!("{directive}\n\n{text}");
    }
}

fn set_chat_template_thinking(
    payload: &mut Value,
    enabled: bool,
    force: bool,
) -> Result<(), String> {
    let root = payload
        .as_object_mut()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;
    let kwargs = root
        .entry("chat_template_kwargs")
        .or_insert_with(|| serde_json::json!({}));
    let kwargs = kwargs
        .as_object_mut()
        .ok_or_else(|| "chat_template_kwargs must be a JSON object".to_owned())?;
    if force || !kwargs.contains_key("enable_thinking") {
        kwargs.insert("enable_thinking".to_owned(), Value::Bool(enabled));
    }
    Ok(())
}

fn set_top_level_bool(
    payload: &mut Value,
    field: &str,
    value: bool,
    force: bool,
) -> Result<(), String> {
    let root = payload
        .as_object_mut()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;
    if force || !root.contains_key(field) {
        root.insert(field.to_owned(), Value::Bool(value));
    }
    Ok(())
}

fn set_reasoning_effort(
    payload: &mut Value,
    request_path: &str,
    effort: ReasoningEffort,
    force: bool,
) -> Result<(), String> {
    let effort_name = match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::On => "low",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    };
    if request_path == "responses" {
        let root = payload
            .as_object_mut()
            .ok_or_else(|| "request body must be a JSON object".to_owned())?;
        let reasoning = root
            .entry("reasoning")
            .or_insert_with(|| serde_json::json!({}));
        let reasoning = reasoning
            .as_object_mut()
            .ok_or_else(|| "reasoning must be a JSON object".to_owned())?;
        if force || !reasoning.contains_key("effort") {
            reasoning.insert("effort".to_owned(), Value::String(effort_name.to_owned()));
        }
    } else {
        let root = payload
            .as_object_mut()
            .ok_or_else(|| "request body must be a JSON object".to_owned())?;
        if force || !root.contains_key("reasoning_effort") {
            root.insert(
                "reasoning_effort".to_owned(),
                Value::String(effort_name.to_owned()),
            );
        }
    }
    Ok(())
}

/// Remove the client's thinking on/off flag, in the template kwargs and at the top level.
fn clear_thinking_flag(payload: &mut Value) {
    if let Some(kwargs) = payload
        .get_mut("chat_template_kwargs")
        .and_then(Value::as_object_mut)
    {
        kwargs.remove("enable_thinking");
    }
    if let Some(root) = payload.as_object_mut() {
        root.remove("enable_thinking");
    }
}

fn clear_reasoning_effort(payload: &mut Value, request_path: &str) -> Result<(), String> {
    let root = payload
        .as_object_mut()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;
    if request_path == "responses" {
        if let Some(reasoning) = root.get_mut("reasoning") {
            let reasoning = reasoning
                .as_object_mut()
                .ok_or_else(|| "reasoning must be a JSON object".to_owned())?;
            reasoning.remove("effort");
            if reasoning.is_empty() {
                root.remove("reasoning");
            }
        }
    } else {
        root.remove("reasoning_effort");
    }
    Ok(())
}

async fn local_upstream_endpoint(
    state: &ProxyState,
    model_id: &str,
    path_and_query: &str,
) -> Result<String, String> {
    state.fleet.require_local_available()?;
    if let Some(endpoint) = state
        .llama_swap
        .ready_upstream_endpoint(model_id, path_and_query)
        .await?
    {
        return Ok(endpoint);
    }

    let outcome = state.llama_swap.load_model(model_id, false).await?;
    if outcome.state == ControlState::Conflict {
        return Err(outcome.message);
    }
    state
        .llama_swap
        .ready_upstream_endpoint(model_id, path_and_query)
        .await?
        .ok_or_else(|| format!("{model_id} did not expose a ready upstream endpoint"))
}

fn client_selected_model<'a>(
    snapshot: &'a crate::domain::FleetSnapshot,
    client: &str,
) -> Result<Option<&'a str>, String> {
    match client {
        "hermes" => Ok(snapshot.hermes.selected_model.as_deref()),
        "openbot" => Ok(snapshot.openbot.selected_model.as_deref()),
        "opencode" => Ok(snapshot.opencode.selected_model.as_deref()),
        "codex" => Ok(snapshot.codex.selected_model.as_deref()),
        "hermes_cli" => Ok(snapshot.hermes_cli.selected_model.as_deref()),
        "claude_code" => Ok(snapshot.claude_code.selected_model.as_deref()),
        "pi" => Ok(snapshot.pi.selected_model.as_deref()),
        "copilot" => Ok(snapshot.copilot.selected_model.as_deref()),
        "vscode" => Ok(snapshot.vscode.selected_model.as_deref()),
        _ => Err(format!("unknown Agent Relay client route: {client}")),
    }
}

fn rewrite_model(body: &[u8]) -> Result<(Vec<u8>, String, String), String> {
    let mut payload: Value = serde_json::from_slice(body)
        .map_err(|error| format!("request body must be JSON: {error}"))?;
    let qualified = payload
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "request body must contain a string model field".to_owned())?;
    let (host_id, model_id) = qualified
        .split_once('/')
        .filter(|(host, model)| !host.is_empty() && !model.is_empty())
        .ok_or_else(|| "model must use the form <host>/<profile>".to_owned())?;
    let host_id = host_id.to_owned();
    let model_id = model_id.to_owned();
    payload["model"] = Value::String(model_id.clone());
    let rewritten = serde_json::to_vec(&payload)
        .map_err(|error| format!("failed to rewrite request body: {error}"))?;
    Ok((rewritten, host_id, model_id))
}

fn rewrite_model_to_route(
    body: &[u8],
    selected_model: &str,
) -> Result<(Vec<u8>, String, String), String> {
    let (host_id, model_id) = selected_model
        .split_once('/')
        .filter(|(host, model)| !host.is_empty() && !model.is_empty())
        .ok_or_else(|| "selected route must use the form <host>/<profile>".to_owned())?;
    let mut payload: Value = serde_json::from_slice(body)
        .map_err(|error| format!("request body must be JSON: {error}"))?;
    if !payload.get("model").is_some_and(Value::is_string) {
        return Err("request body must contain a string model field".to_owned());
    }
    payload["model"] = Value::String(model_id.to_owned());
    let rewritten = serde_json::to_vec(&payload)
        .map_err(|error| format!("failed to rewrite request body: {error}"))?;
    Ok((rewritten, host_id.to_owned(), model_id.to_owned()))
}

async fn wait_reclaimed(cancelled: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    if let Some(receiver) = cancelled {
        loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                break;
            }
        }
    }
    std::future::pending::<()>().await;
}

pub(crate) async fn forward_buffered(
    client: &reqwest::Client,
    method: Method,
    headers: HeaderMap,
    endpoint: String,
    body: Vec<u8>,
    mut observer: Option<GenerationObserver>,
) -> Response {
    let request = copy_request_headers(client.request(method, endpoint), &headers).body(body);
    let mut cancelled = observer
        .as_ref()
        .and_then(|o| o.slot.as_ref().map(|s| s.cancellation()));
    let response = tokio::select! {
        biased;
        _ = wait_reclaimed(&mut cancelled) => {
            if let Some(observer) = observer.take() { observer.fail("host_reclaimed"); }
            return background_busy("host_reclaimed: background request cancelled for interactive work; retry later".into());
        }
        response = request.send() => response,
    };
    match response {
        Ok(response) => streamed_response(response, observer),
        Err(error) => {
            if let Some(observer) = observer.take() {
                observer.fail("upstream_error");
            }
            openai_error(StatusCode::BAD_GATEWAY, "upstream_error", error)
        }
    }
}

pub(crate) async fn forward_streaming(
    client: &reqwest::Client,
    method: Method,
    headers: HeaderMap,
    endpoint: String,
    body: Body,
    observer: Option<GenerationObserver>,
) -> Response {
    // The peer API receives the request after the fleet proxy has already
    // rewritten its JSON body. Re-streaming it through reqwest loses its known
    // size and causes reqwest to use chunked transfer encoding. Some upstreams
    // (including mlx_lm.server) require Content-Length and reject that request
    // with HTTP 411. Buffer the bounded inference payload so reqwest can author
    // the correct Content-Length; streamed_response still forwards generation
    // output incrementally.
    let body = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(body) => body.to_vec(),
        Err(error) => return openai_error(StatusCode::BAD_REQUEST, "invalid_request", error),
    };
    forward_buffered(client, method, headers, endpoint, body, observer).await
}

fn copy_request_headers(
    mut request: reqwest::RequestBuilder,
    headers: &HeaderMap,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        if !is_hop_by_hop(name)
            && name != header::CONTENT_LENGTH
            && name != header::HOST
            && name != "x-agentrelay-session"
        {
            request = request.header(name, value);
        }
    }
    request
}

fn streamed_response(
    upstream: reqwest::Response,
    mut observer: Option<GenerationObserver>,
) -> Response {
    let status = upstream.status();
    if let Some(observer) = &mut observer {
        observer.status = Some(status.as_u16());
    }
    let headers = upstream.headers().clone();
    let mut upstream_stream = upstream.bytes_stream();
    let stream = async_stream::stream! {
        let mut observer = observer;
        let mut cancelled = observer.as_ref().and_then(|o| o.slot.as_ref().map(|s| s.cancellation()));
        loop {
            let item = tokio::select! {
                biased;
                _ = wait_reclaimed(&mut cancelled) => {
                    if let Some(observer) = observer.take() { observer.fail("host_reclaimed"); }
                    // HTTP headers may already be sent: terminate with a stream error,
                    // never pretend a truncated page completed successfully.
                    yield Err(std::io::Error::other("host_reclaimed: background request cancelled; retry later"));
                    break;
                }
                item = upstream_stream.next() => item,
            };
            let Some(item) = item else { break; };
            if let (Some(observer), Ok(bytes)) = (&mut observer, &item) { observer.observe(bytes); }
            yield item.map_err(std::io::Error::other);
        }
        if let Some(observer) = observer {
            observer.finish(status.as_u16());
        }
    };
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    for (name, value) in &headers {
        if !is_hop_by_hop(name) && name != header::CONTENT_LENGTH {
            response.headers_mut().append(name, value.clone());
        }
    }
    response
}

pub(crate) struct GenerationObserver {
    _active_request: ActiveGenerationRequest<'static>,
    fleet: SharedFleetService,
    host_id: String,
    started: Instant,
    first_output_at: Option<Instant>,
    body: Vec<u8>,
    telemetry: Option<SharedTelemetry>,
    model_id: String,
    client: String,
    recorded: bool,
    /// Upstream HTTP status, known once response headers arrive.
    status: Option<u16>,
    /// The stream carried its protocol's end marker (`data: [DONE]`,
    /// `message_stop` or `response.completed`). OpenAI SDK clients close the
    /// connection right after it, before Relay reads the upstream's end of
    /// body, so a drop after this point is a completed request.
    stream_completed: bool,
    /// The last bytes seen, so an end marker split across chunks is found.
    terminal_tail: Vec<u8>,
    slot: Option<crate::admission::SlotLease>,
    reservation: Option<AutoReservation>,
    client_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl GenerationObserver {
    pub(crate) fn hold_slot(&mut self, slot: Option<crate::admission::SlotLease>) {
        self.slot = slot;
    }
    pub(crate) fn try_new(fleet: SharedFleetService, host_id: String) -> Result<Self, String> {
        Ok(Self {
            _active_request: GENERATION_GATE.try_track().ok_or_else(|| {
                "Agent Relay is draining generation requests for shutdown".to_owned()
            })?,
            fleet,
            host_id,
            started: Instant::now(),
            first_output_at: None,
            body: Vec::new(),
            telemetry: None,
            model_id: "unknown".into(),
            client: "peer".into(),
            recorded: false,
            status: None,
            stream_completed: false,
            terminal_tail: Vec::new(),
            slot: None,
            reservation: None,
            client_permit: None,
        })
    }

    pub(crate) fn try_new_tracked(
        fleet: SharedFleetService,
        telemetry: SharedTelemetry,
        host_id: String,
        model_id: String,
        client: String,
    ) -> Result<Self, String> {
        let mut observer = Self::try_new(fleet, host_id)?;
        observer.telemetry = Some(telemetry);
        observer.model_id = model_id;
        observer.client = client;
        Ok(observer)
    }

    fn observe(&mut self, bytes: &[u8]) {
        const MAX_TELEMETRY_BODY: usize = 2 * 1024 * 1024;
        let remaining = MAX_TELEMETRY_BODY.saturating_sub(self.body.len());
        self.body
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        if self.first_output_at.is_none() && contains_generation_output(&self.body) {
            self.first_output_at = Some(Instant::now());
        }
        if !self.stream_completed {
            const TAIL: usize = 64;
            let mut window = std::mem::take(&mut self.terminal_tail);
            window.extend_from_slice(bytes);
            self.stream_completed = contains_stream_terminal(&window);
            self.terminal_tail = window.split_off(window.len().saturating_sub(TAIL));
        }
    }

    fn finish(mut self, status: u16) {
        self.complete(status);
    }

    fn complete(&mut self, status: u16) {
        let finished = Instant::now();
        let metrics = generation_metrics(&self.body, finished.duration_since(self.started));
        if let Some(tokens_per_second) = metrics.tokens_per_second {
            self.fleet.record_generation_throughput(
                &self.host_id,
                self.first_output_at.unwrap_or(self.started),
                finished,
                tokens_per_second,
            );
        }
        let outcome = if (200..300).contains(&status) {
            "success".to_owned()
        } else {
            format!("http_{status}")
        };
        self.recorded = true;
        self.record(outcome, finished, metrics);
    }

    fn fail(mut self, outcome: &str) {
        let finished = Instant::now();
        self.recorded = true;
        self.record(outcome.to_owned(), finished, GenerationMetrics::default());
    }

    fn record(&self, outcome: String, finished: Instant, metrics: GenerationMetrics) {
        let Some(telemetry) = &self.telemetry else {
            return;
        };
        let completed_at_ms = now_ms();
        let duration_ms = finished.duration_since(self.started).as_millis() as u64;
        let ttft_ms = self
            .first_output_at
            .map(|first| first.duration_since(self.started).as_millis() as u64);
        self.fleet.last_requests.record(
            &self.client,
            crate::last_request::LastRequest::new(
                format!("{}/{}", self.host_id, self.model_id),
                outcome.clone(),
                completed_at_ms,
                &crate::last_request::Measured {
                    duration_ms,
                    time_to_first_token_ms: ttft_ms,
                    prompt_tokens: metrics.prompt_tokens,
                    cached_prompt_tokens: metrics.cached_prompt_tokens,
                    output_tokens: metrics.output_tokens,
                    reported_prefill: metrics.reported_prefill,
                    reported_decode: metrics.reported_decode,
                },
            ),
        );
        telemetry.record_request(RequestTelemetry {
            completed_at_ms,
            host_id: self.host_id.clone(),
            model_id: self.model_id.clone(),
            client: self.client.clone(),
            outcome,
            duration_ms,
            ttft_ms,
            prompt_tokens: metrics.prompt_tokens,
            output_tokens: metrics.output_tokens,
            tokens_per_second: metrics.tokens_per_second,
        });
    }
}

impl Drop for GenerationObserver {
    fn drop(&mut self) {
        if self.recorded || self.telemetry.is_none() {
            return;
        }
        if let (true, Some(status)) = (self.stream_completed, self.status) {
            self.complete(status);
            return;
        }
        self.record(
            "cancelled".into(),
            Instant::now(),
            GenerationMetrics::default(),
        );
        self.recorded = true;
    }
}

struct GenerationGate {
    state: AtomicU64,
}

impl GenerationGate {
    const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    fn active_requests(&self) -> u32 {
        (self.state.load(Ordering::Acquire) & GENERATION_COUNT_MASK) as u32
    }

    fn try_track(&self) -> Option<ActiveGenerationRequest<'_>> {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            if current & GENERATION_DRAINING != 0 {
                return None;
            }
            let count = current & GENERATION_COUNT_MASK;
            assert!(
                count < GENERATION_COUNT_MASK,
                "generation request counter overflow"
            );
            match self.state.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(ActiveGenerationRequest { gate: self }),
                Err(updated) => current = updated,
            }
        }
    }

    fn begin_drain(&self) -> Result<GenerationDrain<'_>, u32> {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            if current & GENERATION_DRAINING != 0 {
                return Err((current & GENERATION_COUNT_MASK) as u32);
            }
            match self.state.compare_exchange_weak(
                current,
                current | GENERATION_DRAINING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(previous) => {
                    return Ok(GenerationDrain {
                        gate: self,
                        committed: false,
                        active_requests: (previous & GENERATION_COUNT_MASK) as u32,
                    })
                }
                Err(updated) => current = updated,
            }
        }
    }
}

pub(crate) struct ActiveGenerationRequest<'a> {
    gate: &'a GenerationGate,
}

impl Drop for ActiveGenerationRequest<'_> {
    fn drop(&mut self) {
        let previous = self.gate.state.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(
            previous & GENERATION_COUNT_MASK > 0,
            "active generation request counter underflow"
        );
    }
}

pub(crate) struct GenerationDrain<'a> {
    gate: &'a GenerationGate,
    committed: bool,
    active_requests: u32,
}

impl GenerationDrain<'_> {
    pub(crate) fn active_requests(&self) -> u32 {
        self.active_requests
    }

    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for GenerationDrain<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.gate
                .state
                .fetch_and(GENERATION_COUNT_MASK, Ordering::Release);
        }
    }
}

fn contains_generation_output(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        return value_contains_generation_output(&value);
    }
    text.lines().any(|line| {
        line.trim()
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|data| *data != "[DONE]")
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .is_some_and(|value| value_contains_generation_output(&value))
    })
}

/// Whether a stream window holds its protocol's end marker: chat and text
/// completions end with `data: [DONE]`, Anthropic messages with
/// `message_stop`, and the Responses API with `response.completed`.
fn contains_stream_terminal(window: &[u8]) -> bool {
    String::from_utf8_lossy(window).lines().any(|line| {
        let line = line.trim();
        line.strip_prefix("data:").map(str::trim) == Some("[DONE]")
            || matches!(
                line.strip_prefix("event:").map(str::trim),
                Some("message_stop" | "response.completed")
            )
    })
}

fn value_contains_generation_output(value: &Value) -> bool {
    if value.get("delta").is_some_and(|delta| {
        ["text", "thinking", "partial_json"].iter().any(|field| {
            delta
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        })
    }) {
        return true;
    }

    if value
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| {
            content.iter().any(|block| {
                ["text", "thinking"].iter().any(|field| {
                    block
                        .get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                })
            })
        })
    {
        return true;
    }

    if value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.ends_with(".delta"))
        && value
            .get("delta")
            .and_then(Value::as_str)
            .is_some_and(|delta| !delta.is_empty())
    {
        return true;
    }

    value
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.iter().any(|choice| {
                ["delta", "message"].iter().any(|container| {
                    choice.get(container).is_some_and(|output| {
                        ["content", "reasoning_content"].iter().any(|field| {
                            output
                                .get(field)
                                .and_then(Value::as_str)
                                .is_some_and(|text| !text.is_empty())
                        }) || output
                            .get("tool_calls")
                            .and_then(Value::as_array)
                            .is_some_and(|calls| !calls.is_empty())
                    })
                }) || choice
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            })
        })
}

pub(crate) fn is_generation_path(path: &str) -> bool {
    matches!(
        path.trim_start_matches('/')
            .strip_prefix("v1/")
            .unwrap_or(path.trim_start_matches('/')),
        "chat/completions" | "completions" | "responses" | "messages"
    )
}

#[derive(Default)]
struct GenerationMetrics {
    prompt_tokens: Option<u64>,
    output_tokens: Option<u64>,
    tokens_per_second: Option<f32>,
    /// Runtime-reported speeds (llama.cpp `timings`), for the last-request report.
    reported_prefill: Option<f32>,
    reported_decode: Option<f32>,
    cached_prompt_tokens: Option<u64>,
}

fn generation_metrics(body: &[u8], elapsed: Duration) -> GenerationMetrics {
    let text = String::from_utf8_lossy(body);
    let mut explicit = None;
    let mut prompt_tokens = None;
    let mut completion_tokens = None;
    let mut extra = ReportedSpeeds::default();

    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        collect_generation_metrics(
            &value,
            &mut explicit,
            &mut prompt_tokens,
            &mut completion_tokens,
        );
        extra.collect(&value);
    }
    for line in text.lines() {
        let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            collect_generation_metrics(
                &value,
                &mut explicit,
                &mut prompt_tokens,
                &mut completion_tokens,
            );
            extra.collect(&value);
        }
    }

    let tokens_per_second = explicit.or_else(|| {
        let seconds = elapsed.as_secs_f32();
        completion_tokens
            .filter(|tokens| *tokens > 0 && seconds > 0.0)
            .map(|tokens| tokens as f32 / seconds)
    });
    GenerationMetrics {
        prompt_tokens,
        output_tokens: completion_tokens,
        tokens_per_second,
        reported_prefill: extra.prefill,
        reported_decode: extra.decode,
        cached_prompt_tokens: extra.cached,
    }
}

#[derive(Default)]
struct ReportedSpeeds {
    prefill: Option<f32>,
    decode: Option<f32>,
    cached: Option<u64>,
}

impl ReportedSpeeds {
    fn collect(&mut self, value: &Value) {
        let speed = |key: &str| {
            value
                .get("timings")
                .and_then(|timings| timings.get(key))
                .and_then(Value::as_f64)
                .map(|v| v as f32)
                .filter(|v| v.is_finite() && *v > 0.0)
        };
        if let Some(v) = speed("prompt_per_second") {
            self.prefill = Some(v);
        }
        if let Some(v) = speed("predicted_per_second") {
            self.decode = Some(v);
        }
        let cached = value
            .pointer("/usage/prompt_tokens_details/cached_tokens")
            .or_else(|| value.pointer("/usage/cache_read_input_tokens"))
            .or_else(|| value.pointer("/timings/cache_n"))
            .and_then(Value::as_u64);
        if let Some(cached) = cached {
            self.cached = Some(self.cached.unwrap_or(0).max(cached));
        }
    }
}

#[cfg(test)]
fn generation_tokens_per_second(body: &[u8], elapsed: Duration) -> Option<f32> {
    generation_metrics(body, elapsed).tokens_per_second
}

fn collect_generation_metrics(
    value: &Value,
    explicit: &mut Option<f32>,
    prompt_tokens: &mut Option<u64>,
    completion_tokens: &mut Option<u64>,
) {
    let timing = value
        .get("timings")
        .and_then(|timings| {
            timings
                .get("predicted_per_second")
                .or_else(|| timings.get("tokens_per_second"))
        })
        .and_then(Value::as_f64)
        .map(|value| value as f32)
        .filter(|value| value.is_finite() && *value > 0.0);
    if timing.is_some() {
        *explicit = timing;
    }

    let usage = value.get("usage");
    let input_tokens = usage
        .and_then(|usage| {
            usage
                .get("prompt_tokens")
                .or_else(|| usage.get("input_tokens"))
        })
        .and_then(Value::as_u64);
    if let Some(tokens) = input_tokens {
        *prompt_tokens = Some(prompt_tokens.unwrap_or(0).max(tokens));
    }
    let tokens = usage
        .and_then(|usage| {
            usage
                .get("completion_tokens")
                .or_else(|| usage.get("output_tokens"))
        })
        .and_then(Value::as_u64);
    if let Some(tokens) = tokens {
        *completion_tokens = Some(completion_tokens.unwrap_or(0).max(tokens));
    }
}

fn is_hop_by_hop(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn openai_error(
    status: StatusCode,
    code: &'static str,
    message: impl std::fmt::Display,
) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": {
                "code": code,
                "message": message.to_string(),
                "type": "agent_relay_error"
            }
        })),
    )
        .into_response()
}

/// Refusal for a request larger than every approved model's context, in
/// OpenAI's wording and code. Agent clients such as OpenCode treat it as
/// context overflow and compact the conversation instead of retrying.
fn context_length_exceeded(limit: u32, needed: u32) -> Response {
    openai_error(
        StatusCode::BAD_REQUEST,
        "context_length_exceeded",
        format!(
            "This model's maximum context length is {limit} tokens. This request needs at \
             least {needed} tokens. Please reduce the length of the messages."
        ),
    )
}

/// Retryable admission error; no inference has been dispatched.
pub(crate) fn background_busy(error: String) -> Response {
    let code = if error.starts_with("host_occupied:") {
        "host_occupied"
    } else {
        "host_reclaimed"
    };
    let mut response = openai_error(StatusCode::SERVICE_UNAVAILABLE, code, error);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
        time::Duration as StdDuration,
    };

    use super::*;

    fn reasoning_profile() -> ModelProfile {
        ModelProfile {
            priority: Default::default(),
            id: "qwen".into(),
            display_name: "Qwen".into(),
            runtime: "llama.cpp".into(),
            kind: WorkloadKind::Text,
            capabilities: vec![ProfileCapability::Chat],
            lifecycle_adapter: "llama_swap".into(),
            resource_pool: "gpu0".into(),
            context_length: Some(65_536),
            parallel_slots: None,
            inference_controls: crate::domain::InferenceControls {
                thinking: Some(crate::domain::ThinkingControls {
                    adapter: "llama_cpp".into(),
                    efforts: vec![
                        ReasoningEffort::Off,
                        ReasoningEffort::Low,
                        ReasoningEffort::Xhigh,
                    ],
                    default_effort: Some(ReasoningEffort::Low),
                    budget_min: Some(-1),
                    budget_max: Some(16_384),
                    budget_step: Some(256),
                    default_budget: Some(-1),
                    effort_budgets: Default::default(),
                }),
                temperature: Some(crate::domain::TemperatureControls {
                    default: Some(0.3),
                    ..Default::default()
                }),
            },
        }
    }

    #[test]
    fn a_chat_waits_for_a_model_in_use_and_the_refusal_says_what_to_do() {
        let routing = crate::routing::RoutingConfig::default();
        let wait = |failures: &[&str], in_use: &[String], queued| {
            let failures: Vec<String> = failures.iter().map(|f| f.to_string()).collect();
            busy_wait(&failures, in_use, queued, &routing).map(|wait| wait.as_secs())
        };
        let running = ["WORKSTATION is running Narrator".to_owned()];
        assert_eq!(wait(&[], &running, false), Some(240));
        // The machine's status can lag; its own refusal counts the same.
        let refused = format!("a/b: capacity_busy: {}", crate::admission::MODEL_IN_USE);
        assert_eq!(wait(&[&refused], &[], false), Some(240));
        assert_eq!(wait(&[&refused], &[], true), Some(30));
        let behind = format!(
            "a/b: capacity_busy: {}",
            crate::admission::BEHIND_QUEUED_WORK
        );
        assert_eq!(wait(&[&behind], &running, false), Some(600));
        assert_eq!(wait(&["a/b: capacity_busy: full"], &[], false), Some(30));
        assert_eq!(wait(&["a/b: failed to load"], &running, false), Some(30));
        // Nothing to wait for: the request is refused at once.
        assert_eq!(wait(&["a/b: unreachable"], &[], false), None);
        assert_eq!(wait(&[], &[], false), None);
        let message = in_use_message(&running, Duration::from_secs(240));
        assert!(message.contains("WORKSTATION is running Narrator"));
        assert!(message.contains("240 seconds. Try again when it finishes"));
    }

    #[tokio::test]
    async fn context_refusal_reads_as_overflow_to_agent_clients() {
        let response = context_length_exceeded(131072, 161000);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "context_length_exceeded");
        // Phrases OpenCode's overflow detector matches (packages/ai/src/provider-error.ts).
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("maximum context length is 131072 tokens"));
        assert!(message.contains("reduce the length of the messages"));
    }

    #[tokio::test]
    async fn one_at_a_time_client_queues_its_second_request_until_the_first_finishes() {
        use crate::{config::FleetConfig, fleet::FleetService, routing::ClientPolicy};
        let fleet = std::sync::Arc::new(
            FleetService::new(
                FleetConfig::defaults("WORKSTATION"),
                std::env::temp_dir().join(format!("relay-client-limit-{}", uuid::Uuid::new_v4())),
            )
            .unwrap(),
        );
        let openbot = ClientPolicy {
            max_concurrent: Some(1),
            ..ClientPolicy::default()
        };
        let long = Duration::from_secs(5);
        let first = acquire_client_slot(&fleet, &openbot, "openbot", "chat/completions", long)
            .await
            .unwrap();
        assert!(first.is_some());
        // Listing models never queues behind a running reply.
        assert!(
            acquire_client_slot(&fleet, &openbot, "openbot", "models", long)
                .await
                .unwrap()
                .is_none()
        );
        // The second generation request waits (visible in the tray queue) instead of routing.
        let second = tokio::spawn({
            let fleet = fleet.clone();
            let openbot = openbot.clone();
            async move {
                acquire_client_slot(&fleet, &openbot, "openbot", "chat/completions", long)
                    .await
                    .map(|p| p.is_some())
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while fleet.routing_waiting.snapshot().get("openbot") != Some(&1) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!second.is_finished());
        // Unlimited clients are unaffected.
        assert!(acquire_client_slot(
            &fleet,
            &ClientPolicy::default(),
            "hermes",
            "chat/completions",
            long
        )
        .await
        .unwrap()
        .is_none());
        drop(first);
        assert_eq!(second.await.unwrap(), Ok(true));
        assert!(fleet.routing_waiting.snapshot().is_empty());
        // A request that waits too long gets a retryable 429, never a second route.
        let held = acquire_client_slot(&fleet, &openbot, "openbot", "responses", long)
            .await
            .unwrap();
        let refused = acquire_client_slot(
            &fleet,
            &openbot,
            "openbot",
            "responses",
            Duration::from_millis(30),
        )
        .await
        .map_err(client_busy)
        .unwrap_err();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "5");
        drop(held);
    }

    #[test]
    fn voice_routes_map_to_speech_capabilities() {
        use crate::domain::ProfileCapability as C;
        assert_eq!(voice_route(&Method::GET, "models"), Some(C::TextToSpeech));
        assert_eq!(
            voice_route(&Method::GET, "audio/voices"),
            Some(C::TextToSpeech)
        );
        assert_eq!(
            voice_route(&Method::GET, "audio/speech/voices"),
            Some(C::TextToSpeech)
        );
        assert_eq!(
            voice_route(&Method::POST, "audio/speech"),
            Some(C::TextToSpeech)
        );
        assert_eq!(
            voice_route(&Method::POST, "audio/transcriptions"),
            Some(C::SpeechToText)
        );
        assert_eq!(voice_route(&Method::GET, "audio/speech"), None);
        assert_eq!(voice_route(&Method::POST, "chat/completions"), None);
        assert_eq!(voice_route(&Method::DELETE, "models"), None);
    }

    #[test]
    fn speech_worker_prefers_this_machine_and_skips_off_or_offline_hosts() {
        use crate::domain::{ModelProfile, ProfileCapability as C, WorkloadKind};
        let fleet = crate::fleet::FleetService::new(
            crate::config::FleetConfig::defaults("WORKSTATION"),
            std::env::temp_dir().join(format!("relay-speech-{}", uuid::Uuid::new_v4())),
        )
        .unwrap();
        let mut snapshot = fleet.snapshot();
        snapshot.hosts.retain(|h| h.id == snapshot.local_host_id);
        let worker = |id: &str, caps: Vec<C>| ModelProfile {
            priority: Default::default(),
            id: id.into(),
            display_name: id.into(),
            runtime: "coreml".into(),
            kind: WorkloadKind::Worker,
            capabilities: caps,
            lifecycle_adapter: "llama_swap".into(),
            resource_pool: "speech".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: Default::default(),
        };
        let mut m1 = snapshot.hosts[0].clone();
        m1.id = "m1-pro".into();
        m1.connection = ConnectionState::Online;
        m1.available = true;
        m1.models = vec![worker("kokoro", vec![C::HttpService, C::TextToSpeech])];
        snapshot.hosts[0].models.clear();
        snapshot.hosts[0].available = true;
        snapshot.hosts.push(m1.clone());

        // Only the M1 has a speech worker: requests from WORKSTATION go there.
        assert_eq!(
            pick_speech_worker(&snapshot, &C::TextToSpeech, false),
            Some(("m1-pro".into(), "kokoro".into()))
        );
        // No transcription worker anywhere, except as a model-listing fallback.
        assert_eq!(pick_speech_worker(&snapshot, &C::SpeechToText, false), None);
        // A local speech worker wins over a peer's.
        snapshot.hosts[0].models = vec![worker("local-tts", vec![C::HttpService, C::TextToSpeech])];
        assert_eq!(
            pick_speech_worker(&snapshot, &C::TextToSpeech, false).map(|w| w.0),
            Some(snapshot.local_host_id.clone())
        );
        // Switched-off and offline machines are skipped.
        snapshot.hosts[0].available = false;
        assert_eq!(
            pick_speech_worker(&snapshot, &C::TextToSpeech, false).map(|w| w.0),
            Some("m1-pro".into())
        );
        snapshot.hosts[1].connection = ConnectionState::Offline;
        assert_eq!(pick_speech_worker(&snapshot, &C::TextToSpeech, false), None);
        // A transcription-only worker is still listed for model discovery.
        snapshot.hosts[1].connection = ConnectionState::Online;
        snapshot.hosts[1].models = vec![worker("parakeet", vec![C::HttpService, C::SpeechToText])];
        assert_eq!(pick_speech_worker(&snapshot, &C::TextToSpeech, false), None);
        assert_eq!(
            pick_speech_worker(&snapshot, &C::TextToSpeech, true).map(|w| w.1),
            Some("parakeet".into())
        );
    }

    #[test]
    fn unload_is_allowed_while_switched_off_but_not_while_offline() {
        let fleet = crate::fleet::FleetService::new(
            crate::config::FleetConfig::defaults("WORKSTATION"),
            std::env::temp_dir().join(format!("relay-unload-off-{}", uuid::Uuid::new_v4())),
        )
        .unwrap();
        let snapshot = fleet.snapshot();
        let mut host = snapshot
            .hosts
            .into_iter()
            .find(|h| h.id == snapshot.local_host_id)
            .unwrap();
        host.connection = ConnectionState::Local;
        host.available = false;
        assert_eq!(unload_refusal(&host), None);
        host.connection = ConnectionState::Offline;
        assert!(unload_refusal(&host).unwrap().contains("offline"));
    }

    #[test]
    fn lend_refusals_to_wait_out_answer_200_with_a_reason() {
        let read = |response: Response| -> (StatusCode, Value) {
            let status = response.status();
            let body = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(axum::body::to_bytes(response.into_body(), 4096))
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        };
        for reason in ["bot_active", "nothing_loaded", "not_needed", "held"] {
            let (status, body) = read(lend_refusal(&format!("{reason}: detail")));
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, serde_json::json!({"lend_id": null, "reason": reason}));
        }
        for (error, status) in [
            ("lend_not_found: gone", StatusCode::NOT_FOUND),
            ("invalid_lend: bad", StatusCode::BAD_REQUEST),
            ("host_unavailable: off", StatusCode::CONFLICT),
            ("something odd", StatusCode::BAD_GATEWAY),
        ] {
            assert_eq!(read(lend_refusal(error)).0, status, "{error}");
        }
        let (_, body) = read(lend_grant(
            "m1-pro",
            crate::domain::LendGrant {
                lend_id: "abc".into(),
                model: "qwen".into(),
                saved: Some(false),
                expires_at_ms: 5,
            },
        ));
        assert_eq!(
            body,
            serde_json::json!({"lend_id": "m1-pro~abc", "host_id": "m1-pro",
                "model": "m1-pro/qwen", "saved": false, "expires_at_ms": 5})
        );
    }

    #[test]
    fn hold_ids_carry_their_host_and_refusals_keep_their_codes() {
        assert_eq!(split_hold_id("m1-pro~abc"), Some(("m1-pro", "abc")));
        assert_eq!(split_hold_id("abc"), None);
        assert_eq!(split_hold_id("~abc"), None);
        assert_eq!(split_hold_id("m1-pro~"), None);
        for (error, status, code) in [
            (
                "hold_not_found: gone",
                StatusCode::NOT_FOUND,
                "hold_not_found",
            ),
            (
                "not_loaded: chat is not loaded",
                StatusCode::CONFLICT,
                "not_loaded",
            ),
            (
                "no_recent_route: none",
                StatusCode::CONFLICT,
                "no_recent_route",
            ),
            ("peer_outdated: old", StatusCode::CONFLICT, "peer_outdated"),
            ("something odd", StatusCode::BAD_GATEWAY, "hold_failed"),
        ] {
            let response = hold_refusal(error);
            assert_eq!(response.status(), status, "{error}");
            let body = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(axum::body::to_bytes(response.into_body(), 4096))
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["code"], code);
            assert!(body["error"].as_str().unwrap().starts_with(code));
        }
    }

    #[test]
    fn status_lists_each_clients_last_route() {
        let snapshot = serde_json::json!({"hosts": []});
        let routes = std::collections::HashMap::from([
            ("openbot".to_owned(), "workstation/qwen".to_owned()),
            ("recall_text".to_owned(), "m1-pro/qwen-recall".to_owned()),
        ]);
        let value = status_with_routes(snapshot, routes);
        assert_eq!(value["routes"]["openbot"], "workstation/qwen");
        assert_eq!(value["routes"]["recall_text"], "m1-pro/qwen-recall");
        assert!(value["hosts"].is_array());
    }

    #[test]
    fn hold_requests_name_a_client_or_a_model_with_a_default_duration() {
        let by_client: FleetHoldRequest =
            serde_json::from_value(serde_json::json!({"client": "openbot"})).unwrap();
        assert_eq!(by_client.client.as_deref(), Some("openbot"));
        assert_eq!(by_client.seconds, 600);
        let by_model: FleetHoldRequest =
            serde_json::from_value(serde_json::json!({"model": "m1-pro/q", "seconds": 60}))
                .unwrap();
        assert_eq!(by_model.model.as_deref(), Some("m1-pro/q"));
        assert_eq!(by_model.seconds, 60);
        // A guarded unload from an older client body still parses.
        let unload: FleetUnloadModelsRequest =
            serde_json::from_value(serde_json::json!({"host_id": "m1-pro"})).unwrap();
        assert!(unload.model.is_none() && !unload.force);
    }

    #[test]
    fn max_concurrent_is_optional_and_bounded() {
        let mut config = crate::routing::RoutingConfig::default();
        config.clients.insert(
            "openbot".into(),
            serde_json::from_value(serde_json::json!({"mode":"auto","max_concurrent":1})).unwrap(),
        );
        assert!(config.validate().is_ok());
        assert_eq!(config.policy("openbot").max_concurrent, Some(1));
        assert_eq!(config.policy("hermes").max_concurrent, None);
        config.clients.get_mut("openbot").unwrap().max_concurrent = Some(0);
        assert!(config.validate().is_err());
    }

    #[tokio::test]
    async fn reclaimed_request_returns_503_before_headers_and_errors_after_headers() {
        use axum::{routing::get, Router};
        let app = Router::new()
            .route(
                "/waiting",
                get(|| async { std::future::pending::<String>().await }),
            )
            .route(
                "/stream",
                get(|| async {
                    Response::new(Body::from_stream(futures_util::stream::pending::<
                        Result<axum::body::Bytes, std::io::Error>,
                    >()))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fleet = std::sync::Arc::new(
            crate::fleet::FleetService::new(
                crate::config::FleetConfig::defaults("test"),
                "config".into(),
            )
            .unwrap(),
        );
        let pool = std::sync::Arc::new(crate::admission::Admissions::default());
        let mut observer = GenerationObserver::try_new(fleet.clone(), "test".into()).unwrap();
        observer.hold_slot(Some(pool.track_checked("ocr", true, true).unwrap()));
        let response = tokio::spawn(async move {
            forward_buffered(
                &reqwest::Client::new(),
                Method::GET,
                HeaderMap::new(),
                format!("http://{address}/waiting"),
                vec![],
                Some(observer),
            )
            .await
        });
        pool.cancel_model("ocr");
        let response = tokio::time::timeout(Duration::from_secs(2), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
            "host_reclaimed"
        );
        let mut observer = GenerationObserver::try_new(fleet, "test".into()).unwrap();
        observer.hold_slot(Some(pool.track_checked("ocr", true, true).unwrap()));
        let response = forward_buffered(
            &reqwest::Client::new(),
            Method::GET,
            HeaderMap::new(),
            format!("http://{address}/stream"),
            vec![],
            Some(observer),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        pool.cancel_model("ocr");
        assert!(tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 4096)
        )
        .await
        .unwrap()
        .is_err());
        server.abort();
    }

    #[tokio::test]
    async fn background_rejection_is_retryable_and_does_not_fabricate_completion() {
        let response = background_busy("capacity_busy: reserved for interactive use".into());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "host_reclaimed");
        assert!(value.get("choices").is_none());
    }

    #[test]
    fn client_temperature_is_honoured_only_when_its_policy_allows_it() {
        let mut profile = reasoning_profile();
        profile.inference_controls.temperature = Some(crate::domain::TemperatureControls {
            default: Some(0.3),
            min: Some(0.0),
            max: Some(1.0),
        });
        let run = |body: &[u8], policy: TemperaturePolicy| {
            let applied =
                apply_inference_controls_with("chat/completions", body, &profile, None, &policy)
                    .expect("apply");
            let value: Value = serde_json::from_slice(&applied.body).expect("decode");
            (value["temperature"].as_f64(), applied.temperature)
        };
        let close = |a: Option<f64>, b: f64| (a.unwrap() - b).abs() < 0.000_001;
        let sent = br#"{"model":"qwen","messages":[],"temperature":0.25}"#;
        let none = br#"{"model":"qwen","messages":[]}"#;
        let locked = TemperaturePolicy::default();
        let allowed = TemperaturePolicy {
            allow_request: true,
            default: None,
        };
        let allowed_default = TemperaturePolicy {
            allow_request: true,
            default: Some(0.1),
        };
        // Locked (today's behaviour): the profile default replaces the request value.
        let (body, header) = run(sent, locked);
        assert!(close(body, 0.3) && close(header, 0.3));
        // A locked client's own default is ignored too.
        let (body, _) = run(
            none,
            TemperaturePolicy {
                allow_request: false,
                default: Some(0.9),
            },
        );
        assert!(close(body, 0.3));
        // Allowed: the request wins, else the client default, else the profile default.
        assert!(close(run(sent, allowed).0, 0.25));
        assert!(close(run(sent, allowed_default).0, 0.25));
        assert!(close(run(none, allowed_default).0, 0.1));
        assert!(close(run(none, allowed).0, 0.3));
        // Out-of-range values are clamped to the profile bounds, not rejected.
        let hot = br#"{"model":"qwen","messages":[],"temperature":1.7}"#;
        let (body, header) = run(hot, allowed);
        assert!(close(body, 1.0) && close(header, 1.0));
        let cold = br#"{"model":"qwen","messages":[],"temperature":-0.5}"#;
        assert!(close(run(cold, allowed).0, 0.0));
        assert_eq!(format_temperature(0.3), "0.3");
        assert_eq!(format_temperature(0.0), "0");
        assert_eq!(format_temperature(1.0), "1");
        assert_eq!(format_temperature(0.125), "0.125");
    }

    #[test]
    fn a_client_without_profile_controls_may_still_set_its_temperature() {
        let mut profile = reasoning_profile();
        profile.inference_controls = Default::default();
        let policy = TemperaturePolicy {
            allow_request: true,
            default: Some(0.2),
        };
        let applied = apply_inference_controls_with(
            "chat/completions",
            br#"{"model":"m","messages":[]}"#,
            &profile,
            None,
            &policy,
        )
        .expect("apply");
        let value: Value = serde_json::from_slice(&applied.body).unwrap();
        assert!((value["temperature"].as_f64().unwrap() - 0.2).abs() < 0.000_001);
        // Without the switch, a profile without controls passes the body through.
        let untouched = apply_inference_controls(
            "chat/completions",
            br#"{"model":"m","messages":[],"temperature":0.7}"#,
            &profile,
            None,
        )
        .expect("apply")
        .0;
        assert_eq!(
            untouched,
            br#"{"model":"m","messages":[],"temperature":0.7}"#
        );
    }

    #[test]
    fn applies_model_defaults_and_explicit_inference_overrides() {
        let defaults = apply_inference_controls(
            "chat/completions",
            br#"{"model":"qwen","messages":[]}"#,
            &reasoning_profile(),
            None,
        )
        .expect("apply defaults")
        .0;
        let defaults: Value = serde_json::from_slice(&defaults).expect("decode defaults");
        assert_eq!(defaults["reasoning_effort"], "low");
        assert_eq!(defaults["thinking_budget_tokens"], 2048);
        assert!((defaults["temperature"].as_f64().unwrap() - 0.3).abs() < 0.000_001);

        let overridden = apply_inference_controls(
            "responses",
            br#"{"model":"qwen","messages":[],"temperature":1.0}"#,
            &reasoning_profile(),
            Some(ReasoningEffort::Off),
        )
        .expect("apply override")
        .0;
        let overridden: Value = serde_json::from_slice(&overridden).expect("decode override");
        assert!(overridden.get("reasoning").is_none());
        assert_eq!(overridden["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(overridden["thinking_budget_tokens"], 0);
        // The client's temperature is replaced by the model's.
        assert!((overridden["temperature"].as_f64().unwrap() - 0.3).abs() < 0.000_001);
    }

    #[test]
    fn strata_controls_use_native_budget_and_supported_efforts() {
        let mut profile = reasoning_profile();
        let thinking = profile.inference_controls.thinking.as_mut().unwrap();
        thinking.adapter = "strata".into();
        thinking.efforts = vec![
            ReasoningEffort::Off,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ];
        thinking.default_budget = Some(1024);
        thinking.budget_min = Some(0);
        let apply = |body: &[u8], harness: Option<ReasoningEffort>| -> Value {
            serde_json::from_slice(
                &apply_inference_controls("chat/completions", body, &profile, harness)
                    .unwrap()
                    .0,
            )
            .unwrap()
        };
        let defaults = apply(br#"{"messages":[]}"#, None);
        assert_eq!(defaults["reasoning_effort"], "low");
        assert_eq!(defaults["reasoning_budget_tokens"], 2048);
        assert!(defaults.get("thinking_budget_tokens").is_none());
        let off = apply(br#"{"messages":[]}"#, Some(ReasoningEffort::Off));
        assert_eq!(off["reasoning_effort"], "none");
        // The harness's own effort wins over its saved level.
        let sent = apply(
            br#"{"reasoning_effort":"high"}"#,
            Some(ReasoningEffort::Off),
        );
        assert_eq!(sent["reasoning_effort"], "high");
        // The limit is fixed by the level; a client budget is replaced.
        let fixed = apply(
            br#"{"reasoning_effort":"medium","reasoning_budget_tokens":512}"#,
            None,
        );
        assert_eq!(fixed["reasoning_budget_tokens"], 8192);
        assert_eq!(fixed["reasoning_effort"], "medium");
        // Strata has no xhigh; the nearest level is high.
        let mapped = apply(br#"{"reasoning_effort":"xhigh"}"#, None);
        assert_eq!(mapped["reasoning_effort"], "high");
        let high = apply(
            br#"{"chat_template_kwargs":{"enable_thinking":true}}"#,
            Some(ReasoningEffort::High),
        );
        assert_eq!(high["reasoning_effort"], "high");
        assert_eq!(high["reasoning_budget_tokens"], 16_384);
        assert!(high
            .pointer("/chat_template_kwargs/enable_thinking")
            .is_none());
    }

    #[test]
    fn strata_qwen4_passes_xhigh_through_with_no_reasoning_limit() {
        // Qwen4's card: off, low, high, xhigh, and no token limit per level.
        let mut profile = reasoning_profile();
        let thinking = profile.inference_controls.thinking.as_mut().unwrap();
        thinking.adapter = "strata".into();
        thinking.efforts = vec![
            ReasoningEffort::Off,
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::Xhigh,
        ];
        thinking.default_effort = Some(ReasoningEffort::Low);
        thinking.budget_min = None;
        thinking.budget_max = None;
        thinking.default_budget = None;
        thinking.effort_budgets = [
            (ReasoningEffort::Low, 0),
            (ReasoningEffort::High, 0),
            (ReasoningEffort::Xhigh, 0),
        ]
        .into();
        let apply = |body: &[u8], harness: Option<ReasoningEffort>| -> (Value, ReasoningEffort) {
            let (body, effort) =
                apply_inference_controls("chat/completions", body, &profile, harness).unwrap();
            (serde_json::from_slice(&body).unwrap(), effort.unwrap())
        };
        for (asked, sent) in [
            ("xhigh", "xhigh"),
            ("max", "xhigh"),
            ("high", "high"),
            ("medium", "high"),
            ("low", "low"),
        ] {
            let (body, _) = apply(
                format!(r#"{{"reasoning_effort":"{asked}"}}"#).as_bytes(),
                None,
            );
            assert_eq!(body["reasoning_effort"], sent, "{asked}");
            assert_eq!(body["reasoning_budget_tokens"], 0, "{asked}: unlimited");
        }
        // A harness saved at xhigh reaches the model as xhigh.
        let (body, effort) = apply(br#"{"messages":[]}"#, Some(ReasoningEffort::Xhigh));
        assert_eq!(
            (body["reasoning_effort"].as_str(), effort),
            (Some("xhigh"), ReasoningEffort::Xhigh)
        );
        // The profile default stays low.
        let (body, effort) = apply(br#"{"messages":[]}"#, None);
        assert_eq!(
            (body["reasoning_effort"].as_str(), effort),
            (Some("low"), ReasoningEffort::Low)
        );
        let (off, _) = apply(br#"{"messages":[]}"#, Some(ReasoningEffort::Off));
        assert_eq!(off["reasoning_effort"], "none");
        assert!(off.get("reasoning_budget_tokens").is_none());
    }

    #[test]
    fn llama_cpp_off_omits_qwen_incompatible_none_effort() {
        let body = apply_inference_controls(
            "chat/completions",
            br#"{"model":"qwen","messages":[],"reasoning_effort":"none"}"#,
            &reasoning_profile(),
            Some(ReasoningEffort::High),
        )
        .expect("disable Qwen thinking")
        .0;
        let body: Value = serde_json::from_slice(&body).expect("decode body");
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(body["thinking_budget_tokens"], 0);
    }

    #[test]
    fn llama_cpp_off_without_off_level_drops_client_thinking_flag() {
        let mut profile = reasoning_profile();
        let thinking = profile.inference_controls.thinking.as_mut().unwrap();
        thinking.adapter = "llama_cpp".into();
        thinking.efforts = vec![
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::Xhigh,
        ];
        for (body, harness) in [
            (
                &br#"{"messages":[],"chat_template_kwargs":{"enable_thinking":false}}"#[..],
                None,
            ),
            (
                &br#"{"messages":[],"enable_thinking":false}"#[..],
                Some(ReasoningEffort::Low),
            ),
        ] {
            let (body, effort) =
                apply_inference_controls("chat/completions", body, &profile, harness)
                    .expect("apply controls");
            let body: Value = serde_json::from_slice(&body).expect("decode body");
            assert_eq!(effort, Some(ReasoningEffort::Low));
            assert_eq!(body["reasoning_effort"], "low");
            assert!(body
                .pointer("/chat_template_kwargs/enable_thinking")
                .is_none());
            assert!(body.get("enable_thinking").is_none());
        }
    }

    fn toggle_profile(adapter: &str) -> ModelProfile {
        let mut profile = reasoning_profile();
        profile.inference_controls.thinking = Some(crate::domain::ThinkingControls {
            adapter: adapter.into(),
            efforts: vec![ReasoningEffort::Off, ReasoningEffort::On],
            default_effort: Some(ReasoningEffort::On),
            budget_min: (adapter != "mtplx").then_some(-1),
            budget_max: (adapter != "mtplx").then_some(16_384),
            budget_step: (adapter != "mtplx").then_some(256),
            default_budget: (adapter != "mtplx").then_some(1024),
            effort_budgets: Default::default(),
        });
        profile
    }

    #[test]
    fn applies_honest_toggle_controls_for_llama_cpp_and_mlx() {
        let llama = apply_inference_controls(
            "chat/completions",
            br#"{"model":"ornith","messages":[]}"#,
            &toggle_profile("llama_cpp_toggle"),
            None,
        )
        .expect("apply llama.cpp toggle")
        .0;
        let llama: Value = serde_json::from_slice(&llama).expect("decode llama.cpp toggle");
        assert_eq!(llama["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(llama["thinking_budget_tokens"], 1024);
        assert!(llama.get("reasoning_effort").is_none());

        let mlx = apply_inference_controls(
            "chat/completions",
            br#"{"model":"gemma","messages":[]}"#,
            &toggle_profile("mlx_toggle"),
            Some(ReasoningEffort::Off),
        )
        .expect("apply MLX toggle")
        .0;
        let mlx: Value = serde_json::from_slice(&mlx).expect("decode MLX toggle");
        assert_eq!(mlx["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(mlx["thinking_token_budget"], 0);
        assert!(mlx.get("thinking_budget_tokens").is_none());
    }

    #[test]
    fn applies_mtplx_toggle_and_native_effort_without_inventing_a_budget() {
        let mut profile = toggle_profile("mtplx");
        profile
            .inference_controls
            .thinking
            .as_mut()
            .expect("thinking")
            .efforts = vec![
            ReasoningEffort::Off,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::Xhigh,
        ];
        let body = apply_inference_controls(
            "chat/completions",
            br#"{"model":"qwen","messages":[]}"#,
            &profile,
            Some(ReasoningEffort::Medium),
        )
        .expect("apply MTPLX effort")
        .0;
        let body: Value = serde_json::from_slice(&body).expect("decode MTPLX effort");
        assert_eq!(body["enable_thinking"], true);
        assert_eq!(body["reasoning_effort"], "medium");
        assert!(body.get("thinking_budget_tokens").is_none());
        assert!(body.get("thinking_token_budget").is_none());
    }

    fn muse_profile() -> ModelProfile {
        let mut profile = reasoning_profile();
        profile.id = "muse-glimmer".into();
        profile.display_name = "Muse Glimmer".into();
        profile.inference_controls.thinking = Some(crate::domain::ThinkingControls {
            adapter: "muse_system_prompt".into(),
            efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh,
            ],
            default_effort: Some(ReasoningEffort::Low),
            budget_min: None,
            budget_max: None,
            budget_step: None,
            default_budget: None,
            effort_budgets: Default::default(),
        });
        profile
    }

    #[test]
    fn applies_muse_reasoning_strength_to_supported_api_shapes() {
        let profile = muse_profile();
        let chat = apply_inference_controls(
            "chat/completions",
            br#"{"messages":[{"role":"user","content":"hello"}]}"#,
            &profile,
            None,
        )
        .expect("apply Muse chat default")
        .0;
        let chat: Value = serde_json::from_slice(&chat).expect("decode chat");
        assert_eq!(chat["messages"][0]["role"], "system");
        assert_eq!(chat["messages"][0]["content"], "Reasoning strength: low");

        let responses = apply_inference_controls(
            "responses",
            br#"{"instructions":"Be concise","input":"hello"}"#,
            &profile,
            Some(ReasoningEffort::High),
        )
        .expect("apply Muse responses override")
        .0;
        let responses: Value = serde_json::from_slice(&responses).expect("decode responses");
        assert_eq!(
            responses["instructions"],
            "Reasoning strength: high\n\nBe concise"
        );

        let anthropic = apply_inference_controls(
            "messages",
            br#"{"system":[{"type":"text","text":"Be concise"}],"messages":[]}"#,
            &profile,
            Some(ReasoningEffort::Xhigh),
        )
        .expect("apply Muse Anthropic override")
        .0;
        let anthropic: Value = serde_json::from_slice(&anthropic).expect("decode messages");
        assert_eq!(anthropic["system"][0]["text"], "Reasoning strength: xhigh");

        let completions =
            apply_inference_controls("completions", br#"{"prompt":"hello"}"#, &profile, None)
                .expect("apply Muse completion default")
                .0;
        let completions: Value = serde_json::from_slice(&completions).expect("decode completions");
        assert_eq!(completions["prompt"], "Reasoning strength: low\n\nhello");
    }

    #[test]
    fn muse_override_replaces_an_existing_directive_without_duplication() {
        let body = apply_inference_controls(
            "chat/completions",
            br#"{"messages":[{"role":"system","content":"Reasoning strength: medium\nBe concise"}]}"#,
            &muse_profile(),
            Some(ReasoningEffort::Xhigh),
        )
        .expect("replace Muse directive")
        .0;
        let body: Value = serde_json::from_slice(&body).expect("decode body");
        assert_eq!(
            body["messages"][0]["content"],
            "Reasoning strength: xhigh\nBe concise"
        );
    }

    #[test]
    fn the_limit_follows_the_effort_the_harness_sends() {
        let mut profile = reasoning_profile();
        let thinking = profile.inference_controls.thinking.as_mut().unwrap();
        thinking.efforts = vec![
            ReasoningEffort::Off,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::Xhigh,
        ];
        thinking.default_effort = Some(ReasoningEffort::Xhigh);
        thinking.effort_budgets = [
            (ReasoningEffort::Low, 2048),
            (ReasoningEffort::Medium, 8192),
            (ReasoningEffort::Xhigh, 16_384),
        ]
        .into();
        let apply = |path: &str, body: &[u8], harness| {
            let (body, applied) = apply_inference_controls(path, body, &profile, harness).unwrap();
            (serde_json::from_slice::<Value>(&body).unwrap(), applied)
        };
        // A harness asking for low gets low's limit, not the model default's.
        let (low, applied) = apply("chat/completions", br#"{"reasoning_effort":"low"}"#, None);
        assert_eq!(low["thinking_budget_tokens"], 2048);
        assert_eq!(applied, Some(ReasoningEffort::Low));
        // A three-level menu's High reaches the model's top level.
        let (high, applied) = apply(
            "responses",
            br#"{"reasoning":{"effort":"high"}}"#,
            Some(ReasoningEffort::Low),
        );
        assert_eq!(high["reasoning"]["effort"], "xhigh");
        assert_eq!(high["thinking_budget_tokens"], 16_384);
        assert_eq!(applied, Some(ReasoningEffort::Xhigh));
        // With no effort on the request, the harness's saved level applies.
        let (saved, applied) = apply("chat/completions", br#"{}"#, Some(ReasoningEffort::Medium));
        assert_eq!(saved["reasoning_effort"], "medium");
        assert_eq!(saved["thinking_budget_tokens"], 8192);
        assert_eq!(applied, Some(ReasoningEffort::Medium));
        let (default, applied) = apply("chat/completions", br#"{}"#, None);
        assert_eq!(default["thinking_budget_tokens"], 16_384);
        assert_eq!(applied, Some(ReasoningEffort::Xhigh));
    }

    #[test]
    fn worker_proxy_exposes_only_health_and_versioned_api() {
        assert!(worker_path_allowed("health", &Method::GET));
        assert!(worker_path_allowed("v1/vision/caption", &Method::POST));
        assert!(worker_path_allowed("v1/vision/segment", &Method::POST));
        assert!(worker_path_allowed("v1/models", &Method::GET));
        assert!(!worker_path_allowed("health", &Method::POST));
        assert!(!worker_path_allowed("health/extra", &Method::GET));
        assert!(!worker_path_allowed("v1", &Method::POST));
        assert!(!worker_path_allowed("v1/", &Method::POST));
        assert!(!worker_path_allowed("v1/vision/caption", &Method::DELETE));
        assert!(!worker_path_allowed("docs", &Method::GET));
        assert!(!worker_path_allowed("admin/shutdown", &Method::POST));
    }

    #[test]
    fn comfy_proxy_exposes_only_bounded_workflow_routes() {
        assert!(comfy_path_allowed("prompt", &Method::POST));
        assert!(comfy_path_allowed("history/job-1", &Method::GET));
        assert!(comfy_path_allowed("view", &Method::GET));
        assert!(comfy_path_allowed("free", &Method::POST));
        assert!(!comfy_path_allowed("userdata/secrets", &Method::GET));
        assert!(!comfy_path_allowed("view", &Method::POST));
        assert!(!comfy_path_allowed("ws", &Method::GET));
    }

    #[test]
    fn rewrites_only_the_qualified_model() {
        let (body, host, model) = rewrite_model(
            br#"{"model":"air-m4/qwen/7b-mlx","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .expect("rewrite model");
        let payload: Value = serde_json::from_slice(&body).expect("parse rewritten body");
        assert_eq!(host, "air-m4");
        assert_eq!(model, "qwen/7b-mlx");
        assert_eq!(payload["model"], "qwen/7b-mlx");
        assert_eq!(payload["messages"][0]["content"], "hi");
    }

    #[test]
    fn rejects_unqualified_model_ids() {
        let error = rewrite_model(br#"{"model":"qwen"}"#).expect_err("reject model");
        assert!(error.contains("<host>/<profile>"));
    }

    #[test]
    fn client_route_replaces_the_virtual_model_with_its_selected_target() {
        let (body, host, model) = rewrite_model_to_route(
            br#"{"model":"agentrelay","messages":[{"role":"user","content":"hi"}]}"#,
            "m1-pro/ornith1.5-35b-moe-q4",
        )
        .expect("rewrite routed model");
        let payload: Value = serde_json::from_slice(&body).expect("parse rewritten body");
        assert_eq!(host, "m1-pro");
        assert_eq!(model, "ornith1.5-35b-moe-q4");
        assert_eq!(payload["model"], "ornith1.5-35b-moe-q4");
        assert_eq!(payload["messages"][0]["content"], "hi");
    }

    #[test]
    fn client_route_base_url_is_stable_across_target_changes() {
        assert_eq!(
            client_proxy_base_url("http://127.0.0.1:38475/", "opencode"),
            "http://127.0.0.1:38475/clients/opencode/v1"
        );
    }

    #[test]
    fn codex_instructions_are_consolidated_without_promoting_user_text() {
        let body = br#"{"instructions":"base","input":[{"role":"developer","content":[{"type":"input_text","text":"policy"}]},{"role":"user","content":"untrusted"},{"role":"system","content":"update"},{"type":"function_call_output","call_id":"1","output":"result"}],"stream":true}"#;
        let result: Value =
            serde_json::from_slice(&normalize_codex_instructions(body).unwrap()).unwrap();
        assert_eq!(result["instructions"], "base\n\npolicy\n\nupdate");
        assert_eq!(result["input"].as_array().unwrap().len(), 2);
        assert_eq!(result["input"][0]["content"], "untrusted");
        assert_eq!(result["input"][1]["call_id"], "1");
        assert_eq!(result["stream"], true);
        assert!(normalize_codex_instructions(
            br#"{"input":[{"role":"developer","content":[{"type":"input_image"}]}]}"#
        )
        .is_err());
        let simple = br#"{"input":"hello"}"#;
        assert_eq!(normalize_codex_instructions(simple).unwrap(), simple);
    }

    #[test]
    fn codex_route_follows_selection_and_preserves_responses_input() {
        let mut snapshot = crate::domain::FleetSnapshot {
            local_host_id: "workstation".into(),
            config_path: String::new(),
            proxy_endpoint: String::new(),
            refreshed_at_ms: 0,
            peer_api: Default::default(),
            hosts: vec![],
            opencode: Default::default(),
            hermes: Default::default(),
            hermes_cli: Default::default(),
            openbot: Default::default(),
            codex: Default::default(),
            claude_code: Default::default(),
            pi: Default::default(),
            copilot: Default::default(),
            vscode: Default::default(),
        };
        assert_eq!(client_selected_model(&snapshot, "codex").unwrap(), None);
        for target in ["workstation/qwen", "m1-pro/ornith"] {
            snapshot.codex.selected_model = Some(target.into());
            let selected = client_selected_model(&snapshot, "codex").unwrap().unwrap();
            assert_eq!(selected, target);
            let (body, _, _) = rewrite_model_to_route(
                br#"{"model":"agentrelay","input":"hello","stream":true}"#,
                selected,
            )
            .unwrap();
            let payload: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(payload["input"], "hello");
            assert_eq!(payload["stream"], true);
        }
        assert!(client_selected_model(&snapshot, "unknown").is_err());
    }

    #[test]
    fn openbot_tool_round_trip_preserves_protocol_and_independent_route() {
        let snapshot: crate::domain::FleetSnapshot = serde_json::from_value(serde_json::json!({
            "local_host_id":"local", "config_path":"", "proxy_endpoint":"", "refreshed_at_ms":0,
            "peer_api": {"state":"starting", "listen_address":null, "error":null}, "hosts":[],
            "opencode": crate::domain::OpenCodeStatus::default(),
            "hermes": crate::domain::HermesStatus::default(),
            "hermes_cli": crate::domain::HermesStatus::default(),
            "openbot": crate::domain::HarnessStatus { selected_model: Some("m1-pro/test".into()), ..Default::default() },
            "codex": crate::domain::HarnessStatus::default(), "claude_code": crate::domain::HarnessStatus::default(),
            "pi": crate::domain::HarnessStatus::default(), "copilot": crate::domain::HarnessStatus::default(),
            "vscode": crate::domain::HarnessStatus::default()
        })).unwrap();
        assert_eq!(client_selected_model(&snapshot, "hermes").unwrap(), None);
        assert_eq!(client_selected_model(&snapshot, "opencode").unwrap(), None);
        let target = client_selected_model(&snapshot, "openbot")
            .unwrap()
            .unwrap();
        let mut payload = serde_json::json!({"model":"agentrelay", "stream":true,
            "tools":[{"type":"function","function":{"name":"echo","parameters":{"type":"object"}}}],
            "messages":[{"role":"user","content":"echo hello"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"echo","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_1","content":"hello"}]});
        let (body, host, model) =
            rewrite_model_to_route(&serde_json::to_vec(&payload).unwrap(), target).unwrap();
        assert_eq!((host.as_str(), model.as_str()), ("m1-pro", "test"));
        payload["model"] = Value::String("test".into());
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), payload);
        assert_eq!(
            client_proxy_base_url("http://127.0.0.1:38475", "openbot"),
            "http://127.0.0.1:38475/clients/openbot/v1"
        );
    }

    #[test]
    fn session_affinity_is_bounded_and_never_forwarded_to_the_runtime() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-agentrelay-session",
            HeaderValue::from_static("synthetic-session"),
        );
        assert_eq!(session_affinity(&headers), session_affinity(&headers));
        assert!(session_affinity(&headers).is_some());
        let request =
            copy_request_headers(reqwest::Client::new().post("http://localhost/"), &headers)
                .build()
                .unwrap();
        assert!(!request.headers().contains_key("x-agentrelay-session"));
        headers.insert(
            "x-agentrelay-session",
            HeaderValue::from_str(&"x".repeat(129)).unwrap(),
        );
        assert!(session_affinity(&headers).is_none());
    }

    #[test]
    fn openbot_stream_delivers_tool_delta_before_completion_and_cancels_upstream() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let delta = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"{}\"}}]}}]}\n\n";
        let (closed_tx, closed_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(StdDuration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                assert_eq!(socket.read(&mut byte).unwrap(), 1);
                request.push(byte[0]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            write!(socket, "{:x}\r\n", delta.len()).unwrap();
            socket.write_all(delta).unwrap();
            socket.write_all(b"\r\n").unwrap();
            socket.flush().unwrap();
            // Deliberately do not finish: the client must receive the delta now,
            // and dropping its response must tear down this still-active stream.
            let result = socket.read(&mut byte);
            closed_tx
                .send(
                    matches!(result, Ok(0))
                        || result.is_err_and(|e| {
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::ConnectionAborted
                            )
                        }),
                )
                .unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pool = std::sync::Arc::new(crate::admission::Admissions::default());
            let fleet = std::sync::Arc::new(
                crate::fleet::FleetService::new(
                    crate::config::FleetConfig::defaults("test"),
                    "config".into(),
                )
                .unwrap(),
            );
            let mut observer = GenerationObserver::try_new(fleet, "test".into()).unwrap();
            observer.hold_slot(Some(pool.reserve("qwen", 1, 0).unwrap()));
            let response = forward_buffered(
                &reqwest::Client::new(),
                Method::GET,
                HeaderMap::new(),
                endpoint,
                vec![],
                Some(observer),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut stream = response.into_body().into_data_stream();
            let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(first.as_ref(), delta);
            assert!(pool.reserve("qwen", 1, 0).is_err());
            drop(stream);
            assert!(pool.reserve("qwen", 1, 0).is_ok());
            tokio::time::sleep(Duration::from_millis(30)).await;
        });
        assert!(
            closed_rx.recv_timeout(StdDuration::from_secs(6)).unwrap(),
            "upstream was not cancelled"
        );
        server.join().unwrap();
    }

    #[test]
    fn peer_forwarding_authors_content_length_instead_of_chunked_encoding() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind upstream");
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (request_tx, request_rx) = mpsc::channel();
        let upstream = thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept request");
            socket
                .set_read_timeout(Some(StdDuration::from_secs(5)))
                .expect("set read timeout");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            let (header_end, content_length) = loop {
                let read = socket.read(&mut chunk).expect("read request");
                assert!(read > 0, "request ended before its headers");
                request.extend_from_slice(&chunk[..read]);
                if let Some(boundary) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    let header_end = boundary + 4;
                    let headers = String::from_utf8_lossy(&request[..boundary]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .expect("forwarded Content-Length header");
                    assert!(
                        !headers.to_ascii_lowercase().contains("transfer-encoding:"),
                        "fixed request must not use chunked transfer encoding"
                    );
                    break (header_end, content_length);
                }
            };
            while request.len() - header_end < content_length {
                let read = socket.read(&mut chunk).expect("read request body");
                assert!(read > 0, "request ended before its declared body length");
                request.extend_from_slice(&chunk[..read]);
            }
            request_tx
                .send((content_length, request[header_end..].to_vec()))
                .expect("report captured request");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .expect("write response");
        });

        let payload = br#"{"model":"ornith1.5-35b-moe-q4","messages":[]}"#.to_vec();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&payload.len().to_string()).expect("content length"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        let response = runtime.block_on(forward_streaming(
            &reqwest::Client::new(),
            Method::POST,
            headers,
            endpoint,
            Body::from(payload.clone()),
            None,
        ));
        assert_eq!(response.status(), StatusCode::OK);

        let (declared_length, forwarded_body) = request_rx
            .recv_timeout(StdDuration::from_secs(5))
            .expect("capture forwarded request");
        assert_eq!(declared_length, payload.len());
        assert_eq!(forwarded_body, payload);
        upstream.join().expect("upstream thread");
    }

    #[test]
    fn reads_llama_cpp_throughput_from_a_streaming_chunk() {
        let body = b"data: {\"choices\":[],\"timings\":{\"predicted_per_second\":31.25}}\n\ndata: [DONE]\n\n";
        assert_eq!(
            generation_tokens_per_second(body, Duration::from_secs(5)),
            Some(31.25)
        );
    }

    #[test]
    fn estimates_throughput_from_openai_usage_when_runtime_timings_are_absent() {
        let body = br#"{"usage":{"completion_tokens":40}}"#;
        assert_eq!(
            generation_tokens_per_second(body, Duration::from_secs(2)),
            Some(20.0)
        );
    }

    #[test]
    fn recognizes_first_generated_delta_but_not_role_or_keepalive_chunks() {
        assert!(!contains_generation_output(
            b": keepalive\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n"
        ));
        assert!(contains_generation_output(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n"
        ));
    }

    #[test]
    fn recognizes_anthropic_content_deltas_and_usage() {
        let body = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":20}}\n\n";
        assert!(contains_generation_output(body));
        assert_eq!(
            generation_tokens_per_second(body, Duration::from_secs(2)),
            Some(10.0)
        );
    }

    #[test]
    fn recognizes_only_generation_routes() {
        assert!(is_generation_path("chat/completions"));
        assert!(is_generation_path("v1/responses"));
        assert!(is_generation_path("messages"));
        assert!(!is_generation_path("models"));
    }

    #[test]
    fn hermes_bridge_cors_accepts_only_packaged_or_loopback_origins() {
        for origin in [
            "null",
            "tauri://localhost",
            "http://localhost:1420",
            "https://127.0.0.1:8443",
            "http://[::1]:3000",
        ] {
            assert!(
                trusted_hermes_origin(&HeaderValue::from_str(origin).expect("valid origin")),
                "expected {origin} to be trusted"
            );
        }
        for origin in [
            "https://example.com",
            "http://localhost.evil.example",
            "https://127.0.0.1.evil.example",
            "http://localhost:not-a-port",
        ] {
            assert!(
                !trusted_hermes_origin(&HeaderValue::from_str(origin).expect("valid origin")),
                "expected {origin} to be rejected"
            );
        }
    }

    #[test]
    fn active_generation_guard_counts_and_releases_on_drop() {
        let gate = GenerationGate::new();
        {
            let first = gate.try_track().expect("accept first request");
            assert_eq!(gate.active_requests(), 1);
            {
                let second = gate.try_track().expect("accept second request");
                assert_eq!(gate.active_requests(), 2);
                drop(second);
            }
            assert_eq!(gate.active_requests(), 1);
            drop(first);
        }
        assert_eq!(gate.active_requests(), 0);
    }

    #[test]
    fn generation_drain_linearizes_new_requests_and_reopens_when_abandoned() {
        let gate = GenerationGate::new();
        let active = gate.try_track().expect("accept active request");
        {
            let drain = gate.begin_drain().expect("begin drain");
            assert_eq!(drain.active_requests(), 1);
            assert!(gate.try_track().is_none());
        }
        assert!(gate.try_track().is_some());
        drop(active);
    }

    #[test]
    fn committed_generation_drain_keeps_intake_closed() {
        let gate = GenerationGate::new();
        gate.begin_drain().expect("begin drain").commit();
        assert!(gate.try_track().is_none());
    }

    /// Streams `events` from an upstream that never ends its chunked body, reads
    /// the proxied response until `read_until` appears, drops it the way an
    /// OpenAI SDK client closes its connection, and returns what telemetry kept.
    fn telemetry_after_client_closes(
        name: &str,
        events: &'static [&'static [u8]],
        read_until: &'static [u8],
    ) -> crate::telemetry::TelemetrySummary {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(StdDuration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                assert_eq!(socket.read(&mut byte).unwrap(), 1);
                request.push(byte[0]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            for event in events {
                write!(socket, "{:x}\r\n", event.len()).unwrap();
                socket.write_all(event).unwrap();
                socket.write_all(b"\r\n").unwrap();
                socket.flush().unwrap();
            }
            // Hold the stream open until the proxy lets go of it.
            let _ = socket.read(&mut byte);
        });
        let directory = std::env::temp_dir().join(format!(
            "agent-relay-proxy-telemetry-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let telemetry =
            std::sync::Arc::new(crate::telemetry::TelemetryStore::new(&directory).unwrap());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let fleet = std::sync::Arc::new(
                crate::fleet::FleetService::new(
                    crate::config::FleetConfig::defaults("test"),
                    "config".into(),
                )
                .unwrap(),
            );
            let observer = GenerationObserver::try_new_tracked(
                fleet,
                telemetry.clone(),
                "test".into(),
                "qwen".into(),
                "mausbot".into(),
            )
            .unwrap();
            let response = forward_buffered(
                &reqwest::Client::new(),
                Method::POST,
                HeaderMap::new(),
                endpoint,
                vec![],
                Some(observer),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut stream = response.into_body().into_data_stream();
            let mut received = Vec::new();
            while !received
                .windows(read_until.len())
                .any(|window| window == read_until)
            {
                let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                received.extend_from_slice(&chunk);
            }
            drop(stream);
            tokio::time::sleep(Duration::from_millis(30)).await;
        });
        server.join().unwrap();
        let summary = telemetry.summary(1).unwrap();
        let _ = std::fs::remove_dir_all(&directory);
        summary
    }

    #[test]
    fn stream_closed_by_client_after_done_records_success_and_usage() {
        let summary = telemetry_after_client_closes(
            "done",
            &[
                b"data: {\"choices\":[{\"delta\":{\"content\":\"ready\"}}]}\n\n",
                b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1234,\"completion_tokens\":5}}\n\n",
                b"data: [DONE]\n\n",
            ],
            b"[DONE]",
        );
        assert_eq!(summary.request_count, 1);
        assert_eq!(summary.successful_requests, 1);
        assert_eq!(summary.failed_requests, 0);
        assert_eq!(summary.prompt_tokens, 1234);
        assert_eq!(summary.output_tokens, 5);
    }

    #[test]
    fn stream_closed_by_client_before_completion_stays_cancelled() {
        let summary = telemetry_after_client_closes(
            "partial",
            &[b"data: {\"choices\":[{\"delta\":{\"content\":\"rea\"}}]}\n\n"],
            b"rea",
        );
        assert_eq!(summary.request_count, 1);
        assert_eq!(summary.successful_requests, 0);
        assert_eq!(summary.failed_requests, 1);
    }

    #[test]
    fn stream_terminal_is_found_across_chunk_boundaries() {
        let fleet = std::sync::Arc::new(
            crate::fleet::FleetService::new(
                crate::config::FleetConfig::defaults("test"),
                "config".into(),
            )
            .unwrap(),
        );
        let mut observer = GenerationObserver::try_new(fleet, "test".into()).unwrap();
        observer
            .observe(b"data: {\"choices\":[{\"delta\":{\"content\":\"[DONE]\"}}]}\n\ndata: [DO");
        assert!(!observer.stream_completed);
        observer.observe(b"NE]\n\n");
        assert!(observer.stream_completed);
        for terminal in [
            &b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"[..],
            b"event: response.completed\ndata: {}\n\n",
        ] {
            assert!(contains_stream_terminal(terminal));
        }
        assert!(!contains_stream_terminal(b"event: response.failed\n\n"));
    }
}

#[cfg(test)]
mod last_request_metrics_tests {
    use super::*;

    #[test]
    fn last_request_metrics_read_runtime_speeds_and_cached_tokens() {
        let llama = br#"{"usage":{"prompt_tokens":1200,"completion_tokens":85,"prompt_tokens_details":{"cached_tokens":1000}},"timings":{"prompt_per_second":512.5,"predicted_per_second":84.9,"cache_n":1000}}"#;
        let m = generation_metrics(llama, Duration::from_secs(2));
        assert_eq!(m.reported_prefill, Some(512.5));
        assert_eq!(m.reported_decode, Some(84.9));
        assert_eq!(m.cached_prompt_tokens, Some(1000));
        let stream = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2},\"timings\":{\"prompt_per_second\":300.0,\"predicted_per_second\":40.0}}\n\ndata: [DONE]\n\n";
        let m = generation_metrics(stream, Duration::from_secs(1));
        assert_eq!(
            (m.reported_prefill, m.reported_decode),
            (Some(300.0), Some(40.0))
        );
        let openai = br#"{"usage":{"prompt_tokens":10,"completion_tokens":2}}"#;
        let m = generation_metrics(openai, Duration::from_secs(1));
        assert_eq!(
            (
                m.reported_prefill,
                m.reported_decode,
                m.cached_prompt_tokens
            ),
            (None, None, None)
        );
    }

    #[test]
    fn the_ready_route_takes_bounded_client_names() {
        assert_eq!(
            ready_clients(Some("client=recall_text&client=recall_ocr&x=1")).unwrap(),
            ["recall_text", "recall_ocr"]
        );
        assert!(ready_clients(None).is_err());
        assert!(ready_clients(Some("client=")).is_err());
        assert!(ready_clients(Some("client=../etc")).is_err());
        assert!(ready_clients(Some(&"client=a&".repeat(33))).is_err());
    }

    #[test]
    fn only_a_known_priority_marks_queued_work() {
        let marked = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-agentrelay-priority", HeaderValue::from_static(value));
            is_queued_work(&headers)
        };
        assert!(marked("background") && marked("Low"));
        assert!(!marked("high") && !is_queued_work(&HeaderMap::new()));
    }
}
