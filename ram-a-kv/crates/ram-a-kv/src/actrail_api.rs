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

//! Actrail-kv analysis and report endpoints: POST /actrail/analyze and
//! POST /actrail/report. Each analyze request creates a short-lived SDK
//! instance (loads .so, runs the operation, closes). Operations are
//! synchronous inside the SDK so they run on spawn_blocking to avoid
//! stalling the async runtime. Report uses the actrail-kv-reporter crate
//! directly (it shares the workspace) to read analysis.json and write the
//! rendered report file.

use actrail_kv_sdk::{
    AnalyzerFactory, RecordLimit, SdkConfig, SdkOverrides, Selection, TimeRange,
};
use analysis_contract::settings::AnalyzerSettingsOverrides;
use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::api::EventResponse;
use crate::AppState;

/// Resolve base_dir for SDK relative paths: directory of the daemon config
/// file, falling back to ~/.actrail/actrail-kv/.
fn config_base_dir() -> Result<PathBuf, String> {
    let path = std::env::var("RAM_A_KV_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/ram-a-kv/config.toml"));
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            return Ok(parent.to_path_buf());
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".actrail").join("actrail-kv"))
        .ok_or_else(|| "could not locate home directory for actrail base_dir".to_owned())
}

/// Resolve a relative output path against base_dir; absolute paths pass through.
fn resolve_output(base_dir: &Path, output: &str) -> PathBuf {
    let p = Path::new(output);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

// ---------------------------------------------------------------------------
// POST /actrail/analyze
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct AnalyzeRequest {
    #[serde(default)]
    session_keys: Option<Vec<String>>,
    #[serde(default)]
    time_ranges: Option<Vec<TimeRangeInput>>,
    #[serde(default)]
    last_n: Option<usize>,
    #[serde(default)]
    top_k: Option<usize>,
    #[serde(default)]
    comparison_window_seconds: Option<u64>,
    #[serde(default)]
    output: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TimeRangeInput {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    until: Option<String>,
}

pub async fn handle_analyze(
    State(state): State<std::sync::Arc<AppState>>,
    Json(req): Json<AnalyzeRequest>,
) -> Json<EventResponse> {
    let lib = match &state.actrail_analyzer_lib {
        Some(lib) if !lib.trim().is_empty() => lib.clone(),
        _ => {
            return Json(EventResponse::error(
                Some("actrail_analyze"),
                "actrail_analyzer_lib not configured",
            ))
        }
    };

    let base_dir = match config_base_dir() {
        Ok(d) => d,
        Err(e) => return Json(EventResponse::error(Some("actrail_analyze"), &e)),
    };

    let selection = Selection {
        session_keys: req.session_keys,
        time_ranges: req.time_ranges.map(|ranges| {
            ranges
                .into_iter()
                .map(|r| TimeRange {
                    from: r.from,
                    until: r.until,
                })
                .collect()
        }),
        last_n: req
            .last_n
            .and_then(std::num::NonZeroUsize::new)
            .map(RecordLimit::Last)
            .unwrap_or_default(),
    };

    let output_path = req
        .output
        .as_deref()
        .map(|o| resolve_output(&base_dir, o))
        .unwrap_or_else(|| base_dir.join("analysis.json"));

    let overrides = build_analyzer_overrides(req.top_k, req.comparison_window_seconds);

    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let mut analyzer = AnalyzerFactory::create(SdkConfig {
            library_path: lib.into(),
            base_dir: base_dir.clone(),
            config_toml: None,
            overrides,
        })
        .map_err(|e| format!("failed to load analyzer SDK: {e}"))?;

        let analysis = analyzer
            .analyze(&selection)
            .map_err(|e| format!("analysis failed: {e}"))?;
        analyzer.close().ok();

        analysis
            .export(&output_path)
            .map_err(|e| format!("failed to write analysis output: {e}"))?;

        Ok(json!({ "output": output_path.display().to_string() }))
    })
    .await;

    match result {
        Ok(Ok(data)) => Json(EventResponse::ok("actrail_analyze", data)),
        Ok(Err(e)) => Json(EventResponse::error(Some("actrail_analyze"), &e)),
        Err(e) => Json(EventResponse::error(
            Some("actrail_analyze"),
            &format!("analysis task failed: {e}"),
        )),
    }
}

