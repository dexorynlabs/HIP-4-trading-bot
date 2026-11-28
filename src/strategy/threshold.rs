//! Reference strategy: buy below ENTRY_PRICE; exit at take-profit,
//! stop-loss, or N seconds before settlement.

use crate::types::{Intent, PriceSpec, Report, Side, SizeSpec};
use crate::venue::meta::Instrument;

use super::{Ctx, Strategy};

#[derive(Debug, Clone)]
pub struct ThresholdParams {
    /// Buy when best ask <= this.
    pub entry_price: f64,
    /// Sell all when best bid >= this (0 = off).
    pub take_profit_price: f64,
    /// Sell all when best bid <= this (0 = off).
    pub stop_loss_price: f64,
    pub order_usd: f64,
    pub slippage: f64,
    /// Holdings below this count as flat (dust).
    pub min_position_shares: f64,
    /// Flatten this long before expiry (0 = hold to settlement).
    pub exit_before_expiry_ms: u64,
    /// Do not open a position with less time than this left.
    pub min_entry_ttl_ms: u64,
    /// Max entries per market instance (0 = unlimited).
    pub max_entries: u32,
}

pub struct Threshold {
    p: ThresholdParams,
    entries: u32,
}

impl Threshold {
    pub fn new(p: ThresholdParams) -> Self {
        Self { p, entries: 0 }
    }

    fn sell_all(&self, reason: &'static str) -> Intent {
        Intent { side: Side::Sell, size: SizeSpec::All, price: PriceSpec::Market { slippage: self.p.slippage }, reason }
    }
}

impl Strategy for Threshold {
    fn name(&self) -> &'static str {
        "threshold"
    }

    fn on_book(&mut self, ctx: &Ctx) -> Option<Intent> {
        let p = &self.p;
        let ttl = ctx.time_to_expiry_ms();

        if ctx.position >= p.min_position_shares {
            if p.exit_before_expiry_ms > 0 && ttl.is_some_and(|t| t <= p.exit_before_expiry_ms as i64) {
                return Some(self.sell_all("pre_expiry_exit"));
            }
            let bid = ctx.book.bid?.px;
            if p.take_profit_price > 0.0 && bid >= p.take_profit_price {
                return Some(self.sell_all("take_profit"));
            }
            if p.stop_loss_price > 0.0 && bid <= p.stop_loss_price {
                return Some(self.sell_all("stop_loss"));
            }
            return None;
        }

        if p.max_entries > 0 && self.entries >= p.max_entries {
            return None;
        }
        if ttl.is_some_and(|t| t < p.min_entry_ttl_ms as i64) {
            return None;
        }
        let ask = ctx.book.ask?.px;
        (ask <= p.entry_price).then_some(Intent {
            side: Side::Buy,
            size: SizeSpec::Notional(p.order_usd),
            price: PriceSpec::Market { slippage: p.slippage },
            reason: "entry",
        })
    }

    fn on_report(&mut self, r: &Report) {
        if r.side == Side::Buy && r.filled_shares() > 0.0 {
            self.entries += 1;
        }
    }

    fn on_new_market(&mut self, _instrument: &Instrument) {
        self.entries = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Book, Level, OutcomeSide};
    use std::time::Instant;

    fn params() -> ThresholdParams {
        ThresholdParams {
            entry_price: 0.40,
            take_profit_price: 0.60,
            stop_loss_price: 0.25,
            order_usd: 12.0,
            slippage: 0.02,
            min_position_shares: 1.0,
            exit_before_expiry_ms: 60_000,
            min_entry_ttl_ms: 300_000,
            max_entries: 1,
        }
    }

    fn book(bid: f64, ask: f64) -> Book {
        Book { bid: Some(Level { px: bid, sz: 100.0 }), ask: Some(Level { px: ask, sz: 100.0 }), exch_time_ms: 0, recv_at: Instant::now() }
    }

    fn decide(s: &mut Threshold, b: &Book, position: f64, ttl_ms: i64) -> Option<&'static str> {
        let mut inst = Instrument::new(1, OutcomeSide::Yes);
        inst.expiry_ms = Some((1_000_000_000 + ttl_ms) as u64);
        s.on_book(&Ctx { book: b, position, instrument: &inst, now_ms: 1_000_000_000 }).map(|i| i.reason)
    }

    #[test]
    fn decisions() {
        let mut s = Threshold::new(params());
        assert_eq!(decide(&mut s, &book(0.37, 0.39), 0.0, 3_600_000), Some("entry"));
        assert_eq!(decide(&mut s, &book(0.40, 0.41), 0.0, 3_600_000), None); // ask too high
        assert_eq!(decide(&mut s, &book(0.37, 0.39), 0.0, 100_000), None); // too close to expiry
        assert_eq!(decide(&mut s, &book(0.61, 0.62), 30.0, 3_600_000), Some("take_profit"));
        assert_eq!(decide(&mut s, &book(0.24, 0.26), 30.0, 3_600_000), Some("stop_loss"));
        assert_eq!(decide(&mut s, &book(0.45, 0.46), 30.0, 3_600_000), None);
        assert_eq!(decide(&mut s, &book(0.45, 0.46), 30.0, 30_000), Some("pre_expiry_exit"));
        assert_eq!(decide(&mut s, &book(0.45, 0.46), 0.5, 3_600_000), None); // dust = flat, ask > entry
    }
}
