use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Off,
    On,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ThinkingControls {
    pub adapter: String,
    #[serde(default)]
    pub efforts: Vec<ReasoningEffort>,
    #[serde(default)]
    pub default_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub budget_min: Option<i32>,
    #[serde(default)]
    pub budget_max: Option<i32>,
    #[serde(default)]
    pub budget_step: Option<u32>,
    #[serde(default)]
    pub default_budget: Option<i32>,
    /// Reasoning-token limit for each effort level. Levels not listed use
    /// `standard_effort_budget`, clipped to the model's budget range.
    #[serde(default)]
    pub effort_budgets: std::collections::BTreeMap<ReasoningEffort, i32>,
}

impl ReasoningEffort {
    /// Parse the effort spellings harnesses send (`none` means off).
    pub fn from_request(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "disabled" => Self::Off,
            "on" | "enabled" => Self::On,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" | "med" => Self::Medium,
            "high" => Self::High,
            "xhigh" | "x-high" | "extra_high" => Self::Xhigh,
            "max" => Self::Max,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    fn rank(self) -> Option<u8> {
        match self {
            Self::Off | Self::On => None,
            Self::Minimal => Some(0),
            Self::Low => Some(1),
            Self::Medium => Some(2),
            Self::High => Some(3),
            Self::Xhigh => Some(4),
            Self::Max => Some(5),
        }
    }
}

impl ThinkingControls {
    /// Map a requested effort onto a level this model supports. Graded levels
    /// go to the nearest supported level, ties going up, so a three-level
    /// harness menu reaches the top of every model (High is xhigh on Flash
    /// Next). Toggle models turn any graded level into On.
    pub fn resolve_effort(&self, requested: ReasoningEffort) -> ReasoningEffort {
        let supported = &self.efforts;
        if supported.is_empty() || supported.contains(&requested) {
            return requested;
        }
        let graded: Vec<ReasoningEffort> = supported
            .iter()
            .copied()
            .filter(|effort| effort.rank().is_some())
            .collect();
        match requested.rank() {
            Some(rank) if !graded.is_empty() => graded
                .into_iter()
                .min_by_key(|effort| {
                    let other = effort.rank().unwrap_or(0);
                    (rank.abs_diff(other), std::cmp::Reverse(other))
                })
                .unwrap_or(requested),
            Some(_) if supported.contains(&ReasoningEffort::On) => ReasoningEffort::On,
            // On for a graded model: the model's default level, else its top.
            None if requested == ReasoningEffort::On && !graded.is_empty() => self
                .default_effort
                .filter(|effort| effort.rank().is_some())
                .or_else(|| graded.iter().copied().max_by_key(|e| e.rank()))
                .unwrap_or(requested),
            // Off for a model that cannot disable thinking: its lowest level.
            None if requested == ReasoningEffort::Off => graded
                .iter()
                .copied()
                .min_by_key(|e| e.rank())
                .unwrap_or(requested),
            _ => self.default_effort.unwrap_or(requested),
        }
    }

