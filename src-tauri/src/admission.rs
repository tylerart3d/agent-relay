//! Host-owned inference reservations. Tokens are ephemeral, single-use and never telemetry.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Admissions(Mutex<AdmissionState>);

#[derive(Default)]
struct AdmissionState {
    entries: HashMap<String, Entry>,
    reclaims: HashMap<String, String>,
    /// The model Auto loaded here; any other load clears it.
    auto_model: Option<String>,
    last_active: Option<Instant>,
    /// Running requests, without those of services that run beside the loaded model.
    foreground_active: u32,
    /// Time-limited holds that keep a loaded model resident (see `add_hold`).
    holds: HashMap<String, Hold>,
    /// The single active lend (see `start_lend`).
    lend: Option<Lend>,
    /// Models a past lend allowed here. They stay reclaimable while resident,
    /// so a lend that lapses never leaves a model blocking the lender. A model
    /// reserved or loaded later without a lend leaves this list.
    lent: Vec<String>,
    /// When a normal request last found this machine full. Queued background
    /// work leaves the next free slot to it.
    normal_waiting: Option<Instant>,
}

struct Lend {
    id: String,
    /// The lender's model, unloaded for this lend.
    model: String,
    expires: Instant,
}

struct Hold {
    model: String,
    expires: Instant,
}

/// Longest a single hold or renewal may last; a crashed holder lapses by itself.
pub(crate) const MAX_HOLD: Duration = Duration::from_secs(900);

/// How long an Auto-loaded model must go without requests before another
/// harness's Auto choice may replace it. An agent pausing between steps keeps
/// its model and prompt cache.
#[cfg(not(test))]
pub(crate) const AUTO_SWAP_IDLE: Duration = Duration::from_secs(300);
#[cfg(test)]
pub(crate) const AUTO_SWAP_IDLE: Duration = Duration::from_millis(200);

/// A lender's model must be unused this long before a lend: an agent pausing
/// between tool calls keeps its model.
#[cfg(not(test))]
pub(crate) const LEND_QUIET: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(crate) const LEND_QUIET: Duration = Duration::from_millis(200);

/// The loaded model must be unused this long before Auto replaces it for a request
/// that no other machine can take. Covers the short gaps between a narrator's
/// requests and between an agent's steps, whoever loaded the model.
#[cfg(not(test))]
pub(crate) const SWAP_IDLE_AFTER: Duration = Duration::from_secs(60);
#[cfg(test)]
pub(crate) const SWAP_IDLE_AFTER: Duration = Duration::from_millis(200);

/// Part of the refusals a request gets while the machine's own model is in use.
pub(crate) const MODEL_IN_USE: &str = "the loaded model is in use or was just used";

/// A waiting request asks again every half second; one that stopped asking has
/// left or was served elsewhere.
const NORMAL_WAITING_FRESH: Duration = Duration::from_secs(2);

/// Part of the refusal a normal request gets while queued background work runs.
pub(crate) const BEHIND_QUEUED_WORK: &str = "queued background work is still finishing";

/// How a request asks for a slot. Older peers ignore both fields.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub(crate) struct AutoPriority {
    /// Queued work: a normal request takes the next free slot first.
    #[serde(default)]
    pub queued: bool,
    /// No other machine can serve this background model, so an idle chat model
    /// is unloaded without the usual wait.
    #[serde(default)]
    pub make_room: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ReclaimStatus {
    pub models: Vec<String>,
    pub target: Option<String>,
    pub active_requests: u32,
    pub reserved: bool,
    /// The loaded model was started by Auto and has served nothing for
    /// `AUTO_SWAP_IDLE`: another harness's Auto choice may replace it.
    #[serde(default)]
    pub auto_idle: bool,
    /// The loaded model is held: no idle unload, Auto swap or background
    /// displacement until this time (Unix ms). Human controls still apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_until_ms: Option<u64>,
    /// Models lent this host until `lent_until_ms`. They may replace each other
    /// when idle, and they yield to interactive work like background models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lent_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lent_until_ms: Option<u64>,
    /// The loaded chat model is unused, so queued background work with no other
    /// machine may unload it now.
    #[serde(default)]
    pub can_make_room: bool,
    /// The loaded model has been unused for `SWAP_IDLE_AFTER`, whoever loaded it:
    /// a request that no other machine can take may replace it.
    #[serde(default)]
    pub swap_idle: bool,
}

