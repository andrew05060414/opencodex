use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::HOST;
use hyper::{HeaderMap, Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use ocx_host::attestation;
use ocx_host::auth::capability::{
    LOCAL_CAPABILITY_HEADER, LOCAL_EXPECTED_PID_HEADER, LOCAL_EXPIRES_AT_HEADER,
    LOCAL_NONCE_HEADER, create_local_read_capability,
};
use ocx_host::state::{RequestLogEntry, SpendSummary, UsageTotals, unix_now_ms};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::common;

pub async fn start_r10_ok_upstream() -> u16 {
    common::start_raw_upstream(|mut sock, _req| async move {
        let body = json!({
            "id": "resp_r10_1",
            "object": "response",
            "status": "completed",
            "model": "m1",
            "output": [],
            "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    })
    .await
}

pub fn plant_runtime_fixtures(
    dir: &Path,
    planted_posix: &str,
    planted_win: &str,
    planted_email: &str,
    planted_secret: &str,
) {
    write_json(
        dir.join("config.json"),
        &json!({ "engine": "rust", "port": 10100, "providers": {} }),
    );
    write_ready_manifest(
        dir,
        json!({ "config": { "format": 2 }, "auth": { "format": 1 } }),
    );
    fs::create_dir_all(dir.join("link")).unwrap();
    write_json(
        dir.join("link").join("links.json"),
        &json!({
            "version": 1,
            "links": [
                { "id": "lnk_1", "alias": "a", "childKind": "ephemeral" },
                { "id": "lnk_2", "alias": "b", "childKind": "full" }
            ]
        }),
    );
    write_json(
        dir.join("update-job.json"),
        &json!({
            "status": "succeeded",
            "latestVersion": "2.101.0",
            "updatedAt": "2027-01-02T11:05:00.000Z",
            "log": [planted_posix, planted_win, planted_email, planted_secret]
        }),
    );
    fs::create_dir_all(dir.join("update")).unwrap();
    write_json(
        dir.join("update").join("journal.json"),
        &json!({
            "schema": 1,
            "kind": "update",
            "phase": "probation",
            "from": { "root": planted_posix, "version": "2.100.0" },
            "to": { "root": planted_win, "version": "2.101.0" }
        }),
    );
}

pub async fn send_req(
    port: u16,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Bytes,
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    common::spawn_fixture(conn);
    let mut builder = Request::builder().method(method).uri(path);
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        builder = builder.header(HOST, format!("127.0.0.1:{port}"));
    }
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let resp = sender
        .send_request(builder.body(Full::new(body)).unwrap())
        .await
        .unwrap();
    let (status, hdrs) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, hdrs, bytes)
}

pub async fn get_status(port: u16, path: &str, headers: &[(&str, &str)]) -> StatusCode {
    send_req(port, Method::GET, path, headers, Bytes::new())
        .await
        .0
}

pub fn write_json(path: std::path::PathBuf, val: &Value) {
    fs::write(path, val.to_string()).unwrap();
}

pub fn write_ready_manifest(dir: &Path, stores: Value) {
    write_json(
        dir.join("state-manifest.json"),
        &json!({
            "schema": 1,
            "homeId": "11111111-2222-4333-8444-555555555555",
            "writtenBy": { "version": "2.100.0", "engine": "ts" },
            "stores": stores,
        }),
    );
}

pub fn dir_snapshot(dir: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let len = fs::symlink_metadata(entry.path())
            .map(|m| m.len())
            .unwrap_or(0);
        out.push((name, len));
    }
    out.sort();
    out
}

pub fn make_entry(id: &str, ts: i64, provider: &str, model: &str, tokens: u64) -> RequestLogEntry {
    let mut extra = BTreeMap::new();
    extra.insert(
        "rawSecret".to_owned(),
        json!(concat!("sk-", "extra-leak-999999")),
    );
    RequestLogEntry {
        request_id: id.to_owned(),
        logical_request_id: Some(id.to_owned()),
        timestamp: ts,
        provider: provider.to_owned(),
        model: model.to_owned(),
        requested_model: Some(format!("{provider}/{model}")),
        status: 200,
        duration_ms: 42,
        terminal_status: Some("completed".to_owned()),
        close_reason: Some("terminal".to_owned()),
        error_code: None,
        terminal_source: Some("upstream".to_owned()),
        usage_status: "reported".to_owned(),
        usage: Some(UsageTotals::from_counts(tokens, 5, Some(tokens + 5))),
        total_tokens: Some(tokens + 5),
        attempts: vec![],
        spend: Some(SpendSummary::new(1, 1, 0)),
        extra,
    }
}

pub fn assert_no_sensitive_leaks(label: &str, raw: &str, forbidden: &[&str]) {
    let lower = raw.to_ascii_lowercase();
    for needle in forbidden {
        assert!(
            !lower.contains(&needle.to_ascii_lowercase()),
            "{label} leaked {needle:?}: {raw}"
        );
    }
}

pub fn plant_cgate_r1_fixtures(
    dir: &Path,
    tok_sess: &str,
    tok_data: &str,
    tok_relay: &str,
    tok_rw: &str,
    tok_sk: &str,
) {
    fs::write(
        dir.join("config.json"),
        json!({ "engine": tok_sess }).to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("feature-safety.json"),
        json!({ "disabled": ["wasm-core", tok_sk, tok_relay, tok_rw] }).to_string(),
    )
    .unwrap();
    let mut dirty_row = make_entry("req-dirty", unix_now_ms(), "p1", "m1", 10);
    dirty_row.error_code = Some("/Users/alice/.opencodex/auth.json".to_owned());
    dirty_row.close_reason = Some(format!("failed for alice@example.com {tok_data} {tok_rw}"));
    fs::write(
        dir.join("usage.jsonl"),
        serde_json::to_string(&dirty_row).unwrap() + "\n",
    )
    .unwrap();
    fs::write(dir.join("probe.sqlite"), b"SQLite format 3\0").unwrap();
    fs::create_dir_all(dir.join("d1/d2/d3/d4")).unwrap();
    fs::write(dir.join("d1/d2/d3/d4/deep.txt"), b"x").unwrap();
}

pub async fn assert_forged_local_read_rejected(home_dir: &Path, port: u16, paths: &[&str]) {
    let secret = ocx_host::identity::read_runtime_port(home_dir)
        .expect("runtime-port.json")
        .attestation_secret;
    let pid = std::process::id();
    let pid_s = pid.to_string();
    let exp = unix_now_ms() + 8_000;
    let exp_s = exp.to_string();
    for &path in paths {
        let nonce = attestation::create_secret().unwrap();
        assert!(
            create_local_read_capability(&secret, &nonce, "GET", path, pid, port, exp).is_none()
        );
        let payload = format!(
            "opencodex-local-management-read-v1\n{nonce}\nGET\n{path}\n{pid}\n{port}\n{exp}"
        );
        let forged = attestation::base64url_encode(&attestation::hmac_sha256(
            secret.as_bytes(),
            payload.as_bytes(),
        ));
        let (st, _, _) = send_req(
            port,
            Method::GET,
            path,
            &[
                (LOCAL_EXPECTED_PID_HEADER, pid_s.as_str()),
                (LOCAL_NONCE_HEADER, nonce.as_str()),
                (LOCAL_EXPIRES_AT_HEADER, exp_s.as_str()),
                (LOCAL_CAPABILITY_HEADER, forged.as_str()),
            ],
            Bytes::new(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "local-read rejected on {path}"
        );
    }
}

pub const TS_PARITY_PROBE_SCRIPT: &str = r#"
  import { featureSafetyStatus } from "./src/features/kill-switches.ts";
  import { resolveEngineSelection } from "./src/runtime/engine-selection.ts";
  import { safeConfigDTO } from "./src/server/auth-cors-provider-editor.ts";
  const cfg = {
    port: 0,
    hostname: "127.0.0.1",
    defaultProvider: "p1",
    providers: {
      p1: { adapter: "openai-responses", baseUrl: "http://127.0.0.1:9/v1", authMode: "key", apiKey: "key-p1", allowPrivateNetwork: true, upstreamWebsocket: false },
      p2: { adapter: "openai-responses", baseUrl: "http://127.0.0.1:10/v1", authMode: "key", apiKey: "key-p2", allowPrivateNetwork: true, upstreamWebsocket: false },
    },
  };
  console.log(JSON.stringify({
    featureSafety: featureSafetyStatus(),
    engineSelection: resolveEngineSelection("rust", false),
    config: safeConfigDTO(cfg),
  }));
"#;

pub enum OrderedJson {
    Object(Vec<(String, OrderedJson)>),
    Array(Vec<OrderedJson>),
    Other,
}

impl OrderedJson {
    pub fn parse(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).expect("valid JSON bytes")
    }

    pub fn keys(&self) -> Vec<&str> {
        match self {
            Self::Object(entries) => entries.iter().map(|(k, _)| k.as_str()).collect(),
            _ => panic!("expected JSON object"),
        }
    }

    pub fn get(&self, key: &str) -> &OrderedJson {
        match self {
            Self::Object(entries) => entries
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v)
                .unwrap_or_else(|| panic!("missing key {key}")),
            _ => panic!("expected JSON object"),
        }
    }

    pub fn index(&self, idx: usize) -> &OrderedJson {
        match self {
            Self::Array(items) => items
                .get(idx)
                .unwrap_or_else(|| panic!("missing index {idx}")),
            _ => panic!("expected JSON array"),
        }
    }
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedVisitor;

        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = OrderedJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, OrderedJson>()? {
                    entries.push((k, v));
                }
                Ok(OrderedJson::Object(entries))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(v) = seq.next_element::<OrderedJson>()? {
                    items.push(v);
                }
                Ok(OrderedJson::Array(items))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }

            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OrderedJson::Other)
            }
        }

        deserializer.deserialize_any(OrderedVisitor)
    }
}
