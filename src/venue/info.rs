//! `/info` client: metadata, balances, open orders, book snapshots.
//! Never used on the order hot path except for one-shot modes.

use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::meta::OutcomeMeta;
use crate::types::{Book, Level};

#[derive(Debug, Clone, Deserialize)]
pub struct SpotBalance {
    pub coin: String,
    #[serde(default)]
    pub total: String,
    #[serde(default)]
    pub hold: String,
}

impl SpotBalance {
    pub fn total(&self) -> f64 {
        self.total.parse().unwrap_or(0.0)
    }
    /// Free to trade (total minus amount locked in resting orders).
    pub fn available(&self) -> f64 {
        self.total() - self.hold.parse().unwrap_or(0.0)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct OpenOrder {
    pub coin: String,
    pub limit_px: String,
    pub oid: u64,
    /// "B" bid, "A" ask.
    pub side: String,
    pub sz: String,
    #[serde(default)]
    pub timestamp: u64,
    #[serde(default)]
    pub cloid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpotState {
    #[serde(default)]
    balances: Vec<SpotBalance>,
}

#[derive(Debug, Deserialize)]
pub struct RawLevel {
    pub px: String,
    pub sz: String,
}

impl RawLevel {
    pub fn parse(&self) -> Option<Level> {
        Some(Level { px: self.px.parse().ok()?, sz: self.sz.parse().ok()? })
    }
}

/// `l2Book` shape, shared with the websocket feed.
#[derive(Debug, Deserialize)]
pub struct RawBook {
    #[serde(default)]
    pub time: u64,
    pub levels: Vec<Vec<RawLevel>>,
}

impl RawBook {
    pub fn top(&self, recv_at: Instant) -> Book {
        let best = |i: usize| self.levels.get(i).and_then(|side| side.first()).and_then(RawLevel::parse);
        Book { bid: best(0), ask: best(1), exch_time_ms: self.time, recv_at }
    }
}

#[derive(Clone)]
pub struct InfoClient {
    http: reqwest::Client,
    url: String,
}

impl InfoClient {
    pub fn new(http: reqwest::Client, api_url: &str) -> Self {
        Self { http, url: format!("{}/info", api_url.trim_end_matches('/')) }
    }

    pub async fn post<T: DeserializeOwned>(&self, body: &Value) -> Result<T> {
        let resp = self.http.post(&self.url).json(body).send().await.context("info request failed")?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("info body")?;
        if !status.is_success() {
            bail!("info {} -> HTTP {}: {}", body["type"], status, String::from_utf8_lossy(&bytes));
        }
        serde_json::from_slice(&bytes)
            .with_context(|| format!("decode info {}: {}", body["type"], String::from_utf8_lossy(&bytes[..bytes.len().min(300)])))
    }

    pub async fn outcome_meta(&self) -> Result<OutcomeMeta> {
        self.post(&json!({"type": "outcomeMeta"})).await
    }

    pub async fn spot_balances(&self, user: &str) -> Result<Vec<SpotBalance>> {
        let s: SpotState = self.post(&json!({"type": "spotClearinghouseState", "user": user})).await?;
        Ok(s.balances)
    }

    /// Available (unlocked) balance of one token, e.g. `+10` or `USDC`.
    pub async fn balance_of(&self, user: &str, token: &str) -> Result<f64> {
        Ok(self.spot_balances(user).await?.iter().find(|b| b.coin == token).map(SpotBalance::available).unwrap_or(0.0))
    }

    pub async fn open_orders(&self, user: &str) -> Result<Vec<OpenOrder>> {
        self.post(&json!({"type": "openOrders", "user": user})).await
    }

    pub async fn l2_book(&self, coin: &str) -> Result<Book> {
        let raw: RawBook = self.post(&json!({"type": "l2Book", "coin": coin})).await?;
        Ok(raw.top(Instant::now()))
    }
}
