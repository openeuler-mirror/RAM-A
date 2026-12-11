// Copyright (c) 2026 Huawei Technologies Co.,Ltd. All rights reserved.
//
// RAM-A is licensed under Mulan PSL v2.
// You can use this software according to the terms and conditions of the Mulan
// PSL v2.
// You may obtain a copy of Mulan PSL v2 at:
//         http://license.coscl.org.cn/MulanPSL2
// THIS SOFTWARE IS PROVIDED ON AN "AS IS" BASIS, WITHOUT WARRANTIES OF ANY
// KIND, EITHER EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO
// NON-INFRINGEMENT, MERCHANTABILITY OR FIT FOR A PARTICULAR PURPOSE.
// See the Mulan PSL v2 for more details.

// KvCacheManager: core KV cache coordinator.
// Handles session management, cross-session refcounting, and backend interaction.
// SAFETY: a chunk is evicted only when no session references it (global refcount == 0).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Mutex;

use crate::backend::noop::NoopBackend;
use crate::backend::{BackendResult, KvCacheBackend, PrefetchRoute};
use crate::config::KvCacheConfig;
use crate::debug::{write_debug_file, DebugContext};
use crate::error::{KvCacheError, ManagerResult};
use crate::map::KvCacheMap;

pub struct KvCacheManager {
    backend: Arc<dyn KvCacheBackend>,
    config: KvCacheConfig,
    sessions: Mutex<HashMap<String, SessionKvState>>,
    // Global refcount: chunk_hash -> number of sessions referencing it.
    // SAFETY: only refcount==0 chunks are evicted, so shared chunks are never dropped early.
    refcounts: Mutex<HashMap<String, u64>>,
    // Active fork snapshots keyed by fork_id. Each snapshot records the parent's
    // hash set at fork time so `fork_end` releases exactly those references even
    // if the parent's map is replaced in the meantime.
    fork_snapshots: Mutex<HashMap<u64, ForkSnapshot>>,
    // Monotonic fork-id generator.
    next_fork_id: AtomicU64,
}

// Per-session KV cache state.
pub struct SessionKvState {
    // Chunk hashes currently referenced by this session.
    pub map: KvCacheMap,
    // Number of completed inference turns.
    pub turn_count: u32,
    // Last time this session was touched by any mutating operation
    // (turn_start/turn_end/snapshot_restore/session_fork/restore_session).
    // Used by `enforce_max_sessions` (LRU) and `gc_idle` (TTL) to pick victims.
    pub last_accessed: Instant,
}

impl SessionKvState {
    pub fn new(map: KvCacheMap, turn_count: u32) -> Self {
        Self {
            map,
            turn_count,
            last_accessed: Instant::now(),
        }
    }

    pub fn touch(&mut self) {
        self.last_accessed = Instant::now();
    }
}

// Captured snapshot of a parent session's chunk hashes at fork time.
// Used so `fork_end` decrements exactly the hashes the fork incremented.
struct ForkSnapshot {
    session_id: String,
    hashes: Vec<String>,
}

// Structured outcome of a mutating operation. Handlers use these fields to
// build honest responses instead of returning hard-coded values.
#[derive(Debug, Default, Clone)]
pub struct OperationOutcome {
    // Number of chunk hashes evicted from the backend during this operation.
    pub evicted_count: usize,
    // True when a debug file was actually written.
    pub debug_written: bool,
    // True when a prefetch request was sent to the backend.
    pub prefetch_sent: bool,
    // Number of chunk hashes included in the prefetch request.
    pub prefetch_count: usize,
    // True when the backend reported a non-success status or did not respond.
    // State has still been updated; callers may use this to mark degraded responses.
    pub backend_degraded: bool,
}

// Outcome of `on_session_fork`. Includes the fork_id callers must pass back to
// `on_session_fork_end` so the correct snapshot is consumed.
#[derive(Debug, Clone)]
pub struct ForkOutcome {
    pub fork_id: u64,
}

// Returns the unique hashes from the input, preserving first-seen order.
fn unique_hashes(hashes: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for h in hashes {
        if seen.insert(h.clone()) {
            out.push(h.clone());
        }
    }
    out
}

// True when the backend result indicates a successful 2xx response.
fn backend_ok(result: &BackendResult) -> bool {
    result.responded && result.status >= 200 && result.status < 300
}

impl KvCacheManager {
    // Create a coordinator with the given config and backend.
    pub fn new(config: KvCacheConfig, backend: Arc<dyn KvCacheBackend>) -> Self {
        Self {
            backend,
            config,
            sessions: Mutex::new(HashMap::new()),
            refcounts: Mutex::new(HashMap::new()),
            fork_snapshots: Mutex::new(HashMap::new()),
            next_fork_id: AtomicU64::new(1),
        }
    }

    // Create a coordinator backed by NoopBackend (for tests/dev).
    pub fn new_noop(config: KvCacheConfig) -> Self {
        Self::new(config, Arc::new(NoopBackend))
    }

    // Pre-inference prefetch: send the session's current chunk hashes to the backend.
    // Skips prefetch when the session is unknown (new session has no cache yet) or
    // when `config.turn_start_prefetch` is false.
    //
    // The session lock is released before the backend call so a slow backend cannot
    // block other sessions.
    pub async fn on_turn_start(
        &self,
        session_id: &str,
        route: Option<PrefetchRoute>,
    ) -> ManagerResult<OperationOutcome> {
        let mut outcome = OperationOutcome::default();
        if !self.config.turn_start_prefetch {
            return Ok(outcome);
        }
        let hashes = {
            let mut sessions = self.sessions.lock().await;
            match sessions.get_mut(session_id) {
                Some(state) => {
                    state.touch();
                    unique_hashes(&state.map.chunk_hashes())
                }
                None => Vec::new(),
            }
        };
        if hashes.is_empty() {
            return Ok(outcome);
        }
        outcome.prefetch_count = hashes.len();
        let result = self
            .backend
            .prefetch(
                hashes,
                format!("turn_prefetch_{}", session_id),
                session_id.to_string(),
                route,
            )
            .await;
        if !backend_ok(&result) {
            tracing::warn!(
                status = result.status,
                responded = result.responded,
                "LMCache turn_start prefetch failed"
            );
            outcome.backend_degraded = true;
        } else {
            outcome.prefetch_sent = true;
        }
        Ok(outcome)
    }

