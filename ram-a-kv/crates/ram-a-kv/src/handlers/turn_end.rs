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

use async_trait::async_trait;
use manager_core::debug::{DebugContext, TimingInfo};
use manager_core::manager::OperationOutcome;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::event_registry::{AppContext, EventHandler, EventResult, EventSpec};
use crate::handlers::actrail_relay::{
    capture_within_limit, ActrailCapture, MAX_CAPTURE_PAYLOAD_BYTES,
};

// Input limits for turn_end chunk_hashes.
// Each chunk hash is at most 100 bytes (hard-coded). The number of chunks per
// request is configurable through the daemon's `max_chunk_hashes` option
// (default below; was a hard-coded 4096) so that very long sessions can map
// their KV -- the engine's block size is 128 tokens, so a ~4M-token context
// needs ~32768 chunks. Oversized payloads are still rejected before reaching
// the manager so a hostile or buggy client cannot blow up memory or stall
// eviction.
pub(crate) const MAX_CHUNK_HASH_LEN: usize = 100;
pub(crate) const DEFAULT_MAX_CHUNK_HASHES: usize = 32768;

pub struct TurnEndHandler;

// `kv_transfer_params` is optional so a caller with no KV data can omit it;
// when present, `chunk_hashes` must be an array of strings.
//
// Semantics: an absent `kv_transfer_params` (or a response that carried no
// cache identifiers) is a no-op for the session map, while an explicit `[]`
// clears the session. This keeps a single turn that yields no `hash_keys`
// from silently wiping a session's prefetch map.
#[derive(Deserialize)]
struct KvTransferParamsPayload {
    // Required when `kv_transfer_params` is present: an array of strings.
    // Explicit [] is allowed (clears the session); null is an error.
    chunk_hashes: Vec<String>,
}

#[derive(Deserialize)]
struct TurnEndPayload {
    session_id: String,
    // Optional: absent when the caller has no KV transfer data (e.g. a response
    // with no hash_keys, or a direct model connection). Absent is a no-op
    // for the session map; only an explicit `{"chunk_hashes": []}` clears it.
    #[serde(default)]
    kv_transfer_params: Option<KvTransferParamsPayload>,
    #[serde(default)]
    debug_context: Option<Value>,
    #[serde(default)]
    actrail_capture: Option<ActrailCapture>,
}

#[async_trait]
impl EventHandler for TurnEndHandler {
    fn spec(&self) -> EventSpec {
        EventSpec {
            description: "Post-inference safe eviction + update: decrement refcount, evict only when refcount == 0".into(),
            required: vec!["session_id".into()],
            // Correlation fields are sent by the SDK next to the KV payload;
            // the daemon ignores them for eviction but they belong to the
            // request contract, so list_events must advertise them.
            optional: vec![
                "kv_transfer_params".into(),
                "debug_context".into(),
                "actrail_capture".into(),
                "agent_turn_id".into(),
                "model_request_id".into(),
                "model".into(),
                "event_id".into(),
            ],
        }
    }

