//! Slot save/restore orchestration for capability-tested runtimes.
//!
//! The caller must hold an exclusive model lifecycle lease for the entire
//! operation. Ordinary inference must still pass through llama-swap; only these
//! idle, administrative operations address the loopback runtime directly.
use std::time::Duration;

use serde::Deserialize;

use crate::kv_cache::{CacheIdentity, CacheStore, Snapshot};

/// The runtime's slots seen as one cache: busy if any slot is processing, and
/// the tokens of the slot that holds the most. Saving that slot keeps the
/// longest conversation when a short request used another slot last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotState {
    pub busy: bool,
    // llama.cpp omits this until the slot has a generation task, including
    // immediately after restoring into a freshly started process. None means
    // no slot reports a positive count and at least one omits it.
    pub tokens: Option<u64>,
    /// The slot holding `tokens`; save targets it. Restores always use slot 0.
    pub slot: u64,
}

impl SlotState {
    /// Combine per-slot `(id, busy, tokens)` readings.
    pub fn from_slots(slots: &[(u64, bool, Option<u64>)]) -> Result<Self, String> {
        if slots.is_empty() || !slots.iter().any(|(id, _, _)| *id == 0) {
            return Err("KV persistence requires slot 0".into());
        }
        let busy = slots.iter().any(|(_, busy, _)| *busy);
        let largest = slots
            .iter()
            .filter_map(|(id, _, tokens)| tokens.filter(|t| *t > 0).map(|t| (t, *id)))
            // Equal counts keep the lowest slot id.
            .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        Ok(match largest {
            Some((tokens, slot)) => Self {
                busy,
                tokens: Some(tokens),
                slot,
            },
            None => Self {
                busy,
                tokens: if slots.iter().any(|(_, _, tokens)| tokens.is_none()) {
                    None
                } else {
                    Some(0)
                },
                slot: 0,
            },
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SavedState {
    pub tokens: u64,
    pub bytes: u64,
}

/// No prompt/response data crosses this interface. Implementations must have
/// passed the real process-restart benchmark, not just returned HTTP 200.
pub trait SlotBackend {
    /// Strata reports the last prompt's size, not the tokens its slot holds, and
    /// clears it after a save or restore. Its count proves only that a request ran.
    fn prompt_count_only(&self) -> bool {
        false
    }
    fn state(&self) -> impl std::future::Future<Output = Result<SlotState, String>> + Send;
    fn save(
        &self,
        filename: &str,
        slot: u64,
    ) -> impl std::future::Future<Output = Result<SavedState, String>> + Send;
    fn restore(
        &self,
        filename: &str,
    ) -> impl std::future::Future<Output = Result<u64, String>> + Send;
}

#[derive(Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Empty,
    Busy,
    Saved(Snapshot),
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    Miss,
    Occupied,
    Restored(Snapshot),
}

/// Save failures retain the pending reservation. The native server can keep
/// writing after a client timeout; do not remove it until shutdown is confirmed.
pub async fn save_idle(
    store: &mut CacheStore,
    backend: &impl SlotBackend,
    identity: &CacheIdentity,
    now_ms: u64,
) -> Result<SaveOutcome, String> {
    let state = backend.state().await?;
    if state.busy {
        return Ok(SaveOutcome::Busy);
    }
    let Some(tokens) = state.tokens.filter(|tokens| *tokens != 0) else {
        return Ok(SaveOutcome::Empty);
    };
    let pending = store.reserve(identity, now_ms)?;
    let saved = backend.save(&pending.filename(), state.slot).await?;
    // A held conversation includes the reply, so it is at least the prompt. Fewer
    // tokens mean a cancelled or changed slot.
    let complete = if backend.prompt_count_only() {
        saved.tokens >= tokens
    } else {
        saved.tokens == tokens
    };
    if !complete {
        return Err(
            "KV slot changed during save; preserve the pending file until runtime shutdown".into(),
        );
    }
    store
        .commit(&pending.id, saved.tokens, saved.bytes)
        .map(SaveOutcome::Saved)
}

/// Restore only into an empty, idle slot. A restore error requires a clean
/// runtime restart before cold inference: a timed-out transfer may be partial.
pub async fn restore_empty(
    store: &mut CacheStore,
    backend: &impl SlotBackend,
    identity: &CacheIdentity,
    now_ms: u64,
) -> Result<RestoreOutcome, String> {
    restore_snapshot(store, backend, identity, now_ms, false).await
}

/// Only the process owner may call this, immediately after starting a new
/// runtime and before admitting inference. Some llama.cpp builds omit token
/// counts before the first generation, even after a successful slot restore.
/// The explicit fresh-process guarantee allows that omission; response file,
/// slot, restored count and post-restore idle state must still be verified.
pub async fn restore_fresh(
    store: &mut CacheStore,
    backend: &impl SlotBackend,
    identity: &CacheIdentity,
    now_ms: u64,
) -> Result<RestoreOutcome, String> {
    restore_snapshot(store, backend, identity, now_ms, true).await
}

async fn restore_snapshot(
    store: &mut CacheStore,
    backend: &impl SlotBackend,
    identity: &CacheIdentity,
    now_ms: u64,
    fresh_process: bool,
) -> Result<RestoreOutcome, String> {
    let Some(mut snapshot) = store.candidate(identity, now_ms)? else {
        return Ok(RestoreOutcome::Miss);
    };
    let state = backend.state().await?;
    // A zero prompt count cannot show that a Strata slot is empty; only a fresh
    // process can.
    if state.busy
        || state.tokens.map_or(!fresh_process, |tokens| tokens != 0)
        || (backend.prompt_count_only() && !fresh_process)
    {
        return Ok(RestoreOutcome::Occupied);
    }
    let restored = backend
        .restore(&snapshot.filename())
        .await
        .map_err(|error| {
            format!("KV restore failed; restart this runtime before cold inference: {error}")
        })?;
    if restored != snapshot.tokens {
        return Err("KV restore count mismatch; restart this runtime before cold inference".into());
    }
    let restored_state = backend.state().await.map_err(|error| {
        format!("KV restored slot could not be inspected; restart this runtime before cold inference: {error}")
    })?;
    if restored_state.busy
        || (!backend.prompt_count_only()
            && restored_state
                .tokens
                .map_or(!fresh_process, |tokens| tokens != snapshot.tokens))
    {
        return Err(
            "KV restored slot could not be verified; restart this runtime before cold inference"
                .into(),
        );
    }
    store.restored(&snapshot.id, now_ms)?;
    snapshot.last_used_at_ms = snapshot.last_used_at_ms.max(now_ms);
    Ok(RestoreOutcome::Restored(snapshot))
}

/// Shared administrative API implemented by current llama.cpp and Strata.
/// Enabling an adapter is separate from constructing this HTTP transport.
pub struct HttpSlotBackend {
    base: reqwest::Url,
    client: reqwest::Client,
    prompt_count_only: bool,
}

impl HttpSlotBackend {
    pub fn strata(endpoint: &str) -> Result<Self, String> {
        Ok(Self {
            prompt_count_only: true,
            ..Self::new(endpoint)?
        })
    }

    pub fn new(endpoint: &str) -> Result<Self, String> {
        let base = reqwest::Url::parse(endpoint).map_err(|_| "Invalid KV runtime endpoint")?;
        if base.scheme() != "http"
            || base.host_str() != Some("127.0.0.1")
            || base.port().is_none()
            || base.path() != "/"
            || base.query().is_some()
            || base.fragment().is_some()
            || !base.username().is_empty()
            || base.password().is_some()
        {
            return Err("KV runtime administration requires a bare 127.0.0.1 HTTP endpoint with an explicit port".into());
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            base,
            client,
            prompt_count_only: false,
        })
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, String> {
        // Bound the entire administrative exchange, including body consumption.
        tokio::time::timeout(Duration::from_secs(120), async {
            let mut response = request.send().await.map_err(|e| e.to_string())?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("KV runtime returned HTTP {}", status.as_u16()));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                if bytes.len() + chunk.len() > 256 * 1024 {
                    return Err("KV runtime returned oversized administrative metadata".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&bytes).map_err(|_| "Invalid KV runtime response".into())
        })
        .await
        .map_err(|_| "KV runtime operation timed out; it may still be running".to_owned())?
    }

    fn action(
        &self,
        action: &str,
        filename: &str,
        slot: u64,
    ) -> Result<reqwest::RequestBuilder, String> {
        let id = filename
            .strip_suffix(".bin")
            .ok_or("Invalid snapshot filename")?;
        if !uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id) {
            return Err("Invalid snapshot filename".into());
        }
        Ok(self
            .client
            .post(
                self.base
                    .join(&format!("slots/{slot}?action={action}"))
                    .unwrap(),
            )
            .json(&serde_json::json!({"filename":filename})))
    }
}

impl SlotBackend for HttpSlotBackend {
    fn prompt_count_only(&self) -> bool {
        self.prompt_count_only
    }

    async fn state(&self) -> Result<SlotState, String> {
        #[derive(Deserialize)]
        struct Slot {
            id: u64,
            is_processing: bool,
            n_prompt_tokens: Option<u64>,
        }
        let slots: Vec<Slot> = self
            .json(self.client.get(self.base.join("slots").unwrap()))
            .await?;
        // Strata's per-slot counts are prompt sizes, not held state; only one
        // slot has been validated there.
        if slots.is_empty() || slots.len() > 16 || (self.prompt_count_only && slots.len() != 1) {
            return Err(
                "KV persistence requires one Strata slot or at most 16 llama.cpp slots".into(),
            );
        }
        let readings: Vec<_> = slots
            .iter()
            .map(|slot| (slot.id, slot.is_processing, slot.n_prompt_tokens))
            .collect();
        SlotState::from_slots(&readings)
    }

    async fn save(&self, filename: &str, slot: u64) -> Result<SavedState, String> {
        #[derive(Deserialize)]
        struct Save {
            id_slot: u64,
            filename: String,
            n_saved: u64,
            n_written: u64,
        }
        let saved: Save = self.json(self.action("save", filename, slot)?).await?;
        if saved.id_slot != slot || saved.filename != filename {
            return Err("KV save response did not identify the requested file and slot".into());
        }
        Ok(SavedState {
            tokens: saved.n_saved,
            bytes: saved.n_written,
        })
    }

    async fn restore(&self, filename: &str) -> Result<u64, String> {
        #[derive(Deserialize)]
        struct Restore {
            id_slot: u64,
            filename: String,
            n_restored: u64,
        }
        let restored: Restore = self.json(self.action("restore", filename, 0)?).await?;
        if restored.id_slot != 0 || restored.filename != filename {
            return Err("KV restore response did not identify the requested file and slot".into());
        }
        Ok(restored.n_restored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf, sync::Mutex};
    use uuid::Uuid;

    /// Strata: the held conversation is larger than the prompt count, which
    /// drops to zero after a save or restore.
    struct FakeStrata {
        root: PathBuf,
        state: Mutex<SlotState>,
        held: u64,
    }
    impl SlotBackend for FakeStrata {
        fn prompt_count_only(&self) -> bool {
            true
        }
        async fn state(&self) -> Result<SlotState, String> {
            Ok(*self.state.lock().unwrap())
        }
        async fn save(&self, filename: &str, _: u64) -> Result<SavedState, String> {
            fs::write(self.root.join(filename), b"state").unwrap();
            self.state.lock().unwrap().tokens = Some(0);
            Ok(SavedState {
                tokens: self.held,
                bytes: 5,
            })
        }
        async fn restore(&self, _: &str) -> Result<u64, String> {
            self.state.lock().unwrap().tokens = Some(0);
            Ok(self.held)
        }
    }

    struct Fake {
        root: PathBuf,
        state: Mutex<SlotState>,
        fail: bool,
    }
    impl SlotBackend for Fake {
        async fn state(&self) -> Result<SlotState, String> {
            Ok(*self.state.lock().unwrap())
        }
        async fn save(&self, filename: &str, _: u64) -> Result<SavedState, String> {
            fs::write(self.root.join(filename), b"state").unwrap();
            if self.fail {
                return Err("simulated timeout".into());
            }
            Ok(SavedState {
                tokens: self.state.lock().unwrap().tokens.unwrap(),
                bytes: 5,
            })
        }
        async fn restore(&self, _: &str) -> Result<u64, String> {
            if self.fail {
                return Err("simulated timeout".into());
            }
            self.state.lock().unwrap().tokens = Some(100);
            Ok(100)
        }
    }
    struct Fixture {
        root: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            Self {
                root: std::env::temp_dir().join(format!("relay-kv-http-{}", Uuid::new_v4())),
            }
        }
        fn backend(&self, tokens: u64, fail: bool) -> Fake {
            Fake {
                root: self.root.clone(),
                state: Mutex::new(SlotState {
                    busy: false,
                    tokens: Some(tokens),
                    slot: 0,
                }),
                fail,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn identity() -> CacheIdentity {
        CacheIdentity {
            profile: "qwen-test".into(),
            compatibility: "tested-build-and-config".into(),
        }
    }

    #[tokio::test]
    async fn save_then_restore_updates_use_only_after_verified_success() {
        let fixture = Fixture::new();
        let mut store = CacheStore::open(&fixture.root).unwrap();
        let SaveOutcome::Saved(snapshot) =
            save_idle(&mut store, &fixture.backend(100, false), &identity(), 1)
                .await
                .unwrap()
        else {
            panic!()
        };
        assert!(
            restore_empty(&mut store, &fixture.backend(0, true), &identity(), 2)
                .await
                .unwrap_err()
                .contains("restart")
        );
        assert_eq!(store.list().unwrap()[0].last_used_at_ms, 1);
        let RestoreOutcome::Restored(restored) =
            restore_empty(&mut store, &fixture.backend(0, false), &identity(), 3)
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(restored.id, snapshot.id);
        assert_eq!(store.list().unwrap()[0].last_used_at_ms, 3);
    }

    #[tokio::test]
    async fn strata_prompt_counts_round_trip_only_into_a_fresh_process() {
        let fixture = Fixture::new();
        let mut store = CacheStore::open(&fixture.root).unwrap();
        let strata = |prompt, held| FakeStrata {
            root: fixture.root.clone(),
            state: Mutex::new(SlotState {
                busy: false,
                tokens: Some(prompt),
                slot: 0,
            }),
            held,
        };
        let SaveOutcome::Saved(snapshot) =
            save_idle(&mut store, &strata(101_211, 101_213), &identity(), 1)
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(snapshot.tokens, 101_213);
        // A cancelled read holds fewer tokens than its prompt.
        assert!(save_idle(&mut store, &strata(500, 300), &identity(), 2)
            .await
            .is_err());
        store.recover_after_runtimes_stopped().unwrap();
        // Zero does not prove an idle Strata slot is empty.
        assert_eq!(
            restore_empty(&mut store, &strata(0, 101_213), &identity(), 3)
                .await
                .unwrap(),
            RestoreOutcome::Occupied
        );
        assert!(matches!(
            restore_fresh(&mut store, &strata(0, 101_213), &identity(), 4)
                .await
                .unwrap(),
            RestoreOutcome::Restored(_)
        ));
        assert!(restore_fresh(&mut store, &strata(0, 99), &identity(), 5)
            .await
            .unwrap_err()
            .contains("mismatch"));
    }

    #[tokio::test]
    async fn save_timeout_retains_pending_write_and_old_snapshot() {
        let fixture = Fixture::new();
        let mut store = CacheStore::open(&fixture.root).unwrap();
        save_idle(&mut store, &fixture.backend(100, false), &identity(), 1)
            .await
            .unwrap();
        assert!(
            save_idle(&mut store, &fixture.backend(100, true), &identity(), 2)
                .await
                .is_err()
        );
        assert_eq!(store.list().unwrap().len(), 2);
        assert!(store.candidate(&identity(), 3).unwrap().is_some());
        store.recover_after_runtimes_stopped().unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn active_and_empty_slots_are_not_saved_and_resident_state_is_not_replaced() {
        let fixture = Fixture::new();
        let mut store = CacheStore::open(&fixture.root).unwrap();
        let backend = fixture.backend(0, false);
        assert_eq!(
            save_idle(&mut store, &backend, &identity(), 1)
                .await
                .unwrap(),
            SaveOutcome::Empty
        );
        *backend.state.lock().unwrap() = SlotState {
            busy: true,
            tokens: Some(100),
            slot: 0,
        };
        assert_eq!(
            save_idle(&mut store, &backend, &identity(), 2)
                .await
                .unwrap(),
            SaveOutcome::Busy
        );
        assert!(store.list().unwrap().is_empty());
        save_idle(&mut store, &fixture.backend(100, false), &identity(), 3)
            .await
            .unwrap();
        assert_eq!(
            restore_empty(&mut store, &backend, &identity(), 4)
                .await
                .unwrap(),
            RestoreOutcome::Occupied
        );
        assert_eq!(
            restore_empty(&mut store, &fixture.backend(100, false), &identity(), 4)
                .await
                .unwrap(),
            RestoreOutcome::Occupied
        );
    }

    #[test]
    fn slot_state_picks_the_slot_holding_the_most_tokens() {
        // A short side request in slot 0 must not hide the long conversation.
        let state =
            SlotState::from_slots(&[(0, false, Some(3_061)), (1, false, Some(96_467))]).unwrap();
        assert_eq!(
            (state.busy, state.tokens, state.slot),
            (false, Some(96_467), 1)
        );
        let state = SlotState::from_slots(&[(0, false, Some(500)), (1, true, None)]).unwrap();
        assert_eq!((state.busy, state.tokens, state.slot), (true, Some(500), 0));
        // Ties keep the lowest id; empty and unknown slots are not "empty".
        let tie = SlotState::from_slots(&[(1, false, Some(7)), (0, false, Some(7))]).unwrap();
        assert_eq!(tie.slot, 0);
        assert_eq!(
            SlotState::from_slots(&[(0, false, Some(0)), (1, false, Some(0))])
                .unwrap()
                .tokens,
            Some(0)
        );
        assert_eq!(
            SlotState::from_slots(&[(0, false, Some(0)), (1, false, None)])
                .unwrap()
                .tokens,
            None
        );
        assert!(SlotState::from_slots(&[]).is_err());
        assert!(SlotState::from_slots(&[(1, false, Some(5))]).is_err());
    }

    #[tokio::test]
    async fn http_adapter_saves_the_largest_slot_and_restores_into_slot_zero() {
        use axum::{
            extract::{Path as UrlPath, Query, State},
            routing::{get, post},
            Json, Router,
        };
        use serde_json::{json, Value};
        use std::{collections::HashMap, sync::Arc};
        type Slots = Arc<Mutex<Vec<u64>>>;
        async fn slots(State((_, slots)): State<(PathBuf, Slots)>) -> Json<Value> {
            let slots = slots.lock().unwrap();
            Json(Value::Array(
                slots
                    .iter()
                    .enumerate()
                    .map(|(id, n)| json!({"id":id,"is_processing":false,"n_prompt_tokens":n}))
                    .collect(),
            ))
        }
        async fn action(
            State((root, slots)): State<(PathBuf, Slots)>,
            UrlPath(id): UrlPath<usize>,
            Query(query): Query<HashMap<String, String>>,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            let filename = body["filename"].as_str().unwrap();
            let mut slots = slots.lock().unwrap();
            if query["action"] == "save" {
                fs::write(root.join(filename), slots[id].to_string()).unwrap();
                Json(json!({"id_slot":id,"filename":filename,"n_saved":slots[id],"n_written":5}))
            } else {
                let tokens: u64 = fs::read_to_string(root.join(filename))
                    .unwrap()
                    .parse()
                    .unwrap();
                slots[id] = tokens;
                Json(json!({"id_slot":id,"filename":filename,"n_restored":tokens}))
            }
        }
        let fixture = Fixture::new();
        let mut store = CacheStore::open(&fixture.root).unwrap();
        let state: Slots = Arc::new(Mutex::new(vec![3_061, 96_467]));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/slots", get(slots))
            .route("/slots/{id}", post(action))
            .with_state((fixture.root.clone(), state.clone()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = HttpSlotBackend::new(&endpoint).unwrap();
        let SaveOutcome::Saved(saved) = save_idle(&mut store, &backend, &identity(), 1)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(saved.tokens, 96_467);
        // Fresh process: both slots empty; the conversation returns to slot 0.
        *state.lock().unwrap() = vec![0, 0];
        assert!(matches!(
            restore_fresh(&mut store, &backend, &identity(), 2)
                .await
                .unwrap(),
            RestoreOutcome::Restored(_)
        ));
        assert_eq!(*state.lock().unwrap(), vec![96_467, 0]);
        server.abort();
    }

    #[tokio::test]
    async fn strata_refuses_more_than_one_slot() {
        use axum::{routing::get, Json, Router};
        use serde_json::json;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/slots",
            get(|| async {
                Json(json!([
                    {"id":0,"is_processing":false,"n_prompt_tokens":5},
                    {"id":1,"is_processing":false,"n_prompt_tokens":9}
                ]))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(HttpSlotBackend::strata(&endpoint)
            .unwrap()
            .state()
            .await
            .is_err());
        assert_eq!(
            HttpSlotBackend::new(&endpoint)
                .unwrap()
                .state()
                .await
                .unwrap()
                .slot,
            1
        );
        server.abort();
    }

    #[test]
    fn only_loopback_runtime_and_managed_filenames_are_accepted() {
        for endpoint in [
            "https://127.0.0.1:5800",
            "http://localhost:5800",
            "http://example.com:5800",
            "http://127.0.0.1:5800/v1",
            "http://user@127.0.0.1:5800",
        ] {
            assert!(HttpSlotBackend::new(endpoint).is_err());
        }
        let backend = HttpSlotBackend::new("http://127.0.0.1:5800").unwrap();
        assert!(backend.action("save", "../outside.bin", 0).is_err());
        assert!(backend
            .action("save", &format!("{}.bin", Uuid::new_v4()), 1)
            .is_ok());
    }

    #[tokio::test]
    async fn http_adapter_round_trip_with_restart_and_runtime_refusal() {
        use axum::{
            extract::{Query, State},
            routing::get,
            Json, Router,
        };
        use serde_json::{json, Value};
        use std::{collections::HashMap, sync::Arc};
        #[derive(Clone)]
        struct Mock {
            root: PathBuf,
            tokens: Arc<Mutex<u64>>,
            omit_token_count: Arc<std::sync::atomic::AtomicBool>,
        }
        async fn slots(State(mock): State<Mock>) -> Json<Value> {
            let mut slot = json!({"id":0,"is_processing":false});
            if !mock
                .omit_token_count
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                slot["n_prompt_tokens"] = json!(*mock.tokens.lock().unwrap());
            }
            Json(json!([slot]))
        }
        async fn action(
            State(mock): State<Mock>,
            Query(query): Query<HashMap<String, String>>,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            let filename = body["filename"].as_str().unwrap();
            if query["action"] == "save" {
                fs::write(mock.root.join(filename), b"state").unwrap();
                Json(json!({"id_slot":0,"filename":filename,"n_saved":100,"n_written":5}))
            } else {
                assert_eq!(fs::read(mock.root.join(filename)).unwrap(), b"state");
                *mock.tokens.lock().unwrap() = 100;
                Json(json!({"id_slot":0,"filename":filename,"n_restored":100}))
            }
        }
        let fixture = Fixture::new();
        let mut store = CacheStore::open(&fixture.root).unwrap();
        let mock = Mock {
            root: fixture.root.clone(),
            tokens: Arc::new(Mutex::new(100)),
            omit_token_count: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/slots", get(slots))
            .route("/slots/0", axum::routing::post(action))
            .with_state(mock.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = HttpSlotBackend::new(&endpoint).unwrap();
        assert!(matches!(
            save_idle(&mut store, &backend, &identity(), 1)
                .await
                .unwrap(),
            SaveOutcome::Saved(_)
        ));
        *mock.tokens.lock().unwrap() = 0; // Fresh process, no live slot cache.
        assert!(matches!(
            restore_empty(&mut store, &backend, &identity(), 2)
                .await
                .unwrap(),
            RestoreOutcome::Restored(_)
        ));
        // Native llama.cpp omits n_prompt_tokens before any generation task,
        // even after a successful restore. Only a fresh-process owner can
        // restore in that case; an arbitrary idle runtime must be refused.
        mock.omit_token_count
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(backend.state().await.unwrap().tokens, None);
        assert_eq!(
            restore_empty(&mut store, &backend, &identity(), 3)
                .await
                .unwrap(),
            RestoreOutcome::Occupied
        );
        assert_eq!(store.list().unwrap()[0].last_used_at_ms, 2);
        assert!(matches!(
            restore_fresh(&mut store, &backend, &identity(), 4)
                .await
                .unwrap(),
            RestoreOutcome::Restored(_)
        ));
        mock.omit_token_count
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            restore_fresh(&mut store, &backend, &identity(), 5)
                .await
                .unwrap(),
            RestoreOutcome::Occupied
        );
        server.abort();
        assert!(backend.state().await.is_err());
    }
}