    // Post-inference update: apply the new chunk-hash set, adjust refcounts, and evict
    // chunks that are no longer referenced by any session.
    //
    // `new_hashes` is `None` when the caller sent no kv_transfer_params (i.e. it
    // has no KV data this turn): the session map is left untouched. `Some(vec![])`
    // is an explicit clear; any other `Some` replaces the map as before.
    //
    // Algorithm:
    // 1. Auto-create an empty session if it does not exist.
    // 2. Compute unique old/new hash sets. Duplicate hashes inside one session do
    //    NOT inflate refcount ("each session, each unique hash once").
    // 3. Decrement refcount for hashes no longer referenced, increment for new ones.
    // 4. Hashes whose refcount drops to 0 are evicted (outside the locks).
    // 5. Replace the session's map with the new hash set (input order preserved).
    // 6. Optionally write a debug file (outside the locks).
    pub async fn on_turn_end(
        &self,
        session_id: &str,
        new_hashes: Option<Vec<String>>,
        debug_context: Option<DebugContext>,
    ) -> ManagerResult<OperationOutcome> {
        let mut outcome = OperationOutcome::default();

        let (to_evict, turn_count, map_hashes) = {
            let mut sessions = self.sessions.lock().await;
            if !sessions.contains_key(session_id) {
                sessions.insert(
                    session_id.to_string(),
                    SessionKvState::new(KvCacheMap::default(), 0),
                );
            }
            let state = sessions
                .get_mut(session_id)
                .ok_or(KvCacheError::SessionNotFound {
                    session_id: session_id.to_string(),
                })?;
            state.turn_count += 1;
            state.touch();

            match new_hashes {
                // No KV transfer data this turn: leave the map and refcounts as-is
                // so a request that carried no cache identifiers cannot silently
                // clear the session.
                None => (Vec::new(), state.turn_count, state.map.chunk_hashes()),
                // Explicit hashes drive the normal diff. An explicit empty array
                // clears the session (every old hash drops to refcount 0).
                Some(new_hashes) => {
                    let old_hashes = state.map.chunk_hashes();
                    let old_unique = unique_hashes(&old_hashes);
                    let new_unique = unique_hashes(&new_hashes);
                    let old_set: HashSet<&String> = old_unique.iter().collect();
                    let new_set: HashSet<&String> = new_unique.iter().collect();

                    let to_decrement: Vec<String> = old_unique
                        .iter()
                        .filter(|h| !new_set.contains(h))
                        .cloned()
                        .collect();
                    let to_increment: Vec<String> = new_unique
                        .iter()
                        .filter(|h| !old_set.contains(h))
                        .cloned()
                        .collect();

                    let mut refcounts = self.refcounts.lock().await;
                    let to_evict = decrement_refcounts(&mut refcounts, &to_decrement);
                    for hash in &to_increment {
                        *refcounts.entry(hash.clone()).or_insert(0) += 1;
                    }
                    drop(refcounts);

                    state.map.replace(&new_hashes);
                    (to_evict, state.turn_count, new_hashes)
                }
            }
        };

        if !to_evict.is_empty() {
            let result = self.backend.evict(to_evict.clone()).await;
            if !backend_ok(&result) {
                tracing::warn!(
                    status = result.status,
                    responded = result.responded,
                    count = to_evict.len(),
                    "LMCache evict failed during turn_end"
                );
                outcome.backend_degraded = true;
            } else {
                outcome.evicted_count = to_evict.len();
            }
        }

        if self.config.debug_enabled {
            // Always write a debug file when debug_enabled, even if the request
            // carried no kv_transfer_params or no debug_context. On a no-op turn
            // we record the session's surviving map so the file reflects reality.
            let ctx = debug_context.unwrap_or_default();
            match write_debug_file(&self.config, session_id, turn_count, &map_hashes, &ctx) {
                Ok(()) => outcome.debug_written = true,
                Err(e) => {
                    tracing::warn!(error = %e, "debug file write failed");
                    return Err(e);
                }
            }
        }

        // Enforce the session-count cap after the session has been created or
        // updated. The current session was just touched so it is the freshest
        // and will never be picked as the LRU victim here.
        if self.config.max_sessions > 0 {
            let extra = self.enforce_max_sessions(self.config.max_sessions).await;
            outcome.evicted_count += extra.evicted_count;
            if extra.backend_degraded {
                outcome.backend_degraded = true;
            }
        }

        Ok(outcome)
    }

