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

// KV cache backend trait.
// Standard interface to the KV cache storage system (LMCache-Ascend).
// Implementations: NoopBackend (tests) and LMCacheAscendBackend (production).

use async_trait::async_trait;
use std::collections::HashMap;

// Result of a backend operation.
pub struct BackendResult {
    // HTTP response status code (200, 204, ...; 0 means the request was not sent / failed).
    pub status: u16,
    // Whether the backend responded (false = network error or timeout).
    pub responded: bool,
}

// Backend query result: storage locations per chunk hash.
pub struct BackendQueryResult {
    // hash -> location list (e.g. ["npu:0", "cpu:1"]).
    pub locations: HashMap<String, Vec<String>>,
}

// Optional routing hint for backends that pick a replica by prompt content
// instead of by session id (vllm-router `cache_aware` routes on the tokenized
// prompt prefix and ignores `x-session-id`). `messages`/`tools` are forwarded
// verbatim so the router can render them with the same chat template as the
// inference request; `model` selects the router's per-model cache tree.
#[derive(Clone, Default)]
pub struct PrefetchRoute {
    pub model: Option<String>,
    pub messages: Option<serde_json::Value>,
    pub tools: Option<serde_json::Value>,
}

// KV cache backend: implementations must provide prefetch, evict, and query.
#[async_trait]
pub trait KvCacheBackend: Send + Sync {
    // Prefetch: preload the given chunk hashes onto the accelerator.
    // `lookup_id` identifies this request (e.g. "turn_prefetch_<session>").
    // `session_id` is the owning session, required by backends that route prefetch
    // traffic by session (UCM uses it as the `x-session-id` routing key).
    // `route` carries the prompt snapshot used by token-based routing policies.
    async fn prefetch(
        &self,
        hashes: Vec<String>,
        lookup_id: String,
        session_id: String,
        route: Option<PrefetchRoute>,
    ) -> BackendResult;
    // Evict: release the given chunk hashes from the accelerator.
    async fn evict(&self, hashes: Vec<String>) -> BackendResult;
    // Query: look up the storage locations of the given chunk hashes.
    async fn query(&self, hashes: Vec<String>) -> BackendQueryResult;
}

pub mod noop;
