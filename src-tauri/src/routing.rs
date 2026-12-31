//! Explicit, capability-filtered Auto routing. No prompt classification model is needed.
use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{
    ConnectionState, FleetSnapshot, ProfileCapability, ReasoningEffort, WorkloadKind,
};

pub const CLIENTS: &[&str] = &[
    "hermes",
    "hermes_cli",
    "opencode",
    "openbot",
    "codex",
    "claude_code",
    "pi",
    "copilot",
    "vscode",
];

/// Clients defined only in `fleet.json` (`routing.clients`). They have no launch or
/// setup integration; they exist to give a program its own Auto list.
pub const MAX_CONFIG_CLIENTS: usize = 32;
pub const MAX_MODEL_GROUPS: usize = 32;
/// Internal client labels of direct `/v1` requests; never a routing policy.
const RESERVED_CLIENT_NAMES: &[&str] = &["openai"];

pub fn is_builtin_client(client: &str) -> bool {
    CLIENTS.contains(&client) || client == "opencode_cli"
}

/// Bounded, label-safe name: 1-32 characters, lowercase letter first, then
/// lowercase letters, digits or underscores.
pub fn is_valid_client_name(client: &str) -> bool {
    let mut chars = client.chars();
    (1..=32).contains(&client.len())
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

pub fn canonical_client(client: &str) -> &str {
    if client == "opencode_cli" {
        "opencode"
    } else {
        client
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode {
    #[default]
    Pinned,
    Auto,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ApprovedModel {
    pub model: String,
    /// Explicit operator approval for tool calling; not inferred from a model name.
    #[serde(default)]
    pub tools: bool,
}

fn default_context() -> u32 {
    65_536
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ClientPolicy {
    #[serde(default)]
    pub mode: RouteMode,
    /// None follows the shared list; an empty list deliberately permits nothing.
    #[serde(default)]
    pub models: Option<Vec<ApprovedModel>>,
    #[serde(default = "default_context")]
    pub minimum_context: u32,
    /// Approved-list position wins over loaded state and affinity: an eligible
    /// earlier model is chosen even while a later one is loaded or sticky.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prefer_order: bool,
    /// Generation requests this client may run at once, in any mode. Further
    /// requests wait in arrival order instead of spilling to another model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    /// Thinking level used when a request carries none. Each model maps it to
    /// its nearest supported level; an effort the harness sends wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Honour the temperature a request sends, clamped to the model's range.
    /// Off keeps the temperature locked to the model profile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_request_temperature: bool,
    /// Temperature used when a request sends none (only with the switch on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// On a pinned machine, use its pinned chat model in place of the listed one.
    /// Off ignores pins, for work that needs its own models whatever is pinned.
    #[serde(default = "enabled", skip_serializing_if = "is_true")]
    pub follow_pins: bool,
}

fn enabled() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Default for ClientPolicy {
    fn default() -> Self {
        Self {
            mode: RouteMode::Pinned,
            models: None,
            minimum_context: default_context(),
            prefer_order: false,
            max_concurrent: None,
            reasoning_effort: None,
            allow_request_temperature: false,
            temperature: None,
            follow_pins: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RoutingConfig {
    /// Host-qualified profiles explicitly allowed to yield to interactive work.
    #[serde(default)]
    pub reclaimable_models: Vec<String>,
    #[serde(default)]
    pub models: Vec<ApprovedModel>,
    #[serde(default)]
    pub clients: BTreeMap<String, ClientPolicy>,
    /// Model names that any client may request: each lists the profiles that serve
    /// it, and Auto picks a machine that is On.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_groups: BTreeMap<String, Vec<ApprovedModel>>,
    /// Try a machine pinned to a model before every unpinned machine. Off leaves
    /// pinned machines in their listed place.
    #[serde(default = "enabled", skip_serializing_if = "is_true")]
    pub pins_first: bool,
    /// How long a request waits for queued background work to finish on a machine
    /// before it is refused as busy.
    #[serde(
        default = "default_queued_work_wait",
        skip_serializing_if = "is_default_queued_work_wait"
    )]
    pub queued_work_wait_seconds: u64,
    /// How long a request waits for a model in use on the only machines that could
    /// take it, before it is refused as busy.
    #[serde(
        default = "default_busy_model_wait",
        skip_serializing_if = "is_default_busy_model_wait"
    )]
    pub busy_model_wait_seconds: u64,
}

fn default_busy_model_wait() -> u64 {
    240
}

fn is_default_busy_model_wait(value: &u64) -> bool {
    *value == default_busy_model_wait()
}

fn default_queued_work_wait() -> u64 {
    600
}

fn is_default_queued_work_wait(value: &u64) -> bool {
    *value == default_queued_work_wait()
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            reclaimable_models: Vec::new(),
            models: Vec::new(),
            clients: BTreeMap::new(),
            model_groups: BTreeMap::new(),
            pins_first: true,
            queued_work_wait_seconds: default_queued_work_wait(),
            busy_model_wait_seconds: default_busy_model_wait(),
        }
    }
}

/// The chat model a pinned machine must use instead of `model_id`. Document
/// readers, embeddings and other background models are not affected by a pin.
fn pinned_instead<'a>(host: &'a crate::domain::HostStatus, model_id: &str) -> Option<&'a str> {
    let pinned = host.pinned_model_id.as_deref()?;
    let chat = |id: &str| {
        host.models
            .iter()
            .any(|m| m.id == id && m.is_manual_chat_model())
            && !host.reclaim.models.iter().any(|m| m == id)
    };
    (pinned != model_id && chat(pinned) && chat(model_id)).then_some(pinned)
}

impl RoutingConfig {
    pub fn policy(&self, client: &str) -> ClientPolicy {
        self.clients
            .get(canonical_client(client))
            .cloned()
            .unwrap_or_default()
    }

    /// The model group a request names, if any.
    pub fn requested_group(&self, body: &[u8]) -> Option<String> {
        #[derive(Deserialize)]
        struct Named {
            model: Option<String>,
        }
        if self.model_groups.is_empty() {
            return None;
        }
        let name = serde_json::from_slice::<Named>(body).ok()?.model?;
        self.model_groups.contains_key(&name).then_some(name)
    }

    /// This configuration with `client`'s list resolved for one request: the
    /// requested group's models, or its own list with pinned machines applied. A
    /// group names a model, so a pin never swaps another model into it.
    pub fn resolved(&self, client: &str, group: Option<&str>, snapshot: &FleetSnapshot) -> Self {
        let mut policy = self.policy(client);
        let models = match group {
            Some(name) => {
                policy.mode = RouteMode::Auto;
                policy.follow_pins = true;
                self.model_groups.get(name).cloned().unwrap_or_default()
            }
            None => {
                let listed = policy.models.take().unwrap_or_else(|| self.models.clone());
                if policy.follow_pins {
                    let mut seen = HashSet::new();
                    let own = listed.clone();
                    listed
                        .into_iter()
                        .map(|mut entry| {
                            let pinned = entry.model.split_once('/').and_then(|(id, model)| {
                                let host = snapshot.hosts.iter().find(|h| h.id == id)?;
                                pinned_instead(host, model).map(|pin| format!("{id}/{pin}"))
                            });
                            if let Some(model) = pinned {
                                if let Some(own) = own.iter().find(|e| e.model == model) {
                                    entry.tools = own.tools;
                                }
                                entry.model = model;
                            }
                            entry
                        })
                        .filter(|entry| seen.insert(entry.model.clone()))
                        .collect()
                } else {
                    listed
                }
            }
        };
        policy.models = Some(models);
        let mut config = self.clone();
        config
            .clients
            .insert(canonical_client(client).to_owned(), policy);
        config
    }

    /// A built-in harness, or a client defined in `routing.clients`.
    pub fn knows_client(&self, client: &str) -> bool {
        let client = canonical_client(client);
        is_builtin_client(client) || self.clients.contains_key(client)
    }