    /// The fixed reasoning-token limit for an effort level, or `None` when the
    /// model has no request-level budget. Off is handled by each adapter.
    pub fn budget_for(&self, effort: Option<ReasoningEffort>) -> Option<i32> {
        let Some(effort) = effort else {
            return self.default_budget;
        };
        if effort == ReasoningEffort::Off {
            return None;
        }
        if let Some(budget) = self.effort_budgets.get(&effort) {
            return Some(*budget);
        }
        let (min, max) = (self.budget_min?, self.budget_max?);
        let unlimited = if self.adapter == "strata" {
            0
        } else if min < 0 {
            -1
        } else {
            max
        };
        Some(match effort {
            ReasoningEffort::Off => unreachable!(),
            ReasoningEffort::On => self.default_budget.unwrap_or(unlimited),
            ReasoningEffort::Minimal => 512.clamp(min.max(1), max),
            ReasoningEffort::Low => 2_048.clamp(min.max(1), max),
            ReasoningEffort::Medium => 8_192.clamp(min.max(1), max),
            ReasoningEffort::High => 16_384.clamp(min.max(1), max),
            ReasoningEffort::Xhigh | ReasoningEffort::Max => unlimited,
        })
    }
}

/// The sampling temperature is part of a model's profile, not a client setting.
/// Older profiles also carry a min/max/step range; only `default` is used.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct TemperatureControls {
    #[serde(default)]
    pub default: Option<f32>,
    /// Bounds for a temperature a client is allowed to send; values are clamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f32>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct InferenceControls {
    #[serde(default)]
    pub thinking: Option<ThinkingControls>,
    #[serde(default)]
    pub temperature: Option<TemperatureControls>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Local,
    Online,
    Offline,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LlamaSwapState {
    #[default]
    Unknown,
    Starting,
    Ready,
    Stopped,
    Error,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct LlamaSwapStatus {
    pub state: LlamaSwapState,
    pub version: String,
    pub endpoint: String,
    pub config_path: String,
    pub pid: Option<u32>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlState {
    Applied,
    Conflict,
    Noop,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ControlOutcome {
    pub state: ControlState,
    pub host_id: String,
    pub active_requests: u32,
    pub loaded_model_id: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LoadModelRequest {
    pub model_id: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub context_window: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UnloadModelsRequest {
    #[serde(default)]
    pub force: bool,
    /// Unload only when this profile is the loaded one (routing version 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Refuse a non-forced unload of a held model. Set by the management API
    /// for agents; tray and CLI controls leave it unset so humans always win.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub respect_holds: bool,
}

/// Keep a loaded model resident for a while (routing version 5).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HoldRequest {
    pub model: String,
    #[serde(default = "default_hold_seconds")]
    pub seconds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HoldRenewRequest {
    pub hold_id: String,
    #[serde(default = "default_hold_seconds")]
    pub seconds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HoldReleaseRequest {
    pub hold_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HoldGrant {
    pub hold_id: String,
    /// `host/model`, as in `x-agentrelay-model`.
    pub model: String,
    pub expires_at_ms: u64,
}

/// Unload an idle lender's model so `borrowers` may use this host for a while
/// (routing version 6).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LendRequest {
    pub model: String,
    /// Profiles on this host the borrower may load.
    pub borrowers: Vec<String>,
    #[serde(default = "default_hold_seconds")]
    pub seconds: u64,
    /// The borrower's own hold on `model`, replaced by the lend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LendRenewRequest {
    pub lend_id: String,
    #[serde(default = "default_hold_seconds")]
    pub seconds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LendReleaseRequest {
    pub lend_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LendGrant {
    pub lend_id: String,
    pub model: String,
    /// Whether the model's prompt cache can be restored on its next load.
    /// Only the grant itself reports it, not a renewal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    pub expires_at_ms: u64,
}

fn default_hold_seconds() -> u64 {
    600
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FleetLoadModelRequest {
    pub host_id: String,
    pub model_id: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub context_window: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FleetUnloadModelsRequest {
    pub host_id: String,
    #[serde(default)]
    pub force: bool,
    /// Unload only when this profile (without the host prefix) is loaded.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfilePriority {
    Background,
    #[default]
    Foreground,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ModelProfile {
    #[serde(default)]
    pub priority: ProfilePriority,
    pub id: String,
    pub display_name: String,
    pub runtime: String,
    #[serde(default)]
    pub kind: WorkloadKind,
    #[serde(default = "default_text_capabilities")]
    pub capabilities: Vec<ProfileCapability>,
    #[serde(default = "default_lifecycle_adapter")]
    pub lifecycle_adapter: String,
    #[serde(default = "default_resource_pool")]
    pub resource_pool: String,
    #[serde(default)]
    pub context_length: Option<u32>,
    #[serde(default)]
    pub parallel_slots: Option<u32>,
    #[serde(default)]
    pub inference_controls: InferenceControls,
}

impl ModelProfile {
    /// Explicit opt-in for an embedding service in an isolated, non-exclusive swap group.
    pub fn is_independent_embedding_service(&self) -> bool {
        self.kind == WorkloadKind::Text
            && matches!(self.resource_pool.as_str(), "cpu" | "embeddings")
            && self.capabilities == [ProfileCapability::Embeddings]
    }

    /// Runs alongside the host's one foreground model instead of occupying it:
    /// isolated embedding services, and worker services (for example text-to-speech)
    /// placed in their own resource pool and non-exclusive llama-swap group. Such a
    /// service never blocks Auto, background OCR, or the idle-foreground release.
    pub fn is_independent_service(&self) -> bool {
        self.is_independent_embedding_service()
            || (self.is_worker_service() && !matches!(self.resource_pool.as_str(), "" | "default"))
            || self.is_side_model()
    }

    /// A text model in its own resource pool (for example a document reader in
    /// `documents`) whose non-exclusive, persistent llama-swap group lets it stay
    /// loaded beside the host's chat model. Neither displaces the other; Auto
    /// still routes to it. Explicit opt-in: the default pool never qualifies, and
    /// the embedding and speech pools keep their own rules.
    pub fn is_side_model(&self) -> bool {
        self.kind == WorkloadKind::Text
            && (self.capabilities.contains(&ProfileCapability::Chat)
                || self.capabilities.contains(&ProfileCapability::Completions))
            && !matches!(
                self.resource_pool.as_str(),
                "" | "default" | "cpu" | "embeddings" | "speech"
            )
    }

    /// A foreground chat model a Manual harness can use as a machine's selection.
    pub fn is_manual_chat_model(&self) -> bool {
        self.kind == WorkloadKind::Text
            && self.capabilities.contains(&ProfileCapability::Chat)
            && !self.is_independent_service()
    }

    /// A worker that serves OpenAI-style speech routes.
    pub fn is_speech_worker(&self, capability: &ProfileCapability) -> bool {
        self.is_worker_service() && self.capabilities.contains(capability)
    }

    pub fn is_voice_service(&self) -> bool {
        self.kind == WorkloadKind::Voice
            && self
                .capabilities
                .contains(&ProfileCapability::RealtimeAudio)
    }

    /// True for supervised HTTP services reachable through the worker proxy routes.
    pub fn is_worker_service(&self) -> bool {
        self.kind == WorkloadKind::Worker
            && self.capabilities.contains(&ProfileCapability::HttpService)
    }

    pub fn supports_capability(&self, capability: &ProfileCapability) -> bool {
        self.kind == WorkloadKind::Text && self.capabilities.contains(capability)
    }

    pub fn supports_any_capability(&self, capabilities: &[ProfileCapability]) -> bool {
        self.kind == WorkloadKind::Text
            && capabilities
                .iter()
                .any(|capability| self.capabilities.contains(capability))
    }

    pub fn supports_openai_generation(&self) -> bool {
        self.supports_any_capability(&[
            ProfileCapability::Chat,
            ProfileCapability::Completions,
            ProfileCapability::Responses,
        ])
    }

    pub fn supports_text_inference(&self) -> bool {
        self.supports_openai_generation()
            || self.supports_capability(&ProfileCapability::AnthropicMessages)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    #[default]
    Text,
    Image,
    /// Full-duplex speech; never offered to text-only harnesses.
    Voice,
    /// A supervised HTTP service that is not a language model (for example a vision
    /// worker). Reached only through the bounded `/api/worker/...` routes.
    Worker,
    /// Any kind this build does not know. Keeps peer status decoding forward-compatible.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileCapability {
    Chat,
    Completions,
    Responses,
    AnthropicMessages,
    Embeddings,
    VisionInput,
    ImageGeneration,
    WorkflowQueue,
    /// Generic HTTP service exposed through the worker proxy routes.
    HttpService,
    RealtimeAudio,
    /// Worker answers OpenAI-style `/v1/audio/speech` (and voice listing).
    TextToSpeech,
    /// Worker answers OpenAI-style `/v1/audio/transcriptions`.
    SpeechToText,
    #[serde(other)]
    Unknown,
}

fn default_text_capabilities() -> Vec<ProfileCapability> {
    vec![
        ProfileCapability::Chat,
        ProfileCapability::Completions,
        ProfileCapability::Responses,
    ]
}

fn default_lifecycle_adapter() -> String {
    "llama_swap".into()
}

fn default_resource_pool() -> String {
    "default".into()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HostStatus {
    #[serde(default)]
    pub gpu_activity: Option<crate::gpu_activity::GpuActivity>,
    #[serde(default = "default_available")]
    pub available: bool,
    #[serde(default)]
    pub routing_version: u8,
    #[serde(default)]
    pub reclaim: crate::admission::ReclaimStatus,
    /// Last prompt-cache save and restore per profile that reports them.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub kv_cache: std::collections::BTreeMap<String, crate::kv_cache_outcome::CacheOutcome>,
    pub id: String,
    pub display_name: String,
    pub address: String,
    pub hardware: String,
    pub connection: ConnectionState,
    pub models: Vec<ModelProfile>,
    pub loaded_model_id: Option<String>,
    /// Every model running here, side models included (`loaded_model_id` is the main one).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_models: Vec<String>,
    /// The machine's manual-mode model: the last chat model the user loaded on it.
    /// Survives idle unloads; Manual harnesses use it. Auto loads never change it.
    #[serde(default)]
    pub selected_model_id: Option<String>,
    /// The chat model the machine is pinned to; Auto uses no other chat model there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_model_id: Option<String>,
    pub active_requests: u32,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    #[serde(default)]
    pub memory_kind: Option<String>,
    pub tokens_per_second: Option<f32>,
    #[serde(default)]
    pub aggregate_tokens_per_second: Option<f32>,
    #[serde(default)]
    pub throughput_concurrency: u32,
    pub last_seen_at_ms: Option<u64>,
    pub error: Option<String>,
    #[serde(default)]
    pub llama_swap: LlamaSwapStatus,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FleetSnapshot {
    pub local_host_id: String,
    pub config_path: String,
    pub proxy_endpoint: String,
    pub refreshed_at_ms: u64,
    pub peer_api: PeerApiStatus,
    pub hosts: Vec<HostStatus>,
    pub opencode: OpenCodeStatus,
    pub hermes: HermesStatus,
    pub hermes_cli: HermesStatus,
    pub codex: HarnessStatus,
    #[serde(default)]
    pub openbot: HarnessStatus,
    pub claude_code: HarnessStatus,
    pub pi: HarnessStatus,
    pub copilot: HarnessStatus,
    pub vscode: HarnessStatus,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessSyncState {
    #[default]
    Disabled,
    Pending,
    Synced,
    Error,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct HarnessStatus {
    pub state: HarnessSyncState,
    pub config_path: Option<String>,
    pub selected_model: Option<String>,
    pub last_synced_at_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerApiState {
    #[default]
    Starting,
    Listening,
    Error,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PeerApiStatus {
    pub state: PeerApiState,
    pub address: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenCodeSyncState {
    #[default]
    Disabled,
    Pending,
    Synced,
    Error,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct OpenCodeStatus {
    pub state: OpenCodeSyncState,
    pub config_path: Option<String>,
    pub model_count: usize,
    pub selected_model: Option<String>,
    pub last_synced_at_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HermesSyncState {
    Disabled,
    #[default]
    Pending,
    Synced,
    Error,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct HermesStatus {
    pub state: HermesSyncState,
    pub executable_path: Option<String>,
    pub selected_model: Option<String>,
    pub last_synced_at_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PeerStatusResponse {
    #[serde(default)]
    pub gpu_activity: Option<crate::gpu_activity::GpuActivity>,
    #[serde(default = "default_available")]
    pub available: bool,
    #[serde(default)]
    pub routing_version: u8,
    #[serde(default)]
    pub reclaim: crate::admission::ReclaimStatus,
    /// Last prompt-cache save and restore per profile that reports them.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub kv_cache: std::collections::BTreeMap<String, crate::kv_cache_outcome::CacheOutcome>,
    #[serde(default)]
    pub protocol: Option<String>,
    pub host_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub hardware: Option<String>,
    pub models: Vec<ModelProfile>,
    pub loaded_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_models: Vec<String>,
    #[serde(default)]
    pub selected_model_id: Option<String>,
    /// The chat model the machine is pinned to; Auto uses no other chat model there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_model_id: Option<String>,
    #[serde(default)]
    pub active_requests: u32,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    #[serde(default)]
    pub memory_kind: Option<String>,
    pub tokens_per_second: Option<f32>,
    #[serde(default)]
    pub aggregate_tokens_per_second: Option<f32>,
    #[serde(default)]
    pub throughput_concurrency: u32,
    #[serde(default)]
    pub llama_swap: LlamaSwapStatus,
}

fn default_available() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_profiles_default_to_text_llama_swap_profiles() {
        let profile: ModelProfile = serde_json::from_value(serde_json::json!({
            "id": "qwen",
            "display_name": "Qwen",
            "runtime": "llama_cpp"
        }))
        .expect("legacy profile");

        assert_eq!(profile.kind, WorkloadKind::Text);
        assert_eq!(profile.lifecycle_adapter, "llama_swap");
        assert_eq!(profile.resource_pool, "default");
        assert!(profile.supports_text_inference());
    }

    #[test]
    fn image_profiles_are_not_text_client_targets() {
        let profile = ModelProfile {
            priority: Default::default(),
            id: "sdxl".into(),
            display_name: "SDXL".into(),
            runtime: "comfyui".into(),
            kind: WorkloadKind::Image,
            capabilities: vec![ProfileCapability::ImageGeneration],
            lifecycle_adapter: "comfyui".into(),
            resource_pool: "gpu0".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: InferenceControls::default(),
        };

        assert!(!profile.supports_text_inference());
    }

    #[test]
    fn worker_profiles_are_services_not_text_targets() {
        let profile = ModelProfile {
            priority: Default::default(),
            id: "memory-vision".into(),
            display_name: "memory vision worker".into(),
            runtime: "python".into(),
            kind: WorkloadKind::Worker,
            capabilities: vec![ProfileCapability::HttpService],
            lifecycle_adapter: "llama_swap".into(),
            resource_pool: "gpu0".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: InferenceControls::default(),
        };

        assert!(profile.is_worker_service());
        assert!(!profile.supports_text_inference());
        assert!(!profile.supports_capability(&ProfileCapability::HttpService));
    }

    #[test]
    fn workers_in_their_own_pool_coexist_with_the_foreground_model() {
        let mut tts = ModelProfile {
            priority: Default::default(),
            id: "kokoro-tts".into(),
            display_name: "Kokoro TTS".into(),
            runtime: "coreml".into(),
            kind: WorkloadKind::Worker,
            capabilities: vec![
                ProfileCapability::HttpService,
                ProfileCapability::TextToSpeech,
            ],
            lifecycle_adapter: "llama_swap".into(),
            resource_pool: "speech".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: InferenceControls::default(),
        };
        assert!(tts.is_independent_service());
        assert!(tts.is_speech_worker(&ProfileCapability::TextToSpeech));
        assert!(!tts.is_speech_worker(&ProfileCapability::SpeechToText));
        // In the shared default pool a worker still occupies the host.
        tts.resource_pool = "default".into();
        assert!(!tts.is_independent_service());
        // Text models never count as independent services by pool alone.
        let mut text = tts.clone();
        text.kind = WorkloadKind::Text;
        text.capabilities = vec![ProfileCapability::Chat];
        text.resource_pool = "speech".into();
        assert!(!text.is_independent_service());
        // A chat model in its own named pool (a document reader) runs beside
        // the chat model, and is never a Manual chat selection.
        text.resource_pool = "documents".into();
        assert!(text.is_side_model() && text.is_independent_service());
        assert!(!text.is_manual_chat_model());
        text.resource_pool = "default".into();
        assert!(!text.is_side_model());
    }

    #[test]
    fn reasoning_limits_are_fixed_per_effort_level() {
        let llama: ThinkingControls = serde_json::from_value(serde_json::json!({
            "adapter": "llama_cpp",
            "efforts": ["off", "low", "medium", "xhigh"],
            "budget_min": -1, "budget_max": 16384, "default_budget": 2048,
            "effort_budgets": {"medium": 6000}
        }))
        .unwrap();
        assert_eq!(llama.budget_for(Some(ReasoningEffort::Off)), None);
        assert_eq!(llama.budget_for(Some(ReasoningEffort::Low)), Some(2_048));
        // A profile can set its own limit for a level.
        assert_eq!(llama.budget_for(Some(ReasoningEffort::Medium)), Some(6_000));
        assert_eq!(llama.budget_for(Some(ReasoningEffort::Xhigh)), Some(-1));
        assert_eq!(llama.budget_for(None), Some(2_048));

        let strata: ThinkingControls = serde_json::from_value(serde_json::json!({
            "adapter": "strata", "budget_min": 0, "budget_max": 4096
        }))
        .unwrap();
        // Clipped to the model's maximum; Strata spells unlimited as 0.
        assert_eq!(strata.budget_for(Some(ReasoningEffort::High)), Some(4_096));
        assert_eq!(strata.budget_for(Some(ReasoningEffort::Max)), Some(0));

        let toggle: ThinkingControls =
            serde_json::from_value(serde_json::json!({"adapter": "mtplx"})).unwrap();
        assert_eq!(toggle.budget_for(Some(ReasoningEffort::On)), None);

        // Older profiles still carry a temperature range; only the value is kept.
        let temperature: TemperatureControls = serde_json::from_value(
            serde_json::json!({"min": 0.0, "max": 2.0, "step": 0.05, "default": 0.3}),
        )
        .unwrap();
        assert_eq!(temperature.default, Some(0.3));
    }

    #[test]
    fn requested_effort_maps_to_the_nearest_level_the_model_supports() {
        use ReasoningEffort::*;
        let flash: ThinkingControls = serde_json::from_value(serde_json::json!({
            "adapter": "llama_cpp", "efforts": ["off", "low", "medium", "xhigh"],
            "default_effort": "xhigh"
        }))
        .unwrap();
        assert_eq!(flash.resolve_effort(Low), Low);
        assert_eq!(flash.resolve_effort(Medium), Medium);
        assert_eq!(flash.resolve_effort(High), Xhigh);
        assert_eq!(flash.resolve_effort(Max), Xhigh);
        assert_eq!(flash.resolve_effort(Minimal), Low);
        assert_eq!(flash.resolve_effort(Off), Off);
        assert_eq!(flash.resolve_effort(On), Xhigh);

        let strata: ThinkingControls = serde_json::from_value(serde_json::json!({
            "adapter": "strata", "efforts": ["off", "low", "medium", "high"]
        }))
        .unwrap();
        assert_eq!(strata.resolve_effort(Xhigh), High);
        assert_eq!(strata.resolve_effort(High), High);

        let toggle: ThinkingControls = serde_json::from_value(serde_json::json!({
            "adapter": "mlx_toggle", "efforts": ["off", "on"]
        }))
        .unwrap();
        assert_eq!(toggle.resolve_effort(Low), On);
        assert_eq!(toggle.resolve_effort(Off), Off);

        let always_on: ThinkingControls = serde_json::from_value(serde_json::json!({
            "adapter": "llama_cpp", "efforts": ["low", "high"]
        }))
        .unwrap();
        assert_eq!(always_on.resolve_effort(Off), Low);
        assert_eq!(always_on.resolve_effort(Medium), High);

        assert_eq!(ReasoningEffort::from_request("none"), Some(Off));
        assert_eq!(ReasoningEffort::from_request("High"), Some(High));
        assert_eq!(ReasoningEffort::from_request("turbo"), None);
    }

    #[test]
    fn speech_capabilities_round_trip_and_unknown_ones_stay_decodable() {
        let caps: Vec<ProfileCapability> =
            serde_json::from_str(r#"["text_to_speech","speech_to_text","future_thing"]"#).unwrap();
        assert_eq!(
            caps,
            [
                ProfileCapability::TextToSpeech,
                ProfileCapability::SpeechToText,
                ProfileCapability::Unknown
            ]
        );
    }

    #[test]
    fn unknown_kinds_decode_for_forward_compatibility() {
        let profile: ModelProfile = serde_json::from_value(serde_json::json!({
            "id": "future",
            "display_name": "Future",
            "runtime": "x",
            "kind": "hologram"
        }))
        .expect("unknown kind decodes");

        assert_eq!(profile.kind, WorkloadKind::Unknown);
        assert!(!profile.supports_text_inference());
        assert!(!profile.is_worker_service());
    }

    #[test]
    fn anthropic_only_profiles_are_generative_text_targets() {
        let profile = ModelProfile {
            priority: Default::default(),
            id: "claude-compatible".into(),
            display_name: "Claude-compatible".into(),
            runtime: "test".into(),
            kind: WorkloadKind::Text,
            capabilities: vec![ProfileCapability::AnthropicMessages],
            lifecycle_adapter: "test".into(),
            resource_pool: "default".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: InferenceControls::default(),
        };

        assert!(profile.supports_text_inference());
        assert!(profile.supports_capability(&ProfileCapability::AnthropicMessages));
        assert!(!profile.supports_openai_generation());
    }

    #[test]
    fn embeddings_only_profiles_are_not_generative_text_targets() {
        let profile = ModelProfile {
            priority: Default::default(),
            id: "embedding".into(),
            display_name: "Embedding".into(),
            runtime: "test".into(),
            kind: WorkloadKind::Text,
            capabilities: vec![ProfileCapability::Embeddings],
            lifecycle_adapter: "test".into(),
            resource_pool: "default".into(),
            context_length: None,
            parallel_slots: None,
            inference_controls: InferenceControls::default(),
        };

        assert!(!profile.supports_text_inference());
        assert!(!profile.supports_openai_generation());
        assert!(profile.supports_capability(&ProfileCapability::Embeddings));
    }

    #[test]
    fn fleet_control_requests_default_force_to_false() {
        let load: FleetLoadModelRequest = serde_json::from_value(serde_json::json!({
            "host_id": "workstation",
            "model_id": "qwen"
        }))
        .expect("load request");
        let unload: FleetUnloadModelsRequest = serde_json::from_value(serde_json::json!({
            "host_id": "workstation"
        }))
        .expect("unload request");

        assert!(!load.force);
        assert_eq!(load.context_window, None);
        assert!(!unload.force);
    }

    #[test]
    fn fleet_load_requests_preserve_an_explicit_context_window() {
        let load: FleetLoadModelRequest = serde_json::from_value(serde_json::json!({
            "host_id": "workstation",
            "model_id": "qwen",
            "context_window": 262144
        }))
        .expect("context-aware load request");

        assert_eq!(load.context_window, Some(262_144));
    }
}
