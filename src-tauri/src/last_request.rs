//! The last generation request each client sent through this Relay: which model
//! served it and how fast. Kept in memory only, so harness tools can report it.
//! Holds model names, counts and timings; never prompt or response content.
use std::{collections::HashMap, sync::Mutex};

use serde::Serialize;

/// Clients are bounded names (built-ins or validated config names), so this
/// stays small; the cap guards against a future unvalidated caller.
const MAX_CLIENTS: usize = 64;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LastRequest {
    /// Host-qualified model, for example `workstation/Qwen4-35B-A3B`.
    pub model: String,
    pub outcome: String,
    pub completed_at_ms: i64,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_to_first_token_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    /// Prompt tokens the runtime reused from its cache instead of reading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill_tokens_per_second: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tokens_per_second: Option<f32>,
    /// `runtime` when the model server reported the speeds, `estimated` when
    /// Relay derived them from token counts and its own timing (which then
    /// includes queueing and model loading).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_source: Option<&'static str>,
}

/// What a finished request measured, before speeds are worked out.
#[derive(Clone, Debug, Default)]
pub struct Measured {
    pub duration_ms: u64,
    pub time_to_first_token_ms: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub cached_prompt_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Speeds the runtime reported (llama.cpp `timings`).
    pub reported_prefill: Option<f32>,
    pub reported_decode: Option<f32>,
}

/// Prefill and decode speeds plus where they came from. A runtime figure wins;
/// otherwise prefill is uncached prompt tokens over time to first token, and
/// decode is output tokens over the time after the first token.
pub fn speeds(m: &Measured) -> (Option<f32>, Option<f32>, Option<&'static str>) {
    let valid = |v: f32| v.is_finite() && v > 0.0;
    let reported_prefill = m.reported_prefill.filter(|v| valid(*v));
    let reported_decode = m.reported_decode.filter(|v| valid(*v));
    if reported_prefill.is_some() || reported_decode.is_some() {
        return (reported_prefill, reported_decode, Some("runtime"));
    }
    let prefill = match (m.prompt_tokens, m.time_to_first_token_ms) {
        (Some(prompt), Some(ttft)) if ttft > 0 => {
            let read = prompt.saturating_sub(m.cached_prompt_tokens.unwrap_or(0));
            Some(read as f32 * 1000.0 / ttft as f32).filter(|v| valid(*v))
        }
        _ => None,
    };
    let decode = match (m.output_tokens, m.time_to_first_token_ms) {
        (Some(output), Some(ttft)) if output > 1 && m.duration_ms > ttft => {
            // The first token arrives at ttft; the rest are decoded after it.
            Some((output - 1) as f32 * 1000.0 / (m.duration_ms - ttft) as f32).filter(|v| valid(*v))
        }
        _ => None,
    };
    let source = (prefill.is_some() || decode.is_some()).then_some("estimated");
    (prefill, decode, source)
}

impl LastRequest {
    pub fn new(model: String, outcome: String, completed_at_ms: i64, m: &Measured) -> Self {
        let (prefill, decode, source) = speeds(m);
        Self {
            model,
            outcome,
            completed_at_ms,
            duration_ms: m.duration_ms,
            time_to_first_token_ms: m.time_to_first_token_ms,
            prompt_tokens: m.prompt_tokens,
            cached_prompt_tokens: m.cached_prompt_tokens,
            output_tokens: m.output_tokens,
            prefill_tokens_per_second: prefill.map(round1),
            decode_tokens_per_second: decode.map(round1),
            speed_source: source,
        }
    }
}

fn round1(value: f32) -> f32 {
    (value * 10.0).round() / 10.0
}

#[derive(Default)]
pub struct LastRequests {
    by_client: Mutex<HashMap<String, LastRequest>>,
}

impl LastRequests {
    pub fn record(&self, client: &str, request: LastRequest) {
        let mut map = self.by_client.lock().expect("last requests poisoned");
        if map.len() >= MAX_CLIENTS && !map.contains_key(client) {
            return;
        }
        map.insert(client.to_owned(), request);
    }

    pub fn get(&self, client: &str) -> Option<LastRequest> {
        self.by_client
            .lock()
            .expect("last requests poisoned")
            .get(client)
            .cloned()
    }

    pub fn all(&self) -> HashMap<String, LastRequest> {
        self.by_client
            .lock()
            .expect("last requests poisoned")
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_speeds_win_over_estimates() {
        let m = Measured {
            duration_ms: 10_000,
            time_to_first_token_ms: Some(2_000),
            prompt_tokens: Some(1_000),
            output_tokens: Some(100),
            reported_prefill: Some(512.34),
            reported_decode: Some(41.27),
            ..Measured::default()
        };
        let r = LastRequest::new("m1-pro/q".into(), "success".into(), 1, &m);
        assert_eq!(r.prefill_tokens_per_second, Some(512.3));
        assert_eq!(r.decode_tokens_per_second, Some(41.3));
        assert_eq!(r.speed_source, Some("runtime"));
    }

    #[test]
    fn estimates_skip_cached_prompt_tokens_and_the_first_token() {
        let m = Measured {
            duration_ms: 6_000,
            time_to_first_token_ms: Some(1_000),
            prompt_tokens: Some(1_200),
            cached_prompt_tokens: Some(200),
            output_tokens: Some(101),
            ..Measured::default()
        };
        let (prefill, decode, source) = speeds(&m);
        assert_eq!(prefill, Some(1_000.0));
        assert_eq!(decode, Some(20.0));
        assert_eq!(source, Some("estimated"));
    }

    #[test]
    fn no_speeds_without_timing_or_counts() {
        let m = Measured {
            duration_ms: 500,
            ..Measured::default()
        };
        assert_eq!(speeds(&m), (None, None, None));
        let zero = Measured {
            duration_ms: 500,
            time_to_first_token_ms: Some(0),
            prompt_tokens: Some(10),
            output_tokens: Some(1),
            reported_decode: Some(f32::NAN),
            ..Measured::default()
        };
        assert_eq!(speeds(&zero), (None, None, None));
    }

    #[test]
    fn keeps_only_the_latest_request_per_client_and_caps_clients() {
        let store = LastRequests::default();
        let req =
            |model: &str| LastRequest::new(model.into(), "success".into(), 1, &Measured::default());
        store.record("openbot", req("a/one"));
        store.record("openbot", req("b/two"));
        assert_eq!(store.get("openbot").unwrap().model, "b/two");
        for i in 0..MAX_CLIENTS + 5 {
            store.record(&format!("client{i}"), req("x/y"));
        }
        assert_eq!(store.all().len(), MAX_CLIENTS);
        assert!(store.get("missing").is_none());
    }
}
