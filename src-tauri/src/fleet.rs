use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    config::{FleetConfig, HostConfig, CONFIG_FILE_NAME},
    discovery,
    domain::{
        ConnectionState, ControlOutcome, FleetSnapshot, HarnessStatus, HermesStatus,
        HermesSyncState, HostStatus, LlamaSwapStatus, LoadModelRequest, ModelProfile,
        OpenCodeStatus, OpenCodeSyncState, PeerApiStatus, PeerStatusResponse, UnloadModelsRequest,
    },
    harness_setup::{HarnessSetupRequest, HarnessSetupStatus},
};

pub const PEER_LOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const PEER_UNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Peer protocol level: 3 slot reservations, 4 background reclaim, 5 holds and
/// model-guarded unload, 6 lends, 7 side models beside the chat model, 8 pins,
/// 9 queued work and making room for it, 10 replacing an idle model whoever loaded it.
pub const ROUTING_VERSION: u8 = 10;
/// Peers from this version replace an idle model whoever loaded it.
pub const SWAP_ROUTING_VERSION: u8 = 10;
/// First protocol level that saves a pinned model.
pub const PIN_ROUTING_VERSION: u8 = 8;
/// First protocol level that loads a side model without displacing the chat model.
pub const SIDE_MODEL_ROUTING_VERSION: u8 = 7;
/// Peers below this level ignore holds and the unload model guard.
pub const HOLD_ROUTING_VERSION: u8 = 5;
/// First protocol level that understands lends.
pub const LEND_ROUTING_VERSION: u8 = 6;
pub const PEER_HARNESS_TIMEOUT: Duration = Duration::from_secs(26 * 60);
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How long a peer that was online may miss status checks by timing out before it
/// counts as offline. A machine under full load can take seconds to answer.
const SLOW_PEER_GRACE: Duration = Duration::from_secs(10);
const MAX_CONTROL_RESPONSE_BYTES: usize = 1024 * 1024;

pub struct FleetService {
    config: FleetConfig,
    client: reqwest::Client,
    control_client: reqwest::Client,
    snapshot: RwLock<FleetSnapshot>,
    refresh_lock: tokio::sync::Mutex<()>,
    discovered_hosts: RwLock<Vec<HostConfig>>,
    discovered_hosts_path: PathBuf,
    last_discovery: Mutex<Option<Instant>>,
    /// When each peer's current run of timed-out status checks began.
    slow_since: Mutex<HashMap<String, Instant>>,
    /// Tailnet name -> Tailscale IPv4, refreshed with discovery.
    tailscale_names: RwLock<HashMap<String, std::net::Ipv4Addr>>,
    throughput_history: Mutex<HashMap<String, VecDeque<ThroughputSample>>>,
    route_choices: Mutex<HashMap<String, String>>,
    pub(crate) admissions: Arc<crate::admission::Admissions>,
    pub(crate) routing_waiting: Arc<crate::admission::Waiting>,
    pub(crate) client_limits: Arc<crate::admission::ClientLimits>,
    session_choices: Mutex<HashMap<(String, u64), (String, Instant)>>,
    pub(crate) last_requests: crate::last_request::LastRequests,
}

#[derive(Clone, Copy, Debug)]
struct ThroughputSample {
    started: Instant,
    finished: Instant,
    tokens_per_second: f32,
}

const MAX_THROUGHPUT_SAMPLES_PER_HOST: usize = 64;

impl FleetService {
    pub(crate) fn route_choices(&self) -> HashMap<String, String> {
        self.route_choices
            .lock()
            .expect("route choices poisoned")
            .clone()
    }

