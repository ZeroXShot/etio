//! Integration tests: a real server on ephemeral ports, real OTLP clients.
#![allow(clippy::unwrap_used)]

use std::io::Write;

mod common;

use common::{MS, SEC, T0, config, get_json, traces};
use etio_core::rng::Rng;
use etio_otlp::proto::collector::trace::v1::trace_service_client::TraceServiceClient;
use etio_server::actor::Clock;
use etio_server::serve::Running;
use prost::Message;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_to_end_over_otlp_grpc_with_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let server = Running::start(config(Some(dir.path())), Clock::Manual).await.unwrap();
    let grpc = format!("http://{}", server.bound.otlp_grpc.unwrap());
    let api = format!("http://{}", server.bound.api.unwrap());
    let mut client = TraceServiceClient::connect(grpc).await.unwrap();
    let http = reqwest::Client::new();
    let mut events = server.engine.subscribe();

    // 12 minutes of normal traffic, then 2 minutes with a slow cart.
    let mut rng = Rng::seed_from_u64(1);
    let mut t = T0;
    while t < T0 + 840 * SEC {
        let extra = if (T0 + 600 * SEC..T0 + 720 * SEC).contains(&t) { 60 * MS } else { 0 };
        let resp = client.export(traces(&mut rng, t, extra)).await.unwrap().into_inner();
        assert!(resp.partial_success.is_none());
        t += 100 * MS;
        server.engine.advance(i64::try_from(t).unwrap()).unwrap();
    }
    // Let the engine drain the queue before querying.
    let status = get_json(&http, format!("{api}/api/v1/status")).await;
    assert!(status["series"].as_u64().unwrap() >= 12, "{status}");

    let services = get_json(&http, format!("{api}/api/v1/services")).await;
    let names: Vec<&str> = services.as_array().unwrap().iter().map(|s| s["service"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["cart", "frontend"]);

    let graph = get_json(&http, format!("{api}/api/v1/graph")).await;
    assert_eq!(graph["edges"][0][0], "frontend");
    assert_eq!(graph["edges"][0][1], "cart");

    let values = get_json(&http, format!("{api}/api/v1/series/values?service=cart&name=trace_local_p95")).await;
    assert!(values["values"].as_array().unwrap().iter().any(|v| v.as_f64().is_some_and(|x| x > 50.0)));

    let incidents = get_json(&http, format!("{api}/api/v1/incidents")).await;
    let list = incidents.as_array().unwrap();
    assert_eq!(list.len(), 1, "{incidents}");
    assert_eq!(list[0]["top"][0], "cart");
    let id = list[0]["id"].as_str().unwrap().to_owned();
    let detail = get_json(&http, format!("{api}/api/v1/incidents/{id}")).await;
    assert_eq!(detail["rca"]["ranking"][0]["service"], "cart");

    // The event stream saw the incident.
    let mut saw_open = false;
    while let Ok(e) = events.try_recv() {
        saw_open |= matches!(&*e, etio_engine::Event::IncidentOpened { .. });
    }
    assert!(saw_open);

    // Feedback is stored and readable back via GET /incidents/{id}/feedback and GET /feedback.
    let r = http
        .post(format!("{api}/api/v1/incidents/{id}/feedback"))
        .json(&serde_json::json!({"root_cause": "cart", "comment": "confirmed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let fb = get_json(&http, format!("{api}/api/v1/incidents/{id}/feedback")).await;
    assert_eq!(fb.as_array().unwrap().len(), 1);
    assert_eq!(fb[0]["root_cause"], "cart");
    let all_fb = get_json(&http, format!("{api}/api/v1/feedback")).await;
    assert_eq!(all_fb.as_array().unwrap().len(), 1);

    // Reanalyze existing incident with an alternative baseline method.
    let re: serde_json::Value = http
        .post(format!("{api}/api/v1/incidents/{id}/reanalyze"))
        .json(&serde_json::json!({"method": "max_score"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(re["method"], "max_score");
    assert_eq!(re["ranking"][0]["service"], "cart");

    // Filtered incident query works (by status and service).
    let filtered = get_json(&http, format!("{api}/api/v1/incidents?service=cart")).await;
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    let none = get_json(&http, format!("{api}/api/v1/incidents?service=nonexistent")).await;
    assert!(none.as_array().unwrap().is_empty());

    // Maintenance silences CRUD.
    let sil_resp = http
        .post(format!("{api}/api/v1/silences"))
        .json(&serde_json::json!({"service": "cart", "duration_s": 600, "reason": "deploy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(sil_resp.status(), 201);
    let sil: serde_json::Value = sil_resp.json().await.unwrap();
    let sil_id = sil["id"].as_str().unwrap().to_owned();
    let silences = get_json(&http, format!("{api}/api/v1/silences")).await;
    assert_eq!(silences.as_array().unwrap().len(), 1);
    let del = http.delete(format!("{api}/api/v1/silences/{sil_id}")).send().await.unwrap();
    assert_eq!(del.status(), 204);
    let silences = get_json(&http, format!("{api}/api/v1/silences")).await;
    assert!(silences.as_array().unwrap().is_empty());

    // Security headers are present on API responses.
    let sec_resp = http.get(format!("{api}/api/v1/status")).send().await.unwrap();
    assert_eq!(sec_resp.headers()["x-content-type-options"], "nosniff");
    assert_eq!(sec_resp.headers()["x-frame-options"], "DENY");
    assert_eq!(sec_resp.headers()["cache-control"], "no-store");

    // On-demand analysis at the fault start.
    let fault = (T0 + 600 * SEC) as f64 / 1e9;
    let r: serde_json::Value = http
        .post(format!("{api}/api/v1/analyze"))
        .json(&serde_json::json!({"anomaly_time": fault}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["ranking"][0]["service"], "cart");

    let metrics = http.get(format!("{api}/metrics")).send().await.unwrap().text().await.unwrap();
    assert!(
        metrics.contains("etio_ingest_requests_total{signal=\"traces\",transport=\"grpc\",outcome=\"ok\"} 8400"),
        "{metrics}"
    );

    // Restart from the snapshot: history and incidents survive.
    server.stop().await.unwrap();
    let server = Running::start(config(Some(dir.path())), Clock::Manual).await.unwrap();
    let api = format!("http://{}", server.bound.api.unwrap());
    let status = get_json(&http, format!("{api}/api/v1/status")).await;
    assert!(status["series"].as_u64().unwrap() >= 12);
    let detail = get_json(&http, format!("{api}/api/v1/incidents/{id}")).await;
    assert_eq!(detail["id"], id.as_str());
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn otlp_http_encodings_and_errors() {
    let server = Running::start(config(None), Clock::Manual).await.unwrap();
    let base = format!("http://{}", server.bound.otlp_http.unwrap());
    let http = reqwest::Client::new();
    let mut rng = Rng::seed_from_u64(2);
    let body = traces(&mut rng, T0, 0).encode_to_vec();

    // Protobuf.
    let r = http
        .post(format!("{base}/v1/traces"))
        .header("content-type", "application/x-protobuf")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/x-protobuf");

    // Gzip-compressed protobuf (case-insensitive Content-Encoding).
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&body).unwrap();
    let r = http
        .post(format!("{base}/v1/traces"))
        .header("content-type", "application/x-protobuf")
        .header("content-encoding", "GZIP")
        .body(gz.finish().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Zstd-compressed protobuf.
    let zstd_body = zstd::stream::encode_all(body.as_slice(), 1).unwrap();
    let r = http
        .post(format!("{base}/v1/traces"))
        .header("content-type", "application/x-protobuf")
        .header("content-encoding", "zstd")
        .body(zstd_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // A zstd bomb: 4 MiB of zeros exceed the 1 MiB decompressed limit.
    let zstd_bomb = zstd::stream::encode_all(vec![0u8; 4 << 20].as_slice(), 3).unwrap();
    let r = http
        .post(format!("{base}/v1/logs"))
        .header("content-type", "application/x-protobuf")
        .header("content-encoding", "zstd")
        .body(zstd_bomb)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);

    // JSON with an invalid span (partial success).
    let json = serde_json::json!({"resourceSpans": [{"scopeSpans": [{"spans": [
        {"traceId": "0102030405060708090a0b0c0d0e0f10", "spanId": "0102030405060708", "startTimeUnixNano": "1", "endTimeUnixNano": "2"},
        {"traceId": "", "spanId": ""}
    ]}]}]});
    let r = http.post(format!("{base}/v1/traces")).json(&json).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["partialSuccess"]["rejectedSpans"], "1");

    // Errors.
    let r = http.post(format!("{base}/v1/traces")).header("content-type", "text/plain").body("x").send().await.unwrap();
    assert_eq!(r.status(), 415);
    let r = http
        .post(format!("{base}/v1/traces"))
        .header("content-type", "application/x-protobuf")
        .body(vec![0x0a, 0xff])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // A gzip bomb: 4 MiB of zeros compress to a few KiB but exceed the 1 MiB limit.
    let mut bomb = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    bomb.write_all(&vec![0u8; 4 << 20]).unwrap();
    let r = http
        .post(format!("{base}/v1/logs"))
        .header("content-type", "application/x-protobuf")
        .header("content-encoding", "gzip")
        .body(bomb.finish().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bearer_tokens_protect_ingest_and_api() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ingest"), "in-token\n").unwrap();
    std::fs::write(dir.path().join("read"), "read-token\n").unwrap();
    let mut cfg = config(None);
    cfg.auth.ingest_token_file = Some(dir.path().join("ingest"));
    cfg.auth.read_token_file = Some(dir.path().join("read"));
    let server = Running::start(cfg, Clock::Manual).await.unwrap();
    let http = reqwest::Client::new();
    let otlp = format!("http://{}/v1/traces", server.bound.otlp_http.unwrap());
    let api = format!("http://{}", server.bound.api.unwrap());
    let body = traces(&mut Rng::seed_from_u64(3), T0, 0).encode_to_vec();
    let send = |token: Option<&'static str>| {
        let mut r = http.post(&otlp).header("content-type", "application/x-protobuf").body(body.clone());
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        r.send()
    };
    assert_eq!(send(None).await.unwrap().status(), 401);
    assert_eq!(send(Some("read-token")).await.unwrap().status(), 401);
    assert_eq!(send(Some("in-token")).await.unwrap().status(), 200);

    assert_eq!(http.get(format!("{api}/api/v1/status")).send().await.unwrap().status(), 401);
    assert_eq!(http.get(format!("{api}/api/v1/status")).bearer_auth("read-token").send().await.unwrap().status(), 200);
    assert_eq!(http.get(format!("{api}/healthz")).send().await.unwrap().status(), 200, "liveness stays open");

    // gRPC without the token is rejected.
    let mut client = TraceServiceClient::connect(format!("http://{}", server.bound.otlp_grpc.unwrap())).await.unwrap();
    let err = client.export(traces(&mut Rng::seed_from_u64(4), T0, 0)).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    server.stop().await.unwrap();
}