pub(crate) struct ReclaimLease {
    pool: Arc<Admissions>,
    token: String,
}
impl Drop for ReclaimLease {
    fn drop(&mut self) {
        self.pool
            .0
            .lock()
            .expect("admissions poisoned")
            .reclaims
            .remove(&self.token);
    }
}

const BACKGROUND_BUSY: &str =
    "host_reclaimed: reserved for interactive use; retry background work later";

impl AdmissionState {
    fn prune(&mut self) {
        let now = Instant::now();
        self.entries
            .retain(|_, e| e.expires.is_none_or(|t| t > now));
        self.holds.retain(|_, h| h.expires > now);
        if self.lend.as_ref().is_some_and(|l| l.expires <= now) {
            self.lend = None;
        }
    }
    fn held(&self, model: &str) -> bool {
        self.holds.values().any(|h| h.model == model)
    }
    fn blocks_background(&self) -> bool {
        !self.reclaims.is_empty() || self.entries.values().any(|e| e.interactive)
    }
}

struct Entry {
    model: String,
    /// A side model's work runs beside the chat model and never blocks it.
    side: bool,
    interactive: bool,
    queued: bool,
    cancel: tokio::sync::watch::Sender<bool>,
    expires: Option<Instant>,
}

pub(crate) struct SlotLease {
    pool: Arc<Admissions>,
    token: String,
    release: bool,
    cancelled: tokio::sync::watch::Receiver<bool>,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        if self.release {
            let mut state = self.pool.0.lock().expect("admissions poisoned");
            state.entries.remove(&self.token);
        }
    }
}

impl Admissions {
    /// The caller samples external runtime activity; our lock closes races between Relay callers.
    #[cfg(test)]
    pub(crate) fn reserve(
        self: &Arc<Self>,
        model: &str,
        slots: u32,
        observed: u32,
    ) -> Result<SlotLease, String> {
        self.reserve_classified(model, slots, observed, false, false, false)
    }