    async fn handle(&self, payload: &Value, ctx: &AppContext) -> EventResult {
        // Deserialize into a strict structure so an invalid `chunk_hashes`
        // (e.g. null or a non-array) is rejected rather than silently treated
        // as an empty array that clears the session.
        let parsed: TurnEndPayload = match serde_json::from_value(payload.clone()) {
            Ok(p) => p,
            Err(e) => return EventResult::Err(format!("invalid turn_end payload: {e}")),
        };
        if parsed.session_id.is_empty() {
            return EventResult::Err("session_id must not be empty".into());
        }

        // `None` when the field is absent: the caller had no KV data this turn,
        // so the session map must be left untouched. `Some(vec![])` is an
        // explicit clear.
        let chunk_hashes: Option<Vec<String>> = parsed
            .kv_transfer_params
            .as_ref()
            .map(|kvt| kvt.chunk_hashes.clone());
        if let Some(hashes) = &chunk_hashes {
            if hashes.len() > ctx.max_chunk_hashes {
                return EventResult::Err(format!(
                    "chunk_hashes count {} exceeds limit of {} (max_chunk_hashes)",
                    hashes.len(),
                    ctx.max_chunk_hashes
                ));
            }
            if let Some((i, h)) = hashes
                .iter()
                .enumerate()
                .find(|(_, h)| h.len() > MAX_CHUNK_HASH_LEN)
            {
                return EventResult::Err(format!(
                    "chunk_hashes[{i}] length {} exceeds limit of {} bytes",
                    h.len(),
                    MAX_CHUNK_HASH_LEN
                ));
            }
        }
        let map_updated = chunk_hashes.is_some();
        let chunk_count = chunk_hashes.as_ref().map_or(0, |h| h.len());

        let debug_context = parsed.debug_context.as_ref().and_then(|dc| {
            let messages = dc.get("messages").and_then(|m| m.as_array()).cloned();
            let timing = dc.get("timing").map(|t| TimingInfo {
                ttft_ms: t.get("ttft_ms").and_then(|v| v.as_u64()),
                total_time_ms: t.get("total_time_ms").and_then(|v| v.as_u64()),
                tpot_ms: t.get("tpot_ms").and_then(|v| v.as_u64()),
            });
            if messages.is_some() || timing.is_some() {
                Some(DebugContext {
                    messages: messages.unwrap_or_default(),
                    timing: timing.unwrap_or(TimingInfo {
                        ttft_ms: None,
                        total_time_ms: None,
                        tpot_ms: None,
                    }),
                })
            } else {
                None
            }
        });

        let outcome: OperationOutcome = match ctx
            .manager
            .on_turn_end(&parsed.session_id, chunk_hashes, debug_context)
            .await
        {
            Ok(o) => o,
            Err(e) => return EventResult::Err(e.to_string()),
        };

        if let (Some(sink), Some(capture)) = (&ctx.actrail_sink, parsed.actrail_capture.clone()) {
            // The capture payload is bounded independently of the KV payload:
            // an oversized debug capture is dropped (with a warning) instead of
            // failing the turn_end or stalling the relay.
            if capture_within_limit(&capture, MAX_CAPTURE_PAYLOAD_BYTES) {
                let session_id = parsed.session_id.clone();
                let sink = sink.clone();
                tokio::spawn(async move {
                    sink.forward(capture, &session_id).await;
                });
            } else {
                tracing::warn!(
                    session_id = %parsed.session_id,
                    limit = MAX_CAPTURE_PAYLOAD_BYTES,
                    "actrail capture dropped: payload exceeds limit"
                );
            }
        }

        EventResult::Ok(json!({
            "evicted_count": outcome.evicted_count,
            "map_updated": map_updated,
            "debug_written": outcome.debug_written,
            "backend_degraded": outcome.backend_degraded,
            "chunk_count": chunk_count,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::turn_start::TurnStartHandler;
    use crate::session_store::MemorySessionStore;
    use async_trait::async_trait;
    use manager_core::{BackendQueryResult, BackendResult, KvCacheBackend, KvCacheConfig, KvCacheManager, PrefetchRoute};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    // Records every prefetch the manager sends, so a test can assert that a
    // later turn_start still prefetches after a no-op turn_end.
    #[derive(Default)]
    struct RecordingBackend {
        prefetches: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl KvCacheBackend for RecordingBackend {
        async fn prefetch(
            &self,
            hashes: Vec<String>,
            _lookup_id: String,
            _session_id: String,
            _route: Option<PrefetchRoute>,
        ) -> BackendResult {
            self.prefetches.lock().unwrap().push(hashes);
            BackendResult {
                status: 200,
                responded: true,
            }
        }
        async fn evict(&self, _hashes: Vec<String>) -> BackendResult {
            BackendResult {
                status: 200,
                responded: true,
            }
        }
        async fn query(&self, _hashes: Vec<String>) -> BackendQueryResult {
            BackendQueryResult {
                locations: HashMap::new(),
            }
        }
    }

    async fn make_ctx(backend: Arc<RecordingBackend>) -> AppContext {
        make_ctx_with_limit(backend, DEFAULT_MAX_CHUNK_HASHES).await
    }

    async fn make_ctx_with_limit(
        backend: Arc<RecordingBackend>,
        max_chunk_hashes: usize,
    ) -> AppContext {
        let config = KvCacheConfig {
            enabled: true,
            turn_start_prefetch: true,
            ..Default::default()
        };
        AppContext {
            manager: Arc::new(KvCacheManager::new(config, backend)),
            session_store: Arc::new(MemorySessionStore::new()),
            actrail_sink: None,
            turn_start_prefetch_async: false,
            max_chunk_hashes,
        }
    }

    fn ok(result: EventResult) -> Value {
        match result {
            EventResult::Ok(v) => v,
            EventResult::Err(e) => panic!("expected Ok, got Err: {e}"),
        }
    }

    // End-to-end over the real handlers: a session maps ["a","b"], then a middle
    // turn_end arrives *without* `kv_transfer_params` (the deepagents middleware
    // omits it when a response yields no hash_keys). The map must survive and
    // the very next turn_start must still prefetch, then an explicit [] clears it.
    #[tokio::test]
    async fn middle_turn_without_kv_params_keeps_map_and_next_prefetch_works() {
        let backend = Arc::new(RecordingBackend::default());
        let ctx = make_ctx(backend.clone()).await;
        let start = TurnStartHandler;
        let end = TurnEndHandler;
        let sid = "deepagents:regression";

        // No session yet -> nothing to prefetch.
        let r = ok(start.handle(&json!({ "session_id": sid }), &ctx).await);
        assert_eq!(r["prefetch_sent"].as_bool(), Some(false));
        assert_eq!(r["prefetch_count"].as_u64(), Some(0));

        // Turn 1: real KV data arrives and builds the map.
        let r = ok(
            end.handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": ["a", "b"] } }),
                &ctx,
            )
            .await,
        );
        assert_eq!(r["map_updated"].as_bool(), Some(true));
        assert_eq!(r["chunk_count"].as_u64(), Some(2));

        // Turn 2 start: the map is prefetched.
        let r = ok(start.handle(&json!({ "session_id": sid }), &ctx).await);
        assert_eq!(r["prefetch_sent"].as_bool(), Some(true));
        assert_eq!(r["prefetch_count"].as_u64(), Some(2));

        // Turn 2 end: no kv_transfer_params at all (middle request, no hash_keys).
        let r = ok(end.handle(&json!({ "session_id": sid }), &ctx).await);
        assert_eq!(r["map_updated"].as_bool(), Some(false));
        assert_eq!(r["chunk_count"].as_u64(), Some(0));
        assert_eq!(r["evicted_count"].as_u64(), Some(0));

        // The map must be intact...
        let map = ctx.manager.session_map(sid).await.expect("session must exist");
        assert_eq!(map.chunk_hashes(), vec!["a".to_string(), "b".to_string()]);

        // ...so turn 3 start still prefetches the same hashes.
        let r = ok(start.handle(&json!({ "session_id": sid }), &ctx).await);
        assert_eq!(r["prefetch_sent"].as_bool(), Some(true));
        assert_eq!(r["prefetch_count"].as_u64(), Some(2));

        let calls = backend.prefetches.lock().unwrap();
        assert_eq!(calls.len(), 2, "both turn_starts must have prefetched");
        assert_eq!(calls[0], vec!["a".to_string(), "b".to_string()]);
        assert_eq!(
            calls[1],
            vec!["a".to_string(), "b".to_string()],
            "no-op turn_end must not change what is prefetched"
        );
    }

    // An explicit empty array is the only way to clear the session.
    #[tokio::test]
    async fn explicit_empty_chunk_hashes_clears_and_stops_prefetch() {
        let backend = Arc::new(RecordingBackend::default());
        let ctx = make_ctx(backend.clone()).await;
        let start = TurnStartHandler;
        let end = TurnEndHandler;
        let sid = "deepagents:clear";

        ok(end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": ["a"] } }),
                &ctx,
            )
            .await);
        let r = ok(start.handle(&json!({ "session_id": sid }), &ctx).await);
        assert_eq!(r["prefetch_sent"].as_bool(), Some(true));

        // Explicit clear.
        let r = ok(
            end.handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": [] } }),
                &ctx,
            )
            .await,
        );
        assert_eq!(r["map_updated"].as_bool(), Some(true));
        assert_eq!(r["chunk_count"].as_u64(), Some(0));
        assert_eq!(r["evicted_count"].as_u64(), Some(1));

        let map = ctx.manager.session_map(sid).await.expect("session must exist");
        assert!(map.chunk_hashes().is_empty());

        // Nothing left to prefetch.
        let r = ok(start.handle(&json!({ "session_id": sid }), &ctx).await);
        assert_eq!(r["prefetch_sent"].as_bool(), Some(false));
    }

    // A present-but-null chunk_hashes is still rejected (never silently clears).
    #[tokio::test]
    async fn null_chunk_hashes_is_rejected() {
        let backend = Arc::new(RecordingBackend::default());
        let ctx = make_ctx(backend).await;
        let end = TurnEndHandler;
        let sid = "deepagents:null";

        ok(end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": ["a"] } }),
                &ctx,
            )
            .await);

        match end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": null } }),
                &ctx,
            )
            .await
        {
            EventResult::Err(_) => {}
            EventResult::Ok(v) => panic!("null chunk_hashes must be rejected, got: {v}"),
        }

        // Map untouched by the rejected request.
        let map = ctx.manager.session_map(sid).await.expect("session must exist");
        assert_eq!(map.chunk_hashes(), vec!["a".to_string()]);
    }

