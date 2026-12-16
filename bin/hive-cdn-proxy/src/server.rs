//! The I/O around `core`: an HTTP server for routers, an HTTP client for the CDN
//! and an optional store (see `store`). One task owns the core and feeds it;
//! everything that waits (CDN calls, the store) runs in spawned tasks and reports back.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

use crate::core::{Action, Config, Input, Millis, Proxy, Reply, ReqId, Upstream};
use crate::store::Store;

pub struct Settings {
    /// CDN base URL; the router's request path is appended as is.
    pub upstream: String,
    pub upstream_timeout: Duration,
    pub store: Option<Arc<Store>>,
    pub cfg: Config,
}

enum Msg {
    Request {
        path: String,
        cdn_key: String,
        if_none_match: Option<String>,
        tx: oneshot::Sender<Reply>,
    },
    Input(Input),
}

/// Serves until the listener fails.
pub async fn serve(listener: tokio::net::TcpListener, settings: Settings) -> std::io::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(drive(settings, tx.clone(), rx));
    let app = axum::Router::new()
        .route("/_proxy/health", axum::routing::get(|| async { "ok" }))
        .fallback(handle)
        .with_state(tx);
    axum::serve(listener, app).await
}

async fn handle(State(tx): State<mpsc::UnboundedSender<Msg>>, req: Request) -> Response {
    let headers = req.headers();
    let Some(cdn_key) = header(headers, "x-hive-cdn-key") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    let msg = Msg::Request {
        path: req.uri().path().to_string(),
        cdn_key,
        if_none_match: header(headers, "if-none-match"),
        tx: reply_tx,
    };
    if tx.send(msg).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match reply_rx.await {
        Ok(Reply::Ok { etag, body }) => Response::builder()
            .status(StatusCode::OK)
            .header("etag", etag)
            .body(Body::from(body))
            .unwrap(),
        Ok(Reply::NotModified) => StatusCode::NOT_MODIFIED.into_response(),
        Ok(Reply::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Ok(Reply::Unauthorized) => StatusCode::UNAUTHORIZED.into_response(),
        Ok(Reply::Unavailable) | Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name)?.to_str().ok().map(str::to_string)
}

fn now() -> Millis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as Millis
}

async fn drive(
    settings: Settings,
    tx: mpsc::UnboundedSender<Msg>,
    mut rx: mpsc::UnboundedReceiver<Msg>,
) {
    let mut core = Proxy::new(settings.cfg.clone(), settings.store.is_some());
    let client = reqwest::Client::builder()
        .timeout(settings.upstream_timeout)
        .build()
        .expect("http client");
    let mut pending: HashMap<ReqId, oneshot::Sender<Reply>> = HashMap::new();
    let mut next_id: ReqId = 1;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        let input = tokio::select! {
            msg = rx.recv() => match msg {
                Some(Msg::Request { path, cdn_key, if_none_match, tx }) => {
                    let id = next_id;
                    next_id += 1;
                    pending.insert(id, tx);
                    Input::Request { id, path, cdn_key, if_none_match }
                }
                Some(Msg::Input(input)) => input,
                None => return,
            },
            _ = tick.tick() => Input::Tick,
        };
        for action in core.handle(now(), input) {
            act(action, &settings, &client, &tx, &mut pending);
        }
    }
}

fn act(
    action: Action,
    settings: &Settings,
    client: &reqwest::Client,
    tx: &mpsc::UnboundedSender<Msg>,
    pending: &mut HashMap<ReqId, oneshot::Sender<Reply>>,
) {
    let tx = tx.clone();
    let send = move |input| {
        let _ = tx.send(Msg::Input(input));
    };
    match action {
        Action::Reply { id, reply } => {
            if let Some(waiter) = pending.remove(&id) {
                let _ = waiter.send(reply);
            }
        }
        Action::Fetch {
            fetch,
            path,
            cdn_key,
            etag,
        } => {
            let mut req = client
                .get(format!("{}{path}", settings.upstream.trim_end_matches('/')))
                .header("x-hive-cdn-key", cdn_key);
            if let Some(etag) = etag {
                req = req.header("if-none-match", etag);
            }
            tokio::spawn(async move {
                let result = fetch_upstream(req).await;
                send(Input::Upstream { fetch, result });
            });
        }
        action => {
            let Some(store) = settings.store.clone() else {
                return;
            };
            tokio::spawn(async move {
                if let Some(input) = run_store(&store, action).await {
                    send(input);
                }
            });
        }
    }
}

async fn fetch_upstream(req: reqwest::RequestBuilder) -> Upstream {
    let Ok(resp) = req.send().await else {
        return Upstream::Failed;
    };
    match resp.status().as_u16() {
        304 => Upstream::NotModified,
        404 => Upstream::NotFound,
        401 | 403 => Upstream::Unauthorized,
        200 => {
            let etag = header(resp.headers(), "etag");
            let Ok(body) = resp.bytes().await else {
                return Upstream::Failed;
            };
            // the CDN always sends one; without it, the body's hash still names the version
            let etag = etag.unwrap_or_else(|| format!("\"{}\"", hex(&Sha256::digest(&body))));
            Upstream::Ok { etag, body }
        }
        _ => Upstream::Failed,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs one store action and turns a load into the core's input.
/// A slow store must not hold routers up: a load that takes longer is a miss,
/// and the CDN is asked instead.
const STORE_TIMEOUT: Duration = Duration::from_secs(2);

async fn run_store(store: &Store, action: Action) -> Option<Input> {
    match action {
        Action::StoreLoad { key } => {
            let record = tokio::time::timeout(STORE_TIMEOUT, store.load(&key))
                .await
                .ok()
                .flatten();
            return Some(Input::StoreLoaded { key, record });
        }
        Action::StorePut { key, record } => {
            drop(tokio::time::timeout(STORE_TIMEOUT, store.put(&key, &record)).await)
        }
        Action::StoreTouch { key, used_at } => {
            drop(tokio::time::timeout(STORE_TIMEOUT, store.touch(&key, used_at)).await)
        }
        Action::StoreDelete { key } => {
            drop(tokio::time::timeout(STORE_TIMEOUT, store.delete(&key)).await)
        }
        Action::StoreDeleteCred { cred } => {
            drop(tokio::time::timeout(STORE_TIMEOUT, store.delete_cred(&cred)).await)
        }
        Action::StoreSweep { unused_before } => store.sweep(unused_before).await,
        Action::Reply { .. } | Action::Fetch { .. } => {}
    }
    None
}