    /// A client defined only in `routing.clients`, not a built-in harness.
    pub fn is_config_client(&self, client: &str) -> bool {
        !is_builtin_client(client) && self.clients.contains_key(client)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.reclaimable_models.len() > 256
            || self.reclaimable_models.iter().any(|id| {
                id.len() > 512
                    || id
                        .split_once('/')
                        .is_none_or(|(h, m)| h.is_empty() || m.is_empty())
            })
        {
            return Err("Reclaimable profiles must be bounded host/model identifiers".into());
        }
        let config_clients = self
            .clients
            .keys()
            .filter(|c| !is_builtin_client(c))
            .count();
        if config_clients > MAX_CONFIG_CLIENTS {
            return Err(format!(
                "Define at most {MAX_CONFIG_CLIENTS} routing clients beyond the built-in harnesses"
            ));
        }
        for (client, policy) in &self.clients {
            if policy
                .temperature
                .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
            {
                return Err("Client temperature must be between 0 and 2".into());
            }
            if RESERVED_CLIENT_NAMES.contains(&client.as_str()) {
                return Err(format!("{client} is reserved for direct requests"));
            }
            if client == "opencode_cli" {
                return Err("opencode_cli shares the opencode routing policy".into());
            }
            if !is_builtin_client(client) {
                if !is_valid_client_name(client) {
                    return Err(format!(
                        "Routing client names use 1-32 lowercase letters, digits or underscores, starting with a letter: {client}"
                    ));
                }
                if policy.mode != RouteMode::Auto {
                    return Err(format!(
                        "Routing client {client} is defined only in fleet.json and must use Auto mode"
                    ));
                }
            }
            if !(16_384..=1_048_576).contains(&policy.minimum_context) {
                return Err("Auto context must be between 16K and 1M tokens".into());
            }
            if policy
                .max_concurrent
                .is_some_and(|n| !(1..=64).contains(&n))
            {
                return Err("Concurrent request limit must be between 1 and 64".into());
            }
        }
        if !(30..=3600).contains(&self.queued_work_wait_seconds) {
            return Err("The wait for queued work must be between 30 and 3600 seconds".into());
        }
        if !(30..=3600).contains(&self.busy_model_wait_seconds) {
            return Err("The wait for a busy model must be between 30 and 3600 seconds".into());
        }
        if self.model_groups.len() > MAX_MODEL_GROUPS {
            return Err(format!("Define at most {MAX_MODEL_GROUPS} model names"));
        }
        for name in self.model_groups.keys() {
            let valid = name.len() <= 64
                && name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
            if !valid || name == "agentrelay" {
                return Err(format!(
                    "Model names use 1-64 lowercase letters, digits, dots, dashes or underscores, starting with a letter: {name}"
                ));
            }
        }
        for models in std::iter::once(&self.models)
            .chain(self.clients.values().filter_map(|p| p.models.as_ref()))
            .chain(self.model_groups.values())
        {
            if models.len() > 128 {
                return Err("Approve at most 128 models per list".into());
            }
            let mut seen = HashSet::new();
            for entry in models {
                if !entry
                    .model
                    .split_once('/')
                    .is_some_and(|(h, m)| !h.is_empty() && !m.is_empty())
                    || entry.model.len() > 512
                    || entry.model.chars().any(char::is_control)
                    || !seen.insert(&entry.model)
                {
                    return Err("Approved models must be unique host/model identifiers".into());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Requirements {
    pub capability: ProfileCapability,
    pub vision: bool,
    pub tools: bool,
    /// Context that holds the high input estimate plus the full output
    /// reservation. Models that meet it are preferred.
    pub context: u32,
    /// Context below which the request cannot fit even by the low input
    /// estimate. Between the two, only the runtime's tokenizer can tell.
    pub min_context: u32,
}

/// Part of the refusal a model gets when its context is below `min_context`.
const CONTEXT_BELOW: &str = "is below admission estimate/minimum";

/// Admission heuristic, not tokenizer output. Counting every UTF-8 byte as a
/// token rejected ordinary tool conversations long before their context filled.
/// Returns (high, low): the high estimate uses three ASCII characters per token
/// and a token per non-ASCII byte; the low one five ASCII characters and four
/// non-ASCII bytes per token, so that it stays below the real count for nearly
/// all text. A 2026-12 OpenCode thread of tool JSON and English measured about
/// four characters per token: the high estimate was 1.34 times the real count.
fn estimate_text_tokens(text: &str) -> (u64, u64) {
    let ascii = text.bytes().filter(u8::is_ascii).count() as u64;
    let other = text.len() as u64 - ascii;
    (
        ascii.div_ceil(3) + other,
        ascii.div_ceil(5) + other.div_ceil(4),
    )
}

/// Reservation for an image whose size cannot be read (remote URLs, unknown
/// formats). Exact image tokenization belongs to the runtime.
const UNKNOWN_IMAGE_TOKENS: u64 = 16_384;
/// Vision encoders merge patches into one token per 28x28 pixels or more
/// (Qwen-VL uses 28, newer models 32); 28 keeps the estimate on the high side.
const IMAGE_PIXELS_PER_TOKEN_SIDE: u64 = 28;

/// Estimates an inline image from its pixel dimensions. A fixed 16K
/// reservation per image made screenshot-heavy agent histories look several
/// times larger than their real prompts and excluded models that fit them.
fn estimate_image_tokens(part: &serde_json::Map<String, Value>) -> u64 {
    let data = part
        .get("image_url")
        .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
        .and_then(|url| url.strip_prefix("data:"))
        .and_then(|url| url.split_once(";base64,").map(|(_, data)| data))
        .or_else(|| {
            part.get("source")
                .filter(|s| s.get("type").and_then(Value::as_str) == Some("base64"))
                .and_then(|s| s.get("data"))
                .and_then(Value::as_str)
        });
    let Some((width, height)) = data.and_then(base64_image_dimensions) else {
        return UNKNOWN_IMAGE_TOKENS;
    };
    let side = IMAGE_PIXELS_PER_TOKEN_SIDE;
    (u64::from(width).div_ceil(side) * u64::from(height).div_ceil(side) + 4)
        .clamp(64, UNKNOWN_IMAGE_TOKENS)
}

/// Reads PNG, JPEG, GIF, or WebP dimensions from the start of base64 data
/// without decoding the whole image.
fn base64_image_dimensions(data: &str) -> Option<(u32, u32)> {
    use base64::Engine;
    // JPEG frame headers can follow large EXIF blocks; 128 KiB of base64
    // (96 KiB decoded) covers typical screenshots and photos without
    // decoding megabytes.
    let prefix = &data[..data.len().min(128 * 1024) / 4 * 4];
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(prefix)
        .ok()?;
    image_dimensions(&bytes)
}

fn image_dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| {
        Some(u32::from(u16::from_be_bytes(
            b.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    let le16 = |i: usize| {
        Some(u32::from(u16::from_le_bytes(
            b.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le24 = |i: usize| {
        let s = b.get(i..i + 3)?;
        Some(u32::from(s[0]) | u32::from(s[1]) << 8 | u32::from(s[2]) << 16)
    };
    let dims = if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        (be32(16)?, be32(20)?)
    } else if b.starts_with(b"GIF8") {
        (le16(6)?, le16(8)?)
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        match b.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let bits = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        }
    } else if b.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        loop {
            while *b.get(i)? == 0xff && *b.get(i + 1)? == 0xff {
                i += 1;
            }
            if *b.get(i)? != 0xff {
                return None;
            }
            let marker = *b.get(i + 1)?;
            // SOF0-SOF15 except DHT (C4), JPG (C8), and DAC (CC).
            if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
                break (be16(i + 7)?, be16(i + 5)?);
            }
            i += 2 + be16(i + 2)? as usize;
        }
    } else {
        return None;
    };
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

impl Requirements {
    pub fn parse(path: &str, body: &[u8], minimum_context: u32) -> Result<Self, String> {
        let capability =
            match path {
                "chat/completions" => ProfileCapability::Chat,
                "completions" => ProfileCapability::Completions,
                "responses" => ProfileCapability::Responses,
                "messages" => ProfileCapability::AnthropicMessages,
                _ => return Err(
                    "Auto supports chat, completions, Responses and Messages; pin other workloads"
                        .into(),
                ),
            };
        let value: Value =
            serde_json::from_slice(body).map_err(|e| format!("Invalid JSON: {e}"))?;
        let mut vision = false;
        let mut unsupported = false;
        fn add((a, b): (u64, u64), (c, d): (u64, u64)) -> (u64, u64) {
            (a + c, b + d)
        }
        fn inspect(v: &Value, vision: &mut bool, unsupported: &mut bool) -> (u64, u64) {
            match v {
                Value::Object(o) => {
                    let kind = o.get("type").and_then(Value::as_str).unwrap_or("");
                    if ["image_url", "input_image", "image"].contains(&kind) {
                        *vision = true;
                        let image = estimate_image_tokens(o);
                        return (image, image);
                    }
                    if [
                        "input_audio",
                        "audio",
                        "video",
                        "input_file",
                        "file",
                        "document",
                    ]
                    .contains(&kind)
                    {
                        *unsupported = true;
                    }
                    // Schema/property names and JSON framing also consume tokens.
                    o.iter().fold((2, 1), |sum, (key, value)| {
                        let entry = add(estimate_text_tokens(key), (2, 1));
                        add(sum, add(entry, inspect(value, vision, unsupported)))
                    })
                }
                Value::Array(a) => a
                    .iter()
                    .fold((2, 1), |sum, v| add(sum, inspect(v, vision, unsupported))),
                Value::String(s) => add(estimate_text_tokens(s), (2, 1)),
                Value::Null => (1, 1),
                Value::Bool(_) => (1, 1),
                Value::Number(n) => estimate_text_tokens(&n.to_string()),
            }
        }
        let (input, input_low) = inspect(&value, &mut vision, &mut unsupported);
        if unsupported {
            return Err("Auto cannot verify this media type; choose a pinned model".into());
        }
        let output = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
            .iter()
            .filter_map(|k| value.get(k).and_then(Value::as_u64))
            .max()
            .unwrap_or(8192);
        let context = input
            .saturating_add(output)
            .saturating_add(2048)
            .max(minimum_context as u64);
        let context = u32::try_from(context).unwrap_or(u32::MAX);
        // The runtime ends generation when the context fills, so the output
        // reservation is a preference, not an admission requirement.
        let min_context = input_low.saturating_add(2048).max(minimum_context as u64);
        let min_context =
            u32::try_from(min_context).map_err(|_| "Request exceeds supported context")?;
        let tools = value
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|t| !t.is_empty())
            || value
                .get("functions")
                .and_then(Value::as_array)
                .is_some_and(|t| !t.is_empty());
        Ok(Self {
            capability,
            vision,
            tools,
            context,
            min_context,
        })
    }
}

/// How an eligible model ranks. `short_of` holds the model's context when it
/// meets only `min_context`: such models follow every model that fits fully.
#[derive(Debug, Clone, Copy)]
struct Rank {
    tier: u8,
    short_of: Option<u32>,
}

/// The machine's own model is unused and would be replaced, whoever loaded it. Comes
/// after every machine that can take the work without unloading someone's model.
const SWAPS_IDLE: u8 = 4;

/// A background model whose machine runs a foreground model. Only that machine can
/// say when the foreground model yields, and it counts how long the work has waited.
const WAITS_FOR_FOREGROUND: u8 = 5;

/// Starts the refusal of a machine whose own model is in use.
const OCCUPIED: &str = "machine occupied";

fn candidate_rank(
    entry: &ApprovedModel,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
    previous: Option<&str>,
    follow_pins: bool,
) -> Result<Rank, String> {
    let Some((host_id, model_id)) = entry.model.split_once('/') else {
        return Err("invalid host/model identifier".into());
    };
    let Some(host) = snapshot.hosts.iter().find(|h| h.id == host_id) else {
        return Err("host not discovered".into());
    };
    if !host.available {
        return Err("machine disabled by operator".into());
    }
    if host.connection == ConnectionState::Offline {
        return Err("machine offline".into());
    }
    if host.routing_version < 3 {
        return Err("machine needs a slot-reservation-capable Agent Relay update".into());
    }
    if host
        .gpu_activity
        .as_ref()
        .is_some_and(|g| g.blocks_auto(crate::fleet::now_ms()))
    {
        return Err("GPU busy with another application".into());
    }
    let Some(model) = host.models.iter().find(|m| m.id == model_id) else {
        return Err("profile not found".into());
    };
    if model.kind != WorkloadKind::Text || !model.capabilities.contains(&needs.capability) {
        return Err("request API not supported".into());
    }
    if needs.vision && !model.capabilities.contains(&ProfileCapability::VisionInput) {
        return Err("vision not supported".into());
    }
    if needs.tools && !entry.tools {
        return Err("tools not approved in Auto settings".into());
    }
    let Some(context) = model.context_length else {
        return Err("context capacity not declared".into());
    };
    if context < needs.min_context {
        return Err(format!(
            "context capacity {context} {CONTEXT_BELOW} {} tokens",
            needs.min_context
        ));
    }
    let short_of = (context < needs.context).then_some(context);
    if let Some(pinned) = pinned_instead(host, model_id).filter(|_| follow_pins) {
        return Err(format!("machine pinned to {pinned}"));
    }
    // A side model loads beside whatever chat model the host runs; it neither
    // waits for nor displaces it. Its own slots are checked when reserved.
    if model.is_side_model() {
        if host.routing_version < crate::fleet::SIDE_MODEL_ROUTING_VERSION {
            return Err("machine needs an Agent Relay update to run a side model".into());
        }
        let tier = if host.loaded_model_id.as_deref() == Some(model_id) {
            1
        } else {
            2
        };
        return Ok(Rank { tier, short_of });
    }
    let loaded = host.loaded_model_id.as_deref() == Some(model_id);
    let background_only = host.loaded_model_id.as_deref().is_some_and(|id| {
        host.models
            .iter()
            .any(|m| m.id == id && m.is_independent_service())
    });
    let reclaimable = host.routing_version >= 4
        && !host.reclaim.models.contains(&model_id.to_owned())
        && host
            .loaded_model_id
            .as_ref()
            .is_some_and(|id| host.reclaim.models.contains(id));
    if host.routing_version >= crate::fleet::PIN_ROUTING_VERSION
        && host.reclaim.models.iter().any(|m| m == model_id)
        && !loaded
        && !background_only
        && !host.reclaim.auto_idle
        && host.reclaim.lent_until_ms.is_none()
        && host.loaded_model_id.is_some()
    {
        return Ok(Rank {
            tier: WAITS_FOR_FOREGROUND,
            short_of,
        });
    }
    if host.reclaim.models.contains(&model_id.to_owned()) && host.reclaim.reserved {
        return Err("background model reserved for interactive use".into());
    }
    // Another harness's Auto model, idle for AUTO_SWAP_IDLE; the host re-checks
    // under its lifecycle lock before replacing it. A user-loaded model never is.
    let auto_swappable =
        host.routing_version >= 4 && host.reclaim.auto_idle && host.active_requests == 0 && !loaded;
    // Borrowers of one lend take turns on the lent machine. This status may still
    // count a borrower's finished request; the host decides under its own lock.
    let lent = |id: &str| host.reclaim.lent_models.iter().any(|m| m == id);
    let lent_swap = host.reclaim.lent_until_ms.is_some()
        && !loaded
        && lent(model_id)
        && host.loaded_model_id.as_deref().is_some_and(lent);
    if !loaded
        && !background_only
        && !reclaimable
        && !auto_swappable
        && !lent_swap
        && (host.loaded_model_id.is_some() || host.active_requests != 0)
    {
        if !loaded && host.reclaim.swap_idle {
            return Ok(Rank {
                tier: SWAPS_IDLE,
                short_of,
            });
        }
        return Err(format!(
            "{OCCUPIED}: {}",
            if host.routing_version < crate::fleet::SWAP_ROUTING_VERSION {
                "it needs an Agent Relay update to replace an idle model"
            } else {
                crate::admission::MODEL_IN_USE
            }
        ));
    }
    let tier = if reclaimable || auto_swappable || lent_swap {
        2 // Background reclamation competes with cold starts after free loaded slots.
    } else if loaded && host.active_requests >= model.parallel_slots.unwrap_or(1).max(1) {
        3 // Busy resident work must not outrank an idle cold-start candidate.
    } else if loaded && previous == Some(entry.model.as_str()) {
        0
    } else if loaded {
        1
    } else {
        2
    };
    Ok(Rank { tier, short_of })
}

/// The `borrowers`' approved models on `host_id`, or why a lend is refused.
/// Refused as `not_needed` when every borrower has an eligible model elsewhere.
pub fn lend_borrowers(
    config: &RoutingConfig,
    snapshot: &FleetSnapshot,
    host_id: &str,
    lender: &str,
    borrowers: &[String],
) -> Result<Vec<String>, String> {
    if borrowers.is_empty() || borrowers.iter().any(|b| b == lender) {
        return Err("invalid_lend: name the borrowing clients".into());
    }
    let lender_policy = config.policy(lender);
    let lender_models = lender_policy.models.as_ref().unwrap_or(&config.models);
    let mut lent: Vec<String> = Vec::new();
    let mut needed = false;
    for client in borrowers {
        // An explicit list is required: the shared list would lend every model.
        let policy = config.policy(client);
        let Some(models) = policy.models.filter(|m| !m.is_empty()) else {
            return Err("invalid_lend: a borrowing client has no model list".into());
        };
        let needs = Requirements {
            capability: ProfileCapability::Chat,
            vision: false,
            tools: false,
            context: 0,
            min_context: 0,
        };
        needed |= !models.iter().any(|entry| {
            entry
                .model
                .split_once('/')
                .is_some_and(|(h, _)| h != host_id)
                && candidate_rank(entry, snapshot, &needs, None, policy.follow_pins)
                    .is_ok_and(|rank| rank.tier < SWAPS_IDLE)
        });
        for entry in &models {
            let Some((host, model)) = entry.model.split_once('/') else {
                continue;
            };
            let known = snapshot
                .hosts
                .iter()
                .any(|h| h.id == host && h.models.iter().any(|m| m.id == model));
            if host == host_id
                && known
                && !lent.iter().any(|m| m == model)
                && !lender_models.iter().any(|m| m.model == entry.model)
            {
                lent.push(model.to_owned());
            }
        }
    }
    if !needed {
        return Err("not_needed: another machine can serve the borrowers".into());
    }
    if lent.is_empty() {
        return Err("invalid_lend: the borrowers have no models on this machine".into());
    }
    Ok(lent)
}

/// The machine that serves a request naming `host_id/model_id`. A machine that is
/// Off or offline serves nothing; another On machine with the same profile ID takes
/// its requests, unless it is pinned to a different chat model.
pub fn named_host<'a>(
    snapshot: &'a FleetSnapshot,
    host_id: &str,
    model_id: &str,
) -> Result<&'a crate::domain::HostStatus, (&'static str, String)> {
    let named = snapshot
        .hosts
        .iter()
        .find(|h| h.id == host_id)
        .ok_or_else(|| ("unknown_host", format!("unknown fleet host: {host_id}")))?;
    let on =
        |h: &crate::domain::HostStatus| h.available && h.connection != ConnectionState::Offline;
    if on(named) {
        return Ok(named);
    }
    if let Some(other) = snapshot.hosts.iter().find(|h| {
        on(h) && h.models.iter().any(|m| m.id == model_id) && pinned_instead(h, model_id).is_none()
    }) {
        return Ok(other);
    }
    Err(if named.connection == ConnectionState::Offline {
        ("host_offline", format!("{} is offline", named.display_name))
    } else {
        (
            "host_unavailable",
            format!(
                "{} is Off. Turn it on in Agent Relay to use {model_id}",
                named.display_name
            ),
        )
    })
}

/// Manual mode follows the machine, not a saved model. The harness's saved
/// `host/model` route names the machine; that machine's selected model serves it,
/// falling back to the saved profile when the machine reports no selection
/// (an older peer, or nothing loaded there yet). A manual request never replaces
/// a different loaded foreground model: it fails with a clear error instead.
pub fn manual_target(snapshot: &FleetSnapshot, saved: &str) -> Result<String, String> {
    let (host_id, saved_model) = saved
        .split_once('/')
        .filter(|(h, m)| !h.is_empty() && !m.is_empty())
        .ok_or_else(|| format!("invalid saved route: {saved}"))?;
    let host = snapshot
        .hosts
        .iter()
        .find(|h| h.id == host_id)
        .ok_or_else(|| format!("{host_id} is not in the fleet"))?;
    if host.connection == ConnectionState::Offline {
        return Err(format!("{} is offline", host.display_name));
    }
    let known = |id: &&str| host.models.iter().any(|m| m.id == *id);
    let model = host
        .pinned_model_id
        .as_deref()
        .filter(known)
        .or_else(|| host.selected_model_id.as_deref().filter(known))
        .or_else(|| Some(saved_model).filter(known))
        .ok_or_else(|| {
            format!(
                "No model is selected on {}; choose one in the harness menu",
                host.display_name
            )
        })?;
    if let Some(loaded) = host.loaded_model_id.as_deref() {
        let service = host
            .models
            .iter()
            .any(|m| m.id == loaded && m.is_independent_service());
        if loaded != model && !service {
            return Err(format!(
                "{} is running {loaded}, not its selected model {model}.                  Select {loaded} for {} or wait until {loaded} unloads.",
                host.display_name, host.display_name
            ));
        }
    }
    Ok(format!("{host_id}/{model}"))
}

/// Free loaded candidates precede cold candidates, then busy loaded candidates.
/// A previous choice remains sticky while it is still eligible and loaded.
/// With `prefer_order`, list position decides first; a busy preferred model
/// fails reservation and falls through to the next candidate.
/// Models whose context meets only the low estimate come after all others,
/// largest context first; their runtime decides whether the prompt fits.
/// A machine that must unload an idle model comes after those that need not.
pub fn candidates(
    config: &RoutingConfig,
    client: &str,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
    previous: Option<&str>,
) -> Vec<String> {
    let policy = config.policy(client);
    let approved = policy.models.as_ref().unwrap_or(&config.models);
    let mut eligible = Vec::new();
    for (index, entry) in approved.iter().enumerate() {
        if let Ok(rank) = candidate_rank(entry, snapshot, needs, previous, policy.follow_pins) {
            eligible.push((rank, index, entry.model.clone()));
        }
    }
    // Asking a machine to free itself starts its wait, and an idle chat model is then
    // unloaded. That is for work that no other machine can take.
    if eligible
        .iter()
        .any(|(rank, _, _)| rank.tier < WAITS_FOR_FOREGROUND)
    {
        eligible.retain(|(rank, _, _)| rank.tier < WAITS_FOR_FOREGROUND);
    }
    let short = |rank: &Rank| rank.short_of.map(std::cmp::Reverse);
    // A pin is the user's own choice, so it outranks Auto's preferences.
    let unpinned = |model: &str| {
        !(config.pins_first
            && policy.follow_pins
            && model.split_once('/').is_some_and(|(id, model)| {
                snapshot
                    .hosts
                    .iter()
                    .any(|h| h.id == id && h.pinned_model_id.as_deref() == Some(model))
            }))
    };
    eligible.sort_by_key(|(rank, index, model)| {
        let place = if policy.prefer_order {
            (*index, rank.tier as usize)
        } else {
            (rank.tier as usize, *index)
        };
        (unpinned(model), short(rank), rank.tier == SWAPS_IDLE, place)
    });
    eligible.into_iter().map(|(_, _, model)| model).collect()
}

/// `choices` for queued work, which leaves an idle chat model alone while another
/// machine can take it, even one that is busy now.
pub fn for_queued_work(
    choices: Vec<String>,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
) -> Vec<String> {
    let swaps = |model: &String| {
        let entry = ApprovedModel {
            model: model.clone(),
            tools: true,
        };
        candidate_rank(&entry, snapshot, needs, None, false)
            .is_ok_and(|rank| rank.tier == SWAPS_IDLE)
    };
    if choices.iter().all(swaps) {
        return choices;
    }
    choices.into_iter().filter(|m| !swaps(m)).collect()
}

/// The machines that could take the request if their own model were not in use, as
/// "name is running model". Machines that never replace such a model are left out.
pub fn machines_in_use(
    config: &RoutingConfig,
    client: &str,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
) -> Vec<String> {
    let policy = config.policy(client);
    let approved = policy.models.as_ref().unwrap_or(&config.models);
    let mut found = Vec::new();
    for entry in approved {
        let host = entry
            .model
            .split_once('/')
            .and_then(|(id, _)| snapshot.hosts.iter().find(|h| h.id == id))
            .filter(|h| h.routing_version >= crate::fleet::SWAP_ROUTING_VERSION);
        let Some(host) = host else { continue };
        if !candidate_rank(entry, snapshot, needs, None, policy.follow_pins)
            .is_err_and(|reason| reason.starts_with(OCCUPIED))
        {
            continue;
        }
        let running = host.loaded_model_id.as_deref().map(|id| {
            host.models
                .iter()
                .find(|m| m.id == id)
                .map_or(id, |m| m.display_name.as_str())
        });
        let line = match running {
            Some(model) => format!("{} is running {model}", host.display_name),
            None => format!("{} is finishing a request", host.display_name),
        };
        if !found.contains(&line) {
            found.push(line);
        }
    }
    found
}

/// The model that queued work may free a machine for: the first of `choices`, when
/// every one of them waits for a chat model to leave its machine. Any other choice
/// means that a machine can take the work without a swap.
pub fn makes_room_for<'a>(
    choices: &'a [String],
    snapshot: &FleetSnapshot,
    needs: &Requirements,
) -> Option<&'a str> {
    let waits = |model: &String| {
        let entry = ApprovedModel {
            model: model.clone(),
            tools: true,
        };
        candidate_rank(&entry, snapshot, needs, None, false)
            .is_ok_and(|rank| rank.tier == WAITS_FOR_FOREGROUND)
    };
    let first = choices.first()?;
    choices.iter().all(waits).then_some(first.as_str())
}

/// Whether one machine could take a client's work now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MachineReadiness {
    pub host: String,
    pub model: String,
    pub ready: bool,
    /// ready, busy, waits_for_chat_model, occupied, off, offline or not_supported.
    pub state: &'static str,
    pub reason: Option<String>,
    pub needs_swap: bool,
    /// Requests the model could take now, or once it is loaded.
    pub slots: u32,
    pub vision: bool,
    pub context: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ClientReadiness {
    pub client: String,
    pub ready: bool,
    pub reason: Option<String>,
    pub host: Option<String>,
    pub model: Option<String>,
    pub slots: u32,
    pub vision: bool,
    pub needs_swap: bool,
    /// Seconds before asking again is useful; absent when ready.
    pub retry_after: Option<u32>,
    pub machines: Vec<MachineReadiness>,
}

/// Whether queued work of `client` would be served if it were sent now. Reads the
/// snapshot only: nothing is loaded or reserved, so the request can still be refused.
pub fn readiness(
    config: &RoutingConfig,
    client: &str,
    snapshot: &FleetSnapshot,
) -> ClientReadiness {
    let mut result = ClientReadiness {
        client: client.to_owned(),
        ready: false,
        reason: None,
        host: None,
        model: None,
        slots: 0,
        vision: false,
        needs_swap: false,
        retry_after: Some(30),
        machines: Vec::new(),
    };
    if !config.knows_client(client) || config.policy(client).mode != RouteMode::Auto {
        result.reason = Some("not an Auto client".into());
        return result;
    }
    let resolved = config.resolved(client, None, snapshot);
    let policy = resolved.policy(client);
    let needs = Requirements {
        capability: ProfileCapability::Chat,
        vision: false,
        tools: false,
        context: policy.minimum_context,
        min_context: policy.minimum_context,
    };
    let order = for_queued_work(
        candidates(&resolved, client, snapshot, &needs, None),
        snapshot,
        &needs,
    );
    let room = makes_room_for(&order, snapshot, &needs);
    let mut machines: Vec<MachineReadiness> = policy
        .models
        .iter()
        .flatten()
        .filter_map(|entry| {
            let (host_id, model_id) = entry.model.split_once('/')?;
            let host = snapshot.hosts.iter().find(|h| h.id == host_id);
            let model = host.and_then(|h| h.models.iter().find(|m| m.id == model_id));
            let side = model.is_some_and(|m| m.is_side_model());
            let total = model.and_then(|m| m.parallel_slots).unwrap_or(1).max(1);
            let resident = host
                .and_then(|h| h.loaded_model_id.as_deref())
                .filter(|_| !side)
                .filter(|id| {
                    host.is_some_and(|h| {
                        !h.models
                            .iter()
                            .any(|m| m.id == *id && m.is_independent_service())
                    })
                });
            let mut slots = total;
            let (state, reason) = match candidate_rank(entry, snapshot, &needs, None, true) {
                Ok(rank) if rank.tier == WAITS_FOR_FOREGROUND => {
                    if room == Some(entry.model.as_str())
                        && host.is_some_and(|h| h.reclaim.can_make_room)
                    {
                        ("ready", None)
                    } else {
                        (
                            "waits_for_chat_model",
                            Some("the machine's chat model is in use or was just used".into()),
                        )
                    }
                }
                // Another machine can take the work, so this one keeps its model.
                Ok(rank) if rank.tier == SWAPS_IDLE && !order.contains(&entry.model) => (
                    "occupied",
                    Some("the machine keeps its idle model while another can take the work".into()),
                ),
                Ok(rank) if rank.tier == 3 => ("busy", Some("all slots are in use".into())),
                Ok(_) => {
                    if resident == Some(model_id) {
                        slots = total.saturating_sub(host.map_or(0, |h| h.active_requests));
                    }
                    ("ready", None)
                }
                Err(reason) => {
                    let state = match host {
                        Some(h) if !h.available => "off",
                        Some(h) if h.connection == ConnectionState::Offline => "offline",
                        Some(_)
                            if reason.starts_with(OCCUPIED)
                                || reason.starts_with("GPU busy")
                                || reason.starts_with("background model reserved") =>
                        {
                            "occupied"
                        }
                        _ => "not_supported",
                    };
                    (state, Some(reason))
                }
            };
            let ready = state == "ready";
            Some(MachineReadiness {
                host: host_id.to_owned(),
                model: entry.model.clone(),
                ready,
                state,
                reason,
                needs_swap: resident.is_some_and(|id| id != model_id),
                slots: if ready { slots.max(1) } else { 0 },
                vision: model
                    .is_some_and(|m| m.capabilities.contains(&ProfileCapability::VisionInput)),
                context: model.and_then(|m| m.context_length),
            })
        })
        .collect();
    // In the order Auto would try them; the others keep their listed place.
    machines.sort_by_key(|m| {
        let place = order.iter().position(|model| *model == m.model);
        (!m.ready, place.unwrap_or(usize::MAX))
    });
    if let Some(first) = machines.first() {
        result.ready = first.ready;
        result.reason = first.reason.clone();
        result.host = Some(first.host.clone());
        result.model = Some(first.model.clone());
        result.slots = first.slots;
        result.vision = first.vision;
        result.needs_swap = first.needs_swap;
        result.retry_after = match first.state {
            "ready" => None,
            "busy" | "waits_for_chat_model" => Some(10),
            _ => Some(30),
        };
    } else {
        result.reason = Some("no models approved for this client".into());
    }
    result.machines = machines;
    result
}

/// The largest context among approved models refused only because the request
/// is larger than their context, when no approved model can take the request.
/// Clients answer an overflow by compacting; any other error they retry.
pub fn context_overflow(
    config: &RoutingConfig,
    client: &str,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
) -> Option<u32> {
    let policy = config.policy(client);
    let approved = policy.models.as_ref().unwrap_or(&config.models);
    approved
        .iter()
        .filter(|entry| {
            candidate_rank(entry, snapshot, needs, None, policy.follow_pins)
                .is_err_and(|reason| reason.contains(CONTEXT_BELOW))
        })
        .filter_map(|entry| {
            let (host, model) = entry.model.split_once('/')?;
            snapshot
                .hosts
                .iter()
                .find(|h| h.id == host)?
                .models
                .iter()
                .find(|m| m.id == model)?
                .context_length
        })
        .max()
}

/// Only reservation/readiness failures can try another host. No inference is submitted here.
pub(crate) async fn reserve_first<T, F, Fut>(
    choices: Vec<String>,
    mut reserve: F,
) -> Result<(String, T, Vec<String>), Vec<String>>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut failures = Vec::new();
    for candidate in choices {
        match reserve(candidate.clone()).await {
            // Earlier failures explain why a later candidate was chosen.
            Ok(ticket) => return Ok((candidate, ticket, failures)),
            Err(error) => failures.push(format!("{candidate}: {error}")),
        }
    }
    Err(failures)
}

/// Why each approved model (first eight) was not a candidate. Configuration
/// identifiers and Relay's own reasons only; never request text or tool data.
pub fn ineligible_reasons(
    config: &RoutingConfig,
    client: &str,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
) -> Vec<String> {
    let policy = config.policy(client);
    let approved = policy.models.as_ref().unwrap_or(&config.models);
    approved
        .iter()
        .take(8)
        .filter_map(|entry| {
            candidate_rank(entry, snapshot, needs, None, policy.follow_pins)
                .err()
                .map(|reason| format!("{}: {reason}", entry.model))
        })
        .collect()
}

/// Bounded configuration-only diagnostics. Never include request text or tool data.
pub fn rejection_message(
    config: &RoutingConfig,
    client: &str,
    snapshot: &FleetSnapshot,
    needs: &Requirements,
) -> String {
    let policy = config.policy(client);
    let approved = policy.models.as_ref().unwrap_or(&config.models);
    if approved.is_empty() {
        return "No models approved for this client. Add models in Auto routing settings.".into();
    }
    let mut reasons = approved
        .iter()
        .take(8)
        .filter_map(|entry| {
            candidate_rank(entry, snapshot, needs, None, policy.follow_pins)
                .err()
                .map(|reason| format!("{}: {reason}", entry.model))
        })
        .collect::<Vec<_>>();
    if approved.len() > 8 {
        reasons.push(format!(
            "{} further approved models omitted",
            approved.len() - 8
        ));
    }
    format!(
        "No approved available model meets this request. {}. Check Auto routing settings.",
        reasons.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::FleetConfig, fleet::FleetService};

    #[test]
    fn only_opted_in_new_peers_are_reclaimed_and_other_capacity_wins() {
        let (config, mut snapshot, needs) = fixture();
        let host = &mut snapshot.hosts[1];
        host.loaded_model_id = Some("ocr".into());
        host.active_requests = 6;
        host.reclaim.models = vec!["ocr".into()];
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            vec!["desktop/qwen"]
        );
        snapshot.hosts[1].routing_version = 4;
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            vec!["desktop/qwen", "laptop/qwen"]
        );
        snapshot.hosts[0].available = false;
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            vec!["laptop/qwen"]
        );
        snapshot.hosts[1].available = false;
        assert!(candidates(&config, "openbot", &snapshot, &needs, None).is_empty());
        snapshot.hosts[1].available = true;
        snapshot.hosts[1].reclaim.models.clear();
        assert!(candidates(&config, "openbot", &snapshot, &needs, None).is_empty());
    }