    // list_events must advertise the correlation fields the SDK sends.
    #[test]
    fn spec_lists_correlation_fields_as_optional() {
        let spec = TurnEndHandler.spec();
        assert_eq!(spec.required, vec!["session_id".to_string()]);
        for field in ["agent_turn_id", "model_request_id", "model", "event_id"] {
            assert!(
                spec.optional.iter().any(|f| f == field),
                "spec.optional must contain {field}: {:?}",
                spec.optional
            );
        }
        for field in ["kv_transfer_params", "debug_context", "actrail_capture"] {
            assert!(
                spec.optional.iter().any(|f| f == field),
                "spec.optional must keep {field}: {:?}",
                spec.optional
            );
        }
    }

    // The chunk count limit comes from the daemon config, not from a constant.
    #[tokio::test]
    async fn chunk_count_limit_follows_configured_max() {
        let backend = Arc::new(RecordingBackend::default());
        let ctx = make_ctx_with_limit(backend, 2).await;
        let end = TurnEndHandler;
        let sid = "deepagents:limit";

        match end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": ["a", "b", "c"] } }),
                &ctx,
            )
            .await
        {
            EventResult::Err(e) => {
                assert!(e.contains("exceeds limit of 2"), "unexpected error: {e}")
            }
            EventResult::Ok(v) => panic!("3 hashes must exceed a limit of 2, got: {v}"),
        }