fn build_analyzer_overrides(
    top_k: Option<usize>,
    comparison_window_seconds: Option<u64>,
) -> SdkOverrides {
    use actrail_kv_sdk::{AnalyzeConfigOverrides, ProjectionConfigOverrides};
    let options = AnalyzeConfigOverrides {
        top_k,
        projection: comparison_window_seconds.map(|secs| ProjectionConfigOverrides {
            comparison_window_seconds: Some(secs),
            ..Default::default()
        }),
        ..Default::default()
    };
    SdkOverrides {
        analyzer: Some(AnalyzerSettingsOverrides {
            options: Some(options),
            ..Default::default()
        }),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// POST /actrail/report
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ReportRequest {
    /// Path to analysis.json (from /actrail/analyze output).
    analysis: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    output: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReportEntry {
    format: String,
    output: String,
}

pub async fn handle_report(
    State(state): State<std::sync::Arc<AppState>>,
    Json(req): Json<ReportRequest>,
) -> Json<EventResponse> {
    // Calling actrail-kv-reporter directly means the endpoint would work even
    // without the configured library, so gate on it explicitly: an unset or
    // empty `actrail_reporter_lib` must fail instead of silently rendering a
    // report (issue #6). This mirrors handle_analyze.
    if state
        .actrail_reporter_lib
        .as_deref()
        .map_or(true, |lib| lib.trim().is_empty())
    {
        return Json(EventResponse::error(
            Some("actrail_report"),
            "actrail_reporter_lib not configured",
        ));
    }

    let base_dir = match config_base_dir() {
        Ok(d) => d,
        Err(e) => return Json(EventResponse::error(Some("actrail_report"), &e)),
    };

    let input_path = resolve_output(&base_dir, &req.analysis);

    // Determine format: "html" / "md" / both (None).
    let format = match req.format.as_deref() {
        Some("html") => Some(actrail_kv_reporter::ReportFormat::Html),
        Some("md") => Some(actrail_kv_reporter::ReportFormat::Markdown),
        Some(other) => {
            return Json(EventResponse::error(
                Some("actrail_report"),
                &format!("invalid format '{other}', expected 'html' or 'md'"),
            ))
        }
        None => None,
    };

    // Resolve output path(s).
    let output_base = req
        .output
        .as_deref()
        .map(|o| resolve_output(&base_dir, o))
        .unwrap_or_else(|| base_dir.join("report"));

    let format_for_path = format;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let paths = actrail_kv_reporter::report_paths(&output_base, format_for_path);
        let entries: Vec<ReportEntry> = paths
            .iter()
            .map(|(fmt, path)| ReportEntry {
                format: fmt.name().to_string(),
                output: path.display().to_string(),
            })
            .collect();

        // write_reports reads analysis.json and writes the report file(s).
        actrail_kv_reporter::write_reports(&input_path, &output_base, format_for_path)
            .map_err(|e| format!("failed to generate report: {e}"))?;

        Ok(json!({ "outputs": entries }))
    })
    .await;

    match result {
        Ok(Ok(data)) => Json(EventResponse::ok("actrail_report", data)),
        Ok(Err(e)) => Json(EventResponse::error(Some("actrail_report"), &e)),
        Err(e) => Json(EventResponse::error(
            Some("actrail_report"),
            &format!("report task failed: {e}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::AppState;
    use crate::event_registry::{AppContext, EventRegistry};
    use crate::session_store::MemorySessionStore;
    use axum::extract::State;
    use manager_core::backend::noop::NoopBackend;
    use manager_core::{KvCacheConfig, KvCacheManager};
    use serde_json::{json, Value};
    use std::sync::Arc;

    // Minimal AppState: handlers under test never touch the manager or registry,
    // so a NoopBackend + in-memory store is enough.
    fn state(analyzer: Option<&str>, reporter: Option<&str>) -> Arc<AppState> {
        let manager = Arc::new(KvCacheManager::new(
            KvCacheConfig::default(),
            Arc::new(NoopBackend),
        ));
        let store: Arc<dyn crate::session_store::SessionStore> =
            Arc::new(MemorySessionStore::new());
        let context = Arc::new(AppContext {
            manager: manager.clone(),
            session_store: store.clone(),
            actrail_sink: None,
            turn_start_prefetch_async: false,
            max_chunk_hashes: 32768,
        });
        Arc::new(AppState {
            manager,
            registry: Arc::new(EventRegistry::new()),
            session_store: store,
            context,
            auth_token: String::new(),
            actrail_analyzer_lib: analyzer.map(str::to_owned),
            actrail_reporter_lib: reporter.map(str::to_owned),
        })
    }

    fn body(response: &EventResponse) -> Value {
        serde_json::to_value(response).expect("response must serialize")
    }

    #[test]
    fn config_base_dir_uses_config_file_parent() {
        let _guard = crate::tests::ENV_LOCK.lock().unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", "/tmp/actrail-cov/config.toml");
        let dir = config_base_dir().expect("config file has a parent");
        std::env::remove_var("RAM_A_KV_CONFIG");
        assert_eq!(dir, PathBuf::from("/tmp/actrail-cov"));
    }

    #[test]
    fn config_base_dir_falls_back_to_home_for_relative_config() {
        let _guard = crate::tests::ENV_LOCK.lock().unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", "config.toml");
        let dir = config_base_dir().expect("home fallback");
        std::env::remove_var("RAM_A_KV_CONFIG");
        assert!(dir.ends_with(".actrail/actrail-kv"), "{}", dir.display());
    }

    #[test]
    fn resolve_output_keeps_absolute_and_joins_relative() {
        let base = Path::new("/srv/actrail");
        assert_eq!(
            resolve_output(base, "/tmp/out.json"),
            PathBuf::from("/tmp/out.json")
        );
        assert_eq!(
            resolve_output(base, "out/analysis.json"),
            PathBuf::from("/srv/actrail/out/analysis.json")
        );
    }

    #[test]
    fn analyzer_overrides_forward_top_k_and_window() {
        let overrides = build_analyzer_overrides(Some(7), Some(90));
        let value = serde_json::to_value(&overrides).expect("overrides serialize");
        assert_eq!(value["analyzer"]["options"]["top_k"], 7);
        assert_eq!(
            value["analyzer"]["options"]["projection"]["comparison_window_seconds"],
            90
        );
    }

    #[test]
    fn analyzer_overrides_default_when_unset() {
        let value = serde_json::to_value(build_analyzer_overrides(None, None)).unwrap();
        assert!(value["analyzer"]["options"].is_object(), "{value}");
        assert!(value["analyzer"]["options"]["top_k"].is_null(), "{value}");
    }

    #[tokio::test]
    async fn analyze_rejects_missing_library() {
        let Json(response) =
            handle_analyze(State(state(None, None)), Json(AnalyzeRequest::default())).await;
        let value = body(&response);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], "actrail_analyzer_lib not configured");
    }

    #[tokio::test]
    async fn analyze_rejects_blank_library() {
        let Json(response) = handle_analyze(
            State(state(Some("   "), None)),
            Json(AnalyzeRequest::default()),
        )
        .await;
        assert_eq!(body(&response)["error"], "actrail_analyzer_lib not configured");
    }

    #[tokio::test]
    async fn analyze_reports_sdk_load_failure() {
        let _guard = crate::tests::ENV_LOCK.lock().unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", "/tmp/actrail-cov/config.toml");
        let request = serde_json::from_value(json!({
            "session_keys": ["s1"],
            "time_ranges": [{"from": "2026-01-01T00:00:00Z"}],
            "last_n": 2,
            "top_k": 5,
            "comparison_window_seconds": 60,
            "output": "analysis.json"
        }))
        .expect("valid analyze request");
        let Json(response) = handle_analyze(
            State(state(Some("/nonexistent/libactrail_analyzer.so"), None)),
            Json(request),
        )
        .await;
        std::env::remove_var("RAM_A_KV_CONFIG");
        let value = body(&response);
        assert_eq!(value["ok"], false);
        assert!(
            value["error"]
                .as_str()
                .unwrap_or_default()
                .contains("failed to load analyzer SDK"),
            "{value}"
        );
    }

    // Omitting `output` exercises the default analysis.json path before the
    // SDK load failure aborts the request.
    #[tokio::test]
    async fn analyze_uses_default_output_when_omitted() {
        let _guard = crate::tests::ENV_LOCK.lock().unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", "/tmp/actrail-cov/config.toml");
        let request = serde_json::from_value(json!({"top_k": 3})).expect("valid request");
        let Json(response) = handle_analyze(
            State(state(Some("/nonexistent/libactrail_analyzer.so"), None)),
            Json(request),
        )
        .await;
        std::env::remove_var("RAM_A_KV_CONFIG");
        assert!(
            body(&response)["error"]
                .as_str()
                .unwrap_or_default()
                .contains("failed to load analyzer SDK")
        );
    }

    #[tokio::test]
    async fn report_rejects_missing_library() {
        let Json(response) = handle_report(
            State(state(None, None)),
            Json(report_request(json!({"analysis": "analysis.json"}))),
        )
        .await;
        assert_eq!(
            body(&response)["error"],
            "actrail_reporter_lib not configured"
        );
    }

    #[tokio::test]
    async fn report_rejects_blank_library() {
        let Json(response) = handle_report(
            State(state(None, Some(""))),
            Json(report_request(json!({"analysis": "analysis.json"}))),
        )
        .await;
        assert_eq!(
            body(&response)["error"],
            "actrail_reporter_lib not configured"
        );
    }

    #[tokio::test]
    async fn report_rejects_unknown_format() {
        let Json(response) = handle_report(
            State(state(None, Some("libactrail_reporter.so"))),
            Json(report_request(
                json!({"analysis": "analysis.json", "format": "pdf"}),
            )),
        )
        .await;
        let value = body(&response);
        assert_eq!(value["ok"], false);
        assert!(
            value["error"]
                .as_str()
                .unwrap_or_default()
                .contains("invalid format 'pdf'"),
            "{value}"
        );
    }

    // html / md / unspecified formats all reach write_reports, which fails on a
    // missing analysis file; this exercises report_paths + the error mapping.
    #[tokio::test]
    async fn report_reports_render_failure_for_missing_analysis() {
        let _guard = crate::tests::ENV_LOCK.lock().unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", "/tmp/actrail-cov/config.toml");
        for format in [Some("html"), Some("md"), None] {
            let mut request = json!({"analysis": "missing-analysis.json", "output": "report"});
            if let Some(format) = format {
                request["format"] = json!(format);
            }
            let Json(response) = handle_report(
                State(state(None, Some("libactrail_reporter.so"))),
                Json(report_request(request)),
            )
            .await;
            let value = body(&response);
            assert_eq!(value["ok"], false, "{value}");
            assert!(
                value["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("failed to generate report"),
                "{value}"
            );
        }
        std::env::remove_var("RAM_A_KV_CONFIG");
    }

    // Omitting `output` exercises the default "report" base path.
    #[tokio::test]
    async fn report_uses_default_output_when_omitted() {
        let _guard = crate::tests::ENV_LOCK.lock().unwrap();
        std::env::set_var("RAM_A_KV_CONFIG", "/tmp/actrail-cov/config.toml");
        let Json(response) = handle_report(
            State(state(None, Some("libactrail_reporter.so"))),
            Json(report_request(json!({"analysis": "missing-analysis.json"}))),
        )
        .await;
        std::env::remove_var("RAM_A_KV_CONFIG");
        assert!(
            body(&response)["error"]
                .as_str()
                .unwrap_or_default()
                .contains("failed to generate report")
        );
    }

    fn report_request(value: Value) -> ReportRequest {
        serde_json::from_value(value).expect("valid report request")
    }
}
