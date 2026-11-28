//! Streaming top-of-book for one coin over its own websocket.
//!
//! Publishes into a `watch` channel: consumers always see the *latest*
//! book and never work through a backlog of stale updates. On disconnect it
//! publishes `None`, so strategies stop trading instead of acting on a
//! frozen book.

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Error, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use super::info::{RawBook, RawLevel};
use super::ws::{connect, Backoff, Envelope, PING};
use crate::types::Book;
use crate::util::now_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedChannel {
    /// Best bid/offer only: smallest frames, fastest to parse.
    Bbo,
    /// Full L2 snapshot (top level extracted).
    L2Book,
}

impl FeedChannel {
    fn as_wire(self) -> &'static str {
        match self {
            FeedChannel::Bbo => "bbo",
            FeedChannel::L2Book => "l2Book",
        }
    }
}

impl FromStr for FeedChannel {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bbo" => Ok(Self::Bbo),
            "l2book" | "l2" => Ok(Self::L2Book),
            other => bail!("invalid FEED_CHANNEL '{other}' (expected bbo|l2Book)"),
        }
    }
}

#[derive(Deserialize)]
struct RawBbo {
    #[serde(default)]
    time: u64,
    bbo: [Option<RawLevel>; 2],
}

pub struct Feed {
    pub rx: watch::Receiver<Option<Book>>,
    last_msg_ms: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl Feed {
    pub fn spawn(url: String, coin: String, channel: FeedChannel, ping_every: Duration) -> Self {
        let (tx, rx) = watch::channel(None);
        let last_msg_ms = Arc::new(AtomicU64::new(0));
        let task = tokio::spawn(run(url, coin, channel, ping_every, tx, last_msg_ms.clone()));
        Self { rx, last_msg_ms, task }
    }

    /// True if the socket has been silent longer than `max_ms` (pongs count).
    pub fn is_stale(&self, max_ms: u64) -> bool {
        let last = self.last_msg_ms.load(Ordering::Relaxed);
        last == 0 || now_ms().saturating_sub(last) > max_ms
    }

    /// Wait (bounded) for the first book.
    pub async fn first_book(&mut self, max: Duration) -> Option<Book> {
        let r = tokio::time::timeout(max, self.rx.wait_for(Option::is_some)).await;
        match r {
            Ok(Ok(b)) => *b,
            _ => None,
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run(
    url: String,
    coin: String,
    channel: FeedChannel,
    ping_every: Duration,
    tx: watch::Sender<Option<Book>>,
    last_msg_ms: Arc<AtomicU64>,
) {
    let sub = json!({"method": "subscribe", "subscription": {"type": channel.as_wire(), "coin": coin}}).to_string();
    let mut backoff = Backoff::new();
    loop {
        let mut ws = match connect(&url).await {
            Ok(ws) => ws,
            Err(e) => {
                warn!(error = %e, "feed connect failed");
                backoff.wait().await;
                continue;
            }
        };
        if let Err(e) = ws.send(Message::Text(sub.clone())).await {
            warn!(error = %e, "feed subscribe failed");
            backoff.wait().await;
            continue;
        }
        backoff.reset();
        info!(%coin, channel = channel.as_wire(), "market feed connected");

        let mut ping = interval(ping_every);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.tick().await;

        let reason: String = loop {
            tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(Message::Text(t))) => {
                        let recv_at = Instant::now();
                        last_msg_ms.store(now_ms(), Ordering::Relaxed);
                        if let Some(book) = parse(&t, channel, recv_at) {
                            // Wake consumers only when the top of book actually moved.
                            tx.send_if_modified(|cur| match cur {
                                Some(c) if c.bid == book.bid && c.ask == book.ask => false,
                                _ => { *cur = Some(book); true }
                            });
                        }
                    }
                    Some(Ok(Message::Ping(p))) => { let _ = ws.send(Message::Pong(p)).await; }
                    Some(Ok(Message::Close(f))) => break format!("closed by server: {f:?}"),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break format!("read error: {e}"),
                    None => break "stream ended".into(),
                },
                _ = ping.tick() => {
                    if let Err(e) = ws.send(Message::Text(PING.into())).await {
                        break format!("ping failed: {e}");
                    }
                }
            }
        };
        tx.send_replace(None);
        warn!(%reason, "market feed disconnected; reconnecting");
        backoff.wait().await;
    }
}

fn parse(text: &str, channel: FeedChannel, recv_at: Instant) -> Option<Book> {
    let env: Envelope = serde_json::from_str(text).ok()?;
    let data = env.data?;
    match (env.channel, channel) {
        ("bbo", FeedChannel::Bbo) => {
            let raw: RawBbo = serde_json::from_str(data.get()).ok()?;
            let [bid, ask] = raw.bbo;
            Some(Book {
                bid: bid.as_ref().and_then(RawLevel::parse),
                ask: ask.as_ref().and_then(RawLevel::parse),
                exch_time_ms: raw.time,
                recv_at,
            })
        }
        ("l2Book", FeedChannel::L2Book) => serde_json::from_str::<RawBook>(data.get()).ok().map(|b| b.top(recv_at)),
        ("pong", _) | ("subscriptionResponse", _) => None,
        (other, _) => {
            debug!(channel = other, "feed: ignored frame");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bbo() {
        let t = r##"{"channel":"bbo","data":{"coin":"#10","time":1700000000000,"bbo":[{"px":"0.52","sz":"120","n":2},null]}}"##;
        let b = parse(t, FeedChannel::Bbo, Instant::now()).unwrap();
        assert_eq!(b.bid.unwrap().px, 0.52);
        assert!(b.ask.is_none());
        assert_eq!(b.exch_time_ms, 1_700_000_000_000);
    }

    #[test]
    fn parses_l2() {
        let t = r##"{"channel":"l2Book","data":{"coin":"#10","time":5,"levels":[[{"px":"0.4","sz":"10","n":1}],[{"px":"0.45","sz":"7","n":1},{"px":"0.5","sz":"9","n":1}]]}}"##;
        let b = parse(t, FeedChannel::L2Book, Instant::now()).unwrap();
        assert_eq!((b.bid.unwrap().px, b.ask.unwrap().px), (0.4, 0.45));
        assert!(parse(r#"{"channel":"pong"}"#, FeedChannel::Bbo, Instant::now()).is_none());
    }
}