    // Snapshot restore: accept an ordered chunk-hash vector and atomically replace the
    // target session's map.
    //
    // Idempotent: when the target session already exists, the diff between the old and
    // new hash sets is applied so calling restore twice does not double-count references.
    // `turn_count` is preserved across restore.
    //
    // Prefetch and session storage both preserve the client-supplied order (no HashMap
    // conversion). Refcounts are incremented per unique hash (local dedup).
    pub async fn on_snapshot_restore(
        &self,
        session_id: &str,
        hashes: Vec<String>,
    ) -> ManagerResult<OperationOutcome> {
        let mut outcome = OperationOutcome::default();
        let new_unique = unique_hashes(&hashes);
        let mut new_map = KvCacheMap::default();
        new_map.replace(&hashes);

        let to_evict = {
            let mut sessions = self.sessions.lock().await;
            let old_hashes = sessions
                .get(session_id)
                .map(|s| unique_hashes(&s.map.chunk_hashes()))
                .unwrap_or_default();
            let old_set: HashSet<&String> = old_hashes.iter().collect();
            let new_set: HashSet<&String> = new_unique.iter().collect();

            let to_decrement: Vec<String> = old_unique_iter(&old_hashes, &new_set);
            let to_increment: Vec<String> = new_unique
                .iter()
                .filter(|h| !old_set.contains(h))
                .cloned()
                .collect();

            let mut refcounts = self.refcounts.lock().await;
            let to_evict = decrement_refcounts(&mut refcounts, &to_decrement);
            for hash in &to_increment {
                *refcounts.entry(hash.clone()).or_insert(0) += 1;
            }
            drop(refcounts);

            // Preserve turn_count so restore is not a reset.
            let turn_count = sessions.get(session_id).map(|s| s.turn_count).unwrap_or(0);
            let mut state = SessionKvState::new(new_map, turn_count);
            state.touch();
            sessions.insert(session_id.to_string(), state);
            to_evict
        };

        if !to_evict.is_empty() {
            let result = self.backend.evict(to_evict.clone()).await;
            if !backend_ok(&result) {
                tracing::warn!(
                    status = result.status,
                    responded = result.responded,
                    count = to_evict.len(),
                    "LMCache evict failed during snapshot_restore"
                );
                outcome.backend_degraded = true;
            } else {
                outcome.evicted_count = to_evict.len();
            }
        }

        if !hashes.is_empty() {
            outcome.prefetch_count = hashes.len();
            let result = self
                .backend
                .prefetch(
                    hashes,
                    format!("snapshot_prefetch_{}", session_id),
                    session_id.to_string(),
                    None,
                )
                .await;
            if !backend_ok(&result) {
                tracing::warn!(
                    status = result.status,
                    responded = result.responded,
                    "LMCache snapshot_restore prefetch failed"
                );
                outcome.backend_degraded = true;
            } else {
                outcome.prefetch_sent = true;
            }
        }

        // Enforce the cap after inserting/refreshing the target session.
        // The current session was just touched so it survives the LRU sweep.
        if self.config.max_sessions > 0 {
            let extra = self.enforce_max_sessions(self.config.max_sessions).await;
            outcome.evicted_count += extra.evicted_count;
            if extra.backend_degraded {
                outcome.backend_degraded = true;
            }
        }

        Ok(outcome)
    }