    #[cfg(any(windows, test))]
    pub(crate) fn update_local_gpu_activity(&self, activity: crate::gpu_activity::GpuActivity) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        let local_id = snapshot.local_host_id.clone();
        if let Some(local) = snapshot.hosts.iter_mut().find(|h| h.id == local_id) {
            local.gpu_activity = Some(activity);
        }
    }

    pub(crate) fn note_route_choice(&self, client: &str, model: &str) {
        // Bounded names only; Auto routing already required a configured policy.
        if crate::routing::is_builtin_client(client) || crate::routing::is_valid_client_name(client)
        {
            self.route_choices
                .lock()
                .expect("route choices poisoned")
                .insert(client.into(), model.into());
        }
    }
    pub(crate) fn session_route(&self, client: &str, key: Option<u64>) -> Option<String> {
        let key = key?;
        let mut choices = self
            .session_choices
            .lock()
            .expect("session routes poisoned");
        choices.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(1800));
        choices
            .get(&(client.into(), key))
            .map(|(model, _)| model.clone())
    }

    pub(crate) fn note_session_route(&self, client: &str, key: Option<u64>, model: &str) {
        let Some(key) = key else {
            return;
        };
        let mut choices = self
            .session_choices
            .lock()
            .expect("session routes poisoned");
        if choices.len() >= 256 {
            if let Some(oldest) = choices
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            {
                choices.remove(&oldest);
            }
        }
        choices.insert((client.into(), key), (model.into(), Instant::now()));
    }

    pub(crate) fn routing_config(&self) -> Result<crate::routing::RoutingConfig, String> {
        crate::config::read_config(std::path::Path::new(&self.snapshot().config_path))
            .map(|c| c.routing)
    }

    pub(crate) fn set_local_available(&self, available: bool) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == self.config.local_host_id)
        {
            local.available = available;
        }
    }

    pub(crate) fn set_local_selected_model(&self, model_id: &str) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == self.config.local_host_id)
        {
            local.selected_model_id = Some(model_id.to_owned());
        }
    }

    pub(crate) fn set_local_pinned_model(&self, model_id: Option<&str>) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == self.config.local_host_id)
        {
            local.pinned_model_id = model_id.map(str::to_owned);
        }
    }

    pub(crate) async fn request_peer_pin(
        &self,
        host_id: &str,
        model_id: Option<&str>,
    ) -> Result<(), String> {
        let snapshot = self.snapshot();
        let host = snapshot
            .hosts
            .iter()
            .find(|h| h.id == host_id)
            .ok_or_else(|| format!("{host_id} is not in the fleet"))?;
        if host.routing_version < PIN_ROUTING_VERSION {
            return Err(format!(
                "{} needs a newer Agent Relay to pin a model",
                host.display_name
            ));
        }
        let response = self
            .control_client
            .post(self.peer_control_endpoint(host_id, "pin")?)
            .json(&serde_json::json!({"model_id": model_id}))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!("Could not change the pin: {}", response.status()));
        }
        self.refresh().await;
        Ok(())
    }

    /// Off overrides everything: the machine serves no request, named or Auto. Its
    /// owner can still load and unload models there by hand.
    pub(crate) fn require_local_available(&self) -> Result<(), String> {
        if self.local_peer_status().available {
            Ok(())
        } else {
            Err("This machine is Off. Turn it on in Agent Relay.".into())
        }
    }

    pub(crate) async fn request_peer_availability(
        &self,
        host_id: &str,
        available: bool,
    ) -> Result<(), String> {
        let endpoint = self.peer_control_endpoint(host_id, "availability")?;
        self.control_client
            .post(endpoint)
            .json(&serde_json::json!({"available": available}))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| {
                format!("Could not change machine availability (requires Agent Relay v2): {e}")
            })?;
        self.refresh().await;
        Ok(())
    }

    pub(crate) async fn reserve_peer_auto(
        &self,
        host_id: &str,
        model_id: &str,
        priority: crate::admission::AutoPriority,
    ) -> Result<String, String> {
        let mut response = self
            .control_client
            .post(self.peer_control_endpoint(host_id, "reserve-auto")?)
            .json(&serde_json::json!({
                "model_id": model_id,
                "queued": priority.queued,
                "make_room": priority.make_room,
            }))
            .timeout(PEER_LOAD_TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                // Nothing was sent yet, so the caller may try again shortly.
                if e.is_connect() && e.is_timeout() {
                    "capacity_busy: the machine is slow to answer".into()
                } else {
                    e.to_string()
                }
            })?;
        let success = response.status().is_success();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            if bytes.len() + chunk.len() > 4096 {
                return Err("Peer reservation response too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if !success {
            return Err(String::from_utf8_lossy(&bytes).chars().take(512).collect());
        }
        let data: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let token = data["reservation"]
            .as_str()
            .ok_or("Peer did not return a reservation")?;
        uuid::Uuid::parse_str(token).map_err(|_| "Peer returned an invalid reservation")?;
        Ok(token.into())
    }

    /// Ask a peer to load an Auto model now, under its own Auto admission rules.
    pub(crate) async fn prepare_peer_auto(
        &self,
        host_id: &str,
        model_id: &str,
    ) -> Result<(), String> {
        self.control_client
            .post(self.peer_control_endpoint(host_id, "prepare-auto")?)
            .json(&serde_json::json!({"model_id": model_id}))
            .timeout(PEER_LOAD_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub(crate) async fn release_peer_auto(&self, host: &str, token: &str) {
        if let Ok(endpoint) = self.peer_control_endpoint(host, "release-auto") {
            let _ = self
                .control_client
                .post(endpoint)
                .json(&serde_json::json!({"reservation":token}))
                .timeout(Duration::from_secs(3))
                .send()
                .await;
        }
    }

    pub fn new(config: FleetConfig, config_dir: PathBuf) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(config.request_timeout_ms))
            .timeout(Duration::from_millis(config.request_timeout_ms))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| format!("failed to create peer HTTP client: {error}"))?;
        let control_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(config.request_timeout_ms))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| format!("failed to create peer control client: {error}"))?;
        let discovered_hosts = discovery::load(&config_dir)?;
        let hosts: Vec<HostStatus> = merged_host_configs(&config.hosts, &discovered_hosts)
            .iter()
            .map(|host| {
                let mut status = initial_host_status(host, &config.local_host_id);
                if host.id == config.local_host_id {
                    status.available = config.available;
                    status.selected_model_id = config.selected_model_id.clone();
                    status.pinned_model_id = config.pinned_model_id.clone();
                } else {
                    status.routing_version = 0;
                }
                status
            })
            .collect();

        let opencode = OpenCodeStatus {
            state: if config.opencode.enabled {
                OpenCodeSyncState::Pending
            } else {
                OpenCodeSyncState::Disabled
            },
            selected_model: config.opencode.selected_model.clone(),
            ..OpenCodeStatus::default()
        };
        let hermes = HermesStatus {
            state: if config.hermes.enabled {
                HermesSyncState::Pending
            } else {
                HermesSyncState::Disabled
            },
            selected_model: config.hermes.selected_model.clone(),
            ..HermesStatus::default()
        };
        let hermes_cli = HermesStatus {
            state: if config.hermes.enabled {
                HermesSyncState::Pending
            } else {
                HermesSyncState::Disabled
            },
            selected_model: config.hermes.selected_cli_model.clone(),
            ..HermesStatus::default()
        };

        Ok(Self {
            slow_since: Mutex::new(HashMap::new()),
            route_choices: Mutex::new(HashMap::new()),
            routing_waiting: Arc::default(),
            client_limits: Arc::default(),
            admissions: Arc::default(),
            session_choices: Mutex::default(),
            last_requests: Default::default(),
            snapshot: RwLock::new(FleetSnapshot {
                local_host_id: config.local_host_id.clone(),
                config_path: config_dir.join(CONFIG_FILE_NAME).display().to_string(),
                proxy_endpoint: format!("http://{}", config.fleet_proxy.listen_address),
                refreshed_at_ms: now_ms(),
                peer_api: PeerApiStatus::default(),
                hosts,
                opencode,
                hermes,
                hermes_cli,
                openbot: HarnessStatus {
                    selected_model: config.openbot.selected_model.clone(),
                    state: if config.openbot.selected_model.is_some() {
                        crate::domain::HarnessSyncState::Synced
                    } else {
                        crate::domain::HarnessSyncState::Pending
                    },
                    ..Default::default()
                },
                codex: HarnessStatus::default(),
                claude_code: HarnessStatus::default(),
                pi: HarnessStatus::default(),
                copilot: HarnessStatus::default(),
                vscode: HarnessStatus::default(),
            }),
            config,
            client,
            control_client,
            refresh_lock: tokio::sync::Mutex::new(()),
            discovered_hosts: RwLock::new(discovered_hosts),
            discovered_hosts_path: discovery::path(&config_dir),
            last_discovery: Mutex::new(None),
            tailscale_names: RwLock::new(HashMap::new()),
            throughput_history: Mutex::new(HashMap::new()),
        })
    }

    pub fn snapshot(&self) -> FleetSnapshot {
        let mut snapshot = self
            .snapshot
            .read()
            .expect("fleet snapshot poisoned")
            .clone();
        let mut models: Vec<String> =
            crate::config::read_config(std::path::Path::new(&snapshot.config_path))
                .map(|c| c.routing.reclaimable_models)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|id| {
                    id.split_once('/')
                        .filter(|(h, _)| *h == snapshot.local_host_id)
                        .map(|(_, m)| m.to_owned())
                })
                .collect();
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == snapshot.local_host_id)
        {
            models.extend(
                local
                    .models
                    .iter()
                    .filter(|m| {
                        m.priority == crate::domain::ProfilePriority::Background
                            && !m.is_independent_service()
                    })
                    .map(|m| m.id.clone()),
            );
            let lent = self
                .admissions
                .lent_models(local.loaded_model_id.as_deref());
            models.extend(lent.iter().cloned());
            models.sort();
            models.dedup();
            local.kv_cache = crate::kv_cache_outcome::read_all(&local.models);
            local.reclaim = self.admissions.snapshot(models);
            local.reclaim.auto_idle = self
                .admissions
                .auto_idle(local.loaded_model_id.as_deref(), local.active_requests);
            local.reclaim.swap_idle = self.admissions.swap_idle(local.loaded_model_id.as_deref());
            let worker_loaded = local
                .models
                .iter()
                .any(|m| Some(&m.id) == local.loaded_model_id.as_ref() && m.is_worker_service());
            local.reclaim.can_make_room = local.active_requests == 0
                && (!worker_loaded || local.reclaim.swap_idle)
                && self.admissions.quiet_for_lend()
                && local.loaded_model_id.as_deref().is_some_and(|id| {
                    self.admissions.held_until(id).is_none()
                        && !self.admissions.model_or_reclaim_busy(id)
                });
            local.reclaim.lent_models = lent;
            local.reclaim.lent_until_ms = self.admissions.lent_until().map(|until| {
                now_ms()
                    + until
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as u64
            });
            local.reclaim.held_until_ms = local
                .loaded_model_id
                .as_deref()
                .and_then(|id| self.admissions.held_until(id))
                .map(|until| {
                    now_ms()
                        + until
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis() as u64
                });
            // A resident foreground model blocks background work, unless Auto
            // loaded it and it has been idle for the swap grace period.
            local.reclaim.reserved |= !local.reclaim.models.is_empty()
                && !local.reclaim.auto_idle
                && local.loaded_model_id.as_ref().is_some_and(|id| {
                    !local.reclaim.models.contains(id)
                        && !local
                            .models
                            .iter()
                            .any(|m| &m.id == id && m.is_independent_service())
                });
        }
        snapshot
    }

    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.config.poll_interval_seconds.max(1))
    }

    pub fn adaptive_poll_interval(&self, control_surface_visible: bool) -> Duration {
        let snapshot = self.snapshot();
        let fleet_active = snapshot
            .hosts
            .iter()
            .any(|host| host.loaded_model_id.is_some() || host.active_requests > 0)
            // Settle quickly whether a slow peer is really gone.
            || !self.slow_since.lock().expect("slow peers poisoned").is_empty();
        adaptive_poll_interval(self.poll_interval(), fleet_active, control_surface_visible)
    }

    pub fn local_runtime_active(&self) -> bool {
        let snapshot = self.snapshot();
        snapshot
            .hosts
            .iter()
            .find(|host| host.id == snapshot.local_host_id)
            .is_some_and(|host| host.loaded_model_id.is_some() || host.active_requests > 0)
    }

    pub fn peer_api_port(&self) -> u16 {
        self.config.peer_api_port
    }

    pub fn local_host_id(&self) -> &str {
        &self.config.local_host_id
    }

    pub fn is_local_host(&self, host_id: &str) -> bool {
        host_id == self.config.local_host_id
    }

    pub fn peer_control_endpoint(&self, host_id: &str, action: &str) -> Result<String, String> {
        let host = self
            .host_config(host_id)
            .ok_or_else(|| format!("unknown fleet host: {host_id}"))?;
        Ok(format!(
            "http://{}:{}/api/v1/control/{action}",
            self.peer_address(&host),
            self.config.peer_api_port
        ))
    }

    pub fn peer_proxy_endpoint(
        &self,
        host_id: &str,
        path_and_query: &str,
    ) -> Result<String, String> {
        let host = self
            .host_config(host_id)
            .ok_or_else(|| format!("unknown fleet host: {host_id}"))?;
        Ok(format!(
            "http://{}:{}/api/v1/proxy/{}",
            self.peer_address(&host),
            self.config.peer_api_port,
            path_and_query
        ))
    }

    pub fn peer_comfy_endpoint(
        &self,
        host_id: &str,
        model_id: &str,
        path_and_query: &str,
    ) -> Result<String, String> {
        let host = self
            .host_config(host_id)
            .ok_or_else(|| format!("unknown fleet host: {host_id}"))?;
        Ok(format!(
            "http://{}:{}/api/v1/comfy/{}/{}",
            self.peer_address(&host),
            self.config.peer_api_port,
            urlencoding::encode(model_id),
            path_and_query.trim_start_matches('/')
        ))
    }

    pub fn peer_worker_endpoint(
        &self,
        host_id: &str,
        model_id: &str,
        path_and_query: &str,
    ) -> Result<String, String> {
        let host = self
            .host_config(host_id)
            .ok_or_else(|| format!("unknown fleet host: {host_id}"))?;
        Ok(format!(
            "http://{}:{}/api/v1/worker/{}/{}",
            self.peer_address(&host),
            self.config.peer_api_port,
            urlencoding::encode(model_id),
            path_and_query.trim_start_matches('/')
        ))
    }

    pub fn peer_voice_endpoint(
        &self,
        host_id: &str,
        model_id: &str,
        action: &str,
    ) -> Result<String, String> {
        let host = self
            .host_config(host_id)
            .ok_or_else(|| format!("unknown fleet host: {host_id}"))?;
        Ok(format!(
            "http://{}:{}/api/v1/voice/{}/{}",
            self.peer_address(&host),
            self.config.peer_api_port,
            urlencoding::encode(model_id),
            action
        ))
    }

    fn peer_harness_setup_endpoint(&self, host_id: &str, path: &str) -> Result<String, String> {
        let host = self
            .host_config(host_id)
            .ok_or_else(|| format!("unknown fleet host: {host_id}"))?;
        Ok(format!(
            "http://{}:{}/api/v1/{path}",
            self.peer_address(&host),
            self.config.peer_api_port
        ))
    }

    pub fn proxy_listen_address(&self) -> &str {
        &self.config.fleet_proxy.listen_address
    }

    /// Forward a hold action (`hold`, `hold-renew`, `hold-release`) to a peer.
    /// Returns the peer's HTTP status and JSON body (empty object for 204).
    pub async fn request_peer_hold<T: serde::Serialize + ?Sized>(
        &self,
        host_id: &str,
        action: &str,
        request: &T,
    ) -> Result<(u16, serde_json::Value), String> {
        let endpoint = self.peer_control_endpoint(host_id, action)?;
        let operation = async {
            let response = self
                .control_client
                .post(endpoint)
                .json(request)
                .send()
                .await
                .map_err(|error| format!("failed to contact {host_id}: {error}"))?;
            let status = response.status().as_u16();
            let body = response.bytes().await.map_err(|e| e.to_string())?;
            if body.len() > MAX_CONTROL_RESPONSE_BYTES {
                return Err(format!("{host_id} sent an oversized hold response"));
            }
            let value = if body.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_slice(&body)
                    .map_err(|e| format!("invalid hold response from {host_id}: {e}"))?
            };
            Ok((status, value))
        };
        tokio::time::timeout(PEER_UNLOAD_TIMEOUT, operation)
            .await
            .map_err(|_| format!("timed out waiting for {host_id} to {action}"))?
    }

    pub async fn request_peer_load(
        &self,
        host_id: &str,
        request: &LoadModelRequest,
    ) -> Result<ControlOutcome, String> {
        self.send_peer_control(host_id, "load", request, PEER_LOAD_TIMEOUT)
            .await
    }

    pub async fn request_peer_unload(
        &self,
        host_id: &str,
        request: &UnloadModelsRequest,
    ) -> Result<ControlOutcome, String> {
        self.send_peer_control(host_id, "unload", request, PEER_UNLOAD_TIMEOUT)
            .await
    }

    pub async fn request_peer_reload(
        &self,
        host_id: &str,
        request: &LoadModelRequest,
    ) -> Result<ControlOutcome, String> {
        self.send_peer_control(host_id, "reload", request, PEER_LOAD_TIMEOUT)
            .await
    }

    pub async fn request_peer_harness_statuses(
        &self,
        host_id: &str,
    ) -> Result<Vec<HarnessSetupStatus>, String> {
        let endpoint = self.peer_harness_setup_endpoint(host_id, "harnesses")?;
        let response = self
            .control_client
            .get(endpoint)
            .timeout(PEER_UNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| format!("failed to inspect harnesses on {host_id}: {error}"))?;
        parse_peer_json(response, "harness status").await
    }

    pub async fn request_peer_harness_configure(
        &self,
        host_id: &str,
        request: &HarnessSetupRequest,
    ) -> Result<HarnessSetupStatus, String> {
        let endpoint = self.peer_harness_setup_endpoint(host_id, "harness/configure")?;
        let response = self
            .control_client
            .post(endpoint)
            .json(request)
            .timeout(PEER_HARNESS_TIMEOUT)
            .send()
            .await
            .map_err(|error| format!("failed to configure harness on {host_id}: {error}"))?;
        parse_peer_json(response, "harness configuration").await
    }

    pub async fn request_peer_opencode_sessions(
        &self,
        host_id: &str,
    ) -> Result<Vec<crate::opencode::OpenCodeSessionInfo>, String> {
        let endpoint = self.peer_harness_setup_endpoint(host_id, "harness/opencode/sessions")?;
        let response = self
            .control_client
            .get(endpoint)
            .timeout(PEER_UNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                format!("failed to inspect OpenCode sessions on {host_id}: {error}")
            })?;
        parse_peer_json(response, "OpenCode session inventory").await
    }

    async fn send_peer_control<T: serde::Serialize + ?Sized>(
        &self,
        host_id: &str,
        action: &str,
        request: &T,
        timeout: Duration,
    ) -> Result<ControlOutcome, String> {
        let endpoint = self.peer_control_endpoint(host_id, action)?;
        let operation = async {
            let response = self
                .control_client
                .post(endpoint)
                .json(request)
                .send()
                .await
                .map_err(|error| format!("failed to contact {host_id}: {error}"))?;
            parse_control_response(response).await
        };
        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|_| {
                format!(
                    "timed out waiting for {host_id} to {action} after {} seconds",
                    timeout.as_secs()
                )
            })?
    }

    pub fn local_peer_status(&self) -> PeerStatusResponse {
        let snapshot = self.snapshot();
        let local = snapshot
            .hosts
            .iter()
            .find(|host| host.id == snapshot.local_host_id);

        PeerStatusResponse {
            gpu_activity: local.and_then(|h| h.gpu_activity.clone()),
            available: local.is_some_and(|h| h.available),
            routing_version: ROUTING_VERSION,
            reclaim: local.map(|h| h.reclaim.clone()).unwrap_or_default(),
            kv_cache: local.map(|h| h.kv_cache.clone()).unwrap_or_default(),
            protocol: Some(crate::discovery::PEER_PROTOCOL.to_owned()),
            host_id: snapshot.local_host_id,
            display_name: local.map(|host| host.display_name.clone()),
            hardware: local.map(|host| host.hardware.clone()),
            models: local.map(|host| host.models.clone()).unwrap_or_default(),
            loaded_model_id: local.and_then(|host| host.loaded_model_id.clone()),
            loaded_models: local
                .map(|host| host.loaded_models.clone())
                .unwrap_or_default(),
            selected_model_id: local.and_then(|host| host.selected_model_id.clone()),
            pinned_model_id: local.and_then(|host| host.pinned_model_id.clone()),
            active_requests: local.map(|host| host.active_requests).unwrap_or_default(),
            memory_used_bytes: local.and_then(|host| host.memory_used_bytes),
            memory_total_bytes: local.and_then(|host| host.memory_total_bytes),
            memory_kind: local.and_then(|host| host.memory_kind.clone()),
            tokens_per_second: local.and_then(|host| host.tokens_per_second),
            aggregate_tokens_per_second: local.and_then(|host| host.aggregate_tokens_per_second),
            throughput_concurrency: local
                .map(|host| host.throughput_concurrency)
                .unwrap_or_default(),
            llama_swap: local
                .map(|host| host.llama_swap.clone())
                .unwrap_or_default(),
        }
    }

    pub fn update_local_runtime(
        &self,
        llama_swap: LlamaSwapStatus,
        models: Vec<ModelProfile>,
        loaded_model_id: Option<String>,
        active_requests: u32,
    ) {
        let model_changed = {
            let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
            let local_host_id = snapshot.local_host_id.clone();
            let mut model_changed = false;
            if let Some(local) = snapshot
                .hosts
                .iter_mut()
                .find(|host| host.id == local_host_id)
            {
                model_changed = local.loaded_model_id != loaded_model_id;
                if model_changed {
                    local.tokens_per_second = None;
                    local.aggregate_tokens_per_second = None;
                    local.throughput_concurrency = 0;
                }
                local.llama_swap = llama_swap;
                local.models = models;
                local.loaded_model_id = loaded_model_id;
                local.active_requests = active_requests;
                local.last_seen_at_ms = Some(now_ms());
            }
            snapshot.refreshed_at_ms = now_ms();
            model_changed
        };
        if model_changed {
            self.throughput_history
                .lock()
                .expect("throughput history poisoned")
                .remove(self.local_host_id());
        }
    }

    /// Every model llama-swap reports as loaded here, side models included.
    pub fn set_local_loaded_models(&self, loaded: Vec<String>) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        let local_host_id = snapshot.local_host_id.clone();
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|host| host.id == local_host_id)
        {
            local.loaded_models = loaded;
        }
    }

    pub fn update_llama_swap_status(&self, llama_swap: LlamaSwapStatus) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        let local_host_id = snapshot.local_host_id.clone();
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|host| host.id == local_host_id)
        {
            local.llama_swap = llama_swap;
            local.last_seen_at_ms = Some(now_ms());
        }
        snapshot.refreshed_at_ms = now_ms();
    }

    pub fn update_active_requests(&self, active_requests: u32) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        let local_host_id = snapshot.local_host_id.clone();
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|host| host.id == local_host_id)
        {
            local.active_requests = active_requests;
        }
        snapshot.refreshed_at_ms = now_ms();
    }

    pub fn record_generation_throughput(
        &self,
        host_id: &str,
        started: Instant,
        finished: Instant,
        tokens_per_second: f32,
    ) {
        if !tokens_per_second.is_finite() || tokens_per_second <= 0.0 {
            return;
        }
        let sample = ThroughputSample {
            started,
            finished,
            tokens_per_second,
        };
        let (aggregate, concurrency) = {
            let mut histories = self
                .throughput_history
                .lock()
                .expect("throughput history poisoned");
            let history = histories.entry(host_id.to_owned()).or_default();
            history.push_back(sample);
            while history.len() > MAX_THROUGHPUT_SAMPLES_PER_HOST {
                history.pop_front();
            }
            aggregate_overlapping_throughput(history, sample)
        };
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        if let Some(host) = snapshot.hosts.iter_mut().find(|host| host.id == host_id) {
            host.tokens_per_second = Some(tokens_per_second);
            host.aggregate_tokens_per_second = Some(aggregate);
            host.throughput_concurrency = concurrency;
        }
        snapshot.refreshed_at_ms = now_ms();
    }

    pub fn update_local_memory(&self, used_bytes: u64, total_bytes: u64, kind: String) {
        let mut snapshot = self.snapshot.write().expect("fleet snapshot poisoned");
        let local_host_id = snapshot.local_host_id.clone();
        if let Some(local) = snapshot
            .hosts
            .iter_mut()
            .find(|host| host.id == local_host_id)
        {
            local.memory_used_bytes = Some(used_bytes);
            local.memory_total_bytes = Some(total_bytes);
            local.memory_kind = Some(kind);
        }
        snapshot.refreshed_at_ms = now_ms();
    }

    pub fn update_opencode_status(&self, status: OpenCodeStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .opencode = status;
    }

    pub fn update_hermes_status(&self, status: HermesStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .hermes = status;
    }

    pub fn update_hermes_cli_status(&self, status: HermesStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .hermes_cli = status;
    }

    pub fn set_openbot_route(&self, target: Option<String>) -> Result<HarnessStatus, String> {
        let snapshot = self.snapshot();
        let directory = std::path::Path::new(&snapshot.config_path)
            .parent()
            .ok_or("Missing config directory")?;
        if let Some(ref target) = target {
            crate::config::set_openbot_model(directory, target.clone())?;
        } else {
            crate::config::clear_client_route(directory, "openbot")?;
        }
        let status = HarnessStatus {
            selected_model: target,
            state: crate::domain::HarnessSyncState::Synced,
            ..Default::default()
        };
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .openbot = status.clone();
        Ok(status)
    }

    pub fn update_codex_status(&self, status: HarnessStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .codex = status;
    }

    pub fn update_claude_code_status(&self, status: HarnessStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .claude_code = status;
    }

    pub fn update_pi_status(&self, status: HarnessStatus) {
        self.snapshot.write().expect("fleet snapshot poisoned").pi = status;
    }

    pub fn update_copilot_status(&self, status: HarnessStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .copilot = status;
    }

    pub fn update_vscode_status(&self, status: HarnessStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .vscode = status;
    }

    pub fn update_peer_api_status(&self, status: PeerApiStatus) {
        self.snapshot
            .write()
            .expect("fleet snapshot poisoned")
            .peer_api = status;
    }

    pub async fn refresh(&self) -> FleetSnapshot {
        let _refresh_guard = self.refresh_lock.lock().await;
        self.refresh_discovery().await;
        let previous = self.snapshot();
        let hosts = self.host_configs();
        let peer_statuses = futures_util::future::join_all(
            hosts
                .iter()
                .filter(|host| host.id != self.config.local_host_id)
                .map(|host| self.poll_peer(host, &previous)),
        )
        .await;

        {
            let mut latest = self.snapshot.write().expect("fleet snapshot poisoned");
            merge_peer_refresh(
                &hosts,
                &self.config.local_host_id,
                &previous,
                &mut latest,
                peer_statuses,
            );
        }
        // snapshot() adds the local reclaim state; the raw stored copy lacks it.
        self.snapshot()
    }

    fn host_configs(&self) -> Vec<HostConfig> {
        merged_host_configs(
            &self.config.hosts,
            &self
                .discovered_hosts
                .read()
                .expect("discovered hosts poisoned"),
        )
    }

    /// Address used to reach a peer. Tailnet names resolve through Tailscale,
    /// because peer APIs bind only to Tailscale addresses and system DNS may
    /// return a LAN address for the same name.
    fn peer_address(&self, host: &HostConfig) -> String {
        discovery::resolve_peer_address(
            &host.address,
            &self
                .tailscale_names
                .read()
                .expect("tailscale names poisoned"),
        )
    }

    fn host_config(&self, host_id: &str) -> Option<HostConfig> {
        self.host_configs()
            .into_iter()
            .find(|host| host.id == host_id)
    }

    async fn refresh_discovery(&self) {
        let should_scan = {
            let mut last = self.last_discovery.lock().expect("last discovery poisoned");
            if last.is_some_and(|instant| instant.elapsed() < DISCOVERY_INTERVAL) {
                false
            } else {
                *last = Some(Instant::now());
                true
            }
        };
        if !should_scan {
            return;
        }
        let peers = match discovery::read_tailscale_peers().await {
            Ok(peers) => peers,
            Err(error) => {
                eprintln!("Agent Relay discovery unavailable: {error}");
                return;
            }
        };
        *self
            .tailscale_names
            .write()
            .expect("tailscale names poisoned") = discovery::tailscale_name_table(&peers);
        let discovered = discovery::scan(
            &self.client,
            self.config.peer_api_port,
            &self.config.local_host_id,
            peers,
        )
        .await;
        if discovered.is_empty() {
            return;
        }
        let manual_ids = self
            .config
            .hosts
            .iter()
            .map(|host| host.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let mut stored = self
            .discovered_hosts
            .write()
            .expect("discovered hosts poisoned");
        let mut changed = false;
        for host in discovered {
            if manual_ids.contains(host.id.as_str()) {
                continue;
            }
            match stored.iter_mut().find(|existing| existing.id == host.id) {
                Some(existing) if *existing != host => {
                    *existing = host;
                    changed = true;
                }
                None => {
                    stored.push(host);
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            stored.sort_by(|left, right| left.id.cmp(&right.id));
            if let Err(error) = discovery::persist(&self.discovered_hosts_path, &stored) {
                eprintln!("failed to persist discovered Agent Relay hosts: {error}");
            }
        }
    }

    async fn poll_peer(&self, host: &HostConfig, previous: &FleetSnapshot) -> HostStatus {
        let endpoint = format!(
            "http://{}:{}/api/v1/status?voice=true",
            self.peer_address(host),
            self.config.peer_api_port
        );
        let cached = previous.hosts.iter().find(|status| status.id == host.id);

        let answer = match self.client.get(&endpoint).send().await {
            Ok(response) => match response.error_for_status() {
                Ok(response) => response.json::<PeerStatusResponse>().await,
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        if let Some(status) = self.tolerate_slow_peer(cached, &answer) {
            return status;
        }
        match answer {
            Ok(peer) if peer.host_id == host.id => online_status(host, peer),
            Ok(peer) => offline_status(
                host,
                cached,
                format!("peer identified itself as {}", peer.host_id),
            ),
            Err(error) => offline_status(host, cached, format!("peer unavailable: {error}")),
        }
    }

    /// The last known status for an online peer whose check timed out, until its
    /// checks have been timing out for `SLOW_PEER_GRACE`. Other failures count at once.
    fn tolerate_slow_peer(
        &self,
        cached: Option<&HostStatus>,
        answer: &Result<PeerStatusResponse, reqwest::Error>,
    ) -> Option<HostStatus> {
        let cached = cached?;
        let mut slow = self.slow_since.lock().expect("slow peers poisoned");
        let timed_out = answer.as_ref().is_err_and(reqwest::Error::is_timeout);
        if !timed_out || cached.connection != ConnectionState::Online {
            slow.remove(&cached.id);
            return None;
        }
        let since = *slow.entry(cached.id.clone()).or_insert_with(Instant::now);
        if since.elapsed() >= SLOW_PEER_GRACE {
            slow.remove(&cached.id);
            return None;
        }
        let mut status = cached.clone();
        status.error = Some("slow to answer the last status check".into());
        Some(status)
    }
}

fn adaptive_poll_interval(
    active_interval: Duration,
    fleet_active: bool,
    control_surface_visible: bool,
) -> Duration {
    if fleet_active || control_surface_visible {
        active_interval
    } else {
        active_interval.max(IDLE_POLL_INTERVAL)
    }
}

async fn parse_control_response(response: reqwest::Response) -> Result<ControlOutcome, String> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read peer control response: {error}"))?;
    if body.len() > MAX_CONTROL_RESPONSE_BYTES {
        return Err(format!(
            "peer control response exceeded {MAX_CONTROL_RESPONSE_BYTES} bytes"
        ));
    }
    if status.is_success() || status == reqwest::StatusCode::CONFLICT {
        return serde_json::from_slice(&body)
            .map_err(|error| format!("invalid peer control response: {error}"));
    }
    let detail = String::from_utf8_lossy(&body);
    Err(format!("peer control request failed ({status}): {detail}"))
}

async fn parse_peer_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    operation: &str,
) -> Result<T, String> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read peer {operation} response: {error}"))?;
    if body.len() > MAX_CONTROL_RESPONSE_BYTES {
        return Err(format!(
            "peer {operation} response exceeded {MAX_CONTROL_RESPONSE_BYTES} bytes"
        ));
    }
    if !status.is_success() {
        let detail = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        return Err(format!("peer {operation} failed ({status}): {detail}"));
    }
    serde_json::from_slice(&body)
        .map_err(|error| format!("invalid peer {operation} response: {error}"))
}

pub type SharedFleetService = Arc<FleetService>;

fn initial_host_status(host: &HostConfig, local_host_id: &str) -> HostStatus {
    HostStatus {
        gpu_activity: None,
        available: true,
        routing_version: ROUTING_VERSION,
        reclaim: Default::default(),
        kv_cache: Default::default(),
        id: host.id.clone(),
        display_name: host.display_name.clone(),
        address: host.address.clone(),
        hardware: host.hardware.clone(),
        connection: if host.id == local_host_id {
            ConnectionState::Local
        } else {
            ConnectionState::Offline
        },
        models: Vec::new(),
        loaded_model_id: None,
        loaded_models: Vec::new(),
        selected_model_id: None,
        pinned_model_id: None,
        active_requests: 0,
        memory_used_bytes: None,
        memory_total_bytes: None,
        memory_kind: None,
        tokens_per_second: None,
        aggregate_tokens_per_second: None,
        throughput_concurrency: 0,
        last_seen_at_ms: (host.id == local_host_id).then(now_ms),
        error: None,
        llama_swap: LlamaSwapStatus::default(),
    }
}

fn online_status(host: &HostConfig, peer: PeerStatusResponse) -> HostStatus {
    HostStatus {
        gpu_activity: peer.gpu_activity,
        available: peer.available,
        routing_version: peer.routing_version,
        reclaim: peer.reclaim,
        kv_cache: peer.kv_cache,
        id: host.id.clone(),
        display_name: host.display_name.clone(),
        address: host.address.clone(),
        hardware: host.hardware.clone(),
        connection: ConnectionState::Online,
        models: peer.models,
        loaded_model_id: peer.loaded_model_id,
        loaded_models: peer.loaded_models,
        selected_model_id: peer.selected_model_id,
        pinned_model_id: peer.pinned_model_id,
        active_requests: peer.active_requests,
        memory_used_bytes: peer.memory_used_bytes,
        memory_total_bytes: peer.memory_total_bytes,
        memory_kind: peer.memory_kind,
        tokens_per_second: peer.tokens_per_second,
        aggregate_tokens_per_second: peer.aggregate_tokens_per_second,
        throughput_concurrency: peer.throughput_concurrency,
        last_seen_at_ms: Some(now_ms()),
        error: None,
        llama_swap: peer.llama_swap,
    }
}

fn offline_status(host: &HostConfig, cached: Option<&HostStatus>, error: String) -> HostStatus {
    let mut status = cached
        .cloned()
        .unwrap_or_else(|| initial_host_status(host, ""));
    status.connection = ConnectionState::Offline;
    status.error = Some(error);
    status
}

fn merge_peer_refresh(
    hosts: &[HostConfig],
    local_host_id: &str,
    baseline: &FleetSnapshot,
    latest: &mut FleetSnapshot,
    peer_statuses: Vec<HostStatus>,
) {
    let mut current = std::mem::take(&mut latest.hosts)
        .into_iter()
        .map(|host| (host.id.clone(), host))
        .collect::<HashMap<_, _>>();
    let mut peers = peer_statuses
        .into_iter()
        .map(|host| (host.id.clone(), host))
        .collect::<HashMap<_, _>>();

    latest.hosts = hosts
        .iter()
        .map(|host| {
            if host.id == local_host_id {
                let mut local = current
                    .remove(&host.id)
                    .unwrap_or_else(|| initial_host_status(host, local_host_id));
                local.connection = ConnectionState::Local;
                local.error = None;
                local.last_seen_at_ms = Some(now_ms());
                local
            } else {
                let mut refreshed = peers
                    .remove(&host.id)
                    .or_else(|| current.remove(&host.id))
                    .unwrap_or_else(|| initial_host_status(host, local_host_id));
                let baseline_host = baseline.hosts.iter().find(|current| current.id == host.id);
                let latest_host = current.get(&host.id);
                if peer_metrics_changed_while_refreshing(baseline_host, latest_host) {
                    if let Some(latest_host) = latest_host {
                        refreshed.tokens_per_second = latest_host.tokens_per_second;
                        refreshed.aggregate_tokens_per_second =
                            latest_host.aggregate_tokens_per_second;
                        refreshed.throughput_concurrency = latest_host.throughput_concurrency;
                    }
                }
                refreshed
            }
        })
        .collect();
    latest.refreshed_at_ms = now_ms();
}

fn merged_host_configs(manual: &[HostConfig], discovered: &[HostConfig]) -> Vec<HostConfig> {
    let mut hosts = manual.to_vec();
    let manual_ids = manual
        .iter()
        .map(|host| host.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    hosts.extend(
        discovered
            .iter()
            .filter(|host| !manual_ids.contains(host.id.as_str()))
            .cloned(),
    );
    hosts
}

fn peer_metrics_changed_while_refreshing(
    baseline: Option<&HostStatus>,
    latest: Option<&HostStatus>,
) -> bool {
    match (baseline, latest) {
        (Some(baseline), Some(latest)) => {
            baseline.tokens_per_second != latest.tokens_per_second
                || baseline.aggregate_tokens_per_second != latest.aggregate_tokens_per_second
                || baseline.throughput_concurrency != latest.throughput_concurrency
        }
        (None, Some(latest)) => {
            latest.tokens_per_second.is_some()
                || latest.aggregate_tokens_per_second.is_some()
                || latest.throughput_concurrency != 0
        }
        _ => false,
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn aggregate_overlapping_throughput(
    history: &VecDeque<ThroughputSample>,
    current: ThroughputSample,
) -> (f32, u32) {
    let overlapping = history
        .iter()
        .filter(|sample| sample.started < current.finished && sample.finished > current.started);
    overlapping.fold((0.0, 0), |(total, count), sample| {
        (total + sample.tokens_per_second, count + 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ModelProfile, ProfileCapability};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    fn host() -> HostConfig {
        HostConfig {
            id: "air-m4".into(),
            display_name: "Air-M4".into(),
            address: "air-m4".into(),
            hardware: "24 GB unified memory".into(),
        }
    }

    #[tokio::test]
    async fn status_refresh_reports_local_background_models() {
        let mut config = crate::config::FleetConfig::defaults("WORKSTATION");
        let local_id = config.local_host_id.clone();
        config.hosts.retain(|h| h.id == local_id);
        let directory =
            std::env::temp_dir().join(format!("relay-refresh-{}", uuid::Uuid::new_v4()));
        let fleet = FleetService::new(config, directory).unwrap();
        // No Tailscale scan in tests.
        *fleet.last_discovery.lock().unwrap() = Some(Instant::now());
        let local = fleet
            .snapshot()
            .hosts
            .into_iter()
            .find(|h| h.id == fleet.local_host_id())
            .unwrap();
        let ocr: ModelProfile = serde_json::from_value(serde_json::json!({
            "id":"ocr", "display_name":"OCR", "runtime":"llama.cpp", "priority":"background",
            "context_length":16384, "capabilities":["chat","vision_input"]
        }))
        .unwrap();
        fleet.update_local_runtime(local.llama_swap, vec![ocr], None, 0);
        let refreshed = fleet.refresh().await;
        let local = refreshed
            .hosts
            .iter()
            .find(|h| h.id == refreshed.local_host_id)
            .unwrap();
        assert_eq!(local.reclaim.models, ["ocr"]);
    }

    #[test]
    fn aggregates_only_requests_with_overlapping_generation_windows() {
        let base = Instant::now();
        let first = ThroughputSample {
            started: base,
            finished: base + Duration::from_secs(10),
            tokens_per_second: 20.0,
        };
        let separate = ThroughputSample {
            started: base + Duration::from_secs(20),
            finished: base + Duration::from_secs(25),
            tokens_per_second: 40.0,
        };
        let current = ThroughputSample {
            started: base + Duration::from_secs(5),
            finished: base + Duration::from_secs(12),
            tokens_per_second: 15.0,
        };
        let history = VecDeque::from([first, separate, current]);

        assert_eq!(
            aggregate_overlapping_throughput(&history, current),
            (35.0, 2)
        );
    }

    #[tokio::test]
    async fn slow_peer_stays_online_for_a_grace_period() {
        // Accepts connections (the listen backlog) and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = FleetConfig::defaults("test");
        let mut peer = host();
        peer.address = "127.0.0.1".into();
        config.peer_api_port = listener.local_addr().unwrap().port();
        config.request_timeout_ms = 100;
        config.hosts.push(peer.clone());
        let fleet = FleetService::new(config, PathBuf::from("config")).unwrap();
        let mut before = fleet.snapshot();
        let cached = before.hosts.iter_mut().find(|h| h.id == peer.id).unwrap();
        cached.connection = ConnectionState::Online;
        cached.last_seen_at_ms = Some(42);

        let slow = fleet.poll_peer(&peer, &before).await;
        assert_eq!(slow.connection, ConnectionState::Online);
        assert_eq!(slow.last_seen_at_ms, Some(42));
        assert!(slow.error.unwrap().contains("slow to answer"));
        assert_eq!(
            fleet.adaptive_poll_interval(false),
            fleet.poll_interval(),
            "a slow peer is checked again soon"
        );

        // Still silent once the grace period is over.
        *fleet.slow_since.lock().unwrap().get_mut(&peer.id).unwrap() =
            Instant::now() - SLOW_PEER_GRACE;
        let gone = fleet.poll_peer(&peer, &before).await;
        assert_eq!(gone.connection, ConnectionState::Offline);
        assert!(fleet.slow_since.lock().unwrap().is_empty());

        // An offline peer does not come back by timing out.
        let mut offline = before.clone();
        for h in &mut offline.hosts {
            h.connection = ConnectionState::Offline;
        }
        let still = fleet.poll_peer(&peer, &offline).await;
        assert_eq!(still.connection, ConnectionState::Offline);
    }

    #[tokio::test]
    async fn peer_that_refuses_the_connection_is_offline_at_once() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut config = FleetConfig::defaults("test");
        let mut peer = host();
        peer.address = "127.0.0.1".into();
        config.peer_api_port = port;
        config.request_timeout_ms = 5_000;
        config.hosts.push(peer.clone());
        let fleet = FleetService::new(config, PathBuf::from("config")).unwrap();
        let mut before = fleet.snapshot();
        for h in &mut before.hosts {
            h.connection = ConnectionState::Online;
        }
        let gone = fleet.poll_peer(&peer, &before).await;
        assert_eq!(gone.connection, ConnectionState::Offline);
    }

    #[test]
    fn offline_status_preserves_cached_catalog() {
        let mut cached = initial_host_status(&host(), "");
        cached.models.push(ModelProfile {
            priority: Default::default(),
            id: "qwen-mlx".into(),
            display_name: "Qwen MLX".into(),
            runtime: "mlx".into(),
            kind: Default::default(),
            capabilities: vec![ProfileCapability::Chat],
            lifecycle_adapter: "llama_swap".into(),
            resource_pool: "default".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: Default::default(),
        });
        cached.last_seen_at_ms = Some(42);

        let offline = offline_status(&host(), Some(&cached), "asleep".into());
        assert_eq!(offline.models, cached.models);
        assert_eq!(offline.last_seen_at_ms, Some(42));
        assert_eq!(offline.connection, ConnectionState::Offline);
    }

    #[test]
    fn session_affinity_is_separate_ephemeral_and_bounded() {
        let service =
            FleetService::new(FleetConfig::defaults("test"), PathBuf::from("config")).unwrap();
        service.note_session_route("openbot", Some(1), "m1/qwen");
        service.note_session_route("openbot", Some(2), "pc/qwen");
        assert_eq!(
            service.session_route("openbot", Some(1)).as_deref(),
            Some("m1/qwen")
        );
        assert_eq!(
            service.session_route("openbot", Some(2)).as_deref(),
            Some("pc/qwen")
        );
        assert!(service.session_route("hermes", Some(1)).is_none());
        assert!(service.session_route("openbot", None).is_none());
        service
            .session_choices
            .lock()
            .unwrap()
            .get_mut(&("openbot".into(), 1))
            .unwrap()
            .1 = Instant::now() - Duration::from_secs(1801);
        assert!(service.session_route("openbot", Some(1)).is_none());
        for key in 3..300 {
            service.note_session_route("openbot", Some(key), "m1/qwen");
        }
        assert_eq!(service.session_choices.lock().unwrap().len(), 256);
    }

    #[test]
    fn peer_refresh_merges_into_the_latest_local_and_connector_state() {
        let mut config = FleetConfig::defaults("GPU Workstation");
        config.hosts.push(host());
        let service = FleetService::new(config.clone(), PathBuf::from("config")).expect("service");
        let baseline = service.snapshot();
        let mut latest = baseline.clone();
        let local = latest
            .hosts
            .iter_mut()
            .find(|host| host.id == "gpu-workstation")
            .expect("local host");
        local.loaded_model_id = Some("new-local-model".into());
        local.active_requests = 2;
        local.tokens_per_second = Some(42.0);
        latest.hermes.selected_model = Some("gpu-workstation/new-local-model".into());

        let mut peer = initial_host_status(&host(), "gpu-workstation");
        peer.connection = ConnectionState::Online;
        peer.loaded_model_id = Some("remote-model".into());
        let remote = latest
            .hosts
            .iter_mut()
            .find(|host| host.id == "air-m4")
            .expect("remote host");
        remote.tokens_per_second = Some(99.0);
        remote.aggregate_tokens_per_second = Some(101.0);
        remote.throughput_concurrency = 3;

        merge_peer_refresh(
            &config.hosts,
            &config.local_host_id,
            &baseline,
            &mut latest,
            vec![peer],
        );

        let local = latest
            .hosts
            .iter()
            .find(|host| host.id == "gpu-workstation")
            .expect("local host");
        assert_eq!(local.loaded_model_id.as_deref(), Some("new-local-model"));
        assert_eq!(local.active_requests, 2);
        assert_eq!(local.tokens_per_second, Some(42.0));
        assert_eq!(
            latest.hermes.selected_model.as_deref(),
            Some("gpu-workstation/new-local-model")
        );
        assert_eq!(
            latest
                .hosts
                .iter()
                .find(|host| host.id == "air-m4")
                .and_then(|host| host.loaded_model_id.as_deref()),
            Some("remote-model")
        );
        let remote = latest
            .hosts
            .iter()
            .find(|host| host.id == "air-m4")
            .expect("remote host");
        assert_eq!(remote.tokens_per_second, Some(99.0));
        assert_eq!(remote.aggregate_tokens_per_second, Some(101.0));
        assert_eq!(remote.throughput_concurrency, 3);
    }

    #[test]
    fn peer_control_requests_have_action_specific_deadlines() {
        assert_eq!(PEER_LOAD_TIMEOUT, Duration::from_secs(600));
        assert_eq!(PEER_UNLOAD_TIMEOUT, Duration::from_secs(30));

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind stalled peer");
        let port = listener.local_addr().expect("peer address").port();
        thread::spawn(move || {
            let (mut connection, _) = listener.accept().expect("accept control request");
            let mut request = [0_u8; 4096];
            let _ = connection.read(&mut request).expect("read control request");
            connection
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n")
                .expect("write response headers");
            connection.flush().expect("flush response headers");
            thread::sleep(Duration::from_millis(250));
        });

        let mut config = FleetConfig::defaults("GPU Workstation");
        config.hosts.push(host());
        config.peer_api_port = port;
        config
            .hosts
            .iter_mut()
            .find(|host| host.id == "air-m4")
            .expect("remote host")
            .address = "127.0.0.1".into();
        let service = FleetService::new(config, PathBuf::from("config")).expect("service");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let error = runtime
            .block_on(service.send_peer_control(
                "air-m4",
                "unload",
                &UnloadModelsRequest::default(),
                Duration::from_millis(25),
            ))
            .expect_err("stalled peer must time out");
        assert!(
            error.contains("timed out waiting for air-m4 to unload"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn adaptive_polling_stays_responsive_only_when_needed() {
        let active = Duration::from_secs(5);
        assert_eq!(adaptive_poll_interval(active, true, false), active);
        assert_eq!(adaptive_poll_interval(active, false, true), active);
        assert_eq!(
            adaptive_poll_interval(active, false, false),
            Duration::from_secs(30)
        );
        assert_eq!(
            adaptive_poll_interval(Duration::from_secs(60), false, false),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn comfy_peer_endpoint_encodes_the_profile_segment() {
        let mut config = FleetConfig::defaults("GPU Workstation");
        config.hosts.push(host());
        let service = FleetService::new(config, PathBuf::from("config")).expect("service");
        assert_eq!(
            service
                .peer_comfy_endpoint("air-m4", "Comfy Workflow", "history/job-1?x=1")
                .expect("endpoint"),
            "http://air-m4:38473/api/v1/comfy/Comfy%20Workflow/history/job-1?x=1"
        );
    }

    #[test]
    fn peer_endpoints_use_the_tailscale_address_for_tailnet_names() {
        let mut config = FleetConfig::defaults("GPU Workstation");
        config.hosts.push(host());
        let service = FleetService::new(config, PathBuf::from("config")).expect("service");
        service
            .tailscale_names
            .write()
            .unwrap()
            .insert("air-m4".into(), "100.64.0.7".parse().unwrap());
        assert_eq!(
            service
                .peer_proxy_endpoint("air-m4", "v1/models")
                .expect("endpoint"),
            "http://100.64.0.7:38473/api/v1/proxy/v1/models"
        );
        assert_eq!(
            service
                .peer_control_endpoint("air-m4", "load")
                .expect("endpoint"),
            "http://100.64.0.7:38473/api/v1/control/load"
        );
    }
}
