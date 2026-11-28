//! Core domain types shared by every layer.

use std::fmt;
use std::str::FromStr;
use std::time::Instant;

use anyhow::{bail, Error};

// ---------------------------------------------------------------------------
// Sides
// ---------------------------------------------------------------------------

/// Order direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn is_buy(self) -> bool {
        matches!(self, Side::Buy)
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_buy() { "BUY" } else { "SELL" })
    }
}

/// Which side token of a HIP-4 outcome. Side 0 = YES, side 1 = NO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeSide {
    Yes,
    No,
}

impl OutcomeSide {
    pub fn index(self) -> u32 {
        match self {
            OutcomeSide::Yes => 0,
            OutcomeSide::No => 1,
        }
    }
}

impl FromStr for OutcomeSide {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "yes" | "y" | "0" => Ok(Self::Yes),
            "no" | "n" | "1" => Ok(Self::No),
            other => bail!("invalid outcome side '{other}' (expected yes|no)"),
        }
    }
}

impl fmt::Display for OutcomeSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            OutcomeSide::Yes => "YES",
            OutcomeSide::No => "NO",
        })
    }
}

/// Time in force, exactly as Hyperliquid spells it on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tif {
    /// Good til cancelled.
    Gtc,
    /// Immediate or cancel (used for "market" orders).
    Ioc,
    /// Add liquidity only (post-only).
    Alo,
}

impl Tif {
    pub fn as_wire(self) -> &'static str {
        match self {
            Tif::Gtc => "Gtc",
            Tif::Ioc => "Ioc",
            Tif::Alo => "Alo",
        }
    }
}

impl FromStr for Tif {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "gtc" => Ok(Self::Gtc),
            "ioc" => Ok(Self::Ioc),
            "alo" | "post" | "postonly" => Ok(Self::Alo),
            other => bail!("invalid time in force '{other}' (expected Gtc|Ioc|Alo)"),
        }
    }
}

// ---------------------------------------------------------------------------
// Order intent (what a strategy or one-shot mode asks for)
// ---------------------------------------------------------------------------

/// How the limit price is chosen.
#[derive(Debug, Clone, Copy)]
pub enum PriceSpec {
    /// Cross the book: IOC at best opposite price +/- `slippage` (absolute
    /// price units, e.g. 0.02 = 2 cents), clamped by the risk price guards.
    Market { slippage: f64 },
    /// Explicit limit price.
    Limit { price: f64, tif: Tif },
}

/// How the size is chosen.
#[derive(Debug, Clone, Copy)]
pub enum SizeSpec {
    /// Exact number of shares.
    Shares(f64),
    /// Spend up to this much quote (USD) at the limit price.
    Notional(f64),
    /// The entire current position (sells).
    All,
}

#[derive(Debug, Clone, Copy)]
pub struct Intent {
    pub side: Side,
    pub size: SizeSpec,
    pub price: PriceSpec,
    /// Free-form tag for logs ("entry", "take_profit", ...).
    pub reason: &'static str,
}

// ---------------------------------------------------------------------------
// Market data
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Level {
    pub px: f64,
    pub sz: f64,
}

/// Top of book for one outcome side coin.
#[derive(Debug, Clone, Copy)]
pub struct Book {
    pub bid: Option<Level>,
    pub ask: Option<Level>,
    /// Exchange timestamp (ms) of this snapshot.
    pub exch_time_ms: u64,
    /// Local receive time, used for staleness and latency accounting.
    pub recv_at: Instant,
}

#[allow(dead_code)] // helpers for strategy authors
impl Book {
    pub fn mid(&self) -> Option<f64> {
        Some((self.bid?.px + self.ask?.px) / 2.0)
    }
    pub fn spread(&self) -> Option<f64> {
        Some(self.ask?.px - self.bid?.px)
    }
}

impl fmt::Display for Book {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lvl = |l: Option<Level>| match l {
            Some(l) => format!("{:.5} x {}", l.px, l.sz),
            None => "-".to_string(),
        };
        write!(f, "bid {} | ask {}", lvl(self.bid), lvl(self.ask))
    }
}

// ---------------------------------------------------------------------------
// Execution results
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum OrderStatus {
    /// Fully or partially filled immediately.
    Filled { shares: f64, avg_px: f64, oid: u64 },
    /// Resting on the book.
    Resting { oid: u64 },
    /// IOC that found nothing to match (not an error for risk purposes).
    NoFill(String),
    /// Rejected by the exchange.
    Rejected(String),
    /// Sent, but no usable answer arrived (timeout / connection lost). It may
    /// or may not have executed: the engine re-reads the position before
    /// trading again.
    Unknown(String),
    /// DRY_RUN: signed but not sent. `shares` is what would have filled
    /// against the current top of book (0 if it would rest).
    Simulated { shares: f64, px: f64 },
}

/// Per-order latency breakdown, in microseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timings {
    /// Age of the book snapshot the decision was made on, at send time.
    pub book_age_us: u64,
    /// Price/size resolution + risk + msgpack + keccak + ECDSA.
    pub build_sign_us: u64,
    /// Network round trip to the exchange acknowledgement.
    pub send_us: u64,
    pub total_us: u64,
}

impl fmt::Display for Timings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |us: u64| us as f64 / 1000.0;
        write!(
            f,
            "book_age={:.2}ms build+sign={:.3}ms send={:.2}ms total={:.2}ms",
            ms(self.book_age_us),
            ms(self.build_sign_us),
            ms(self.send_us),
            ms(self.total_us)
        )
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub side: Side,
    pub reason: &'static str,
    pub limit_px: f64,
    pub shares: f64,
    pub tif: Tif,
    pub cloid: String,
    pub status: OrderStatus,
    pub timings: Timings,
}

impl Report {
    /// Shares that changed hands (signed by direction is up to the caller).
    pub fn filled_shares(&self) -> f64 {
        match self.status {
            OrderStatus::Filled { shares, .. } | OrderStatus::Simulated { shares, .. } => shares,
            _ => 0.0,
        }
    }
}
