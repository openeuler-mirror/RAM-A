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
use manager_core::manager::OperationOutcome;
use manager_core::backend::PrefetchRoute;
use serde_json::{json, Value};

use crate::event_registry::{AppContext, EventHandler, EventResult, EventSpec};

pub struct TurnStartHandler;

#[async_trait]
impl EventHandler for TurnStartHandler {
    fn spec(&self) -> EventSpec {
        EventSpec {
            description: "Pre-inference prefetch: daemon reads chunk_hashes from the session map and prefetches".into(),
            required: vec!["session_id".into()],
            // Correlation fields sent by the SDK alongside session_id; the
            // daemon ignores them for prefetch but they are part of the
            // request contract, so list_events must advertise them.
            optional: vec![
                "agent_turn_id".into(),
                "model_request_id".into(),
                "model".into(),
                "event_id".into(),
                "messages".into(),
                "tools".into(),
            ],
        }
    }

    async fn handle(&self, payload: &Value, ctx: &AppContext) -> EventResult {
        let session_id = payload["session_id"].as_str().unwrap_or("").to_string();
        if session_id.is_empty() {
            return EventResult::Err("session_id must not be empty".into());
        }
        // Prompt snapshot for token-based routing policies (vllm-router
        // cache_aware). Absent for SDKs that only do session-keyed routing.
        let route = {
            let model = payload["model"].as_str().map(str::to_string);
            let messages = match payload.get("messages") {
                Some(v) if v.is_array() => Some(v.clone()),
                _ => None,
            };
            let tools = match payload.get("tools") {
                Some(v) if v.is_array() => Some(v.clone()),
                _ => None,
            };
            if model.is_none() && messages.is_none() && tools.is_none() {
                None
            } else {
                Some(PrefetchRoute {
                    model,
                    messages,
                    tools,
                })
            }
        };
        if ctx.turn_start_prefetch_async {
            // Fire-and-forget: acknowledge immediately so the router fan-out runs
            // concurrently with the caller's next work (the model call) instead of
            // blocking it. The prefetch result is only logged, not returned.
            let manager = ctx.manager.clone();
            let sid = session_id.clone();
            let route = route.clone();
            tokio::spawn(async move {
                match manager.on_turn_start(&sid, route).await {
                    Ok(o) => tracing::info!(
                        session_id = %sid,
                        prefetch_count = o.prefetch_count,
                        prefetch_sent = o.prefetch_sent,
                        "async turn_start prefetch dispatched"
                    ),
                    Err(e) => tracing::warn!(
                        session_id = %sid,
                        error = %e,
                        "async turn_start prefetch failed"
                    ),
                }
            });
            return EventResult::Ok(json!({
                "prefetch_sent": true,
                "prefetch_count": null,
                "backend_degraded": false,
                "async": true,
            }));
        }
        let outcome: OperationOutcome = match ctx.manager.on_turn_start(&session_id, route).await {
            Ok(o) => o,
            Err(e) => return EventResult::Err(e.to_string()),
        };
        EventResult::Ok(json!({
            "prefetch_sent": outcome.prefetch_sent,
            "prefetch_count": outcome.prefetch_count,
            "backend_degraded": outcome.backend_degraded,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // list_events must advertise the correlation fields the SDK sends.
    #[test]
    fn spec_lists_correlation_fields_as_optional() {
        let spec = TurnStartHandler.spec();
        assert_eq!(spec.required, vec!["session_id".to_string()]);
        for field in ["agent_turn_id", "model_request_id", "model", "event_id"] {
            assert!(
                spec.optional.iter().any(|f| f == field),
                "spec.optional must contain {field}: {:?}",
                spec.optional
            );
        }
    }
}