    #[test]
    fn free_capacity_beats_busy_affinity_and_supports_declared_parallel_slots() {
        let (config, mut snapshot, needs) = fixture();
        snapshot.hosts[1].active_requests = 1;
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, Some("laptop/qwen"))[0],
            "desktop/qwen"
        );
        snapshot.hosts[1].models[0].parallel_slots = Some(2);
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, Some("laptop/qwen"))[0],
            "laptop/qwen"
        );
        snapshot.hosts[1].routing_version = 2;
        assert!(!candidates(&config, "openbot", &snapshot, &needs, None)
            .contains(&"laptop/qwen".into()));
    }

    #[tokio::test]
    async fn simultaneous_routers_reserve_different_hosts_even_with_the_same_stale_snapshot() {
        use crate::admission::Admissions;
        use std::sync::Arc;
        let pools = Arc::new([
            Arc::new(Admissions::default()),
            Arc::new(Admissions::default()),
        ]);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let pools = pools.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                reserve_first(vec!["host-a/qwen".into(), "host-b/qwen".into()], |model| {
                    let pools = pools.clone();
                    async move {
                        let pool = &pools[usize::from(model.starts_with("host-b"))];
                        let ticket = pool.reserve("qwen", 1, 0)?.into_ticket();
                        // Simulate the peer receiving and atomically claiming the one-use header.
                        pool.claim(&ticket, "qwen")
                    }
                })
                .await
                .unwrap()
            }));
        }
        let a = tasks.remove(0).await.unwrap();
        let b = tasks.remove(0).await.unwrap();
        assert_ne!(a.0, b.0);
        assert!(pools.iter().all(|p| p.reserve("qwen", 1, 0).is_err()));
        drop((a, b));
        assert!(pools.iter().all(|p| p.reserve("qwen", 1, 0).is_ok()));
    }

    #[tokio::test]
    async fn preflight_failure_tries_next_but_never_submits_to_multiple_hosts() {
        let attempts = std::sync::Mutex::new(Vec::new());
        let selected = reserve_first(
            vec!["offline".into(), "ready".into(), "unused".into()],
            |host| {
                attempts.lock().unwrap().push(host.clone());
                async move {
                    if host == "offline" {
                        Err("unreachable".into())
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(selected.0, "ready");
        assert_eq!(*attempts.lock().unwrap(), ["offline", "ready"]);
    }

    #[test]
    fn a_lend_is_refused_while_another_machine_can_serve_every_borrower() {
        let (mut config, mut snapshot, needs) = fixture();
        let approve = |ids: &[&str]| ClientPolicy {
            mode: RouteMode::Auto,
            models: Some(
                ids.iter()
                    .map(|id| ApprovedModel {
                        model: (*id).into(),
                        tools: false,
                    })
                    .collect(),
            ),
            ..ClientPolicy::default()
        };
        for (client, ids) in [
            ("bot", ["desktop/qwen", "laptop/qwen"]),
            ("ocr", ["desktop/ocr", "laptop/ocr"]),
            ("text", ["desktop/text", "laptop/qwen"]),
        ] {
            config.clients.insert(client.into(), approve(&ids));
        }
        for host in &mut snapshot.hosts {
            for id in ["ocr", "text"] {
                let mut model = host.models[0].clone();
                model.id = id.into();
                host.models.push(model);
            }
            host.routing_version = 6;
            host.loaded_model_id = None;
        }
        snapshot.hosts[0].loaded_model_id = Some("qwen".into());
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let both = names(&["ocr", "text"]);
        let ask = |config: &RoutingConfig, snapshot: &FleetSnapshot, who: &[String]| {
            lend_borrowers(config, snapshot, "desktop", "bot", who)
        };
        assert!(ask(&config, &snapshot, &both)
            .unwrap_err()
            .starts_with("not_needed"));
        // The other machine is switched off: only this one can serve them.
        snapshot.hosts[1].available = false;
        assert_eq!(ask(&config, &snapshot, &both).unwrap(), ["ocr", "text"]);
        // Never the lender's own model, the shared list, or the lender itself.
        config
            .clients
            .insert("text".into(), approve(&["desktop/qwen"]));
        assert_eq!(ask(&config, &snapshot, &both).unwrap(), ["ocr"]);
        for who in [names(&[]), names(&["bot"]), names(&["unlisted"])] {
            assert!(ask(&config, &snapshot, &who)
                .unwrap_err()
                .starts_with("invalid_lend"));
        }

        // On a lent machine, idle borrowers may replace each other and nothing else.
        let host = &mut snapshot.hosts[0];
        host.loaded_model_id = Some("ocr".into());
        host.reclaim.lent_models = names(&["ocr", "text"]);
        host.reclaim.models = names(&["ocr", "text"]);
        host.reclaim.lent_until_ms = Some(1);
        let entry = ApprovedModel {
            model: "desktop/text".into(),
            tools: true,
        };
        assert!(candidate_rank(&entry, &snapshot, &needs, None, true).is_ok());
        // A stale request count must not refuse it; the host re-checks.
        snapshot.hosts[0].active_requests = 1;
        assert!(candidate_rank(&entry, &snapshot, &needs, None, true).is_ok());
        snapshot.hosts[0].reclaim.lent_until_ms = None;
        assert!(candidate_rank(&entry, &snapshot, &needs, None, true).is_err());
    }

    fn fixture() -> (RoutingConfig, FleetSnapshot, Requirements) {
        let service = FleetService::new(
            FleetConfig::defaults("WORKSTATION"),
            std::env::temp_dir().join(format!("relay-routing-{}", uuid::Uuid::new_v4())),
        )
        .unwrap();
        let mut snapshot = service.snapshot();
        snapshot.hosts.retain(|h| h.id == snapshot.local_host_id);
        let host = &mut snapshot.hosts[0];
        host.id = "desktop".into();
        host.routing_version = 3;
        host.models = vec![serde_json::from_value(serde_json::json!({
            "id":"qwen", "display_name":"Qwen", "runtime":"llama.cpp", "context_length":131072,
            "capabilities":["chat","responses","vision_input"]
        }))
        .unwrap()];
        let mut second = host.clone();
        second.id = "laptop".into();
        second.connection = ConnectionState::Online;
        second.loaded_model_id = Some("qwen".into());
        snapshot.hosts.push(second);
        let config = RoutingConfig {
            models: vec![
                ApprovedModel {
                    model: "desktop/qwen".into(),
                    tools: true,
                },
                ApprovedModel {
                    model: "laptop/qwen".into(),
                    tools: true,
                },
            ],
            clients: BTreeMap::new(),
            reclaimable_models: vec![],
            ..RoutingConfig::default()
        };
        let needs = Requirements {
            capability: ProfileCapability::Chat,
            vision: false,
            tools: true,
            context: 65536,
            min_context: 65536,
        };
        (config, snapshot, needs)
    }

    #[test]
    fn auto_replaces_only_an_idle_auto_loaded_model() {
        let (config, mut snapshot, needs) = fixture();
        snapshot.hosts.retain(|h| h.id == "desktop");
        let desktop = &mut snapshot.hosts[0];
        desktop.routing_version = 4;
        desktop.connection = ConnectionState::Online;
        let mut other = desktop.models[0].clone();
        other.id = "gemma".into();
        desktop.models.push(other);
        desktop.loaded_model_id = Some("gemma".into());
        // A model the user loaded, or one still in its grace period, blocks Auto.
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
        snapshot.hosts[0].reclaim.auto_idle = true;
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, None),
            ["desktop/qwen"]
        );
        // Requests in flight always block, whatever the flag says.
        snapshot.hosts[0].active_requests = 1;
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
    }

    #[test]
    fn a_side_model_is_routed_beside_a_busy_chat_model() {
        let (mut config, mut snapshot, mut needs) = fixture();
        snapshot.hosts.retain(|h| h.id == "desktop");
        let desktop = &mut snapshot.hosts[0];
        desktop.connection = ConnectionState::Online;
        desktop.routing_version = crate::fleet::SIDE_MODEL_ROUTING_VERSION;
        let docling: crate::domain::ModelProfile = serde_json::from_value(serde_json::json!({
            "id":"docling", "display_name":"Docling", "runtime":"mlx", "context_length":131072,
            "capabilities":["chat","vision_input"], "resource_pool":"documents",
            "priority":"background", "parallel_slots":8
        }))
        .unwrap();
        desktop.models.push(docling);
        // The user's chat model is loaded and busy: a default-pool model would wait.
        desktop.loaded_model_id = Some("qwen".into());
        desktop.active_requests = 2;
        config.models = vec![ApprovedModel {
            model: "desktop/docling".into(),
            tools: false,
        }];
        needs.tools = false;
        needs.vision = true;
        assert_eq!(
            candidates(&config, "recall_docling", &snapshot, &needs, None),
            ["desktop/docling"]
        );
        // A side model is never a background reclaim candidate.
        assert!(!snapshot.hosts[0].models[1].is_manual_chat_model());
        // A peer that predates side models would displace the chat model.
        snapshot.hosts[0].routing_version = 6;
        assert!(candidates(&config, "recall_docling", &snapshot, &needs, None).is_empty());
    }

    /// Desktop runs qwen, the laptop has qwen and gemma and is pinned to gemma.
    fn pinned_fixture() -> (RoutingConfig, FleetSnapshot, Requirements) {
        let (config, _, needs) = fixture();
        let mut snapshot = manual_fixture();
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        laptop.pinned_model_id = Some("gemma".into());
        (config, snapshot, needs)
    }

    #[test]
    fn auto_uses_the_pinned_model_of_a_machine_and_skips_it_when_off() {
        let (config, mut snapshot, needs) = pinned_fixture();
        let choices = |snapshot: &FleetSnapshot| {
            let resolved = config.resolved("openbot", None, snapshot);
            candidates(&resolved, "openbot", snapshot, &needs, None)
        };
        // The pin outranks the unpinned machine, listed first or not.
        assert_eq!(choices(&snapshot), ["laptop/gemma", "desktop/qwen"]);
        let mut listed_order = config.clone();
        listed_order.pins_first = false;
        let resolved = listed_order.resolved("openbot", None, &snapshot);
        assert_eq!(
            candidates(&resolved, "openbot", &snapshot, &needs, None),
            ["desktop/qwen", "laptop/gemma"]
        );
        // Off, asleep or occupied, the pinned machine falls back to the other one.
        for change in [
            (|h| h.available = false) as fn(&mut crate::domain::HostStatus),
            |h| h.connection = ConnectionState::Offline,
            |h| h.loaded_model_id = Some("qwen".into()),
        ] {
            let mut unusable = snapshot.clone();
            change(&mut unusable.hosts[1]);
            assert_eq!(choices(&unusable), ["desktop/qwen"]);
        }
        // The model someone loaded by hand serves the bots once it is the pin.
        snapshot.hosts[0].available = false;
        snapshot.hosts[1].loaded_model_id = Some("gemma".into());
        assert_eq!(choices(&snapshot), ["laptop/gemma"]);
        snapshot.hosts[1].available = false;
        assert!(choices(&snapshot).is_empty());
        snapshot.hosts[1].available = true;
        snapshot.hosts[1].pinned_model_id = None;
        snapshot.hosts[1].loaded_model_id = None;
        assert_eq!(choices(&snapshot), ["laptop/qwen"]);
        // A pin to a profile that no longer exists changes nothing.
        snapshot.hosts[1].pinned_model_id = Some("gone".into());
        assert_eq!(choices(&snapshot), ["laptop/qwen"]);
    }

    #[test]
    fn a_client_that_ignores_pins_keeps_its_own_models() {
        let (mut config, snapshot, needs) = pinned_fixture();
        config.clients.insert(
            "recall_text".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                follow_pins: false,
                ..ClientPolicy::default()
            },
        );
        let resolved = config.resolved("recall_text", None, &snapshot);
        assert_eq!(
            candidates(&resolved, "recall_text", &snapshot, &needs, None),
            ["desktop/qwen", "laptop/qwen"]
        );
    }

    #[test]
    fn a_pin_leaves_background_models_alone() {
        let (mut config, mut snapshot, mut needs) = pinned_fixture();
        let laptop = &mut snapshot.hosts[1];
        let mut ocr = laptop.models[0].clone();
        ocr.id = "ocr".into();
        laptop.models.push(ocr);
        laptop.reclaim.models = vec!["ocr".into()];
        laptop.routing_version = crate::fleet::PIN_ROUTING_VERSION;
        config.models = vec![ApprovedModel {
            model: "laptop/ocr".into(),
            tools: false,
        }];
        needs.tools = false;
        let resolved = config.resolved("recall_ocr", None, &snapshot);
        assert_eq!(
            candidates(&resolved, "recall_ocr", &snapshot, &needs, None),
            ["laptop/ocr"]
        );
        // With the pinned model loaded, the machine is still asked, so that it can
        // count the wait and free itself. An older one never starts counting.
        let laptop = &mut snapshot.hosts[1];
        laptop.loaded_model_id = Some("gemma".into());
        laptop.reclaim.reserved = true;
        assert_eq!(
            candidates(&resolved, "recall_ocr", &snapshot, &needs, None),
            ["laptop/ocr"]
        );
        snapshot.hosts[1].routing_version = 7;
        assert!(candidates(&resolved, "recall_ocr", &snapshot, &needs, None).is_empty());
        snapshot.hosts[1].routing_version = crate::fleet::PIN_ROUTING_VERSION;
        snapshot.hosts[1].available = false;
        assert!(candidates(&resolved, "recall_ocr", &snapshot, &needs, None).is_empty());
    }

    #[test]
    fn a_model_name_goes_to_any_machine_that_is_on_and_has_it() {
        let (mut config, mut snapshot, needs) = pinned_fixture();
        let entry = |model: &str| ApprovedModel {
            model: model.into(),
            tools: true,
        };
        config
            .model_groups
            .insert("gemma".into(), vec![entry("laptop/gemma")]);
        config.model_groups.insert(
            "qwen".into(),
            vec![entry("laptop/qwen"), entry("desktop/qwen")],
        );
        config.validate().unwrap();
        let named =
            |name: &str| config.requested_group(format!(r#"{{"model":"{name}"}}"#).as_bytes());
        assert_eq!(named("qwen").as_deref(), Some("qwen"));
        assert_eq!(named("agentrelay"), None);
        assert_eq!(config.requested_group(b"not json"), None);
        let choices = |group: &str, snapshot: &FleetSnapshot| {
            let resolved = config.resolved("mausbot", Some(group), snapshot);
            candidates(&resolved, "mausbot", snapshot, &needs, None)
        };
        // Pinned to gemma, the laptop never answers for qwen.
        assert_eq!(choices("qwen", &snapshot), ["desktop/qwen"]);
        assert_eq!(choices("gemma", &snapshot), ["laptop/gemma"]);
        snapshot.hosts[1].pinned_model_id = None;
        snapshot.hosts[0].available = false;
        assert_eq!(choices("qwen", &snapshot), ["laptop/qwen"]);

        for bad in ["agentrelay", "Mistral", "host/model", ""] {
            let mut config = config.clone();
            config
                .model_groups
                .insert(bad.into(), vec![entry("desktop/qwen")]);
            assert!(config.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn pins_and_model_names_are_absent_from_saved_settings_until_used() {
        let mut config = RoutingConfig::default();
        config.clients.insert("pi".into(), ClientPolicy::default());
        let saved = serde_json::to_value(&config).unwrap();
        assert!(saved.get("model_groups").is_none());
        assert!(saved.get("pins_first").is_none());
        assert!(saved["clients"]["pi"].get("follow_pins").is_none());
        let read: RoutingConfig = serde_json::from_value(saved).unwrap();
        assert!(read.clients["pi"].follow_pins);
    }

    #[test]
    fn a_named_model_never_runs_on_a_machine_that_is_off() {
        let (_, mut snapshot, _) = pinned_fixture();
        let served = |snapshot: &FleetSnapshot, host: &str, model: &str| {
            named_host(snapshot, host, model)
                .map(|h| h.id.clone())
                .map_err(|(code, _)| code)
        };
        snapshot.hosts[1].pinned_model_id = None;
        assert_eq!(served(&snapshot, "laptop", "qwen").unwrap(), "laptop");
        for change in [
            (|h| h.available = false) as fn(&mut crate::domain::HostStatus),
            |h| h.connection = ConnectionState::Offline,
        ] {
            let mut changed = snapshot.clone();
            change(&mut changed.hosts[1]);
            assert_eq!(served(&changed, "laptop", "qwen").unwrap(), "desktop");
        }
        snapshot.hosts[1].available = false;
        assert_eq!(
            served(&snapshot, "laptop", "gemma"),
            Err("host_unavailable")
        );
        assert_eq!(served(&snapshot, "nowhere", "qwen"), Err("unknown_host"));
        // The substitute is Off too, or pinned to another chat model.
        snapshot.hosts[1].available = true;
        snapshot.hosts[0].available = false;
        snapshot.hosts[1].pinned_model_id = Some("gemma".into());
        assert_eq!(
            served(&snapshot, "desktop", "qwen"),
            Err("host_unavailable")
        );
    }

    #[test]
    fn manual_uses_the_pin_before_the_last_loaded_model() {
        let mut snapshot = manual_fixture();
        snapshot.hosts[1].selected_model_id = Some("qwen".into());
        snapshot.hosts[1].pinned_model_id = Some("gemma".into());
        assert_eq!(
            manual_target(&snapshot, "laptop/qwen").unwrap(),
            "laptop/gemma"
        );
    }

    fn manual_fixture() -> FleetSnapshot {
        let (_, mut snapshot, _) = fixture();
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        let mut other = laptop.models[0].clone();
        other.id = "gemma".into();
        let mut embed: crate::domain::ModelProfile = serde_json::from_value(serde_json::json!({
            "id":"embed", "display_name":"Embed", "runtime":"llama.cpp", "context_length":8192,
            "capabilities":["embeddings"], "resource_pool":"cpu"
        }))
        .unwrap();
        embed.kind = WorkloadKind::Text;
        laptop.models.extend([other, embed]);
        laptop.loaded_model_id = None;
        snapshot
    }

    #[test]
    fn manual_routes_follow_the_machine_selection_not_the_saved_profile() {
        let mut snapshot = manual_fixture();
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        laptop.selected_model_id = Some("gemma".into());
        assert_eq!(
            manual_target(&snapshot, "laptop/qwen").unwrap(),
            "laptop/gemma"
        );
    }

    #[test]
    fn manual_routes_fall_back_to_the_saved_profile_without_a_usable_selection() {
        let mut snapshot = manual_fixture();
        assert_eq!(
            manual_target(&snapshot, "laptop/qwen").unwrap(),
            "laptop/qwen"
        );
        // A renamed or removed selection falls back too.
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        laptop.selected_model_id = Some("renamed".into());
        assert_eq!(
            manual_target(&snapshot, "laptop/qwen").unwrap(),
            "laptop/qwen"
        );
        let error = manual_target(&snapshot, "laptop/removed").unwrap_err();
        assert!(error.contains("No model is selected"), "{error}");
    }

    #[test]
    fn manual_routes_never_replace_a_different_loaded_model() {
        let mut snapshot = manual_fixture();
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        laptop.selected_model_id = Some("qwen".into());
        laptop.loaded_model_id = Some("gemma".into());
        let error = manual_target(&snapshot, "laptop/qwen").unwrap_err();
        assert!(error.contains("is running gemma"), "{error}");
        // A CPU embedding service does not occupy the machine.
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        laptop.loaded_model_id = Some("embed".into());
        assert_eq!(
            manual_target(&snapshot, "laptop/qwen").unwrap(),
            "laptop/qwen"
        );
    }

    #[test]
    fn manual_routes_report_offline_machines() {
        let mut snapshot = manual_fixture();
        let laptop = snapshot
            .hosts
            .iter_mut()
            .find(|h| h.id == "laptop")
            .unwrap();
        laptop.connection = ConnectionState::Offline;
        assert!(manual_target(&snapshot, "laptop/qwen")
            .unwrap_err()
            .contains("offline"));
        assert!(manual_target(&snapshot, "missing/qwen").is_err());
        assert!(manual_target(&snapshot, "no-slash").is_err());
    }

    #[test]
    fn preferred_order_returns_to_the_first_host_once_it_is_eligible() {
        let (mut config, mut snapshot, needs) = fixture();
        config.clients.insert(
            "openbot".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                models: None,
                minimum_context: 65536,
                prefer_order: true,
                max_concurrent: None,
                reasoning_effort: None,
                ..ClientPolicy::default()
            },
        );
        // The bot fell back to the laptop while the desktop was busy with a game.
        snapshot.hosts[0].gpu_activity = Some(crate::gpu_activity::GpuActivity {
            busy: true,
            external_percent: Some(85.0),
            sampled_at_ms: crate::fleet::now_ms(),
        });
        let sticky = Some("laptop/qwen");
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, sticky),
            ["laptop/qwen"]
        );
        // The desktop is eligible again (cold): it wins over the loaded, sticky laptop.
        snapshot.hosts[0].gpu_activity = None;
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, sticky),
            ["desktop/qwen", "laptop/qwen"]
        );
        // A reclaimable background model on the desktop also counts as eligible.
        snapshot.hosts[0].routing_version = 4;
        snapshot.hosts[0].loaded_model_id = Some("ocr".into());
        snapshot.hosts[0].active_requests = 4;
        snapshot.hosts[0].reclaim.models = vec!["ocr".into()];
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, sticky)[0],
            "desktop/qwen"
        );
        // Clients without the flag keep loaded-first stickiness.
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, sticky)[0],
            "laptop/qwen"
        );
    }

    #[test]
    fn prefer_order_is_omitted_when_false_and_defaults_off() {
        let policy: ClientPolicy =
            serde_json::from_value(serde_json::json!({"mode":"auto"})).unwrap();
        assert!(!policy.prefer_order);
        assert!(serde_json::to_value(&policy)
            .unwrap()
            .get("prefer_order")
            .is_none());
    }

    #[test]
    fn loaded_first_then_sticky_then_approved_order() {
        let (config, mut snapshot, needs) = fixture();
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, None),
            ["laptop/qwen", "desktop/qwen"]
        );
        snapshot.hosts[0].loaded_model_id = Some("qwen".into());
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, None)[0],
            "desktop/qwen"
        );
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, Some("laptop/qwen"))[0],
            "laptop/qwen"
        );
    }

    #[test]
    fn a_resident_speech_worker_does_not_occupy_the_host() {
        let (config, mut snapshot, needs) = fixture();
        let tts: crate::domain::ModelProfile = serde_json::from_value(serde_json::json!({
            "id": "kokoro-tts", "display_name": "Kokoro", "runtime": "coreml",
            "kind": "worker", "capabilities": ["http_service", "text_to_speech"],
            "resource_pool": "speech"
        }))
        .unwrap();
        snapshot.hosts[0].models.push(tts.clone());
        snapshot.hosts[0].loaded_model_id = Some("kokoro-tts".into());
        // The desktop can still cold-start its chat model next to the speech worker.
        assert!(
            candidates(&config, "hermes", &snapshot, &needs, None).contains(&"desktop/qwen".into())
        );
        // A worker sharing the default pool would occupy it.
        snapshot.hosts[0].models.last_mut().unwrap().resource_pool = "default".into();
        assert!(!candidates(&config, "hermes", &snapshot, &needs, None)
            .contains(&"desktop/qwen".into()));
    }

    #[test]
    fn unavailable_offline_and_older_peers_are_excluded() {
        let (config, mut snapshot, needs) = fixture();
        snapshot.hosts[0].available = false;
        snapshot.hosts[1].connection = ConnectionState::Offline;
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
        snapshot.hosts[1].connection = ConnectionState::Online;
        snapshot.hosts[1].routing_version = 0;
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
    }

    #[test]
    fn outside_gpu_load_excludes_even_a_loaded_sticky_model() {
        let (config, mut snapshot, needs) = fixture();
        snapshot.hosts[1].gpu_activity = Some(crate::gpu_activity::GpuActivity {
            busy: true,
            external_percent: Some(85.0),
            sampled_at_ms: crate::fleet::now_ms(),
        });
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, Some("laptop/qwen")),
            ["desktop/qwen"]
        );
        snapshot.hosts[1]
            .gpu_activity
            .as_mut()
            .unwrap()
            .sampled_at_ms = 0;
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, None)[0],
            "laptop/qwen"
        );
    }

    #[test]
    fn cold_start_never_evicts_or_interrupts_busy_hosts() {
        let (config, mut snapshot, needs) = fixture();
        snapshot.hosts[0].loaded_model_id = Some("other".into());
        snapshot.hosts[1].loaded_model_id = None;
        snapshot.hosts[1].active_requests = 1;
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
        snapshot.hosts[1].active_requests = 0;
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, None),
            ["laptop/qwen"]
        );
    }

    #[test]
    fn cpu_embeddings_do_not_make_an_idle_gpu_ineligible() {
        let (config, mut snapshot, needs) = fixture();
        snapshot.hosts[0].models.push(
            serde_json::from_value(serde_json::json!({
                "id":"embed", "display_name":"Embedding", "runtime":"llama.cpp",
                "resource_pool":"cpu", "capabilities":["embeddings"]
            }))
            .unwrap(),
        );
        snapshot.hosts[0].loaded_model_id = Some("embed".into());
        snapshot.hosts[0].active_requests = 1;
        assert!(
            candidates(&config, "hermes", &snapshot, &needs, None).contains(&"desktop/qwen".into())
        );
    }

    #[test]
    fn request_capabilities_and_context_must_be_explicitly_supported() {
        let (mut config, mut snapshot, mut needs) = fixture();
        config.models[0].tools = false;
        snapshot.hosts[1].models[0].context_length = None;
        assert!(candidates(&config, "codex", &snapshot, &needs, None).is_empty());
        config.models[0].tools = true;
        needs.vision = true;
        snapshot.hosts[0].models[0]
            .capabilities
            .retain(|c| *c != ProfileCapability::VisionInput);
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
        needs.vision = false;
        needs.capability = ProfileCapability::AnthropicMessages;
        assert!(candidates(&config, "claude_code", &snapshot, &needs, None).is_empty());
        needs.capability = ProfileCapability::Chat;
        needs.context = 262144;
        needs.min_context = 262144;
        assert!(candidates(&config, "hermes", &snapshot, &needs, None).is_empty());
    }

    #[test]
    fn empty_client_override_does_not_fall_back_to_shared_list() {
        let (mut config, snapshot, needs) = fixture();
        config.clients.insert(
            "opencode".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                models: Some(vec![]),
                minimum_context: 65536,
                prefer_order: false,
                max_concurrent: None,
                reasoning_effort: None,
                ..ClientPolicy::default()
            },
        );
        assert!(candidates(&config, "opencode_cli", &snapshot, &needs, None).is_empty());
        assert_eq!(
            candidates(&config, "hermes", &snapshot, &needs, None).len(),
            2
        );
        config.models.push(config.models[0].clone());
        assert!(config.validate().is_err());
    }

    #[test]
    fn request_parser_checks_media_tool_schemas_and_output_reservation() {
        let needs = Requirements::parse("chat/completions", br#"{"messages":[{"content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,xyz"}}]}],"tools":[{}],"max_tokens":32768}"#,16384).unwrap();
        assert!(needs.vision && needs.tools);
        assert!(needs.context >= 16384 + 32768);
        assert!(Requirements::parse(
            "chat/completions",
            br#"{"messages":[{"type":"input_audio"}]}"#,
            16384
        )
        .is_err());
        assert!(Requirements::parse("embeddings", b"{}", 65536).is_err());
        assert!(Requirements::parse("responses", b"invalid", 65536).is_err());
    }

    #[test]
    fn ordinary_tool_history_does_not_count_every_byte_as_a_token() {
        let (config, snapshot, _) = fixture();
        // A document/tool conversation that the old byte upper bound rejected
        // at 128K despite fitting comfortably with a 32K output reservation.
        let body = serde_json::to_vec(&serde_json::json!({
            "messages": [
                {"role":"user", "content":"Summarize this document. ".repeat(4000)},
                {"role":"assistant", "tool_calls":[{"id":"synthetic", "type":"function", "function":{"name":"lookup", "arguments":"{}"}}]},
                {"role":"tool", "tool_call_id":"synthetic", "content":"The lookup returned this document entry. ".repeat(1300)}
            ],
            "tools":[{"type":"function", "function":{"name":"lookup", "parameters":{"type":"object","properties":{}}}}],
            "max_tokens":32768
        })).unwrap();
        assert!(body.len() > 131072);
        let needs = Requirements::parse("chat/completions", &body, 65536).unwrap();
        assert!(needs.tools);
        assert!((65536..100000).contains(&needs.context));
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None)[0],
            "laptop/qwen"
        );
    }

    #[test]
    fn context_guard_still_refuses_minimum_unicode_and_schema_keys() {
        let (config, snapshot, _) = fixture();
        for body in [
            serde_json::json!({"messages":[{"content":"plain text ".repeat(80000)}]}),
            serde_json::json!({"messages":[{"content":"漢".repeat(200000)}]}),
            serde_json::json!({"tools":[{"parameters":{"properties":{ "x".repeat(800000): {"type":"string"}}}}]}),
        ] {
            let needs = Requirements::parse(
                "chat/completions",
                &serde_json::to_vec(&body).unwrap(),
                65536,
            )
            .unwrap();
            assert!(candidates(&config, "openbot", &snapshot, &needs, None).is_empty());
            // Refused only for size: clients get a context-length error and compact.
            assert_eq!(
                context_overflow(&config, "openbot", &snapshot, &needs),
                Some(131072)
            );
        }
        let needs = Requirements::parse("chat/completions", b"{}", 262144).unwrap();
        assert_eq!(needs.context, 262144);
        assert!(candidates(&config, "openbot", &snapshot, &needs, None).is_empty());
        // The output reservation ranks models but does not refuse them.
        let needs = Requirements::parse(
            "chat/completions",
            br#"{"messages":[], "max_tokens":131072}"#,
            65536,
        )
        .unwrap();
        assert!(needs.context > 131072);
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None).len(),
            2
        );
    }

    #[test]
    fn long_agent_thread_is_left_to_the_runtime_not_refused_by_the_estimate() {
        let (mut config, mut snapshot, _) = fixture();
        // An OpenCode thread of tool JSON, paths and English: about four
        // characters per real token, 85,000 tokens in about 340,000 characters.
        let turn = serde_json::json!([
            {"role":"assistant", "content":"I checked the configuration and the logs for the last run. ", "tool_calls":[{"id":"call_0042", "type":"function", "function":{"name":"read", "arguments":"{\"path\":\"/workspace/src/config/settings.json\"}"}}]},
            {"role":"tool", "tool_call_id":"call_0042", "content":"{\"retries\": 3, \"timeout_seconds\": 30, \"endpoint\": \"local\", \"notes\": \"The scheduler reads this file at startup.\"}"}
        ]);
        let turn_len = serde_json::to_string(&turn).unwrap().len();
        let messages: Vec<serde_json::Value> = std::iter::repeat_n(turn, 340_000 / turn_len)
            .flat_map(|t| t.as_array().unwrap().clone())
            .collect();
        let body = serde_json::to_vec(&serde_json::json!({
            "messages": messages,
            "tools":[{"type":"function", "function":{"name":"read", "parameters":{"type":"object","properties":{}}}}],
            "max_tokens":16384
        }))
        .unwrap();
        let needs = Requirements::parse("chat/completions", &body, 65536).unwrap();
        // The high estimate plus OpenCode's output reservation exceeds 131,072;
        // the low estimate does not.
        assert!(needs.context > 131072, "{}", needs.context);
        assert!(needs.min_context < 100_000, "{}", needs.min_context);
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            ["laptop/qwen", "desktop/qwen"]
        );
        assert_eq!(
            context_overflow(&config, "openbot", &snapshot, &needs),
            None
        );

        // A model that fits fully comes first; among the rest the largest
        // context leads, even against list order.
        snapshot.hosts[0].models[0].context_length = Some(262144);
        config.clients.insert(
            "openbot".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                models: Some(vec![config.models[1].clone(), config.models[0].clone()]),
                minimum_context: 65536,
                prefer_order: true,
                ..ClientPolicy::default()
            },
        );
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            ["desktop/qwen", "laptop/qwen"]
        );
        snapshot.hosts[0].models[0].context_length = Some(98304);
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            ["laptop/qwen", "desktop/qwen"]
        );
    }

    #[test]
    fn encoded_images_do_not_count_as_text() {
        let body = |url: &str| {
            serde_json::to_vec(&serde_json::json!({"messages":[{"content":[{"type":"image_url", "image_url":{"url":url}}]}]})).unwrap()
        };
        let short = Requirements::parse(
            "chat/completions",
            &body("data:image/png;base64,xxx"),
            16384,
        )
        .unwrap();
        let large = Requirements::parse(
            "chat/completions",
            &body(&format!("data:image/png;base64,{}", "x".repeat(500000))),
            16384,
        )
        .unwrap();
        assert!(large.vision);
        assert_eq!(large.context, short.context);
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend(width.to_be_bytes());
        b.extend(height.to_be_bytes());
        b.extend([8, 6, 0, 0, 0]);
        b
    }

    fn data_url(mime: &str, bytes: &[u8]) -> String {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        format!("data:{mime};base64,{data}")
    }

    #[test]
    fn image_formats_report_their_dimensions() {
        assert_eq!(image_dimensions(&png(1920, 1080)), Some((1920, 1080)));
        // JPEG: APP0 segment, then a baseline frame header.
        let jpeg = [
            &[0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0][..],
            &[0xff, 0xc0, 0, 11, 8, 0x02, 0xd0, 0x05, 0x00, 3, 0][..],
        ]
        .concat();
        assert_eq!(image_dimensions(&jpeg), Some((1280, 720)));
        let gif = b"GIF89a\x40\x01\xf0\x00";
        assert_eq!(image_dimensions(gif), Some((320, 240)));
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
        webp.extend([0x7f, 0x07, 0x00, 0x37, 0x04, 0x00]);
        assert_eq!(image_dimensions(&webp), Some((1920, 1080)));
        assert_eq!(image_dimensions(b"not an image"), None);
        assert_eq!(image_dimensions(&png(0, 10)), None);
    }

    #[test]
    fn inline_images_are_estimated_from_their_size_in_every_api_shape() {
        let url = data_url("image/png", &png(1920, 1080));
        let screenshot = 69 * 39 + 4;
        for (path, body) in [
            (
                "chat/completions",
                serde_json::json!({"type":"image_url","image_url":{"url":url}}),
            ),
            (
                "responses",
                serde_json::json!({"type":"input_image","image_url":url}),
            ),
            (
                "messages",
                serde_json::json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":url.split_once(",").unwrap().1}}),
            ),
        ] {
            let needs = Requirements::parse(
                path,
                &serde_json::to_vec(&serde_json::json!({"x": [body], "max_tokens": 0})).unwrap(),
                1,
            )
            .unwrap();
            assert!(needs.vision);
            // The image plus a small amount of JSON framing.
            assert!(
                (screenshot..screenshot + 64).contains(&(u64::from(needs.context) - 2048)),
                "{path}: {}",
                needs.context
            );
        }
        // Remote and unreadable images keep the conservative reservation.
        let remote = Requirements::parse(
            "chat/completions",
            br#"{"x":[{"type":"image_url","image_url":{"url":"https://example.invalid/a.png"}}],"max_tokens":0}"#,
            1,
        )
        .unwrap();
        assert!(remote.context >= 16384 + 2048);
    }

    #[test]
    fn a_screenshot_heavy_agent_history_fits_a_128k_model() {
        let (config, snapshot, _) = fixture();
        // An OpenBot-style computer-use history: one 1080p screenshot per turn.
        // The fixed 16K-per-image reservation estimated this above 260K tokens.
        let url = data_url("image/png", &png(1920, 1080));
        let messages: Vec<_> = (0..15)
            .map(|_| {
                serde_json::json!({"role":"user","content":[
                    {"type":"text","text":"Clicked the button. ".repeat(100)},
                    {"type":"image_url","image_url":{"url":url}}
                ]})
            })
            .collect();
        let body = serde_json::to_vec(&serde_json::json!({
            "messages": messages,
            "tools":[{"type":"function","function":{"name":"click","parameters":{"type":"object","properties":{}}}}],
            "max_tokens":8192
        }))
        .unwrap();
        let needs = Requirements::parse("chat/completions", &body, 65536).unwrap();
        assert!(needs.vision && needs.tools);
        assert!(
            (65536..131072).contains(&needs.context),
            "{}",
            needs.context
        );
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None)[0],
            "laptop/qwen"
        );
    }

    #[test]
    fn rejections_explain_gpu_and_context_without_request_content() {
        let (config, mut snapshot, mut needs) = fixture();
        snapshot.hosts[0].gpu_activity = Some(crate::gpu_activity::GpuActivity {
            busy: true,
            external_percent: Some(85.0),
            sampled_at_ms: crate::fleet::now_ms(),
        });
        needs.context = 150000;
        needs.min_context = 150000;
        let message = rejection_message(&config, "openbot", &snapshot, &needs);
        assert!(message.contains("desktop/qwen: GPU busy"));
        assert!(message.contains("laptop/qwen: context capacity 131072"));
        assert!(message.contains("150000"));
        assert!(candidates(&config, "openbot", &snapshot, &needs, None).is_empty());
        assert!(
            rejection_message(&RoutingConfig::default(), "openbot", &snapshot, &needs)
                .contains("No models approved")
        );
    }

    #[test]
    fn config_defined_clients_get_their_own_auto_list() {
        let (mut config, snapshot, needs) = fixture();
        config.clients.insert(
            "recall_ocr".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                models: Some(vec![ApprovedModel {
                    model: "laptop/qwen".into(),
                    tools: true,
                }]),
                ..ClientPolicy::default()
            },
        );
        config.validate().expect("config client accepted");
        assert!(config.knows_client("recall_ocr"));
        assert!(config.is_config_client("recall_ocr"));
        assert!(!config.is_config_client("openbot"));
        assert!(!config.knows_client("recall_text"));
        assert_eq!(
            candidates(&config, "recall_ocr", &snapshot, &needs, None),
            vec!["laptop/qwen"]
        );

        let mut pinned = config.clone();
        pinned.clients.get_mut("recall_ocr").unwrap().mode = RouteMode::Pinned;
        assert!(pinned.validate().unwrap_err().contains("must use Auto"));

        for bad in [
            "Recall",
            "1ocr",
            "recall-ocr",
            "",
            &"x".repeat(33),
            "opencode_cli",
        ] {
            let mut invalid = config.clone();
            invalid.clients.insert(
                bad.to_string(),
                ClientPolicy {
                    mode: RouteMode::Auto,
                    ..ClientPolicy::default()
                },
            );
            assert!(invalid.validate().is_err(), "{bad:?} must be rejected");
        }

        let mut reserved = config.clone();
        reserved.clients.insert(
            "openai".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                ..ClientPolicy::default()
            },
        );
        assert!(reserved.validate().unwrap_err().contains("reserved"));

        let mut hot = config.clone();
        hot.clients.get_mut("recall_ocr").unwrap().temperature = Some(2.5);
        assert!(hot.validate().unwrap_err().contains("temperature"));
        hot.clients.get_mut("recall_ocr").unwrap().temperature = Some(0.4);
        hot.clients
            .get_mut("recall_ocr")
            .unwrap()
            .allow_request_temperature = true;
        hot.validate().expect("temperature settings accepted");
        let saved: RoutingConfig =
            serde_json::from_value(serde_json::to_value(&hot).unwrap()).unwrap();
        assert!(saved.policy("recall_ocr").allow_request_temperature);
        assert_eq!(saved.policy("recall_ocr").temperature, Some(0.4));

        let mut crowded = config.clone();
        for i in 0..MAX_CONFIG_CLIENTS {
            crowded.clients.insert(
                format!("extra_{i}"),
                ClientPolicy {
                    mode: RouteMode::Auto,
                    ..ClientPolicy::default()
                },
            );
        }
        assert!(crowded.validate().unwrap_err().contains("at most"));
    }

    #[test]
    fn readiness_names_the_machine_and_what_it_would_swap() {
        let (mut config, mut snapshot, _) = pinned_fixture();
        for host in &mut snapshot.hosts {
            let mut ocr = host.models[0].clone();
            ocr.id = "ocr".into();
            ocr.parallel_slots = Some(4);
            host.models.push(ocr);
            host.reclaim.models = vec!["ocr".into()];
            host.routing_version = crate::fleet::ROUTING_VERSION;
            host.loaded_model_id = None;
        }
        let entry = |model: &str| ApprovedModel {
            model: model.into(),
            tools: false,
        };
        let list = |models: Vec<ApprovedModel>| ClientPolicy {
            mode: RouteMode::Auto,
            models: Some(models),
            minimum_context: 16_384,
            prefer_order: true,
            ..Default::default()
        };
        config.clients.insert(
            "recall_ocr".into(),
            list(vec![entry("laptop/ocr"), entry("desktop/ocr")]),
        );
        config
            .clients
            .insert("recall_text".into(), list(vec![entry("laptop/qwen")]));
        let ocr = |snapshot: &FleetSnapshot| readiness(&config, "recall_ocr", snapshot);

        // Both machines are free, so both can take work.
        let both = ocr(&snapshot);
        assert!(both.ready && !both.needs_swap && both.retry_after.is_none());
        assert_eq!(both.model.as_deref(), Some("laptop/ocr"));
        assert_eq!(both.slots, 4);
        assert!(both.machines.iter().all(|m| m.ready));
        // The reading list reports the pinned model.
        let text = readiness(&config, "recall_text", &snapshot);
        assert_eq!(text.model.as_deref(), Some("laptop/gemma"));

        // A chat model on the laptop: the desktop takes the work without a swap.
        snapshot.hosts[1].loaded_model_id = Some("gemma".into());
        snapshot.hosts[1].reclaim.can_make_room = true;
        let desktop = ocr(&snapshot);
        assert_eq!(desktop.host.as_deref(), Some("desktop"));
        assert!(desktop.ready && !desktop.needs_swap);
        assert_eq!(desktop.machines[1].state, "waits_for_chat_model");

        // The laptop is the only machine left, so it swaps once its model is unused.
        snapshot.hosts[0].available = false;
        let swap = ocr(&snapshot);
        assert!(swap.ready && swap.needs_swap);
        assert_eq!(swap.host.as_deref(), Some("laptop"));
        assert_eq!(swap.machines[1].state, "off");
        snapshot.hosts[1].reclaim.can_make_room = false;
        let waits = ocr(&snapshot);
        assert!(!waits.ready && waits.retry_after.is_some() && waits.slots == 0);
        assert_eq!(waits.machines[0].state, "waits_for_chat_model");

        // Slots in use count, and an unknown client is an answer, not an error.
        snapshot.hosts[1].loaded_model_id = Some("ocr".into());
        snapshot.hosts[1].active_requests = 3;
        assert_eq!(ocr(&snapshot).slots, 1);
        snapshot.hosts[1].active_requests = 4;
        assert_eq!(ocr(&snapshot).machines[0].state, "busy");
        snapshot.hosts[1].connection = ConnectionState::Offline;
        assert_eq!(ocr(&snapshot).machines[0].state, "offline");
        assert!(!readiness(&config, "nobody", &snapshot).ready);
    }

    #[test]
    fn an_idle_model_is_replaced_only_after_every_other_choice() {
        let (mut config, mut snapshot, needs) = pinned_fixture();
        config.clients.insert(
            "openbot".into(),
            ClientPolicy {
                mode: RouteMode::Auto,
                prefer_order: true,
                ..Default::default()
            },
        );
        for host in &mut snapshot.hosts {
            host.display_name = host.id.clone();
            let mut narrator = host.models[0].clone();
            narrator.id = "narrator".into();
            narrator.display_name = "Narrator".into();
            narrator.kind = WorkloadKind::Worker;
            host.models.push(narrator);
            host.routing_version = crate::fleet::ROUTING_VERSION;
            host.pinned_model_id = None;
            host.loaded_model_id = Some("narrator".into());
        }
        let choices =
            |snapshot: &FleetSnapshot| candidates(&config, "openbot", snapshot, &needs, None);
        let in_use =
            |snapshot: &FleetSnapshot| machines_in_use(&config, "openbot", snapshot, &needs);
        let named =
            |host: &crate::domain::HostStatus| format!("{} is running Narrator", host.display_name);
        // Both models are in use: the request waits, and the refusal names them.
        assert!(choices(&snapshot).is_empty());
        assert_eq!(
            in_use(&snapshot),
            [named(&snapshot.hosts[0]), named(&snapshot.hosts[1])]
        );
        // The first is idle, so it makes way.
        snapshot.hosts[0].reclaim.swap_idle = true;
        assert_eq!(choices(&snapshot), ["desktop/qwen"]);
        assert_eq!(in_use(&snapshot), [named(&snapshot.hosts[1])]);
        // A machine that need not unload anything goes first, listed second or not.
        snapshot.hosts[1].loaded_model_id = None;
        assert_eq!(choices(&snapshot), ["laptop/qwen", "desktop/qwen"]);
        // Queued work leaves the idle model alone while the other machine is there.
        let queued =
            |snapshot: &FleetSnapshot| for_queued_work(choices(snapshot), snapshot, &needs);
        assert_eq!(queued(&snapshot), ["laptop/qwen"]);
        let ready = readiness(&config, "openbot", &snapshot);
        assert_eq!(ready.host.as_deref(), Some("laptop"));
        snapshot.hosts[1].available = false;
        assert_eq!(queued(&snapshot), ["desktop/qwen"]);
        let ready = readiness(&config, "openbot", &snapshot);
        assert!(ready.ready && ready.needs_swap);
        assert!(in_use(&snapshot).is_empty());
        // A pin on the machine is the user's choice and comes first.
        snapshot.hosts[1].available = true;
        snapshot.hosts[0].pinned_model_id = Some("qwen".into());
        assert_eq!(choices(&snapshot), ["desktop/qwen", "laptop/qwen"]);
        // An older machine never replaces the model, so nothing waits for it.
        snapshot.hosts[1].available = false;
        snapshot.hosts[0].reclaim.swap_idle = false;
        snapshot.hosts[0].routing_version = 9;
        assert!(choices(&snapshot).is_empty() && in_use(&snapshot).is_empty());
    }

    #[test]
    fn room_is_made_on_one_machine_and_only_when_no_other_can_serve() {
        let (_, mut snapshot, needs) = pinned_fixture();
        for host in &mut snapshot.hosts {
            let mut ocr = host.models[0].clone();
            ocr.id = "ocr".into();
            host.models.push(ocr);
            host.reclaim.models = vec!["ocr".into()];
            host.routing_version = crate::fleet::ROUTING_VERSION;
            host.loaded_model_id = Some("qwen".into());
        }
        let choices = ["desktop/ocr".to_owned(), "laptop/ocr".to_owned()];
        let room = |snapshot: &FleetSnapshot| {
            makes_room_for(&choices, snapshot, &needs).map(str::to_owned)
        };
        assert_eq!(room(&snapshot).as_deref(), Some("desktop/ocr"));
        snapshot.hosts[1].loaded_model_id = None;
        assert_eq!(room(&snapshot), None);
        assert_eq!(makes_room_for(&[], &snapshot, &needs), None);
        // The desktop's chat model is left alone while the laptop can take the work,
        // even when the laptop is full.
        let config = RoutingConfig {
            models: choices
                .iter()
                .map(|model| ApprovedModel {
                    model: model.clone(),
                    tools: true,
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            ["laptop/ocr"]
        );
        snapshot.hosts[1].loaded_model_id = Some("ocr".into());
        snapshot.hosts[1].active_requests = 9;
        assert_eq!(
            candidates(&config, "openbot", &snapshot, &needs, None),
            ["laptop/ocr"]
        );
    }
}
