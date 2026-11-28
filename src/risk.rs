//! Pre-trade risk checks on the *final* order (rounded price and size),
//! applied right before signing, plus a consecutive-failure circuit breaker.

use anyhow::{bail, Result};

use crate::types::{OrderStatus, Side};
use crate::util::now_ms;

#[derive(Debug, Clone)]
pub struct RiskLimits {
    /// Max notional per buy order (USD).
    pub max_order_usd: f64,
    /// Max position value after a buy, at the buy price (USD).
    pub max_position_usd: f64,
    /// Exchange minimum order value (Hyperliquid: $10). Checked on buys.
    pub min_order_usd: f64,
    /// Never pay more than this per share.
    pub max_buy_price: f64,
    /// Never sell below this per share.
    pub min_sell_price: f64,
    pub max_trades_per_day: u32,
    /// Halt after this many consecutive exchange errors/rejections.
    pub max_consecutive_failures: u32,
}

#[derive(Debug)]
pub struct RiskManager {
    limits: RiskLimits,
    day: u64,
    trades_today: u32,
    consecutive_failures: u32,
}

impl RiskManager {
    pub fn new(limits: RiskLimits) -> Self {
        Self { limits, day: utc_day(), trades_today: 0, consecutive_failures: 0 }
    }

    pub fn limits(&self) -> &RiskLimits {
        &self.limits
    }

    pub fn halted(&self) -> bool {
        self.consecutive_failures >= self.limits.max_consecutive_failures
    }

    /// `position`: current holding in shares, or `None` if unknown (dry run
    /// without an account): then the holdings check is skipped.
    ///
    /// Sells are deliberately NOT limited by `max_order_usd`, `min_order_usd`
    /// or `max_trades_per_day`: an exit (stop-loss, take-profit) must never be
    /// blocked by entry rules.
    pub fn check(&mut self, side: Side, px: f64, shares: f64, position: Option<f64>) -> Result<()> {
        self.roll_day();
        let l = &self.limits;
        if self.halted() {
            bail!("risk: halted after {} consecutive failures", self.consecutive_failures);
        }
        if !(px.is_finite() && px > 0.0 && px < 1.0) {
            bail!("risk: price {px} outside (0, 1)");
        }
        if !(shares.is_finite() && shares > 0.0) {
            bail!("risk: invalid size {shares}");
        }
        let notional = px * shares;
        match side {
            Side::Buy => {
                if self.trades_today >= l.max_trades_per_day {
                    bail!("risk: MAX_TRADES_PER_DAY ({}) reached; new entries blocked, exits still allowed", l.max_trades_per_day);
                }
                if px > l.max_buy_price {
                    bail!("risk: buy price {px:.5} > MAX_BUY_PRICE {}", l.max_buy_price);
                }
                if notional < l.min_order_usd {
                    bail!("risk: notional ${notional:.2} < MIN_ORDER_USD ${} (exchange minimum)", l.min_order_usd);
                }
                if notional > l.max_order_usd {
                    bail!("risk: notional ${notional:.2} > MAX_ORDER_USD ${}", l.max_order_usd);
                }
                let after = (position.unwrap_or(0.0) + shares) * px;
                if after > l.max_position_usd {
                    bail!("risk: position ${after:.2} would exceed MAX_POSITION_USD ${}", l.max_position_usd);
                }
            }
            Side::Sell => {
                if px < l.min_sell_price {
                    bail!("risk: sell price {px:.5} < MIN_SELL_PRICE {}", l.min_sell_price);
                }
                if let Some(pos) = position {
                    if shares > pos + 1e-9 {
                        bail!("risk: sell {shares} > holding {pos} (outcome tokens must be held to sell)");
                    }
                }
            }
        }
        Ok(())
    }

    /// Account for an exchange answer.
    pub fn record(&mut self, status: &OrderStatus) {
        self.roll_day();
        match status {
            // An IOC that simply found no liquidity is not a system failure (and not a trade).
            OrderStatus::NoFill(_) => {}
            OrderStatus::Simulated { shares, .. } if *shares <= 0.0 => {}
            OrderStatus::Filled { .. } | OrderStatus::Resting { .. } | OrderStatus::Simulated { .. } => {
                self.trades_today += 1;
                self.consecutive_failures = 0;
            }
            OrderStatus::Rejected(_) | OrderStatus::Unknown(_) => self.consecutive_failures += 1,
        }
    }

    fn roll_day(&mut self) {
        let d = utc_day();
        if d != self.day {
            self.day = d;
            self.trades_today = 0;
        }
    }
}

fn utc_day() -> u64 {
    now_ms() / 86_400_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> RiskLimits {
        RiskLimits {
            max_order_usd: 50.0,
            max_position_usd: 60.0,
            min_order_usd: 10.0,
            max_buy_price: 0.9,
            min_sell_price: 0.05,
            max_trades_per_day: 2,
            max_consecutive_failures: 2,
        }
    }

    #[test]
    fn enforces_limits() {
        let mut r = RiskManager::new(limits());
        assert!(r.check(Side::Buy, 0.5, 40.0, Some(0.0)).is_ok());
        assert!(r.check(Side::Buy, 0.95, 40.0, Some(0.0)).is_err()); // price cap
        assert!(r.check(Side::Buy, 0.5, 10.0, Some(0.0)).is_err()); // below $10 min
        assert!(r.check(Side::Buy, 0.5, 120.0, Some(0.0)).is_err()); // > max order
        assert!(r.check(Side::Buy, 0.5, 40.0, Some(90.0)).is_err()); // position cap
        assert!(r.check(Side::Sell, 0.01, 5.0, Some(10.0)).is_err()); // min sell
        assert!(r.check(Side::Sell, 0.5, 11.0, Some(10.0)).is_err()); // naked sell
        assert!(r.check(Side::Sell, 0.5, 11.0, None).is_ok()); // unknown holding (dry run)
        assert!(r.check(Side::Sell, 0.5, 4.0, Some(10.0)).is_ok()); // small exits allowed
        assert!(r.check(Side::Buy, 1.0, 40.0, None).is_err()); // out of range
        r.record(&OrderStatus::Simulated { shares: 0.0, px: 0.5 }); // dry-run no-fill: not a trade
        r.record(&OrderStatus::Resting { oid: 1 });
        r.record(&OrderStatus::Filled { shares: 1.0, avg_px: 0.5, oid: 2 });
        assert!(r.check(Side::Buy, 0.5, 40.0, Some(0.0)).is_err()); // daily cap blocks entries
        assert!(r.check(Side::Sell, 0.5, 1.0, Some(10.0)).is_ok()); // ...but never exits (stop-loss)
    }

    #[test]
    fn circuit_breaker() {
        let mut r = RiskManager::new(limits());
        r.record(&OrderStatus::NoFill("x".into()));
        assert!(!r.halted());
        r.record(&OrderStatus::Rejected("x".into()));
        r.record(&OrderStatus::Unknown("timeout".into()));
        assert!(r.halted());
        r.record(&OrderStatus::Resting { oid: 1 });
        assert!(!r.halted());
    }
}
