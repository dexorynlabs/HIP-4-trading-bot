//! Websocket plumbing: connection helper and the order-post transport.
//!
//! `WsPoster` keeps one persistent, warm socket dedicated to `/exchange`
//! actions (`{"method":"post",...}`), so an order costs a single frame on an
//! open connection: no HTTP request setup, no head-of-line blocking behind
//! market data (the feed uses its own socket).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep, timeout, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async_tls_with_config, MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub const PING: &str = r#"{"method":"ping"}"#;

/// Connect with Nagle disabled (`TCP_NODELAY`).
pub async fn connect(url: &str) -> Result<WsStream> {
    let (ws, _) = connect_async_tls_with_config(url, None, true, None).await.with_context(|| format!("ws connect {url}"))?;
    Ok(ws)
}

/// Generic `{"channel": "...", "data": ...}` envelope. `data` stays raw so
/// each consumer decodes only what it needs.
#[derive(Deserialize)]
pub struct Envelope<'a> {
    #[serde(borrow)]
    pub channel: &'a str,
    #[serde(borrow, default)]
    pub data: Option<&'a RawValue>,
}

/// Exponential reconnect backoff: 250ms -> 5s.
pub struct Backoff(Duration);

impl Backoff {
    pub fn new() -> Self {
        Self(Duration::from_millis(250))
    }
    pub fn reset(&mut self) {
        self.0 = Duration::from_millis(250);
    }
    pub async fn wait(&mut self) {
        sleep(self.0).await;
        self.0 = (self.0 * 2).min(Duration::from_secs(5));
    }
}

// ---------------------------------------------------------------------------
// Order post transport
// ---------------------------------------------------------------------------

type Reply = oneshot::Sender<Result<Value>>;

struct Cmd {
    id: u64,
    text: String,
    reply: Reply,
}

#[derive(Deserialize)]
struct PostData {
    id: u64,
    response: PostResponse,
}

#[derive(Deserialize)]
struct PostResponse {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    payload: Value,
}

pub struct WsPoster {
    tx: mpsc::UnboundedSender<Cmd>,
    connected: watch::Receiver<bool>,
    next_id: AtomicU64,
    task: JoinHandle<()>,
}

impl WsPoster {
    pub fn spawn(url: String, ping_every: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (conn_tx, connected) = watch::channel(false);
        let task = tokio::spawn(run(url, rx, conn_tx, ping_every));
        Self { tx, connected, next_id: AtomicU64::new(1), task }
    }

    pub fn is_connected(&self) -> bool {
        *self.connected.borrow()
    }

    /// Wait (bounded) for the first connection, so the first order is warm.
    pub async fn wait_connected(&self, max: Duration) -> bool {
        let mut rx = self.connected.clone();
        timeout(max, rx.wait_for(|c| *c)).await.is_ok_and(|r| r.is_ok())
    }

    /// Send a signed `/exchange` body. Returns the same JSON the HTTP endpoint
    /// would. An error means "no answer over ws"; the caller may safely
    /// resend the *identical* body over HTTP, because Hyperliquid rejects
    /// a reused nonce, so it can never double-execute.
    pub async fn post_action(&self, body: &str, max_wait: Duration) -> Result<Value> {
        if !self.is_connected() {
            return Err(anyhow!("ws not connected"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let text = format!(r#"{{"method":"post","id":{id},"request":{{"type":"action","payload":{body}}}}}"#);
        let (reply, rx) = oneshot::channel();
        self.tx.send(Cmd { id, text, reply }).map_err(|_| anyhow!("ws poster task gone"))?;
        match timeout(max_wait, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("ws poster dropped request {id}")),
            Err(_) => Err(anyhow!("ws post {id} timed out after {}ms", max_wait.as_millis())),
        }
    }
}

impl Drop for WsPoster {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run(url: String, mut rx: mpsc::UnboundedReceiver<Cmd>, connected: watch::Sender<bool>, ping_every: Duration) {
    let mut backoff = Backoff::new();
    loop {
        let ws = match connect(&url).await {
            Ok(ws) => ws,
            Err(e) => {
                warn!(error = %e, "order ws connect failed");
                // Fail anything queued while down so callers fall back to HTTP immediately.
                while let Ok(cmd) = rx.try_recv() {
                    let _ = cmd.reply.send(Err(anyhow!("ws not connected")));
                }
                backoff.wait().await;
                continue;
            }
        };
        backoff.reset();
        info!(%url, "order ws connected");
        connected.send_replace(true);

        let (mut sink, mut stream) = ws.split();
        let mut pending: HashMap<u64, Reply> = HashMap::new();
        let mut ping = interval(ping_every);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.tick().await;

        let reason: String = loop {
            tokio::select! {
                biased;
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { return };
                    match sink.send(Message::Text(cmd.text)).await {
                        Ok(()) => { pending.insert(cmd.id, cmd.reply); }
                        Err(e) => {
                            let _ = cmd.reply.send(Err(anyhow!("ws send failed: {e}")));
                            break format!("send error: {e}");
                        }
                    }
                }
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => dispatch(&t, &mut pending),
                    Some(Ok(Message::Ping(p))) => { let _ = sink.send(Message::Pong(p)).await; }
                    Some(Ok(Message::Close(f))) => break format!("closed by server: {f:?}"),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break format!("read error: {e}"),
                    None => break "stream ended".into(),
                },
                _ = ping.tick() => {
                    if let Err(e) = sink.send(Message::Text(PING.into())).await {
                        break format!("ping failed: {e}");
                    }
                }
            }
        };

        connected.send_replace(false);
        for (_, reply) in pending.drain() {
            let _ = reply.send(Err(anyhow!("ws disconnected before response")));
        }
        warn!(%reason, "order ws disconnected; reconnecting");
        backoff.wait().await;
    }
}

fn dispatch(text: &str, pending: &mut HashMap<u64, Reply>) {
    let env: Envelope = match serde_json::from_str(text) {
        Ok(e) => e,
        Err(e) => {
            debug!(error = %e, "order ws: unparseable frame");
            return;
        }
    };
    match env.channel {
        "post" => {
            let Some(data) = env.data else { return };
            let Ok(post) = serde_json::from_str::<PostData>(data.get()) else {
                warn!(frame = %text, "order ws: bad post response");
                return;
            };
            let Some(reply) = pending.remove(&post.id) else { return };
            let res = match post.response.kind.as_str() {
                "error" => Err(anyhow!("exchange (ws) error: {}", post.response.payload)),
                _ => Ok(post.response.payload),
            };
            let _ = reply.send(res);
        }
        "pong" | "subscriptionResponse" => {}
        "error" => warn!(frame = %text, "order ws: error frame"),
        other => debug!(channel = other, "order ws: ignored frame"),
    }
}
