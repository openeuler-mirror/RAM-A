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

// ram-a-kv daemon config: parsed from TOML, covers HTTP listen address, backend
// selection, debug settings, and the SQLite session-store path.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    // Use the NoopBackend (no real LMCache traffic) when true.
    #[serde(default)]
    pub noop_backend: bool,
    #[serde(default = "default_lmcache_url")]
    pub lmcache_url: String,
    // Use the UCM backend (routing prefetch through vllm-router) when true.
    // Takes effect only when `noop_backend` is false.
    #[serde(default)]
    pub ucm_backend: bool,
    // UCM vllm-router base URL; prefetch goes to {ucm_url}/kv/prefetch.
    #[serde(default = "default_ucm_url")]
    pub ucm_url: String,
    #[serde(default)]
    pub debug_enabled: bool,

    // Log a sessions + refcounts snapshot after every event when true.
    #[serde(default)]
    pub trace_events: bool,
    #[serde(default = "default_debug_dir")]
    pub debug_dir: String,
    #[serde(default = "default_session_store_path")]
    pub session_store_path: String,

    // Run prefetch during turn_start when true.
    #[serde(default = "default_turn_start_prefetch")]
    pub turn_start_prefetch: bool,

    // Dispatch the turn_start prefetch in the background (fire-and-forget) so the
    // router fan-out overlaps the caller's next work instead of blocking it.
    // Only meaningful when turn_start_prefetch is true.
    #[serde(default)]
    pub turn_start_prefetch_async: bool,

    // Optional bearer token for authenticating POST /event requests.
    // When non-empty, requests must carry `Authorization: Bearer <token>`.
    // Required when listen_addr is not a loopback address.
    #[serde(default)]
    pub auth_token: String,
    // Hard upper bound on the number of concurrently tracked sessions in
    // memory (both the manager's map and the in-memory session store enforce
    // this independently). When exceeded the least-recently-accessed session
    // is evicted (refcount of its unique hashes is decremented and
    // refcount==0 chunks are evicted from the backend). Pinned (suspended)
    // sessions are never chosen. 0 disables the cap.
    // Default 2000 keeps a typical session (~200 chunk hashes) at ~120MB,
    // well under a 2GB budget; tune down toward ~125 when sessions routinely
    // approach the `max_chunk_hashes` limit.
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    // Upper bound on the number of chunk_hashes a single turn_end request may
    // carry. Longer sessions (bigger context, smaller block size) need a higher
    // cap; oversized requests are rejected before reaching the manager. 0 is
    // invalid (the cap is never disabled, so a buggy client cannot blow up
    // memory or stall eviction).
    #[serde(default = "default_max_chunk_hashes")]
    pub max_chunk_hashes: usize,
    // Path to libactrail_receiver.so. When non-empty, the daemon loads the
    // actrail-kv receiver SDK in-process and forwards turn_end captures to it
    // (fire-and-forget). When empty, actrail integration is disabled.
    #[serde(default)]
    pub actrail_sdk_lib: Option<String>,
    #[serde(default)]
    pub actrail_analyzer_lib: Option<String>,
    #[serde(default)]
    pub actrail_reporter_lib: Option<String>,
    #[serde(default)]
    pub actrail_model_deployment_key: Option<String>,
    #[serde(default)]
    pub actrail_kv_namespace: Option<String>,
}

fn default_listen_addr() -> String {
    // Default to loopback so the unauthenticated /event endpoint is not exposed
    // to other hosts. Operators who need cross-host access must set listen_addr
    // explicitly and configure `auth_token`.
    "127.0.0.1:6998".to_string()
}

fn default_lmcache_url() -> String {
    "http://localhost:6999".to_string()
}

fn default_ucm_url() -> String {
    // vllm-router base URL for the UCM prefetch chain (/kv/prefetch).
    "http://127.0.0.1:9003".to_string()
}

fn default_debug_dir() -> String {
    "kvcache_debug".to_string()
}

fn default_session_store_path() -> String {
    "/var/lib/ram-a-kv/sessions.db".to_string()
}

fn default_turn_start_prefetch() -> bool {
    true
}

fn default_max_sessions() -> usize {
    2000
}

fn default_max_chunk_hashes() -> usize {
    crate::handlers::turn_end::DEFAULT_MAX_CHUNK_HASHES
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            noop_backend: false,
            lmcache_url: default_lmcache_url(),
            ucm_backend: false,
            ucm_url: default_ucm_url(),
            debug_enabled: false,
            trace_events: false,
            debug_dir: default_debug_dir(),
            session_store_path: default_session_store_path(),
            turn_start_prefetch: default_turn_start_prefetch(),
            turn_start_prefetch_async: false,
            auth_token: String::new(),
            max_sessions: default_max_sessions(),
            max_chunk_hashes: default_max_chunk_hashes(),
            actrail_sdk_lib: None,
            actrail_analyzer_lib: None,
            actrail_reporter_lib: None,
            actrail_model_deployment_key: None,
            actrail_kv_namespace: None,
        }
    }
}

impl DaemonConfig {
    pub fn from_toml_str(s: &str) -> Result<Self, manager_core::KvCacheError> {
        toml::from_str(s).map_err(
            |e: toml::de::Error| manager_core::KvCacheError::ConfigError {
                message: e.to_string(),
            },
        )
    }

    // Reject values that would remove an input bound the daemon relies on.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_chunk_hashes == 0 {
            return Err("max_chunk_hashes must be greater than 0".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_chunk_hashes_defaults_and_overrides() {
        let default = DaemonConfig::from_toml_str("").expect("empty TOML must parse");
        assert_eq!(
            default.max_chunk_hashes,
            crate::handlers::turn_end::DEFAULT_MAX_CHUNK_HASHES
        );
        default.validate().expect("default config must be valid");

        let custom =
            DaemonConfig::from_toml_str("max_chunk_hashes = 8").expect("override must parse");
        assert_eq!(custom.max_chunk_hashes, 8);
        custom.validate().expect("custom config must be valid");
    }

    #[test]
    fn validate_rejects_zero_max_chunk_hashes() {
        let cfg = DaemonConfig::from_toml_str("max_chunk_hashes = 0").expect("TOML must parse");
        assert!(cfg.validate().is_err(), "0 must be rejected");
    }
}
