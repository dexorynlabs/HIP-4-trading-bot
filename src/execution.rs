//! Intent -> price/size resolution -> risk -> sign -> send -> parse.
//!
//! Everything before `send` is pure CPU (typically well under 1 ms incl.
//! ECDSA). The only network hop on the hot path is the order itself.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::risk::RiskManager;
use crate::types::{Book, Intent, OrderStatus, PriceSpec, Report, Side, SizeSpec, Tif, Timings};
use crate::venue::exchange::{parse_cancel_statuses, parse_order_statuses, ExchangeClient};
use crate::venue::meta::{Instrument, OUTCOME_ASSET_BASE};
use crate::venue::wire::{
    float_to_wire, round_price, round_size_down, BuilderWire, CancelAction, CancelWire, LimitWire, OrderAction, OrderTypeWire, OrderWire,
    Rounding,
};

/// Valid outcome price range (prices are probabilities).
const PX_MIN: f64 = 0.00001;
const PX_MAX: f64 = 0.99999;

#[derive(Debug, Clone)]
pub struct ExecConfig {
    pub sz_decimals: u32,
    /// 0 = Hyperliquid 5-significant-figure rule.
    pub price_tick: f64,
    pub builder: Option<BuilderWire>,
    pub dry_run: bool,
}

/// Client order ids: `0x` + 16-byte hex, unique per process run.
struct CloidGen {
    prefix: u64,
    ctr: AtomicU64,
}