    pub(crate) fn reserve_classified(
        self: &Arc<Self>,
        model: &str,
        slots: u32,
        observed: u32,
        background: bool,
        enabled: bool,
        queued: bool,
    ) -> Result<SlotLease, String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        if queued
            && state
                .normal_waiting
                .is_some_and(|at| at.elapsed() < NORMAL_WAITING_FRESH)
        {
            return Err("capacity_busy: another request goes before queued work".into());
        }
        if background && state.blocks_background() {
            return Err(BACKGROUND_BUSY.into());
        }
        if state.reclaims.values().any(|target| target != model) {
            return Err("capacity_busy: host is being reclaimed".into());
        }
        let entries = &mut state.entries;
        let now = Instant::now();
        entries.retain(|_, e| e.expires.is_none_or(|t| t > now));
        let behind_queued = !queued && entries.values().any(|e| e.queued && !e.side);
        if entries.values().any(|e| e.model != model && !e.side) {
            return Err(if behind_queued {
                state.normal_waiting = Some(now);
                format!("capacity_busy: {BEHIND_QUEUED_WORK}")
            } else {
                format!("capacity_busy: {MODEL_IN_USE}")
            });
        }
        let active = entries
            .values()
            .filter(|e| !e.side && e.expires.is_none())
            .count() as u32;
        let pending = entries.values().filter(|e| !e.side).count() as u32 - active;
        if active.max(observed).saturating_add(pending) >= slots.max(1) {
            if !queued {
                state.normal_waiting = Some(now);
            }
            return Err(if behind_queued {
                format!("capacity_busy: {BEHIND_QUEUED_WORK}")
            } else {
                "capacity_busy: all model slots are occupied or reserved".into()
            });
        }
        if !queued {
            state.normal_waiting = None;
        }
        if !background {
            // Admitted as ordinary work. Were it to count as lent once loaded, its
            // own reservation would refuse it.
            state.lent.retain(|m| m != model);
        }
        let entries = &mut state.entries;
        let token = uuid::Uuid::new_v4().to_string();
        // Covers preparation; dropping a cancelled preparation releases immediately.
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        entries.insert(
            token.clone(),
            Entry {
                model: model.into(),
                side: false,
                interactive: enabled && !background,
                queued,
                cancel,
                expires: Some(now + Duration::from_secs(630)),
            },
        );
        Ok(SlotLease {
            pool: self.clone(),
            token,
            release: true,
            cancelled,
        })
    }

    /// Reserve a slot on a side model: only its own work counts against its
    /// slots, and the chat model's work, reclaims and holds never block it.
    pub(crate) fn reserve_side(
        self: &Arc<Self>,
        model: &str,
        slots: u32,
        observed: u32,
    ) -> Result<SlotLease, String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let mine = |e: &&Entry| e.side && e.model == model;
        let active = state
            .entries
            .values()
            .filter(mine)
            .filter(|e| e.expires.is_none())
            .count() as u32;
        let pending = state.entries.values().filter(mine).count() as u32 - active;
        if active.max(observed).saturating_add(pending) >= slots.max(1) {
            return Err("capacity_busy: all model slots are occupied or reserved".into());
        }
        let token = uuid::Uuid::new_v4().to_string();
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        state.entries.insert(
            token.clone(),
            Entry {
                model: model.into(),
                side: true,
                interactive: false,
                queued: false,
                cancel,
                expires: Some(Instant::now() + Duration::from_secs(630)),
            },
        );
        Ok(SlotLease {
            pool: self.clone(),
            token,
            release: true,
            cancelled,
        })
    }

    pub(crate) fn claim(self: &Arc<Self>, token: &str, model: &str) -> Result<SlotLease, String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        let entries = &mut state.entries;
        let entry = entries
            .get_mut(token)
            .ok_or("Reservation missing or expired; no prompt was submitted")?;
        if entry.model != model || !entry.expires.is_some_and(|t| t > Instant::now()) {
            return Err("Reservation expired, already used, or for another model".into());
        }
        entry.expires = None;
        let cancelled = entry.cancel.subscribe();
        Ok(SlotLease {
            pool: self.clone(),
            token: token.into(),
            release: true,
            cancelled,
        })
    }

    /// Classification and admission share the same lock as reclaim intent.
    pub(crate) fn track_checked(
        self: &Arc<Self>,
        model: &str,
        background: bool,
        policy_enabled: bool,
    ) -> Result<SlotLease, String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        if background && state.blocks_background() {
            return Err(BACKGROUND_BUSY.into());
        }
        if state.reclaims.values().any(|target| target != model) && !background {
            return Err("capacity_busy: host is preparing a different interactive model".into());
        }
        let token = uuid::Uuid::new_v4().to_string();
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        state.entries.insert(
            token.clone(),
            Entry {
                model: model.into(),
                side: false,
                interactive: policy_enabled && !background,
                queued: false,
                cancel,
                expires: None,
            },
        );
        Ok(SlotLease {
            pool: self.clone(),
            token,
            release: true,
            cancelled,
        })
    }

    #[cfg(test)]
    pub(crate) fn track(self: &Arc<Self>, model: &str) -> SlotLease {
        self.track_checked(model, false, false).unwrap()
    }

    pub(crate) fn begin_reclaim(
        self: &Arc<Self>,
        model: &str,
        background: &[String],
    ) -> Result<ReclaimLease, String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        if state.reclaims.len() >= 64
            || background.iter().any(|m| m == model)
            || state.reclaims.values().any(|m| m != model)
            || state
                .entries
                .values()
                .any(|e| e.model != model && !e.side && !background.contains(&e.model))
        {
            return Err("capacity_busy: cannot reclaim interactive work".into());
        }
        let token = uuid::Uuid::new_v4().to_string();
        state.reclaims.insert(token.clone(), model.into());
        Ok(ReclaimLease {
            pool: self.clone(),
            token,
        })
    }

    pub(crate) fn check_background(&self, background: bool) -> Result<(), String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        if background && state.blocks_background() {
            Err(BACKGROUND_BUSY.into())
        } else {
            Ok(())
        }
    }

    pub(crate) fn background_count(&self, models: &[String]) -> usize {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state
            .entries
            .values()
            .filter(|e| models.contains(&e.model))
            .count()
    }

    /// True while any reservation or admitted request names this model, or a
    /// reclaim is preparing an interactive model. Such a model is never idle.
    pub(crate) fn model_or_reclaim_busy(&self, model: &str) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        !state.reclaims.is_empty() || state.entries.values().any(|e| e.model == model)
    }

    /// Revoke only the named background profile. Ready tickets cannot later claim it.
    pub(crate) fn cancel_model(&self, model: &str) {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.entries.retain(|_, e| {
            if e.model == model {
                e.cancel.send_replace(true);
                false
            } else {
                true
            }
        });
    }

    pub(crate) fn snapshot(&self, models: Vec<String>) -> ReclaimStatus {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        ReclaimStatus {
            active_requests: state
                .entries
                .values()
                .filter(|e| models.contains(&e.model))
                .count() as u32,
            target: state.reclaims.values().next().cloned(),
            reserved: state.blocks_background(),
            models,
            auto_idle: false,
            held_until_ms: None,
            lent_models: Vec::new(),
            lent_until_ms: None,
            can_make_room: false,
            swap_idle: false,
        }
    }

    /// Hold `model` for `duration` (capped at `MAX_HOLD`). The caller checks
    /// that the model is loaded. Returns the hold ID and its expiry.
    pub(crate) fn add_hold(&self, model: &str, duration: Duration) -> (String, Instant) {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let id = uuid::Uuid::new_v4().to_string();
        let expires = Instant::now() + duration.min(MAX_HOLD);
        state.holds.insert(
            id.clone(),
            Hold {
                model: model.to_owned(),
                expires,
            },
        );
        (id, expires)
    }

    /// Extend a live hold; `None` when it lapsed or was released.
    pub(crate) fn renew_hold(&self, id: &str, duration: Duration) -> Option<(String, Instant)> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let hold = state.holds.get_mut(id)?;
        hold.expires = Instant::now() + duration.min(MAX_HOLD);
        Some((hold.model.clone(), hold.expires))
    }

    /// End a hold; returns the model it held, `None` when already gone.
    pub(crate) fn release_hold(&self, id: &str) -> Option<String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state.holds.remove(id).map(|h| h.model)
    }

    /// Drop holds on anything but `loaded`: a hold never outlives its model.
    pub(crate) fn retain_holds_for(&self, loaded: Option<&str>) {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.holds.retain(|_, h| Some(h.model.as_str()) == loaded);
        state.prune();
    }

    /// Latest expiry of the holds on `model`.
    pub(crate) fn held_until(&self, model: &str) -> Option<Instant> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state
            .holds
            .values()
            .filter(|h| h.model == model)
            .map(|h| h.expires)
            .max()
    }

    pub(crate) fn has_holds(&self) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        !state.holds.is_empty()
    }

    /// Start a lend after the lender's `model` was unloaded. The caller holds the
    /// lifecycle lock. Returns the lend ID and its expiry.
    pub(crate) fn start_lend(
        &self,
        model: &str,
        borrowers: &[String],
        duration: Duration,
    ) -> (String, Instant) {
        let mut state = self.0.lock().expect("admissions poisoned");
        let id = uuid::Uuid::new_v4().to_string();
        let expires = Instant::now() + duration.min(MAX_HOLD);
        state.lent = borrowers.to_vec();
        state.lend = Some(Lend {
            id: id.clone(),
            model: model.to_owned(),
            expires,
        });
        (id, expires)
    }

    /// Extend a live lend; `None` when it lapsed or ended.
    pub(crate) fn renew_lend(&self, id: &str, duration: Duration) -> Option<(String, Instant)> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let lend = state.lend.as_mut().filter(|l| l.id == id)?;
        lend.expires = Instant::now() + duration.min(MAX_HOLD);
        Some((lend.model.clone(), lend.expires))
    }

    /// End one lend; false when it is already gone.
    pub(crate) fn release_lend(&self, id: &str) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let live = state.lend.as_ref().is_some_and(|l| l.id == id);
        if live {
            state.lend = None;
        }
        live
    }

    /// Interactive work or a human control takes the host back.
    pub(crate) fn end_lend(&self) {
        self.0.lock().expect("admissions poisoned").lend = None;
    }

    /// `model` was loaded without a lend, so it is no longer a borrower's.
    pub(crate) fn forget_lent(&self, model: &str) {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        if state.lend.is_none() {
            state.lent.retain(|m| m != model);
        }
    }

    /// Models treated as background because of a lend: all of them while it
    /// lasts, and afterwards only the one still `loaded`.
    pub(crate) fn lent_models(&self, loaded: Option<&str>) -> Vec<String> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let active = state.lend.is_some();
        state
            .lent
            .iter()
            .filter(|m| active || Some(m.as_str()) == loaded)
            .cloned()
            .collect()
    }

    pub(crate) fn lent_until(&self) -> Option<Instant> {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state.lend.as_ref().map(|l| l.expires)
    }

    /// True when a live lend lets `model` replace the idle borrower `loaded`.
    pub(crate) fn lent_swap(&self, model: &str, loaded: Option<&str>) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let Some(loaded) = loaded.filter(|id| *id != model) else {
            return false;
        };
        let lent = |id: &str| state.lent.iter().any(|m| m == id);
        state.lend.is_some()
            && lent(model)
            && lent(loaded)
            && state.reclaims.is_empty()
            && !state.entries.values().any(|e| e.model == loaded)
    }

    /// Nothing has run here for `LEND_QUIET`: the lender is between jobs.
    pub(crate) fn quiet_for_lend(&self) -> bool {
        self.0
            .lock()
            .expect("admissions poisoned")
            .last_active
            .is_none_or(|at| at.elapsed() >= LEND_QUIET)
    }

    /// A hold on `model` other than `own`.
    pub(crate) fn held_by_other(&self, model: &str, own: Option<&str>) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state
            .holds
            .iter()
            .any(|(id, h)| h.model == model && Some(id.as_str()) != own)
    }

    /// Record who owns the loaded model: `Some` after an Auto cold start,
    /// `None` after any other load, which makes the model block Auto.
    pub(crate) fn set_auto_loaded(&self, model: Option<&str>) {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.auto_model = model.map(str::to_owned);
        state.last_active = Some(Instant::now());
    }

    /// No reservation, admitted request, or reclaim is outstanding.
    pub(crate) fn is_idle(&self) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state.entries.values().all(|e| e.side) && state.reclaims.is_empty()
    }

    /// No work is reserved or running, apart from that of `beside`, the services
    /// that run beside the loaded model.
    pub(crate) fn foreground_idle(&self, beside: &[String]) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        state.foreground_active == 0
            && state.reclaims.is_empty()
            && state
                .entries
                .values()
                .all(|e| e.side || beside.contains(&e.model))
    }

    pub(crate) fn set_foreground_active(&self, requests: u32) {
        self.0
            .lock()
            .expect("admissions poisoned")
            .foreground_active = requests;
    }

    /// True when nothing uses, reserves or holds `loaded` and nothing has run here
    /// for `SWAP_IDLE_AFTER`.
    pub(crate) fn swap_idle(&self, loaded: Option<&str>) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        loaded.is_some_and(|loaded| {
            !state.held(loaded)
                && state.foreground_active == 0
                && state.reclaims.is_empty()
                && !state.entries.values().any(|e| e.model == loaded)
                && state
                    .last_active
                    .is_none_or(|at| at.elapsed() >= SWAP_IDLE_AFTER)
        })
    }

    pub(crate) fn mark_active(&self) {
        self.0.lock().expect("admissions poisoned").last_active = Some(Instant::now());
    }

    /// True when `loaded` was started by Auto, nothing is running or reserved,
    /// and it has been idle for `AUTO_SWAP_IDLE`.
    pub(crate) fn auto_idle(&self, loaded: Option<&str>, active_requests: u32) -> bool {
        let mut state = self.0.lock().expect("admissions poisoned");
        state.prune();
        let Some(loaded) = loaded else {
            return false;
        };
        state.auto_model.as_deref() == Some(loaded)
            && !state.held(loaded)
            && active_requests == 0
            && state.reclaims.is_empty()
            && !state.entries.values().any(|e| e.model == loaded)
            && state
                .last_active
                .is_some_and(|at| at.elapsed() >= AUTO_SWAP_IDLE)
    }

    pub(crate) fn release_pending(&self, token: &str) {
        let mut state = self.0.lock().expect("admissions poisoned");
        let entries = &mut state.entries;
        if entries.get(token).is_some_and(|e| e.expires.is_some()) {
            entries.remove(token);
        }
    }
}

