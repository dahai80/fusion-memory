use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use fm_server::http::HttpState;
use fm_server::{build_server_engine, EngineHandle};
use serde_json::Value;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tower::ServiceExt;

fn stub_state(dir: &std::path::Path) -> HttpState {
    let cfg = fm_server::ServerConfig {
        data_dir: dir.to_path_buf(),
        http_port: 0,
        api_key: String::new(),
        uds_enabled: false,
        ..Default::default()
    };
    let se = build_server_engine(&cfg, true).expect("stub engine build");
    let concrete = Arc::new(se.engine);
    let engine = EngineHandle::new(concrete.clone());
    HttpState {
        engine,
        concrete: Some(concrete),
        api_key: Arc::new("test-key".into()),
        metrics: fm_server::metrics::HttpMetrics::new(),
        gateway_origin_required: false,
        default_tenant: Arc::new(String::new()),
        multi_tenant: false,
        acl: false,
        verifier: fm_server::identity::noop_verifier(),
    }
}

fn request(method: &str, params: Value, id: u64) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": id
    })
    .to_string()
}

async fn post_http(app: &axum::Router, path: &str, body: &str) -> (u16, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", "Bearer test-key")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let code = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "HTTP response is not JSON ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (code, value)
}

async fn post_uds(sock: &std::path::Path, body: &str) -> Value {
    let mut stream = UnixStream::connect(sock).await.expect("connect UDS");
    stream.write_all(body.as_bytes()).await.unwrap();
    stream.write_all(b"\n").await.unwrap();
    stream.flush().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).expect("UDS response JSON")
}

fn without_created_at(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(without_created_at).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "created_at")
                .map(|(key, value)| (key.clone(), without_created_at(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[tokio::test]
async fn immunization_http_matches_uds_dispatch() {
    let dir = tempdir().expect("tempdir");
    let st = stub_state(dir.path());
    let app = fm_server::http::app(st.clone());
    let sock = dir.path().join("immunization.sock");
    let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let uds_task = tokio::spawn(fm_server::uds::serve(
        sock.clone(),
        st.engine,
        shutdown_rx,
        Arc::new(String::new()),
    ));
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(sock.exists(), "UDS listener did not start");

    let put = request(
        "immunization.put",
        serde_json::json!({
            "error_pattern": "cargo build failed: missing crate",
            "correct_resolution": "add the missing dependency",
            "source_producer": "http-http-test",
            "confidence": 0.8
        }),
        1,
    );
    let (code, http_put) = post_http(&app, "/v1/memory/immunization_put", &put).await;
    assert_eq!(code, 200, "HTTP put response: {http_put}");
    assert_eq!(http_put["result"]["created"], true);

    let query = request(
        "immunization.query",
        serde_json::json!({
            "error_signature": "cargo build failed: missing crate",
            "limit": 20
        }),
        2,
    );
    let (code, http_query) = post_http(&app, "/v1/memory/immunization_query", &query).await;
    let uds_query = post_uds(&sock, &query).await;
    assert_eq!(code, 200, "HTTP query response: {http_query}");
    assert_eq!(http_query["result"], uds_query["result"]);
    assert_eq!(http_query["result"].as_array().unwrap().len(), 1);
    assert_eq!(http_query["result"][0]["source_producer"], "http-http-test");

    let violation = request(
        "immunization.violation",
        serde_json::json!({"error_pattern": "cargo build failed: missing crate"}),
        3,
    );
    let (code, http_violation) =
        post_http(&app, "/v1/memory/immunization_violation", &violation).await;
    assert_eq!(code, 200, "HTTP violation response: {http_violation}");
    assert_eq!(http_violation["result"]["violation_count"], 1);
    let uds_violation = post_uds(&sock, &violation).await;
    assert_eq!(uds_violation["result"]["violation_count"], 2);

    let demote = request(
        "immunization.demote",
        serde_json::json!({"error_pattern": "cargo build failed: missing crate"}),
        4,
    );
    let (code, http_demote) = post_http(&app, "/v1/memory/immunization_demote", &demote).await;
    assert_eq!(code, 200, "HTTP demote response: {http_demote}");
    assert_eq!(http_demote["result"]["status"], "demoted");

    let (code, auth) = post_http(
        &app,
        "/v1/memory/immunization_query",
        &request("immunization.query", serde_json::json!({}), 5),
    )
    .await;
    assert_eq!(code, 200, "authenticated query response: {auth}");
    uds_task.abort();
}

#[tokio::test]
async fn immunization_http_and_uds_same_result_on_separate_engines() {
    let http_dir = tempdir().expect("http tempdir");
    let uds_dir = tempdir().expect("UDS tempdir");
    let http_st = stub_state(http_dir.path());
    let uds_st = stub_state(uds_dir.path());
    let app = fm_server::http::app(http_st);
    let sock = uds_dir.path().join("immunization-parity.sock");
    let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let uds_task = tokio::spawn(fm_server::uds::serve(
        sock.clone(),
        uds_st.engine,
        shutdown_rx,
        Arc::new(String::new()),
    ));
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(sock.exists(), "UDS listener did not start");

    let put = request(
        "immunization.put",
        serde_json::json!({
            "error_pattern": "cargo build failed: missing crate",
            "correct_resolution": "add the missing dependency",
            "source_producer": "parity-test",
            "confidence": 0.8
        }),
        1,
    );
    let (code, http_put) = post_http(&app, "/v1/memory/immunization_put", &put).await;
    let uds_put = post_uds(&sock, &put).await;
    assert_eq!(code, 200, "HTTP put response: {http_put}");
    assert_eq!(
        without_created_at(&http_put["result"]),
        without_created_at(&uds_put["result"])
    );

    for (method, path, params, id) in [
        (
            "immunization.query",
            "/v1/memory/immunization_query",
            serde_json::json!({"error_signature": "cargo build failed: missing crate"}),
            2,
        ),
        (
            "immunization.violation",
            "/v1/memory/immunization_violation",
            serde_json::json!({"error_pattern": "cargo build failed: missing crate"}),
            3,
        ),
        (
            "immunization.demote",
            "/v1/memory/immunization_demote",
            serde_json::json!({"error_pattern": "cargo build failed: missing crate"}),
            4,
        ),
    ] {
        let body = request(method, params, id);
        let (code, http) = post_http(&app, path, &body).await;
        let uds = post_uds(&sock, &body).await;
        assert_eq!(code, 200, "HTTP {method} response: {http}");
        assert_eq!(
            without_created_at(&http["result"]),
            without_created_at(&uds["result"]),
            "transport parity: {method}"
        );
    }
    uds_task.abort();
}