    // Return a clone of the session's current cache map (does not mutate internal state).
    pub async fn session_map(&self, session_id: &str) -> Option<KvCacheMap> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| s.map.clone())
    }

    // Return the session's turn_count (used for persistence so it does not reset on restart).
    pub async fn session_turn_count(&self, session_id: &str) -> Option<u32> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| s.turn_count)
    }

    // Close a session: remove it, decrement refcounts for its unique hashes, evict any that hit 0.
    // Locks are released before the backend call.
    // Lenient on unknown sessions so the caller's SQLite cleanup can still proceed.
    pub async fn on_session_close(&self, session_id: &str) -> ManagerResult<OperationOutcome> {
        let mut outcome = OperationOutcome::default();

        let to_evict = {
            let mut sessions = self.sessions.lock().await;
            let Some(state) = sessions.remove(session_id) else {
                tracing::info!(session_id = %session_id, "session_close: not in memory, skip cleanup");
                return Ok(outcome);
            };
            let unique = unique_hashes(&state.map.chunk_hashes());

            let mut refcounts = self.refcounts.lock().await;
            decrement_refcounts(&mut refcounts, &unique)
        };

        if !to_evict.is_empty() {
            let result = self.backend.evict(to_evict.clone()).await;
            if !backend_ok(&result) {
                tracing::warn!(
                    status = result.status,
                    responded = result.responded,
                    count = to_evict.len(),
                    "LMCache evict failed during session_close"
                );
                outcome.backend_degraded = true;
            } else {
                outcome.evicted_count = to_evict.len();
            }
        }
        Ok(outcome)
    }

    // Enforce the session-count cap by evicting least-recently-accessed sessions
    // until `sessions.len() <= max`. Returns the aggregate outcome of the evictions.
    //
    // Victim selection: `last_accessed` ascending (oldest first). The freshly
    // touched session (just inserted/updated by the caller) is never picked
    // because it has the newest `last_accessed`.
    //
    // Lock order: this method acquires `sessions` then `refcounts` (the same
    // order used by `on_turn_end`/`on_session_close`) and releases both before
    // calling the backend, so a slow backend cannot block other sessions.
    //
    // `max == 0` is treated as "no cap" (returns a default outcome) so callers
    // can invoke it unconditionally when the cap is disabled.
    pub(crate) async fn enforce_max_sessions(&self, max: usize) -> OperationOutcome {
        let mut outcome = OperationOutcome::default();
        if max == 0 {
            return outcome;
        }

        // Collect victim candidates (session_id, last_accessed) and decide how
        // many to evict before taking them out, so we hold the sessions lock only
        // for the duration of the selection + removal.
        let to_evict_hashes: Vec<Vec<String>> = {
            let mut sessions = self.sessions.lock().await;
            if sessions.len() <= max {
                return outcome;
            }
            let to_remove = sessions.len() - max;
            // Collect (last_accessed, session_id) for all sessions, sort ascending
            // by last_accessed, and pick the oldest `to_remove` of them.
            let mut by_age: Vec<(Instant, String)> = sessions
                .iter()
                .map(|(id, st)| (st.last_accessed, id.clone()))
                .collect();
            by_age.sort_by_key(|(ts, _)| *ts);
            let victims: Vec<String> = by_age
                .into_iter()
                .take(to_remove)
                .map(|(_, id)| id)
                .collect();

            let mut refcounts = self.refcounts.lock().await;
            let mut all_to_evict: Vec<Vec<String>> = Vec::with_capacity(victims.len());
            for session_id in &victims {
                if let Some(state) = sessions.remove(session_id) {
                    let unique = unique_hashes(&state.map.chunk_hashes());
                    let evicted = decrement_refcounts(&mut refcounts, &unique);
                    if !evicted.is_empty() {
                        all_to_evict.push(evicted);
                    }
                    tracing::info!(
                        session_id = %session_id,
                        turn_count = state.turn_count,
                        "LRU: evicted session to enforce max_sessions cap"
                    );
                }
            }
            drop(refcounts);
            drop(sessions);
            all_to_evict
        };

        // Evict the collected chunks from the backend (outside the locks).
        for hashes in to_evict_hashes {
            let result = self.backend.evict(hashes.clone()).await;
            if !backend_ok(&result) {
                tracing::warn!(
                    status = result.status,
                    responded = result.responded,
                    count = hashes.len(),
                    "LMCache evict failed during max_sessions enforcement"
                );
                outcome.backend_degraded = true;
            } else {
                outcome.evicted_count += hashes.len();
            }
        }
        outcome
    }

    // Fork a session: capture the parent's current hash set, generate a fork_id, and
    // increment refcount for every unique hash so the parent's later `turn_end` cannot
    // evict chunks still shared with the subagent.
    //
    // The returned fork_id must be passed to `on_session_fork_end` so the exact same
    // snapshot is released. This is a deliberate change from the previous behavior of
    // reading the parent's current map at fork_end, which could release the wrong set.
    pub async fn on_session_fork(&self, session_id: &str) -> ManagerResult<ForkOutcome> {
        let hashes = {
            let mut sessions = self.sessions.lock().await;
            let Some(state) = sessions.get_mut(session_id) else {
                return Err(KvCacheError::SessionNotFound {
                    session_id: session_id.to_string(),
                });
            };
            state.touch();
            unique_hashes(&state.map.chunk_hashes())
        };

        let fork_id = self.next_fork_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut snapshots = self.fork_snapshots.lock().await;
            snapshots.insert(
                fork_id,
                ForkSnapshot {
                    session_id: session_id.to_string(),
                    hashes: hashes.clone(),
                },
            );
        }
        {
            let mut refcounts = self.refcounts.lock().await;
            for hash in &hashes {
                *refcounts.entry(hash.clone()).or_insert(0) += 1;
            }
        }
        Ok(ForkOutcome { fork_id })
    }

    // End a fork: look up the saved snapshot (by fork_id when provided, otherwise the
    // latest snapshot for this session), decrement refcounts for its hashes, and evict
    // any that hit 0.
    //
    // Idempotent: returns Ok with no eviction when the snapshot is missing (e.g., a
    // duplicate fork_end) so callers cannot decrement the same reference twice.
    pub async fn on_session_fork_end(
        &self,
        session_id: &str,
        fork_id: Option<u64>,
    ) -> ManagerResult<OperationOutcome> {
        let mut outcome = OperationOutcome::default();

        let to_evict = {
            let mut snapshots = self.fork_snapshots.lock().await;
            let snapshot = if let Some(id) = fork_id {
                match snapshots.get(&id) {
                    Some(s) if s.session_id == session_id => snapshots.remove(&id),
                    Some(_) => {
                        tracing::warn!(
                            fork_id = id,
                            session_id = %session_id,
                            "fork_id does not belong to this session, ignoring fork_end"
                        );
                        None
                    }
                    None => None,
                }
            } else {
                // No fork_id: pick the most recent fork for this session.
                // fork_id is monotonically increasing, so max == latest.
                snapshots
                    .iter()
                    .filter(|(_, snap)| snap.session_id == session_id)
                    .map(|(id, _)| *id)
                    .max()
                    .and_then(|id| snapshots.remove(&id))
            };

            let Some(snapshot) = snapshot else {
                return Ok(outcome);
            };

            let mut refcounts = self.refcounts.lock().await;
            decrement_refcounts(&mut refcounts, &snapshot.hashes)
        };

        if !to_evict.is_empty() {
            let result = self.backend.evict(to_evict.clone()).await;
            if !backend_ok(&result) {
                tracing::warn!(
                    status = result.status,
                    responded = result.responded,
                    count = to_evict.len(),
                    "LMCache evict failed during session_fork_end"
                );
                outcome.backend_degraded = true;
            } else {
                outcome.evicted_count = to_evict.len();
            }
        }
        Ok(outcome)
    }

    // Restore a session's state (used when recovering from SQLite). Does not touch refcounts;
    // callers are expected to invoke `rebuild_refcounts()` once all sessions have been restored.
    pub async fn restore_session(&self, session_id: &str, state: SessionKvState) {
        let mut state = state;
        state.touch();
        self.sessions
            .lock()
            .await
            .insert(session_id.to_string(), state);
    }

    // Rebuild the global refcount table from the in-memory session maps.
    //
    // Used after daemon restart: persisted maps are restored via `restore_session` but the
    // refcount table is in-memory only. This recomputes "each session, each unique hash once"
    // so shared chunks retain the correct refcount and `turn_end`/`session_close` will not
    // drop a chunk another session still references.
    pub async fn rebuild_refcounts(&self) {
        let mut new_refcounts: HashMap<String, u64> = HashMap::new();
        let sessions = self.sessions.lock().await;
        for state in sessions.values() {
            let mut seen_per_session: HashSet<String> = HashSet::new();
            for hash in state.map.chunk_hashes() {
                if seen_per_session.insert(hash.clone()) {
                    *new_refcounts.entry(hash).or_insert(0) += 1;
                }
            }
        }
        let count = new_refcounts.len();
        drop(sessions);
        *self.refcounts.lock().await = new_refcounts;
        tracing::info!(
            refcount_entries = count,
            "rebuilt global refcounts after restart"
        );
    }

    // Replace the global refcount table (used when restoring from persisted data).
    pub async fn set_refcounts(&self, refcounts: HashMap<String, u64>) {
        *self.refcounts.lock().await = refcounts;
    }

    pub async fn sessions_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    // Debug snapshot: log every session's ordered chunk hashes and the global refcounts.
    // Only emitted when `config.trace_events` is true, to observe state after each event.
    pub async fn log_snapshot(&self) {
        if !self.config.trace_events {
            return;
        }
        {
            let sessions = self.sessions.lock().await;
            if sessions.is_empty() {
                tracing::info!("[trace] sessions: <empty>");
            }
            for (id, st) in sessions.iter() {
                tracing::info!(
                    session_id = %id,
                    turn_count = st.turn_count,
                    chunk_hashes = ?st.map.chunk_hashes(),
                    "[trace] session map"
                );
            }
        }
        let refcounts = self.refcounts.lock().await;
        tracing::info!(refcounts = ?*refcounts, "[trace] global refcounts");
    }
}

