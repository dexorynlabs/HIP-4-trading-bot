//! Strategy interface.
//!
//! The engine calls [`Strategy::on_book`] every time the top of book moves
//! (and on a 500 ms clock tick, for time-based logic). A strategy only
//! returns an [`Intent`]: *what* to do. Pricing, rounding, risk, signing and
//! transport are handled by the executor, so strategies stay small and
//! testable without any network.
//!
//! Add a strategy: implement [`Strategy`] in a new module and select it in
//! `main.rs` (`build_strategy`).

pub mod threshold;

use crate::types::{Book, Intent, Report};
use crate::venue::meta::Instrument;

/// Everything a strategy may look at for one decision.
pub struct Ctx<'a> {
    pub book: &'a Book,
    /// Current holding of this side token (shares).
    pub position: f64,
    pub instrument: &'a Instrument,
    pub now_ms: u64,
}

impl Ctx<'_> {
    pub fn time_to_expiry_ms(&self) -> Option<i64> {
        self.instrument.time_to_expiry_ms(self.now_ms)
    }
}

pub trait Strategy: Send {
    fn name(&self) -> &'static str;

    /// Decide on the latest book. `None` = do nothing.
    fn on_book(&mut self, ctx: &Ctx) -> Option<Intent>;

    /// Result of an order this strategy requested.
    fn on_report(&mut self, _report: &Report) {}

    /// A new market instance was selected (recurring-market roll).
    fn on_new_market(&mut self, _instrument: &Instrument) {}
}
