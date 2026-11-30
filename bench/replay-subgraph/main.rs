//! Serves canned subgraph responses so the router, not the subgraphs, is the bottleneck.
//!
//! The map is a JSON object: `"<path>\n<request body>"` -> response body.
//!
//!   bench-replay-subgraph serve  <map.json> <addr>
//!   bench-replay-subgraph record <map.json> <addr> <upstream base url>
//!
//! `record` proxies every request to the upstream (e.g. the real bench subgraphs) and saves
//! what it sees. `serve` answers from the map and returns 500 for anything it hasn't seen, so a
//! bench that drifts from the recording fails loudly instead of measuring errors.
//! Worker threads: `REPLAY_THREADS` (default: all CPUs, pin the process with taskset).

use std::{
    collections::HashMap,
    convert::Infallible,
    env,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, server::conn::http1, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

type Map = HashMap<String, Bytes>;

struct Recorder {
    upstream: String,
    client: reqwest::Client,
    path: String,
    // ponytail: global lock, only used while recording a handful of requests
    seen: Mutex<HashMap<String, String>>,
}

enum Mode {
    Serve(Map),
    Record(Recorder),
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let usage = "usage: bench-replay-subgraph serve <map.json> <addr> | record <map.json> <addr> <upstream>";
    let (mode, map_path, addr) = match args.get(1).map(String::as_str) {
        Some(m @ ("serve" | "record")) if args.len() >= 4 => (m, &args[2], &args[3]),
        _ => panic!("{usage}"),
    };

    let mode = if mode == "serve" {
        let raw: HashMap<String, String> = serde_json::from_slice(
            &std::fs::read(map_path).unwrap_or_else(|e| panic!("read {map_path}: {e}")),
        )
        .expect("map must be a JSON object of strings");
        eprintln!("serving {} canned responses on {addr}", raw.len());
        Mode::Serve(raw.into_iter().map(|(k, v)| (k, Bytes::from(v))).collect())
    } else {
        let upstream = args.get(4).expect(usage).trim_end_matches('/').to_string();
        let seen = std::fs::read(map_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        eprintln!("recording {upstream} into {map_path} on {addr}");
        Mode::Record(Recorder {
            upstream,
            client: reqwest::Client::new(),
            path: map_path.clone(),
            seen: Mutex::new(seen),
        })
    };

    let mut rt = tokio::runtime::Builder::new_multi_thread();
    if let Some(n) = env::var("REPLAY_THREADS").ok().and_then(|v| v.parse().ok()) {
        rt.worker_threads(n);
    }
    rt.enable_all()
        .build()
        .unwrap()
        .block_on(run(Arc::new(mode), addr));
}

async fn run(mode: Arc<Mode>, addr: &str) {
    let listener = TcpListener::bind(addr).await.expect("bind");
    loop {
        let (stream, _) = tokio::select! {
            _ = tokio::signal::ctrl_c() => return,
            accepted = listener.accept() => match accepted {
                Ok(v) => v,
                Err(e) => { eprintln!("accept: {e}"); continue; }
            },
        };
        let _ = stream.set_nodelay(true);
        let mode = mode.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| handle(req, mode.clone()));
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn handle(
    req: Request<Incoming>,
    mode: Arc<Mode>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = req.uri().path().to_string();
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    let key = format!("{path}\n{}", String::from_utf8_lossy(&body));

    let found = match &*mode {
        Mode::Serve(map) => map.get(&key).cloned(),
        Mode::Record(rec) => record(rec, &path, key.clone(), body).await,
    };
    Ok(match found {
        Some(bytes) => Response::builder()
            .header("content-type", "application/json")
            .body(Full::new(bytes))
            .unwrap(),
        None => {
            eprintln!("no canned response for {key}");
            Response::builder()
                .status(500)
                .body(Full::new(Bytes::from_static(b"no canned response")))
                .unwrap()
        }
    })
}

async fn record(rec: &Recorder, path: &str, key: String, body: Bytes) -> Option<Bytes> {
    let resp = rec
        .client
        .post(format!("{}{path}", rec.upstream))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let mut seen = rec.seen.lock().unwrap();
    if seen.insert(key, resp.clone()).is_none() {
        std::fs::write(&rec.path, serde_json::to_vec_pretty(&*seen).unwrap()).unwrap();
    }
    Some(Bytes::from(resp))
}