impl SlotLease {
    pub(crate) fn cancellation(&self) -> tokio::sync::watch::Receiver<bool> {
        self.cancelled.clone()
    }

    pub(crate) fn into_ticket(mut self) -> String {
        self.pool
            .0
            .lock()
            .expect("admissions poisoned")
            .entries
            .get_mut(&self.token)
            .expect("reservation exists")
            .expires = Some(Instant::now() + Duration::from_secs(30));
        self.release = false;
        self.token.clone()
    }
}

#[derive(Default)]
pub(crate) struct Waiting(Mutex<HashMap<String, u32>>);
pub(crate) struct WaitLease {
    waiting: Arc<Waiting>,
    client: String,
}
impl Waiting {
    pub(crate) fn enter(self: &Arc<Self>, client: &str) -> Result<WaitLease, String> {
        let mut counts = self.0.lock().expect("queue poisoned");
        if counts.values().sum::<u32>() >= 64 {
            return Err("Auto waiting queue is full".into());
        }
        *counts.entry(client.into()).or_default() += 1;
        Ok(WaitLease {
            waiting: self.clone(),
            client: client.into(),
        })
    }
    pub(crate) fn snapshot(&self) -> HashMap<String, u32> {
        self.0.lock().expect("queue poisoned").clone()
    }
}
impl Drop for WaitLease {
    fn drop(&mut self) {
        let mut counts = self.waiting.0.lock().expect("queue poisoned");
        if let Some(n) = counts.get_mut(&self.client) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(&self.client);
            }
        }
    }
}