impl CloidGen {
    fn new() -> Self {
        let prefix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        Self { prefix, ctr: AtomicU64::new(0) }
    }
    fn next(&self) -> String {
        format!("0x{:016x}{:016x}", self.prefix, self.ctr.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

pub struct Executor {
    exch: ExchangeClient,
    risk: RiskManager,
    inst: Instrument,
    cfg: ExecConfig,
    cloids: CloidGen,
}

impl Executor {
    pub fn new(exch: ExchangeClient, risk: RiskManager, inst: Instrument, cfg: ExecConfig) -> Self {
        Self { exch, risk, inst, cfg, cloids: CloidGen::new() }
    }

    pub fn instrument(&self) -> &Instrument {
        &self.inst
    }

    /// Switch market (recurring roll). Risk counters carry over.
    pub fn set_instrument(&mut self, inst: Instrument) {
        self.inst = inst;
    }

    pub fn risk(&self) -> &RiskManager {
        &self.risk
    }

    /// `Err` means nothing was sent (price guard, risk limit, size rounds to 0).
    /// Once the order has left, the outcome is always `Ok(report)`; check
    /// `report.status` (`Unknown` = no answer, it may have executed).
    pub async fn execute(&mut self, intent: &Intent, book: Option<&Book>, position: Option<f64>) -> Result<Report> {
        let t0 = Instant::now();
        let (limit_px, tif) = self.resolve_price(intent, book)?;
        let shares = self.resolve_size(intent, limit_px, position)?;
        self.risk.check(intent.side, limit_px, shares, position)?;

        let cloid = self.cloids.next();
        let action = OrderAction::new(
            vec![OrderWire {
                a: self.inst.asset,
                b: intent.side.is_buy(),
                p: float_to_wire(limit_px),
                s: float_to_wire(shares),
                r: false,
                t: OrderTypeWire { limit: LimitWire { tif: tif.as_wire() } },
                c: Some(cloid.clone()),
            }],
            self.cfg.builder.clone(),
        );
        let req = self.exch.sign(&action)?;
        let build_sign_us = t0.elapsed().as_micros() as u64;
        let book_age_us = book.map(|b| b.recv_at.elapsed().as_micros() as u64).unwrap_or(0);

        let mut report = Report {
            side: intent.side,
            reason: intent.reason,
            limit_px,
            shares,
            tif,
            cloid,
            status: OrderStatus::Simulated { shares: 0.0, px: limit_px },
            timings: Timings { book_age_us, build_sign_us, ..Default::default() },
        };

        if self.cfg.dry_run {
            report.status = simulate(intent.side, limit_px, shares, tif, book);
            tracing::debug!(body = %req.body, "DRY_RUN: signed request (not sent)");
        } else {
            let t_send = Instant::now();
            let sent = self.exch.send(&req).await;
            report.timings.send_us = t_send.elapsed().as_micros() as u64;
            report.status = match sent {
                // The order may have reached the exchange: report it, don't hide it behind Err.
                Err(e) => OrderStatus::Unknown(format!("{e:#}")),
                Ok(resp) => match parse_order_statuses(&resp).and_then(|s| s.into_iter().next().context("empty statuses")) {
                    Ok(s) => s,
                    Err(e) => OrderStatus::Rejected(format!("{e:#}")),
                },
            };
        }
        self.risk.record(&report.status);
        report.timings.total_us = t0.elapsed().as_micros() as u64;
        Ok(report)
    }

    fn resolve_price(&self, intent: &Intent, book: Option<&Book>) -> Result<(f64, Tif)> {
        let l = self.risk.limits();
        let (szd, tick) = (self.cfg.sz_decimals, self.cfg.price_tick);
        match intent.price {
            PriceSpec::Market { slippage } => {
                let book = book.context("market order needs a book snapshot")?;
                match intent.side {
                    Side::Buy => {
                        let ask = book.ask.context("no asks on the book")?.px;
                        let px = round_price((ask + slippage).min(l.max_buy_price).min(PX_MAX), szd, tick, Rounding::Down);
                        if px < ask {
                            bail!("best ask {ask} is above MAX_BUY_PRICE {}", l.max_buy_price);
                        }
                        Ok((px, Tif::Ioc))
                    }
                    Side::Sell => {
                        let bid = book.bid.context("no bids on the book")?.px;
                        let px = round_price((bid - slippage).max(l.min_sell_price).max(PX_MIN), szd, tick, Rounding::Up);
                        if px > bid {
                            bail!("best bid {bid} is below MIN_SELL_PRICE {}", l.min_sell_price);
                        }
                        Ok((px, Tif::Ioc))
                    }
                }
            }
            PriceSpec::Limit { price, tif } => {
                let dir = if intent.side.is_buy() { Rounding::Down } else { Rounding::Up };
                Ok((round_price(price, szd, tick, dir), tif))
            }
        }
    }

    fn resolve_size(&self, intent: &Intent, limit_px: f64, position: Option<f64>) -> Result<f64> {
        let szd = self.cfg.sz_decimals;
        let raw = match intent.size {
            SizeSpec::Shares(n) => n,
            SizeSpec::Notional(usd) => usd / limit_px,
            SizeSpec::All => position.context("SELL all needs a known position (set HL_ACCOUNT_ADDRESS or HL_PRIVATE_KEY)")?,
        };
        let mut sz = round_size_down(raw, szd);
        if intent.side == Side::Sell {
            if let Some(pos) = position {
                sz = sz.min(round_size_down(pos, szd));
            }
        }
        if sz <= 0.0 {
            bail!("order size rounds to 0 (requested {raw:.6}, SZ_DECIMALS={szd})");
        }
        Ok(sz)
    }

    /// Cancel by order id. Coins are mapped to outcome asset ids.
    pub async fn cancel(&self, orders: &[(String, u64)]) -> Result<(usize, Vec<String>)> {
        let cancels = orders
            .iter()
            .map(|(coin, oid)| {
                let enc: u32 = coin.strip_prefix('#').and_then(|e| e.parse().ok()).with_context(|| format!("not an outcome coin: {coin}"))?;
                Ok(CancelWire { a: OUTCOME_ASSET_BASE + enc, o: *oid })
            })
            .collect::<Result<Vec<_>>>()?;
        if cancels.is_empty() {
            return Ok((0, vec![]));
        }
        let req = self.exch.sign(&CancelAction::new(cancels))?;
        if self.cfg.dry_run {
            tracing::info!(n = orders.len(), "DRY_RUN: cancel signed, not sent");
            return Ok((orders.len(), vec![]));
        }
        parse_cancel_statuses(&self.exch.send(&req).await?)
    }
}

/// Dry-run fill model: crosses the *top* level only (conservative).
fn simulate(side: Side, limit_px: f64, shares: f64, tif: Tif, book: Option<&Book>) -> OrderStatus {
    let top = book.and_then(|b| if side.is_buy() { b.ask } else { b.bid });
    match top {
        Some(l) if tif != Tif::Alo && (if side.is_buy() { l.px <= limit_px } else { l.px >= limit_px }) => {
            OrderStatus::Simulated { shares: shares.min(l.sz), px: l.px }
        }
        _ => OrderStatus::Simulated { shares: 0.0, px: limit_px },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Level;

    #[test]
    fn simulate_crossing() {
        let book = Book { bid: Some(Level { px: 0.40, sz: 50.0 }), ask: Some(Level { px: 0.42, sz: 15.0 }), exch_time_ms: 0, recv_at: Instant::now() };
        assert_eq!(simulate(Side::Buy, 0.44, 30.0, Tif::Ioc, Some(&book)), OrderStatus::Simulated { shares: 15.0, px: 0.42 });
        assert_eq!(simulate(Side::Buy, 0.41, 30.0, Tif::Gtc, Some(&book)), OrderStatus::Simulated { shares: 0.0, px: 0.41 });
        assert_eq!(simulate(Side::Sell, 0.38, 20.0, Tif::Ioc, Some(&book)), OrderStatus::Simulated { shares: 20.0, px: 0.40 });
        assert_eq!(simulate(Side::Buy, 0.44, 30.0, Tif::Alo, Some(&book)), OrderStatus::Simulated { shares: 0.0, px: 0.44 });
    }
}
