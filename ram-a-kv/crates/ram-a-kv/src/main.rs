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

// ram-a-kv daemon entry point: load config, build backend, restore sessions,
// register event handlers, and serve HTTP.

pub mod api;
mod actrail_api;
mod backend;
mod daemon_config;
mod event_registry;
mod handlers;
mod session_store;

use std::sync::Arc;

use manager_core::backend::noop::NoopBackend;
use manager_core::backend::KvCacheBackend;
use manager_core::config::KvCacheConfig;
use manager_core::KvCacheManager;

use crate::backend::lmcache_ascend::LMCacheAscendBackend;
use crate::backend::ucm::UCMBackend;
use crate::daemon_config::DaemonConfig;
use crate::event_registry::AppContext;
use crate::event_registry::EventRegistry;
use crate::handlers::actrail_relay::MAX_CAPTURE_PAYLOAD_BYTES;
use crate::handlers::agent_event::AgentEventHandler;
use crate::handlers::health::HealthHandler;
use crate::handlers::session_close::SessionCloseHandler;
use crate::handlers::session_fork::SessionForkHandler;
use crate::handlers::session_fork_end::SessionForkEndHandler;
use crate::handlers::session_map::SessionMapHandler;
use crate::handlers::session_suspend::SessionSuspendHandler;
use crate::handlers::snapshot_restore::SnapshotRestoreHandler;
use crate::handlers::turn_end::TurnEndHandler;
use crate::handlers::turn_end::MAX_CHUNK_HASH_LEN;
use crate::handlers::turn_start::TurnStartHandler;

use api::AppState;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use tokio::net::TcpListener;

fn load_config() -> Result<DaemonConfig, String> {
    let config_path = std::env::var("RAM_A_KV_CONFIG")
        .unwrap_or_else(|_| "/etc/ram-a-kv/config.toml".to_string());
    if !std::path::Path::new(&config_path).exists() {
        tracing::info!("no config file found, using defaults");
        return Ok(DaemonConfig::default());
    }
    let content = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("read config file {config_path}: {e}"))?;
    DaemonConfig::from_toml_str(&content)
        .map_err(|e| format!("parse config file {config_path}: {e}"))
}

// Returns true when `listen_addr` binds to a non-loopback interface, i.e. the
// HTTP endpoint is reachable from other hosts. Used to enforce that an
// `auth_token` is configured before such an exposure is allowed.
fn is_loopback_listen_addr(listen_addr: &str) -> bool {
    // Strip port: accept "127.0.0.1:port", "localhost:port", "[::1]:port", "::1:port".
    let host = listen_addr
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(listen_addr);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "")
}

