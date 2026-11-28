//! `/exchange` client: nonce management, signing, transport, response parsing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;
use tracing::warn;

use super::ws::WsPoster;
use crate::signing::{Signature, Signer};
use crate::types::OrderStatus;
use crate::util::now_ms;

/// Strictly increasing millisecond nonces (unique per signer, as required).
#[derive(Default)]
pub struct NonceGen(AtomicU64);

impl NonceGen {
    pub fn next(&self) -> u64 {
        let now = now_ms();
        let mut prev = self.0.load(Ordering::Relaxed);
        loop {
            let n = now.max(prev + 1);
            match self.0.compare_exchange_weak(prev, n, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return n,
                Err(p) => prev = p,
            }
        }
    }
}

#[derive(Serialize)]
struct ExchangeRequest<'a, A: Serialize> {
    action: &'a A,
    nonce: u64,
    signature: &'a Signature,
    #[serde(rename = "vaultAddress")]
    vault_address: Option<&'a str>,
    #[serde(rename = "expiresAfter", skip_serializing_if = "Option::is_none")]
    expires_after: Option<u64>,
}

/// A fully signed, ready-to-send request body.
pub struct SignedRequest {
    pub body: String,
    pub nonce: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Persistent websocket post (lowest latency), HTTP fallback.
    Ws,
    /// Plain HTTPS POST on a keep-alive pool.
    Http,
}

pub struct ExchangeClient {
    http: reqwest::Client,
    url: String,
    signer: Signer,
    vault: Option<([u8; 20], String)>,
    /// If > 0, actions carry `expiresAfter = now + this`; the exchange drops
    /// them if they arrive later (protects against acting on old decisions).
    expires_after_ms: u64,
    nonces: NonceGen,
    ws: Option<WsPoster>,
    ws_timeout: Duration,
}

impl ExchangeClient {
    pub fn new(
        http: reqwest::Client,
        api_url: &str,
        signer: Signer,
        vault: Option<([u8; 20], String)>,
        expires_after_ms: u64,
        ws: Option<WsPoster>,
        ws_timeout: Duration,
    ) -> Self {
        Self {
            http,
            url: format!("{}/exchange", api_url.trim_end_matches('/')),
            signer,
            vault,
            expires_after_ms,
            nonces: NonceGen::default(),
            ws,
            ws_timeout,
        }
    }

    pub fn signer_address(&self) -> &str {
        self.signer.address()
    }

    /// msgpack + keccak + ECDSA + JSON body. Pure CPU; no I/O.
    pub fn sign<A: Serialize>(&self, action: &A) -> Result<SignedRequest> {
        let nonce = self.nonces.next();
        let expires_after = (self.expires_after_ms > 0).then(|| nonce + self.expires_after_ms);
        let signature = self.signer.sign_l1_action(action, nonce, self.vault.as_ref().map(|v| &v.0), expires_after)?;
        let body = serde_json::to_string(&ExchangeRequest {
            action,
            nonce,
            signature: &signature,
            vault_address: self.vault.as_ref().map(|v| v.1.as_str()),
            expires_after,
        })?;
        Ok(SignedRequest { body, nonce })
    }

    /// Send over ws if available; on any ws failure resend the identical
    /// body over HTTP (idempotent: a duplicate nonce is rejected server-side).
    pub async fn send(&self, req: &SignedRequest) -> Result<Value> {
        if let Some(ws) = &self.ws {
            match ws.post_action(&req.body, self.ws_timeout).await {
                Ok(v) => return Ok(v),
                Err(e) => warn!(error = %e, nonce = req.nonce, "ws post failed; falling back to HTTP"),
            }
        }
        self.send_http(&req.body).await
    }

    pub async fn send_http(&self, body: &str) -> Result<Value> {
        let resp = self
            .http
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_owned())
            .send()
            .await
            .context("exchange request failed")?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("exchange body")?;
        if !status.is_success() {
            bail!("exchange HTTP {}: {}", status, String::from_utf8_lossy(&bytes));
        }
        serde_json::from_slice(&bytes).with_context(|| format!("decode exchange response: {}", String::from_utf8_lossy(&bytes)))
    }
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

fn ok_data(resp: &Value) -> Result<&Value> {
    if resp.get("status").and_then(Value::as_str) != Some("ok") {
        bail!("exchange rejected action: {}", resp.get("response").unwrap_or(resp));
    }
    Ok(&resp["response"]["data"])
}

/// One status per order sent.
pub fn parse_order_statuses(resp: &Value) -> Result<Vec<OrderStatus>> {
    let statuses = ok_data(resp)?["statuses"].as_array().context("missing statuses")?;
    Ok(statuses.iter().map(parse_order_status).collect())
}

fn parse_order_status(s: &Value) -> OrderStatus {
    let num = |v: &Value| -> f64 {
        match v {
            Value::String(s) => s.parse().unwrap_or(0.0),
            Value::Number(n) => n.as_f64().unwrap_or(0.0),
            _ => 0.0,
        }
    };
    if let Some(f) = s.get("filled") {
        return OrderStatus::Filled {
            shares: num(&f["totalSz"]),
            avg_px: num(&f["avgPx"]),
            oid: f["oid"].as_u64().unwrap_or(0),
        };
    }
    if let Some(r) = s.get("resting") {
        return OrderStatus::Resting { oid: r["oid"].as_u64().unwrap_or(0) };
    }
    if let Some(e) = s.get("error").and_then(Value::as_str) {
        return if e.contains("could not immediately match") {
            OrderStatus::NoFill(e.to_string())
        } else {
            OrderStatus::Rejected(e.to_string())
        };
    }
    OrderStatus::Rejected(format!("unrecognised status: {s}"))
}

/// Cancel results: Ok(n_success) plus per-order errors.
pub fn parse_cancel_statuses(resp: &Value) -> Result<(usize, Vec<String>)> {
    let statuses = ok_data(resp)?["statuses"].as_array().context("missing statuses")?;
    let mut ok = 0;
    let mut errors = vec![];
    for s in statuses {
        match s.get("error").and_then(Value::as_str) {
            Some(e) => errors.push(e.to_string()),
            None => ok += 1,
        }
    }
    Ok((ok, errors))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_statuses() {
        let r = json!({"status":"ok","response":{"type":"order","data":{"statuses":[
            {"resting":{"oid":77738308}},
            {"filled":{"totalSz":"20","avgPx":"0.51","oid":77738309}},
            {"error":"Order could not immediately match against any resting orders. asset=100000010"},
            {"error":"Order must have minimum value of $10."}
        ]}}});
        let s = parse_order_statuses(&r).unwrap();
        assert_eq!(s[0], OrderStatus::Resting { oid: 77738308 });
        assert_eq!(s[1], OrderStatus::Filled { shares: 20.0, avg_px: 0.51, oid: 77738309 });
        assert!(matches!(s[2], OrderStatus::NoFill(_)));
        assert!(matches!(s[3], OrderStatus::Rejected(_)));
        assert!(parse_order_statuses(&json!({"status":"err","response":"bad sig"})).is_err());
    }

    #[test]
    fn nonces_strictly_increase() {
        let g = NonceGen::default();
        let a = g.next();
        let b = g.next();
        let c = g.next();
        assert!(a < b && b < c);
    }
}
