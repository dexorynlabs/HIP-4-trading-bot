//! HIP-4 market metadata (`outcomeMeta`), instrument encoding, and market selection.
//!
//! Encoding (official Hyperliquid asset-id docs):
//! ```text
//! encoding = 10 * outcome + side        side 0 = YES, 1 = NO
//! coin     = "#<encoding>"             l2Book / bbo / trades / orders
//! token    = "+<encoding>"             spot balances
//! asset    = 100_000_000 + encoding    order `a` field
//! ```
//! Recurring markets (e.g. BTC daily) get a NEW outcome id every instance,
//! so the bot resolves the instrument at runtime from filters instead of a
//! hard-coded id.

use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::types::OutcomeSide;
use crate::util::{fmt_duration_ms, fmt_utc, parse_hl_time};

pub const OUTCOME_ASSET_BASE: u32 = 100_000_000;

// ---------------------------------------------------------------------------
// outcomeMeta response
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OutcomeMeta {
    #[serde(default)]
    pub outcomes: Vec<OutcomeSpec>,
    #[serde(default)]
    pub questions: Vec<QuestionSpec>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SideSpec {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeSpec {
    pub outcome: u32,
    #[serde(default)]
    pub name: String,
    /// Pipe-separated `key:value` pairs, e.g.
    /// `class:priceBinary|underlying:BTC|expiry:20261113-0600|targetPrice:73567|period:1d`
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub side_specs: Vec<SideSpec>,
    #[serde(default)]
    pub quote_token: Option<Value>,
    #[serde(default)]
    pub venue: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct QuestionSpec {
    pub question: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub fallback_outcome: Option<u32>,
    #[serde(default)]
    pub named_outcomes: Vec<u32>,
    #[serde(default)]
    pub settled_named_outcomes: Vec<u32>,
}

impl OutcomeSpec {
    /// Value of `key` in the description (first `:` splits key from value).
    pub fn field(&self, key: &str) -> Option<&str> {
        self.description.split('|').find_map(|kv| {
            let (k, v) = kv.split_once(':')?;
            k.trim().eq_ignore_ascii_case(key).then(|| v.trim())
        })
    }

    /// Market type: `class:priceBinary` on native recurring markets, or the
    /// template name on builder markets (`template:binaryPrice` -> `binaryPrice`).
    pub fn class(&self) -> Option<&str> {
        self.field("class").or_else(|| self.name.strip_prefix("template:"))
    }

    /// `underlying:BTC`, the asset of `perp:BTC` / `perp:xyz:SNDK`, or `shortName:BTC`.
    pub fn underlying(&self) -> Option<&str> {
        self.field("underlying")
            .or_else(|| self.field("perp").map(|p| p.rsplit(':').next().unwrap_or(p)))
            .or_else(|| self.field("shortName"))
    }

    /// Settlement / resolution time (unix ms).
    pub fn expiry_ms(&self) -> Option<u64> {
        ["expiry", "time", "resolutionDeadline", "listingDeadline"]
            .iter()
            .find_map(|k| self.field(k))
            .and_then(parse_hl_time)
    }

    pub fn quote_token(&self) -> String {
        match &self.quote_token {
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => "USDC".to_string(),
        }
    }

    pub fn side_name(&self, side: OutcomeSide) -> String {
        self.side_specs
            .get(side.index() as usize)
            .map(|s| s.name.trim_start_matches("template:").to_string())
            .unwrap_or_else(|| side.to_string())
    }

    /// One-line human summary for logs and `BOT_MODE=markets`.
    pub fn summary(&self, now_ms: u64) -> String {
        let expiry = match self.expiry_ms() {
            Some(e) => format!("{} (in {})", fmt_utc(e), fmt_duration_ms(e as i64 - now_ms as i64)),
            None => "no expiry".into(),
        };
        let mut parts = vec![];
        if let Some(c) = self.class() {
            parts.push(c.to_string());
        }
        if let Some(u) = self.underlying() {
            parts.push(u.to_string());
        }
        for key in [
            "targetPrice",
            "threshold",
            "target",
            "priceThresholds",
            "period",
            "seconds",
            "participant",
            "participantA",
            "participantB",
            "company",
            "marketCapThresholdB",
        ] {
            if let Some(v) = self.field(key) {
                parts.push(format!("{key}={v}"));
            }
        }
        format!(
            "outcome={:<6} yes=#{:<8} no=#{:<8} {} | {} | {}{}",
            self.outcome,
            10 * self.outcome,
            10 * self.outcome + 1,
            expiry,
            if parts.is_empty() { self.name.clone() } else { parts.join(" ") },
            self.quote_token(),
            self.venue.as_deref().map(|v| format!(" venue={v}")).unwrap_or_default(),
        )
    }
}

// ---------------------------------------------------------------------------
// Instrument: one tradeable side coin
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
#[allow(dead_code)] // every field is available to strategies via Ctx
pub struct Instrument {
    pub outcome: u32,
    pub side: OutcomeSide,
    pub encoding: u32,
    /// Order asset id (`a`).
    pub asset: u32,
    /// Book/trade coin, e.g. `#10`.
    pub coin: String,
    /// Balance token, e.g. `+10`.
    pub token: String,
    pub side_name: String,
    pub quote_token: String,
    pub expiry_ms: Option<u64>,
    pub description: String,
}

impl Instrument {
    pub fn new(outcome: u32, side: OutcomeSide) -> Self {
        let encoding = 10 * outcome + side.index();
        Self {
            outcome,
            side,
            encoding,
            asset: OUTCOME_ASSET_BASE + encoding,
            coin: format!("#{encoding}"),
            token: format!("+{encoding}"),
            side_name: side.to_string(),
            quote_token: "USDC".into(),
            expiry_ms: None,
            description: String::new(),
        }
    }

    pub fn from_spec(spec: &OutcomeSpec, side: OutcomeSide) -> Self {
        Self {
            side_name: spec.side_name(side),
            quote_token: spec.quote_token(),
            expiry_ms: spec.expiry_ms(),
            description: spec.description.clone(),
            ..Self::new(spec.outcome, side)
        }
    }

    /// Milliseconds until settlement (negative once past), if known.
    pub fn time_to_expiry_ms(&self, now_ms: u64) -> Option<i64> {
        self.expiry_ms.map(|e| e as i64 - now_ms as i64)
    }
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

/// How to pick the market. `outcome_id` wins if set; otherwise every
/// non-empty filter must match and the soonest-expiring market is chosen.
#[derive(Debug, Clone, Default)]
pub struct MarketFilter {
    pub outcome_id: Option<u32>,
    pub class: Option<String>,
    pub underlying: Option<String>,
    pub period: Option<String>,
    pub venue: Option<String>,
    pub search: Option<String>,
    /// Skip markets settling sooner than this.
    pub min_time_to_expiry_ms: u64,
}

impl MarketFilter {
    pub fn matches(&self, o: &OutcomeSpec, now_ms: u64) -> bool {
        let eq = |want: &Option<String>, got: Option<&str>| match want {
            None => true,
            Some(w) => got.is_some_and(|g| g.eq_ignore_ascii_case(w)),
        };
        if !eq(&self.class, o.class()) || !eq(&self.underlying, o.underlying()) || !eq(&self.period, o.field("period")) {
            return false;
        }
        if !eq(&self.venue, o.venue.as_deref()) {
            return false;
        }
        if let Some(q) = &self.search {
            let q = q.to_ascii_lowercase();
            if !o.name.to_ascii_lowercase().contains(&q) && !o.description.to_ascii_lowercase().contains(&q) {
                return false;
            }
        }
        match o.expiry_ms() {
            Some(e) => e >= now_ms + self.min_time_to_expiry_ms,
            None => true,
        }
    }

    /// Matching markets, soonest expiry first (no-expiry last).
    pub fn candidates<'a>(&self, meta: &'a OutcomeMeta, now_ms: u64) -> Vec<&'a OutcomeSpec> {
        let mut v: Vec<&OutcomeSpec> = meta.outcomes.iter().filter(|o| self.matches(o, now_ms)).collect();
        v.sort_by_key(|o| (o.expiry_ms().unwrap_or(u64::MAX), std::cmp::Reverse(o.outcome)));
        v
    }

    pub fn select<'a>(&self, meta: &'a OutcomeMeta, now_ms: u64) -> Result<&'a OutcomeSpec> {
        if let Some(id) = self.outcome_id {
            return match meta.outcomes.iter().find(|o| o.outcome == id) {
                Some(o) => Ok(o),
                None => bail!("OUTCOME_ID={id} is not live in outcomeMeta (settled or wrong network?)"),
            };
        }
        match self.candidates(meta, now_ms).first() {
            Some(o) => Ok(o),
            None => bail!("no live outcome matches the market filters {self:?}; run BOT_MODE=markets to inspect"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> OutcomeMeta {
        serde_json::from_str(
            r#"{"outcomes":[
              {"outcome":33246,"name":"Recurring","description":"class:priceBinary|underlying:BTC|expiry:20261113-0600|targetPrice:73567|period:1d","sideSpecs":[{"name":"Yes"},{"name":"No"}],"quoteToken":"USDC"},
              {"outcome":33300,"name":"Recurring","description":"class:priceBinary|underlying:BTC|expiry:20261114-0600|targetPrice:74000|period:1d","sideSpecs":[{"name":"Yes"},{"name":"No"}],"quoteToken":"USDC"},
              {"outcome":32843,"name":"template:binaryPrice","description":"perp:xyz:SNDK|priceDescription:xyz:SNDK-USDC perp mark|seconds:60|threshold:977.77|time:20261112-2100","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"out","deployerFeeScale":"1.0"}
            ],"questions":[{"question":620,"name":"template:sportsContestResult","description":"x","fallbackOutcome":29101,"namedOutcomes":[29102],"settledNamedOutcomes":[]}],
            "deployers":[],"feeScale":"1.0"}"#,
        )
        .unwrap()
    }

    #[test]
    fn encoding() {
        let i = Instrument::new(1, OutcomeSide::Yes);
        assert_eq!((i.coin.as_str(), i.token.as_str(), i.asset), ("#10", "+10", 100_000_010));
        let i = Instrument::new(33246, OutcomeSide::No);
        assert_eq!((i.coin.as_str(), i.asset), ("#332461", 100_332_461));
    }

    #[test]
    fn parses_description() {
        let m = meta();
        assert_eq!(m.outcomes[0].class(), Some("priceBinary"));
        assert_eq!(m.outcomes[0].field("targetPrice"), Some("73567"));
        assert_eq!(m.outcomes[2].underlying(), Some("SNDK"));
        assert_eq!(m.outcomes[2].field("priceDescription"), Some("xyz:SNDK-USDC perp mark"));
        assert!(m.outcomes[2].expiry_ms().is_some());
        assert_eq!(m.outcomes[2].side_name(OutcomeSide::Yes), "Yes");
        assert_eq!(m.outcomes[2].class(), Some("binaryPrice"));
    }

    /// Shapes observed on mainnet (2026-11-24).
    #[test]
    fn live_template_markets() {
        let m: OutcomeMeta = serde_json::from_str(
            r#"{"outcomes":[
              {"outcome":46473,"name":"template:binaryPrice","description":"perp:BTC|priceDescription:BTC-USDC perp mark|seconds:60|threshold:59995|time:20261124-2345","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"out","deployerFeeScale":"1.0"},
              {"outcome":46302,"name":"template:priceTouch","description":"perp:BTC|priceDescription:Hyperliquid BTC perp mark, 1-second samples|seconds:1|target:68000|time:20261201-0000","sideSpecs":[{"name":"template:Yes"},{"name":"template:No"}],"quoteToken":"USDC","venue":"fox"},
              {"outcome":45727,"name":"Recurring Fallback","description":"other","sideSpecs":[{"name":"Yes"},{"name":"No"}],"quoteToken":"USDC"}
            ]}"#,
        )
        .unwrap();
        let now = parse_hl_time("20261124-2300").unwrap();
        let f = MarketFilter {
            venue: Some("out".into()),
            class: Some("binaryPrice".into()),
            underlying: Some("BTC".into()),
            ..Default::default()
        };
        assert_eq!(f.select(&m, now).unwrap().outcome, 46473);
        assert_eq!(m.outcomes[1].underlying(), Some("BTC"));
        assert_eq!(m.outcomes[2].class(), None);
        assert_eq!(m.outcomes[2].field("other"), None); // no ':' -> not a field
    }

    #[test]
    fn selects_soonest_live() {
        let m = meta();
        let now = parse_hl_time("20261113-0000").unwrap();
        let f = MarketFilter { class: Some("pricebinary".into()), underlying: Some("btc".into()), ..Default::default() };
        assert_eq!(f.select(&m, now).unwrap().outcome, 33246);
        // Too close to expiry -> roll to the next instance.
        let f = MarketFilter { min_time_to_expiry_ms: 7 * 3_600_000, ..f };
        assert_eq!(f.select(&m, now).unwrap().outcome, 33300);
        let f = MarketFilter { outcome_id: Some(1), ..Default::default() };
        assert!(f.select(&m, now).is_err());
    }
}