// Bearer token authentication middleware. When `auth_token` is non-empty, all
// requests must carry `Authorization: Bearer <token>`. Loopback-only daemons
// with no token configured still pass through.
async fn require_auth(
    State(app_state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let expected = &app_state.auth_token;
    if !expected.is_empty() {
        let provided = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let ok = provided
            .map(|t| constant_time_eq(t.as_bytes(), expected.as_bytes()))
            .unwrap_or(false);
        if !ok {
            return (StatusCode::UNAUTHORIZED, "invalid or missing bearer token").into_response();
        }
    }
    next.run(request).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// Resolves when the daemon should shut down. The handlers are installed
// explicitly instead of relying on the default disposition: a daemon started as
// a background job of a non-interactive shell inherits SIG_IGN for SIGINT, so
// without an explicit handler `kill -INT` is a no-op and the process never
// exits (issue #5). Registering the signal replaces that inherited ignore.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigint = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "failed to install SIGINT handler");
                return std::future::pending::<()>().await;
            }
        };
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "failed to install SIGTERM handler");
                return std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = sigint.recv() => tracing::info!("received SIGINT, shutting down"),
            _ = sigterm.recv() => tracing::info!("received SIGTERM, shutting down"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("received interrupt, shutting down");
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let config = match load_config() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "refusing to start: config load failed");
            std::process::exit(1);
        }
    };

    if let Err(e) = config.validate() {
        tracing::error!(error = %e, "refusing to start: invalid config");
        std::process::exit(1);
    }

    // Refuse to start when the daemon would expose an unauthenticated /event
    // endpoint to non-loopback callers.
    if !is_loopback_listen_addr(&config.listen_addr) && config.auth_token.is_empty() {
        tracing::error!(
            addr = %config.listen_addr,
            "refusing to start: non-loopback listen_addr requires auth_token to be set"
        );
        std::process::exit(1);
    }

    // Pick backend: NoopBackend for tests, UCM (vllm-router /kv/prefetch) or
    // LMCache-Ascend (/memory/*) for production.
    let (backend, backend_url): (Arc<dyn KvCacheBackend>, String) = if config.noop_backend {
        tracing::info!("using noop backend (no LMCache calls)");
        (Arc::new(NoopBackend), config.lmcache_url.clone())
    } else if config.ucm_backend {
        tracing::info!(url = %config.ucm_url, "using UCM backend");
        (
            Arc::new(UCMBackend::new(config.ucm_url.clone())),
            config.ucm_url.clone(),
        )
    } else {
        tracing::info!(url = %config.lmcache_url, "using LMCache-Ascend backend");
        (
            Arc::new(LMCacheAscendBackend::new(config.lmcache_url.clone())),
            config.lmcache_url.clone(),
        )
    };

    let core_config = KvCacheConfig {
        enabled: true,
        debug_enabled: config.debug_enabled,
        trace_events: config.trace_events,
        debug_dir: config.debug_dir.clone(),
        backend_url,
        turn_start_prefetch: config.turn_start_prefetch,
        max_sessions: config.max_sessions,
    };
    let manager = Arc::new(KvCacheManager::new(core_config, backend));

    let session_store = crate::session_store::new_session_store(
        &config.session_store_path,
        config.max_sessions,
    )
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "session store init failed");
        panic!("cannot initialize session store")
    });

    // Rehydrate every persisted session so state survives daemon restarts.
    // Skip pinned sessions: a pin means the session was suspended (released
    // from memory on purpose) and must stay dormant until snapshot_restore
    // explicitly reactivates it.
    for session_id in session_store.list_all() {
        if session_store.is_pinned(&session_id) {
            tracing::info!(session_id = %session_id, "skipping pinned session on restart (dormant)");
            continue;
        }
        if let Some((map, turn_count)) = session_store.load(&session_id) {
            manager
                .restore_session(
                    &session_id,
                    manager_core::manager::SessionKvState::new(map, turn_count),
                )
                .await;
        }
    }
    // Rebuild global refcounts from the restored maps so shared chunks keep the
    // correct reference count after a daemon restart.
    manager.rebuild_refcounts().await;

    let mut registry = EventRegistry::new();
    registry.register("turn_start", Arc::new(TurnStartHandler));
    registry.register("turn_end", Arc::new(TurnEndHandler));
    registry.register("snapshot_restore", Arc::new(SnapshotRestoreHandler));
    registry.register("session_map", Arc::new(SessionMapHandler));
    registry.register("session_close", Arc::new(SessionCloseHandler));
    registry.register("session_suspend", Arc::new(SessionSuspendHandler));
    registry.register("session_fork", Arc::new(SessionForkHandler));
    registry.register("session_fork_end", Arc::new(SessionForkEndHandler));
    registry.register("health", Arc::new(HealthHandler));
    registry.register("agent_event", Arc::new(AgentEventHandler));

    let actrail_sink = match crate::handlers::actrail_relay::ActrailSink::new(&config) {
        Ok(Some(s)) => {
            tracing::info!(lib = config.actrail_sdk_lib.as_deref().unwrap_or(""),
                           "actrail-kv sdk enabled");
            Some(Arc::new(s))
        }
        Ok(None) => {
            tracing::info!("actrail-kv sdk disabled (no actrail_sdk_lib configured)");
            None
        }
        Err(e) => {
            tracing::error!(error = %e, "refusing to start: actrail SDK load failed");
            std::process::exit(1);
        }
    };

    let context = Arc::new(AppContext {
        manager: manager.clone(),
        session_store: session_store.clone(),
        actrail_sink,
        turn_start_prefetch_async: config.turn_start_prefetch_async,
        max_chunk_hashes: config.max_chunk_hashes,
    });

    let app_state = Arc::new(AppState {
        manager,
        registry: Arc::new(registry),
        session_store,
        context,
        auth_token: config.auth_token.clone(),
        actrail_analyzer_lib: config.actrail_analyzer_lib.clone(),
        actrail_reporter_lib: config.actrail_reporter_lib.clone(),
    });

    // Single route: everything flows through POST /event and the registry dispatches by "type".
    // axum's default body limit (2MiB) would reject a legal turn_end before the
    // handler ever sees it, so the limit covers the two independently bounded
    // payloads plus 2MiB headroom for debug_context:
    //   - chunk_hashes at the count cap, each at the 100-byte length cap;
    //   - actrail_capture.payload at its 8MiB cap.
    const MIB: usize = 1024 * 1024;
    let chunk_bytes = config
        .max_chunk_hashes
        .saturating_mul(MAX_CHUNK_HASH_LEN + 8);
    let body_limit = chunk_bytes
        .max(2 * MIB)
        .saturating_add(MAX_CAPTURE_PAYLOAD_BYTES)
        .saturating_add(2 * MIB);

    let app = Router::new()
        .route("/event", post(api::handle_event))
        .route("/actrail/analyze", post(actrail_api::handle_analyze))
        .route("/actrail/report", post(actrail_api::handle_report))
        .with_state(app_state.clone())
        .layer(axum::extract::DefaultBodyLimit::max(body_limit))
        .layer(middleware::from_fn_with_state(app_state, require_auth));

    tracing::info!(addr = %config.listen_addr, noop = config.noop_backend, "ram-a-kv daemon starting");
    let listener = TcpListener::bind(&config.listen_addr)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(addr = %config.listen_addr, error = %e, "failed to bind listen address");
            panic!("cannot bind listen address {}", config.listen_addr)
        });
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "server terminated with error");
            std::process::exit(1);
        });
    tracing::info!("ram-a-kv daemon stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    // RAM_A_KV_CONFIG is process-global; every test that mutates it takes this
    // lock so parallel test threads cannot observe each other's value.
    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn constant_time_eq_handles_equal_slices() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"a", b"a"));
    }

    #[test]
    fn constant_time_eq_handles_same_length_different_bytes() {
        assert!(!constant_time_eq(b"secret", b"secreu"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"\x00", b"\x01"));
    }

    #[test]
    fn constant_time_eq_handles_different_lengths() {
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(!constant_time_eq(b"a", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    // load_config must reject a file that exists but contains invalid TOML,
    // and must fall back to defaults only when the file is missing. The env
    // var is process-global, so this test is the only one touching it here.
    #[test]
    fn load_config_fails_on_invalid_toml_and_defaults_when_missing() {
        let _guard = ENV_LOCK.lock().unwrap();
        // Missing file -> Ok(defaults).
        let missing = "/tmp/ram-a-kv-config-does-not-exist-12345.toml";
        std::env::set_var("RAM_A_KV_CONFIG", missing);
        let cfg = load_config().expect("missing file must fall back to defaults");
        assert_eq!(cfg.listen_addr, "127.0.0.1:6998");

        // Existing file with invalid TOML -> Err.
        let bad_path = "/tmp/ram-a-kv-config-invalid-test.toml";
        std::fs::write(bad_path, "this is = not valid = toml ][").unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", bad_path);
        let res = load_config();
        assert!(res.is_err(), "invalid TOML must be rejected, not defaulted");
        let _ = std::fs::remove_file(bad_path);

        std::env::remove_var("RAM_A_KV_CONFIG");
    }
}
