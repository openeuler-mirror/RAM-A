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

// Event registry: maps event type names to their handler instances and specs.

use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

// Metadata describing one event type, used by the list_events meta-event and required-field validation.
pub struct EventSpec {
    pub description: String,
    // Required payload fields, e.g. ["session_id", "chunk_hashes"].
    pub required: Vec<String>,
    // Optional payload fields, e.g. ["assistant_text", "debug_context"].
    pub optional: Vec<String>,
}

pub enum EventResult {
    Ok(Value),
    Err(String),
}

// Shared context handed to every handler.
pub struct AppContext {
    pub manager: Arc<manager_core::KvCacheManager>,
    pub session_store: Arc<dyn crate::session_store::SessionStore>,
    pub actrail_sink: Option<Arc<crate::handlers::actrail_relay::ActrailSink>>,
    // When true, turn_start dispatches the prefetch in the background and returns
    // immediately, so the router fan-out overlaps the caller's next work (model call)
    // instead of blocking it.
    pub turn_start_prefetch_async: bool,
    // Upper bound on the number of chunk_hashes a single turn_end may carry
    // (daemon config `max_chunk_hashes`).
    pub max_chunk_hashes: usize,
}

#[async_trait]
pub trait EventHandler: Send + Sync {
    fn spec(&self) -> EventSpec;
    async fn handle(&self, payload: &Value, ctx: &AppContext) -> EventResult;
}

pub struct EventRegistry {
    handlers: HashMap<String, Arc<dyn EventHandler>>,
    specs: HashMap<String, EventSpec>,
}

impl EventRegistry {
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
            specs: HashMap::new(),
        }
    }

    pub fn register(&mut self, type_name: &str, handler: Arc<dyn EventHandler>) {
        let spec = handler.spec();
        self.handlers.insert(type_name.to_string(), handler);
        self.specs.insert(type_name.to_string(), spec);
    }

    pub fn get_handler(&self, type_name: &str) -> Option<Arc<dyn EventHandler>> {
        self.handlers.get(type_name).cloned()
    }

    pub fn get_spec(&self, type_name: &str) -> Option<&EventSpec> {
        self.specs.get(type_name)
    }

    pub fn list_events(&self) -> Vec<(String, &EventSpec)> {
        self.specs
            .iter()
            .map(|(name, spec)| (name.clone(), spec))
            .collect()
    }
}