        let r = ok(end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": ["a", "b"] } }),
                &ctx,
            )
            .await);
        assert_eq!(r["chunk_count"].as_u64(), Some(2));
    }

    // Default limit boundary: exactly DEFAULT_MAX_CHUNK_HASHES is accepted,
    // one more is rejected.
    #[tokio::test]
    async fn default_chunk_count_limit_boundary() {
        let backend = Arc::new(RecordingBackend::default());
        let ctx = make_ctx(backend).await;
        let end = TurnEndHandler;
        let sid = "deepagents:default-limit";
        let at_limit: Vec<String> = (0..DEFAULT_MAX_CHUNK_HASHES)
            .map(|i| format!("h{i}"))
            .collect();
        let over_limit: Vec<String> = (0..DEFAULT_MAX_CHUNK_HASHES + 1)
            .map(|i| format!("h{i}"))
            .collect();

        match end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": over_limit } }),
                &ctx,
            )
            .await
        {
            EventResult::Err(_) => {}
            EventResult::Ok(v) => panic!("over-limit chunk_hashes must be rejected, got: {v}"),
        }

        let r = ok(end
            .handle(
                &json!({ "session_id": sid, "kv_transfer_params": { "chunk_hashes": at_limit } }),
                &ctx,
            )
            .await);
        assert_eq!(
            r["chunk_count"].as_u64(),
            Some(DEFAULT_MAX_CHUNK_HASHES as u64)
        );
    }
}