// Helper used by `on_snapshot_restore` to compute the hashes that need their
// refcount decremented (those in `old_hashes` but not in `new_set`).
fn old_unique_iter(old_hashes: &[String], new_set: &HashSet<&String>) -> Vec<String> {
    old_hashes
        .iter()
        .filter(|h| !new_set.contains(h))
        .cloned()
        .collect()
}

fn decrement_refcounts(refcounts: &mut HashMap<String, u64>, hashes: &[String]) -> Vec<String> {
    let mut to_evict = Vec::new();
    for hash in hashes {
        match refcounts.get_mut(hash) {
            Some(count) if *count > 0 => {
                *count -= 1;
                if *count == 0 {
                    to_evict.push(hash.clone());
                    refcounts.remove(hash);
                }
            }
            Some(_) => {
                tracing::warn!(hash = %hash, "refcount underflow detected, skipping decrement");
            }
            None => {
                tracing::warn!(hash = %hash, "refcount entry missing, skipping decrement");
            }
        }
    }
    to_evict
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KvCacheConfig;

    fn test_config() -> KvCacheConfig {
        KvCacheConfig {
            enabled: true,
            debug_enabled: false,
            trace_events: false,
            debug_dir: String::new(),
            backend_url: String::new(),
            turn_start_prefetch: false,
            max_sessions: 0,
        }
    }

    #[tokio::test]
    async fn duplicate_hashes_in_one_session_do_not_inflate_refcount() {
        // Two sessions both reference A; the second session updates from [A] to [A, A].
        // The duplicate A inside session 2 must not bump refcount twice, otherwise
        // closing session 2 would over-decrement and evict A while session 1 still uses it.
        let mgr = KvCacheManager::new_noop(test_config());

        mgr.on_turn_end("s1", Some(vec!["A".into()]), None)
            .await
            .unwrap();
        mgr.on_turn_end("s2", Some(vec!["A".into()]), None)
            .await
            .unwrap();
        // s2 update [A] -> [A, A]: refcount for A must remain 2 (s1+s2 once each).
        mgr.on_turn_end("s2", Some(vec!["A".into(), "A".into()]), None)
            .await
            .unwrap();

        mgr.on_session_close("s2").await.unwrap();
        // A must still be tracked for s1.
        let map = mgr.session_map("s1").await.expect("s1 must still exist");
        assert_eq!(map.chunk_hashes(), vec!["A".to_string()]);

        let refcounts = mgr.refcounts.lock().await;
        assert_eq!(refcounts.get("A"), Some(&1));
    }

    #[tokio::test]
    async fn snapshot_restore_is_idempotent_for_active_session() {
        // Calling snapshot_restore twice on the same active session must not double the
        // refcount for any hash.
        let mgr = KvCacheManager::new_noop(test_config());

        mgr.on_snapshot_restore("s1", vec!["A".into(), "B".into()])
            .await
            .unwrap();
        mgr.on_snapshot_restore("s1", vec!["A".into(), "B".into()])
            .await
            .unwrap();

        let refcounts = mgr.refcounts.lock().await;
        assert_eq!(refcounts.get("A"), Some(&1), "A must be referenced once");
        assert_eq!(refcounts.get("B"), Some(&1), "B must be referenced once");
    }

    #[tokio::test]
    async fn snapshot_restore_diff_does_not_leak_or_evict_shared_chunks() {
        // s1 holds [A, B]. Restore s1 with [A, C]: A must keep refcount 1, B must be
        // evicted (refcount 0), C must be added.
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.on_snapshot_restore("s1", vec!["A".into(), "B".into()])
            .await
            .unwrap();
        let outcome = mgr
            .on_snapshot_restore("s1", vec!["A".into(), "C".into()])
            .await
            .unwrap();
        assert_eq!(outcome.evicted_count, 1, "B should have been evicted");

        let refcounts = mgr.refcounts.lock().await;
        assert_eq!(refcounts.get("A"), Some(&1));
        assert_eq!(refcounts.get("B"), None, "B must be removed after eviction");
        assert_eq!(refcounts.get("C"), Some(&1));
    }

    #[tokio::test]
    async fn fork_end_releases_snapshot_taken_at_fork_time() {
        // Parent starts with [A]. Fork captures [A]. Parent's map changes to [B].
        // fork_end must release the snapshot's [A], not the parent's current [B].
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.on_turn_end("parent", Some(vec!["A".into()]), None)
            .await
            .unwrap();
        let fork = mgr.on_session_fork("parent").await.unwrap();
        // After fork: refcount[A] = 2 (parent.map + fork snapshot).
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("A"), Some(&2), "A held by parent + fork");
        }
        // Parent's turn_end changes map to [B]. Parent's reference to A is dropped
        // (refcount goes 2→1, only the fork snapshot holds A now); B is added.
        mgr.on_turn_end("parent", Some(vec!["B".into()]), None)
            .await
            .unwrap();
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(
                refcounts.get("A"),
                Some(&1),
                "A only held by the fork snapshot"
            );
            assert_eq!(refcounts.get("B"), Some(&1), "B held by parent");
        }
        // fork_end must decrement A (from the snapshot taken at fork time) and
        // NOT touch B (the parent's current map). Without the snapshot fix,
        // fork_end would read the current map [B] and wrongly evict B while
        // leaking A's fork reference forever.
        let outcome = mgr
            .on_session_fork_end("parent", Some(fork.fork_id))
            .await
            .unwrap();
        assert_eq!(
            outcome.evicted_count, 1,
            "fork_end should evict A (snapshot)"
        );
        {
            let refcounts = mgr.refcounts.lock().await;
            assert!(refcounts.get("A").is_none(), "A must be evicted");
            assert_eq!(refcounts.get("B"), Some(&1), "B untouched by fork_end");
        }
    }

    #[tokio::test]
    async fn duplicate_fork_end_is_idempotent() {
        // A second fork_end with the same fork_id must NOT decrement again.
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.on_turn_end("parent", Some(vec!["A".into()]), None)
            .await
            .unwrap();
        let fork = mgr.on_session_fork("parent").await.unwrap();
        let _ = mgr
            .on_session_fork_end("parent", Some(fork.fork_id))
            .await
            .unwrap();
        let outcome = mgr
            .on_session_fork_end("parent", Some(fork.fork_id))
            .await
            .unwrap();
        assert_eq!(outcome.evicted_count, 0, "second fork_end must be a no-op");
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("A"), Some(&1), "parent's reference untouched");
        }
    }

    #[tokio::test]
    async fn rebuild_refcounts_after_restart_handles_shared_hashes() {
        // Simulate restart by manually inserting two sessions that share A.
        // rebuild_refcounts must produce refcount[A]=2 so closing one session does not
        // evict A while the other still uses it.
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.restore_session(
            "s1",
            SessionKvState::new(KvCacheMap(vec!["A".into(), "B".into()]), 1),
        )
        .await;
        mgr.restore_session(
            "s2",
            SessionKvState::new(KvCacheMap(vec!["A".into(), "C".into()]), 1),
        )
        .await;
        // Pre-rebuild, refcount table is empty.
        {
            let refcounts = mgr.refcounts.lock().await;
            assert!(refcounts.is_empty());
        }
        mgr.rebuild_refcounts().await;
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(
                refcounts.get("A"),
                Some(&2),
                "shared A counted once per session"
            );
            assert_eq!(refcounts.get("B"), Some(&1));
            assert_eq!(refcounts.get("C"), Some(&1));
        }
        // Closing s1 must not evict A (still referenced by s2).
        let outcome = mgr.on_session_close("s1").await.unwrap();
        assert_eq!(
            outcome.evicted_count, 1,
            "only B should be evicted (A still shared)"
        );
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("A"), Some(&1));
            assert_eq!(refcounts.get("C"), Some(&1));
            assert!(refcounts.get("B").is_none());
        }
    }

    #[tokio::test]
    async fn rebuild_refcounts_dedups_duplicate_hashes_within_a_session() {
        // A persisted session with [A, A] must count A only once after rebuild.
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.restore_session(
            "s1",
            SessionKvState::new(KvCacheMap(vec!["A".into(), "A".into()]), 0),
        )
        .await;
        mgr.rebuild_refcounts().await;
        let refcounts = mgr.refcounts.lock().await;
        assert_eq!(refcounts.get("A"), Some(&1));
    }

    #[tokio::test]
    async fn turn_end_increments_turn_count_and_persists() {
        // turn_count must be queryable for persistence so it is not hard-coded to 0.
        let mgr = KvCacheManager::new_noop(test_config());
        assert!(mgr.session_turn_count("s1").await.is_none());
        mgr.on_turn_end("s1", Some(vec!["A".into()]), None)
            .await
            .unwrap();
        assert_eq!(mgr.session_turn_count("s1").await, Some(1));
        mgr.on_turn_end("s1", Some(vec!["A".into(), "B".into()]), None)
            .await
            .unwrap();
        assert_eq!(mgr.session_turn_count("s1").await, Some(2));
    }

    #[tokio::test]
    async fn turn_end_without_kv_params_is_a_noop_for_the_session_map() {
        // A request that carries no kv_transfer_params (None) must NOT clear the
        // session map: this is what protects the deepagents path, whose middleware
        // omits the field when a response yields no hash_keys.
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.on_turn_end("s1", Some(vec!["A".into(), "B".into()]), None)
            .await
            .unwrap();

        let outcome = mgr.on_turn_end("s1", None, None).await.unwrap();
        assert_eq!(outcome.evicted_count, 0, "no-op must not evict");

        let map = mgr.session_map("s1").await.expect("s1 must still exist");
        assert_eq!(
            map.chunk_hashes(),
            vec!["A".to_string(), "B".to_string()],
            "absent kv_transfer_params must leave the map untouched"
        );
        // turn_count still advances: the turn happened, it just carried no KV data.
        assert_eq!(mgr.session_turn_count("s1").await, Some(2));
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("A"), Some(&1), "refcounts untouched");
            assert_eq!(refcounts.get("B"), Some(&1), "refcounts untouched");
        }
    }

    #[tokio::test]
    async fn turn_end_with_explicit_empty_hashes_clears_the_session() {
        // An explicit [] is the only way to clear: every old hash drops to refcount 0
        // and is evicted.
        let mgr = KvCacheManager::new_noop(test_config());
        mgr.on_turn_end("s1", Some(vec!["A".into(), "B".into()]), None)
            .await
            .unwrap();

        let outcome = mgr.on_turn_end("s1", Some(vec![]), None).await.unwrap();
        assert_eq!(outcome.evicted_count, 2, "A and B must be evicted");

        let map = mgr.session_map("s1").await.expect("s1 must still exist");
        assert!(map.chunk_hashes().is_empty(), "map must be cleared");
        let refcounts = mgr.refcounts.lock().await;
        assert!(refcounts.get("A").is_none(), "A evicted");
        assert!(refcounts.get("B").is_none(), "B evicted");
    }

    #[tokio::test]
    async fn fork_end_rejects_fork_id_from_another_session() {
        // Two sessions each fork. Session A must not be able to release session B's
        // fork snapshot by passing B's fork_id — the ownership check must reject it.
        let mgr = KvCacheManager::new_noop(test_config());

        mgr.on_turn_end("A", Some(vec!["X".into()]), None)
            .await
            .unwrap();
        mgr.on_turn_end("B", Some(vec!["Y".into()]), None)
            .await
            .unwrap();
        let fork_a = mgr.on_session_fork("A").await.unwrap();
        let fork_b = mgr.on_session_fork("B").await.unwrap();

        // A attempts to release B's fork. Before the ownership guard this would
        // wrongly drop B's snapshot references; now it must be a no-op.
        let outcome = mgr
            .on_session_fork_end("A", Some(fork_b.fork_id))
            .await
            .unwrap();
        assert_eq!(
            outcome.evicted_count, 0,
            "cross-session fork_id must not evict"
        );

        // B's snapshot must still be intact so B's own fork_end can release it.
        {
            let snapshots = mgr.fork_snapshots.lock().await;
            assert!(
                snapshots.contains_key(&fork_b.fork_id),
                "B's fork snapshot must still be present"
            );
        }
        // B's reference to Y must still be 2 (parent.map + fork snapshot).
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("Y"), Some(&2), "B's refs untouched");
        }

        // B's own fork_end must succeed (ownership matches). Y stays referenced
        // by B's session map, so it is not evicted here; only the fork snapshot
        // reference is released (refcount Y: 2 -> 1).
        let outcome = mgr
            .on_session_fork_end("B", Some(fork_b.fork_id))
            .await
            .unwrap();
        assert_eq!(outcome.evicted_count, 0, "Y still held by B.map, no evict");
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("Y"), Some(&1), "fork snapshot ref released");
        }

        // A's own fork_end must still work too (X's fork ref is released).
        let outcome = mgr
            .on_session_fork_end("A", Some(fork_a.fork_id))
            .await
            .unwrap();
        assert_eq!(outcome.evicted_count, 0, "X still held by A.map, no evict");
        {
            let refcounts = mgr.refcounts.lock().await;
            assert_eq!(refcounts.get("X"), Some(&1), "A's fork ref released");
        }
    }

    #[tokio::test]
    async fn refcount_underflow_guard_prevents_u64_wraparound() {
        // If refcounts somehow contains a 0 entry (broken invariant), decrementing
        // must NOT wrap to u64::MAX and leave the chunk un-evictable. The guard
        // skips the decrement and emits a warn log instead.
        let mgr = KvCacheManager::new_noop(test_config());
        // Restore a session that references Z, so on_session_close will put Z
        // into the decrement path. We then manually zero its refcount to
        // simulate a broken invariant.
        mgr.restore_session(
            "s1",
            SessionKvState::new(KvCacheMap(vec!["Z".into()]), 1),
        )
        .await;
        mgr.rebuild_refcounts().await; // refcount[Z] = 1
        {
            let mut refcounts = mgr.refcounts.lock().await;
            refcounts.insert("Z".to_string(), 0); // simulate corruption
        }
        // Close the session: the decrement path must hit the underflow guard
        // and skip Z (no wraparound, no to_evict push).
        let outcome = mgr.on_session_close("s1").await.unwrap();
        assert_eq!(outcome.evicted_count, 0, "Z must not be pushed to to_evict");
        {
            let refcounts = mgr.refcounts.lock().await;
            match refcounts.get("Z") {
                Some(v) => assert_eq!(*v, 0, "Z must not wrap to u64::MAX"),
                None => { /* acceptable: caller may have cleaned up */ }
            }
        }
    }

    // Helper: count sessions currently tracked by the manager.
    async fn sessions_count(mgr: &KvCacheManager) -> usize {
        mgr.sessions.lock().await.len()
    }

    #[tokio::test]
    async fn enforce_max_sessions_evicts_oldest_first() {
        // With max_sessions=2, creating a third session must evict the oldest.
        // Each session owns a distinct hash so we can verify which one was evicted.
        let mut cfg = test_config();
        cfg.max_sessions = 2;
        let mgr = KvCacheManager::new_noop(cfg);

        mgr.on_turn_end("oldest", Some(vec!["A".into()]), None).await.unwrap();
        mgr.on_turn_end("middle", Some(vec!["B".into()]), None).await.unwrap();
        // "oldest" was created first and never touched again, so it has the
        // oldest last_accessed. The third session creation must evict it.
        let outcome = mgr
            .on_turn_end("newest", Some(vec!["C".into()]), None)
            .await
            .unwrap();

        assert_eq!(sessions_count(&mgr).await, 2, "cap must reduce to 2");
        assert!(mgr.session_map("oldest").await.is_none(), "oldest must be evicted");
        assert!(mgr.session_map("middle").await.is_some(), "middle survives");
        assert!(mgr.session_map("newest").await.is_some(), "newest survives");
        // A's refcount must be 0 (oldest was its only holder) -> evicted.
        {
            let refcounts = mgr.refcounts.lock().await;
            assert!(refcounts.get("A").is_none(), "A must be evicted (refcount 0)");
            assert!(refcounts.get("B").is_some(), "B still referenced by middle");
            assert!(refcounts.get("C").is_some(), "C still referenced by newest");
        }
        assert!(outcome.evicted_count >= 1, "evicted_count must reflect the LRU eviction");
    }

    #[tokio::test]
    async fn enforce_max_sessions_never_evicts_the_just_touched_session() {
        // Even if max_sessions=1, the session just created/updated by turn_end
        // must survive because it has the newest last_accessed.
        let mut cfg = test_config();
        cfg.max_sessions = 1;
        let mgr = KvCacheManager::new_noop(cfg);

        mgr.on_turn_end("s1", Some(vec!["A".into()]), None).await.unwrap();
        mgr.on_turn_end("s2", Some(vec!["B".into()]), None).await.unwrap();
        // After s2, max_sessions=1 means only one session survives; s1 (older) is dropped.
        assert_eq!(sessions_count(&mgr).await, 1);
        assert!(mgr.session_map("s1").await.is_none(), "older s1 must be evicted");
        assert!(mgr.session_map("s2").await.is_some(), "newer s2 must survive");
    }

    #[tokio::test]
    async fn enforce_max_sessions_zero_means_disabled() {
        // max_sessions=0 must NOT evict anything; the cap is disabled.
        let mut cfg = test_config();
        cfg.max_sessions = 0;
        let mgr = KvCacheManager::new_noop(cfg);

        mgr.on_turn_end("s1", Some(vec!["A".into()]), None).await.unwrap();
        mgr.on_turn_end("s2", Some(vec!["B".into()]), None).await.unwrap();
        mgr.on_turn_end("s3", Some(vec!["C".into()]), None).await.unwrap();

        assert_eq!(sessions_count(&mgr).await, 3, "max_sessions=0 disables the cap");
    }

    #[tokio::test]
    async fn turn_end_triggers_max_sessions_enforcement() {
        // Sanity: the on_turn_end path itself (not just a manual
        // enforce_max_sessions call) must enforce the cap.
        let mut cfg = test_config();
        cfg.max_sessions = 2;
        let mgr = KvCacheManager::new_noop(cfg);

        mgr.on_turn_end("s1", Some(vec!["A".into()]), None).await.unwrap();
        mgr.on_turn_end("s2", Some(vec!["B".into()]), None).await.unwrap();
        // s3 pushes over the cap; s1 (oldest) must be evicted inline.
        mgr.on_turn_end("s3", Some(vec!["C".into()]), None).await.unwrap();
        assert_eq!(sessions_count(&mgr).await, 2);
        assert!(mgr.session_map("s1").await.is_none(), "oldest evicted by turn_end cap");
    }

    #[tokio::test]
    async fn snapshot_restore_triggers_max_sessions_enforcement() {
        // snapshot_restore also creates/refreshes a session, so it must enforce the cap.
        let mut cfg = test_config();
        cfg.max_sessions = 2;
        let mgr = KvCacheManager::new_noop(cfg);

        mgr.on_turn_end("s1", Some(vec!["A".into()]), None).await.unwrap();
        mgr.on_turn_end("s2", Some(vec!["B".into()]), None).await.unwrap();
        // snapshot_restore on s3 (new session) pushes over the cap; s1 evicted.
        mgr.on_snapshot_restore("s3", vec!["C".into()]).await.unwrap();
        assert_eq!(sessions_count(&mgr).await, 2);
        assert!(mgr.session_map("s1").await.is_none(), "oldest evicted by snapshot_restore cap");
    }

    #[tokio::test]
    async fn on_turn_start_touches_last_accessed() {
        // A session that is only read by turn_start (no turn_end) must still
        // have its last_accessed bumped, so it is not unfairly evicted by LRU.
        let mut cfg = test_config();
        cfg.max_sessions = 2;
        cfg.turn_start_prefetch = true;
        let mgr = KvCacheManager::new_noop(cfg);

        mgr.on_turn_end("s1", Some(vec!["A".into()]), None).await.unwrap();
        mgr.on_turn_end("s2", Some(vec!["B".into()]), None).await.unwrap();
        // Touch s1 via turn_start so s1's last_accessed becomes newer than s2's.
        mgr.on_turn_start("s1", None).await.unwrap();
        // s3 pushes over the cap; s2 (now the oldest) must be evicted, not s1.
        mgr.on_turn_end("s3", Some(vec!["C".into()]), None).await.unwrap();
        assert_eq!(sessions_count(&mgr).await, 2);
        assert!(mgr.session_map("s1").await.is_some(), "s1 was touched, must survive");
        assert!(mgr.session_map("s2").await.is_none(), "s2 is now oldest, must be evicted");
    }
}