/// Per-client generation limits (`max_concurrent`). Waiters are admitted in
/// arrival order; dropping a waiting future (client disconnect) leaves the queue.
#[derive(Default)]
pub(crate) struct ClientLimits(Mutex<HashMap<String, (u32, Arc<tokio::sync::Semaphore>)>>);

impl ClientLimits {
    fn semaphore(&self, client: &str, limit: u32) -> Arc<tokio::sync::Semaphore> {
        let mut limits = self.0.lock().expect("client limits poisoned");
        let entry = limits
            .entry(client.into())
            .or_insert_with(|| (limit, Arc::new(tokio::sync::Semaphore::new(limit as usize))));
        // A changed limit starts a fresh queue; permits on the old one finish normally.
        if entry.0 != limit {
            *entry = (limit, Arc::new(tokio::sync::Semaphore::new(limit as usize)));
        }
        entry.1.clone()
    }

    pub(crate) async fn acquire(
        &self,
        client: &str,
        limit: u32,
        timeout: Duration,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        let semaphore = self.semaphore(client, limit);
        match tokio::time::timeout(timeout, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err("client queue closed".into()),
            Err(_) => Err(format!(
                "{client} already has {limit} request(s) running; waited {} s",
                timeout.as_secs()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_limit_admits_in_order_and_disconnect_leaves_the_queue() {
        let limits = Arc::new(ClientLimits::default());
        let first = limits
            .acquire("openbot", 1, Duration::from_secs(1))
            .await
            .unwrap();
        // A second request waits rather than running alongside the first.
        assert!(limits
            .acquire("openbot", 1, Duration::from_millis(50))
            .await
            .is_err());
        // Other clients are unaffected.
        let _hermes = limits
            .acquire("hermes", 1, Duration::from_millis(50))
            .await
            .unwrap();
        // A waiter that disconnects is removed; the next waiter gets the slot.
        let abandoned = tokio::spawn({
            let limits = limits.clone();
            async move { limits.acquire("openbot", 1, Duration::from_secs(5)).await }
        });
        tokio::task::yield_now().await;
        abandoned.abort();
        let next = tokio::spawn({
            let limits = limits.clone();
            async move { limits.acquire("openbot", 1, Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!next.is_finished());
        drop(first);
        assert!(next.await.unwrap().is_ok());
    }

    #[test]
    fn waiting_is_bounded_and_cancellation_removes_ui_state() {
        let q = Arc::new(Waiting::default());
        let guards: Vec<_> = (0..64).map(|_| q.enter("openbot").unwrap()).collect();
        assert_eq!(q.snapshot()["openbot"], 64);
        assert!(q.enter("hermes").is_err());
        drop(guards);
        assert!(q.snapshot().is_empty());
    }
    #[test]
    fn reservations_are_atomic_single_use_and_release_on_drop() {
        let p = Arc::new(Admissions::default());
        let ticket = p.reserve("q", 1, 0).unwrap().into_ticket();
        assert!(p.reserve("q", 1, 0).is_err());
        assert!(p.claim(&ticket, "other").is_err());
        let active = p.claim(&ticket, "q").unwrap();
        assert!(p.claim(&ticket, "q").is_err());
        p.release_pending(&ticket);
        assert!(p.reserve("q", 1, 0).is_err());
        drop(active);
        assert!(p.reserve("q", 1, 0).is_ok());
    }
    #[test]
    fn holds_block_idle_swaps_lapse_and_follow_the_loaded_model() {
        let p = Arc::new(Admissions::default());
        p.set_auto_loaded(Some("q"));
        std::thread::sleep(AUTO_SWAP_IDLE + Duration::from_millis(20));
        assert!(p.auto_idle(Some("q"), 0));
        let (id, expires) = p.add_hold("q", Duration::from_secs(3600));
        assert!(expires <= Instant::now() + MAX_HOLD, "holds are capped");
        assert!(!p.auto_idle(Some("q"), 0));
        assert!(p.held_until("q").is_some() && p.held_until("other").is_none());
        // Renewal keeps it; release ends it.
        assert_eq!(p.renew_hold(&id, Duration::from_secs(1)).unwrap().0, "q");
        assert_eq!(p.release_hold(&id).as_deref(), Some("q"));
        assert!(p.release_hold(&id).is_none());
        assert!(p.auto_idle(Some("q"), 0));
        // A hold lapses by itself.
        let (id, _) = p.add_hold("q", Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(60));
        assert!(p.renew_hold(&id, Duration::from_secs(1)).is_none());
        assert!(!p.has_holds());
        // A hold never outlives its model.
        p.add_hold("q", Duration::from_secs(60));
        p.retain_holds_for(Some("q"));
        assert!(p.has_holds());
        p.retain_holds_for(Some("other"));
        assert!(!p.has_holds());
    }

    #[test]
    fn capacity_accounts_for_pinned_external_and_parallel_work() {
        let p = Arc::new(Admissions::default());
        let a = p.track("q");
        assert!(p.reserve("q", 1, 0).is_err());
        let b = p.reserve("q", 2, 1).unwrap();
        assert!(p.reserve("q", 2, 1).is_err());
        assert!(p.reserve("other", 4, 0).is_err());
        drop((a, b));
        assert!(p.reserve("q", 2, 2).is_err());
    }
    #[test]
    fn cancelled_and_expired_tickets_do_not_strand_capacity() {
        let p = Arc::new(Admissions::default());
        let ticket = p.reserve("q", 1, 0).unwrap().into_ticket();
        p.0.lock()
            .unwrap()
            .entries
            .get_mut(&ticket)
            .unwrap()
            .expires = Some(Instant::now());
        assert!(p.claim(&ticket, "q").is_err());
        let ticket = p.reserve("q", 1, 0).unwrap().into_ticket();
        p.release_pending(&ticket);
        assert!(p.claim(&ticket, "q").is_err());
        assert!(p.reserve("q", 1, 0).is_ok());
    }
}

#[cfg(test)]
mod reclaim_tests {
    use super::*;

    #[test]
    fn only_an_auto_loaded_model_idle_for_the_grace_period_is_swappable() {
        let pool = Arc::new(Admissions::default());
        // Nothing Auto-loaded: a user's model is never swappable.
        assert!(!pool.auto_idle(Some("qwen"), 0));
        pool.set_auto_loaded(Some("qwen"));
        assert!(!pool.auto_idle(Some("qwen"), 0), "grace period not over");
        std::thread::sleep(AUTO_SWAP_IDLE + Duration::from_millis(20));
        assert!(pool.auto_idle(Some("qwen"), 0));
        assert!(
            !pool.auto_idle(Some("qwen"), 1),
            "running requests block a swap"
        );
        assert!(
            !pool.auto_idle(Some("other"), 0),
            "a different loaded model is not Auto's"
        );
        // A reservation for the model, or new activity, keeps it.
        let lease = pool.reserve("qwen", 1, 0).unwrap();
        assert!(!pool.auto_idle(Some("qwen"), 0));
        drop(lease);
        pool.mark_active();
        assert!(
            !pool.auto_idle(Some("qwen"), 0),
            "activity restarts the grace period"
        );
        std::thread::sleep(AUTO_SWAP_IDLE + Duration::from_millis(20));
        assert!(pool.auto_idle(Some("qwen"), 0));
        // Any other load takes ownership.
        pool.set_auto_loaded(None);
        std::thread::sleep(AUTO_SWAP_IDLE + Duration::from_millis(20));
        assert!(!pool.auto_idle(Some("qwen"), 0));
    }
    #[test]
    fn drain_blocks_new_work_but_keeps_existing_six_pages_alive() {
        let pool = Arc::new(Admissions::default());
        let models = vec!["ocr".into()];
        let pages: Vec<_> = (0..6)
            .map(|_| pool.track_checked("ocr", true, true).unwrap())
            .collect();
        let intent = pool.begin_reclaim("chat", &models).unwrap();
        assert_eq!(pool.background_count(&models), 6);
        assert!(pool.track_checked("ocr", true, true).is_err());
        assert!(pool
            .reserve_classified("ocr", 6, 0, true, true, false)
            .is_err());
        assert!(pool
            .reserve_classified("chat", 1, 0, false, true, false)
            .is_err());
        drop(pages);
        let ticket = pool
            .reserve_classified("chat", 1, 0, false, true, false)
            .unwrap()
            .into_ticket();
        drop(intent);
        assert!(pool.track_checked("ocr", true, true).is_err());
        let chat = pool.claim(&ticket, "chat").unwrap();
        drop(chat);
        // Residency protection belongs to the lifecycle gate, not a timer here.
        assert!(pool.track_checked("ocr", true, true).is_ok());
    }
    #[test]
    fn side_model_work_and_chat_work_never_block_each_other() {
        let pool = Arc::new(Admissions::default());
        // Eight pages fill the side model's eight slots.
        let pages: Vec<_> = (0..8)
            .map(|_| pool.reserve_side("docling", 8, 0).unwrap().into_ticket())
            .map(|ticket| pool.claim(&ticket, "docling").unwrap())
            .collect();
        assert!(
            pool.reserve_side("docling", 8, 0).is_err(),
            "its own slots are full"
        );
        // The chat model still reserves, reclaims and counts as idle beside them.
        let chat = pool
            .reserve_classified("chat", 2, 0, false, true, false)
            .unwrap();
        assert!(pool
            .reserve_classified("chat", 2, 0, false, true, false)
            .is_ok());
        drop(chat);
        // A reclaim for the chat model is not blocked by the running pages...
        let reclaim = pool.begin_reclaim("chat", &["ocr".to_owned()]).unwrap();
        // ...and does not stop new side-model work once a slot frees.
        drop(pages);
        assert!(pool.reserve_side("docling", 8, 0).is_ok());
        drop(reclaim);
    }
    #[test]
    fn idle_ignores_side_model_work() {
        let pool = Arc::new(Admissions::default());
        let page = pool.reserve_side("docling", 8, 0).unwrap();
        assert!(pool.is_idle());
        drop(page);
        let chat = pool
            .reserve_classified("chat", 1, 0, false, false, false)
            .unwrap();
        assert!(!pool.is_idle());
        drop(chat);
    }
    #[test]
    fn cancellation_removes_intent_without_starting_a_cooldown() {
        let pool = Arc::new(Admissions::default());
        let models = vec!["ocr".into()];
        let a = pool.begin_reclaim("chat", &models).unwrap();
        let b = pool.begin_reclaim("chat", &models).unwrap();
        assert!(pool.begin_reclaim("other", &models).is_err());
        drop(a);
        assert!(pool.check_background(true).is_err());
        drop(b);
        assert!(!pool.snapshot(models).reserved);
        assert!(pool.track_checked("ocr", true, true).is_ok());
    }
    #[test]
    fn never_reclaims_interactive_work_or_protects_an_expired_unclaimed_ticket() {
        let pool = Arc::new(Admissions::default());
        let chat = pool.track_checked("chat", false, true).unwrap();
        assert!(pool.begin_reclaim("other", &["ocr".into()]).is_err());
        drop(chat);
        let ticket = pool
            .reserve_classified("chat", 1, 0, false, true, false)
            .unwrap()
            .into_ticket();
        pool.0
            .lock()
            .unwrap()
            .entries
            .get_mut(&ticket)
            .unwrap()
            .expires = Some(Instant::now());
        assert!(pool.track_checked("ocr", true, true).is_ok());
    }
    #[test]
    fn forced_drain_signals_only_background_and_revokes_pending_tickets() {
        let pool = Arc::new(Admissions::default());
        let page = pool.track_checked("ocr", true, true).unwrap();
        let chat = pool.track_checked("chat", false, true).unwrap();
        let cancelled = page.cancellation();
        pool.cancel_model("ocr");
        assert!(*cancelled.borrow());
        assert!(!*chat.cancellation().borrow());
        assert_eq!(pool.background_count(&["ocr".into()]), 0);
        drop((page, chat));
        let ticket = pool
            .reserve_classified("ocr", 1, 0, true, true, false)
            .unwrap()
            .into_ticket();
        pool.cancel_model("ocr");
        assert!(pool.claim(&ticket, "ocr").is_err());
    }

    #[test]
    fn a_normal_request_goes_before_queued_work() {
        let pool = Arc::new(Admissions::default());
        let ask = |queued| pool.reserve_classified("chat", 1, 0, false, true, queued);
        let first = ask(true).unwrap();
        // Behind another queued request there is nothing to wait out specially.
        assert!(!ask(true).err().unwrap().contains(BEHIND_QUEUED_WORK));
        assert!(ask(false).err().unwrap().contains(BEHIND_QUEUED_WORK));
        drop(first);
        // The slot is free, and the waiting normal request gets it.
        assert!(ask(true).err().unwrap().starts_with("capacity_busy:"));
        let normal = ask(false).unwrap();
        assert!(!ask(false).err().unwrap().contains(BEHIND_QUEUED_WORK));
        drop(normal);
        // One that stopped asking no longer holds queued work back.
        assert!(ask(true).is_err());
        std::thread::sleep(NORMAL_WAITING_FRESH + Duration::from_millis(50));
        assert!(ask(true).is_ok());
    }
}
