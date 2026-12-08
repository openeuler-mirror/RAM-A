//! 验证独立原生动态库共享 SQLite 时的并发采集、快照读取和连接关闭。
use actrail_kv_sdk::*;
use serde_json::{json, Value};
use std::{path::Path, sync::mpsc, thread, time::Duration};

fn config(component: &str, directory: &Path) -> SdkConfig {
    let library_dir = std::env::var_os("ACTRAIL_SDK_LIB_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_path_buf()
        });
    SdkConfig {
        library_path: library_dir.join(format!("libactrail_{component}.so")),
        base_dir: directory.to_path_buf(),
        config_toml: Some(String::new()),
        overrides: Default::default(),
    }
}

fn input(index: usize) -> CaptureInput {
    CaptureInput {
        payload: json!({"model": "test", "messages": [
            {"role": "user", "content": format!("request {index}")}
        ]}),
        source: Some("concurrency-test".into()),
        session_key: Some(format!("session-{index}")),
        comparison: CaptureComparison {
            endpoint_key: "test".into(),
            agent_key: None,
            model_deployment_key: None,
            kv_namespace: None,
        },
    }
}

fn count(analyzer: &mut Analyzer) -> usize {
    let output = analyzer
        .analyze(&Selection {
            last_n: RecordLimit::All,
            ..Selection::default()
        })
        .unwrap();
    let data: Value = serde_json::from_str(output.json().unwrap().get()).unwrap();
    data["run"]["input_records"].as_u64().unwrap() as usize
}

#[test]
fn capture_while_analyzers_open_scan_and_close() {
    const ROUNDS: usize = 20;
    const WRITES: usize = 40;
    let directory = tempfile::tempdir().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    // 创建并提交首条记录后才启动分析，排除尚未建表的情形。
    thread::scope(|scope| {
        let path = directory.path();
        let writer = scope.spawn(move || {
            let mut receiver = ReceiverFactory::create(config("receiver", path)).unwrap();
            receiver.submit(&input(0)).unwrap();
            for round in 0..ROUNDS {
                ready_tx.send(()).unwrap();
                for offset in 1..=WRITES {
                    receiver.submit(&input(round * WRITES + offset)).unwrap();
                }
                done_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            receiver.close().unwrap();
        });
        for round in 0..ROUNDS {
            ready_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            // 每轮重新创建和关闭 analyzer，覆盖共享内存的打开和释放。
            let mut analyzer =
                AnalyzerFactory::create(config("analyzer", directory.path())).unwrap();
            let observed = count(&mut analyzer);
            assert!((round * WRITES + 1..=(round + 1) * WRITES + 1).contains(&observed));
            analyzer.close().unwrap();
            done_tx.send(()).unwrap();
        }
        writer.join().unwrap();
    });
    let mut analyzer = AnalyzerFactory::create(config("analyzer", directory.path())).unwrap();
    assert_eq!(count(&mut analyzer), ROUNDS * WRITES + 1);
    analyzer.close().unwrap();
}
